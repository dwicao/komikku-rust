#!/usr/bin/env bash
# KMK -->
# Builds the Rust download engine for every Android ABI the app ships and
# copies libkomikku_downloader.so into app/src/main/jniLibs/<abi>/.
# The .so files are CI artifacts (gitignored); Gradle packages them from
# jniLibs like any other native library. Requires: cargo (with the four
# Android targets installed) and an Android NDK (found via $ANDROID_NDK_HOME,
# $ANDROID_NDK_ROOT, then the newest $ANDROID_HOME/ndk/*).
# <-- KMK
set -euo pipefail

cd "$(dirname "$0")/../.."

NDK_DIR=""
for cand in "${ANDROID_NDK_HOME:-}" "${ANDROID_NDK_ROOT:-}"; do
  if [ -n "$cand" ] && [ -d "$cand" ]; then
    NDK_DIR="$cand"
    break
  fi
done
if [ -z "$NDK_DIR" ]; then
  for base in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" "/usr/local/lib/android/sdk" "$HOME/Android/Sdk"; do
    if [ -n "$base" ] && [ -d "$base/ndk" ]; then
      NDK_DIR="$(ls -d "$base"/ndk/* 2>/dev/null | sort -V | tail -n 1)"
      [ -n "$NDK_DIR" ] && break
    fi
  done
fi
if [ -z "$NDK_DIR" ] || [ ! -d "$NDK_DIR" ]; then
  echo "ERROR: Android NDK not found (looked in ANDROID_NDK_HOME, ANDROID_NDK_ROOT, \$ANDROID_HOME/ndk/*/)" >&2
  ls "${ANDROID_HOME:-/usr/local/lib/android/sdk}" 2>/dev/null || true
  exit 1
fi

TOOLCHAIN="$NDK_DIR/toolchains/llvm/prebuilt/linux-x86_64"
if [ ! -d "$TOOLCHAIN" ]; then
  TOOLCHAIN="$NDK_DIR/toolchains/llvm/prebuilt/darwin-x86_64"
fi
echo "Using NDK: $NDK_DIR"
echo "Using toolchain: $TOOLCHAIN"

# $1 = rust target, $2 = Android ABI dir, $3 = NDK clang wrapper name
build_target() {
  local target="$1" abi="$2" clang="$3"
  local env_target="${target//-/_}"
  local env_target_upper
  env_target_upper="$(printf '%s' "$env_target" | tr '[:lower:]' '[:upper:]')"
  echo "=== Building $target -> jniLibs/$abi ==="
  # Enforce 16 KB ELF LOAD alignment for Android 15/16 devices.
  local rustflags="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"
  # shellcheck disable=SC1003,SC2086
  env \
    "CARGO_TARGET_${env_target_upper}_LINKER=$TOOLCHAIN/bin/$clang" \
    "CC_${env_target}=$TOOLCHAIN/bin/$clang" \
    "AR_${env_target}=$TOOLCHAIN/bin/llvm-ar" \
    "RUSTFLAGS=$rustflags" \
    cargo build --release $LOCKED_FLAG --target "$target" \
      --manifest-path rust/crates/komikku-downloader/Cargo.toml
  mkdir -p "app/src/main/jniLibs/$abi"
  # Workspace builds put artifacts in the workspace target dir (rust/target).
  cp "rust/target/$target/release/libkomikku_downloader.so" \
    "app/src/main/jniLibs/$abi/libkomikku_downloader.so"
  if [ -x "$TOOLCHAIN/bin/llvm-readelf" ]; then
    echo "--- ELF LOAD alignment ($abi) ---"
    "$TOOLCHAIN/bin/llvm-readelf" -l "app/src/main/jniLibs/$abi/libkomikku_downloader.so" | grep -E "LOAD|Align" || true
  fi
}

# KMK -->
# Optional ABI subset for CI (space-separated, e.g. RUST_ABIS="arm64-v8a").
# Default keeps the historical all-ABI behavior.
RUST_ABIS="${RUST_ABIS:-arm64-v8a armeabi-v7a x86 x86_64}"
contains_abi() {
  case " $RUST_ABIS " in
    *" $1 "*) return 0 ;;
    *) return 1 ;;
  esac
}
# Fail fast: a failed cargo build must fail the CI job (the previous
# `contains_abi X && build_target ... || true` shape swallowed build
# errors and shipped stale .so files). NDK clang wrappers target API 26
# to match minSdk 26 instead of the old API 21.
LOCKED_FLAG=""
if [ "${CARGO_LOCKED:-}" = "1" ]; then
  LOCKED_FLAG="--locked"
fi
build_one() {
  if contains_abi "$1"; then
    build_target "$2" "$3" "$4"
  fi
}
build_one arm64-v8a aarch64-linux-android arm64-v8a aarch64-linux-android26-clang
build_one armeabi-v7a armv7-linux-androideabi armeabi-v7a armv7a-linux-androideabi26-clang
build_one x86 i686-linux-android x86 i686-linux-android26-clang
build_one x86_64 x86_64-linux-android x86_64 x86_64-linux-android26-clang
# KMK <--

echo "=== Built native libraries ==="
ls -lh app/src/main/jniLibs/*/libkomikku_downloader.so
