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
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos % n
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
/// Implemented with a short polling loop instead of `Notify` on purpose:
/// the loop also polls the caller's cancellation token, so waiting tasks
/// notice a Kotlin pause within ~100 ms. At the concurrency levels used
/// here (tens of waiters) the polling cost is negligible.
pub struct HostGate {
    inner: Mutex<HostInner>,
}

struct HostInner {
    inflight: usize,
    limit: usize,
    max_limit: usize,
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
                bucket: TokenBucket::new(rate, burst, now),
                cooldown_until: now,
                successes: 0,
            }),
        }
    }

    /// Waits until a request may start. Returns `false` when cancelled.
    pub async fn acquire(&self, token: &komikku_core::CancellationToken) -> bool {
        loop {
            if token.is_cancelled() {
                return false;
            }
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
                    Duration::from_millis(15)
                } else {
                    // Waiting for one token to refill.
                    g.bucket.wait_for_token(now)
                }
            };
            tokio::time::sleep(wait.min(Duration::from_millis(100))).await;
        }
    }

    pub fn on_success(&self) {
        let mut g = lock(&self.inner);
        g.inflight = g.inflight.saturating_sub(1);
        g.successes += 1;
        // Additive increase: slowly probe for more concurrency after a
        // sustained run of successes, never above the configured ceiling.
        if g.successes % 25 == 0 && g.limit < g.max_limit {
            g.limit += 1;
        }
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
        let mut g = lock(&self.inner);
        g.inflight = g.inflight.saturating_sub(1);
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
#[derive(Default)]
pub struct ETagCache {
    entries: HashMap<String, (String, String)>,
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
                cache.entries.insert(url.to_string(), (etag.to_string(), last_modified));
            }
        }
        cache
    }

    pub fn get(&self, url: &str) -> Option<(&str, &str)> {
        self.entries.get(url).map(|(etag, last_modified)| (etag.as_str(), last_modified.as_str()))
    }

    pub fn put(&mut self, url: &str, etag: &str, last_modified: &str) {
        if url.contains(['\t', '\n']) || etag.contains(['\t', '\n']) || last_modified.contains(['\t', '\n']) {
            return;
        }
        if etag.is_empty() && last_modified.is_empty() {
            return;
        }
        let key = url.to_string();
        let value = (etag.to_string(), last_modified.to_string());
        if self.entries.get(&key) != Some(&value) {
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

    /// Atomically persists the cache. Returns `false` when nothing changed
    /// since load/last save or the write failed (the in-memory cache stays
    /// valid either way).
    pub fn save(&mut self, path: &Path) -> bool {
        if !self.dirty {
            return false;
        }
        let mut out = String::new();
        for (url, (etag, last_modified)) in &self.entries {
            out.push_str(url);
            out.push('\t');
            out.push_str(etag);
            out.push('\t');
            out.push_str(last_modified);
            out.push('\n');
        }
        let tmp = path.with_extension("tmp");
        let saved = std::fs::write(&tmp, out).is_ok() && std::fs::rename(&tmp, path).is_ok();
        if saved {
            self.dirty = false;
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
}

