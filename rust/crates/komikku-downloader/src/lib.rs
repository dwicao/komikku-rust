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
//! This crate also hosts the JNI entry points for `komikku-archive`
//! (CBZ write/verify), `komikku-image` (header probes), `komikku-backup`
//! (gzip/protobuf validation), `komikku-domain` (batch chapter parsing)
//! and chapter diffs — all coarse-grained (paths/JSON in, small JSON out),
//! never per-page byte payloads across JNI.
//!
//! Built by GitHub CI for every Android ABI (see
//! `.github/scripts/build-rust-android.sh`); never built locally.

use komikku_network::{backoff, host_of, HostGate};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;

/// Process-wide cancellation token (komikku-core), flipped by Kotlin
/// pause/stop/clear through JNI.
static CANCEL: OnceLock<komikku_core::CancellationToken> = OnceLock::new();

fn cancellation() -> &'static komikku_core::CancellationToken {
    CANCEL.get_or_init(komikku_core::CancellationToken::new)
}

fn is_stopped() -> bool {
    cancellation().is_cancelled()
}
/// Per-host gates, shared across all concurrent chapter calls in the process.
/// The gate implementation itself lives in `komikku-network` (Phase 4).
static HOSTS: OnceLock<Mutex<HashMap<String, Arc<HostGate>>>> = OnceLock::new();
/// Global in-flight semaphore plus its current capacity, created from
/// the first call's `global_limit`.
static GLOBAL_SEM: OnceLock<Mutex<(Arc<tokio::sync::Semaphore>, usize)>> = OnceLock::new();

/// The process-wide global in-flight semaphore, resized when a later
/// batch asks for a different `global_limit` (the old `OnceLock` froze
/// the first batch's limit forever). Growing adds permits in place;
/// shrinking swaps in a fresh semaphore — pages already holding permits
/// on the old one finish against it, new pages use the new cap.
/// Capacity is tracked explicitly because `available_permits()` counts
/// only currently-free permits, not total capacity.
fn global_semaphore(limit: usize) -> Arc<tokio::sync::Semaphore> {
    let cell = GLOBAL_SEM
        .get_or_init(|| Mutex::new((Arc::new(tokio::sync::Semaphore::new(1)), 1)));
    let mut current = lock(cell);
    let target = limit.max(1);
    if current.1 < target {
        current.0.add_permits(target - current.1);
        current.1 = target;
    } else if current.1 > target {
        *current = (Arc::new(tokio::sync::Semaphore::new(target)), target);
    }
    current.0.clone()
}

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
    /// Optional path of the shared ETag/Last-Modified cache file. Empty
    /// (the old manifest shape) disables conditional requests entirely.
    #[serde(default)]
    etag_cache_path: String,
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

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Clone, Default)]
struct Progress {
    total_pages: usize,
    done_pages: usize,
    stopped: bool,
    completed: Vec<ProgressEntry>,
    failed: Vec<FailureEntry>,
    /// Terminal marker: set once, on the final snapshot only. Older
    /// Kotlin parsers ignore unknown fields, so this is safe to add.
    #[serde(default, skip_serializing_if = "is_false")]
    finished: bool,
}

