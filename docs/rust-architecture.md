<!-- KMK -->
# Komikku Rust architecture

The Rust workspace in `rust/` is the app's non-UI engine. It is built
**only by GitHub Actions** (`.github/scripts/build-rust-android.sh`, invoked
from `build_push.yml` for CI and `rust_release.yml` for releases) into
`app/src/main/jniLibs/<abi>/libkomikku_downloader.so`, currently
`arm64-v8a` only (Samsung DeX fork target). Never build it locally.

## Crates

| Crate | Responsibility |
| --- | --- |
| `komikku-core` | Shared Tokio runtime (bounded mobile worker pool; background workers drop to Android `THREAD_PRIORITY_BACKGROUND` via `setpriority` on Android, no-op elsewhere), `CancellationToken`, structured logging to logcat, typed errors. |
| `komikku-network` | Per-host adaptive gates (concurrency + token bucket + cooldown), classified retry/backoff honoring `Retry-After`, on-disk ETag/Last-Modified cache with 304 handling, shared `reqwest` client (rustls, HTTP/2) with background TLS/client warmup, streaming `fetch_to_file` (tmp + atomic rename) with typed TLS classification (`FetchError::Tls` → Kotlin OkHttp fallback, verification never relaxed), O(n+m) chapter URL diff. |
| `komikku-downloader` | Bulk download engine (page-level scheduling over manifest files) and **all JNI entry points** for the workspace. `catch_unwind` at every FFI boundary; unwind semantics are kept in release profiles (never `panic = "abort"`). |
| `komikku-archive` | Streaming STORE CBZ writer with data descriptors (descriptor CRC/sizes always match the central directory — unit-tested), `crc32fast` CRCs everywhere (runtime ARM64 CRC32 instructions, no `target-cpu=native`), central-directory reader, bounded LRU cache of parsed directories keyed by `(path, size, mtime)`, binary batch entry listing with STORE payload offsets, `pread`-style slice reads + CRC-verified fast extraction, `posix_fadvise(WILLNEED)` prefetch warming on Unix/Android, CBZ verify, streaming single-pass offline optimizer (read → optional bounded off-heap crop/transcode → write tmp → CRC verify → atomic rename; uncropped JPEGs stream through untouched), `ComicInfo.xml` read/write, tmp sweep. |
| `komikku-image` | Header-only PNG/JPEG/GIF/WebP dimension + animation probes (≤ 1 MiB read), tall-strip split plans mirroring Kotlin thresholds, uniform-margin crop detection, double-page hint, aspect-preserving thumbnail sizing, and the bounded pixel pipeline (decode off-heap → safe crop → WebP transcode when smaller; **JPEGs that were not actually cropped skip decode/re-encode entirely** because `image` 0.25 has no lossy WebP encoder; animated/oversized/undecodable inputs pass through untouched). |
| `komikku-domain` | Chapter number parser (faithful port of Kotlin `ChapterRecognition`, test-mirrored), natural sort, title normalization, fuzzy scoring, the compact little-endian binary wire codec (`binary.rs`, u32 string lengths with a 16 MiB Kotlin-side guard), and the stateful trigram **library index** (exclusions, category filter, unread/started/completed/downloaded/bookmarked/favorite bitmask flags) returning ordered manga-id lists. |
| `komikku-backup` | Streaming gzip decompression + incremental protobuf wire walker used to validate `.tachibk` files, plus id-based merge planning. See "Backup codec evaluation" below. |

## FFI surface (all in `eu.kanade.tachiyomi.data.download.RustDownloader`
unless noted; `tachiyomi.domain.chapter.service.RustChapterRecognition`
hosts the chapter-parse natives)

Coarse-grained only: paths/compact payloads in, small results out. No
image `ByteArray` payloads cross JNI; bodies stream to files in Rust.

