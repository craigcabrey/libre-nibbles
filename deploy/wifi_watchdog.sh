#!/bin/sh
# /ext/etc/wifi_watchdog.sh — hybrid boot supervisor for Oneisall PF11

export LD_LIBRARY_PATH=/sgsys/lib:/sgsys/custom/lib:$LD_LIBRARY_PATH
export PATH=/sgsys/bin:/sgusr/bin:/sgsys/custom/bin:/sbin:/usr/sbin:/bin:/usr/bin

LOG=/tmp/ext_watchdog.log
CONF=/ext/etc/wpa_supplicant.conf
PIDFILE=/tmp/wifi_watchdog.pid
INTERVAL=15
AP_SENTINEL=/tmp/libre-nibbles.ap_mode
SEPCAM_LOG=/tmp/sepcamera.log
FLASH_BIN=/fm/usr/bin/libre-nibbles
SD_BIN=/mnt/s0/libre-nibbles
SD_SHA_FILE=/mnt/s0/libre-nibbles.sha256
SD_PENDING=/mnt/s0/.nibbles-update/pending
SD_RUN=/tmp/libre-nibbles
SD_BAD_FILE=/tmp/libre-nibbles.sd_bad
SD_ERROR_FILE=/tmp/libre-nibbles.sd_error
SD_QUARANTINE_FILE=/ext/etc/libre-nibbles/sd_quarantine.txt
RESTART_FLAG=/tmp/libre-nibbles.restart
SOURCE_FILE=/tmp/libre-nibbles.source
CFG=/ext/etc/libre-nibbles/config.toml

HEALTH_FAILS=0
ACTIVE_SD_HASH=""

log() {
    echo "[$(date)] $*" >> "$LOG"
}

if [ -f "$PIDFILE" ]; then
    OLD_PID="$(cat "$PIDFILE" 2>/dev/null)"
    if [ -n "$OLD_PID" ] && [ "$OLD_PID" != "$$" ] && [ -d "/proc/$OLD_PID" ]; then
        exit 0
    fi
fi
echo $$ > "$PIDFILE"
trap 'rm -f "$PIDFILE"' EXIT INT TERM

ensure_driver() {
    if [ ! -d /sys/class/net/wlan0 ]; then
        log "wlan0 missing; loading wifi driver"
        (cd / && /sgsys/custom/bin/wifi_power.sh on >> "$LOG" 2>&1) || true
        sleep 1
        insmod /sgsys/custom/ko/aic_load_fw.ko aicwf_dbg_level=1 >> "$LOG" 2>&1 || true
        insmod /sgsys/custom/ko/aic8800_fdrv.ko aicwf_dbg_level=1 >> "$LOG" 2>&1 || true
        i=0
        while [ "$i" -lt 20 ]; do
            [ -d /sys/class/net/wlan0 ] && return 0
            sleep 1
            i=$((i + 1))
        done
        log "ERROR: wlan0 did not appear after 20s"
    fi
}

