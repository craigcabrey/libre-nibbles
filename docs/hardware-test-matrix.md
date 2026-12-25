# Hardware & Integration Test Matrix

Real-device scenarios on **Oneisall PF11 / H1-C** hardware that cannot be fully covered by host unit tests. Run these against a **bench unit** (`<feeder-ip>`) before migrating any production feeder.

Legend: `[x]` verified on PF11 hardware · `[ ]` pending verification

---

## 1. Feeding & Safety-Critical Meal Schedule (MCU + Power + Clock)

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `FEED-01` | Manual feed via Web UI & HA | Trigger 1-portion feed from Web UI and `button.*_feed_1_portion` in HA | Physical auger dispenses exact portions; `DP 0x04` transitions `idle → feeding → done`; `DP 0x0E` reports portion count; `event.feed_completed` fires | `[x]` (UART verified; HA button pending) |
| `FEED-02` | Cooldown interlock | Send two `POST /api/v1/feed` requests within `feed_cooldown_secs` (`15s`); retry with `"force": true` | Second request returns HTTP `429` with `Retry-After`; forced request dispatches immediately | `[ ]` |
| `FEED-03` | Scheduled meals (normal Wi-Fi) | Configure a schedule via Web UI / `PUT /api/v1/schedule` and observe at local wall-clock time | MCU dispenses exact portions at the configured hour/minute; `DP 0x0E` and `today_portions` increment | `[x]` (1-slot test) |
| `FEED-04` | Scheduled meals (Wi-Fi/LAN disconnected) | Disable Wi-Fi or power off AP before a scheduled meal time | Companion MCU autonomously dispenses the scheduled meal on time using its stored `DP 0x01` plan | `[ ]` |
| `FEED-05` | Scheduled meals (AC unplugged, D-cell backup) | Unplug AC power with 3× D batteries installed before a scheduled meal time | Companion MCU retains clock + schedule and dispenses on time without Linux SoC running | `[ ]` |
| `FEED-06` | Soft reboot & simulated MCU wipe recovery | Reboot Linux; also send `POST /api/v1/dp/raw` with `{"dp_id":1,"wire_type":0,"value_hex":""}` | Schedule survives reboot (`verified: true`); wipe triggers `WARN MCU meal plan mismatch; re-pushing persisted schedule` and restores `DP 0x01` automatically | `[x]` |
| `FEED-07` | Full power loss (AC + D batteries removed) | Remove both AC and D batteries for 60s, then restore AC power | MCU cold-boots with empty `DP 0x01`; on startup `libre-nibbles` re-pushes saved schedule from `/ext/etc/libre-nibbles/state.json` until `verified: true` | `[ ]` |
| `FEED-08` | Explicit clear & DST clock push | Clear schedule via `PUT /api/v1/schedule` (`{"slots":[],"labels":[]}`) and reboot; verify local offset across DST boundary | Explicit empty schedule (`raw_hex: ""`) stays cleared across reboot; MCU `cmd=0x06` receives correct POSIX TZ local time | `[x]` (clear verified; DST pending) |

---

