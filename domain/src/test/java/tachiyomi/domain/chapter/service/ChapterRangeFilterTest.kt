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

    // KMK -->
    private fun rangeChapter(
        name: String,
        number: Double,
        sourceOrder: Long,
        read: Boolean = false,
    ) = Chapter.create().copy(
        name = name,
        chapterNumber = number,
        sourceOrder = sourceOrder,
        read = read,
    )

    @Test
    fun `resolveChaptersInRange includes titled chapters with unparsed stored numbers`() {
        // The reported pattern: plain chapters up to 280, then titled
        // chapters from 281 whose stored number never got parsed (-1).
        val chapters = (0..300).map { i ->
            if (i <= 280) {
                rangeChapter("Chapter $i", i.toDouble(), i.toLong())
            } else {
                rangeChapter("Chapter $i Awal Mula Kebangkitan", -1.0, i.toLong())
            }
        }

        val titled = resolveChaptersInRange(chapters, "Test Manga", 281, 300, unreadOnly = false)
        titled.chapters.map { it.name } shouldBe (281..300).map { "Chapter $it Awal Mula Kebangkitan" }
        titled.usedPositionalFallback shouldBe false

        val boundary = resolveChaptersInRange(chapters, "Test Manga", 279, 282, unreadOnly = false)
        boundary.inRange.map { it.name } shouldBe listOf(
            "Chapter 279",
            "Chapter 280",
            "Chapter 281 Awal Mula Kebangkitan",
            "Chapter 282 Awal Mula Kebangkitan",
        )
    }

    @Test
    fun `resolveChaptersInRange includes fractional chapters by integer part`() {
        val chapters = listOf(
            rangeChapter("Chapter 12", 12.0, 0),
            rangeChapter("Chapter 12.5", 12.5, 1),
            rangeChapter("Chapter 13", 13.0, 2),
        )

        resolveChaptersInRange(chapters, "Test Manga", 12, 12, unreadOnly = false)
            .chapters.map { it.name } shouldBe listOf("Chapter 12", "Chapter 12.5")
        resolveChaptersInRange(chapters, "Test Manga", 13, 13, unreadOnly = false)
            .chapters.map { it.name } shouldBe listOf("Chapter 13")
    }

    @Test
    fun `resolveChaptersInRange interpolates unparseable chapters between numbered neighbors`() {
        val chapters = listOf(
            rangeChapter("Chapter 1", 1.0, 0),
            rangeChapter("Chapter 2", 2.0, 1),
            rangeChapter("Prolog", -1.0, 2),
            rangeChapter("Chapter 4", 4.0, 3),
            rangeChapter("Chapter 5", 5.0, 4),
        )

        resolveChaptersInRange(chapters, "Test Manga", 2, 4, unreadOnly = false)
            .inRange.map { it.name } shouldBe listOf("Chapter 2", "Prolog", "Chapter 4")
    }

    @Test
    fun `resolveChaptersInRange falls back to positions when most chapters are unparseable`() {
        val chapters = ('A'..'J').mapIndexed { index, letter ->
            rangeChapter("Prolog $letter", -1.0, index.toLong())
        }

        val resolution = resolveChaptersInRange(chapters, "Test Manga", 2, 4, unreadOnly = false)
        resolution.chapters.map { it.name } shouldBe listOf("Prolog B", "Prolog C", "Prolog D")
        resolution.usedPositionalFallback shouldBe true
    }

    @Test
    fun `resolveChaptersInRange applies unreadOnly without shrinking inRange`() {
        val chapters = listOf(
            rangeChapter("Chapter 1", 1.0, 0),
            rangeChapter("Chapter 2", 2.0, 1, read = true),
            rangeChapter("Chapter 3", 3.0, 2),
        )

        val resolution = resolveChaptersInRange(chapters, "Test Manga", 1, 3, unreadOnly = true)
        resolution.inRange.map { it.name } shouldBe listOf("Chapter 1", "Chapter 2", "Chapter 3")
        resolution.chapters.map { it.name } shouldBe listOf("Chapter 1", "Chapter 3")
    }

    @Test
    fun `resolveChaptersInRange includes chapter zero for zero-based sources`() {
        val chapters = listOf(
            rangeChapter("Chapter 0", 0.0, 0),
            rangeChapter("Chapter 1", 1.0, 1),
            rangeChapter("Chapter 2", 2.0, 2),
        )

        resolveChaptersInRange(chapters, "Test Manga", 0, 1, unreadOnly = false)
            .chapters.map { it.name } shouldBe listOf("Chapter 0", "Chapter 1")
    }

    @Test
    fun `resolveChaptersInRange returns empty for invalid ranges`() {
        val chapters = listOf(rangeChapter("Chapter 1", 1.0, 0))

        resolveChaptersInRange(chapters, "Test Manga", 5, 3, unreadOnly = false)
            .inRange shouldBe emptyList()
        resolveChaptersInRange(emptyList(), "Test Manga", 1, 9, unreadOnly = false)
            .inRange shouldBe emptyList()
    }
    // KMK <--

    private fun chapter(number: Double) = Chapter.create().copy(
        chapterNumber = number,
    )
}
