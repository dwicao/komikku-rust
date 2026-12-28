package tachiyomi.domain.chapter.service

import android.util.Log

// KMK -->
/**
 * JNI bridge to the Rust domain crate (`komikku-domain` in
 * `libkomikku_downloader.so`, built by GitHub CI). The batch API takes a
 * JSON array of `{t: mangaTitle, n: chapterName, k: knownNumber|null}` and
 * returns a JSON array of parsed numbers in request order, so a whole
 * chapter sync costs one JNI crossing instead of one per chapter.
 *
 * The library is optional: on host unit tests (no `.so`) and on ABIs
 * without a build, [isAvailable] is false and every call returns null,
 * leaving [ChapterRecognition]'s Kotlin implementation authoritative.
 */
object RustChapterRecognition {

    private const val TAG = "komikku-rust"

    // KMK -->
    @Volatile
    private var batchHits = 0
    // KMK <--

    val isAvailable: Boolean by lazy {
        try {
            System.loadLibrary("komikku_downloader")
            // KMK -->
            // runCatching: android.util.Log is a throwing stub in host
            // unit tests; logging must never break the fallback path.
            runCatching { Log.i(TAG, "rust: libkomikku_downloader loaded (domain bridge)") }
            // KMK <--
            true
        } catch (e: Throwable) {
            // KMK -->
            runCatching {
                Log.w(TAG, "rust: libkomikku_downloader unavailable in domain bridge; Kotlin parser authoritative", e)
            }
            // KMK <--
            false
        }
    }

    // KMK -->
    /**
     * Batch chapter-number parsing for a whole sync: one JNI crossing
     * (binary request in, primitive `double[]` out) for every chapter
     * instead of one call per chapter. Returns values aligned with
     * [chapters] `name to knownNumber` pairs, or null when Rust is
     * unavailable/misaligned so callers keep the per-item path.
     */
    fun parseChapterNumbers(
        mangaTitle: String,
        chapters: List<Pair<String, Double?>>,
    ): DoubleArray? {
        if (!isAvailable || chapters.isEmpty()) return null
        return try {
            val payload = BinaryCodec.writeChapterParseRequest(
                chapters.map { (name, known) -> Triple(mangaTitle, name, known) },
            )
            val values = nativeParseChapterNumbersBinary(payload) ?: return null
            if (values.size != chapters.size) return null
            batchHits++
            // KMK -->
            runCatching { Log.i(TAG, "rust hits: chapterParseBatch=$batchHits (${chapters.size} chapters)") }
            // KMK <--
            values
        } catch (e: Throwable) {
            null
        }
    }
    // KMK <--

    fun parseChapterNumber(mangaTitle: String, chapterName: String, chapterNumber: Double?): Double? {
        if (!isAvailable) return null
        // KMK -->
        // Binary wire codec first (komikku-domain `binary.rs`): one
        // coarse payload per call, no JSON string building. Any decode
        // failure falls through to the JSON bridge below.
        try {
            val payload = BinaryCodec.writeChapterParseRequest(
                listOf(Triple(mangaTitle, chapterName, chapterNumber)),
            )
            // Primitive double[] straight from Rust: no codec roundtrip.
            val values = nativeParseChapterNumbersBinary(payload)
            if (values != null && values.size > 0) return values[0]
        } catch (e: Throwable) {
            // fall through to the JSON bridge
        }
        // KMK <--
        return try {
            val known = chapterNumber?.toString() ?: "null"
            val request = "[{\"t\":\"${escapeJson(mangaTitle)}\",\"n\":\"${escapeJson(chapterName)}\",\"k\":$known}]"
            val raw = nativeParseChapterNumbers(request) ?: return null
            parseFirstNumber(raw)
        } catch (e: Throwable) {
            null
        }
    }

    // KMK -->
    private external fun nativeParseChapterNumbersBinary(payload: ByteArray): DoubleArray?

    /**
     * Minimal little-endian codec mirroring `komikku_domain::binary`
     * (the domain module cannot depend on the app's RustDownloader).
     * Chapter-parse request: `u32 count`, per item `string title`,
     * `string name`, `u8 hasKnown`, `f64 known?` (strings are
     * u32-length-prefixed UTF-8). Response: primitive `double[]`
     * returned directly by Rust, no decoding needed here.
     */
    private object BinaryCodec {
        private const val MAX_STRING_BYTES = 16 * 1024 * 1024

        fun writeChapterParseRequest(items: List<Triple<String, String, Double?>>): ByteArray {
            val out = java.io.ByteArrayOutputStream()
            writeU32(out, items.size)
            for ((title, name, known) in items) {
                writeString(out, title)
                writeString(out, name)
                if (known != null) {
                    out.write(1)
                    writeF64(out, known)
                } else {
                    out.write(0)
                }
            }
            return out.toByteArray()
        }

        private fun writeU32(out: java.io.ByteArrayOutputStream, value: Int) {
            out.write(value and 0xFF)
            out.write((value ushr 8) and 0xFF)
            out.write((value ushr 16) and 0xFF)
            out.write((value ushr 24) and 0xFF)
        }

        private fun writeF64(out: java.io.ByteArrayOutputStream, value: Double) {
            var bits = value.toBits()
            repeat(8) {
                out.write((bits and 0xFF).toInt())
                bits = bits ushr 8
            }
        }

        private fun writeString(out: java.io.ByteArrayOutputStream, value: String) {
            val bytes = value.toByteArray(Charsets.UTF_8)
            // u32 length prefix (mirrors Rust Writer); refuse oversized
            // values instead of truncating (caller catches -> JSON path).
            require(bytes.size <= MAX_STRING_BYTES) {
                "binary string too large: ${bytes.size} bytes"
            }
            writeU32(out, bytes.size)
            out.write(bytes)
        }
    }
    // KMK <--

    private fun parseFirstNumber(raw: String): Double? {
        val trimmed = raw.trim()
        if (!trimmed.startsWith("[") || !trimmed.endsWith("]")) return null
        val inner = trimmed.substring(1, trimmed.length - 1).trim()
        if (inner.isEmpty()) return null
        return inner.substringBefore(",").trim().toDoubleOrNull()
    }

    private fun escapeJson(value: String): String {
        val out = StringBuilder(value.length)
        for (ch in value) {
            when (ch) {
                '"' -> out.append("\\\"")
                '\\' -> out.append("\\\\")
                '\n' -> out.append("\\n")
                '\r' -> out.append("\\r")
                '\t' -> out.append("\\t")
                else -> if (ch.code < 0x20) {
                    out.append("\\u%04x".format(ch.code))
                } else {
                    out.append(ch)
                }
            }
        }
        return out.toString()
    }

    private external fun nativeParseChapterNumbers(requestJson: String): String?
}
// KMK <--
