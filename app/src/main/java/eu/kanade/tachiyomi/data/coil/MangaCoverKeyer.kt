package eu.kanade.tachiyomi.data.coil

import coil3.key.Keyer
import coil3.request.Options
import coil3.size.pxOrElse
import eu.kanade.domain.manga.model.hasCustomCover
import eu.kanade.tachiyomi.data.cache.CoverCache
import tachiyomi.domain.manga.model.MangaCover
import uy.kohesive.injekt.Injekt
import uy.kohesive.injekt.api.get
import java.util.concurrent.ConcurrentHashMap
import tachiyomi.domain.manga.model.Manga as DomainManga

class MangaKeyer : Keyer<DomainManga> {
    override fun key(data: DomainManga, options: Options): String {
        return if (data.hasCustomCover()) {
            "${data.id};${data.coverLastModified}"
        } else {
            "${data.thumbnailUrl};${data.coverLastModified}"
        }
    }
}

class MangaCoverKeyer(
    private val coverCache: CoverCache = Injekt.get(),
) : Keyer<MangaCover> {

    // KMK -->
    // Memoized custom-cover existence per (mangaId, lastModified):
    // key() runs on every scroll bind, and a File.exists() stat per
    // bind is wasted work; a cover change bumps lastModified, which
    // is part of both the memo key and the cache key below.
    // KMK <--
    private val customCoverMemo = ConcurrentHashMap<Long, Pair<Long, Boolean>>()

    private fun hasCustomCover(mangaId: Long, lastModified: Long): Boolean {
        val memo = customCoverMemo[mangaId]
        if (memo != null && memo.first == lastModified) {
            return memo.second
        }
        val exists = coverCache.getCustomCoverFile(mangaId).exists()
        customCoverMemo[mangaId] = lastModified to exists
        return exists
    }

    override fun key(data: MangaCover, options: Options): String {
        val base = if (hasCustomCover(data.mangaId, data.lastModified)) {
            "${data.mangaId};${data.lastModified}"
        } else {
            "${data.url};${data.lastModified}"
        }
        // KMK -->
        // Size class must be part of the key: grid-sized requests are
        // served the 640px Rust thumbnail while detail-sized requests
        // get the full cover (see MangaCoverFetcher.rustThumbnail).
        // Sharing one key let Coil replay the upscaled thumbnail in
        // the DeX detail view (or the full-res cover in the grid).
        // KMK <--
        val requested = maxOf(
            options.size.width.pxOrElse { Int.MAX_VALUE },
            options.size.height.pxOrElse { Int.MAX_VALUE },
        )
        return if (requested in 1..1024) "$base;thumb" else base
    }
}