## 2. Hybrid Boot, Watchdog & Flash Resilience

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `BOOT-01` | SD-less cold boot from flash | Remove microSD card and power-cycle feeder | Boots `/fm/usr/bin/libre-nibbles` automatically; `GET /health` returns `200 OK` with `binary_source: "flash"` and `sd_fallback_active: false` | `[x]` |
| `BOOT-02` | Broken SD binary quarantine & fallback | Place `#!/bin/sh\nexit 1\n` (and separately a hanging/non-HTTP binary) at `/mnt/s0/libre-nibbles` and restart daemon | Watchdog catches failure within `20s`, appends MD5 to `/tmp/libre-nibbles.sd_bad`, logs reason, and launches `/fm/usr/bin/libre-nibbles` (`sd_fallback_active: true`, amber UI banner) | `[x]` (`exit 1` verified; hang pending) |
| `BOOT-03` | Valid SD binary promotion | Place a valid ARMv7 build at `/mnt/s0/libre-nibbles` (different MD5) and restart daemon | Watchdog copies to `/tmp/libre-nibbles`, passes startup health gate, and serves with `binary_source: "sd"` | `[x]` |
| `BOOT-04` | SD hot-ejection while running SD build | While `binary_source: "sd"`, eject the microSD card | Daemon keeps running cleanly from RAM copy `/tmp/libre-nibbles` with zero `SIGBUS` or downtime | `[ ]` |
| `BOOT-05` | Runtime crash/deadlock recovery | Send `SIGSTOP` or `SIGKILL` to `libre-nibbles` | `SIGKILL` restarts immediately on next watchdog tick; hung process fails 3 consecutive `--health-check` probes (`45s`) and restarts (or quarantines SD build) | `[ ]` |
| `BOOT-06` | Fault does not trigger false fallback | While `low_food` or `food_jam` is active (`GET /health` returns `503`), run `/fm/usr/bin/libre-nibbles --health-check --port 80` | Exits `0` as long as `checks.mcu_connected == true`; watchdog does **not** kill or fall back a healthy daemon | `[ ]` |
| `BOOT-07` | SD disaster recovery (`mf_repair/repair.sh`) | Place `mf_repair/repair.sh` + `wifi_watchdog.sh` on FAT32 MBR SD card and boot | Stock `/etc/init.d/rcS` runs script, logs diagnostics to `repair.log`, restores `wifi_watchdog.sh`, and self-disarms to `repair.sh.done` | `[x]` |
| `BOOT-08` | Flash & RAM log hygiene | Check `ls -l /tmp/sepcamera.log` and `df -h /ext` after 24h | `/tmp/sepcamera.log` is a symlink to `/dev/null`; `/ext` delta stays `< 16 KB` | `[ ]` |

---

## 3. Wi-Fi, Rescue AP & WAN-Blocked Operation

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `WIFI-01` | 100% WAN-blocked VLAN | Block internet egress on VLAN (allow local `<ntp-host>:123/udp` and `<mqtt-host>:1883/tcp`) | Zero cloud dependencies; `ntp_synced: true`, `mqtt_connected: true`, RTSP & feeding work normally | `[ ]` |
| `WIFI-02` | Brief STA disconnect (< 180s) | Bounce AP or temporarily block feeder MAC for `60s` | Watchdog reconnects `wpa_supplicant` + `udhcpc` without entering Rescue AP mode | `[ ]` |
| `WIFI-03` | Sustained STA outage (> 180s) | Disable target SSID for `> 3 min`, then re-enable after `10+ min` with no AP clients | Opens `libre-nibbles-<LAST4_MAC>` (`192.168.175.1`), serves DHCP/DNS + captive portal `/#wifi`, retries STA every `600s` when idle | `[ ]` |
| `WIFI-04` | Physical reset button (`MCU cmd=0x04`) | Hold hardware reset button on feeder | Enters Rescue AP mode **without** wiping SSH keys, `config.toml`, `state.json`, or meal schedule | `[ ]` |
| `WIFI-05` | Captive portal connect + anti-typo rollback | In Rescue AP, submit a wrong WPA2 password, then the real password | Wrong password rolls back after `25s` with `last_error` banner; valid password joins STA and shuts down AP | `[ ]` |
| `WIFI-06` | Slow DHCP on boot → fast-retry SNTP | Reboot feeder with NTP unreachable for first `15s` | Daemon retries SNTP with `5s → 10s → 15s → 30s` backoff, syncs within seconds of DHCP, touches `/tmp/time_sync.txt`, and pushes `cmd=0x06` to MCU | `[x]` |

---

