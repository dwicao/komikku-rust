package eu.kanade.tachiyomi.data.coil

import coil3.ImageLoader
import coil3.decode.DataSource
import coil3.decode.ImageSource
import coil3.fetch.FetchResult
import coil3.fetch.Fetcher
import coil3.fetch.SourceFetchResult
import coil3.request.Options
import eu.kanade.tachiyomi.data.download.RustDownloader
import okio.FileSystem
import okio.Path.Companion.toOkioPath
import java.io.File
import java.io.IOException

// KMK -->
/**
 * Opt-in Coil [Fetcher] for online page images (Phase 10): when (and only
 * when) a request sets the `rustPageFetch` extra, the URL is downloaded by
 * the Rust engine straight to a temp file — shared connection pool,
 * per-host gates, conditional-request cache — and Coil decodes from that
 * file. No image bytes cross JNI.
 *
 * Requests without the marker never reach this fetcher (the factory
 * declines), so the default OkHttp fetcher — including any
 * extension-provided interceptors that mutate image bytes — is untouched.
 * Headers travel via the `rustPageFetchHeaders` extra (JSON array of
 * `[name, value]` pairs built by the caller, typically from the source's
 * headers plus WebView/CookieManager cookies).
 */
class RustPageFetcher(
    private val url: String,
    private val options: Options,
) : Fetcher {

    override suspend fun fetch(): FetchResult {
        val dir = File(options.context.cacheDir, "rust_page_fetch").apply { mkdirs() }
        // Stable per-URL file: doubles as the conditional-request (304)
        // anchor. Rust overwrites it atomically on each successful fetch.
        val tempFile = File(dir, "page-${url.hashCode()}.bin")
        val result = RustDownloader.fetchToFile(
            url = url,
            destPath = tempFile.absolutePath,
            headersJson = options.rustPageFetchHeaders,
        ) ?: throw IOException("Rust page fetch failed for $url")
        if (result.optLong("bytes", 0) <= 0) {
            throw IOException("Rust page fetch produced no bytes for $url")
        }
        return SourceFetchResult(
            source = ImageSource(
                file = tempFile.toOkioPath(),
                fileSystem = FileSystem.SYSTEM,
            ),
            mimeType = null,
            dataSource = DataSource.NETWORK,
        )
    }

    class Factory : Fetcher.Factory<String> {

        override fun create(
            data: String,
            options: Options,
            imageLoader: ImageLoader,
        ): Fetcher? {
            if (!options.rustPageFetchEnabled) return null
            if (!RustDownloader.isAvailable) return null
            return RustPageFetcher(data, options)
        }
    }
}
// KMK <--
