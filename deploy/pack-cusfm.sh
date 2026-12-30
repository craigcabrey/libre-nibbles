#!/bin/sh
# Repack stock mtd4 (CUSFM) SquashFS image with libre-nibbles and/or a replacement sepcamera binary.
# Usage:
#   deploy/pack-cusfm.sh [stock-mtd4.bin] [armv7-libre-nibbles-bin] [output-sqsh] [optional-sepcamera-bin]
#   deploy/pack-cusfm.sh --sepcamera <path> [stock-mtd4.bin] [armv7-libre-nibbles-bin] [output-sqsh]
# Pass "" for [armv7-libre-nibbles-bin] (or omit positional args with --sepcamera) to swap only sepcamera.

set -eu

SEPCAMERA=""
POS_COUNT=0
POS1=""
POS2=""
POS3=""
POS4=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --sepcamera)
            if [ "$#" -lt 2 ]; then
                echo "ERROR: --sepcamera requires a file path" >&2
                exit 1
            fi
            SEPCAMERA="$2"
            shift 2
            ;;
        --sepcamera=*)
            SEPCAMERA="${1#--sepcamera=}"
            shift
            ;;
        -h|--help)
            sed -n '2,6p' "$0"
            exit 0
            ;;
        --)
            shift
            while [ "$#" -gt 0 ]; do
                POS_COUNT=$((POS_COUNT + 1))
                case "$POS_COUNT" in
                    1) POS1="$1" ;;
                    2) POS2="$1" ;;
                    3) POS3="$1" ;;
                    4) POS4="$1" ;;
                    *) echo "ERROR: unexpected extra argument: $1" >&2; exit 1 ;;
                esac
                shift
            done
            break
            ;;
        -*)
            echo "ERROR: unknown option: $1" >&2
            exit 1
            ;;
        *)
            POS_COUNT=$((POS_COUNT + 1))
            case "$POS_COUNT" in
                1) POS1="$1" ;;
                2) POS2="$1" ;;
                3) POS3="$1" ;;
                4) POS4="$1" ;;
                *) echo "ERROR: unexpected extra argument: $1" >&2; exit 1 ;;
            esac
            shift
            ;;
    esac
done

STOCK="${POS1:-$HOME/pf11_backups/mtd4_CUSFM.bin}"
if [ -n "$POS2" ]; then
    BIN="$POS2"
elif [ -n "$SEPCAMERA" ] && [ "$POS_COUNT" -lt 2 ]; then
    BIN=""
elif [ -n "$SEPCAMERA" ] && [ -z "$POS2" ]; then
    BIN=""
else
    BIN="target/armv7-unknown-linux-musleabihf/release/libre-nibbles"
fi
if [ -n "$POS3" ]; then
    OUT="$POS3"
elif [ -n "$BIN" ]; then
    OUT="target/mtd4_CUSFM_libre_nibbles.sqsh"
else
    OUT="target/mtd4_CUSFM_custom.sqsh"
fi
if [ -z "$SEPCAMERA" ] && [ -n "$POS4" ]; then
    SEPCAMERA="$POS4"
fi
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

if [ -z "$BIN" ] && [ -z "$SEPCAMERA" ]; then
    echo "ERROR: provide a libre-nibbles binary and/or --sepcamera <path>" >&2
    exit 1
fi

if [ -n "$BIN" ] && [ ! -f "$BIN" ]; then
    echo "ERROR: armv7 binary not found: $BIN" >&2
    exit 1
fi

if [ -n "$SEPCAMERA" ] && [ ! -f "$SEPCAMERA" ]; then
    echo "ERROR: sepcamera binary not found: $SEPCAMERA" >&2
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

if [ -n "$SEPCAMERA" ]; then
    echo "==> Replacing /usr/bin/sepcamera with $SEPCAMERA"
    cp "$SEPCAMERA" "$ROOTFS/usr/bin/sepcamera"
    chmod 755 "$ROOTFS/usr/bin/sepcamera"
fi

if [ -n "$BIN" ]; then
    echo "==> Installing libre-nibbles binary"
    cp "$BIN" "$ROOTFS/usr/bin/libre-nibbles"
    chmod 755 "$ROOTFS/usr/bin/libre-nibbles"
fi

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
if [ -n "$BIN" ] && ! printf '%s\n' "$LISTING" | grep -q 'usr/bin/libre-nibbles'; then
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