## 4. Camera, RTSP & On-Device NPU Detection

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `CAM-01` | Simultaneous dual-cam RTSP + UART | Run `ffprobe rtsp://<feeder-ip>:554/av0_0` while `libre-nibbles` holds `/dev/ttyS2` | `hevc 1280×1440 @ 15 fps` + `adpcm_g726le 8000 Hz` streams cleanly alongside live MCU heartbeat/commands | `[x]` |
| `CAM-02` | `sepcamera` crash isolation | Run `killall sepcamera` on feeder | Feeding, schedule, and `/api/v1/status` stay online; watchdog restarts `sepcamera` within `15s` | `[ ]` |
| `CAM-03` | Pet presence & eating dwell (`AlarmType=21`) | Observe real cat approaching and eating at the bowl | `pet_detected` triggers; bounding box area `> 460,800 px²` latches sticky `pet_eating`; `last_eating_duration_secs` and `event.pet_visit` publish on departure | `[ ]` |
| `CAM-04` | Motion (`2`) & sound (`13`) detection | Wave hand in view and clap near microphone | `motion_active` and `sound_active` pulse `on` and clear after hold timers expire | `[ ]` |
| `CAM-05` | Day/night IR-cut transition | Cover ambient light sensor or observe dusk/dawn switch | `sepcamera` switches IR-cut cleanly without dropping RTSP or stalling `0x05de` IPC events | `[ ]` |

---

## 5. Hardware Fault Bits (`DP 0x0D`)

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `FAULT-01` | Real hopper low food (`0x02`) | Let kibble drop below IR sensor threshold | `low_food: true`, `faults: ["low_food"]`, HA `binary_sensor.*_low_food` turns `on`, `/health` returns `503` (daemon stays up) | `[ ]` |
| `FAULT-02` | Additional fault bits (`0x01`, `0x04`, `0x08`, `0x10`) | Record raw `DP 0x0D` value if/when jam, empty, motor/battery, or lid/power faults occur naturally | Confirm named labels in `src/mcu/dp.rs::decode_faults` match physical condition | `[ ]` |

---

## 6. Home Assistant & MQTT Integration

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `MQTT-01` | Auto-discovery on fresh boot | Boot feeder connected to Mosquitto | All 27 entities appear under the feeder device in Home Assistant | `[x]` |
| `MQTT-02` | HA restart birth message | Restart Home Assistant Core | Birth message on `homeassistant/status` (`online`) triggers discovery + full state republish | `[ ]` |
| `MQTT-03` | Mosquitto broker restart | Restart Mosquitto app/container | `libre-nibbles` reconnects automatically and resumes publishing without restart | `[ ]` |
| `MQTT-04` | Retained command safety | Publish a retained message to `<prefix>/<device_id>/cmd/feed` and restart `libre-nibbles` | Retained command is ignored — **zero** ghost feeds dispensed | `[ ]` |
| `MQTT-05` | Live HA controls | Toggle `status_led`, change `default_feed_portions`, press `feed_1_portion`, `reset_desiccant`, `reboot` | Each action reflects on hardware and updates state in HA and Web UI | `[ ]` |

---

## 7. 48-Hour Soak Gate (Pre-Production Migration)

| ID | Scenario | How to Verify | Expected Result | Status |
| :--- | :--- | :--- | :--- | :---: |
| `SOAK-01` | Stability & uptime | Monitor `uptime_secs` and `/tmp/ext_watchdog.log` over 48h | Zero unplanned reboots or watchdog restarts | `[ ]` |
| `SOAK-02` | Memory & storage flatness | Sample `rss_kb`, `mem_available_kb`, and `df -h /ext` at 0h, 24h, 48h | `rss_kb < 6000` (flat), `mem_available_kb > 40000`, no `/tmp` or `/ext` growth | `[ ]` |
| `SOAK-03` | Schedule reliability | Log every scheduled meal over 2+ full days | 100% of scheduled meals dispensed on time with zero misses or doubles | `[ ]` |
| `SOAK-04` | Continuous camera & NPU | Probe RTSP and verify `sepcam_ipc_connected: true` at 48h | Stream and detection remain responsive with zero leaks | `[ ]` |
