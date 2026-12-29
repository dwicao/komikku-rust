//! Network scheduling primitives shared by the Rust download engine.
//!
//! The centerpiece is [HostGate]: one adaptive gate per image host, shared
//! across every concurrent chapter download in the process. It combines a
//! concurrency limit with a token bucket and a throttling cooldown:
//!
//! * `429`/`503`/`408`/5xx/timeout feedback shrinks that host's limit and
//!   pauses only that host (other hosts keep downloading),
//! * sustained successes slowly probe the limit back up (additive increase),
//! * an optional per-host token bucket bounds request *rate* on top of the
//!   concurrency cap (bulk downloads stay polite to fragile sources).
//!
//! [ETagCache] persists `ETag`/`Last-Modified` validators per URL in a
//! trivial TSV file so re-downloads can send conditional requests. The file
//! is rewritten atomically (tmp + rename) once per batch, never per request.
//!
//! [diff_chapter_urls] powers the library update checker: given the URLs
//! already in the database and the URLs a source currently lists, it returns
//! the newly appeared and the removed URLs in one coarse call instead of a
//! Kotlin-side O(n*m) scan per chapter.
//!
//! The gate logic was moved here verbatim from the downloader crate (Phase 1)
//! with one change: waits poll a [komikku_core::CancellationToken] passed by
//! the caller instead of a crate-private global.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Extracts the rate-limit key from a URL: lower-cased host without port
/// or userinfo. Deliberately forgiving; it only has to group pages that
/// hit the same server together consistently.
pub fn host_of(url: &str) -> String {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        // IPv6 literal: keep the bracketed part as the key.
        match host_port.find(']') {
            Some(end) => &host_port[..=end],
            None => host_port,
        }
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.to_ascii_lowercase()
}

pub fn rand_below(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let seed = STATE
        .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        ^ SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
    // SplitMix64 mixing: lock-free, avoids lockstep modulo collisions.
    let mut z = seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z as u128 * n as u128) >> 64) as u64
}

/// Delay before the next attempt. `Retry-After` (delta-seconds) wins and
/// is honoured almost exactly; otherwise equal-jitter exponential backoff
/// capped at 30 s, so many pages throttled by the same response do not
/// retry in lockstep.
pub fn backoff(attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(after) = retry_after {
        return after + Duration::from_millis(rand_below(250));
    }
    let cap_ms = (1000u64 << attempt.min(5)).min(30_000);
    let half = cap_ms / 2;
    Duration::from_millis(half + rand_below(half + 1))
}

/// Parses a `Retry-After` header *value*. Only the delta-seconds form is
/// parsed (capped at 300 s); the HTTP-date form falls back to jittered
/// backoff, which is still a safe reaction to throttling.
pub fn parse_retry_after_secs(value: &str) -> Option<Duration> {
    let secs: u64 = value.trim().parse().ok()?;
    Some(Duration::from_secs(secs.min(300)))
}