/// Knobs shared by every page task of one `nativeDownload` call.
struct Config {
    per_host_limit: usize,
    rate_per_host_per_sec: f64,
    max_attempts: usize,
    etag_cache: Option<Arc<Mutex<komikku_network::ETagCache>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn get_gate(host: &str, initial_limit: usize, rate_per_sec: f64) -> Arc<HostGate> {
    let hosts = HOSTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock(hosts);
    let gate = map
        .entry(host.to_string())
        .or_insert_with(|| Arc::new(HostGate::new(initial_limit, rate_per_sec)))
        .clone();
    // Later batches may carry different settings (the Kotlin prefs are
    // user-tunable between runs): refresh the ceiling instead of
    // freezing the first batch's limit for the process lifetime.
    gate.set_limit(initial_limit);
    gate
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    // Only the delta-seconds form is parsed; the HTTP-date form falls back
    // to jittered backoff, which is still a safe reaction to throttling.
    let text = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    komikku_network::parse_retry_after_secs(text)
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
    } else if bytes.len() >= 12
        && bytes[..4] == [0x00, 0x00, 0x00, 0x0C]
        && &bytes[4..12] == b"JXL \x0D\x0A\x87\x0A"
    {
        // ISOBMFF container: 12-byte signature box (size=12, "JXL ", CRLF LF).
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

// --- In-memory progress registry (no disk I/O per tick) ---
//
// The bulk engine used to atomically rewrite the progress JSON file on
// every ~200 ms tick; with 100+ chapter queues that is constant flash
// writes for data Kotlin reads back milliseconds later. Snapshots now
// live in this bounded registry keyed by manifest path; Kotlin polls
// `nativePollProgress` and acks terminal snapshots so entries evict
// themselves. The progress file is still written once at start and
// once at completion as a crash/compat fallback.

struct RegisteredProgress {
    snapshot: Progress,
    finished: bool,
}

static PROGRESS_REGISTRY: OnceLock<Mutex<HashMap<String, RegisteredProgress>>> = OnceLock::new();
const PROGRESS_REGISTRY_CAP: usize = 32;

fn progress_registry() -> &'static Mutex<HashMap<String, RegisteredProgress>> {
    PROGRESS_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_progress(manifest_path: &str, progress: &Progress) {
    if manifest_path.is_empty() {
        return;
    }
    let registry = progress_registry();
    let mut map = lock(registry);
    if !map.contains_key(manifest_path) && map.len() >= PROGRESS_REGISTRY_CAP {
        // Evict finished entries first; if everything is still running,
        // drop one arbitrary entry rather than growing without bound.
        map.retain(|_, entry| !entry.finished);
        if map.len() >= PROGRESS_REGISTRY_CAP {
            if let Some(oldest) = map.keys().next().cloned() {
                map.remove(&oldest);
            }
        }
    }
    map.insert(
        manifest_path.to_string(),
        RegisteredProgress {
            snapshot: progress.clone(),
            finished: false,
        },
    );
}

fn update_progress(manifest_path: &str, progress: &Progress, finished: bool) {
    if manifest_path.is_empty() {
        return;
    }
    // The stored snapshot's own `finished` flag is authoritative for
    // pollers, so keep it in sync with the terminal marker here rather
    // than trusting every caller to set both.
    let mut snapshot = progress.clone();
    if finished {
        snapshot.finished = true;
    }
    let registry = progress_registry();
    let mut map = lock(registry);
    match map.get_mut(manifest_path) {
        Some(entry) => {
            entry.snapshot = snapshot;
            entry.finished = finished;
        }
        None => {
            map.insert(
                manifest_path.to_string(),
                RegisteredProgress { snapshot, finished },
            );
        }
    }
}

/// Clones the current snapshot. When `ack` is set and the snapshot is
/// terminal, the entry is evicted after cloning so the registry cannot
/// leak finished jobs.
fn poll_progress(manifest_path: &str, ack: bool) -> Option<Progress> {
    let registry = progress_registry();
    let mut map = lock(registry);
    let entry = map.get(manifest_path)?;
    let snapshot = entry.snapshot.clone();
    if ack && entry.finished {
        map.remove(manifest_path);
    }
    Some(snapshot)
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

/// Sleeps in short slices so a pause/stop interrupts backoff promptly.
/// Returns `false` when stopped.
async fn sleep_or_stopped(duration: Duration) -> bool {
    cancellation().sleep_or_cancelled(duration).await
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
    let max_attempts = config.max_attempts.max(1) as u32;

    for attempt in 1..=max_attempts {
        if is_stopped() {
            return stopped();
        }
        let gate = get_gate(
            &host_of(&page.url),
            config.per_host_limit,
            config.rate_per_host_per_sec,
        );
        if !gate.acquire(cancellation()).await {
            return stopped();
        }
        // Global permit, acquired with a stop-aware wait: a paused engine
        // must not leave tasks parked on the semaphore forever.
        let permit = loop {
            if is_stopped() {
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
        // `run()` already skipped existing pages on startup, so reaching
        // here means there is no local copy to revalidate against — avoid
        // sending conditional headers that would fail with a bare 304.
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
        let send_result = tokio::select! {
            biased;
            _ = cancellation().cancelled() => {
                gate.on_failure();
                return stopped();
            }
            result = builder.send() => result,
        };
        match send_result {
            Ok(mut response) => {
                let status = response.status();
                if status.is_success() {
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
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
                    let tmp_path = dir.join(format!("{}.tmp", page.filename));
                    match tokio::fs::File::create(&tmp_path).await {
                        Ok(mut file) => {
                            let mut first: Vec<u8> = Vec::new();
                            let mut stream_error: Option<String> = None;
                            const WRITE_BUF_CAP: usize = 128 * 1024;
                            let mut write_buf = Vec::with_capacity(WRITE_BUF_CAP);
                            loop {
                                if is_stopped() {
                                    stream_error = Some("stopped".to_string());
                                    break;
                                }
                                let chunk_result = tokio::select! {
                                    biased;
                                    _ = cancellation().cancelled() => {
                                        stream_error = Some("stopped".to_string());
                                        break;
                                    }
                                    result = response.chunk() => result,
                                };
                                match chunk_result {
                                    Ok(Some(bytes)) => {
                                        if first.len() < 16 {
                                            let take = (16 - first.len()).min(bytes.len());
                                            first.extend_from_slice(&bytes[..take]);
                                        }
                                        if bytes.len() >= WRITE_BUF_CAP {
                                            if !write_buf.is_empty() {
                                                if let Err(e) = file.write_all(&write_buf).await {
                                                    stream_error = Some(format!("write: {e}"));
                                                    break;
                                                }
                                                write_buf.clear();
                                            }
                                            if let Err(e) = file.write_all(&bytes).await {
                                                stream_error = Some(format!("write: {e}"));
                                                break;
                                            }
                                        } else {
                                            if write_buf.len() + bytes.len() > WRITE_BUF_CAP {
                                                if let Err(e) = file.write_all(&write_buf).await {
                                                    stream_error = Some(format!("write: {e}"));
                                                    break;
                                                }
                                                write_buf.clear();
                                            }
                                            write_buf.extend_from_slice(&bytes);
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        stream_error = Some(format!("body: {e}"));
                                        break;
                                    }
                                }
                            }
                            if stream_error.is_none() && !write_buf.is_empty() {
                                if let Err(e) = file.write_all(&write_buf).await {
                                    stream_error = Some(format!("write: {e}"));
                                }
                            }
                            match stream_error {
                                Some(err) if is_stopped() => {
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
                                            if let Some(cache) = &config.etag_cache {
                                                lock(cache).put(
                                                    &page.url,
                                                    resp_etag.as_deref().unwrap_or(""),
                                                    resp_last_modified.as_deref().unwrap_or(""),
                                                );
                                            }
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
                    if code == 304 {
                        // Conditional request matched. Only usable when the
                        // page bytes are already on disk (e.g. another task
                        // or chapter fetched the same URL first); otherwise
                        // there is nothing to show, so fail this page fast
                        // instead of pretending it downloaded.
                        let dir_text = dir.to_str().unwrap_or("");
                        if existing_bases(dir_text).contains(&page.filename) {
                            gate.on_success();
                            return PageOutcome {
                                chapter_id: chapter_id.clone(),
                                index: page.index,
                                result: PageResult::Done,
                            };
                        }
                        gate.on_failure();
                        return failed("HTTP 304 without local copy".to_string());
                    }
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
                if is_stopped() {
                    gate.on_failure();
                    return stopped();
                }
                if komikku_network::is_certificate_error(&e) {
                    // Self-signed/unknown-issuer hosts will never verify
                    // against webpki roots; fail this page immediately
                    // (TLS verification is never relaxed — Kotlin shows
                    // the failure like any other page error).
                    gate.on_failure();
                    return failed(format!("tls: {e}"));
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

    // One shared reqwest pool for bulk downloads AND reader fetches
    // (komikku-network::shared_client): same TLS roots, same keep-alive
    // connections, same per-host gates. The old private CLIENT singleton
    // duplicated all of that per process.
    let client = komikku_network::shared_client(8);
    // Global cap follows the current settings instead of freezing at the
    // first batch: active sources x per-source limit, clamped by the
    // manifest's global_limit (komikku_network::update_concurrency).
    // Manifests carry exactly one chapter; Kotlin launches batches
    // concurrently, so the active-source estimate is recovered from the
    // manifest's own limits (global = sources x per-source in Kotlin).
    let active_sources = if manifest.per_host_limit > 0 {
        (manifest.global_limit / manifest.per_host_limit).max(1)
    } else {
        1
    };
    let global_limit = komikku_network::update_concurrency(
        active_sources,
        manifest.per_host_limit,
        manifest.global_limit,
    );
    let global_sem = global_semaphore(global_limit);
    // One shared validator cache for downloads and reader fetches (the
    // downloader previously loaded its own instance from the same file,
    // racing the reader's instance on every save).
    let etag_cache = fetch_etag_cache(&manifest.etag_cache_path).cloned();
    let config = Arc::new(Config {
        per_host_limit: manifest.per_host_limit,
        rate_per_host_per_sec: manifest.rate_per_host_per_sec,
        max_attempts: manifest.max_attempts,
        etag_cache,
    });

    let mut progress = Progress::default();
    register_progress(manifest_path, &progress);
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
            // In-memory only: Kotlin polls `nativePollProgress`. The
            // file is deliberately not rewritten per tick any more.
            update_progress(manifest_path, &progress, false);
            last_write = Instant::now();
        }
    }
    if is_stopped() {
        progress.stopped = true;
    }
    // Persist validators once per batch (atomic tmp+rename inside save).
    if let Some(cache) = &config.etag_cache {
        lock(cache).save(Path::new(&manifest.etag_cache_path));
    }
    progress.finished = true;
    write_progress(progress_path, &progress);
    update_progress(manifest_path, &progress, true);
    serde_json::to_string(&progress).unwrap_or_else(|_| "{}".to_string())
}

/// Runs one manifest to completion on the shared komikku-core Tokio
/// runtime and returns the final progress JSON (also written to
/// `progress_path`). Concurrent Kotlin chapter calls block concurrently
/// on the same runtime; cancellation goes through the shared token.
pub fn download_manifest(manifest_path: &str, progress_path: &str) -> String {
    komikku_core::init_logging();
    // Do NOT unconditionally call cancellation().reset() here: when two
    // chapters run concurrently and the user hits Pause right as chapter B
    // starts on an IO thread, resetting here would silently un-cancel
    // chapter A. Kotlin explicitly calls requestStop(false) on user resume.
    log::info!("rust download batch starting: manifest={manifest_path}");
    let started = Instant::now();
    let result = komikku_core::shared_runtime().block_on(run(manifest_path, progress_path));
    log::info!(
        "rust download batch finished in {} ms",
        started.elapsed().as_millis()
    );
    result
}

/// Library entry point: installs the logcat logger exactly once at load
/// time (instead of only inside the first bulk download), so every FFI
/// path logs consistently from the first call. Returns the JNI version
/// the caller should negotiate for.
#[no_mangle]
pub extern "system" fn JNI_OnLoad(
    _vm: jni::JavaVM,
    _reserved: *mut std::ffi::c_void,
) -> jint {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        komikku_core::init_logging();
    }));
    jni::sys::JNI_VERSION_1_6
}

// --- JNI boundary (called from eu.kanade.tachiyomi.data.download.RustDownloader) ---

use jni::objects::{JByteArray, JObject, JString};
use jni::sys::{jboolean, jbyte, jbyteArray, jdoubleArray, jint, jlong, jlongArray, jstring};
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
    if stop != 0 {
        cancellation().cancel();
    } else {
        cancellation().reset();
    }
}

fn jni_string_arg(env: &mut JNIEnv<'_>, value: &JString<'_>) -> String {
    env.get_string(value)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn jni_string_result(env: &mut JNIEnv<'_>, output: String) -> jstring {
    match env.new_string(output) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

const JNI_PANIC_JSON: &str = "{\"ok\":false,\"error\":\"panic\"}";

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeProbeImage(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match komikku_image::probe_path(Path::new(&path)) {
            Some(info) => {
                let plan = komikku_image::plan_split(
                    &info,
                    komikku_image::DEFAULT_OPTIMAL_PART_HEIGHT,
                );
                serde_json::json!({
                    "ok": true,
                    "format": info.format,
                    "width": info.width,
                    "height": info.height,
                    "animated": info.animated,
                    "needs_split": plan.needs_split,
                    "suggested_parts": plan.parts.len(),
                })
                .to_string()
            }
            None => "{\"ok\":false}".to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeArchiveDir(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    dir: JString<'_>,
    out_cbz: JString<'_>,
) -> jstring {
    let dir = jni_string_arg(&mut env, &dir);
    let out_cbz = jni_string_arg(&mut env, &out_cbz);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Scoped token: archiving is a post-download unit of work, never
        // cancelled by download pause/stop. The token drops with this
        // call (RAII), so no registry entry can leak.
        let scoped = komikku_core::CancellationToken::new();
        match komikku_archive::archive_chapter_dir(Path::new(&dir), Path::new(&out_cbz), &scoped) {
            Ok(stats) => serde_json::json!({
                "ok": true,
                "entries": stats.entries,
                "bytes": stats.bytes_written,
                "source_bytes": stats.source_bytes,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeVerifyCbz(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let scoped = komikku_core::CancellationToken::new();
        match komikku_archive::verify_cbz(Path::new(&path), &scoped) {
            Ok(report) => serde_json::json!({
                "ok": true,
                "entries": report.entries,
                "ok_entries": report.ok_entries,
                "bad": report.bad_entries,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeValidateBackup(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let scoped = komikku_core::CancellationToken::new();
        match komikku_backup::validate_backup(Path::new(&path), &scoped) {
            Ok(report) => serde_json::json!({
                "ok": true,
                "valid": report.valid,
                "gzip_ok": report.gzip_ok,
                "decompressed_bytes": report.decompressed_bytes,
                "protobuf_fields": report.protobuf_fields,
                "error": report.error,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

#[cfg(unix)]
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeValidateBackupFd(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    fd: i32,
) -> jstring {
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let scoped = komikku_core::CancellationToken::new();
        match komikku_backup::validate_backup_fd(fd, &scoped) {
            Ok(report) => serde_json::json!({
                "ok": true,
                "valid": report.valid,
                "gzip_ok": report.gzip_ok,
                "decompressed_bytes": report.decompressed_bytes,
                "protobuf_fields": report.protobuf_fields,
                "error": report.error,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Total size of a directory tree in bytes (-1 when Rust is unavailable
/// is handled Kotlin-side; a missing/unreadable path reports 0 here and
/// the Kotlin fallback treats 0-with-error the same as the recursive
/// walk would, so callers only fast-path positive results when the
/// directory exists).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeDirSize(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
) -> i64 {
    let path = jni_string_arg(&mut env, &path);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if path.is_empty() {
            return -1i64;
        }
        komikku_archive::dir_total_size(Path::new(&path)) as i64
    }));
    result.unwrap_or(-1)
}

#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeDiffChapterUrls(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    existing_json: JString<'_>,
    fetched_json: JString<'_>,
) -> jstring {
    let existing_json = jni_string_arg(&mut env, &existing_json);
    let fetched_json = jni_string_arg(&mut env, &fetched_json);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let existing: Vec<String> = match serde_json::from_str(&existing_json) {
            Ok(value) => value,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": e.to_string()}).to_string();
            }
        };
        let fetched: Vec<String> = match serde_json::from_str(&fetched_json) {
            Ok(value) => value,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": e.to_string()}).to_string();
            }
        };
        let diff = komikku_network::diff_chapter_urls(&existing, &fetched);
        serde_json::json!({
            "ok": true,
            "new": diff.new_urls,
            "removed": diff.removed_urls,
        })
        .to_string()
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Batch chapter-number parsing for the domain bridge
/// (`tachiyomi.domain.chapter.service.RustChapterRecognition`).
/// Request: `[{"t": title, "n": name, "k": knownOrNull}, ...]`.
/// Response: a JSON array of numbers in request order (`[]` on bad input,
/// which the Kotlin caller treats as "fall back to the Kotlin parser").
#[no_mangle]
pub extern "system" fn Java_tachiyomi_domain_chapter_service_RustChapterRecognition_nativeParseChapterNumbers(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    request_json: JString<'_>,
) -> jstring {
    let request_json = jni_string_arg(&mut env, &request_json);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[derive(Deserialize)]
        struct ChapterParseRequest {
            t: String,
            n: String,
            k: Option<f64>,
        }
        let requests: Vec<ChapterParseRequest> = match serde_json::from_str(&request_json) {
            Ok(value) => value,
            Err(_) => return "[]".to_string(),
        };
        let values: Vec<f64> = requests
            .iter()
            .map(|request| {
                komikku_domain::parse_chapter_number(&request.t, &request.n, request.k)
            })
            .collect();
        serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string())
    }))
    .unwrap_or_else(|_| "[]".to_string());
    jni_string_result(&mut env, output)
}

// --- Binary FFI fast paths (Phase 9) + online-reader fetch (Phase 10) ---
//
// Byte arrays cross JNI exactly once per coarse call (bulk payloads in,
// compact results out); no per-item calls, no image bytes over JNI.

fn jni_byte_array_arg(env: &mut JNIEnv<'_>, array: &JByteArray<'_>) -> Option<Vec<u8>> {
    let len = env.get_array_length(array).ok()? as usize;
    if len == 0 {
        return Some(Vec::new());
    }
    let mut buf = vec![0u8; len];
    // SAFETY: jbyte is i8 and u8/i8 share size/alignment; `buf` is
    // exclusively owned and overwritten by get_byte_array_region.
    let signed: &mut [jbyte] =
        unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut jbyte, len) };
    env.get_byte_array_region(array, 0, signed).ok()?;
    Some(buf)
}

fn jni_byte_array_result(env: &mut JNIEnv<'_>, bytes: &[u8]) -> jbyteArray {
    match env.new_byte_array(bytes.len() as jint) {
        Ok(array) => {
            if !bytes.is_empty() {
                // SAFETY: jbyte is i8 and u8/i8 share size/alignment; the
                // slice is only read by the region copy and `bytes`
                // outlives this call. Avoids a full Vec<jbyte> clone of
                // every payload crossing JNI.
                let signed: &[jbyte] =
                    unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const jbyte, bytes.len()) };
                let _ = env.set_byte_array_region(&array, 0, signed);
            }
            array.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

fn jni_long_array_result(env: &mut JNIEnv<'_>, values: &[i64]) -> jlongArray {
    match env.new_long_array(values.len() as jint) {
        Ok(array) => {
            if !values.is_empty() {
                let _ = env.set_long_array_region(&array, 0, values);
            }
            array.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

fn jni_double_array_result(env: &mut JNIEnv<'_>, values: &[f64]) -> jdoubleArray {
    match env.new_double_array(values.len() as jint) {
        Ok(array) => {
            if !values.is_empty() {
                let _ = env.set_double_array_region(&array, 0, values);
            }
            array.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Binary chapter-parse twin of `nativeParseChapterNumbers` (declared on
/// `RustChapterRecognition`). Returns the numbers as a primitive
/// `double[]` directly (no ByteArray wrapper to allocate/decode on the
/// Kotlin side); null on any decode failure so Kotlin falls back to the
/// JSON bridge / Kotlin parser.
#[no_mangle]
pub extern "system" fn Java_tachiyomi_domain_chapter_service_RustChapterRecognition_nativeParseChapterNumbersBinary(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    request: JByteArray<'_>,
) -> jdoubleArray {
    let bytes = jni_byte_array_arg(&mut env, &request);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let items = komikku_domain::binary::decode_chapter_parse_request_borrowed(&bytes)?;
        let mut last_title: Option<&str> = None;
        let mut last_title_lower = String::new();
        let mut out = Vec::with_capacity(items.len());
        for item in &items {
            if last_title != Some(item.title) {
                last_title_lower = if item.title.is_ascii() {
                    item.title.to_ascii_lowercase()
                } else {
                    item.title.to_lowercase()
                };
                last_title = Some(item.title);
            }
            out.push(komikku_domain::parse_chapter_number_with_lower_title(
                &last_title_lower,
                item.name,
                item.known,
            ));
        }
        Some(out)
    }))
    .unwrap_or(None);
    match output {
        Some(values) => jni_double_array_result(&mut env, &values),
        None => std::ptr::null_mut(),
    }
}

/// Binary chapter-URL diff twin of `nativeDiffChapterUrls`.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeDiffChapterUrlsBinary(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    request: JByteArray<'_>,
) -> jbyteArray {
    let bytes = jni_byte_array_arg(&mut env, &request);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let (existing, fetched) = komikku_domain::binary::decode_diff_request(&bytes)?;
        let diff = komikku_network::diff_chapter_urls(&existing, &fetched);
        Some(komikku_domain::binary::encode_diff_response(
            &diff.new_urls,
            &diff.removed_urls,
        ))
    }))
    .unwrap_or(None);
    match output {
        Some(bytes) => jni_byte_array_result(&mut env, &bytes),
        None => std::ptr::null_mut(),
    }
}

fn lib_index_lock() -> std::sync::MutexGuard<'static, komikku_domain::library_index::LibraryIndex> {
    komikku_domain::library_index::shared_index()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Bulk snapshot sync for the in-memory library index. Returns 1 on
/// success, 0 when Kotlin must fall back to its own search pipeline.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeLibIndexSync(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    payload: JByteArray<'_>,
) -> jint {
    let bytes = jni_byte_array_arg(&mut env, &payload);
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let entries = komikku_domain::library_index::decode_entries(&bytes)?;
        lib_index_lock().replace_all(entries);
        Some(())
    }))
    .unwrap_or(None);
    if ok.is_some() { 1 } else { 0 }
}

/// Incremental upsert for the library index (same entry codec as sync).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeLibIndexUpsert(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    payload: JByteArray<'_>,
) -> jint {
    let bytes = jni_byte_array_arg(&mut env, &payload);
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let entries = komikku_domain::library_index::decode_entries(&bytes)?;
        lib_index_lock().upsert(entries);
        Some(())
    }))
    .unwrap_or(None);
    if ok.is_some() { 1 } else { 0 }
}

/// Incremental delete for the library index (ids codec).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeLibIndexDelete(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    payload: JByteArray<'_>,
) -> jint {
    let bytes = jni_byte_array_arg(&mut env, &payload);
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let ids = komikku_domain::library_index::decode_ids(&bytes)?;
        lib_index_lock().delete(&ids);
        Some(())
    }))
    .unwrap_or(None);
    if ok.is_some() { 1 } else { 0 }
}

/// Library-index search: binary request in, primitive `long[]` of
/// ordered manga ids out (no intermediate ByteArray encode/decode).
/// Null when the index was never synced (Kotlin falls back).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeLibIndexSearch(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    payload: JByteArray<'_>,
) -> jlongArray {
    let bytes = jni_byte_array_arg(&mut env, &payload);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let bytes = bytes?;
        let request = komikku_domain::library_index::decode_search_request(&bytes)?;
        let index = lib_index_lock();
        if index.is_empty() {
            return None;
        }
        Some(index.search(
            &request.query,
            request.sort_mode,
            request.unread_only,
            request.category_id,
            request.source_id,
            request.flags_mask,
        ))
    }))
    .unwrap_or(None);
    match output {
        Some(ids) => jni_long_array_result(&mut env, &ids),
        None => std::ptr::null_mut(),
    }
}

static FETCH_ETAG_CACHE: OnceLock<Arc<Mutex<komikku_network::ETagCache>>> = OnceLock::new();

/// In-flight online-reader fetch tokens, keyed by the caller-composed
/// request id (`(generation << 32) | (page + 1)`, 0 = untracked).
/// Kotlin cancels by id or by whole generation when the reader jumps
/// chapters/pages, aborting HTTP streams immediately and freeing
/// per-host gate slots. Tokens are removed when their fetch finishes,
/// so the map stays bounded by genuinely in-flight requests.
static FETCH_TOKENS: OnceLock<Mutex<HashMap<jlong, komikku_core::CancellationToken>>> =
    OnceLock::new();
/// Bounded tombstone set so a cancel that arrives BEFORE `nativeFetchToFile`
/// enters on the IO thread still cancels the fetch instead of being lost.
static CANCELLED_FETCH_IDS: OnceLock<Mutex<std::collections::VecDeque<jlong>>> = OnceLock::new();
const MAX_CANCELLED_FETCH_IDS: usize = 512;

fn fetch_tokens() -> &'static Mutex<HashMap<jlong, komikku_core::CancellationToken>> {
    FETCH_TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cancelled_fetch_ids() -> &'static Mutex<std::collections::VecDeque<jlong>> {
    CANCELLED_FETCH_IDS.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

fn fetch_token(request_id: jlong) -> komikku_core::CancellationToken {
    if request_id == 0 {
        return komikku_core::CancellationToken::new();
    }
    let pre_cancelled = {
        let mut dead = lock(cancelled_fetch_ids());
        if let Some(pos) = dead.iter().position(|id| *id == request_id) {
            dead.remove(pos);
            true
        } else {
            false
        }
    };
    let token = komikku_core::CancellationToken::new();
    if pre_cancelled {
        token.cancel();
        return token;
    }
    let mut map = lock(fetch_tokens());
    map.entry(request_id).or_insert_with(|| token.clone()).clone()
}

fn remove_fetch_token(request_id: jlong) {
    if request_id == 0 {
        return;
    }
    let mut map = lock(fetch_tokens());
    map.remove(&request_id);
}

struct FetchTokenGuard(jlong);

impl Drop for FetchTokenGuard {
    fn drop(&mut self) {
        remove_fetch_token(self.0);
    }
}

fn cancel_fetch(request_id: jlong) {
    if request_id == 0 {
        return;
    }
    let removed = {
        let mut map = lock(fetch_tokens());
        map.remove(&request_id)
    };
    if let Some(token) = removed {
        token.cancel();
    } else {
        let mut dead = lock(cancelled_fetch_ids());
        while dead.len() >= MAX_CANCELLED_FETCH_IDS {
            dead.pop_front();
        }
        dead.push_back(request_id);
    }
}

fn cancel_fetch_generation(generation: jlong) {
    let tokens = fetch_tokens();
    let mut map = lock(tokens);
    let stale: Vec<jlong> = map
        .keys()
        .filter(|id| *id >> 32 == generation)
        .copied()
        .collect();
    for id in stale {
        if let Some(token) = map.remove(&id) {
            token.cancel();
        }
    }
}

fn fetch_etag_cache(path: &str) -> Option<&'static Arc<Mutex<komikku_network::ETagCache>>> {
    if path.is_empty() {
        return None;
    }
    Some(FETCH_ETAG_CACHE.get_or_init(|| {
        Arc::new(Mutex::new(komikku_network::ETagCache::load(Path::new(path))))
    }))
}

/// Last flush time of the shared reader ETag cache; saves are debounced
/// to at most one full TSV rewrite per 30 s (bulk batches still flush at
/// batch end in `run`). In-memory validators are always up to date.
static FETCH_ETAG_LAST_SAVE: OnceLock<Mutex<Instant>> = OnceLock::new();

fn save_fetch_etag_debounced(
    cache: &Arc<Mutex<komikku_network::ETagCache>>,
    path: &Path,
) {
    let cell = FETCH_ETAG_LAST_SAVE.get_or_init(|| Mutex::new(Instant::now() - Duration::from_secs(3600)));
    let should_save = {
        let mut last = lock(cell);
        if last.elapsed() >= Duration::from_secs(30) {
            *last = Instant::now();
            true
        } else {
            false
        }
    };
    if !should_save {
        return;
    }
    // Snapshot & release the mutex BEFORE doing synchronous disk I/O so
    // concurrent downloads and reader fetches are never stalled.
    let snapshot = {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        guard.snapshot_tsv_if_dirty()
    };
    if let Some(tsv) = snapshot {
        komikku_network::ETagCache::write_tsv_atomic(path, &tsv);
    }
}

fn host_gate_for(host: &str, limit: usize, rate_per_sec: f64) -> Arc<HostGate> {
    let hosts = HOSTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = hosts.lock().unwrap_or_else(|p| p.into_inner());
    let gate = guard
        .entry(host.to_string())
        .or_insert_with(|| Arc::new(HostGate::new(limit.max(1), rate_per_sec)))
        .clone();
    gate.set_limit(limit);
    gate
}

/// Streaming single-page fetch for the online reader fast path: downloads
/// `url` straight to `dest_path` (tmp + atomic rename inside
/// `komikku-network`), reusing the downloader's per-host gates and the
/// shared conditional-request cache. `headers_json` is a JSON array of
/// `[name, value]` pairs resolved by Kotlin (source headers + WebView /
/// CookieManager cookies). Returns small JSON; body bytes never cross JNI.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeFetchToFile(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    url: JString<'_>,
    dest_path: JString<'_>,
    headers_json: JString<'_>,
    etag_cache_path: JString<'_>,
    per_host_limit: jint,
    rate_per_host_per_sec: jni::sys::jdouble,
    request_id: jlong,
) -> jstring {
    let url = jni_string_arg(&mut env, &url);
    let dest_path = jni_string_arg(&mut env, &dest_path);
    let headers_json = jni_string_arg(&mut env, &headers_json);
    let etag_cache_path = jni_string_arg(&mut env, &etag_cache_path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let headers: Vec<(String, String)> =
            serde_json::from_str(&headers_json).unwrap_or_default();
        let cache = fetch_etag_cache(&etag_cache_path);
        let host = komikku_network::host_of(&url);
        let gate = host_gate_for(&host, per_host_limit.max(1) as usize, rate_per_host_per_sec);
        let token = fetch_token(request_id);
        let _token_guard = FetchTokenGuard(request_id);
        let runtime = komikku_core::foreground_runtime();
        let result = runtime.block_on(komikku_network::fetch_to_file(
            &komikku_network::shared_client(8),
            &url,
            &headers,
            Path::new(&dest_path),
            cache,
            Some(&gate),
            &token,
            &komikku_network::FetchOptions::default(),
        ));
        drop(_token_guard);
        match result {
            Ok(outcome) => {
                if let Some(cache) = cache {
                    if !etag_cache_path.is_empty() {
                        save_fetch_etag_debounced(cache, Path::new(&etag_cache_path));
                    }
                }
                serde_json::json!({
                    "ok": true,
                    "status": outcome.status,
                    "bytes": outcome.bytes_written,
                    "from304": outcome.from_cache_304,
                })
                .to_string()
            }
            Err(e) => {
                if matches!(e, komikku_network::FetchError::Tls(_)) {
                    // Typed TLS signal: Kotlin delegates to OkHttp (LAN
                    // self-signed servers etc.) instead of failing.
                    serde_json::json!({"ok": false, "tlsError": true, "error": e.to_string()})
                        .to_string()
                } else {
                    serde_json::json!({"ok": false, "error": e.to_string()}).to_string()
                }
            }
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Cancels one in-flight online-reader fetch (fast scroll / page jump).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeCancelFetch(
    _env: JNIEnv<'_>,
    _this: JObject<'_>,
    request_id: jlong,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cancel_fetch(request_id);
    }));
}

/// Cancels every in-flight fetch of one reader generation (chapter switch).
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeCancelFetchGeneration(
    _env: JNIEnv<'_>,
    _this: JObject<'_>,
    generation: jlong,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cancel_fetch_generation(generation);
    }));
}

