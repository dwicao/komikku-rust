//! Komikku Rust bulk download engine.
//!
//! Kotlin keeps everything source-specific: resolving page lists and image
//! URLs through `HttpSource`, building per-page requests (headers, cookies),
//! queue persistence, notifications, CBZ archiving and ComicInfo files.
//! This crate owns the part that makes bulk downloads slow or get clients
//! blocked:
//!
//! * page-level scheduling (instead of one chapter blocking its source),
//! * a shared global in-flight cap plus per-host concurrency caps that are
//!   shared across every chapter/source in the process,
//! * per-host token-bucket rate limiting,
//! * adaptive per-host throttling: `429`/`503`/`408`/5xx/timeouts shrink the
//!   host limit and impose a cooldown, while other hosts keep downloading,
//! * classified retries with equal-jitter exponential backoff that honours
//!   `Retry-After` (delta-seconds form).
//!
//! Kotlin passes a JSON manifest file (one chapter per `nativeDownload`
//! call) and a progress file path. The engine streams pages to
//! `<filename>.tmp`, renames them to `<filename>.<ext>` on completion using
//! the same extension rules as Kotlin's `ImageUtil` (Content-Type first,
//! then magic-byte sniffing, then `jpg`), skips pages that already exist in
//! the chapter directory, and atomically rewrites the progress file.
//! `nativeRequestStop` flips a process-wide flag the engine polls while
//! waiting for a gate, backing off, and streaming, so pause/stop stay
//! responsive even though the JNI call itself blocks a Kotlin IO thread.
//!
//! Built by GitHub CI for every Android ABI (see
//! `.github/scripts/build-rust-android.sh`); never built locally.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;

/// Process-wide stop flag, flipped by Kotlin pause/stop/clear through JNI.
static STOP: AtomicBool = AtomicBool::new(false);
/// Per-host gates, shared across all concurrent chapter calls in the process.
static HOSTS: OnceLock<Mutex<HashMap<String, Arc<HostGate>>>> = OnceLock::new();
/// Global in-flight semaphore, created from the first call's `global_limit`.
static GLOBAL_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
/// One shared HTTP client: keep-alive connection pooling across chapters.
static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn default_global_limit() -> usize {
    8
}

fn default_per_host_limit() -> usize {
    2
}

fn default_max_attempts() -> usize {
    4
}

#[derive(Deserialize, Default)]
struct Manifest {
    #[serde(default = "default_global_limit")]
    global_limit: usize,
    #[serde(default = "default_per_host_limit")]
    per_host_limit: usize,
    /// Token-bucket refill rate per host per second. `<= 0` means unlimited.
    #[serde(default)]
    rate_per_host_per_sec: f64,
    #[serde(default = "default_max_attempts")]
    max_attempts: usize,
    #[serde(default)]
    chapters: Vec<ChapterJob>,
}

#[derive(Deserialize)]
struct ChapterJob {
    /// Opaque id echoed back in progress/failure entries (Kotlin chapter id).
    id: String,
    /// Absolute path of the chapter tmp directory pages are written into.
    dir: String,
    #[serde(default)]
    pages: Vec<PageJob>,
}

#[derive(Deserialize, Clone)]
struct PageJob {
    /// Zero-based page index within the chapter (Kotlin `Page.index`).
    index: usize,
    url: String,
    /// Base file name without extension, e.g. `000` (Kotlin zero-padded name).
    filename: String,
    /// Ordered `(name, value)` header pairs resolved by Kotlin for this page.
    #[serde(default)]
    headers: Vec<(String, String)>,
}

#[derive(Serialize, Clone)]
struct ProgressEntry {
    c: String,
    p: usize,
}

#[derive(Serialize, Clone)]
struct FailureEntry {
    c: String,
    p: usize,
    e: String,
}

#[derive(Serialize, Default)]
struct Progress {
    total_pages: usize,
    done_pages: usize,
    stopped: bool,
    completed: Vec<ProgressEntry>,
    failed: Vec<FailureEntry>,
}

