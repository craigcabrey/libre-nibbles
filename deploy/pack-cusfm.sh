#!/bin/sh
# Repack stock mtd4 (CUSFM) SquashFS image with libre-nibbles baked into /fm/usr/bin/libre-nibbles.
# Usage: deploy/pack-cusfm.sh [stock-mtd4.bin] [armv7-libre-nibbles-bin] [output-sqsh]

set -eu

STOCK="${1:-$HOME/pf11_backups/mtd4_CUSFM.bin}"
BIN="${2:-target/armv7-unknown-linux-musleabihf/release/libre-nibbles}"
OUT="${3:-target/mtd4_CUSFM_libre_nibbles.sqsh}"
MAX_BYTES=12124160 # 0xB90000

for cmd in unsquashfs mksquashfs; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "ERROR: required tool '$cmd' not found in PATH" >&2
        exit 1
    fi
done

if [ ! -f "$STOCK" ]; then
    echo "ERROR: stock mtd4 image not found: $STOCK" >&2
    exit 1
fi

if [ ! -f "$BIN" ]; then
    echo "ERROR: armv7 binary not found: $BIN" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> Unpacking $STOCK"
unsquashfs -d "$WORK/squashfs-root" "$STOCK" >/dev/null

ROOTFS="$WORK/squashfs-root"
if [ ! -e "$ROOTFS/usr/bin/sepcamera" ]; then
    echo "ERROR: unpacked image missing usr/bin/sepcamera" >&2
    exit 1
fi
if [ ! -d "$ROOTFS/system/modules" ]; then
    echo "ERROR: unpacked image missing system/modules" >&2
    exit 1
fi

echo "==> Removing unused vendor apps"
rm -f \
    "$ROOTFS/usr/bin/tuyaapp" \
    "$ROOTFS/usr/bin/networksapp" \
    "$ROOTFS/usr/bin/p2papp" \
    "$ROOTFS/system/bin/guide"

echo "==> Installing libre-nibbles binary"
cp "$BIN" "$ROOTFS/usr/bin/libre-nibbles"
chmod 755 "$ROOTFS/usr/bin/libre-nibbles"

OUT_DIR="$(dirname "$OUT")"
mkdir -p "$OUT_DIR"

echo "==> Repacking SquashFS -> $OUT"
mksquashfs "$ROOTFS" "$OUT" -comp xz -b 65536 -noappend -all-root >/dev/null

OUT_SIZE="$(wc -c < "$OUT" | tr -d ' ')"
if [ "$OUT_SIZE" -gt "$MAX_BYTES" ]; then
    echo "ERROR: output image too large ($OUT_SIZE > $MAX_BYTES bytes)" >&2
    exit 1
fi

echo "==> Verifying contents"
LISTING="$(unsquashfs -ll "$OUT")"
if ! printf '%s\n' "$LISTING" | grep -q 'usr/bin/libre-nibbles'; then
    echo "ERROR: verification failed: usr/bin/libre-nibbles missing" >&2
    exit 1
fi
if ! printf '%s\n' "$LISTING" | grep -q 'usr/bin/sepcamera'; then
    echo "ERROR: verification failed: usr/bin/sepcamera missing" >&2
    exit 1
fi
if printf '%s\n' "$LISTING" | grep -q 'tuyaapp'; then
    echo "ERROR: verification failed: tuyaapp still present" >&2
    exit 1
fi

if command -v md5 >/dev/null 2>&1; then
    HASH="$(md5 -q "$OUT")"
elif command -v md5sum >/dev/null 2>&1; then
    HASH="$(md5sum "$OUT" | awk '{print $1}')"
else
    HASH="unavailable"
fi

echo "==> OK: $OUT"
echo "==> Size: $OUT_SIZE bytes (limit: $MAX_BYTES bytes)"
echo "==> MD5:  $HASH"
