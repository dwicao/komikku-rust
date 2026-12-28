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
| `komikku-core` | Shared Tokio runtime (bounded mobile worker pool), `CancellationToken`, structured logging to logcat, typed errors. |
| `komikku-network` | Per-host adaptive gates (concurrency + token bucket + cooldown), classified retry/backoff honoring `Retry-After`, on-disk ETag/Last-Modified cache with 304 handling, shared `reqwest` client (rustls, HTTP/2), streaming `fetch_to_file` (tmp + atomic rename), O(n+m) chapter URL diff. |
| `komikku-downloader` | Bulk download engine (page-level scheduling over manifest files) and **all JNI entry points** for the workspace. `catch_unwind` at every FFI boundary; unwind semantics are kept in release profiles (never `panic = "abort"`). |
| `komikku-archive` | Streaming STORE CBZ writer with data descriptors (descriptor CRC/sizes always match the central directory — unit-tested), central-directory reader, bounded LRU cache of parsed directories keyed by `(path, size, mtime)`, STORE slice reads + CRC-verified fast extraction, entry prefetch warming, CBZ verify, offline optimizer (extract → process → STORE rewrite → CRC verify → atomic rename), `ComicInfo.xml` read/write, tmp sweep. |
| `komikku-image` | Header-only PNG/JPEG/GIF/WebP dimension + animation probes (≤ 1 MiB read), tall-strip split plans mirroring Kotlin thresholds, uniform-margin crop detection, double-page hint, aspect-preserving thumbnail sizing, and the bounded pixel pipeline (decode off-heap → safe crop → WebP transcode when smaller; animated/oversized/undecodable inputs pass through untouched). |
| `komikku-domain` | Chapter number parser (faithful port of Kotlin `ChapterRecognition`, test-mirrored), natural sort, title normalization, fuzzy scoring, the compact little-endian binary wire codec (`binary.rs`), and the stateful trigram **library index** returning ordered manga-id lists. |
| `komikku-backup` | Streaming gzip decompression + incremental protobuf wire walker used to validate `.tachibk` files, plus id-based merge planning. See "Backup codec evaluation" below. |

## FFI surface (all in `eu.kanade.tachiyomi.data.download.RustDownloader`
unless noted; `tachiyomi.domain.chapter.service.RustChapterRecognition`
hosts the chapter-parse natives)

Coarse-grained only: paths/compact payloads in, small results out. No
image `ByteArray` payloads cross JNI; bodies stream to files in Rust.

| Native | Transport | Notes |
| --- | --- | --- |
| `nativeDownload` / `nativeRequestStop` | JSON manifest + progress files | Bulk engine; progress file rewritten atomically, throttled. |
| `nativeProbeImage` | JSON | Header probe + split plan. |
| `nativeArchiveDir` | JSON | Streaming CBZ writer (atomic commit). |
| `nativeVerifyCbz` | JSON | CRC verification report. |
| `nativeValidateBackup` | JSON | Low-frequency; readability wins over binary. |
| `nativeDiffChapterUrls` | JSON | Legacy fallback. |
| `nativeDiffChapterUrlsBinary` | **binary** | `binary.rs` string-list codec; preferred path. |
| `nativeParseChapterNumbers(Binary)` | JSON / **binary** | Binary preferred; triples `(title, name, known?)` in one call. |
| `nativeLibIndexSync/Upsert/Delete/Search` | **binary** | Snapshot + incremental deltas; search returns ordered `i64` ids. |
| `nativeFetchToFile` | JSON headers, file body | Online-reader fast path: Rust streams to `dest.tmp` → rename; honors shared ETag cache + per-host gates. Rust TLS **verification stays enabled** (rustls webpki roots). |
| `nativeListCbzEntries` / `nativeStoredEntrySlice` / `nativeExtractStoredEntry` / `nativePrefetchCbz` | JSON | Archive reader fast path (Phase 8). |
| `nativeOptimizeCbz` | JSON | Offline CBZ optimizer (opt-in pref). |
| `nativeMakeThumbnail` | JSON | Cover thumbnails (640px box, JPEG q85). |

### Binary wire codec (`komikku-domain::binary`)

Little-endian, length-prefixed UTF-8 strings (`u16` byte length), `u32`
counts, `i64`/`f64` payloads. Decoders are bounds-checked: any truncation
yields "no result" and Kotlin falls back — never a panic across FFI.
Mirrored by `RustDownloader.BinaryWriter/BinaryReader` (app) and the
private codec in `RustChapterRecognition` (domain module cannot depend
on the app module).

## Fallback rules (Kotlin stays authoritative)

Rust is always optional (`RustDownloader.isAvailable`); every call site
degrades to the pre-Rust behavior on missing `.so`, host unit tests, or
native failure:

- **Downloads**: Rust engine ⇄ Kotlin downloader (pref `rustDownloadEngine`).
- **Archive reading**: Rust STORE slice extraction only for file-backed,
  unencrypted archives. SAF `content://` URIs, encrypted CBZs, and DEFLATE
  entries keep the mmap + libarchive `ArchiveReader` path.
- **Online reader**: Rust fetch is opt-in (pref `rustOnlineReaderFetch`,
  default **off**) and excludes EH-based sources and active data-saver
  URL rewrites. The opt-in Coil `RustPageFetcher` declines every request
  that did not set the `rustPageFetch` extra, so extension interceptors
  that mutate image bytes (descramblers, custom auth) keep the OkHttp
  fetcher. Per-page headers are `source.headers` plus CookieManager
  cookies — WebView/Cloudflare solving stays in Kotlin and hands its
  cookies over through those headers. Extensions overriding
  `imageRequest()` with custom per-page headers are **not** honored by
  the Rust path; keep the pref off for such sources.
- **Library search**: Rust index only for plain-text queries with no
  exclusions, namespaces, `id:`/`src:` operators, tracker filters,
  numeric source-id queries, or metadata (SY) sources. Everything else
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
JVM. Per-crate profile overrides are not supported by Cargo for workspace
members, so tuning stays workspace-global; `.so`/APK byte sizes are
printed by both workflows (baseline `rust-v1.14.3.3` arm64 APK:
38,360,483 bytes).

R8 runs in full mode (`android.enableR8.fullMode=true`) with
`-dontobfuscate`; JNI bridge classes carry explicit `-keepclassmembers`
rules (extensions' dynamic classloading keeps are unchanged).

## Manual on-device verification (CI cannot do this)

```bash
adb logcat -s Komikku:R '*:S'   # look for "rust: libkomikku_downloader loaded" + "rust hits:"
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
   prefetch, chapter jumps cancel cleanly.
6. Library search: plain text (Rust index), `id:`/`src:`, exclusions
   (`-word`), namespaces, numeric queries (Kotlin engine).
7. Dynamic `.apk` extensions install/load and browse normally.
8. Download with the CBZ optimizer pref on: archive shrinks or is
   unchanged, never corrupted; cancel mid-download leaves no `.tmp`.
9. Backup restore with a real `.tachibk` (validation + full restore).
10. Cover grid on Samsung DeX: thumbnails crisp, no wrong-aspect covers.

For profiling: `adb shell dumpsys gfxinfo <pkg>`, Perfetto traces for
reader scroll, and the CI-printed `.so`/APK sizes per release.
<!-- KMK -->
