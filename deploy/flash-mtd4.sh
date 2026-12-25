#!/bin/sh
# On-device RAM-only flasher for mtd4 (CUSFM). Uses only /bin/busybox applets from mtd3 ROOTFS.
# Usage: flash-mtd4.sh <image-path> <expected-md5>

set -u

IMG="${1:-}"
EXPECTED_MD5="${2:-}"
MAX_BYTES=12124160 # 0xB90000
LOG=/ext/etc/libre-nibbles/last_flash.log

mkdir -p /ext/etc/libre-nibbles

if [ -z "$IMG" ] || [ -z "$EXPECTED_MD5" ]; then
    echo "Usage: $0 <image-path> <expected-md5>" >&2
    exit 2
fi

if [ ! -f "$IMG" ]; then
    echo "ABORT: image not found: $IMG" >> "$LOG"
    echo "ABORT: image not found: $IMG" >&2
    exit 1
fi

IMG_SIZE="$(ls -l "$IMG" | awk '{print $5}')"
if [ -z "$IMG_SIZE" ] || [ "$IMG_SIZE" -le 0 ] || [ "$IMG_SIZE" -gt "$MAX_BYTES" ]; then
    echo "ABORT: image size out of range ($IMG_SIZE bytes; max $MAX_BYTES)" >> "$LOG"
    echo "ABORT: image size out of range ($IMG_SIZE bytes; max $MAX_BYTES)" >&2
    exit 1
fi

ACTUAL_MD5="$(md5sum "$IMG" | awk '{print $1}')"
if [ "$ACTUAL_MD5" != "$EXPECTED_MD5" ]; then
    echo "ABORT: MD5 mismatch (got $ACTUAL_MD5, expected $EXPECTED_MD5)" >> "$LOG"
    echo "ABORT: MD5 mismatch (got $ACTUAL_MD5, expected $EXPECTED_MD5)" >&2
    exit 1
fi

kill_by_cmdline() {
    pattern="$1"
    sig="${2:-TERM}"
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ "$pid" = "$$" ] && continue
        if [ -r "$p/cmdline" ] && cat "$p/cmdline" 2>/dev/null | grep -q "$pattern"; then
            kill "-$sig" "$pid" 2>/dev/null || true
        fi
    done
}

kill_fm_holders() {
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ "$pid" = "$$" ] && continue
        hit=""
        if ls -l "$p/cwd" "$p/exe" "$p/fd"/* 2>/dev/null | grep -Eq "/fm|/sgsys|/sgusr"; then
            hit="fd/cwd/exe"
        elif [ -r "$p/maps" ] && grep -Eq "/fm|/sgsys|/sgusr" "$p/maps" 2>/dev/null; then
            hit="maps"
        fi
        if [ -n "$hit" ]; then
            echo "killing /fm holder pid=$pid ($hit)" >> "$LOG"
            kill -9 "$pid" 2>/dev/null || true
        fi
    done
}

echo "=== flash-mtd4 start: $IMG ($IMG_SIZE bytes, md5=$ACTUAL_MD5) ===" > "$LOG"

# Stop watchdog first by cmdline (avoids BusyBox 15-char comm truncation of wifi_watchdog.sh).
if [ -f /tmp/wifi_watchdog.pid ]; then
    kill "$(cat /tmp/wifi_watchdog.pid 2>/dev/null)" 2>/dev/null || true
fi
kill_by_cmdline "wifi_watchdog" TERM
for proc in libre-nibbles sepcamera cmd_serverd wpa_supplicant udhcpc hostapd udhcpd tuyaapp networksapp p2papp guide daemon.sh; do
    killall "$proc" 2>/dev/null || true
done
sleep 2
kill_by_cmdline "wifi_watchdog" KILL
for proc in libre-nibbles sepcamera cmd_serverd wpa_supplicant udhcpc hostapd udhcpd tuyaapp networksapp p2papp guide daemon.sh; do
    killall -9 "$proc" 2>/dev/null || true
done

# Unload kernel modules referencing /sgsys before unmounting /fm (matching stock update.sh).
if [ -x /sgsys/custom/sh/unload_driver.sh ]; then
    /sgsys/custom/sh/unload_driver.sh >> "$LOG" 2>&1 || true
fi

# Sweep any remaining processes holding /fm, /sgsys, or /sgusr open.
kill_fm_holders
sleep 1

echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
sleep 1

if ! umount /fm >> "$LOG" 2>&1; then
    echo "Remaining /fm holders:" >> "$LOG"
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ "$pid" = "$$" ] && continue
        if ls -l "$p/cwd" "$p/exe" "$p/fd"/* 2>/dev/null | grep -Eq "/fm|/sgsys|/sgusr" || \
           ([ -r "$p/maps" ] && grep -Eq "/fm|/sgsys|/sgusr" "$p/maps" 2>/dev/null); then
            echo "  PID=$pid CMD=$(cat "$p/cmdline" 2>/dev/null | sed 's/\x00/ /g')" >> "$LOG"
        fi
    done
    echo "ABORT: umount /fm failed; mtd4 untouched" >> "$LOG"
    sync
    /sbin/reboot
    exit 1
fi

/usr/sbin/flashcp "$IMG" /dev/mtd4 >> "$LOG" 2>&1
FLASHCP_RC=$?
echo "FLASHCP_RC=$FLASHCP_RC" >> "$LOG"

sync
sleep 2
/sbin/reboot
