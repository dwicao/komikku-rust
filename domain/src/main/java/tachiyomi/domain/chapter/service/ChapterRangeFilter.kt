package tachiyomi.domain.chapter.service

import tachiyomi.domain.chapter.model.Chapter

// KMK -->
/**
 * Returns the chapters whose recognized chapter number falls inside the
 * inclusive [from]..[to] range, preserving the input order.
 *
 * Chapters with an unrecognized number (e.g. specials a source never
 * numbered) are always excluded: they cannot be placed inside a numeric
 * range, and silently guessing a position for them would download
 * chapters the user did not ask for.
 */
fun List<Chapter>.filterByChapterRange(
    from: Double,
    to: Double,
    unreadOnly: Boolean,
): List<Chapter> = filter { chapter ->
    chapter.isRecognizedNumber &&
        chapter.chapterNumber in from..to &&
        (!unreadOnly || !chapter.read)
}
// KMK <--
