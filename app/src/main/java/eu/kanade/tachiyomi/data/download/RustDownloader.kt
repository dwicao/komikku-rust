package eu.kanade.tachiyomi.data.download

import logcat.LogPriority
import org.json.JSONArray
import org.json.JSONObject
import tachiyomi.core.common.util.system.logcat
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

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
            // KMK -->
            logcat { "rust: libkomikku_downloader loaded" }
            // KMK <--
            true
        } catch (e: Throwable) {
            // KMK -->
            logcat { "rust: libkomikku_downloader failed to load (${e.javaClass.simpleName}: ${e.message}); Kotlin fallbacks active" }
            // KMK <--
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    // KMK -->
    /**
     * Batch-level diagnostics: Rust hit vs Kotlin fallback counts per
     * feature. Logged once per download batch (never per chunk/per page)
     * so on-device verification can confirm the Rust paths actually run.
     */
    private val hitCounters = ConcurrentHashMap<String, AtomicLong>()

    private fun hit(feature: String) {
        hitCounters.getOrPut(feature) { AtomicLong() }.incrementAndGet()
    }

    private fun logHitCounters() {
        if (hitCounters.isEmpty()) return
        val snapshot = hitCounters.entries.joinToString(", ") { "${it.key}=${it.value.get()}" }
        logcat { "rust hits: $snapshot" }
    }

    // KMK <--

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
        // KMK -->
        hit("download")
        // KMK <--
        val result = nativeDownload(manifestPath, progressPath)
            ?: """{"stopped":true}"""
        // KMK -->
        logHitCounters()
        // KMK <--
        return result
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
     * Prefers the binary wire codec; falls back to the JSON bridge.
     */
    fun diffChapterUrls(existing: List<String>, fetched: List<String>): Pair<List<String>, List<String>>? {
        if (!isAvailable) return null
        // KMK -->
        diffChapterUrlsBinary(existing, fetched)?.let {
            hit("diff.binary")
            return it
        }
        // KMK <--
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
            // KMK -->
            hit("diff.json")
            // KMK <--
            strings("new") to strings("removed")
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    // KMK -->
    /** One CBZ entry as seen by the Rust central-directory cache. */
    data class CbzEntry(
        val name: String,
        val method: Int,
        val encrypted: Boolean,
        val stored: Boolean,
        val size: Long,
    )

    private fun diffChapterUrlsBinary(
        existing: List<String>,
        fetched: List<String>,
    ): Pair<List<String>, List<String>>? {
        return try {
            val payload = BinaryWriter()
                .stringList(existing)
                .stringList(fetched)
                .toByteArray()
            val raw = nativeDiffChapterUrlsBinary(payload) ?: return null
            val reader = BinaryReader(raw)
            val added = reader.stringList() ?: return null
            val removed = reader.stringList() ?: return null
            added to removed
        } catch (e: Throwable) {
            null
        }
    }

    /**
     * Streaming single-page fetch for the online reader: downloads [url]
     * straight to [destPath] in Rust (per-host gates + conditional cache),
     * so no image bytes cross JNI. [headersJson] is a JSON array of
     * `[name, value]` pairs (source headers + WebView/CookieManager
     * cookies resolved by Kotlin). Returns the parsed result, or null
     * when Rust is unavailable/failed and the OkHttp path must run.
     */
    fun fetchToFile(
        url: String,
        destPath: String,
        headersJson: String,
        etagCachePath: String = "",
        perHostLimit: Int = 2,
        ratePerHostPerSec: Double = 0.0,
    ): JSONObject? {
        if (!isAvailable) return null
        return try {
            val raw = nativeFetchToFile(
                url,
                destPath,
                headersJson,
                etagCachePath,
                perHostLimit,
                ratePerHostPerSec,
            ) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false)) return null
            hit("readerFetch")
            result
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /** Entry list for a file-backed CBZ from the Rust CD cache, or null. */
    fun listCbzEntries(path: String): List<CbzEntry>? {
        if (!isAvailable) return null
        return try {
            val raw = nativeListCbzEntries(path) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false)) return null
            val array = result.optJSONArray("entries") ?: return null
            hit("archiveList")
            (0 until array.length()).mapNotNull { i ->
                val entry = array.optJSONObject(i) ?: return@mapNotNull null
                CbzEntry(
                    name = entry.optString("name"),
                    method = entry.optInt("method"),
                    encrypted = entry.optBoolean("encrypted"),
                    stored = entry.optBoolean("stored"),
                    size = entry.optLong("size"),
                )
            }
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /** `(offset, length)` of a STORE entry payload in its archive file. */
    fun storedEntrySlice(path: String, entryName: String): Pair<Long, Long>? {
        if (!isAvailable) return null
        return try {
            val raw = nativeStoredEntrySlice(path, entryName) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false) || !result.optBoolean("stored", false)) return null
            hit("archiveSlice")
            result.optLong("offset") to result.optLong("length")
        } catch (e: Throwable) {
            null
        }
    }

    /**
     * CRC-verified fast extraction of one STORE entry. Returns true when
     * the fast path produced [destPath]; false means "not a stored entry
     * (or Rust unavailable) — use the regular archive reader".
     */
    fun extractStoredEntry(path: String, entryName: String, destPath: String): Boolean {
        if (!isAvailable) return false
        return try {
            val raw = nativeExtractStoredEntry(path, entryName, destPath) ?: return false
            val result = JSONObject(raw)
            val fast = result.optBoolean("ok", false) && result.optBoolean("fast", false)
            if (fast) hit("archiveFastExtract")
            fast
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    /** Warms the CD/page caches for the next entries (reader prefetch). */
    fun prefetchCbz(path: String, entryNames: List<String>): Int {
        if (!isAvailable || entryNames.isEmpty()) return 0
        return try {
            val raw = nativePrefetchCbz(path, JSONArray(entryNames).toString()) ?: return 0
            JSONObject(raw).optInt("warmed", 0).also { if (it > 0) hit("archivePrefetch") }
        } catch (e: Throwable) {
            0
        }
    }

    /**
     * Offline CBZ optimizer (user/opt-in): crop and/or WebP-transcode image
     * entries, STORE-repack, CRC-verify, atomic rename. The original file
     * is untouched on any failure. Returns the report JSON or null.
     */
    fun optimizeCbz(path: String, cropMargins: Boolean, webpQuality: Int): JSONObject? {
        if (!isAvailable) return null
        return try {
            val raw = nativeOptimizeCbz(path, cropMargins, webpQuality) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false)) return null
            hit("cbzOptimize")
            result
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /** Verifies a CBZ end-to-end in Rust. Returns null when unavailable. */
    fun verifyCbz(path: String): JSONObject? {
        if (!isAvailable) return null
        return try {
            nativeVerifyCbz(path)?.let { JSONObject(it) }
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /**
     * Generates a downscaled JPEG cover thumbnail outside the JVM heap.
     * Returns true when [dstPath] was written; false keeps the regular
     * cover-loading path for this image.
     */
    fun makeThumbnail(srcPath: String, dstPath: String, maxWidth: Int, maxHeight: Int): Boolean {
        if (!isAvailable) return false
        return try {
            val raw = nativeMakeThumbnail(srcPath, dstPath, maxWidth, maxHeight) ?: return false
            val ok = JSONObject(raw).optBoolean("ok", false)
            if (ok) hit("coverThumbnail")
            ok
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    // --- Binary wire codec (komikku-domain `binary.rs` layout) ---

    /** Little-endian writer mirroring `komikku_domain::binary::Writer`. */
    class BinaryWriter {
        private val out = java.io.ByteArrayOutputStream()

        fun u32(value: Int) = apply {
            out.write(value and 0xFF)
            out.write((value ushr 8) and 0xFF)
            out.write((value ushr 16) and 0xFF)
            out.write((value ushr 24) and 0xFF)
        }

        fun i64(value: Long) = apply {
            var shift = 0
            while (shift < 64) {
                out.write(((value ushr shift) and 0xFF).toInt())
                shift += 8
            }
        }

        fun u8(value: Int) = apply { out.write(value and 0xFF) }

        fun f64(value: Double) = apply {
            val bits = value.toBits()
            var shift = 0
            while (shift < 64) {
                out.write(((bits ushr shift) and 0xFF).toInt())
                shift += 8
            }
        }

        fun string(value: String) = apply {
            val bytes = value.toByteArray(Charsets.UTF_8)
            val take = minOf(bytes.size, 0xFFFF)
            out.write(take and 0xFF)
            out.write((take ushr 8) and 0xFF)
            out.write(bytes, 0, take)
        }

        fun stringList(values: List<String>) = apply {
            u32(values.size)
            values.forEach { string(it) }
        }

        fun toByteArray(): ByteArray = out.toByteArray()
    }

    /** Bounds-checked little-endian reader; null on any truncation. */
    class BinaryReader(private val bytes: ByteArray) {
        private var pos = 0

        fun u32(): Int? {
            if (pos + 4 > bytes.size) return null
            val value = ByteBuffer.wrap(bytes, pos, 4).order(ByteOrder.LITTLE_ENDIAN).int
            pos += 4
            return value
        }

        fun i64(): Long? {
            if (pos + 8 > bytes.size) return null
            val value = ByteBuffer.wrap(bytes, pos, 8).order(ByteOrder.LITTLE_ENDIAN).long
            pos += 8
            return value
        }

        fun u8(): Int? = if (pos < bytes.size) bytes[pos++].toInt() and 0xFF else null

        fun f64(): Double? {
            if (pos + 8 > bytes.size) return null
            val value = ByteBuffer.wrap(bytes, pos, 8).order(ByteOrder.LITTLE_ENDIAN).double
            pos += 8
            return value
        }

        fun string(): String? {
            if (pos + 2 > bytes.size) return null
            val len = (bytes[pos].toInt() and 0xFF) or ((bytes[pos + 1].toInt() and 0xFF) shl 8)
            pos += 2
            if (len < 0 || pos + len > bytes.size) return null
            val value = String(bytes, pos, len, Charsets.UTF_8)
            pos += len
            return value
        }

        fun stringList(): List<String>? {
            val count = u32() ?: return null
            if (count < 0) return null
            val out = ArrayList<String>(minOf(count, 1_000_000))
            repeat(count) { out.add(string() ?: return null) }
            return out
        }

        fun ids(): List<Long>? {
            val count = u32() ?: return null
            if (count < 0) return null
            val out = ArrayList<Long>(minOf(count, 1_000_000))
            repeat(count) { out.add(i64() ?: return null) }
            return out
        }
    }
    // KMK <--

    // KMK -->
    /** Library-index bulk sync (binary entries payload). 1 = ok, 0 = fallback. */
    fun libIndexSync(payload: ByteArray): Boolean {
        if (!isAvailable) return false
        return try {
            nativeLibIndexSync(payload) == 1
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    /** Library-index incremental upsert (binary entries payload). */
    fun libIndexUpsert(payload: ByteArray): Boolean {
        if (!isAvailable) return false
        return try {
            nativeLibIndexUpsert(payload) == 1
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    /** Library-index incremental delete (binary ids payload). */
    fun libIndexDelete(payload: ByteArray): Boolean {
        if (!isAvailable) return false
        return try {
            nativeLibIndexDelete(payload) == 1
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            false
        }
    }

    /** Library-index search: binary request in, ordered ids out (null = fallback). */
    fun libIndexSearch(payload: ByteArray): List<Long>? {
        if (!isAvailable) return null
        return try {
            val raw = nativeLibIndexSearch(payload) ?: return null
            BinaryReader(raw).ids()
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }
    // KMK <--

    private external fun nativeDownload(manifestPath: String, progressPath: String): String?

    private external fun nativeProbeImage(path: String): String?

    private external fun nativeArchiveDir(dir: String, outCbz: String): String?

    private external fun nativeValidateBackup(path: String): String?

    private external fun nativeDiffChapterUrls(existingJson: String, fetchedJson: String): String?

    private external fun nativeRequestStop(stop: Boolean)

    // KMK -->
    private external fun nativeDiffChapterUrlsBinary(payload: ByteArray): ByteArray?

    private external fun nativeLibIndexSync(payload: ByteArray): Int

    private external fun nativeLibIndexUpsert(payload: ByteArray): Int

    private external fun nativeLibIndexDelete(payload: ByteArray): Int

    private external fun nativeLibIndexSearch(payload: ByteArray): ByteArray?

    private external fun nativeFetchToFile(
        url: String,
        destPath: String,
        headersJson: String,
        etagCachePath: String,
        perHostLimit: Int,
        ratePerHostPerSec: Double,
    ): String?

    private external fun nativeListCbzEntries(path: String): String?

    private external fun nativeStoredEntrySlice(path: String, entryName: String): String?

    private external fun nativeExtractStoredEntry(path: String, entryName: String, destPath: String): String?

    private external fun nativePrefetchCbz(path: String, namesJson: String): String?

    private external fun nativeOptimizeCbz(path: String, cropMargins: Boolean, webpQuality: Int): String?

    private external fun nativeVerifyCbz(path: String): String?

    private external fun nativeMakeThumbnail(srcPath: String, dstPath: String, maxWidth: Int, maxHeight: Int): String?
    // KMK <--
}
// KMK <--
