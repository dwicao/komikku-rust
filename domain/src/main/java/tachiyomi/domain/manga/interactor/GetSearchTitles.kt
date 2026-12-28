package tachiyomi.domain.manga.interactor

import exh.metadata.sql.models.SearchTitle
import tachiyomi.domain.manga.repository.MangaMetadataRepository

class GetSearchTitles(
    private val mangaMetadataRepository: MangaMetadataRepository,
) {

    suspend fun await(mangaId: Long): List<SearchTitle> {
        return mangaMetadataRepository.getTitlesById(mangaId)
    }

    // KMK -->
    suspend fun await(mangaIds: List<Long>): Map<Long, List<SearchTitle>> {
        if (mangaIds.isEmpty()) return emptyMap()
        return mangaMetadataRepository.getTitlesByMangaIds(mangaIds).groupBy { it.mangaId }
    }
    // KMK <--
}