/// Knobs shared by every page task of one `nativeDownload` call.
struct Config {
    per_host_limit: usize,
    rate_per_host_per_sec: f64,
    max_attempts: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Per-host adaptive gate: concurrency limit + token bucket + cooldown.
///
/// Implemented with a short polling loop instead of `Notify` on purpose:
/// the loop also polls the global stop flag, so waiting tasks notice a
/// Kotlin pause within ~100 ms. At the concurrency levels used here
/// (tens of waiters) the polling cost is negligible.
struct HostGate {
    inner: Mutex<HostInner>,
}

struct HostInner {
    inflight: usize,
    limit: usize,
    max_limit: usize,
    tokens: f64,
    burst: f64,
    /// Refill rate per second; `f64::INFINITY` means unlimited.
    rate: f64,
    last_refill: Instant,
    cooldown_until: Instant,
    successes: usize,
}

impl HostGate {
    fn new(initial_limit: usize, rate_per_sec: f64) -> Self {
        let limit = initial_limit.max(1);
        let rate = if rate_per_sec > 0.0 && rate_per_sec.is_finite() {
            rate_per_sec
        } else {
            f64::INFINITY
        };
        let burst = rate.clamp(1.0, 64.0);
        Self {
            inner: Mutex::new(HostInner {
                inflight: 0,
                limit,
                max_limit: (limit * 4).clamp(limit, 16),
                tokens: burst,
                burst,
                rate,
                last_refill: Instant::now(),
                cooldown_until: Instant::now(),
                successes: 0,
            }),
        }
    }

    /// Waits until a request may start. Returns `false` when stopped.
    async fn acquire(&self) -> bool {
        loop {
            if STOP.load(Ordering::Relaxed) {
                return false;
            }
            let wait = {
                let mut g = lock(&self.inner);
                let now = Instant::now();
                let elapsed = now.duration_since(g.last_refill).as_secs_f64();
                g.last_refill = now;
                if g.rate.is_finite() {
                    g.tokens = (g.tokens + elapsed * g.rate).min(g.burst);
                }
                if now < g.cooldown_until {
                    g.cooldown_until.duration_since(now)
                } else if g.inflight < g.limit && g.tokens >= 1.0 {
                    g.inflight += 1;
                    if g.rate.is_finite() {
                        g.tokens -= 1.0;
                    }
                    return true;
                } else if g.inflight >= g.limit {
                    Duration::from_millis(15)
                } else {
                    // Waiting for one token to refill.
                    let deficit = (1.0 - g.tokens).max(0.0);
                    Duration::from_secs_f64((deficit / g.rate).clamp(0.005, 0.25))
                }
            };
            tokio::time::sleep(wait.min(Duration::from_millis(100))).await;
        }
    }

    fn on_success(&self) {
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
    fn on_throttled(&self, cooldown: Duration) {
        let mut g = lock(&self.inner);
        g.inflight = g.inflight.saturating_sub(1);
        g.limit = (g.limit / 2).max(1);
        g.successes = 0;
        let until = Instant::now() + cooldown;
        if until > g.cooldown_until {
            g.cooldown_until = until;
        }
    }

    fn on_failure(&self) {
        let mut g = lock(&self.inner);
        g.inflight = g.inflight.saturating_sub(1);
    }
}

fn get_gate(host: &str, initial_limit: usize, rate_per_sec: f64) -> Arc<HostGate> {
    let hosts = HOSTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock(hosts);
    map.entry(host.to_string())
        .or_insert_with(|| Arc::new(HostGate::new(initial_limit, rate_per_sec)))
        .clone()
}

/// Extracts the rate-limit key from a URL: lower-cased host without port
/// or userinfo. Deliberately forgiving; it only has to group pages that
/// hit the same server together consistently.
fn host_of(url: &str) -> String {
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

fn rand_below(n: u64) -> u64 {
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
fn backoff(attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(after) = retry_after {
        return after + Duration::from_millis(rand_below(250));
    }
    let cap_ms = (1000u64 << attempt.min(5)).min(30_000);
    let half = cap_ms / 2;
    Duration::from_millis(half + rand_below(half + 1))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?;
    let text = value.to_str().ok()?.trim();
    // Only the delta-seconds form is parsed; the HTTP-date form falls back
    // to jittered backoff, which is still a safe reaction to throttling.
    let secs: u64 = text.parse().ok()?;
    Some(Duration::from_secs(secs.min(300)))
}

fn sniff_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("jpg")
    } else if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("png")
    } else if bytes.len() >= 4 && &bytes[..4] == b"GIF8" {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"avif" || brand == b"avis" {
            Some("avif")
        } else if brand == b"heic"
            || brand == b"heis"
            || brand == b"heix"
            || brand == b"mif1"
            || brand == b"msf1"
            || brand == b"heif"
        {
            Some("heif")
        } else {
            None
        }
    } else if bytes.len() >= 12 && &bytes[4..12] == b"JXL    " {
        Some("jxl")
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x0A {
        Some("jxl")
    } else {
        None
    }
}

/// Mirrors Kotlin `ImageUtil.getExtensionFromMimeType`: recognised image
/// Content-Type first, then magic-byte sniffing, then `jpg`.
fn extension_for(content_type: Option<&str>, first_bytes: &[u8]) -> String {
    if let Some(ct) = content_type {
        let mime = ct.split(';').next().unwrap_or("").trim();
        let ext = match mime {
            "image/jpeg" => Some("jpg"),
            "image/png" => Some("png"),
            "image/webp" => Some("webp"),
            "image/gif" => Some("gif"),
            "image/avif" => Some("avif"),
            "image/heif" | "image/heic" => Some("heif"),
            "image/jxl" => Some("jxl"),
            _ => None,
        };
        if let Some(ext) = ext {
            return ext.to_string();
        }
    }
    sniff_extension(first_bytes).unwrap_or("jpg").to_string()
}

/// Base names of pages already present in a chapter directory, so resumed
/// downloads do not fetch them again. One listing per chapter, not per page.
fn existing_bases(dir: &str) -> HashSet<String> {
    let mut bases = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".tmp") || name == "ComicInfo.xml" || name == ".nomedia" {
                continue;
            }
            if let Some(stem) = name.split('.').next() {
                let base = stem.split("__").next().unwrap_or(stem);
                bases.insert(base.to_string());
            }
        }
    }
    bases
}

