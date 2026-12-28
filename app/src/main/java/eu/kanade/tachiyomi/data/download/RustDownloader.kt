package eu.kanade.tachiyomi.data.download

import logcat.LogPriority
import org.json.JSONArray
import org.json.JSONObject
import tachiyomi.core.common.util.system.logcat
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
            // Warm the shared HTTP clients (incl. TLS root stores) on a
            // background thread so the first online page cannot stall on
            // that one-time initialization. Best effort only.
            try {
                Thread {
                    runCatching { nativeWarmupClient() }
                }.apply { isDaemon = true }.start()
            } catch (e: Throwable) {
                logcat(LogPriority.ERROR, e)
            }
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

    /**
     * Sanity cap for one binary-codec string (mirrors the Rust guard):
     * longer values refuse to encode so callers fall back with their
     * data intact instead of silently truncating.
     */
    private const val MAX_BINARY_STRING_BYTES = 16 * 1024 * 1024

    private fun hit(feature: String) {
        hitCounters.getOrPut(feature) { AtomicLong() }.incrementAndGet()
    }

    private fun logHitCounters() {
        if (hitCounters.isEmpty()) return
        val snapshot = hitCounters.entries.joinToString(", ") { "${it.key}=${it.value.get()}" }
        logcat { "rust hits: $snapshot" }
    }

    // KMK -->
    private val lastHitLogMs = AtomicLong(0)

    /**
     * Batch-level (at most once a minute) flush of the hit counters so
     * archive/reader/thumbnail/search/diff activity is visible in
     * logcat even when no bulk download runs in between. Never per page.
     */
    private fun logHitCountersThrottled() {
        val now = System.currentTimeMillis()
        val last = lastHitLogMs.get()
        if (now - last >= 60_000 && lastHitLogMs.compareAndSet(last, now)) {
            logHitCounters()
        }
    }
    // KMK <--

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
            val ok = JSONObject(raw).optBoolean("ok", false)
            if (ok) {
                // KMK -->
                hit("archiveDir")
                logHitCountersThrottled()
                // KMK <--
            }
            ok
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
            // KMK -->
            logHitCountersThrottled()
            // KMK <--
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
        // Binary batch additions: absolute STORE payload offset in the
        // archive file (0 unless stored), compressed byte count, and
        // the entry CRC32 from the central directory.
        val dataOffset: Long = 0,
        val compressedSize: Long = 0,
        val crc32: Long = 0,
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
        // (generation << 32) | (page + 1) from the reader; 0 = untracked.
        // Kotlin cancels in-flight fetches by id/generation on scrolls
        // and chapter switches via [cancelFetch]/[cancelFetchGeneration].
        requestId: Long = 0,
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
                requestId,
            ) ?: return null
            val result = JSONObject(raw)
            if (!result.optBoolean("ok", false)) {
                if (result.optBoolean("tlsError", false)) {
                    // Certificate verification failure (e.g. self-signed
                    // LAN server): caller delegates to OkHttp, whose
                    // trust policy may accept the host. Rust never
                    // relaxes TLS verification itself.
                    hit("readerFetchTlsFallback")
                }
                return null
            }
            hit("readerFetch")
            // KMK -->
            logHitCountersThrottled()
            // KMK <--
            result
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
            null
        }
    }

    /** Cancels one in-flight reader fetch so its HTTP stream aborts now. */
    fun cancelFetch(requestId: Long) {
        if (!isAvailable || requestId == 0L) return
        runCatching { nativeCancelFetch(requestId) }
    }

    /** Cancels every in-flight fetch of one reader generation. */
    fun cancelFetchGeneration(generation: Long) {
        if (!isAvailable) return
        runCatching { nativeCancelFetchGeneration(generation) }
    }

    /**
     * Polls the in-memory bulk-download progress snapshot for
     * [manifestPath] (same JSON shape as the progress file). Returns
     * null when Rust has no snapshot, so callers read the file instead.
     * [ack] evicts the entry once its terminal snapshot was consumed.
     */
    fun pollProgress(manifestPath: String, ack: Boolean = false): String? {
        if (!isAvailable) return null
        return try {
            val raw = nativePollProgress(manifestPath, ack) ?: return null
            if (raw == "{}") null else raw
        } catch (e: Throwable) {
            null
        }
    }

    /**
     * Binary batch entry listing for a file-backed CBZ (one JNI call
     * per chapter open): names, methods, encryption, STORE payload
     * offsets/lengths and CRC32s from the Rust CD cache. Null keeps
     * the regular archive reader authoritative for every entry.
     */
    fun listCbzEntriesBinary(path: String): List<CbzEntry>? {
        if (!isAvailable) return null
        return try {
            val raw = nativeListCbzEntriesBinary(path) ?: return null
            val reader = BinaryReader(raw)
            val version = reader.u8() ?: return null
            if (version != 1) return null
            val count = reader.u32() ?: return null
            if (count < 0) return null
            hit("archiveListBinary")
            val out = ArrayList<CbzEntry>(minOf(count, 100_000))
            repeat(count) {
                val name = reader.string() ?: return null
                val method = reader.u16() ?: return null
                val flags = reader.u8() ?: return null
                val offset = reader.i64() ?: return null
                val compressed = reader.u32() ?: return null
                val uncompressed = reader.u32() ?: return null
                val crc = reader.u32() ?: return null
                out.add(
                    CbzEntry(
                        name = name,
                        method = method,
                        encrypted = flags and 2 != 0,
                        stored = flags and 1 != 0,
                        size = uncompressed.toLong(),
                        dataOffset = offset,
                        compressedSize = compressed.toLong(),
                        crc32 = crc.toLong() and 0xFFFF_FFFFL,
                    ),
                )
            }
            out
        } catch (e: Throwable) {
            logcat(LogPriority.ERROR, e)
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
            nativeVerifyCbz(path)?.let { JSONObject(it) }?.also {
                // KMK -->
                hit("verifyCbz")
                logHitCountersThrottled()
                // KMK <--
            }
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
            if (ok) {
                hit("coverThumbnail")
                // KMK -->
                logHitCountersThrottled()
                // KMK <--
            }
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
            // u32 length prefix (mirrors Rust Writer). Oversized values
            // refuse to encode instead of truncating: callers treat the
            // exception as "fall back to the Kotlin path".
            require(bytes.size <= MAX_BINARY_STRING_BYTES) {
                "binary string too large: ${bytes.size} bytes"
            }
            u32(bytes.size)
            out.write(bytes)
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
            var value = 0
            for (i in 0..3) {
                value = value or ((bytes[pos + i].toInt() and 0xFF) shl (i * 8))
            }
            pos += 4
            return value
        }

        fun i64(): Long? {
            if (pos + 8 > bytes.size) return null
            var value = 0L
            for (i in 0..7) {
                value = value or ((bytes[pos + i].toLong() and 0xFF) shl (i * 8))
            }
            pos += 8
            return value
        }

        fun u8(): Int? = if (pos < bytes.size) bytes[pos++].toInt() and 0xFF else null

        fun u16(): Int? {
            if (pos + 2 > bytes.size) return null
            val value = (bytes[pos].toInt() and 0xFF) or ((bytes[pos + 1].toInt() and 0xFF) shl 8)
            pos += 2
            return value
        }

        fun f64(): Double? = i64()?.let { java.lang.Double.longBitsToDouble(it) }

        fun string(): String? {
            val len = u32() ?: return null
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

    /**
     * Library-index search: binary request in, primitive `long[]` of
     * ordered ids out (null = fallback). No intermediate ByteArray
     * codec roundtrip on this hot path any more.
     */
    fun libIndexSearch(payload: ByteArray): List<Long>? {
        if (!isAvailable) return null
        return try {
            nativeLibIndexSearch(payload)?.toList()?.also {
                // KMK -->
                hit("libIndexSearch")
                logHitCountersThrottled()
                // KMK <--
            }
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

    // KMK -->
    /**
     * FD-backed backup validation for SAF `content://` URIs. [fd] must
     * come from ParcelFileDescriptor.detachFd(): ownership transfers
     * to Rust, which closes it after reading.
     */
    fun validateBackupFd(fd: Int): JSONObject? {
        if (!isAvailable) return null
        return try {
            nativeValidateBackupFd(fd)?.let { JSONObject(it) }
        } catch (e: Throwable) {
            null
        }
    }

    private external fun nativeValidateBackupFd(fd: Int): String?

    /**
     * Recursive directory size from Rust (single native walk instead of
     * Kotlin recursion + listFiles allocations). -1 when Rust is
     * unavailable or the path is empty, so callers fall back cleanly.
     */
    fun dirSize(path: String): Long {
        if (!isAvailable || path.isEmpty()) return -1L
        return try {
            nativeDirSize(path)
        } catch (e: Throwable) {
            -1L
        }
    }

    private external fun nativeDirSize(path: String): Long
    // KMK <--

    private external fun nativeDiffChapterUrls(existingJson: String, fetchedJson: String): String?

    private external fun nativeRequestStop(stop: Boolean)

    // KMK -->
    private external fun nativeDiffChapterUrlsBinary(payload: ByteArray): ByteArray?

    private external fun nativeLibIndexSync(payload: ByteArray): Int

    private external fun nativeLibIndexUpsert(payload: ByteArray): Int

    private external fun nativeLibIndexDelete(payload: ByteArray): Int

    private external fun nativeLibIndexSearch(payload: ByteArray): LongArray?

    private external fun nativeFetchToFile(
        url: String,
        destPath: String,
        headersJson: String,
        etagCachePath: String,
        perHostLimit: Int,
        ratePerHostPerSec: Double,
        requestId: Long,
    ): String?

    private external fun nativeCancelFetch(requestId: Long)

    private external fun nativeCancelFetchGeneration(generation: Long)

    private external fun nativeWarmupClient()

    private external fun nativePollProgress(manifestPath: String, ack: Boolean): String?

    private external fun nativeListCbzEntriesBinary(path: String): ByteArray?

    private external fun nativeExtractStoredEntry(path: String, entryName: String, destPath: String): String?

    private external fun nativePrefetchCbz(path: String, namesJson: String): String?

    private external fun nativeOptimizeCbz(path: String, cropMargins: Boolean, webpQuality: Int): String?

    private external fun nativeVerifyCbz(path: String): String?

    private external fun nativeMakeThumbnail(srcPath: String, dstPath: String, maxWidth: Int, maxHeight: Int): String?
    // KMK <--
}
// KMK <--
