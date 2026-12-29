package eu.kanade.tachiyomi.ui.library

import eu.kanade.tachiyomi.data.download.RustDownloader

// KMK -->
/**
 * Bridge to the Rust in-memory library index (`komikku-domain`): a
 * trigram-accelerated search over the whole library that returns compact
 * manga-id sets instead of re-filtering full objects on the JVM heap.
 *
 * Kotlin keeps the database and every query semantic (field operators,
 * namespace components, tracker filters, metadata sources). This bridge
 * is only consulted for plain-text queries incl. simple `-word`
 * exclusions (see the guarded call site in
 * `LibraryScreenModel.filterLibrary`); any failure returns null and
 * the existing Kotlin search engine runs untouched. The wire codec
 * also carries category/flag filters (unread/started/completed/
 * downloaded/bookmarked/favorite) for callers that can express them;
 * the current call site passes defaults and lets Kotlin apply its
 * display filters itself exactly as before.
 *
 * The first sync uploads a full binary snapshot; later library changes
 * are diffed by per-item hash and sent as incremental upserts/deletes,
 * never per keystroke or per item across JNI.
 */
object RustLibraryIndex {

    // KMK -->
    // Per-manga hash of everything encodeEntries writes; diffing this
    // against the previous snapshot yields the incremental upsert/delete
    // sets for nativeLibIndexUpsert/Delete.
    @Volatile
    private var lastItemHashes: Map<Long, Long> = emptyMap()
    // KMK <--

    @Volatile
    private var synced: Boolean = false

    /**
     * Ensures the Rust index mirrors [items], then searches [query].
     * Returns the matching manga ids, or null when Rust is unavailable,
     * the sync failed, or the index was never populated.
     */
    @Synchronized
    fun search(items: List<LibraryItem>, query: String): Set<Long>? {
        if (!RustDownloader.isAvailable || items.isEmpty()) return null
        if (!exclusionsSupported(query)) return null
        return try {
            // KMK -->
            val currentHashes = items.associate { it.id to perItemHash(it) }
            if (!synced) {
                if (!RustDownloader.libIndexSync(encodeEntries(items))) return null
                lastItemHashes = currentHashes
                synced = true
            } else if (currentHashes != lastItemHashes) {
                val upserts = items.filter { lastItemHashes[it.id] != currentHashes[it.id] }
                val deletions = lastItemHashes.keys.filter { it !in currentHashes }
                if (upserts.isNotEmpty() && !RustDownloader.libIndexUpsert(encodeEntries(upserts))) {
                    synced = false
                    return null
                }
                if (deletions.isNotEmpty() && !RustDownloader.libIndexDelete(encodeIds(deletions))) {
                    synced = false
                    return null
                }
                lastItemHashes = currentHashes
            }
            // KMK <--
            val request = RustDownloader.BinaryWriter()
                .string(query)
                .u8(0) // sort by relevance; Kotlin re-sorts for display anyway
                .u8(0) // unreadOnly off (Kotlin applies display filters itself)
                .i64(-1) // no category restriction
                .i64(-1) // no source restriction
                .u32(0) // flags mask off (codec-ready; see class doc)
                .toByteArray()
            RustDownloader.libIndexSearch(request)?.toSet()
        } catch (e: Throwable) {
            null
        }
    }

    // KMK -->
    /**
     * Hash over every field [encodeEntries] writes for this item, so a
     * change in any of them is detected for incremental sync.
     */
    private fun perItemHash(item: LibraryItem): Long {
        val libraryManga = item.libraryManga
        val manga = libraryManga.manga
        var entry = item.id * 31 + manga.source
        entry = entry * 31 + libraryManga.unreadCount
        entry = entry * 31 + libraryManga.readCount
        entry = entry * 31 + libraryManga.lastRead
        entry = entry * 31 + libraryManga.latestUpload
        entry = entry * 31 + manga.status
        entry = entry * 31 + if (manga.favorite) 1 else 0
        entry = entry * 31 + libraryManga.categories.hashCode()
        entry = entry * 31 + item.downloadCount
        entry = entry * 31 + libraryManga.bookmarkCount
        entry = entry * 31 + manga.title.hashCode()
        entry = entry * 31 + manga.author.hashCode()
        entry = entry * 31 + manga.artist.hashCode()
        entry = entry * 31 + manga.description.hashCode()
        entry = entry * 31 + (item.source?.name.orEmpty()).hashCode()
        entry = entry * 31 + manga.genre.hashCode()
        return entry
    }

    private fun encodeIds(ids: List<Long>): ByteArray {
        val writer = RustDownloader.BinaryWriter()
        writer.u32(ids.size)
        for (id in ids) {
            writer.i64(id)
        }
        return writer.toByteArray()
    }
    // KMK <--

    private fun encodeEntries(items: List<LibraryItem>): ByteArray {
        val writer = RustDownloader.BinaryWriter()
        writer.u32(items.size)
        for (item in items) {
            val libraryManga = item.libraryManga
            val manga = libraryManga.manga
            writer.i64(manga.id)
            writer.i64(manga.source)
            writer.i64(libraryManga.unreadCount)
            writer.i64(libraryManga.readCount)
            writer.i64(libraryManga.lastRead)
            writer.i64(libraryManga.latestUpload)
            writer.i64(manga.status)
            writer.u8(if (manga.favorite) 1 else 0)
            writer.u32(libraryManga.categories.size)
            for (categoryId in libraryManga.categories) {
                writer.i64(categoryId)
            }
            writer.string(manga.title)
            writer.string(manga.author.orEmpty())
            writer.string(manga.artist.orEmpty())
            writer.string(manga.description.orEmpty())
            writer.string(item.source?.name.orEmpty())
            writer.stringList(emptyList()) // aliases come from metadata sources (Kotlin-guarded out)
            writer.stringList(manga.genre.orEmpty())
            writer.i64(item.downloadCount)
            writer.i64(libraryManga.bookmarkCount)
        }
        return writer.toByteArray()
    }

    /**
     * True when every `-word` exclusion token is a simple term the Rust
     * index tokenizes the same way (single leading dash, at least one
     * letter/digit). Anything fancier keeps the Kotlin engine.
     */
    private fun exclusionsSupported(query: String): Boolean {
        for (token in query.split(' ', '\t', '\n', '\r')) {
            if (token.length > 1 && token[0] == '-') {
                val term = token.substring(1)
                if (term[0] == '-' || term.none { it.isLetterOrDigit() }) return false
            }
        }
        return true
    }
}
// KMK <--
