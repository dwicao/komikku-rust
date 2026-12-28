package tachiyomi.domain.chapter.service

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

    val isAvailable: Boolean by lazy {
        try {
            System.loadLibrary("komikku_downloader")
            true
        } catch (e: Throwable) {
            false
        }
    }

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
            val raw = nativeParseChapterNumbersBinary(payload)
            if (raw != null) {
                val values = BinaryCodec.readDoubles(raw)
                if (!values.isNullOrEmpty()) return values[0]
            }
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
    private external fun nativeParseChapterNumbersBinary(payload: ByteArray): ByteArray?

    /**
     * Minimal little-endian codec mirroring `komikku_domain::binary`
     * (the domain module cannot depend on the app's RustDownloader).
     * Chapter-parse request: `u32 count`, per item `string title`,
     * `string name`, `u8 hasKnown`, `f64 known?`. Response: `u32 count`
     * + `f64` each.
     */
    private object BinaryCodec {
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

        fun readDoubles(bytes: ByteArray): List<Double>? {
            if (bytes.size < 4) return null
            var pos = 0
            val count = readU32(bytes, pos) ?: return null
            pos += 4
            if (count < 0 || count > 1_000_000) return null
            val out = ArrayList<Double>(count)
            repeat(count) {
                if (pos + 8 > bytes.size) return null
                val bits = readU64(bytes, pos)
                pos += 8
                out.add(java.lang.Double.longBitsToDouble(bits))
            }
            return out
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
            val take = minOf(bytes.size, 0xFFFF)
            out.write(take and 0xFF)
            out.write((take ushr 8) and 0xFF)
            out.write(bytes, 0, take)
        }

        private fun readU32(bytes: ByteArray, pos: Int): Int? {
            if (pos + 4 > bytes.size) return null
            return (bytes[pos].toInt() and 0xFF) or
                ((bytes[pos + 1].toInt() and 0xFF) shl 8) or
                ((bytes[pos + 2].toInt() and 0xFF) shl 16) or
                ((bytes[pos + 3].toInt() and 0xFF) shl 24)
        }

        private fun readU64(bytes: ByteArray, pos: Int): Long {
            var value = 0L
            for (i in 7 downTo 0) {
                value = (value shl 8) or (bytes[pos + i].toLong() and 0xFF)
            }
            return value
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