ensure_wifi() {
    if [ -f "$AP_SENTINEL" ]; then
        if pidof libre-nibbles >/dev/null 2>&1; then
            return 0
        fi
        log "removing stale AP sentinel (libre-nibbles not running)"
        rm -f "$AP_SENTINEL"
        killall hostapd udhcpd 2>/dev/null || true
        ifconfig wlan0 0.0.0.0 >/dev/null 2>&1 || true
    fi

    if pidof hostapd >/dev/null 2>&1; then
        log "stopping leftover hostapd/udhcpd"
        killall hostapd udhcpd 2>/dev/null || true
        ifconfig wlan0 0.0.0.0 >/dev/null 2>&1 || true
        sleep 1
    fi

    ifconfig wlan0 up >/dev/null 2>&1 || true
    mkdir -p /var/run/wpa_supplicant

    if [ ! -f "$CONF" ]; then
        return 0
    fi

    if ! pidof wpa_supplicant >/dev/null 2>&1; then
        log "starting wpa_supplicant"
        wpa_supplicant -B -i wlan0 -c "$CONF" -D nl80211 >> "$LOG" 2>&1 || true
        sleep 4
    fi

    STATE="$(wpa_cli -i wlan0 status 2>/dev/null | grep "^wpa_state=" | cut -d= -f2)"
    if [ "$STATE" != "COMPLETED" ]; then
        log "wpa_state=$STATE, reconnecting"
        wpa_cli -i wlan0 reconnect >/dev/null 2>&1 || {
            killall wpa_supplicant 2>/dev/null || true
            sleep 1
            wpa_supplicant -B -i wlan0 -c "$CONF" -D nl80211 >> "$LOG" 2>&1 || true
        }
        sleep 4
    fi

    IP="$(ifconfig wlan0 2>/dev/null | awk "/inet addr:/{print \$2}" | cut -d: -f2)"
    if [ -z "$IP" ] || [ "$IP" = "192.168.176.1" ]; then
        STATE="$(wpa_cli -i wlan0 status 2>/dev/null | grep "^wpa_state=" | cut -d= -f2)"
        if [ "$STATE" = "COMPLETED" ]; then
            log "no valid IP on wlan0 (ip=$IP), running udhcpc"
            killall udhcpc 2>/dev/null || true
            udhcpc -i wlan0 -s /etc/init.d/udhcpc.script -n -q -T 3 -t 3 >> "$LOG" 2>&1 || true
        fi
    fi
}

ensure_ssh() {
    if [ -x /ext/etc/dropbear ] && [ -f /ext/etc/dropbear_ecdsa_host_key ] && [ -f /ext/etc/authorized_keys ]; then
        if ! netstat -lnt 2>/dev/null | grep -q ":2222 "; then
            log "starting dropbear on 22 and 2222"
            killall dropbear 2>/dev/null || true
            /ext/etc/dropbear -s -g -p 22 -p 2222 -r /ext/etc/dropbear_ecdsa_host_key -D /ext/etc >> "$LOG" 2>&1 || true
        fi
    fi
}

ensure_camera() {
    if [ ! -L "$SEPCAM_LOG" ]; then
        rm -f "$SEPCAM_LOG"
        ln -sf /dev/null "$SEPCAM_LOG"
    fi

    if ! lsmod 2>/dev/null | grep -q '^mi_sensor'; then
        if [ -x /sgsys/modules/5.10.117/init.sh ]; then
            log "loading sensor modules via init.sh"
            /sgsys/modules/5.10.117/init.sh >> "$LOG" 2>&1 || true
        fi
    fi

    if ! pidof cmd_serverd >/dev/null 2>&1; then
        if command -v cmd_serverd >/dev/null 2>&1; then
            log "starting cmd_serverd"
            cmd_serverd </dev/null >/dev/null 2>&1 &
            sleep 1
        fi
    fi

    if ! pidof sepcamera >/dev/null 2>&1; then
        if command -v sepcamera >/dev/null 2>&1; then
            log "starting sepcamera"
            sepcamera </dev/null >/dev/null 2>&1 &
        elif [ -x /fm/usr/bin/sepcamera ]; then
            log "starting /fm/usr/bin/sepcamera"
            /fm/usr/bin/sepcamera </dev/null >/dev/null 2>&1 &
        fi
    fi
}

write_sd_error() {
    echo "$1" > "$SD_ERROR_FILE"
    log "SD error: $1"
}

is_sd_hash_bad() {
    [ -z "$1" ] && return 1
    if [ -f "$SD_BAD_FILE" ] && grep -q "^${1}$" "$SD_BAD_FILE" 2>/dev/null; then
        return 0
    fi
    if [ -f "$SD_QUARANTINE_FILE" ] && grep -q "^${1}$" "$SD_QUARANTINE_FILE" 2>/dev/null; then
        return 0
    fi
    return 1
}