fn write_progress(path: &str, progress: &Progress) {
    if path.is_empty() {
        return;
    }
    let Ok(json) = serde_json::to_string(progress) else {
        return;
    };
    let target = Path::new(path);
    let tmp = target.with_extension("tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, target);
    }
}

fn error_result(message: &str) -> String {
    let progress = Progress {
        failed: vec![FailureEntry {
            c: String::new(),
            p: 0,
            e: message.to_string(),
        }],
        ..Default::default()
    };
    serde_json::to_string(&progress).unwrap_or_else(|_| "{}".to_string())
}

fn get_client(manifest: &Manifest) -> reqwest::Client {
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(120))
                .pool_max_idle_per_host((manifest.per_host_limit * 2).clamp(2, 16))
                .gzip(true)
                .brotli(true)
                .build()
                .unwrap_or_default()
        })
        .clone()
}

/// Sleeps in short slices so a pause/stop interrupts backoff promptly.
/// Returns `false` when stopped.
async fn sleep_or_stopped(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if STOP.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(200))).await;
    }
}

enum PageResult {
    Done,
    Failed(String),
    Stopped,
}

struct PageOutcome {
    chapter_id: String,
    index: usize,
    result: PageResult,
}

/// Downloads one page with bounded, classified retries.
///
/// Gate feedback happens exactly once per acquired host slot, and the
/// global permit is released before any backoff sleep so a throttled page
/// never blocks unrelated pages from using the global budget.
async fn download_page(
    client: reqwest::Client,
    config: Arc<Config>,
    global_sem: Arc<tokio::sync::Semaphore>,
    chapter_id: String,
    dir: PathBuf,
    page: PageJob,
) -> PageOutcome {
    let failed = |message: String| PageOutcome {
        chapter_id: chapter_id.clone(),
        index: page.index,
        result: PageResult::Failed(message),
    };
    let stopped = || PageOutcome {
        chapter_id: chapter_id.clone(),
        index: page.index,
        result: PageResult::Stopped,
    };
    let max_attempts = config.max_attempts.max(1);

    for attempt in 1..=max_attempts as u32 {
        if STOP.load(Ordering::Relaxed) {
            return stopped();
        }
        let gate = get_gate(
            &host_of(&page.url),
            config.per_host_limit,
            config.rate_per_host_per_sec,
        );
        if !gate.acquire().await {
            return stopped();
        }
        // Global permit, acquired with a stop-aware wait: a paused engine
        // must not leave tasks parked on the semaphore forever.
        let permit = loop {
            if STOP.load(Ordering::Relaxed) {
                gate.on_failure();
                return stopped();
            }
            match tokio::time::timeout(
                Duration::from_millis(200),
                global_sem.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => break permit,
                Ok(Err(_)) => {
                    gate.on_failure();
                    return failed("global concurrency limiter closed".to_string());
                }
                Err(_) => continue,
            }
        };

        let mut builder = client.get(&page.url);
        for (name, value) in &page.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                builder = builder.header(name, value);
            }
        }

        let mut last_error = String::new();
        let mut delay = Duration::from_millis(0);
        match builder.send().await {
            Ok(mut response) => {
                let status = response.status();
                if status.is_success() {
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    let tmp_path = dir.join(format!("{}.tmp", page.filename));
                    match tokio::fs::File::create(&tmp_path).await {
                        Ok(mut file) => {
                            let mut first: Vec<u8> = Vec::new();
                            let mut stream_error: Option<String> = None;
                            loop {
                                if STOP.load(Ordering::Relaxed) {
                                    stream_error = Some("stopped".to_string());
                                    break;
                                }
                                match response.chunk().await {
                                    Ok(Some(bytes)) => {
                                        if first.len() < 16 {
                                            let take = (16 - first.len()).min(bytes.len());
                                            first.extend_from_slice(&bytes[..take]);
                                        }
                                        if let Err(e) = file.write_all(&bytes).await {
                                            stream_error = Some(format!("write: {e}"));
                                            break;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        stream_error = Some(format!("body: {e}"));
                                        break;
                                    }
                                }
                            }
                            match stream_error {
                                Some(err) if STOP.load(Ordering::Relaxed) => {
                                    let _ = tokio::fs::remove_file(&tmp_path).await;
                                    gate.on_failure();
                                    return stopped();
                                }
                                Some(err) => {
                                    let _ = tokio::fs::remove_file(&tmp_path).await;
                                    let d = backoff(attempt, None);
                                    gate.on_throttled(d);
                                    drop(permit);
                                    last_error = err;
                                    delay = d;
                                }
                                None => {
                                    if let Err(e) = file.flush().await {
                                        let _ = tokio::fs::remove_file(&tmp_path).await;
                                        gate.on_failure();
                                        return failed(format!("flush: {e}"));
                                    }
                                    drop(file);
                                    let ext = extension_for(content_type.as_deref(), &first);
                                    let final_path =
                                        dir.join(format!("{}.{}", page.filename, ext));
                                    match tokio::fs::rename(&tmp_path, &final_path).await {
                                        Ok(()) => {
                                            gate.on_success();
                                            return PageOutcome {
                                                chapter_id: chapter_id.clone(),
                                                index: page.index,
                                                result: PageResult::Done,
                                            };
                                        }
                                        Err(e) => {
                                            let _ =
                                                tokio::fs::remove_file(&tmp_path).await;
                                            gate.on_failure();
                                            return failed(format!("rename: {e}"));
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            gate.on_failure();
                            return failed(format!("create file: {e}"));
                        }
                    }
                } else {
                    let code = status.as_u16();
                    let retry_after = parse_retry_after(response.headers());
                    // Retryable: throttling and server/transient conditions.
                    // Everything else (404, 410, other 4xx) fails fast.
                    if code == 429 || code == 503 || code == 408 || (500..600).contains(&code) {
                        let d = backoff(attempt, retry_after);
                        gate.on_throttled(d);
                        drop(permit);
                        last_error = format!("HTTP {code}");
                        delay = d;
                    } else {
                        gate.on_failure();
                        return failed(format!("HTTP {code}"));
                    }
                }
            }
            Err(e) => {
                if STOP.load(Ordering::Relaxed) {
                    gate.on_failure();
                    return stopped();
                }
                let d = backoff(attempt, None);
                if e.is_timeout() || e.is_connect() {
                    gate.on_throttled(d);
                } else {
                    gate.on_failure();
                }
                drop(permit);
                last_error = format!("{e}");
                delay = d;
            }
        }

        if attempt >= max_attempts {
            return failed(last_error);
        }
        if !sleep_or_stopped(delay).await {
            return stopped();
        }
    }
    failed("download attempts exhausted".to_string())
}

async fn run(manifest_path: &str, progress_path: &str) -> String {
    let contents = match std::fs::read_to_string(manifest_path) {
        Ok(contents) => contents,
        Err(e) => return error_result(&format!("read manifest: {e}")),
    };
    let manifest: Manifest = match serde_json::from_str(&contents) {
        Ok(manifest) => manifest,
        Err(e) => return error_result(&format!("parse manifest: {e}")),
    };

    let client = get_client(&manifest);
    let global_sem = GLOBAL_SEM
        .get_or_init(|| {
            Arc::new(tokio::sync::Semaphore::new(manifest.global_limit.max(1)))
        })
        .clone();
    let config = Arc::new(Config {
        per_host_limit: manifest.per_host_limit,
        rate_per_host_per_sec: manifest.rate_per_host_per_sec,
        max_attempts: manifest.max_attempts,
    });

    let mut progress = Progress::default();
    let mut tasks = JoinSet::new();
    for chapter in &manifest.chapters {
        // One directory listing per chapter: resumed pages are skipped
        // without any network traffic.
        let existing = existing_bases(&chapter.dir);
        for page in &chapter.pages {
            progress.total_pages += 1;
            if existing.contains(&page.filename) {
                progress.done_pages += 1;
                progress.completed.push(ProgressEntry {
                    c: chapter.id.clone(),
                    p: page.index,
                });
            } else {
                tasks.spawn(download_page(
                    client.clone(),
                    config.clone(),
                    global_sem.clone(),
                    chapter.id.clone(),
                    PathBuf::from(&chapter.dir),
                    page.clone(),
                ));
            }
        }
    }
    write_progress(progress_path, &progress);

    // Collect outcomes as they finish; failures stay isolated to their
    // page/chapter and never abort the rest of the batch.
    let mut last_write = Instant::now();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(outcome) => match outcome.result {
                PageResult::Done => {
                    progress.done_pages += 1;
                    progress.completed.push(ProgressEntry {
                        c: outcome.chapter_id,
                        p: outcome.index,
                    });
                }
                PageResult::Failed(message) => {
                    progress.failed.push(FailureEntry {
                        c: outcome.chapter_id,
                        p: outcome.index,
                        e: message,
                    });
                }
                PageResult::Stopped => {
                    progress.stopped = true;
                }
            },
            Err(join_error) => {
                progress.failed.push(FailureEntry {
                    c: String::new(),
                    p: 0,
                    e: format!("page task failed: {join_error}"),
                });
            }
        }
        if last_write.elapsed() >= Duration::from_millis(200) {
            write_progress(progress_path, &progress);
            last_write = Instant::now();
        }
    }
    if STOP.load(Ordering::Relaxed) {
        progress.stopped = true;
    }
    write_progress(progress_path, &progress);
    serde_json::to_string(&progress).unwrap_or_else(|_| "{}".to_string())
}

/// Runs one manifest to completion on a fresh multi-thread Tokio runtime
/// and returns the final progress JSON (also written to `progress_path`).
pub fn download_manifest(manifest_path: &str, progress_path: &str) -> String {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => return error_result(&format!("runtime: {e}")),
    };
    runtime.block_on(run(manifest_path, progress_path))
}

