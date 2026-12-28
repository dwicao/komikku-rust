# Komikku Rust download engine

Rust bulk-download engine for Komikku, built by GitHub CI into
`libkomikku_downloader.so` for every Android ABI and loaded from Kotlin
via JNI (`eu.kanade.tachiyomi.data.download.RustDownloader`).

Kotlin keeps everything source-specific: page lists, image URL
resolution, per-page request headers/cookies, the download queue and its
persistence, notifications, CBZ archiving, ComicInfo files and
tall-image splitting. Rust owns the part that makes bulk downloads slow
or gets clients throttled:

- page-level scheduling with a process-wide global in-flight cap,
- per-host concurrency caps shared across chapters and sources, with an
  adaptive limit (halved on throttling, slowly grown on sustained
  success) plus a cooldown per host, so one bad source cannot stall or
  poison the rest of a bulk queue,
- per-host token-bucket rate limiting,
- classified retries: `429`/`503`/`408`/5xx/timeouts retry with
  equal-jitter exponential backoff honouring `Retry-After`
  (delta-seconds); other 4xx fail fast,
- streaming to `<page>.tmp` then atomic rename with the same extension
  rules as Kotlin's `ImageUtil`, skipping pages already on disk.

If the native library is missing or fails to load, or the download
directory is not file-backed (SAF), or data-saver URL rewriting is on,
the classic Kotlin downloader is used unchanged.

## Interface

Kotlin writes a JSON manifest (global/per-host limits, chapters with
page URLs, base filenames and header pairs) and passes its path plus a
progress-file path to `nativeDownload`. The engine rewrites the progress
file atomically (`completed`/`failed` page indexes, `stopped` flag) and
returns the same JSON. `nativeRequestStop(bool)` flips a process-wide
stop flag that waiting, backing-off and streaming tasks poll, which is
how Kotlin pause/stop interrupt the otherwise-blocking JNI call.

## Building

Never built on a dev machine by hand for releases — CI does it:

- `.github/workflows/build_push.yml` runs `cargo test` (host) and
  `.github/scripts/build-rust-android.sh` (all four ABIs into
  `app/src/main/jniLibs/<abi>/`, gitignored) before the Gradle build.
- `.github/workflows/rust_release.yml` does the same for `rust-v*` tags
  and publishes AOSP-testkey-signed FOSS release APKs.

Locally, `cargo test` in this directory runs the pure-logic unit tests
(host grouping, `Retry-After` parsing, backoff bounds, image extension
detection, resume skipping).