quarantine_sd_hash() {
    h="$1"
    [ -z "$h" ] && return 0
    if [ ! -f "$SD_BAD_FILE" ] || ! grep -q "^${h}$" "$SD_BAD_FILE" 2>/dev/null; then
        echo "$h" >> "$SD_BAD_FILE"
    fi
    mkdir -p /ext/etc/libre-nibbles 2>/dev/null || true
    if [ ! -f "$SD_QUARANTINE_FILE" ] || ! grep -q "^${h}$" "$SD_QUARANTINE_FILE" 2>/dev/null; then
        echo "$h" >> "$SD_QUARANTINE_FILE"
    fi
}

health_probe() {
    if [ -x "$FLASH_BIN" ]; then
        "$FLASH_BIN" --health-check --port 80 --timeout "$1" >/dev/null 2>&1
        return $?
    fi
    return 0
}

start_daemon() {
    if [ -s "$SD_BIN" ]; then
        SD_OK=1
        SD_HASH=""

        rm -f "$SD_RUN"
        if ! cp "$SD_BIN" "$SD_RUN" 2>/dev/null; then
            rm -f "$SD_RUN"
            write_sd_error "failed to copy $SD_BIN to $SD_RUN"
            SD_OK=0
        fi

        if [ "$SD_OK" -eq 1 ]; then
            if [ -f "$SD_SHA_FILE" ]; then
                EXPECTED_SHA="$(awk '{print tolower($1); exit}' "$SD_SHA_FILE" 2>/dev/null)"
                if [ -z "$EXPECTED_SHA" ]; then
                    write_sd_error "SD SHA-256 sidecar is empty or unreadable"
                    rm -f "$SD_RUN"
                    SD_OK=0
                elif [ -x "$FLASH_BIN" ]; then
                    if "$FLASH_BIN" --verify-sha256 "$SD_RUN" "$EXPECTED_SHA" >/dev/null 2>&1; then
                        SD_HASH="$EXPECTED_SHA"
                    else
                        write_sd_error "SD SHA-256 mismatch for $EXPECTED_SHA"
                        rm -f "$SD_RUN"
                        SD_OK=0
                    fi
                else
                    SD_HASH="$EXPECTED_SHA"
                fi
            else
                SD_HASH="$(md5sum "$SD_RUN" 2>/dev/null | awk '{print $1}')"
                if [ -z "$SD_HASH" ]; then
                    write_sd_error "failed to compute md5sum for $SD_RUN"
                    rm -f "$SD_RUN"
                    SD_OK=0
                fi
            fi
        fi

        if [ "$SD_OK" -eq 1 ] && is_sd_hash_bad "$SD_HASH"; then
            write_sd_error "SD build ($SD_HASH) is quarantined"
            rm -f "$SD_RUN"
            SD_OK=0
        fi

        if [ "$SD_OK" -eq 1 ]; then
            log "trying SD build ($SD_HASH)"
            chmod 755 "$SD_RUN"
            echo sd > "$SOURCE_FILE"
            "$SD_RUN" --config "$CFG" </dev/null >/tmp/libre-nibbles.log 2>&1 &
            PID=$!

            tries=0
            while [ "$tries" -lt 15 ]; do
                if [ ! -d "/proc/$PID" ]; then
                    break
                fi
                if health_probe 2; then
                    log "SD build healthy ($SD_HASH)"
                    rm -f "$SD_PENDING" "$SD_ERROR_FILE"
                    HEALTH_FAILS=0
                    ACTIVE_SD_HASH="$SD_HASH"
                    return 0
                fi
                sleep 2
                tries=$((tries + 1))
            done

            if [ ! -d "/proc/$PID" ]; then
                REASON="SD build ($SD_HASH) exited before passing health gate"
            else
                REASON="SD build ($SD_HASH) failed health gate after 30s"
            fi
            log "quarantining $REASON; falling back to flash"
            kill "$PID" 2>/dev/null || true
            sleep 1
            kill -9 "$PID" 2>/dev/null || true
            rm -f "$SD_PENDING" "$SD_RUN"
            quarantine_sd_hash "$SD_HASH"
            write_sd_error "$REASON"
            ACTIVE_SD_HASH=""
        fi
    fi

    if [ -x "$FLASH_BIN" ]; then
        log "starting flash fallback binary"
        echo flash > "$SOURCE_FILE"
        "$FLASH_BIN" --config "$CFG" </dev/null >/tmp/libre-nibbles.log 2>&1 &
        HEALTH_FAILS=0
        ACTIVE_SD_HASH=""
    else
        log "ERROR: no runnable libre-nibbles binary found"
    fi
}

