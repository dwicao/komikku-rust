package eu.kanade.tachiyomi.data.download

import logcat.LogPriority
import tachiyomi.core.common.util.system.logcat

// KMK -->
/**
 * JNI bridge to the Rust bulk download engine (`libkomikku_downloader.so`,
 * source in `rust/crates/komikku-downloader`, built by GitHub CI into
 * `app/src/main/jniLibs/<abi>/`).
 *
 * The library is optional at runtime: when it is missing for an ABI (or
 * fails to load), [isAvailable] is false and the classic Kotlin downloader
 * path is used unchanged. All native calls are therefore guarded here or
 * by the caller checking [isAvailable] first.
 *
 * [download] blocks until the chapter batch finishes; call it from an IO
 * dispatcher. [requestStop] flips the engine's process-wide stop flag so
 * pause/stop stay responsive while a download call is blocked.
 */
object RustDownloader {

    val isAvailable: Boolean by lazy {
        try {
            System.loadLibrary("komikku_downloader")
            true
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    fun requestStop(stop: Boolean) {
        if (!isAvailable) return
        try {
            nativeRequestStop(stop)
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
        }
    }

    /**
     * Downloads every page in [manifestPath] into its chapter directory,
     * writing progress JSON to [progressPath] along the way.
     *
     * @return the final progress JSON (same content as the progress file).
     */
    fun download(manifestPath: String, progressPath: String): String {
        if (!isAvailable) return """{"stopped":true}"""
        return nativeDownload(manifestPath, progressPath)
            ?: """{"stopped":true}"""
    }

    private external fun nativeDownload(manifestPath: String, progressPath: String): String?

    private external fun nativeRequestStop(stop: Boolean)
}
// KMK <--
