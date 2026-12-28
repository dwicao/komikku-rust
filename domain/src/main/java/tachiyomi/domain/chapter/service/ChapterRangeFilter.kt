package tachiyomi.domain.chapter.service

import tachiyomi.domain.chapter.model.Chapter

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

/**
 * Outcome of [resolveChaptersInRange]: [inRange] is every chapter whose
 * (effective) number falls in the requested range, in input order;
 * [chapters] additionally drops read chapters when unreadOnly was set.
 */
data class ChapterRangeResolution(
    val inRange: List<Chapter>,
    val chapters: List<Chapter>,
    val usedPositionalFallback: Boolean,
)

/**
 * Resolves a user-typed chapter range (`from`..`to`, chapter-number
 * semantics) against the full chapter list, resilient to messy source
 * numbering:
 *
 * * the effective number is the stored one when sane (>= 0, which keeps
 *   0-based sources working), otherwise the chapter name is re-parsed with
 *   [ChapterRecognition] — titled chapters like "Chapter 281 Awal Mula
 *   Kebangkitan" whose stored number is -1 still resolve to 281;
 * * a chapter matches when its effective number is in `[from, to + 1)`, so
 *   fractional chapters (12.5) belong to the range of their integer part;
 * * chapters that are still unparseable are interpolated between their
 *   nearest numbered neighbors by sourceOrder (extrapolated at the ends),
 *   so an oddly named chapter between 280 and 282 is counted as 281
 *   instead of silently dropped;
 * * when fewer than half the chapters have any usable number, matching by
 *   number is meaningless and the resolver falls back to the positional
 *   slice (see [filterByChapterPosition]).
 */
fun resolveChaptersInRange(
    chapters: List<Chapter>,
    mangaTitle: String,
    from: Int,
    to: Int,
    unreadOnly: Boolean,
): ChapterRangeResolution {
    if (chapters.isEmpty() || from > to || to < 0) {
        return ChapterRangeResolution(emptyList(), emptyList(), usedPositionalFallback = false)
    }

    val effective = chapters.map { effectiveChapterNumber(it, mangaTitle) }
    val parseableCount = effective.count { it != null }

    val (selected, usedFallback) = if (parseableCount * 2 < chapters.size) {
        chapters.filterByChapterPosition(from, to) to true
    } else {
        val filled = interpolateUnparseable(chapters, effective)
        chapters.filterIndexed { index, _ ->
            val effNumber = filled[index]
            effNumber != null && effNumber >= from && effNumber < to.toDouble() + 1.0
        } to false
    }

    val afterReadFilter = if (unreadOnly) {
        selected.filter { !it.read }
    } else {
        selected
    }
    return ChapterRangeResolution(
        inRange = selected,
        chapters = afterReadFilter,
        usedPositionalFallback = usedFallback,
    )
}

private fun effectiveChapterNumber(chapter: Chapter, mangaTitle: String): Double? {
    val stored = chapter.chapterNumber
    if (stored >= 0.0) return stored
    val parsed = ChapterRecognition.parseChapterNumber(mangaTitle, chapter.name, null)
    return parsed.takeIf { it >= 0.0 }
}

private fun interpolateUnparseable(
    chapters: List<Chapter>,
    effective: List<Double?>,
): List<Double?> {
    if (effective.none { it != null }) return effective

    val filled = effective.toMutableList()
    val bySourceOrder = chapters.indices.sortedBy { chapters[it].sourceOrder }
    var index = 0
    while (index < bySourceOrder.size) {
        if (filled[bySourceOrder[index]] != null) {
            index++
            continue
        }
        var runEnd = index
        while (runEnd < bySourceOrder.size && filled[bySourceOrder[runEnd]] == null) {
            runEnd++
        }
        val previous = if (index > 0) filled[bySourceOrder[index - 1]] else null
        val next = if (runEnd < bySourceOrder.size) filled[bySourceOrder[runEnd]] else null
        val runLength = runEnd - index
        for (offset in 0 until runLength) {
            val interpolated = when {
                previous != null && next != null -> {
                    previous + (next - previous) * (offset + 1).toDouble() / (runLength + 1).toDouble()
                }
                previous != null -> previous + (offset + 1).toDouble()
                next != null -> next - (runLength - offset).toDouble()
                else -> null
            }
            filled[bySourceOrder[index + offset]] = interpolated
        }
        index = runEnd
    }
    return filled
}
// KMK <--