ensure_daemon() {
    if ! pidof libre-nibbles >/dev/null 2>&1; then
        start_daemon
        return 0
    fi

    if [ -x "$FLASH_BIN" ]; then
        if health_probe 3; then
            HEALTH_FAILS=0
        else
            HEALTH_FAILS=$((HEALTH_FAILS + 1))
            log "libre-nibbles health check failed ($HEALTH_FAILS/3)"
            if [ "$HEALTH_FAILS" -ge 3 ]; then
                log "restarting unresponsive libre-nibbles"
                killall libre-nibbles 2>/dev/null || true
                sleep 1
                killall -9 libre-nibbles 2>/dev/null || true
                if [ "$(cat "$SOURCE_FILE" 2>/dev/null)" = "sd" ] && [ -n "$ACTIVE_SD_HASH" ]; then
                    log "quarantining SD build ($ACTIVE_SD_HASH) after runtime health failures"
                    quarantine_sd_hash "$ACTIVE_SD_HASH"
                    write_sd_error "SD build ($ACTIVE_SD_HASH) failed 3 consecutive runtime health checks"
                    rm -f "$SD_PENDING" "$SD_RUN"
                    ACTIVE_SD_HASH=""
                fi
                HEALTH_FAILS=0
                start_daemon
            fi
        fi
    fi
}

# Wait briefly on boot for SD card mount so SD candidate is seen on first launch.
if [ -b /dev/mmcblk0p1 ] || [ -b /dev/mmcblk0 ]; then
    wait_i=0
    while [ "$wait_i" -lt 6 ]; do
        if grep -q " /mnt/s0 " /proc/mounts 2>/dev/null; then
            break
        fi
        sleep 1
        wait_i=$((wait_i + 1))
    done
    if ! grep -q " /mnt/s0 " /proc/mounts 2>/dev/null; then
        write_sd_error "SD mount timeout waiting for /mnt/s0 after 6s"
    fi
fi

log "wifi_watchdog started (pid=$$, interval=${INTERVAL}s)"

while true; do
    if [ -f "$RESTART_FLAG" ]; then
        log "restart flag detected; restarting daemon immediately"
        rm -f "$RESTART_FLAG"
        wait_exit=0
        while pidof libre-nibbles >/dev/null 2>&1 && [ "$wait_exit" -lt 3 ]; do
            sleep 1
            wait_exit=$((wait_exit + 1))
        done
        if pidof libre-nibbles >/dev/null 2>&1; then
            killall libre-nibbles 2>/dev/null || true
            sleep 1
            killall -9 libre-nibbles 2>/dev/null || true
        fi
        HEALTH_FAILS=0
        ACTIVE_SD_HASH=""
        start_daemon
        continue
    fi
    ensure_driver
    if [ -d /sys/class/net/wlan0 ]; then
        ensure_wifi
    fi
    ensure_ssh
    ensure_camera
    ensure_daemon
    sleep_i=0
    while [ "$sleep_i" -lt "$INTERVAL" ]; do
        if [ -f "$RESTART_FLAG" ]; then
            break
        fi
        sleep 1
        sleep_i=$((sleep_i + 1))
    done
done