/// A plain token bucket: `rate` tokens per second, up to `burst` stored.
/// `f64::INFINITY` rate means "unlimited" and always grants. Used inside
/// [HostGate]; exposed (with an explicit `now` parameter) so the refill
/// math is unit-testable without sleeping.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    tokens: f64,
    burst: f64,
    rate_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    pub fn new(rate_per_sec: f64, burst: f64, now: Instant) -> Self {
        let rate = if rate_per_sec > 0.0 && rate_per_sec.is_finite() {
            rate_per_sec
        } else {
            f64::INFINITY
        };
        let burst = burst.clamp(1.0, 1024.0);
        Self {
            tokens: burst,
            burst,
            rate_per_sec: rate,
            last_refill: now,
        }
    }

    pub fn unlimited(now: Instant) -> Self {
        Self::new(f64::INFINITY, 1.0, now)
    }

    pub fn refill(&mut self, now: Instant) {
        if !self.rate_per_sec.is_finite() {
            self.last_refill = now;
            return;
        }
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.burst);
    }

    pub fn available(&self) -> f64 {
        self.tokens
    }

    /// Takes one token if available. Unlimited buckets always grant and
    /// never go negative.
    pub fn try_take(&mut self) -> bool {
        if !self.rate_per_sec.is_finite() {
            return true;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// How long until one token is available (zero for unlimited buckets).
    pub fn wait_for_token(&self, now: Instant) -> Duration {
        if !self.rate_per_sec.is_finite() || self.tokens >= 1.0 {
            return Duration::ZERO;
        }
        let _ = now;
        let deficit = 1.0 - self.tokens;
        Duration::from_secs_f64((deficit / self.rate_per_sec).clamp(0.005, 0.25))
    }
}

/// Per-host adaptive gate: concurrency limit + token bucket + cooldown.
///
/// Waiters park on a `Notify` that every release path signals, so a
/// freed slot wakes the next waiter immediately; the only sleeps left
/// are time-based (cooldown / token refill), capped at 100 ms, raced
/// against the caller's cancellation token via `select!`.
pub struct HostGate {
    inner: Mutex<HostInner>,
    notify: tokio::sync::Notify,
}

struct HostInner {
    inflight: usize,
    limit: usize,
    max_limit: usize,
    initial_limit: usize,
    bucket: TokenBucket,
    cooldown_until: Instant,
    successes: usize,
}

impl HostGate {
    pub fn new(initial_limit: usize, rate_per_sec: f64) -> Self {
        let limit = initial_limit.max(1);
        let rate = if rate_per_sec > 0.0 && rate_per_sec.is_finite() {
            rate_per_sec
        } else {
            f64::INFINITY
        };
        let burst = rate.clamp(1.0, 64.0);
        let now = Instant::now();
        Self {
            inner: Mutex::new(HostInner {
                inflight: 0,
                limit,
                max_limit: (limit * 4).clamp(limit, 16),
                initial_limit: limit,
                bucket: TokenBucket::new(rate, burst, now),
                cooldown_until: now,
                successes: 0,
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Waits until a request may start. Returns `false` when cancelled.
    pub async fn acquire(&self, token: &komikku_core::CancellationToken) -> bool {
        loop {
            if token.is_cancelled() {
                return false;
            }
            // Register for wakeup BEFORE checking state: a release that
            // races this registration is either seen by the state check
            // below or delivered through the notification — never lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let wait = {
                let mut g = lock(&self.inner);
                let now = Instant::now();
                g.bucket.refill(now);
                if now < g.cooldown_until {
                    g.cooldown_until.duration_since(now)
                } else if g.inflight < g.limit && g.bucket.available() >= 1.0 {
                    g.inflight += 1;
                    g.bucket.try_take();
                    return true;
                } else if g.inflight >= g.limit {
                    // Parked on Notify; the sleep arm only bounds the
                    // wait in case a signal is somehow missed.
                    Duration::from_millis(100)
                } else {
                    // Waiting for one token to refill (time-based).
                    g.bucket.wait_for_token(now)
                }
            };
            tokio::select! {
                biased;
                _ = token.cancelled() => return false,
                _ = &mut notified => {}
                _ = tokio::time::sleep(wait.min(Duration::from_millis(100))) => {}
            }
        }
    }

    /// Replaces the configured ceiling (called when the first `OnceLock`
    /// creation should no longer freeze the limit forever): the adaptive
    /// limit is clamped into the new range and waiters are woken in case
    /// the ceiling grew. Throttled state (cooldown, shrunken limit below
    /// the new initial value) is preserved adaptively.
    pub fn set_limit(&self, initial_limit: usize) {
        let limit = initial_limit.max(1);
        {
            let mut g = lock(&self.inner);
            if limit != g.initial_limit {
                let raised = limit > g.initial_limit;
                g.initial_limit = limit;
                g.max_limit = (limit * 4).clamp(limit, 16);
                if g.limit > g.max_limit {
                    g.limit = g.max_limit;
                }
                // A raised configured limit applies immediately (the
                // user explicitly asked for more parallelism); an
                // unchanged config (per-page get_gate calls) must NOT
                // undo throttle shrinkage, and a lowered config only
                // clamps the ceiling.
                if raised && g.limit < limit {
                    g.limit = limit;
                }
            }
        }
        self.notify.notify_waiters();
    }

    pub fn on_success(&self) {
        {
            let mut g = lock(&self.inner);
            g.inflight = g.inflight.saturating_sub(1);
            g.successes += 1;
            // Additive increase: slowly probe for more concurrency after a
            // sustained run of successes, never above the configured ceiling.
            if g.successes % 25 == 0 && g.limit < g.max_limit {
                g.limit += 1;
            }
        }
        self.notify.notify_waiters();
    }

    /// Server asked us to slow down: shrink the limit and pause this host.
    /// Other hosts are untouched, so one throttled source cannot stall or
    /// poison the rest of a bulk download.
    pub fn on_throttled(&self, cooldown: Duration) {
        let mut g = lock(&self.inner);
        g.inflight = g.inflight.saturating_sub(1);
        g.limit = (g.limit / 2).max(1);
        g.successes = 0;
        let until = Instant::now() + cooldown;
        if until > g.cooldown_until {
            g.cooldown_until = until;
        }
    }

    pub fn on_failure(&self) {
        {
            let mut g = lock(&self.inner);
            g.inflight = g.inflight.saturating_sub(1);
        }
        self.notify.notify_waiters();
    }

    /// Current adaptive concurrency limit (diagnostics/tests).
    pub fn current_limit(&self) -> usize {
        lock(&self.inner).limit
    }
}

/// On-disk cache of HTTP validators (`ETag` / `Last-Modified`) keyed by URL.
///
/// File format is deliberately trivial — one `url<TAB>etag<TAB>last-modified`
/// entry per line — so it needs no serialization dependency and stays
/// inspectable. Malformed lines are skipped on load. [save](Self::save)
/// writes to a sibling `.tmp` file and renames atomically; callers save
/// once per batch, not per request. URLs or validators containing tabs or
/// newlines are dropped by [put](Self::put) rather than corrupting the file.
/// Hard bound on cached validators; oldest-inserted entries evict first
/// so the shared cache (downloads + reader) can never grow without bound.
const ETAG_CACHE_MAX_ENTRIES: usize = 4096;

#[derive(Default)]
pub struct ETagCache {
    entries: HashMap<String, (String, String)>,
    order: std::collections::VecDeque<String>,
    dirty: bool,
}

impl ETagCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the cache from `path` if it exists; any IO/parse problem simply
    /// yields an empty cache (conditional requests are an optimization,
    /// never a correctness requirement).
    pub fn load(path: &Path) -> Self {
        let mut cache = Self::new();
        if let Ok(contents) = std::fs::read_to_string(path) {
            for line in contents.lines() {
                let mut parts = line.split('\t');
                let (Some(url), Some(etag)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if url.is_empty() {
                    continue;
                }
                let last_modified = parts.next().unwrap_or("").to_string();
                let key = url.to_string();
                if !cache.entries.contains_key(&key) {
                    while cache.entries.len() >= ETAG_CACHE_MAX_ENTRIES {
                        match cache.order.pop_front() {
                            Some(oldest) => {
                                cache.entries.remove(&oldest);
                            }
                            None => break,
                        }
                    }
                    cache.order.push_back(key.clone());
                }
                cache.entries.insert(key, (etag.to_string(), last_modified));
            }
        }
        cache
    }

    pub fn get(&self, url: &str) -> Option<(&str, &str)> {
        self.entries.get(url).map(|(etag, last_modified)| (etag.as_str(), last_modified.as_str()))
    }

    pub fn put(&mut self, url: &str, etag: &str, last_modified: &str) {
        if url.contains(['\t', '\n', '\r'])
            || etag.contains(['\t', '\n', '\r'])
            || last_modified.contains(['\t', '\n', '\r'])
        {
            return;
        }
        if etag.is_empty() && last_modified.is_empty() {
            return;
        }
        let key = url.to_string();
        let value = (etag.to_string(), last_modified.to_string());
        if self.entries.get(&key) != Some(&value) {
            if !self.entries.contains_key(&key) {
                self.order.push_back(key.clone());
                while self.entries.len() >= ETAG_CACHE_MAX_ENTRIES {
                    match self.order.pop_front() {
                        Some(oldest) => {
                            self.entries.remove(&oldest);
                        }
                        None => break,
                    }
                }
            }
            self.entries.insert(key, value);
            self.dirty = true;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Serializes the current dirty cache to a TSV string and clears the
    /// dirty flag so callers can release the mutex before doing disk I/O.
    pub fn snapshot_tsv_if_dirty(&mut self) -> Option<String> {
        if !self.dirty {
            return None;
        }
        let mut out = String::with_capacity(self.entries.len() * 64);
        for (url, (etag, last_modified)) in &self.entries {
            out.push_str(url);
            out.push('\t');
            out.push_str(etag);
            out.push('\t');
            out.push_str(last_modified);
            out.push('\n');
        }
        self.dirty = false;
        Some(out)
    }

    /// Atomically writes a serialized TSV snapshot to `path`.
    pub fn write_tsv_atomic(path: &Path, tsv: &str) -> bool {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            SAVE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let ok = std::fs::write(&tmp, tsv).is_ok() && std::fs::rename(&tmp, path).is_ok();
        if !ok {
            let _ = std::fs::remove_file(&tmp);
        }
        ok
    }

    /// Atomically persists the cache. Returns `false` when nothing changed
    /// since load/last save or the write failed (the in-memory cache stays
    /// valid either way).
    pub fn save(&mut self, path: &Path) -> bool {
        let Some(out) = self.snapshot_tsv_if_dirty() else {
            return false;
        };
        let saved = Self::write_tsv_atomic(path, &out);
        if !saved {
            self.dirty = true;
        }
        saved
    }
}

/// Result of comparing database chapter URLs with a source's current list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChapterDiff {
    /// URLs present in the source list but not in the database, in source
    /// order, duplicates removed.
    pub new_urls: Vec<String>,
    /// URLs present in the database but no longer in the source list, in
    /// database order, duplicates removed.
    pub removed_urls: Vec<String>,
}

/// Diffs chapter URLs for the library update checker in O(n + m) using hash
/// sets, preserving input order and dropping duplicates (sources sometimes
/// repeat a chapter URL; the database must never see it twice).
pub fn diff_chapter_urls(existing: &[String], fetched: &[String]) -> ChapterDiff {
    let existing_set: HashSet<&str> = existing.iter().map(String::as_str).collect();
    let fetched_set: HashSet<&str> = fetched.iter().map(String::as_str).collect();
    let mut diff = ChapterDiff::default();
    let mut seen: HashSet<&str> = HashSet::new();
    for url in fetched {
        if !existing_set.contains(url.as_str()) && seen.insert(url.as_str()) {
            diff.new_urls.push(url.clone());
        }
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for url in existing {
        if !fetched_set.contains(url.as_str()) && seen.insert(url.as_str()) {
            diff.removed_urls.push(url.clone());
        }
    }
    diff
}

/// Effective concurrency for update-check fan-out: never more than the
/// global cap, and `per_source` workers per active source. Zero active
/// sources (or a zero cap from preferences) yields a safe floor of 1 so a
/// misconfigured preference cannot wedge the scheduler at zero workers.
pub fn update_concurrency(active_sources: usize, per_source: usize, global_cap: usize) -> usize {
    let per_source = per_source.max(1);
    let global_cap = global_cap.max(1);
    (active_sources.max(1) * per_source).clamp(1, global_cap)
}

// ---------------------------------------------------------------------------
// Shared HTTP client + streaming fetch-to-file (online reader fast path)
// ---------------------------------------------------------------------------

use std::sync::{Arc, OnceLock};

static SHARED_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The process-wide `reqwest` client (rustls, HTTP/2, gzip/brotli,
/// keep-alive pooling). `pool_max_idle_per_host` only takes effect on the
/// first call, matching the downloader's previous lazy-client behavior.
pub fn shared_client(pool_max_idle_per_host: usize) -> reqwest::Client {
    SHARED_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(120))
                .tcp_keepalive(Duration::from_secs(30))
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(pool_max_idle_per_host.clamp(2, 16))
                .http2_adaptive_window(true)
                .http2_initial_stream_window_size(1024 * 1024)
                .http2_initial_connection_window_size(4 * 1024 * 1024)
                .gzip(true)
                .brotli(true)
                .build()
                .expect("reqwest shared client builder failed")
        })
        .clone()
}

/// Options for [fetch_to_file].
#[derive(Clone, Copy, Debug)]
pub struct FetchOptions {
    pub max_attempts: u32,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self { max_attempts: 3 }
    }
}

#[derive(Clone, Debug)]
pub struct FetchOutcome {
    pub status: u16,
    pub bytes_written: u64,
    /// True when the server answered 304 and the existing destination
    /// file was reused untouched.
    pub from_cache_304: bool,
}

#[derive(Debug)]
pub enum FetchError {
    Http { status: u16, message: String },
    Network(String),
    /// TLS certificate verification failed (e.g. self-signed LAN server).
    /// TLS verification is never relaxed here: the caller should delegate
    /// to Kotlin/OkHttp, which may have its own trust policy for LAN
    /// sources. Never retried — the same certificate will fail again.
    Tls(String),
    Io(std::io::Error),
    Cancelled,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Http { status, message } => write!(f, "HTTP {status}: {message}"),
            FetchError::Network(message) => write!(f, "network: {message}"),
            FetchError::Tls(message) => write!(f, "tls: {message}"),
            FetchError::Io(e) => write!(f, "io: {e}"),
            FetchError::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// True when a reqwest error chain describes a TLS certificate problem
/// (unknown issuer / self-signed / expired / rustls-webpki rejection).
/// Generic handshake failures are deliberately excluded so transient
/// network resets still take the normal retry path.
pub fn is_certificate_error(error: &reqwest::Error) -> bool {
    use std::error::Error as _;

    fn chain_matches(source: &(dyn std::error::Error + 'static)) -> bool {
        let text = source.to_string().to_ascii_lowercase();
        const MARKERS: [&str; 8] = [
            "certificate",
            "unknown issuer",
            "invalid peer",
            "self-signed",
            "self signed",
            "webpki",
            "not valid yet",
            "expired",
        ];
        if MARKERS.iter().any(|m| text.contains(m)) {
            return true;
        }
        match source.source() {
            Some(inner) => chain_matches(inner),
            None => false,
        }
    }
    if error.is_builder() {
        return false;
    }
    let text = error.to_string().to_ascii_lowercase();
    const MARKERS: [&str; 6] = [
        "certificate",
        "unknown issuer",
        "invalid peer",
        "self-signed",
        "self signed",
        "webpki",
    ];
    if MARKERS.iter().any(|m| text.contains(m)) {
        return true;
    }
    match error.source() {
        Some(source) => chain_matches(source),
        None => false,
    }
}

/// Builds the shared client process-wide on a background thread so the
/// first online page does not stall on TLS root-store initialization.
/// Idempotent and cheap after the first call.
pub fn warmup_shared_client() {
    static WARMED: OnceLock<()> = OnceLock::new();
    if WARMED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("komikku-tls-warmup".to_string())
        .spawn(|| {
            let _ = shared_client(8);
        })
        .ok();
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FetchError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for FetchError {
    fn from(e: std::io::Error) -> Self {
        FetchError::Io(e)
    }
}

enum AttemptOutcome {
    Success(FetchOutcome, Option<(String, String)>),
    Retryable { message: String, delay: Duration },
    Fatal(FetchError),
    Cancelled,
}

/// Fetches `url` (with caller-supplied headers — source headers plus
/// WebView/CookieManager cookies resolved by Kotlin) streaming straight to
/// `dest` through a sibling tmp file + atomic rename. No body bytes cross
/// any FFI boundary. Honors an optional shared [ETagCache] (conditional
/// requests; 304 reuses an existing `dest`) and an optional per-host
/// [HostGate] with the same classified-retry feedback as the downloader.
/// TLS verification stays fully enabled (rustls webpki roots).
pub async fn fetch_to_file(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    dest: &Path,
    etag_cache: Option<&Arc<Mutex<ETagCache>>>,
    gate: Option<&HostGate>,
    token: &komikku_core::CancellationToken,
    options: &FetchOptions,
) -> Result<FetchOutcome, FetchError> {
    let max_attempts = options.max_attempts.max(1);
    let mut last_error = String::new();
    for attempt in 1..=max_attempts {
        if token.is_cancelled() {
            return Err(FetchError::Cancelled);
        }
        if let Some(gate) = gate {
            if !gate.acquire(token).await {
                return Err(FetchError::Cancelled);
            }
        }

        let mut builder = client.get(url);
        // Validators are only sent when a non-empty local copy exists to
        // revalidate: a bare 304 would otherwise be fatal ("304 without
        // local copy") for first-time downloads of previously-seen URLs.
        let local_copy_exists = std::fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false);
        if local_copy_exists {
            if let Some(cache) = etag_cache {
                let validators = lock(cache)
                    .get(url)
                    .map(|(etag, last_modified)| (etag.to_string(), last_modified.to_string()));
                if let Some((etag, last_modified)) = validators {
                    if !etag.is_empty() {
                        if let Ok(value) =
                            reqwest::header::HeaderValue::from_bytes(etag.as_bytes())
                        {
                            builder = builder.header(reqwest::header::IF_NONE_MATCH, value);
                        }
                    }
                    if !last_modified.is_empty() {
                        if let Ok(value) =
                            reqwest::header::HeaderValue::from_bytes(last_modified.as_bytes())
                        {
                            builder = builder.header(reqwest::header::IF_MODIFIED_SINCE, value);
                        }
                    }
                }
            }
        }
        for (name, value) in headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                builder = builder.header(name, value);
            }
        }

        let outcome = run_fetch_attempt(builder, dest, token, attempt).await;
        match outcome {
            AttemptOutcome::Success(success, validators) => {
                if let Some(gate) = gate {
                    gate.on_success();
                }
                if let (Some(cache), Some((etag, last_modified))) = (etag_cache, &validators) {
                    lock(cache).put(url, etag, last_modified);
                }
                return Ok(success);
            }
            AttemptOutcome::Retryable { message, delay } => {
                if let Some(gate) = gate {
                    gate.on_throttled(delay);
                }
                last_error = message;
                if attempt >= max_attempts {
                    break;
                }
                if !token.sleep_or_cancelled(delay).await {
                    return Err(FetchError::Cancelled);
                }
            }
            AttemptOutcome::Fatal(error) => {
                if let Some(gate) = gate {
                    gate.on_failure();
                }
                return Err(error);
            }
            AttemptOutcome::Cancelled => {
                if let Some(gate) = gate {
                    gate.on_failure();
                }
                return Err(FetchError::Cancelled);
            }
        }
    }
    Err(FetchError::Network(last_error))
}

async fn run_fetch_attempt(
    builder: reqwest::RequestBuilder,
    dest: &Path,
    token: &komikku_core::CancellationToken,
    attempt: u32,
) -> AttemptOutcome {
    use tokio::io::AsyncWriteExt;

    let send_result = tokio::select! {
        biased;
        _ = token.cancelled() => return AttemptOutcome::Cancelled,
        result = builder.send() => result,
    };
    let mut response = match send_result {
        Ok(response) => response,
        Err(e) => {
            if token.is_cancelled() {
                return AttemptOutcome::Cancelled;
            }
            if e.is_builder() {
                return AttemptOutcome::Fatal(FetchError::Network(format!("{e}")));
            }
            if is_certificate_error(&e) {
                return AttemptOutcome::Fatal(FetchError::Tls(format!("{e}")));
            }
            let delay = backoff(attempt, None);
            return AttemptOutcome::Retryable {
                message: format!("{e}"),
                delay,
            };
        }
    };
    let status = response.status().as_u16();
    if status == 304 {
        return match std::fs::metadata(dest) {
            Ok(meta) if meta.len() > 0 => AttemptOutcome::Success(
                FetchOutcome {
                    status,
                    bytes_written: meta.len(),
                    from_cache_304: true,
                },
                None,
            ),
            _ => AttemptOutcome::Fatal(FetchError::Http {
                status,
                message: "304 without local copy".to_string(),
            }),
        };
    }
    if !(200..300).contains(&status) {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after_secs);
        let retryable = status == 429 || status == 503 || status == 408 || (500..600).contains(&status);
        return if retryable {
            AttemptOutcome::Retryable {
                message: format!("HTTP {status}"),
                delay: backoff(attempt, retry_after),
            }
        } else {
            AttemptOutcome::Fatal(FetchError::Http {
                status,
                message: format!("HTTP {status}"),
            })
        };
    }

    let resp_etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let resp_last_modified = response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let validators = match (&resp_etag, &resp_last_modified) {
        (Some(etag), _) => Some((etag.clone(), resp_last_modified.clone().unwrap_or_default())),
        (None, Some(last_modified)) => Some((String::new(), last_modified.clone())),
        (None, None) => None,
    };

    let tmp_path = sibling_tmp_path(dest);
    let file_result = tokio::fs::File::create(&tmp_path).await;
    let mut file = match file_result {
        Ok(file) => file,
        Err(e) => {
            return AttemptOutcome::Fatal(FetchError::Io(e));
        }
    };
    let mut total: u64 = 0;
    const WRITE_BUF_CAP: usize = 128 * 1024;
    let mut write_buf = Vec::with_capacity(WRITE_BUF_CAP);
    loop {
        if token.is_cancelled() {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return AttemptOutcome::Cancelled;
        }
        let chunk_result = tokio::select! {
            biased;
            _ = token.cancelled() => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return AttemptOutcome::Cancelled;
            }
            result = response.chunk() => result,
        };
        match chunk_result {
            Ok(Some(bytes)) => {
                total += bytes.len() as u64;
                if bytes.len() >= WRITE_BUF_CAP {
                    if !write_buf.is_empty() {
                        if let Err(e) = file.write_all(&write_buf).await {
                            let _ = tokio::fs::remove_file(&tmp_path).await;
                            return AttemptOutcome::Fatal(FetchError::Io(e));
                        }
                        write_buf.clear();
                    }
                    if let Err(e) = file.write_all(&bytes).await {
                        let _ = tokio::fs::remove_file(&tmp_path).await;
                        return AttemptOutcome::Fatal(FetchError::Io(e));
                    }
                } else {
                    if write_buf.len() + bytes.len() > WRITE_BUF_CAP {
                        if let Err(e) = file.write_all(&write_buf).await {
                            let _ = tokio::fs::remove_file(&tmp_path).await;
                            return AttemptOutcome::Fatal(FetchError::Io(e));
                        }
                        write_buf.clear();
                    }
                    write_buf.extend_from_slice(&bytes);
                }
            }
            Ok(None) => break,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return AttemptOutcome::Retryable {
                    message: format!("body: {e}"),
                    delay: backoff(attempt, None),
                };
            }
        }
    }
    if !write_buf.is_empty() {
        if let Err(e) = file.write_all(&write_buf).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return AttemptOutcome::Fatal(FetchError::Io(e));
        }
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return AttemptOutcome::Fatal(FetchError::Io(e));
    }
    drop(file);
    match tokio::fs::rename(&tmp_path, dest).await {
        Ok(()) => AttemptOutcome::Success(
            FetchOutcome {
                status,
                bytes_written: total,
                from_cache_304: false,
            },
            validators,
        ),
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            AttemptOutcome::Fatal(FetchError::Io(e))
        }
    }
}

