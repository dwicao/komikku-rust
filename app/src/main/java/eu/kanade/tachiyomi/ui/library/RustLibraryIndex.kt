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
 * The snapshot is binary-encoded once per library change (fingerprint
 * check), never per keystroke or per item across JNI.
 */
object RustLibraryIndex {

    @Volatile
    private var lastFingerprint: Long = 0L

    @Volatile
    private var synced: Boolean = false

    /**
     * Ensures the Rust index mirrors [items], then searches [query].
     * Returns the matching manga ids, or null when Rust is unavailable,
     * the sync failed, or the index was never populated.
     */
    fun search(items: List<LibraryItem>, query: String): Set<Long>? {
        if (!RustDownloader.isAvailable || items.isEmpty()) return null
        if (!exclusionsSupported(query)) return null
        return try {
            val fingerprint = computeFingerprint(items)
            if (!synced || fingerprint != lastFingerprint) {
                val payload = encodeEntries(items)
                if (!RustDownloader.libIndexSync(payload)) return null
                lastFingerprint = fingerprint
                synced = true
            }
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

    private fun computeFingerprint(items: List<LibraryItem>): Long {
        var hash = items.size.toLong()
        for (item in items) {
            val manga = item.libraryManga
            var entry = item.id * 31 + manga.unreadCount
            entry = entry * 31 + manga.readCount
            entry = entry * 31 + manga.lastRead
            entry = entry * 31 + manga.latestUpload
            entry = entry * 31 + manga.manga.title.hashCode()
            entry = entry * 31 + manga.categories.hashCode()
            entry = entry * 31 + item.downloadCount
            entry = entry * 31 + manga.bookmarkCount
            hash = hash * 31 + entry
        }
        return hash
    }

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
