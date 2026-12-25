#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="armv7-unknown-linux-musleabihf"
BIN="$ROOT/target/$TARGET/release/libre-nibbles"
MAX_BYTES=2621440

cd "$ROOT"
echo "==> Building $TARGET (release) with cargo-zigbuild"
cargo zigbuild --release --target "$TARGET"

if [[ ! -f "$BIN" ]]; then
  echo "ERROR: expected binary not found at $BIN" >&2
  exit 1
fi

SIZE=$(wc -c < "$BIN" | tr -d ' ')
echo "==> Binary: $BIN"
echo "==> Uncompressed size: $SIZE bytes (budget: $MAX_BYTES bytes)"

FILE_INFO=$(file "$BIN")
echo "==> file: $FILE_INFO"
if ! echo "$FILE_INFO" | grep -qiE "ELF 32-bit.*ARM.*EABI5.*statically linked|ELF 32-bit.*ARM.*static"; then
  echo "ERROR: binary is not a static 32-bit ARM ELF!" >&2
  exit 1
fi

if (( SIZE > MAX_BYTES )); then
  echo "ERROR: binary exceeds 2.5 MB budget ($SIZE > $MAX_BYTES bytes)!" >&2
  exit 1
fi

if command -v xz >/dev/null 2>&1; then
  TMP_XZ="$(mktemp -t libre-nibbles.XXXXXX.xz)"
  trap 'rm -f "$TMP_XZ"' EXIT
  xz -c -9 "$BIN" > "$TMP_XZ"
  XZ_SIZE=$(wc -c < "$TMP_XZ" | tr -d ' ')
  echo "==> xz -9 compressed size: $XZ_SIZE bytes"
else
  echo "==> xz not installed; skipping compressed size estimate"
fi

echo "==> Build & size gate PASSED"
