//! Shared foundation for Komikku's Rust engine crates.
//!
//! Everything here exists so the heavier crates (downloader today,
//! archive/image/pipeline/backup later) share exactly one way to:
//!
//! * run async work — a single lazily-initialized multi-threaded Tokio
//!   runtime with a small, mobile-tuned worker pool ([shared_runtime]),
//! * cancel long-running jobs cooperatively ([CancellationToken]),
//!   including jobs whose Kotlin caller is blocked in a JNI call on
//!   another thread,
//! * report typed errors ([CoreError]) that FFI layers map to structured
//!   results instead of unwrapping,
//! * log through the `log` facade into Android logcat on device
//!   ([init_logging]), and nowhere on host builds.
//!
//! No function in this crate panics on fallible input paths: runtime
//! creation is the one exception, and it is only reached inside the
//! downloader's `catch_unwind`-guarded JNI entry points.
//!
//! Storage note (Phase 6 evaluation): SQLite access deliberately stays in
//! Kotlin/SQLDelight. Android's SQLite is already native C, and a second
//! writer from Rust (`rusqlite`) would contend on WAL locks with the
//! Kotlin layer for no measurable gain. Rust owns only the state files it
//! solely writes end-to-end (download manifest/progress, ETag cache).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, OnceLock};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// Cooperative cancellation flag shared between Kotlin (via JNI) and any
/// number of Rust jobs.
///
/// Clones share the same underlying flag. Jobs poll [is_cancelled] at
/// every await point that can block (gate waits, backoff sleeps, stream
/// reads), which keeps pause/stop responsive even while the owning JNI
/// call blocks a Kotlin IO thread.
#[derive(Debug, Default)]
struct TokenInner {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    inner: Arc<TokenInner>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.inner.flag.store(true, Ordering::Relaxed);
        self.inner.notify.notify_waiters();
    }

    /// Clears the flag so a stopped engine can be started again.
    pub fn reset(&self) {
        self.inner.flag.store(false, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::Relaxed)
    }

    /// Resolves as soon as the token is cancelled (immediately if it
    /// already is). Designed for `tokio::select!` arms around sends,
    /// stream reads, and gate waits so cancellation lands promptly
    /// instead of at the next poll slice. The enable-before-recheck
    /// ordering makes lost wakeups impossible: a cancel racing the
    /// `enable()` call is either seen by the flag recheck or delivered
    /// through the registered notification.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Sleeps until `duration` elapses or the token is cancelled.
    /// Returns `false` when cancelled. Driven directly by [cancelled]
    /// via `tokio::select!` so cancellation wakes immediately with zero
    /// polling overhead.
    pub async fn sleep_or_cancelled(&self, duration: Duration) -> bool {
        tokio::select! {
            biased;
            _ = self.cancelled() => false,
            _ = tokio::time::sleep(duration) => true,
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Typed errors for the Rust engine. FFI layers map these into their own
/// structured result shapes (e.g. the downloader's progress JSON) instead
/// of unwrapping Results across the boundary.
#[derive(Debug)]
pub enum CoreError {
    Io(std::io::Error),
    Runtime(String),
    Cancelled,
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::Io(e) => write!(f, "io error: {e}"),
            CoreError::Runtime(msg) => write!(f, "runtime error: {msg}"),
            CoreError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for CoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CoreError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Io(e)
    }
}

pub type CoreResult<T> = Result<T, CoreError>;

// ---------------------------------------------------------------------------
// Shared runtime
// ---------------------------------------------------------------------------

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static FOREGROUND_RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();

// ---------------------------------------------------------------------------
// Background thread priority (Android)
// ---------------------------------------------------------------------------

static PRIORITY_WARNED: AtomicBool = AtomicBool::new(false);

/// Lowers the *calling* thread's scheduling priority to Android's
/// background level (`THREAD_PRIORITY_BACKGROUND` = nice 10) so bulk
/// downloads, CBZ optimization, and thumbnail generation never steal CPU
/// from Compose scrolling on big.LITTLE SoCs.
///
/// Applied via Tokio's `on_thread_start` to the shared runtime's worker
/// and blocking-pool threads only. Latency-sensitive foreground work that
/// runs on Kotlin caller threads (reader entry lookup, library search,
/// visible-page fetch blocked in JNI) is never lowered: the priority is
/// per-thread and those callers never invoke this. Failures (older
/// kernels, missing permission) are logged once and otherwise ignored —
/// priority is a politeness hint, never a correctness requirement.
/// No-op on host builds.
pub fn lower_current_thread_priority() {
    #[cfg(target_os = "android")]
    {
        // SAFETY: setpriority with our own pid-space "which" and who=0
        // (current thread for PRIO_PROCESS on Linux/Android) only affects
        // the calling thread; the return value is always safe to read.
        let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
        if result != 0 && !PRIORITY_WARNED.swap(true, Ordering::Relaxed) {
            log::warn!("setpriority(THREAD_PRIORITY_BACKGROUND) failed; continuing at default priority");
        }
    }
    #[cfg(not(target_os = "android"))]
    {
    }
}

/// The process-wide Tokio runtime, created lazily on first use.
///
/// Worker count is clamped to 2..=4 threads: enough parallelism for
/// concurrent page fetches on a phone, without the thread bloat and
/// battery cost of a full-core pool. `block_on` on this runtime is safe
/// to call concurrently from several Kotlin IO threads (each JNI
/// download call blocks its own thread); a host unit test covers that.
pub fn shared_runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);
        match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .max_blocking_threads(8)
            .on_thread_start(lower_current_thread_priority)
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(multi_err) => {
                // Fall back to a current-thread runtime rather than
                // failing every job. Only if even that fails do we panic;
                // the JNI entry points guard calls with catch_unwind and
                // turn it into a structured error result.
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap_or_else(|_| {
                        panic!("failed to build Tokio runtime: {multi_err}")
                    })
            }
        }
    })
}

