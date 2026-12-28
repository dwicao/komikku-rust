package eu.kanade.tachiyomi.ui.reader.loader

import android.app.Application
import com.hippo.unifile.UniFile
// KMK -->
import eu.kanade.tachiyomi.data.download.RustDownloader
// KMK <--
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.ui.reader.model.ReaderPage
import eu.kanade.tachiyomi.ui.reader.setting.ReaderPreferences
import eu.kanade.tachiyomi.util.lang.compareToCaseInsensitiveNaturalOrder
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import mihon.core.archive.ArchiveReader
import tachiyomi.core.common.util.system.ImageUtil
import uy.kohesive.injekt.injectLazy
import java.io.File

/**
 * Loader used to load a chapter from an archive file.
 */
internal class ArchivePageLoader(
    private val reader: ArchiveReader,
    // KMK -->
    // File-backed archive path for the Rust STORE fast path; null for
    // SAF/content-backed archives, which keep the mmap reader untouched.
    private val archiveFile: File? = null,
    // KMK <--
) : PageLoader() {

    // KMK -->
    private var entryNames: List<String> = emptyList()
    // KMK <--
    // SY -->
    private val mutex = Mutex()
    private val context: Application by injectLazy()
    private val readerPreferences: ReaderPreferences by injectLazy()
    private val tmpDir = File(context.externalCacheDir, "reader_${reader.archiveHashCode}").also {
        it.deleteRecursively()
    }

    init {
        reader.wrongPassword?.let { wrongPassword ->
            if (wrongPassword) {
                error("Incorrect archive password")
            }
        }
        if (readerPreferences.archiveReaderMode.get() == ReaderPreferences.ArchiveReaderMode.CACHE_TO_DISK) {
            tmpDir.mkdirs()
            reader.useEntries { entries ->
                entries
                    .filter { it.isFile && ImageUtil.isImage(it.name) { reader.getInputStream(it.name)!! } }
                    .sortedWith { f1, f2 -> f1.name.compareToCaseInsensitiveNaturalOrder(f2.name) }
                    .forEach { entry ->
                        File(tmpDir, entry.name.substringAfterLast("/"))
                            .also { it.createNewFile() }
                            .outputStream()
                            .use { output ->
                                reader.getInputStream(entry.name)?.use { input ->
                                    input.copyTo(output)
                                }
                            }
                    }
            }
        }
    }
    // SY <--

    override var isLocal: Boolean = true

    override suspend fun getPages(): List<ReaderPage> = reader.useEntries { entries ->
        // SY -->
        if (readerPreferences.archiveReaderMode.get() == ReaderPreferences.ArchiveReaderMode.CACHE_TO_DISK) {
            return DirectoryPageLoader(UniFile.fromFile(tmpDir)!!).getPages()
        }
        // SY <--
        // KMK -->
        val sortedEntries = entries
            .filter { it.isFile && ImageUtil.isImage(it.name) { reader.getInputStream(it.name)!! } }
            .sortedWith { f1, f2 -> f1.name.compareToCaseInsensitiveNaturalOrder(f2.name) }
            .toList()
        entryNames = sortedEntries.map { it.name }
        sortedEntries
            .mapIndexed { i, entry ->
            // KMK <--
                // SY -->
                val imageBytesDeferred: Deferred<ByteArray>? =
                    when (readerPreferences.archiveReaderMode.get()) {
                        ReaderPreferences.ArchiveReaderMode.LOAD_INTO_MEMORY -> {
                            CoroutineScope(Dispatchers.IO).async {
                                mutex.withLock {
                                    reader.getInputStream(entry.name)!!.buffered().use { stream ->
                                        stream.readBytes()
                                    }
                                }
                            }
                        }

                        else -> null
                    }
                val imageBytes by lazy { runBlocking { imageBytesDeferred?.await() } }
                // SY <--
                ReaderPage(i).apply {
                    // SY -->
                    stream = {
                        // KMK -->
                        // Rust STORE slice fast path (Phase 8): cached
                        // central directory + positional copy. DEFLATE,
                        // encrypted and SAF archives decline inside Rust
                        // and keep the mmap/libarchive stream below.
                        rustExtractedFile(entry.name)?.inputStream()
                            ?: imageBytes?.copyOf()?.inputStream()
                            ?: reader.getInputStream(entry.name)!!
                        // KMK <--
                    }
                    // SY <--
                    status = Page.State.Ready
                }
            }
            .toList()
    }

    override suspend fun loadPage(page: ReaderPage) {
        check(!isRecycled)
        // KMK -->
        // Bounded prefetch of the next pages into the Rust CD/page caches;
        // cancellation is implicit (recycle drops entryNames relevance).
        archiveFile?.let { archive ->
            try {
                val next = entryNames.drop(page.index + 1).take(3)
                if (next.isNotEmpty()) {
                    RustDownloader.prefetchCbz(archive.absolutePath, next)
                }
            } catch (e: Throwable) {
                // Best effort: the reader falls back to on-demand reads.
            }
        }
        // KMK <--
    }

    // KMK -->
    /**
     * Extracts one STORE entry through Rust into the reader tmp dir.
     * Returns null for every ineligible case (SAF path, encrypted archive,
     * DEFLATE entry, Rust unavailable/failure) so the caller keeps the
     * established stream source.
     */
    private fun rustExtractedFile(entryName: String): File? {
        val archive = archiveFile ?: return null
        if (reader.encrypted || !RustDownloader.isAvailable) return null
        return try {
            tmpDir.mkdirs()
            val dest = File(tmpDir, "rust_${entryName.hashCode()}.bin")
            if (RustDownloader.extractStoredEntry(archive.absolutePath, entryName, dest.absolutePath)) {
                dest
            } else {
                null
            }
        } catch (e: Throwable) {
            null
        }
    }
    // KMK <--

    override fun recycle() {
        super.recycle()
        reader.close()
        // SY -->
        tmpDir.deleteRecursively()
        // SY <--
    }
}
