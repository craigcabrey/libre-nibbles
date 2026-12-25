#!/bin/sh
# /ext/etc/wifi_watchdog.sh — keep driver, Wi-Fi, SSH, camera, and libre-nibbles healthy

SEPCAM_LOG="/tmp/sepcamera.log"
CFG="/ext/etc/libre-nibbles/config.toml"
AP_SENTINEL="/tmp/libre-nibbles.ap_mode"
WPA_CONF="/ext/etc/wpa_supplicant.conf"
UDHCPC_SCRIPT="/etc/init.d/udhcpc.script"
CHECK_INTERVAL=60

ensure_sepcam_log() {
    if [ ! -L "$SEPCAM_LOG" ]; then
        rm -f "$SEPCAM_LOG"
        ln -sf /dev/null "$SEPCAM_LOG"
    fi
}

ensure_driver() {
    if [ ! -d /sys/class/net/wlan0 ]; then
        logger -t wifi_watchdog "wlan0 missing; attempting driver load" 2>/dev/null || true
        if [ -f /etc/init.d/S30wifi ]; then
            /etc/init.d/S30wifi start >/dev/null 2>&1 || true
        fi
    fi
}

ensure_wifi() {
    # Skip STA watchdog while libre-nibbles is alive in Rescue AP mode.
    if [ -f "$AP_SENTINEL" ]; then
        if pidof libre-nibbles >/dev/null 2>&1; then
            return 0
        fi
        # Clean up stale sentinel left behind by a dead daemon.
        logger -t wifi_watchdog "removing stale AP sentinel (libre-nibbles not running)" 2>/dev/null || true
        rm -f "$AP_SENTINEL"
        killall hostapd udhcpd 2>/dev/null || true
    fi

    if [ ! -d /sys/class/net/wlan0 ]; then
        return 0
    fi

    ifconfig wlan0 up 2>/dev/null || true

    # Ensure wpa_supplicant is running when a config exists.
    if [ -f "$WPA_CONF" ] && ! pidof wpa_supplicant >/dev/null 2>&1; then
        logger -t wifi_watchdog "restarting wpa_supplicant" 2>/dev/null || true
        wpa_supplicant -B -i wlan0 -c "$WPA_CONF" >/dev/null 2>&1 || true
        sleep 2
        if [ -x "$UDHCPC_SCRIPT" ]; then
            udhcpc -i wlan0 -s "$UDHCPC_SCRIPT" -n -q -T 3 -t 3 >/dev/null 2>&1 || true
        fi
        return 0
    fi

    # Check Wi-Fi gateway reachability (does not rely on WAN egress).
    GW="$(route -n 2>/dev/null | awk '/^0\.0\.0\.0/ {print $2; exit}')"
    if [ -n "$GW" ] && ! ping -c 1 -W 3 "$GW" >/dev/null 2>&1; then
        logger -t wifi_watchdog "gateway $GW unreachable; checking wlan0" 2>/dev/null || true
        ifconfig wlan0 up 2>/dev/null || true
    fi
}

ensure_ssh() {
    if ! pidof dropbear >/dev/null 2>&1; then
        if [ -x /sgsys/custom/bin/dropbear ]; then
            /sgsys/custom/bin/dropbear -R >/dev/null 2>&1 || true
        elif command -v dropbear >/dev/null 2>&1; then
            dropbear -R >/dev/null 2>&1 || true
        fi
    fi
}

ensure_camera() {
    ensure_sepcam_log
    if ! pidof sepcamera >/dev/null 2>&1; then
        if command -v sepcamera >/dev/null 2>&1; then
            sepcamera >/dev/null 2>&1 &
        elif [ -x /fm/bin/sepcamera ]; then
            /fm/bin/sepcamera >/dev/null 2>&1 &
        fi
    fi
}

ensure_daemon() {
    if ! pidof libre-nibbles >/dev/null 2>&1; then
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
            "$BIN" --config "$CFG" >/tmp/libre-nibbles.log 2>&1 &
        fi
    fi
}

while true; do
    ensure_driver
    ensure_wifi
    ensure_ssh
    ensure_camera
    ensure_daemon
    sleep "$CHECK_INTERVAL"
done