fn sibling_tmp_path(dest: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut text = dest.as_os_str().to_os_string();
    text.push(format!(".tmp.{pid}.{seq}"));
    std::path::PathBuf::from(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_strips_port_userinfo_and_case() {
        assert_eq!(host_of("https://Example.COM:8443/a/b.jpg"), "example.com");
        assert_eq!(host_of("https://user:pass@cdn.example.net/img.jpg"), "cdn.example.net");
        assert_eq!(host_of("https://[2001:db8::1]:443/x.jpg"), "[2001:db8::1]");
    }

    #[test]
    fn retry_after_is_honoured_and_capped() {
        assert_eq!(parse_retry_after_secs("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse_retry_after_secs(" 99999 "), Some(Duration::from_secs(300)));
        assert_eq!(parse_retry_after_secs("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }

    #[test]
    fn backoff_respects_retry_after_and_grows() {
        let with_after = backoff(1, Some(Duration::from_secs(5)));
        assert!(with_after >= Duration::from_secs(5));
        assert!(with_after < Duration::from_secs(6));
        // Equal jitter: attempt 1 lands in [1s, 2s], attempt 3 in [4s, 8s].
        let first = backoff(1, None);
        assert!(first >= Duration::from_secs(1) && first <= Duration::from_secs(2));
        let third = backoff(3, None);
        assert!(third >= Duration::from_secs(4) && third <= Duration::from_secs(8));
    }

    #[test]
    fn token_bucket_refills_and_caps_at_burst() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(10.0, 4.0, start);
        assert!(bucket.try_take());
        assert!(bucket.try_take());
        assert!(bucket.try_take());
        assert!(bucket.try_take());
        assert!(!bucket.try_take());
        // +0.2s at 10/s refills exactly 2 tokens.
        bucket.refill(start + Duration::from_millis(200));
        assert_eq!(bucket.available(), 2.0);
        // Long idle time caps at burst instead of banking unlimited credit.
        bucket.refill(start + Duration::from_secs(60));
        assert_eq!(bucket.available(), 4.0);
    }

    #[test]
    fn unlimited_bucket_always_grants() {
        let mut bucket = TokenBucket::unlimited(Instant::now());
        for _ in 0..100 {
            assert!(bucket.try_take());
        }
        assert_eq!(bucket.wait_for_token(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn gate_throttle_shrinks_limit_and_success_recovers() {
        let gate = HostGate::new(4, 0.0);
        assert_eq!(gate.current_limit(), 4);
        gate.on_throttled(Duration::from_millis(50));
        assert_eq!(gate.current_limit(), 2);
        gate.on_throttled(Duration::from_millis(50));
        assert_eq!(gate.current_limit(), 1);
        gate.on_failure();
        assert_eq!(gate.current_limit(), 1);
    }

    #[test]
    fn gate_set_limit_only_applies_on_config_change() {
        let gate = HostGate::new(2, 0.0);
        gate.on_throttled(Duration::from_millis(1));
        assert_eq!(gate.current_limit(), 1);
        // Same-config refresh (per-page get_gate) must not undo throttle.
        gate.set_limit(2);
        assert_eq!(gate.current_limit(), 1);
        // Raised config applies immediately.
        gate.set_limit(6);
        assert_eq!(gate.current_limit(), 6);
        // Lowered config only clamps the ceiling (12), limit stays 6.
        gate.set_limit(3);
        assert_eq!(gate.current_limit(), 6);
    }

    #[test]
    fn etag_cache_round_trips_and_skips_garbage() {
        let dir = std::env::temp_dir().join("komikku-network-etag-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("cache.tsv");
        std::fs::write(&path, "garbage-line\nhttps://a/b.jpg\t\"v1\"\tMon, 01 Jan 2024\n")
            .expect("write fixture");
        let mut cache = ETagCache::load(&path);
        assert_eq!(cache.get("https://a/b.jpg"), Some(("\"v1\"", "Mon, 01 Jan 2024")));
        assert!(!cache.is_dirty());
        cache.put("https://c/d.jpg", "\"v2\"", "");
        assert!(cache.is_dirty());
        assert!(cache.save(&path));
        assert!(!cache.is_dirty());
        let reloaded = ETagCache::load(&path);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("https://c/d.jpg"), Some(("\"v2\"", "")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chapter_diff_finds_new_and_removed_in_order() {
        let existing = vec!["/a".to_string(), "/b".to_string(), "/c".to_string()];
        let fetched = vec!["/b".to_string(), "/c".to_string(), "/d".to_string(), "/d".to_string()];
        let diff = diff_chapter_urls(&existing, &fetched);
        assert_eq!(diff.new_urls, vec!["/d".to_string()]);
        assert_eq!(diff.removed_urls, vec!["/a".to_string()]);
        assert_eq!(diff_chapter_urls(&[], &[]), ChapterDiff::default());
    }

    #[test]
    fn update_concurrency_respects_caps() {
        assert_eq!(update_concurrency(3, 2, 8), 6);
        assert_eq!(update_concurrency(10, 2, 8), 8);
        assert_eq!(update_concurrency(0, 0, 0), 1);
    }

    // --- fetch_to_file against a local one-shot HTTP server ---

    use std::io::{Read as _, Write as _};
    use std::sync::Arc as StdArc;

    fn serve_once(response: Vec<u8>) -> (u16, StdArc<Mutex<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let captured = StdArc::new(Mutex::new(String::new()));
        let captured_writer = captured.clone();
        std::thread::spawn(move || {
            listener.set_nonblocking(false).ok();
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                *captured_writer.lock().unwrap_or_else(|p| p.into_inner()) =
                    String::from_utf8_lossy(&request).into_owned();
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        (port, captured)
    }

    fn http_response(status_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n", body.len());
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("Connection: close\r\n\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn fetch_runtime() -> komikku_core::CancellationToken {
        komikku_core::CancellationToken::new()
    }

    #[test]
    fn fetch_200_streams_to_file_and_caches_etag() {
        let runtime = komikku_core::new_runtime().expect("runtime");
        let token = fetch_runtime();
        let (port, _captured) = serve_once(http_response(
            "200 OK",
            &[("ETag", "\"v1\""), ("Content-Type", "image/jpeg")],
            b"hello-page",
        ));
        let url = format!("http://127.0.0.1:{port}/img.jpg");
        let dir = std::env::temp_dir().join("komikku-network-fetch-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("page.jpg");
        let cache = StdArc::new(Mutex::new(ETagCache::new()));

        let outcome = runtime
            .block_on(fetch_to_file(
                &shared_client(4),
                &url,
                &[],
                &dest,
                Some(&cache),
                None,
                &token,
                &FetchOptions::default(),
            ))
            .expect("fetch ok");
        assert_eq!(outcome.bytes_written, 10);
        assert!(!outcome.from_cache_304);
        assert_eq!(std::fs::read(&dest).expect("dest"), b"hello-page");
        let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(guard.get(&url), Some(("\"v1\"", "")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_conditional_304_reuses_existing_file() {
        let runtime = komikku_core::new_runtime().expect("runtime");
        let token = fetch_runtime();
        let dir = std::env::temp_dir().join("komikku-network-fetch-304");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("page.jpg");
        std::fs::write(&dest, b"hello-page").expect("seed dest");
        let cache = StdArc::new(Mutex::new(ETagCache::new()));
        cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .put("http://127.0.0.1/img.jpg", "\"v1\"", "");

        let (port, captured) = serve_once(http_response("304 Not Modified", &[], &[]));
        let url = format!("http://127.0.0.1:{port}/img.jpg");
        // Cache is keyed by the exact URL the fetch uses.
        cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .put(&url, "\"v1\"", "");

        let outcome = runtime
            .block_on(fetch_to_file(
                &shared_client(4),
                &url,
                &[],
                &dest,
                Some(&cache),
                None,
                &token,
                &FetchOptions::default(),
            ))
            .expect("fetch ok");
        assert!(outcome.from_cache_304);
        assert_eq!(std::fs::read(&dest).expect("dest"), b"hello-page");
        let request = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert!(
            request.to_lowercase().contains("if-none-match: \"v1\""),
            "request: {request}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_propagates_cookie_and_referer_headers() {
        let runtime = komikku_core::new_runtime().expect("runtime");
        let token = fetch_runtime();
        let (port, captured) = serve_once(http_response("200 OK", &[], b"x"));
        let url = format!("http://127.0.0.1:{port}/img.jpg");
        let dir = std::env::temp_dir().join("komikku-network-fetch-headers");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("page.jpg");
        let headers = vec![
            ("Cookie".to_string(), "session=abc123".to_string()),
            ("Referer".to_string(), "https://example.com/manga/1".to_string()),
            ("User-Agent".to_string(), "KomikkuTest/1.0".to_string()),
        ];
        runtime
            .block_on(fetch_to_file(
                &shared_client(4),
                &url,
                &headers,
                &dest,
                None,
                None,
                &token,
                &FetchOptions::default(),
            ))
            .expect("fetch ok");
        let request = captured.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let lowered = request.to_lowercase();
        assert!(lowered.contains("cookie: session=abc123"), "request: {request}");
        assert!(lowered.contains("referer: https://example.com/manga/1"), "request: {request}");
        assert!(lowered.contains("user-agent: komikkutest/1.0"), "request: {request}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_classification_and_display() {
        // Builder errors (malformed URL) are never TLS errors.
        let client = reqwest::Client::builder().build().unwrap();
        let err = client.get("ht tp://bad url").build().unwrap_err();
        assert!(err.is_builder());
        assert!(!is_certificate_error(&err));
        // Display prefix the Kotlin fallback keys on.
        let tls = FetchError::Tls("unknown certificate issuer".to_string());
        assert!(tls.to_string().starts_with("tls:"));
        assert!(matches!(tls, FetchError::Tls(_)));
    }

    #[test]
    fn fetch_cancelled_token_aborts_without_writing() {
        let runtime = komikku_core::new_runtime().expect("runtime");
        let token = fetch_runtime();
        token.cancel();
        let dir = std::env::temp_dir().join("komikku-network-fetch-cancel");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let dest = dir.join("page.jpg");
        let result = runtime.block_on(fetch_to_file(
            &shared_client(4),
            "http://127.0.0.1:1/img.jpg",
            &[],
            &dest,
            None,
            None,
            &token,
            &FetchOptions::default(),
        ));
        assert!(matches!(result, Err(FetchError::Cancelled)));
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

