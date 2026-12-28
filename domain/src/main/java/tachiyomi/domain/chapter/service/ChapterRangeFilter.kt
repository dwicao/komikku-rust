package tachiyomi.domain.chapter.service

// KMK -->
/**
 * Returns the inclusive 1-based positional slice `[from]..[to]` of this
 * list, preserving its order. Bounds are clamped to the list size, so
 * asking for `1..size` always returns every element.
 *
 * Range download is defined over positions in the displayed chapter list
 * rather than parsed chapter numbers: numbering varies wildly between
 * sources (0-based, unparseable names stored as -1, duplicated numbers,
 * volume-combined numbers), while the position a chapter occupies in
 * the list the user is looking at is exact.
 */
fun <T> List<T>.filterByChapterPosition(from: Int, to: Int): List<T> {
    if (isEmpty() || from > to || to < 1 || from > size) {
        return emptyList()
    }
    val startIndex = (from - 1).coerceAtLeast(0)
    val endIndex = (to - 1).coerceAtMost(size - 1)
    if (endIndex < startIndex) {
        return emptyList()
    }
    return subList(startIndex, endIndex + 1).toList()
}
// KMK <--
