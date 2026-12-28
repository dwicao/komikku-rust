package eu.kanade.tachiyomi.data.download

import logcat.LogPriority
import org.json.JSONArray
import org.json.JSONObject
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

    /**
     * Header-only image probe (komikku-image): dimensions + animated flag +
     * tall-strip verdict for the file at [path], without decoding pixels.
     * Returns null when Rust is unavailable or the file does not probe.
     */
    fun probeImage(path: String): JSONObject? {
        if (!isAvailable) return null
        return try {
            nativeProbeImage(path)?.let { JSONObject(it) }
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /**
     * Archives [dir] into [outCbz] with the Rust streaming writer
     * (komikku-archive, atomic tmp+rename; the source dir is removed only
     * on success). Returns false on any failure so callers fall back to
     * the Kotlin ZipWriter path with the source dir intact.
     */
    fun archiveDirectory(dir: String, outCbz: String): Boolean {
        if (!isAvailable) return false
        return try {
            val raw = nativeArchiveDir(dir, outCbz) ?: return false
            JSONObject(raw).optBoolean("ok", false)
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    /**
     * Streaming gzip + protobuf-framing validation of a backup file
     * (komikku-backup). Returns null when Rust is unavailable.
     */
    fun validateBackup(path: String): JSONObject? {
        if (!isAvailable) return null
        return try {
            nativeValidateBackup(path)?.let { JSONObject(it) }
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /**
     * Diffs database chapter URLs against a source's current list in Rust
     * (komikku-network): returns (newUrls, removedUrls) in input order, or
     * null when Rust is unavailable so callers keep their Kotlin fallback.
     */
    fun diffChapterUrls(existing: List<String>, fetched: List<String>): Pair<List<String>, List<String>>? {
        if (!isAvailable) return null
        return try {
            val raw = nativeDiffChapterUrls(
                JSONArray(existing).toString(),
                JSONArray(fetched).toString(),
            ) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false)) return null
            fun strings(key: String): List<String> {
                val array = result.optJSONArray(key) ?: return emptyList()
                return (0 until array.length()).map { array.optString(it) }
            }
            strings("new") to strings("removed")
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    private external fun nativeDownload(manifestPath: String, progressPath: String): String?

    private external fun nativeProbeImage(path: String): String?

    private external fun nativeArchiveDir(dir: String, outCbz: String): String?

    private external fun nativeValidateBackup(path: String): String?

    private external fun nativeDiffChapterUrls(existingJson: String, fetchedJson: String): String?

    private external fun nativeRequestStop(stop: Boolean)
}
// KMK <--
