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
        return try {
            val known = chapterNumber?.toString() ?: "null"
            val request = "[{\"t\":\"${escapeJson(mangaTitle)}\",\"n\":\"${escapeJson(chapterName)}\",\"k\":$known}]"
            val raw = nativeParseChapterNumbers(request) ?: return null
            parseFirstNumber(raw)
        } catch (e: Throwable) {
            null
        }
    }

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
