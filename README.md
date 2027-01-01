# libre-nibbles

Lightweight, local-only Rust daemon for rooted **Oneisall PF11 / H1-C** dual-camera pet feeders. Inspired by [free-sleep](https://github.com/throwaway31265/free-sleep) and [Valetudo](https://github.com/Hypfer/Valetudo), `libre-nibbles` replaces vendor cloud control with a tiny static ARMv7 binary providing a local web UI, REST + SSE API, Home Assistant MQTT auto-discovery, SNTP/POSIX timezone sync, and captive-portal Wi-Fi recovery.

## Architecture

```mermaid
flowchart LR
    MCU["Companion MCU\n(UART /dev/ttyS2 @ 115200)"] <-->|"0x55 0xAA frames"| SUP["McuSupervisor\n(cooldown, state, DP codec)"]
    IPC["sepcamera\n(VIF→ISP→SCL, RTSP :554)"] -.->|"TCP liveness probe"| SUP
    IPC -.->|"SCL(0,0/1,0) → VENC(0,2/3,0)"| RTSP["Dual RTSP Server\n(:8554 /left, /right)"]
    SUP <--> STATE["SharedState\n(atomic JSON persistence)"]
    RTSP <--> STATE
    STATE <--> WEB["Axum HTTP + SSE\n(embedded gzip UI)"]
    STATE <--> MQTT["rumqttc\n(HA MQTT Discovery)"]
    STATE <--> WIFI["WifiManager\n(STA / Rescue AP + DNS)"]
    NTP["Pure-Rust SNTP\n+ POSIX TZ/DST"] --> STATE
    NTP --> SUP
```

## Dual-Stream Hardware-Accelerated RTSP

In addition to `sepcamera`'s stitched H.265 stream (`:554/av0_0`, `:554/av0_1`), `libre-nibbles` can expose independent, video-only, on-demand bowl streams (`:8554/left`, `:8554/right`, `1280×720`) by cross-process binding `SCL(0,0/1,0)` to spare hardware `MI_VENC(0,2/3,0)` channels:

- Configure under `[camera]` in `config.toml` (or via `GET`/`PATCH /api/v1/camera/config`): `stream_mode` (`"stitched"` default, `"separate"`, or `"both"`), `separate_codec` (`"h264"` default or `"h265"`), `separate_rtsp_port` (`8554`), `separate_bitrate_kbps`, `separate_fps`, and `separate_gop`.
- **Mode-aware `rtsp_online` health probe**: `stitched` probes `:554`, `separate` probes `:8554`, and `both` passes if either port is reachable (with per-stream `stitched_online` / `separate_online` fields in `CameraInfo`).
- **`sepcamera` dependency**: `sepcamera` must remain running to own `VIF -> ISP -> SCL`. Stitched `:554` streams (`"stitched"` / `"both"`) require a `sepcamera` binary with `init_rtsp_task` (stock `FmVer >= 2.0.35` removed it; pass `--sepcamera-bin`). Separate `:8554` streams do not use `sepcamera`'s RTSP task — verified live with `rtsp_enable=0` (port `554` closed, `/left` and `/right` streaming `1280×720` H.264, `/health` returning `200`). Testing directly on a stock `FmVer >= 2.0.35` binary is still pending.

See [`docs/dual-rtsp-architecture.md`](docs/dual-rtsp-architecture.md) for the hardware pipeline, `MI_SYS`/`MI_VENC` ABI invariants and gotchas, and a Homebridge `Camera-ffmpeg` passthrough snippet.

## Features & Footprint

- **Local-only control**: Manual feed (with cooldown & max-portion guards), status LED toggle, desiccant replacement tracker, verified `DP 0x01` meal-plan scheduler with meal cards & labels, raw DP inspector, live SSE event stream, and in-memory log ring.
- **Safety-critical schedule persistence**: Treats `/ext/etc/libre-nibbles/state.json` as the authoritative desired schedule. If the MCU loses power without backup batteries and reports an empty `DP 0x01`, `libre-nibbles` refuses to overwrite the saved plan and automatically re-pushes it until echo-verified.
- **Home Assistant native**: Publishes 27 MQTT Auto-Discovery entities (buttons, number, switch, sensors, binary sensors including on-device NPU pet/eating/motion/sound detection and named `DP 0x0D` faults, plus `feed_completed` and `pet_visit` events). Strictly ignores retained command messages to prevent unintended feeds on reconnect.
- **Health & supervision**: Exposes `GET /health` & `GET /healthz` (`200`/`503`) plus a zero-dependency `--health-check [--port PORT] [--timeout SECS] [--strict]` CLI probe for BusyBox watchdogs without `curl`/`wget`.
- **No zoneinfo required**: Built-in SNTP v4 client with fast boot retry (`5s → 10s → 15s → 30s` cap until first sync) and pure-Rust POSIX TZ/DST parser (`UTC0`, `PST8PDT,M3.2.0,M11.1.0`, etc.) to answer MCU clock sync requests accurately.
- **Rescue AP captive portal**: Falls back to an open setup network (`libre-nibbles-<LAST4_MAC>`) with built-in DNS/HTTP captive-portal redirection when Wi-Fi credentials are missing, unreachable, or triggered by the physical reset button.
- **Measured embedded footprint**:
  - Static ARMv7 musl binary: **~1.49 MB** uncompressed (hard CI budget: 2.5 MB)
  - Compressed (`xz -9`): **~589 KB**
  - Runtime RSS: **~2.0 MB** `VmRSS`
  - Embedded Web UI: **~8.9 KB** gzipped (`ui/index.html` compiled into the binary via `build.rs`)

## Hardware Prerequisites

`libre-nibbles` targets rooted **Oneisall PF11 / H1-C** units built on the **SigmaStar SSC373D** SoC.

By default, `libre-nibbles` talks directly to the companion MCU over `/dev/ttyS2` (`115200 8N1`) so feeder control stays available even if the camera process (`sepcamera`) crashes or restarts. To detach `sepcamera` from the UART, configure its `serial_com_cfg.json` with an empty port list:

```json
{"ComList":[],"Version":2}
```

> [!NOTE]
> An experimental `transport = "sepcam_ipc"` backend (`/tmp/.SDK_IPC_LINK`) is also included for reference, though direct `uart` is strongly recommended.

## Rooting a Stock Feeder (`pf11-root`)

This repository includes [`tools/pf11-root`](tools/pf11-root/), a standalone host Rust CLI that automates the entire bring-up in two separate, idempotent stages — **rooting** (UART → Wi-Fi/SSH → full flash backup → `mtd3` boot hook) and **software installation** (SSH-only `mtd4` repacking for `libre-nibbles` and optional `sepcamera`). Keeping rooting separate ensures newer stock firmware revisions never block gaining root and taking verified flash backups.

### Gear & Host Prerequisites

- **3.3V USB-UART adapter** (FT232, CP2102, or CH340 — **must be 3.3V TTL, never 5V**) + 3 female/micro-grabber jumper wires
- **Docker** (Docker Desktop / OrbStack / `dockerd`) running on the host to build static ARMv7 `dropbear` and repack SquashFS partitions
- An **SSH key** available in `ssh-agent` or `~/.ssh/`
- Optional: **`ffprobe`** (from `ffmpeg`) to verify live RTSP video/audio codecs during `install` / `verify`

### 1. Disassemble & Wire the 3.3V UART

1. **Unplug USB power and remove any backup batteries** from the battery compartment on the bottom of the feeder. Batteries keep the board powered and prevent a clean power-cycle during U-Boot interception.
2. **Unscrew the bottom panel** to expose the unshielded mainboard (`JX_PFV03`).
3. **Locate the 3-pin UART header** near the `100 µF` capacitor (pads arranged left-to-right as **`3` (round)**, **`2` (round)**, **`1` (square)**) and connect your 3.3V USB-UART adapter (**crossed `TX ↔ RX`**, leaving adapter **`VCC` disconnected**):

![Oneisall PF11 3.3V UART Wiring Diagram](docs/uart-wiring-diagram.jpg)

| Mainboard Pad (`JX_PFV03`) | Pad Shape | Signal | Connect To (3.3V USB-UART Adapter) |
| :--- | :--- | :--- | :--- |
| **Pin 1** | Square | Board `TX` | Adapter **`RX`** |
| **Pin 2** | Round (middle) | Board `RX` | Adapter **`TX`** |
| **Pin 3** | Round | `GND` | Adapter **`GND`** |
| *(none)* | — | `VCC (3.3V)` | **DO NOT CONNECT** |

> [!CAUTION]
> Verify your USB-UART adapter is set to **3.3V TTL** (never 5V) and leave the adapter's `VCC` pin disconnected — the feeder is powered solely via its own USB power cable. Close any `screen` / `picocom` sessions before running `pf11-root`.

### 2. Build `pf11-root` and Root the Feeder

Build the standalone host tool (does not affect the embedded ARMv7 binary):

```sh
cargo build --release --manifest-path tools/pf11-root/Cargo.toml
```

Run the `root` workflow with the feeder **unplugged** from USB power (it will prompt you to plug power in once it opens the serial port):

```sh
./tools/pf11-root/target/release/pf11-root root \
  --unit kitchen \
  --wifi-ssid YOUR_WIFI_SSID
```

What `pf11-root root` does:

1. **Preflight**: Checks `ssh`, `docker`, SSH keys, cached static ARMv7 `dropbear`, and serial port readiness.
2. **Serial Init**: Streams live `115200 8N1` UART output directly to your terminal (and `~/pf11_backups/<unit>/serial.log`), intercepts U-Boot's 1 s autoboot window on power-on, transiently boots `init=/bin/sh` (never calls `saveenv`), mounts virtual/flash filesystems, validates the exact 16 MiB 6-partition `/proc/mtd` layout, and sets `/ext/TotalDebug`.
3. **Wi-Fi & SSH**: Loads the `AIC8800` Wi-Fi driver, prints the unit's `wlan0` MAC and pauses so you can block WAN/internet access in your router/firewall before associating, prompts for the Wi-Fi PSK (hidden; never logged or saved), uploads key-only Dropbear (`22` & `2222`), and verifies root SSH login.
4. **Backup**: Dumps and MD5/SHA-256-verifies all 6 stock partitions (`mtd0`–`mtd5`) into `~/pf11_backups/<unit>/` with `SHA256SUMS` and `MANIFEST.json`. Existing stock backups are never overwritten unless `--force-backup` is passed.
5. **Configure & Flash `mtd3`**: Enables `rtsp_enable=1` + NPU pet detection, detaches `sepcamera` from `/dev/ttyS2`, installs `/ext/etc/boot.sh` & `/ext/etc/wifi_watchdog.sh`, patches `/etc/init.d/rcS` in `mtd3` (`ROOTFS`) inside Docker, flashes with `flashcp -v`, and verifies full `dd` readback MD5 (`BOOT`, `ENV`, and `KERNEL` are never modified).
6. **Root Verification**: Cold-reboots into real `init` and verifies SSH root login, Wi-Fi RSSI, zero vendor cloud daemons, boot hook integrity, and ports `22`/`2222` — plus logs the detected stock `sepcamera` firmware version.

Once `pf11-root root` succeeds, you can disconnect the UART adapter; all subsequent steps run over SSH (`:2222`) using OpenSSH `ControlMaster` multiplexing.

### 3. Install `libre-nibbles` Over SSH

Prepare your `config.toml` from [`deploy/libre-nibbles.toml.example`](deploy/libre-nibbles.toml.example) and run `pf11-root install`:

```sh
./tools/pf11-root/target/release/pf11-root install \
  --unit kitchen \
  --libre-nibbles-bin target/armv7-unknown-linux-musleabihf/release/libre-nibbles \
  --config-toml ./config.toml
```

This uploads `config.toml`, repacks the unit's own stock `mtd4_CUSFM.bin` (preserving its matching kernel modules while stripping `tuyaapp`, `networksapp`, `p2papp`, and `guide`), flashes `mtd4` via `deploy/flash-mtd4.sh`, waits for the automatic reboot, and verifies SSH, Wi-Fi, RTSP (`ffprobe`), `FLASHCP_RC=0`, and `HTTP 200 /health`.

> [!NOTE]
> **Stock Firmware `FmVer >= 2.0.35` RTSP note**: Units shipping with stock `FmVer=2.0.35` removed the call to `init_rtsp_task` inside `/fm/usr/bin/sepcamera`, so port `554` will refuse connections even with `rtsp_enable=1`. `pf11-root root` detects and reports this cleanly without failing; if your unit reports `FmVer >= 2.0.35`, pass `--sepcamera-bin /path/to/sepcamera-2.0.26` to `pf11-root install` (or `--sepcamera` to `deploy/pack-cusfm.sh`) to swap only `/usr/bin/sepcamera` while keeping the unit's own `/system/modules`.

Re-running `pf11-root install` with unchanged binaries and config is fully **idempotent** — it skips flash writes and reboots when live `/fm` and `config.toml` already match. You can also run standalone health checks anytime:

```sh
./tools/pf11-root/target/release/pf11-root verify --unit kitchen
./tools/pf11-root/target/release/pf11-root verify --unit kitchen --root-only
```

Once `pf11-root install` passes all checks, it is safe to reassemble the bottom panel and reinstall backup batteries if desired.

## Cross-Compiling

Install Rust, `armv7-unknown-linux-musleabihf`, [Zig](https://ziglang.org/), and [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild):

```sh
rustup target add armv7-unknown-linux-musleabihf
cargo install cargo-zigbuild
./cross/build-armv7.sh
```

The build script compiles with `opt-level = "z"`, LTO, `panic = "abort"`, and `strip = true`, verifies the output is a static 32-bit ARM EABI5 ELF, enforces the 2.5 MB size gate, and prints the `xz -9` compressed size.

## Configuration & Deployment

Copy [`deploy/libre-nibbles.toml.example`](deploy/libre-nibbles.toml.example) to `/ext/etc/libre-nibbles/config.toml` and adjust `posix_tz`, `ntp_servers`, and `[mqtt]` settings as needed.

### Hybrid Boot Resolution & `mtd4` Packaging

[`deploy/wifi_watchdog.sh`](deploy/wifi_watchdog.sh) runs a safety-critical SD-first boot with health-checked fallback so experimental builds on an SD card can never break scheduled feeding:

1. `/mnt/s0/libre-nibbles` — SD card candidate (copied to `/tmp/libre-nibbles` so ejecting the card never causes `SIGBUS`), probed for `20s` using the trusted baked-in flash binary's `--health-check`. If it fails startup or 3 consecutive runtime checks (`45s`), its MD5 is quarantined in `/tmp/libre-nibbles.sd_bad` and the watchdog falls back immediately.
2. `/fm/usr/bin/libre-nibbles` — baked-in SquashFS fallback built with [`deploy/pack-cusfm.sh`](deploy/pack-cusfm.sh) (removes `tuyaapp`, `networksapp`, `p2papp`, `guide`; repacks `-comp xz -b 65536`) and flashed via [`deploy/flash-mtd4.sh`](deploy/flash-mtd4.sh) (RAM-only BusyBox flasher with `umount /fm` abort safety gate).

### Testing & Verification

- Unit tests: `cargo test` (49 tests covering framing, DP codec, schedule reconciliation, POSIX TZ/SNTP, captive portal DNS, MQTT discovery, alarm listener, health probe)
- Hardware & integration scenarios (things unit tests can't cover): see [`docs/hardware-test-matrix.md`](docs/hardware-test-matrix.md)

### Development Deploy Helper

```sh
./deploy/deploy-dev.sh <feeder-ip> [ssh-port]
```

Supported environment variables:

- `PF11_HOST`: Target host if omitted from CLI args
- `SSH_KEY`: Optional SSH identity file (`-i "$SSH_KEY"`)
- `PF11_PROTECTED_HOSTS`: Optional comma- or space-separated guard list of hosts to refuse

## Rescue AP Captive Portal

When Wi-Fi is unconfigured, STA connection times out (`ap_fallback_timeout_secs`, default `180s`), or the hardware reset button is held (when `reset_button_triggers_ap = true`), `libre-nibbles` starts an open setup network named:

```text
libre-nibbles-<LAST4_MAC>
```

Set `wifi.ap_passphrase` (8–63 characters) in `config.toml` if you prefer WPA2-PSK CCMP on the rescue AP. While active, the daemon serves DHCP/DNS on `192.168.175.1` (configurable via `wifi.ap_ip`) and redirects captive-portal probe URLs to `http://192.168.175.1/#wifi`.

## REST & SSE API

| Method | Path | Description |
| :--- | :--- | :--- |
| `GET` | `/` | Embedded gzipped single-page web UI |
| `GET` | `/health`, `/healthz` | Health & readiness JSON (`200` healthy / `503` degraded), including `binary_source`, `sd_fallback_active`, `faults`, and `checks.schedule_verified` |
| `GET` | `/api/v1/status` | Full device state and active feed cooldown |
| `POST` | `/api/v1/feed` | Dispense portions (`{"portions": 1, "force": false}`); returns `429` during cooldown |
| `GET` / `PUT` | `/api/v1/schedule` | Read or write `DP 0x01` meal plan (`raw_hex` or verified 5-byte `slots` + optional `labels`) |
| `PATCH` | `/api/v1/settings` | Update `default_portions`, `indicator_led`, `feed_cooldown_secs`, `desiccant_interval_days` |
| `POST` | `/api/v1/desiccant/reset` | Reset desiccant replacement timer |
| `GET` | `/api/v1/history` | Recent feed history (newest first) |
| `GET` | `/api/v1/events` | Server-Sent Events stream of live state updates |
| `GET` / `POST` | `/api/v1/dp/raw` | Inspect captured MCU DPs or send a raw DP frame |
| `GET` | `/api/v1/system/logs` | Recent in-memory structured log entries |
| `POST` | `/api/v1/system/reboot` | Reboot the device |
| `GET` | `/api/v1/wifi/status` | Current Wi-Fi mode, SSID, AP info, and cached scan results |
| `POST` | `/api/v1/wifi/scan` | Trigger a Wi-Fi scan |
| `POST` | `/api/v1/wifi/connect` | Validate and connect to a Wi-Fi network (`{"ssid": "...", "psk": "..."}`) |
| `POST` | `/api/v1/wifi/ap-mode` | Manually enter Rescue AP mode |
| `GET` | `/api/v1/update/status` | Update, microSD health, backup, root integrity, soak, and job status |
| `POST` | `/api/v1/update/sd/mount` | Safe explicit mount attempt if microSD is `unmounted` |
| `POST` | `/api/v1/update/backup` | Create & read-back verify full-flash SD backup + `mf_repair/repair.sh.disabled` |
| `GET` | `/api/v1/update/backup/download` | Stream latest verified backup directory as `.tar` |
| `POST` | `/api/v1/update/stage` | Upload & verify raw ARMv7 `libre-nibbles` binary to SD staging |
| `POST` | `/api/v1/update/apply` | Atomically activate staged SD binary with watchdog health gate |
| `POST` | `/api/v1/update/rollback` | Revert to `prev_sd` or immutable built-in `flash` |
| `POST` | `/api/v1/update/quarantine/clear` | Clear one or all SHA-256 hashes from `sd_quarantine.txt` |
| `POST` | `/api/v1/update/tools` | Upload & verify static ARMv7 `unsquashfs`/`mksquashfs` to SD |
| `POST` | `/api/v1/update/promote` | Tier 2 gated on-device `mtd4` repack, verify, arm recovery, flash |
| `POST` | `/api/v1/update/promote/upload` | Manual `mtd4.bin` upload fallback through identical gates |

## Software Updates & Releases

`libre-nibbles` supports **manual-only, two-tier** updates that work on **WAN-blocked** feeders (zero outbound internet calls from the daemon; your browser checks GitHub Releases and uploads over LAN, or you can upload artifacts offline):

- **Tier 1 (Routine SD updates)**: Stages, verifies (SHA-256 + static ARM32 ELF + RAM dry-run), and runs the new binary from microSD (`/mnt/s0/libre-nibbles`) with persistent `/ext` quarantine and automatic fallback to immutable built-in flash (`/fm/usr/bin/libre-nibbles`).
- **Tier 2 (Built-in flash promotion)**: After 8 preflight gates and a verified full-flash SD backup, repacks `mtd4` (`CUSFM`) on-device using static `squashfs-tools` staged on SD (or accepts a manually uploaded `mtd4.bin`), verifies in RAM, arms `mf_repair/repair.sh`, and flashes safely without touching `mtd0..mtd3` or `/ext`.

See the full end-to-end runbook in [`docs/releasing-and-upgrading.md`](docs/releasing-and-upgrading.md).

## Home Assistant MQTT Auto-Discovery

With `[mqtt] enabled = true`, `libre-nibbles` publishes retained discovery payloads under `<discovery_prefix>/<component>/<device_id>/<object_id>/config` (default `discovery_prefix = "homeassistant"`, `prefix = "libre-nibbles"`, `device_id = "pf11_<last6mac>"`):

- **Buttons**: `feed_now`, `feed_one`, `reset_desiccant`, `reboot`
- **Number**: `default_portions` (`1..=max_portions`)
- **Switch**: `indicator_led`
- **Sensors**: `feed_state`, `today_portions`, `last_feed_portions`, `last_feed_time`, `last_eating_duration`, `desiccant_days_remaining`, `fault_code`, `active_faults`, `wifi_rssi`, `uptime`, `free_ram`
- **Binary sensors**: `low_food`, `food_jam`, `fault_active`, `camera_rtsp_online`, `motion`, `pet_detected`, `pet_eating`, `sound_detected`
- **Events**: `feed_completed`, `pet_visit`

All command topics (`<prefix>/<device_id>/cmd/...`) ignore messages with `retain = true`. Birth messages on `<discovery_prefix>/status` trigger automatic discovery republication.

## MCU UART Protocol Summary

Frames use the Tuya-style `0x55 0xAA` wire format over `115200 8N1`:

```text
[0x55, 0xAA, 0x00, cmd:u8, len_hi:u8, len_lo:u8, payload:len, checksum:u8]
```

where `checksum = sum(bytes[0..6+len]) & 0xFF`.

Key commands: `0x00` Heartbeat, `0x01` ProductInfo, `0x02` WifiStatus, `0x04` ResetRequest, `0x05` DpStatus, `0x06` TimeSync (`[0x01, year-2000, month, day, hour, min, sec, weekday]`), `0x07` FactoryTest, `0x08` DpQuery, `0x09` DpCommand, `0x34` Init.

Confirmed Data Points (TLV `[id:u8, type:u8, len_hi:u8, len_lo:u8, value:len]`):

| DP ID | Type | Meaning |
| :--- | :--- | :--- |
| `0x01` | Raw | Meal plan schedule: 5 bytes/slot `[days_mask, hour, min, portions, enabled]`, Tuya MSB-first (`Mon=0x40`..`Sun=0x01`, `0x7F`=daily; clear `len=0` echoes `0x00`) |
| `0x03` | Value (`u32` BE) | Manual feed portion count |
| `0x04` | Enum (`u8`) | Feed state (`0` idle, `1` feeding, `2` done, `3` fault) |
| `0x0D` | Bitmap (`u8`) | Fault flags (`0x01` `food_jam`, `0x02` `low_food`, `0x04` `food_empty`, `0x08` `motor_or_battery_fault`, `0x10` `lid_or_power_fault`) |
| `0x0E` | Value (`u32` BE) | Feed report |
| `0x11` | Bool (`u8`) | Status indicator LED |
| `0x71` | Value (`u32` BE) | Play meal-call audio |

## License

`libre-nibbles` is licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [LICENSE](LICENSE) for the full text.