| Native | Transport | Notes |
| --- | --- | --- |
| `nativeDownload` / `nativeRequestStop` | JSON manifest + progress files | Bulk engine; live progress snapshots live in an in-memory registry (see `nativePollProgress`), the file is written at start/completion only. |
| `nativePollProgress` | JSON | Compact snapshot of a running bulk job by manifest path; `ack=true` evicts terminal entries. `{}` = unknown (Kotlin reads the file). |
| `nativeCancelFetch` / `nativeCancelFetchGeneration` | — | Abort in-flight online-reader fetches by request id / reader generation (fast scroll, chapter switch). |
| `nativeWarmupClient` | — | Builds both shared HTTP clients (incl. TLS roots) on a background thread after `.so` load. |
| `nativeProbeImage` | JSON | Header probe + split plan. |
| `nativeArchiveDir` | JSON | Streaming CBZ writer (atomic commit). |
| `nativeVerifyCbz` | JSON | CRC verification report. |
| `nativeValidateBackup` / `nativeValidateBackupFd` | JSON / fd | Low-frequency; readability wins over binary; fd variant supports SAF `content://` backups. |
| `nativeDirSize` | path -> i64 | Off-heap directory sizing for cache settings. |
| `nativeDiffChapterUrls` | JSON | Legacy fallback. |
| `nativeDiffChapterUrlsBinary` | **binary** | `binary.rs` string-list codec; preferred path. |
| `nativeParseChapterNumbers(Binary)` | JSON / **binary in, `double[]` out** | Binary preferred; triples `(title, name, known?)` in one call; numbers return as a primitive array (no codec roundtrip). |
| `nativeLibIndexSync/Upsert/Delete/Search` | **binary in, `long[]` out (search)** | Snapshot + incremental deltas; search returns ordered manga ids directly as a primitive array. |
| `nativeFetchToFile` | JSON headers, file body | Online-reader fast path: Rust streams to `dest.tmp` → rename; honors shared ETag cache + per-host gates and a per-request cancel token (`requestId`). Rust TLS **verification stays enabled** (rustls webpki roots); certificate failures return typed `tlsError: true` so Kotlin delegates to OkHttp (e.g. self-signed LAN servers). |
| `nativeListCbzEntriesBinary` | **binary** | One batch call per chapter open: names/methods/encryption + STORE payload `(offset, length, crc32)` for zero-copy slice reads. |
| `nativeExtractStoredEntry` / `nativePrefetchCbz` | JSON | CRC-verified STORE extraction fallback (DEFLATE stays on the regular reader); prefetch warms via `posix_fadvise` where available. |
| `nativeOptimizeCbz` | JSON | Offline CBZ optimizer (opt-in pref). |
| `nativeMakeThumbnail` | JSON | Cover thumbnails (640px box, JPEG q85). |

### Binary wire codec (`komikku-domain::binary`)

Little-endian, length-prefixed UTF-8 strings (**`u32` byte length** —
bumped from `u16` so long titles/descriptions can never wrap; both
encoders refuse strings over 16 MiB instead of truncating), `u32`
counts, `i64`/`f64` payloads. Decoders are bounds-checked: any truncation
yields "no result" and Kotlin falls back — never a panic across FFI.
The codec is in-memory only (no on-disk format depends on it), so the
length bump needs no migration.
Mirrored by `RustDownloader.BinaryWriter/BinaryReader` (app) and the
private codec in `RustChapterRecognition` (domain module cannot depend
on the app module).

## Fallback rules (Kotlin stays authoritative)

Rust is always optional (`RustDownloader.isAvailable`); every call site
degrades to the pre-Rust behavior on missing `.so`, host unit tests, or
native failure:

- **Downloads**: Rust engine ⇄ Kotlin downloader (pref `rustDownloadEngine`).
- **Archive reading**: Rust STORE slice reads (bounded positional
  `RandomAccessFile` streams over batch-listed offsets — no temp-file
  extraction) only for file-backed, unencrypted archives; DEFLATE
  entries fall back to CRC-verified Rust extraction. SAF `content://`
  URIs and encrypted CBZs keep the mmap + libarchive `ArchiveReader`
  path. Slice bounds are validated against the live file size; a
  truncated archive errors the page instead of showing corrupt bytes.
- **Online reader**: Rust fetch is opt-in (pref `rustOnlineReaderFetch`,
  default **off**) and excludes EH-based sources and active data-saver
  URL rewrites. (The former opt-in Coil `RustPageFetcher` was removed
  as dead code: nothing ever set its extra, so extension interceptors
  that mutate image bytes — descramblers, custom auth — always kept
  the OkHttp fetcher.) Headers forwarded to Rust are the **final per-page headers
  of the source's `imageRequest()`** (via `HttpSource.imageRequestHeaders`,
  GET requests only — anything else keeps OkHttp) plus CookieManager
  cookies when the request carries none; WebView/Cloudflare solving
  stays in Kotlin and hands its cookies over through those headers.
  Sources whose OkHttp interceptors rewrite image bytes must still
  keep this pref off (Rust cannot run their interceptors); TLS
  certificate failures typed as `tlsError` delegate straight back to
  OkHttp for that page.
