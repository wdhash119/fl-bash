#!/bin/sh
# Build static Linux musl binaries for remote SSH deployment (x86_64 & aarch64).
# Usage:
#   ./build-linux-musl.sh            # build both x64 and arm64
#   ./build-linux-musl.sh x64        # build x86_64-unknown-linux-musl only
#   ./build-linux-musl.sh arm64      # build aarch64-unknown-linux-musl only
set -eu

cd "$(dirname "$0")"
mkdir -p dist

MODE="${1:-all}"

build_one() {
  ARCH="$1"
  TARGET="$2"
  LINKER="$3"
  OUT="dist/flash-sh-linux-${ARCH}"

  echo "==> Building ${TARGET} -> ${OUT}"
  rustup target add "$TARGET" >/dev/null 2>&1 || true

  TARGET_ENV=$(printf '%s' "$TARGET" | tr '[:lower:]-' '[:upper:]_')
  export "CARGO_TARGET_${TARGET_ENV}_LINKER=${LINKER}"
  export "CARGO_TARGET_${TARGET_ENV}_RUSTFLAGS=-C target-feature=+crt-static"

  cargo build --release --locked --target "$TARGET"
  cp "target/${TARGET}/release/flash-sh" "$OUT"
  chmod +x "$OUT"
  ls -lh "$OUT"
  file "$OUT" || true
}

case "$MODE" in
  x64)
    build_one x64 x86_64-unknown-linux-musl "${X64_LINKER:-musl-gcc}"
    ;;
  arm64)
    build_one arm64 aarch64-unknown-linux-musl "${ARM64_LINKER:-aarch64-linux-gnu-gcc}"
    ;;
  all)
    build_one x64 x86_64-unknown-linux-musl "${X64_LINKER:-musl-gcc}"
    build_one arm64 aarch64-unknown-linux-musl "${ARM64_LINKER:-aarch64-linux-gnu-gcc}"
    ;;
  *)
    echo "Usage: $0 [all|x64|arm64]" >&2
    exit 2
    ;;
esac
