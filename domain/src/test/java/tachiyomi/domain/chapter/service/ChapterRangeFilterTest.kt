package tachiyomi.domain.chapter.service

import io.kotest.matchers.shouldBe
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.parallel.Execution
import org.junit.jupiter.api.parallel.ExecutionMode
import tachiyomi.domain.chapter.model.Chapter

@Execution(ExecutionMode.CONCURRENT)
class ChapterRangeFilterTest {

    @Test
    fun `filterByChapterRange is inclusive of both bounds`() {
        val chapters = listOf(49.0, 50.0, 75.0, 100.0, 101.0).map { chapter(it) }

        chapters.filterByChapterRange(50.0, 100.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(50.0, 75.0, 100.0)
    }

    @Test
    fun `filterByChapterRange supports fractional chapter numbers`() {
        val chapters = listOf(10.0, 10.5, 11.0).map { chapter(it) }

        chapters.filterByChapterRange(10.0, 11.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(10.0, 10.5, 11.0)
        chapters.filterByChapterRange(11.0, 12.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(11.0)
    }

    @Test
    fun `filterByChapterRange excludes unrecognized chapter numbers`() {
        val chapters = listOf(-1.0, 0.0, 1.0).map { chapter(it) }

        chapters.filterByChapterRange(0.0, 10.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(0.0, 1.0)
    }

    @Test
    fun `filterByChapterRange can restrict to unread chapters`() {
        val chapters = listOf(
            chapter(1.0, read = true),
            chapter(2.0, read = false),
            chapter(3.0, read = true),
        )

        chapters.filterByChapterRange(1.0, 3.0, unreadOnly = true)
            .map { it.chapterNumber } shouldBe listOf(2.0)
        chapters.filterByChapterRange(1.0, 3.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(1.0, 2.0, 3.0)
    }

    @Test
    fun `filterByChapterRange preserves input order`() {
        val chapters = listOf(3.0, 1.0, 2.0).map { chapter(it) }

        chapters.filterByChapterRange(1.0, 3.0, unreadOnly = false)
            .map { it.chapterNumber } shouldBe listOf(3.0, 1.0, 2.0)
    }

    @Test
    fun `filterByChapterRange returns empty when from is greater than to`() {
        val chapters = listOf(1.0, 50.0, 100.0).map { chapter(it) }

        chapters.filterByChapterRange(100.0, 50.0, unreadOnly = false) shouldBe emptyList()
    }

    private fun chapter(number: Double, read: Boolean = false) = Chapter.create().copy(
        chapterNumber = number,
        read = read,
    )
}
