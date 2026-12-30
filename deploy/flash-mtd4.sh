#!/bin/sh
# On-device RAM-only flasher for mtd4 (CUSFM). Uses only /bin/busybox applets from mtd3 ROOTFS.
# Usage: flash-mtd4.sh <image-path> <expected-md5> [expected-sha256]

set -u

IMG="${1:-}"
EXPECTED_MD5="${2:-}"
EXPECTED_SHA256="${3:-}"
MAX_BYTES=12124160 # 0xB90000
EXPECTED_MTD4_HEX="00b90000"
MIN_MEM_KB=20480
FLASH_BIN=/fm/usr/bin/libre-nibbles
LOG=/ext/etc/libre-nibbles/last_flash.log
LAST_FLASH_JSON=/mnt/s0/.nibbles-update/last_flash.json
REPAIR_ARMED=/mnt/s0/mf_repair/repair.sh
REPAIR_DISABLED=/mnt/s0/mf_repair/repair.sh.disabled

mkdir -p /ext/etc/libre-nibbles

disarm_repair() {
    if [ -f "$REPAIR_ARMED" ]; then
        mv -f "$REPAIR_ARMED" "$REPAIR_DISABLED" 2>/dev/null || true
    fi
}

abort_pre_stop() {
    disarm_repair
    write_last_flash_aborted "$1"
    echo "ABORT: $1" >> "$LOG"
    echo "ABORT: $1" >&2
    sync
    exit 1
}

write_last_flash_aborted() {
    detail="$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g')"
    now_unix="$(date +%s 2>/dev/null || echo 0)"
    case "$now_unix" in
        *[!0-9]*|"") now_unix=0 ;;
    esac
    case "$EXPECTED_SHA256" in
        *[!0-9a-fA-F]*|"") sha_json="null" ;;
        *) sha_json="\"$EXPECTED_SHA256\"" ;;
    esac
    if grep -q " /mnt/s0 " /proc/mounts 2>/dev/null; then
        mkdir -p /mnt/s0/.nibbles-update 2>/dev/null || true
        cat > "${LAST_FLASH_JSON}.tmp" <<EOF
{
  "state": "aborted",
  "target_version": null,
  "target_sha256": ${sha_json},
  "updated_at_unix": ${now_unix},
  "detail": "${detail}"
}
EOF
        mv "${LAST_FLASH_JSON}.tmp" "$LAST_FLASH_JSON" 2>/dev/null || true
    fi
}

if [ -z "$IMG" ] || [ -z "$EXPECTED_MD5" ]; then
    echo "Usage: $0 <image-path> <expected-md5> [expected-sha256]" >&2
    exit 2
fi

if [ ! -f "$IMG" ]; then
    abort_pre_stop "image not found: $IMG"
fi

if [ ! -e /dev/mtd4 ]; then
    abort_pre_stop "/dev/mtd4 does not exist"
fi

MTD4_SIZE_HEX="$(awk '/^mtd4:/ {print tolower($2); exit}' /proc/mtd 2>/dev/null)"
if [ "$MTD4_SIZE_HEX" != "$EXPECTED_MTD4_HEX" ]; then
    abort_pre_stop "mtd4 size mismatch in /proc/mtd (got '${MTD4_SIZE_HEX:-missing}', expected '$EXPECTED_MTD4_HEX')"
fi

MEM_AVAIL_KB="$(awk '/^MemAvailable:/ {print $2; exit}' /proc/meminfo 2>/dev/null)"
if [ -z "$MEM_AVAIL_KB" ] || [ "$MEM_AVAIL_KB" -lt "$MIN_MEM_KB" ]; then
    abort_pre_stop "insufficient MemAvailable (${MEM_AVAIL_KB:-unknown} kB; need >= ${MIN_MEM_KB} kB)"
fi

IMG_SIZE="$(ls -l "$IMG" | awk '{print $5}')"
if [ -z "$IMG_SIZE" ] || [ "$IMG_SIZE" -le 0 ] || [ "$IMG_SIZE" -gt "$MAX_BYTES" ]; then
    abort_pre_stop "image size out of range ($IMG_SIZE bytes; max $MAX_BYTES)"
fi

ACTUAL_MD5="$(md5sum "$IMG" | awk '{print $1}')"
if [ "$ACTUAL_MD5" != "$EXPECTED_MD5" ]; then
    abort_pre_stop "MD5 mismatch (got $ACTUAL_MD5, expected $EXPECTED_MD5)"
fi

if [ -n "$EXPECTED_SHA256" ] && [ -x "$FLASH_BIN" ]; then
    if ! "$FLASH_BIN" --verify-sha256 "$IMG" "$EXPECTED_SHA256" >> "$LOG" 2>&1; then
        abort_pre_stop "SHA-256 verification failed (expected $EXPECTED_SHA256)"
    fi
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

echo "=== flash-mtd4 start: $IMG ($IMG_SIZE bytes, md5=$ACTUAL_MD5, sha256=${EXPECTED_SHA256:-none}) ===" > "$LOG"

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
sleep 1

# Sweep any remaining processes holding /fm, /sgsys, or /sgusr open BEFORE unloading kernel modules.
kill_fm_holders
ifconfig wlan0 down 2>/dev/null || true
umount /mnt/s0 2>/dev/null || true
sleep 1

# Unload kernel modules referencing /sgsys before unmounting /fm (matching stock update.sh).
if [ -x /sgsys/custom/sh/unload_driver.sh ]; then
    /sgsys/custom/sh/unload_driver.sh >> "$LOG" 2>&1 || true
fi

# Direct BusyBox rmmod fallback in case modprobe -r left any module loaded.
for pass in 1 2 3; do
    any_mod=0
    for mod in aic_btusb aic8800_fdrv aic_load_fw drv_ss_gc2083_nopwm_mipi mi_debug mi_ipu mi_vdisp mi_venc mi_shadow mi_ao mi_ai mi_ive mi_scl mi_rgn mi_isp mi_vif mi_aio mi_dummy mi_sensor mi_sys mi_common; do
        if lsmod 2>/dev/null | grep -q "^$mod "; then
            any_mod=1
            rmmod "$mod" >> "$LOG" 2>&1 || true
        fi
    done
    [ "$any_mod" -eq 0 ] && break
    sleep 1
done

# Final sweep of any remaining /fm holders and drop page caches.
kill_fm_holders
echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
sleep 1

UNMOUNTED=0
for try in 1 2 3; do
    if umount /fm >> "$LOG" 2>&1; then
        UNMOUNTED=1
        break
    fi
    sleep 1
done

if [ "$UNMOUNTED" -ne 1 ]; then
    echo "Remaining /fm holders:" >> "$LOG"
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ "$pid" = "$$" ] && continue
        if ls -l "$p/cwd" "$p/exe" "$p/fd"/* 2>/dev/null | grep -Eq "/fm|/sgsys|/sgusr" || \
           ([ -r "$p/maps" ] && grep -Eq "/fm|/sgsys|/sgusr" "$p/maps" 2>/dev/null); then
            echo "  PID=$pid CMD=$(cat "$p/cmdline" 2>/dev/null | sed 's/\x00/ /g')" >> "$LOG"
        fi
    done
    echo "Remaining loaded modules:" >> "$LOG"
    lsmod >> "$LOG" 2>&1 || true
    disarm_repair
    write_last_flash_aborted "umount /fm failed; mtd4 untouched"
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
