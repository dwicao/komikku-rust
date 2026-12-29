package eu.kanade.tachiyomi.ui.reader.loader

import android.app.Application
import com.hippo.unifile.UniFile
import eu.kanade.tachiyomi.data.download.RustDownloader
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.ui.reader.model.ReaderPage
import eu.kanade.tachiyomi.ui.reader.setting.ReaderPreferences
import eu.kanade.tachiyomi.util.lang.compareToCaseInsensitiveNaturalOrder
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import mihon.core.archive.ArchiveReader
import tachiyomi.core.common.util.system.ImageUtil
import uy.kohesive.injekt.injectLazy
import java.io.File
import java.io.InputStream
import java.io.RandomAccessFile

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

    // Rust binary batch listing (one call per chapter open): STORE
    // payload offsets for zero-copy slice reads. Null for SAF archives,
    // encrypted archives, and every Rust failure.
    private var batchEntries: Map<String, RustDownloader.CbzEntry>? = null
    // KMK <--
    // KMK -->
    // Loader-owned scope for LOAD_INTO_MEMORY preloads: cancelled in
    // recycle() so leaving the chapter stops in-flight archive reads
    // instead of leaking untracked async jobs per entry.
    // KMK <--
    private val loadScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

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
        // KMK -->
        batchEntries = archiveFile?.let { archive ->
            if (reader.encrypted) {
                null
            } else {
                RustDownloader.listCbzEntriesBinary(archive.absolutePath)?.associateBy { it.name }
            }
        }
        // KMK <--
        sortedEntries
            .mapIndexed { i, entry ->
                // KMK <--
                // SY -->
                val imageBytesDeferred: Deferred<ByteArray>? =
                    when (readerPreferences.archiveReaderMode.get()) {
                        ReaderPreferences.ArchiveReaderMode.LOAD_INTO_MEMORY -> {
                            // KMK -->
                            loadScope.async {
                                // KMK <--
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
                        // Rust STORE slice fast path: zero-copy bounded
                        // positional read from the archive file (binary
                        // batch offsets). DEFLATE falls back to Rust
                        // extraction, everything else to the mmap reader.
                        rustSliceStream(entry.name)
                            // KMK -->
                            ?: rustExtractedFile(entry.name, i)?.inputStream()
                            // KMK <--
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
     * Bounded positional stream over one STORE entry's payload inside
     * the archive file: no temp-file extraction and no page bytes held
     * in Rust memory. Null for DEFLATE/encrypted/unknown entries and
     * every bounds or IO failure (the next fallback then runs).
     */
    private fun rustSliceStream(entryName: String): InputStream? {
        val archive = archiveFile ?: return null
        if (reader.encrypted || !RustDownloader.isAvailable) return null
        val entry = batchEntries?.get(entryName) ?: return null
        if (!entry.stored || entry.encrypted) return null
        return try {
            SliceInputStream(archive, entry.dataOffset, entry.compressedSize)
        } catch (e: Throwable) {
            null
        }
    }

    /**
     * Extracts one STORE entry through Rust into the reader tmp dir.
     * Returns null for every ineligible case (SAF path, encrypted archive,
     * DEFLATE entry, Rust unavailable/failure) so the caller keeps the
     * established stream source.
     */
    // KMK -->
    // Dest is keyed by page index (unique per chapter), not a 32-bit
    // name hash that could collide across entries and overwrite a
    // file another stream is still reading.
    // KMK <--
    private fun rustExtractedFile(entryName: String, index: Int): File? {
        val archive = archiveFile ?: return null
        if (reader.encrypted || !RustDownloader.isAvailable) return null
        // Skip redundant JNI call when the batch central-directory listing
        // already told us this entry is not plain STORE.
        val known = batchEntries?.get(entryName)
        if (known != null && (!known.stored || known.encrypted)) return null
        return try {
            tmpDir.mkdirs()
            val dest = File(tmpDir, "rust_$index.bin")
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
        // KMK -->
        loadScope.cancel()
        // KMK <--
        super.recycle()
        reader.close()
        // SY -->
        tmpDir.deleteRecursively()
        // SY <--
    }
}

// KMK -->
/**
 * Read-only bounded stream over `[offset, offset + length)` of a file,
 * using positional reads only. Construction validates the range
 * against the live file size, so truncated archives fail fast here
 * instead of mid-decode.
 */
private class SliceInputStream(file: File, offset: Long, length: Long) : InputStream() {

    init {
        val fileLength = file.length()
        require(offset >= 0 && length >= 0 && length <= fileLength - offset) {
            "slice out of bounds: offset=$offset length=$length file=$fileLength"
        }
    }

    private val input = RandomAccessFile(file, "r").also { it.seek(offset) }

    private var remaining = length
    private val oneByte = ByteArray(1)

    override fun read(): Int {
        val read = read(oneByte, 0, 1)
        return if (read < 0) -1 else oneByte[0].toInt() and 0xFF
    }

    override fun read(buffer: ByteArray, off: Int, len: Int): Int {
        if (remaining <= 0L) return -1
        val toRead = minOf(len.toLong(), remaining).toInt()
        val read = input.read(buffer, off, toRead)
        if (read > 0) remaining -= read
        return read
    }

    override fun available(): Int = minOf(remaining, Int.MAX_VALUE.toLong()).toInt()

    override fun close() {
        input.close()
    }
}
// KMK <--
