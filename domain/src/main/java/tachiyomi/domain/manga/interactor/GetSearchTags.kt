package tachiyomi.domain.manga.interactor

import exh.metadata.sql.models.SearchTag
import tachiyomi.domain.manga.repository.MangaMetadataRepository

class GetSearchTags(
    private val mangaMetadataRepository: MangaMetadataRepository,
) {

    suspend fun await(mangaId: Long): List<SearchTag> {
        return mangaMetadataRepository.getTagsById(mangaId)
    }

    // KMK -->
    suspend fun await(mangaIds: List<Long>): Map<Long, List<SearchTag>> {
        if (mangaIds.isEmpty()) return emptyMap()
        return mangaMetadataRepository.getTagsByMangaIds(mangaIds).groupBy { it.mangaId }
    }
    // KMK <--
}