/// Dedicated small Tokio runtime at default OS scheduling priority for
/// foreground, user-visible work (online reader page fetch), so visible
/// pages never stall behind nice-10 bulk download jobs on big.LITTLE SoCs.
pub fn foreground_runtime() -> &'static tokio::runtime::Runtime {
    FOREGROUND_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
        .unwrap_or_else(shared_runtime)
}

/// Builds a fresh short-lived runtime with the same mobile-tuned worker
/// bounds as [shared_runtime]. Prefer the shared runtime; this exists
/// for isolated tests and future single-owner job engines.
pub fn new_runtime() -> CoreResult<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(8)
        .on_thread_start(lower_current_thread_priority)
        .enable_all()
        .build()
        .map_err(|e| CoreError::Runtime(e.to_string()))
}

// ---------------------------------------------------------------------------
// Logging (log facade -> Android logcat on device, silent on host)
// ---------------------------------------------------------------------------

static LOG_INIT: Once = Once::new();

/// Installs the logcat logger exactly once. Safe to call from every FFI
/// entry point; subsequent calls are no-ops. On host builds this
/// installs a no-op logger so `log` macros stay harmless in tests.
pub fn init_logging() {
    LOG_INIT.call_once(|| {
        let _ = log::set_logger(&Logger);
        // Info, not Trace: at Trace the reqwest/hyper/h2/rustls stack
        // allocates a log string per frame even when nobody reads the
        // output. komikku-rust's own Info diagnostics stay visible.
        log::set_max_level(log::LevelFilter::Info);
    });
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        #[cfg(target_os = "android")]
        android_log_write(record);
        #[cfg(not(target_os = "android"))]
        let _ = record;
    }

    fn flush(&self) {}
}

#[cfg(target_os = "android")]
fn android_log_write(record: &log::Record<'_>) {
    use std::os::raw::c_char;

    extern "C" {
        fn __android_log_write(
            prio: i32,
            tag: *const c_char,
            text: *const c_char,
        ) -> i32;
    }

    // Android log priorities: VERBOSE=2, DEBUG=3, INFO=4, WARN=5, ERROR=6.
    let prio: i32 = match record.level() {
        log::Level::Error => 6,
        log::Level::Warn => 5,
        log::Level::Info => 4,
        log::Level::Debug => 3,
        log::Level::Trace => 2,
    };
    let mut message = format!("{}: {}", record.target(), record.args()).into_bytes();
    for byte in &mut message {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    message.push(0);
    let tag = b"komikku-rust\0";
    // SAFETY: tag and message are NUL-terminated and outlive the call.
    unsafe {
        __android_log_write(
            prio,
            tag.as_ptr() as *const c_char,
            message.as_ptr() as *const c_char,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_token_cancel_and_reset() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let clone = token.clone();
        clone.cancel();
        assert!(token.is_cancelled());
        token.reset();
        assert!(!clone.is_cancelled());
    }

    #[test]
    fn cancelled_future_resolves_on_cancel_and_when_pre_cancelled() {
        let runtime = new_runtime().expect("runtime builds");
        // Already-cancelled token resolves immediately (no hang).
        let token = CancellationToken::new();
        token.cancel();
        runtime.block_on(token.cancelled());
        // A cancel from another task wakes a pending cancelled() wait
        // promptly instead of at some later poll slice.
        let token = CancellationToken::new();
        let canceller = token.clone();
        let waiter = runtime.spawn(async move {
            tokio::select! {
                _ = canceller.cancelled() => true,
                _ = tokio::time::sleep(Duration::from_secs(30)) => false,
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        token.cancel();
        let woke = runtime.block_on(waiter).expect("waiter task");
        assert!(woke, "cancelled() must win the select promptly");
    }

    #[test]
    fn sleep_or_cancelled_returns_false_when_cancelled() {
        let runtime = new_runtime().expect("runtime builds");
        let token = CancellationToken::new();
        token.cancel();
        let completed = runtime.block_on(token.sleep_or_cancelled(Duration::from_secs(60)));
        assert!(!completed);

        let token = CancellationToken::new();
        let completed = runtime.block_on(token.sleep_or_cancelled(Duration::from_millis(1)));
        assert!(completed);
    }

    #[test]
    fn shared_runtime_supports_concurrent_block_on() {
        // The downloader calls block_on concurrently from several Kotlin
        // IO threads (one per chapter). Prove the shared runtime accepts
        // that instead of assuming it.
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    shared_runtime().block_on(async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        42
                    })
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().expect("worker thread did not panic"), 42);
        }
    }

    #[test]
    fn init_logging_is_idempotent() {
        init_logging();
        init_logging();
        log::info!("komikku-core logging smoke test");
    }
}
