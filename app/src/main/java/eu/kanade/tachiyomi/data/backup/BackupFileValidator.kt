package eu.kanade.tachiyomi.data.backup

import android.content.Context
import android.net.Uri
import eu.kanade.tachiyomi.data.download.RustDownloader
import eu.kanade.tachiyomi.data.track.TrackerManager
import tachiyomi.domain.source.service.SourceManager
import uy.kohesive.injekt.Injekt
import uy.kohesive.injekt.api.get

class BackupFileValidator(
    private val context: Context,

    private val sourceManager: SourceManager = Injekt.get(),
    private val trackerManager: TrackerManager = Injekt.get(),
) {

    /**
     * Checks for critical backup file data.
     *
     * @return List of missing sources or missing trackers.
     */
    fun validate(uri: Uri): Results {
        // KMK -->
        // Rust streaming pre-check for file-backed backups: a corrupt gzip
        // stream is exactly what BackupDecoder below would reject, so fail
        // fast here. Protobuf framing findings stay advisory — the schema
        // checks below remain authoritative.
        if (uri.scheme == "file") {
            val path = uri.path
            if (path != null) {
                val report = RustDownloader.validateBackup(path)
                if (report != null && report.optBoolean("ok", false) && !report.optBoolean("gzip_ok", true)) {
                    throw IllegalStateException("Invalid backup file: corrupt gzip stream")
                }
            }
        }
        // KMK -->
        // SAF content:// backups (the common restore path) get the same
        // streaming pre-check over a detached fd: detachFd transfers
        // ownership to Rust, which closes the fd after reading, so the
        // ParcelFileDescriptor is deliberately not closed here. Any
        // failure falls through to the authoritative Kotlin decode.
        // KMK <--
        if (uri.scheme == "content" && RustDownloader.isAvailable) {
            try {
                val pfd = context.contentResolver.openFileDescriptor(uri, "r")
                if (pfd != null) {
                    val report = RustDownloader.validateBackupFd(pfd.detachFd())
                    if (report != null && report.optBoolean("ok", false) && !report.optBoolean("gzip_ok", true)) {
                        throw IllegalStateException("Invalid backup file: corrupt gzip stream")
                    }
                }
            } catch (e: IllegalStateException) {
                throw e
            } catch (e: Throwable) {
                // Fall through to BackupDecoder below.
            }
        }
        // KMK <--

        val backup = try {
            BackupDecoder(context).decode(uri)
        } catch (e: Exception) {
            throw IllegalStateException(e)
        }

        val sources = backup.backupSources.associate { it.sourceId to it.name }
        val missingSources = sources
            .filter { sourceManager.get(it.key) == null }
            .values.map {
                val id = it.toLongOrNull()
                if (id == null) {
                    it
                } else {
                    sourceManager.getOrStub(id).toString()
                }
            }
            .distinct()
            .sorted()

        val trackers = backup.backupManga
            .flatMap { it.tracking }
            .map { it.syncId }
            .distinct()
        val missingTrackers = trackers
            .mapNotNull { trackerManager.get(it.toLong()) }
            .filter { !it.isLoggedIn }
            .map { it.name }
            .sorted()

        return Results(missingSources, missingTrackers)
    }

    data class Results(
        val missingSources: List<String>,
        val missingTrackers: List<String>,
    )
}