- **Library search**: Rust index for plain-text queries including
  simple `-word` exclusions (validated in `RustLibraryIndex`); no
  namespaces, `id:`/`src:` operators, tracker filters, numeric
  source-id queries, or metadata (SY) sources. The codec also carries
  category + flag-bitmask filters for future callers. Everything else
  runs the Kotlin search engine verbatim.
- **Covers**: Rust thumbnails serve grid-sized (≤ 1024px) requests;
  detail requests decode the full cover as before. AVIF/JXL/animated
  sources fail decode in Rust and keep the Android path.
- **CBZ optimizer**: opt-in (pref `rustCbzOptimizer`, default **off**),
  runs after a Rust-archived download, refuses encrypted archives, and
  never touches the original on failure/cancellation.
- **SQLite** stays SQLDelight in Kotlin — no second `rusqlite` writer
  against the same database (WAL contention). Phase 12 added one
  composite index (`chapters(manga_id, source_order)`, migration 50).

A batch-level hit counter (`rust hits: download=…, readerFetch=…`) is
logged to logcat at download-batch boundaries for on-device verification;
there is no per-chunk logging.

## Backup codec evaluation (Phase 11)

Full `.tachibk` encode/decode was evaluated for `prost` in Rust and
**rejected for now**: the backup schema is large and generated on the
Kotlin side (protobuf plugin + Storeroom mapping); duplicating it in Rust
would create two schema sources that must stay byte-compatible forever.
`komikku-backup` therefore keeps what is safely migratable — streaming
gzip validation and the incremental protobuf wire walker
(`nativeValidateBackup`) — while full schema mapping stays in Kotlin.
Revisit only if a single shared `.proto` source can feed both codegens.

## Release profile

