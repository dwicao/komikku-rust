package mihon.core.archive

import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import me.zhanghai.android.libarchive.ArchiveException
import java.io.Closeable
import java.io.InputStream

class ArchiveReader(pfd: ParcelFileDescriptor) : Closeable {
    val size = pfd.statSize
    val address = Os.mmap(0, size, OsConstants.PROT_READ, OsConstants.MAP_PRIVATE, pfd.fileDescriptor, 0)

    // KMK -->
    // Entry ordinal index (name -> position) built once at init during
    // the encryption scan: getInputStream resolves the target ordinal
    // in O(1) and skips headers to it, instead of string-comparing
    // from the first entry on every call (and rescanning on misses).
    // KMK <--
    private var entryOrdinals: Map<String, Int> = emptyMap()

    // SY -->
    var encrypted: Boolean = false
        private set
    var wrongPassword: Boolean? = null
        private set
    val archiveHashCode = pfd.hashCode()

    init {
        checkEncryptionStatus()
    }
    // SY <--

    inline fun <T> useEntries(block: (Sequence<ArchiveEntry>) -> T): T = ArchiveInputStream(
        address,
        size,
        // SY -->
        encrypted,
        // SY <--
    ).use { block(generateSequence { it.getNextEntry() }) }

    fun getInputStream(entryName: String): InputStream? {
        // KMK -->
        val targetOrdinal = entryOrdinals[entryName] ?: return null
        // KMK <--
        val archive = ArchiveInputStream(address, size, /* SY --> */ encrypted /* SY <-- */)
        try {
            // KMK -->
            var ordinal = 0
            while (true) {
                val entry = archive.getNextEntry() ?: break
                if (ordinal == targetOrdinal) {
                    return archive
                }
                ordinal++
            }
            // KMK <--
        } catch (e: ArchiveException) {
            archive.close()
            throw e
        }
        archive.close()
        return null
    }

    // SY -->
    private fun checkEncryptionStatus() {
        val archive = ArchiveInputStream(address, size, false)
        var firstEncryptedName: String? = null
        try {
            // KMK -->
            // Single init pass: build the ordinal index for ALL entries
            // and remember the first encrypted one. (The original scan
            // stopped at the first encrypted entry; a full scan is a
            // header-only walk over the mmap, no entry data is read.)
            // KMK <--
            val ordinals = mutableMapOf<String, Int>()
            var nextOrdinal = 0
            while (true) {
                val entry = archive.getNextEntry() ?: break
                if (entry.name !in ordinals) {
                    ordinals[entry.name] = nextOrdinal
                }
                nextOrdinal++
                if (entry.isEncrypted && firstEncryptedName == null) {
                    firstEncryptedName = entry.name
                }
            }
            entryOrdinals = ordinals
        } catch (e: ArchiveException) {
            archive.close()
            throw e
        }
        archive.close()

        if (firstEncryptedName != null) {
            encrypted = true
            isPasswordIncorrect(firstEncryptedName)
        }
    }

    private fun isPasswordIncorrect(entryName: String) {
        try {
            getInputStream(entryName).use { stream ->
                stream!!.read()
            }
        } catch (e: ArchiveException) {
            if (e.message == "Incorrect passphrase") {
                wrongPassword = true
                return
            }
            throw e
        }
        wrongPassword = false
    }
    // SY <--

    override fun close() {
        Os.munmap(address, size)
    }
}
