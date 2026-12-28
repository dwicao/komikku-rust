package tachiyomi.domain.release.interactor

import tachiyomi.domain.release.model.Release
import tachiyomi.domain.release.service.ReleaseService

class GetApplicationRelease(
    private val service: ReleaseService,
) {
    // KMK -->
    /**
     * Checks for a release newer than the installed version.
     *
     * An update is available when any release is newer than the installed version. The returned
     * release is the smallest version above the installed one, so the app updates one version at a
     * time. Only the first page of releases (30) is fetched: if the installed version is older than
     * all of them, the oldest release in that page is returned.
     *
     * With [Arguments.peek], all newer releases are returned combined.
     */
    // KMK <--
    suspend fun await(arguments: Arguments): Result {
        // KMK -->
        // Thrown so the callers' error handling reports it, instead of never finding an update
        val currentVersion = arguments.currentVersion()
            ?: throw IllegalStateException("Can't parse the installed version name: ${arguments.versionName}")
        val newerReleases = service.releaseNotes(arguments)
            .filter { !it.preRelease }
            .mapNotNull { release ->
                parseReleaseVersion(arguments.isPreview && !arguments.isForkRepository(), release.version)
                    ?.takeIf { compareReleaseVersions(it, currentVersion) > 0 }
                    ?.let { release to it }
            }
        if (newerReleases.isEmpty()) return Result.NoNewUpdate
        if (arguments.peek) {
            // "What's coming" lists every upcoming release, not only the next one
            return Result.NewUpdate(newerReleases.sortedByVersionDescending().getLatest()!!)
        }

        // KMK -->
        if (arguments.isForkRepository()) {
            // Fork releases are a single track: jump straight to the
            // newest. Stepping one version at a time (below) is
            // upstream's stable-channel policy and stranded fork users
            // on the oldest rust-v* release.
            val newest = newerReleases.maxWith { a, b -> compareReleaseVersions(a.second, b.second) }.first
            return Result.NewUpdate(listOf(newest).getLatest()!!)
        }
        // KMK <--

        val next = newerReleases.minWith { a, b -> compareReleaseVersions(a.second, b.second) }.first
        return Result.NewUpdate(listOf(next).getLatest()!!)
        // KMK <--
    }

    // KMK -->
    /**
     * Release notes of the installed version and the releases before it.
     */
    suspend fun awaitReleaseNotes(arguments: Arguments): Result {
        val currentVersion = arguments.currentVersion()
        val latest = service.releaseNotes(arguments)
            .filter { !it.preRelease }
            .map { release -> release to parseReleaseVersion(arguments.isPreview && !arguments.isForkRepository(), release.version) }
            .filter { (_, version) ->
                // Keep every release if the installed version can't be parsed
                currentVersion == null ||
                    (version != null && compareReleaseVersions(version, currentVersion) <= 0)
            }
            .sortedByVersionDescending()
            .getLatest()
            ?: return Result.NoNewUpdate
        return Result.NewUpdate(latest)
    }

    // Fork releases (dwicao/komikku-rust, tags like "rust-v1.14.3.3") always
    // use stable version comparison against versionName, even for preview
    // builds whose commit-count comparison could never match a rust-v* tag.
    private fun Arguments.isForkRepository(): Boolean = repository == "dwicao/komikku-rust"

    /**
     * Replaces upstream's `isNewVersion`, see [parseReleaseVersion] and [compareReleaseVersions].
     *
     * Preview (beta) version compares with current's [Arguments.commitCount] ("r1234").
     *
     * Release (stable) version compares with current's [Arguments.versionName] ("v0.1.2").
     */
    private fun Arguments.currentVersion(): List<Int>? {
        return if (isForkRepository()) {
            parseReleaseVersion(isPreview = false, versionTag = versionName)
        } else if (isPreview) {
            listOf(commitCount)
        } else {
            parseReleaseVersion(isPreview = false, versionTag = versionName)
        }
    }
    // KMK <--

    data class Arguments(
        val isFoss: Boolean,
        /** If current version is Preview (beta) build */
        val isPreview: Boolean,
        /** Commit count of current version */
        val commitCount: Int,
        /** Current version name, could be version tag (v0.1.2) or commit count (r1234) */
        val versionName: String,
        /** Repository name */
        val repository: String,
        /** Force check for new update */
        val forceCheck: Boolean = false,
        // KMK -->
        /**
         * Only peeking at upcoming releases ("What's coming"): return all newer releases combined
         * instead of the next one
         */
        val peek: Boolean = false,
        // KMK <--
    )

    sealed interface Result {
        data class NewUpdate(val release: Release) : Result
        data object NoNewUpdate : Result
        data object OsTooOld : Result
    }
}

// KMK -->
internal fun List<Release>.getLatest(): Release? {
    return firstOrNull()
        ?.copy(
            info = joinToString("\r-----\r") {
                "## ${it.version}\r\r" +
                    it.info
            },
        )
}

/**
 * Parses a version tag into comparable numbers, or null if it can't be parsed.
 *
 * Preview (beta) builds: releases in "komikku-app/komikku-preview" repo, tagged like "r1234".
 *
 * Release (stable) builds: releases in "komikku-app/komikku" repo, tagged like "v0.1.2". A suffix
 * after "-" (like the commit count of debug builds, "0.1.2-1234") is ignored.
 */
internal fun parseReleaseVersion(isPreview: Boolean, versionTag: String): List<Int>? {
    return if (isPreview) {
        // Removes prefixes like "r"
        versionTag.replace("[^\\d.]".toRegex(), "").toIntOrNull()?.let(::listOf)
    } else {
        // Removes prefixes like "v" or "rust-v". The version proper starts
        // at the first digit: cutting at the first '-' instead would break
        // "rust-v1.14.3.3" down to "rust". A '-' suffix after the numbers
        // (debug commit counts like "1.14.2-1234") is still ignored.
        val versionStart = versionTag.indexOfFirst { it.isDigit() }
        if (versionStart < 0) return null
        versionTag.substring(versionStart)
            .substringBefore('-')
            .replace("[^\\d.]".toRegex(), "")
            .split(".")
            .map { it.toIntOrNull() ?: return null }
    }
}

/**
 * Sorts releases paired with their [parseReleaseVersion] from the highest version to the lowest,
 * as GitHub lists releases by publish date. Releases whose version can't be parsed go last, in
 * their original order.
 */
internal fun List<Pair<Release, List<Int>?>>.sortedByVersionDescending(): List<Release> {
    return sortedWith { (_, a), (_, b) ->
        when {
            a == null && b == null -> 0
            a == null -> 1
            b == null -> -1
            else -> compareReleaseVersions(b, a)
        }
    }
        .map { it.first }
}

/**
 * Compares versions from [parseReleaseVersion] number by number, missing numbers count as 0
 * (so "1.2" equals "1.2.0").
 */
internal fun compareReleaseVersions(a: List<Int>, b: List<Int>): Int {
    for (i in 0..<maxOf(a.size, b.size)) {
        val diff = a.getOrElse(i) { 0 }.compareTo(b.getOrElse(i) { 0 })
        if (diff != 0) return diff
    }
    return 0
}
// KMK <--
