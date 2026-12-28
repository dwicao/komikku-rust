package tachiyomi.domain.chapter.service

import io.kotest.matchers.shouldBe
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.parallel.Execution
import org.junit.jupiter.api.parallel.ExecutionMode
import tachiyomi.domain.chapter.model.Chapter

@Execution(ExecutionMode.CONCURRENT)
class ChapterRangeFilterTest {

    @Test
    fun `filterByChapterPosition is inclusive of both bounds`() {
        val chapters = (1..5).map { chapter(it.toDouble()) }

        chapters.filterByChapterPosition(2, 4)
            .map { it.chapterNumber } shouldBe listOf(2.0, 3.0, 4.0)
    }

    @Test
    fun `filterByChapterPosition covers every chapter regardless of numbering`() {
        // The reported case: 78 chapters whose parsed numbers start at 0
        // and are partially unparseable (-1). Position 1..78 must still
        // select all of them, in list order.
        val chapters = (0..77).map { index ->
            chapter(if (index % 10 == 0) -1.0 else index.toDouble())
        }

        chapters.filterByChapterPosition(1, 78) shouldBe chapters
    }

    @Test
    fun `filterByChapterPosition clamps the end bound to the list size`() {
        val chapters = (1..3).map { chapter(it.toDouble()) }

        chapters.filterByChapterPosition(1, 999) shouldBe chapters
        chapters.filterByChapterPosition(3, 999)
            .map { it.chapterNumber } shouldBe listOf(3.0)
    }

    @Test
    fun `filterByChapterPosition clamps a start bound below 1 to the first chapter`() {
        val chapters = (1..3).map { chapter(it.toDouble()) }

        chapters.filterByChapterPosition(0, 2)
            .map { it.chapterNumber } shouldBe listOf(1.0, 2.0)
    }

    @Test
    fun `filterByChapterPosition preserves input order`() {
        val chapters = listOf(3.0, 1.0, 2.0).map { chapter(it) }

        chapters.filterByChapterPosition(1, 2)
            .map { it.chapterNumber } shouldBe listOf(3.0, 1.0)
    }

    @Test
    fun `filterByChapterPosition returns empty when from is greater than to`() {
        val chapters = (1..3).map { chapter(it.toDouble()) }

        chapters.filterByChapterPosition(3, 1) shouldBe emptyList()
    }

    @Test
    fun `filterByChapterPosition returns empty when from is beyond the list`() {
        val chapters = (1..3).map { chapter(it.toDouble()) }

        chapters.filterByChapterPosition(4, 9) shouldBe emptyList()
        emptyList<Chapter>().filterByChapterPosition(1, 9) shouldBe emptyList()
    }

    private fun chapter(number: Double) = Chapter.create().copy(
        chapterNumber = number,
    )
}