// --- JNI boundary (called from eu.kanade.tachiyomi.data.download.RustDownloader) ---

use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jstring};
use jni::JNIEnv;

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeDownload(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    manifest_path: JString<'_>,
    progress_path: JString<'_>,
) -> jstring {
    let manifest_path: String = env
        .get_string(&manifest_path)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let progress_path: String = env
        .get_string(&progress_path)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A panic must never unwind across the JNI boundary.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        download_manifest(&manifest_path, &progress_path)
    }));
    let output = match result {
        Ok(output) => output,
        Err(_) => "{\"total_pages\":0,\"done_pages\":0,\"stopped\":true,\"completed\":[],\"failed\":[]}"
            .to_string(),
    };
    match env.new_string(output) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeRequestStop(
    _env: JNIEnv<'_>,
    _this: JObject<'_>,
    stop: jboolean,
) {
    STOP.store(stop != 0, Ordering::Relaxed);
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
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_static("7"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_static("99999"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(300)));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(parse_retry_after(&headers), None);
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
    fn extension_detection_mirrors_image_util() {
        assert_eq!(extension_for(Some("image/png"), b""), "png");
        assert_eq!(extension_for(Some("image/jpeg; charset=binary"), b""), "jpg");
        assert_eq!(extension_for(Some("application/octet-stream"), &[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(extension_for(None, b"RIFF....WEBP"), "webp");
        assert_eq!(extension_for(None, b"GIF89a"), "gif");
        assert_eq!(extension_for(None, b"unknown-bytes"), "jpg");
    }

    #[test]
    fn existing_bases_ignores_tmp_and_metadata() {
        let dir = std::env::temp_dir().join("komikku-downloader-test-bases");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        for name in ["000.jpg", "001.tmp", "002__001.webp", "ComicInfo.xml", ".nomedia"] {
            std::fs::write(dir.join(name), b"x").expect("write fixture");
        }
        let bases = existing_bases(dir.to_str().expect("utf8 path"));
        assert!(bases.contains("000"));
        assert!(bases.contains("002"));
        assert!(!bases.contains("001"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
