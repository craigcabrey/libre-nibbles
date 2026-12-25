#!/bin/sh
# /ext/etc/boot.sh — Oneisall PF11 boot hook for libre-nibbles
# Hybrid binary resolution:
#   1. /tmp/libre-nibbles        (ephemeral dev override)
#   2. /mnt/s0/libre-nibbles     (SD card dev binary, copied to /tmp)
#   3. /fm/bin/libre-nibbles     (production SquashFS binary)

CFG="/ext/etc/libre-nibbles/config.toml"
LOG="/tmp/libre-nibbles.log"
SEPCAM_LOG="/tmp/sepcamera.log"

mkdir -p /ext/etc/libre-nibbles

# Cap runaway vendor sepcamera logging (~927 KB / 22 min observed in Phase 0).
if [ -e "$SEPCAM_LOG" ] && [ ! -L "$SEPCAM_LOG" ]; then
    rm -f "$SEPCAM_LOG"
fi
ln -sf /dev/null "$SEPCAM_LOG"

BIN=""
if [ -x /tmp/libre-nibbles ]; then
    BIN="/tmp/libre-nibbles"
elif [ -f /mnt/s0/libre-nibbles ]; then
    cp /mnt/s0/libre-nibbles /tmp/libre-nibbles
    chmod +x /tmp/libre-nibbles
    BIN="/tmp/libre-nibbles"
elif [ -x /fm/bin/libre-nibbles ]; then
    BIN="/fm/bin/libre-nibbles"
fi

if [ -n "$BIN" ]; then
    killall libre-nibbles 2>/dev/null || true
    "$BIN" --config "$CFG" >"$LOG" 2>&1 &
fi

if [ -x /ext/etc/wifi_watchdog.sh ]; then
    /ext/etc/wifi_watchdog.sh >/dev/null 2>&1 &
fi