/// Warms both shared HTTP clients (incl. TLS root stores) on background
/// threads so the first online page / bulk download does not stall.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeWarmupClient(
    _env: JNIEnv<'_>,
    _this: JObject<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        komikku_network::warmup_shared_client();
    }));
}

/// Polls the in-memory bulk-download progress snapshot for one manifest
/// (same JSON shape as the progress file). Returns `{}` when unknown so
/// Kotlin falls back to reading the file. `ack` evicts terminal entries.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativePollProgress(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    manifest_path: JString<'_>,
    ack: jboolean,
) -> jstring {
    let manifest_path = jni_string_arg(&mut env, &manifest_path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match poll_progress(&manifest_path, ack != 0) {
            Some(snapshot) => serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string()),
            None => "{}".to_string(),
        }
    }))
    .unwrap_or_else(|_| "{}".to_string());
    jni_string_result(&mut env, output)
}

// --- Archive fast path (Phase 8) + optimizer/thumbnail (Phase 11) JNI ---

/// Binary batch listing of a CBZ from the cached central directory:
/// version u8 (=1), count u32, then per entry: name (u32-prefixed
/// UTF-8), method u16, flags u8 (bit 0 = stored, bit 1 = encrypted),
/// data_offset i64, compressed_size u32, uncompressed_size u32,
/// crc32 u32. One JNI call per chapter open replaces per-page JSON
/// roundtrips; STORE data_offset/length let Kotlin slice-read pages
/// straight from the file (zero temp-file extraction). Null on error.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeListCbzEntriesBinary(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
) -> jbyteArray {
    let path = jni_string_arg(&mut env, &path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let entries = komikku_archive::batch_list_cbz(Path::new(&path)).ok()?;
        let mut writer = komikku_domain::binary::Writer::new();
        writer.u8(1);
        writer.u32(entries.len() as u32);
        for entry in &entries {
            writer.string(&entry.name);
            writer.u16(entry.method);
            let mut flags = 0u8;
            if entry.stored {
                flags |= 1;
            }
            if entry.encrypted {
                flags |= 2;
            }
            writer.u8(flags);
            writer.i64(entry.data_offset as i64);
            writer.u32(entry.compressed_size);
            writer.u32(entry.uncompressed_size);
            writer.u32(entry.crc32);
        }
        Some(writer.into_vec())
    }))
    .unwrap_or(None);
    match output {
        Some(bytes) => jni_byte_array_result(&mut env, &bytes),
        None => std::ptr::null_mut(),
    }
}

