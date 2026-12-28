package eu.kanade.domain.source.model

import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.core.graphics.drawable.toBitmap
import eu.kanade.tachiyomi.extension.ExtensionManager
import eu.kanade.tachiyomi.extension.model.Extension
import tachiyomi.domain.source.model.Source
import uy.kohesive.injekt.Injekt
import uy.kohesive.injekt.api.get

// KMK -->
// Bounded cache (<= 64 entries, insertion-order eviction): source icons
// are static for an install, but toBitmap().asImageBitmap() re-ran on
// the Main thread at every recomposition of every badge/icon.
private val sourceIconCache = object : LinkedHashMap<Long, ImageBitmap?>(16, 0.75f, true) {
    override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Long, ImageBitmap?>?): Boolean =
        size > 64
}
// KMK <--

val Source.icon: ImageBitmap?
    // KMK -->
    get() = synchronized(sourceIconCache) {
        if (sourceIconCache.containsKey(id)) {
            sourceIconCache[id]
        } else {
            val icon = Injekt.get<ExtensionManager>().getAppIconForSource(id)
                ?.toBitmap()
                ?.asImageBitmap()
            sourceIconCache[id] = icon
            icon
        }
    }
    // KMK <--

// AM (BROWSE) -->
// Add an extra property to Source for it to get access to ExtensionManager
val Source.installedExtension: Extension.Installed?
    get() {
        return Injekt.get<ExtensionManager>()
            .installedExtensionsFlow
            .value
            .find { ext -> ext.sources.any { it.id == id } }
    }
// <-- AM (BROWSE)