Workspace `rust/Cargo.toml`: `opt-level = 3`, `codegen-units = 1`,
`strip = true`, **thin LTO** on push CI, **full (`fat`) LTO** in
`rust_release.yml` via `CARGO_PROFILE_RELEASE_LTO`. Unwind semantics are
intentionally kept (no `panic = "abort"`) so `catch_unwind` protects the
JVM. Per-package overrides live in the **root** workspace manifest as
`[profile.release.package.<name>]` (the only place Cargo honors them):
hot crates (`komikku-image`, `komikku-archive`, `komikku-domain`,
`crc32fast`, `zune-jpeg`) stay at `opt-level = 3`; cold glue
(`komikku-backup`, `komikku-downloader`, `serde_json`) uses
`opt-level = "s"` to trim the `.so`. Releases build with `--locked`
(`CARGO_LOCKED=1` in `rust_release.yml`); the lockfile is refreshed by
the push-CI artifact + commit on `master` before tagging. `.so`/APK
byte sizes are printed by both workflows (baseline `rust-v1.14.3.5`:
arm64 APK 39,626,147 bytes, `.so` 6,553,816 bytes).
SQLite was re-audited: `chapters`/`mangas`/`history` already carry the
needed indexes (incl. migration 50's `(manga_id, source_order)`), so no
new migration was added.

R8 runs in full mode (`android.enableR8.fullMode=true`) with
`-dontobfuscate`; JNI bridge classes carry explicit `-keepclassmembers`
rules (extensions' dynamic classloading keeps are unchanged).

## Manual on-device verification (CI cannot do this)

```bash
adb logcat -s komikku-rust:I RustDownloader:I '*:S'   # look for "rust: libkomikku_downloader loaded" + "rust hits:"
# (`R` is not a valid logcat priority — Rust logs carry the tag
# `komikku-rust`, the Kotlin bridge logs under its class name; use
# `:D`/`:V` on either tag for verbose diagnostics.)
```

Checklist:

1. Bulk download stays fast and unblocked on a multi-chapter range
   (including chapter 0–X titled numbering and fractional chapters).
2. SAF (`content://`) download destination still downloads + reads fine.
3. Cloudflare-blocked source: solve the WebView challenge, then download
   and online-read pages (cookies must reach Rust).
4. Downloaded CBZ opens in the reader; DEFLATE-packed CBZ from another
   tool still opens; encrypted CBZ still prompts/fails as before.
5. Online reader scroll with the experimental fetch pref on: page turns
   prefetch, fast scrolls/chapter jumps abort in-flight fetches
   immediately (watch logcat counters; no hung pages). Pause a bulk
   download, then open a downloaded CBZ offline — archiving/verify/
   optimize operations must not be cancelled by the download stop.
12. Cover update: set a new custom cover (or let a cover refresh) and
    confirm the grid shows the new image, not a stale `.rustthumb.jpg`.
13. Library search with a tracker account logged in but its filter set
    to Disabled: plain-text search still hits the Rust index.
14. Chapter sync on a 500+ chapter source: one batch Rust parse per
    sync (watch for the chapter-batch log line), ordering unchanged.
15. Cold start on DeX: no visible hang before the library appears;
    WebView-dependent sources still spoof their package name.
6. Library search: plain text and `-word` exclusions (Rust index),
   `id:`/`src:`, namespaces, numeric queries (Kotlin engine).
11. Offline CBZ reader: STORE chapters open via slice reads (no
    `reader_*` tmp extraction), DEFLATE chapters still open, page
    turns stay instant; progress notifications during bulk downloads
    update smoothly without progress-file churn.
12. Optimizer on a JPEG-heavy chapter: JPEG entries pass through
    byte-identical (no re-encode), PNG entries may shrink to WebP.
7. Dynamic `.apk` extensions install/load and browse normally.
8. Download with the CBZ optimizer pref on: archive shrinks or is
   unchanged, never corrupted; cancel mid-download leaves no `.tmp`.
9. Backup restore with a real `.tachibk` (validation + full restore).
10. Cover grid on Samsung DeX: thumbnails crisp, no wrong-aspect covers.

For profiling: `adb shell dumpsys gfxinfo <pkg>`, Perfetto traces for
reader scroll, and the CI-printed `.so`/APK sizes per release.

## Batch 2 notes (SQLDelight, R8, updater)

- **Migration 51** (`data/.../migrations/51.sqm`): composite/partial
  indexes for merged children, `mangas(source, url)`, chapters by
  `(manga_id, url)` / `date_fetch` / `date_upload`, partial read-progress
  and `is_syncing` indexes, covering `mangas_categories(manga_id,
  category_id)`; drops `chapters_manga_id_index`,
  `history_history_chapter_id_index`, and
  `eh_favorites_alternatives_gid_token_index` (all covered elsewhere).
  Always keep a `.tachibk` backup before installing a migration build.
- **Views:** `libraryView`/`updatesView` use `UNION ALL` (branches are
  disjoint on `source =/< > 6969`); `updatesView` branch 2 no longer
  drops secondary merged children's chapters; `getLatestHistory` no
  longer aggregates the whole chapters table.
- **Updater:** release CI derives `APP_VERSION_NAME` from the
  `rust-v*` tag so installed builds report their real version
  (e.g. `1.14.3.6`); the fork channel jumps straight to the newest
  release. The release workflow fails if the APK badging versionName
  does not match the tag.
- **R8:** extension-facing keeps in `source-api/consumer-proguard.pro`
  and the app dependency block are plain `-keep` now (no
  `allowoptimization` under full mode); `-dontobfuscate` unchanged.

## On-Device Baseline Profile Regeneration (Samsung DeX)

CI has no device, so `app/src/main/baseline-prof.txt` is only ever
regenerated on hardware:

1. Build and download the benchmark APKs (app + macrobenchmark test,
   both signed with the pinned AOSP test key):
   `gh workflow run build_benchmark.yml --ref master`, then
   `gh run download <run-id> -D benchmark-apks`.
2. Install both APKs (uninstall any existing `.benchmark` variants
   first — signatures must match), then grant the macrobenchmark
   permission: `adb shell pm grant tachiyomi.macrobenchmark.test android.permission.WRITE_SECURE_SETTINGS`
   (confirm the installed test package id first:
   `adb shell pm list packages | grep macrobenchmark`).
3. Generate with the device attached over adb (DeX wireless adb
   works; keep the screen on and the device plugged in):
   `./gradlew :macrobenchmark:connectedBenchmarkAndroidTest -Pandroid.testInstrumentationRunnerArguments.androidx.benchmark.enabledRules=BaselineProfile`
   Walk through startup, Library scroll, and Reader scroll while it
   records. The macrobenchmark module already sets
   `enabledRules=BaselineProfile`; the flag above is belt-and-suspenders.
4. Review the generated diff and commit
   `app/src/main/baseline-prof.txt` manually. Never edit it by hand
   and never generate it in CI.

<!-- KMK -->