/// CRC-verified fast extraction of one STORE entry to `dest_path`.
/// `fast: false` means "not a stored entry, use the regular reader".
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeExtractStoredEntry(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
    entry_name: JString<'_>,
    dest_path: JString<'_>,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let entry_name = jni_string_arg(&mut env, &entry_name);
    let dest_path = jni_string_arg(&mut env, &dest_path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let scoped = komikku_core::CancellationToken::new();
        match komikku_archive::extract_stored_entry(Path::new(&path), &entry_name, Path::new(&dest_path), &scoped) {
            Ok(Some(bytes)) => {
                serde_json::json!({"ok": true, "fast": true, "bytes": bytes}).to_string()
            }
            Ok(None) => "{\"ok\":true,\"fast\":false}".to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Warms the central-directory cache and the OS page cache for the next
/// few entries (reader prefetch). `names_json` is a JSON string array.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativePrefetchCbz(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
    names_json: JString<'_>,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let names_json = jni_string_arg(&mut env, &names_json);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let names: Vec<String> = serde_json::from_str(&names_json).unwrap_or_default();
        let warmed = komikku_archive::prefetch_entries(Path::new(&path), &names);
        serde_json::json!({"ok": true, "warmed": warmed}).to_string()
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Offline CBZ optimizer (user-triggered): crop and/or WebP transcode
/// image entries, STORE-repack, CRC-verify, atomic rename. The original
/// archive is untouched on any failure. `webp_quality < 0` disables
/// transcoding.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeOptimizeCbz(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    path: JString<'_>,
    crop_margins: jboolean,
    webp_quality: jint,
) -> jstring {
    let path = jni_string_arg(&mut env, &path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let options = komikku_archive::OptimizeOptions {
            crop_margins: crop_margins != 0,
            webp_quality: if webp_quality >= 0 {
                Some(webp_quality.clamp(1, 100) as u8)
            } else {
                None
            },
        };
        let scoped = komikku_core::CancellationToken::new();
        match komikku_archive::optimize_cbz(Path::new(&path), &options, &scoped) {
            Ok(report) => serde_json::json!({
                "ok": true,
                "entries": report.entries,
                "processed": report.processed,
                "skipped": report.skipped,
                "before": report.bytes_before,
                "after": report.bytes_after,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
}

/// Cover thumbnail generation outside the JVM heap (Phase 11). Writes
/// `dst_path` atomically; `ok: false` means Kotlin keeps its own cover
/// loading path for this source.
#[no_mangle]
pub extern "system" fn Java_eu_kanade_tachiyomi_data_download_RustDownloader_nativeMakeThumbnail(
    mut env: JNIEnv<'_>,
    _this: JObject<'_>,
    src_path: JString<'_>,
    dst_path: JString<'_>,
    max_width: jint,
    max_height: jint,
) -> jstring {
    let src_path = jni_string_arg(&mut env, &src_path);
    let dst_path = jni_string_arg(&mut env, &dst_path);
    let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match komikku_image::make_thumbnail_from_file(
            Path::new(&src_path),
            Path::new(&dst_path),
            max_width.max(1) as u32,
            max_height.max(1) as u32,
        ) {
            Ok(report) => serde_json::json!({
                "ok": true,
                "width": report.width,
                "height": report.height,
                "bytes": report.bytes,
            })
            .to_string(),
            Err(e) => serde_json::json!({"ok": false, "error": e}).to_string(),
        }
    }))
    .unwrap_or_else(|_| JNI_PANIC_JSON.to_string());
    jni_string_result(&mut env, output)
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
    fn sniff_extension_detects_isobmff_jxl_brand() {
        // ISOBMFF: box size (4 bytes) + "JXL " major brand + signature.
        // The old compare against b"JXL    " (space-padded) never matched.
        let mut jxl = vec![0, 0, 0, 12];
        jxl.extend_from_slice(b"JXL ");
        jxl.extend_from_slice(&[0x0D, 0x0A, 0x87, 0x0A]);
        assert_eq!(sniff_extension(&jxl), Some("jxl"));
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

    #[test]
    fn progress_registry_poll_ack_and_unknown() {
        let path = "test-manifest-progress.json";
        assert!(poll_progress(path, false).is_none());
        let mut progress = Progress::default();
        progress.total_pages = 10;
        register_progress(path, &progress);
        progress.done_pages = 4;
        update_progress(path, &progress, false);
        let snapshot = poll_progress(path, false).expect("registered");
        assert_eq!(snapshot.done_pages, 4);
        assert!(!snapshot.finished);
        // Non-terminal ack must not evict.
        assert!(poll_progress(path, true).is_some());
        update_progress(path, &progress, true);
        let terminal = poll_progress(path, true).expect("terminal snapshot");
        assert!(terminal.finished);
        // Terminal ack evicts: the next poll falls back to the file.
        assert!(poll_progress(path, false).is_none());
    }

    #[test]
    fn progress_registry_stays_bounded() {
        let base = Progress::default();
        for index in 0..(PROGRESS_REGISTRY_CAP + 8) {
            let path = format!("test-manifest-cap-{index}.json");
            register_progress(&path, &base);
            if index % 2 == 0 {
                update_progress(&path, &base, true);
            }
        }
        let registry = progress_registry();
        let mut map = lock(registry);
        assert!(map.len() <= PROGRESS_REGISTRY_CAP);
        for index in 0..(PROGRESS_REGISTRY_CAP + 8) {
            map.remove(&format!("test-manifest-cap-{index}.json"));
        }
    }

    #[test]
    fn fetch_token_cancel_by_id_and_generation() {
        let id_a: jlong = (7 << 32) | 1;
        let id_b: jlong = (7 << 32) | 2;
        let id_c: jlong = (8 << 32) | 1;
        let token_a = fetch_token(id_a);
        let token_b = fetch_token(id_b);
        let token_c = fetch_token(id_c);
        assert!(!token_a.is_cancelled());
        // Same id returns the same live token.
        assert!(fetch_token(id_a).is_cancelled() == token_a.is_cancelled());
        cancel_fetch(id_a);
        assert!(token_a.is_cancelled());
        assert!(!token_b.is_cancelled());
        cancel_fetch_generation(7);
        assert!(token_b.is_cancelled());
        assert!(!token_c.is_cancelled());
        // Untracked id 0 always gets a fresh, uncancelled token.
        assert!(!fetch_token(0).is_cancelled());
        remove_fetch_token(id_c);
        // Cleanup: cancelled leftovers from other tests must not leak.
        cancel_fetch_generation(8);
    }
}
