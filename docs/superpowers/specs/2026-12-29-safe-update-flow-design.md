---
date: 2026-12-29
tags: [libre-nibbles, ota, update, safety, design]
status: proposed
---

# Safe Software Update Flow for `libre-nibbles`

## Goal

Provide a **manual-only** software update flow in the `libre-nibbles` Web UI ("Check for Update", never automatic) that works on **WAN-blocked feeders**, **preserves root/SSH access unconditionally**, **never bricks the device**, and **handles microSD card failures gracefully**.

## Context & Constraints

- **Hardware**: Oneisall PF11 / H1-C (`SigmaStar SSC373D`, ARMv7 Cortex-A7, 128 MB DDR3, Linux `5.10.117` uClibc, 16 MiB SPI NOR flash).
- **Flash layout**:
  - `mtd0` (`BOOT`, `0x03F000`) — never modified.
  - `mtd1` (`ENV`, `0x011000`) — never modified.
  - `mtd2` (`KERNEL`, `0x240000`) — never modified.
  - `mtd3` (`ROOTFS`, `0x140000`, ro SquashFS `/`) — patched once with `/ext/etc/boot.sh &` hook in `/etc/init.d/rcS`; holds BusyBox and `/usr/sbin/flashcp`. Never modified by updates.
  - `mtd4` (`CUSFM`, `0xB90000` / `12,124,160 B`, ro SquashFS `/fm`) — houses `/usr/bin/libre-nibbles`, vendor `/usr/bin/sepcamera`, and `/system/modules`. Only partition ever written during Tier 2 promotion.
  - `mtd5` (`DATA`, `0x0A0000` / `655,360 B`, rw JFFS2 `/ext`) — only writable persistent flash. Holds `dropbear`, host key, `authorized_keys`, `boot.sh`, `wifi_watchdog.sh`, `wpa_supplicant.conf`, `config.toml`, and `state.json`. Never used to stage binaries or flash images.
- **Network**: Both active feeders are intentionally blocked from the internet (`VLAN 100` WAN egress blocked). The daemon must **not** require outbound internet access or add TLS/HTTP client bloat (`rustls`).
- **Binary budget**: Static ARMv7 musl ELF must stay `<= 2,621,440 B` (2.5 MiB); currently `~1.49 MB`.
- **UI budget**: Single-file gzipped `ui/index.html` must stay `< 25 KB` gzipped; currently `~8.9 KB`.
- **Device tooling limits**: PF11 BusyBox lacks `sha256sum`, `curl`, `wget`, `nohup`, `setsid`, `tr`, `tee`, `nc`, and truncates `comm` names to 15 chars.
- **Public repo / vendor blobs**: `craigcabrey/libre-nibbles` is public `GPL-3.0-or-later`. GitHub Releases can **only** publish `libre-nibbles` binaries and open-source tools (`unsquashfs`/`mksquashfs`), never prebuilt `mtd4` SquashFS images containing proprietary vendor binaries (`sepcamera`, `/system/modules/*.ko`).

## Architecture Overview

A **two-tier** update model:

1. **Tier 1 — Routine Updates (microSD only, zero flash writes)**:
   - Browser checks GitHub Releases (`api.github.com/repos/craigcabrey/libre-nibbles/releases/latest`) and downloads `libre-nibbles-armv7-musl` + `SHA256SUMS` (or user uploads a local binary offline).
   - Browser verifies SHA-256 and streams the raw uncompressed ARMv7 ELF to the feeder over LAN.
   - Feeder performs exhaustive preflight checks, requires a verified SD backup, stages + read-back hashes on SD, validates ELF/ABI, runs RAM `--version` and flag checks, backs up the previous SD binary, swaps atomically, and restarts under `wifi_watchdog.sh`'s health gate.
   - On any failure, the SHA-256 is persistently quarantined in `/ext/etc/libre-nibbles/sd_quarantine.txt` and `wifi_watchdog.sh` immediately boots immutable `/fm/usr/bin/libre-nibbles` from built-in flash.
2. **Tier 2 — Built-in Flash Promotion (`mtd4`, explicit & gated)**:
   - Primary path: On-device `mtd4` repack using static ARMv7 `unsquashfs`/`mksquashfs` staged on the microSD card (never in `/ext` or counted against the 2.5 MB daemon budget). Unpacks the verified `mtd4` backup from SD scratch, swaps **only** `/usr/bin/libre-nibbles`, repacks with stock SquashFS flags, exhaustively verifies the output image, stages it in RAM (`/tmp`), arms `/mnt/s0/mf_repair/repair.sh`, and executes `deploy/flash-mtd4.sh`.
   - Manual fallback: Browser uploads a pre-packed `mtd4.bin` (built via `deploy/pack-cusfm.sh` or `pf11-root`) through the exact same preflight gates, SquashFS verification, RAM staging, and `flash-mtd4.sh` path.

## Authenticity & Integrity Verification

- Verification uses **SHA-256 checksums only** (no asymmetric signing key management).
- A pure-Rust FIPS 180-4 SHA-256 streaming implementation in `src/update/verify.rs` (zero external crypto crates) handles all device-side hashing.
- New daemon CLI subcommands reuse `verify.rs` so shell scripts do not depend on missing BusyBox `sha256sum`:
  - `libre-nibbles --verify-sha256 <path> <expected_hex>` — exits `0` on exact match, `1` on mismatch/error.
  - `libre-nibbles --verify-elf <path>` — validates static little-endian 32-bit ARM (`EM_ARM`) ELF with zero `PT_INTERP` segments.

## Components

### 1. New `src/update/` Module
- `src/update/mod.rs`: Update state machine, single serialization lock (`409 Conflict` when busy), SSE `update_progress` event emitter, atomic persistence of `/ext/etc/libre-nibbles/update_state.json` (< 2 KB) and `/ext/etc/libre-nibbles/sd_quarantine.txt` (64 B/line).
- `src/update/verify.rs`: Pure-Rust streaming SHA-256, static ARM32 ELF validator (`\x7fELF`, `ELFCLASS32`, `ELFDATA2LSB`, `ET_EXEC` or static PIE, `EM_ARM=40`, no `PT_INTERP`), SquashFS v4.0 header validator (`hsqs`, `s_major=4`, `s_minor=0`, `block_size=65536`, `compression=4` xz, flags `0x00c0`, size `1,048,576..=12,124,160`).
- `src/update/sd.rs`: Non-blocking, timeout-bounded microSD health classifier and safe mount/staging/rollback helper.
- `src/update/backup.rs`: Full `mtd0..mtd5` raw dump + logical `/ext/etc` tar archive + `manifest.json` + `SHA256SUMS` + read-back verification + `mf_repair/repair.sh.disabled` generator + streaming `.tar` download endpoint.
- `src/update/promote.rs`: Tier 2 preflight gate evaluator, static `unsquashfs`/`mksquashfs` staging and invocation on SD scratch, repacked image verification, manual `mtd4.bin` upload handler, RAM staging, `repair.sh` arming/disarming, detached `flash-mtd4.sh` launcher.

### 2. microSD Card Layout (`/mnt/s0`)

```text
/mnt/s0/
├── libre-nibbles                     # Active Tier 1 SD binary (copied to /tmp before exec)
├── libre-nibbles.sha256              # Expected SHA-256 of active SD binary
├── .nibbles-update/
│   ├── staging/                      # Temp upload/verify/repack scratch (never executed directly)
│   ├── prev/                         # Previous known-good SD binary + .sha256 (1-click rollback)
│   ├── tools/                        # Optional static ARMv7 unsquashfs/mksquashfs (for Tier 2)
│   ├── pending                       # Written before SD switch; removed after health gate passes
│   └── last_flash.json               # Outcome of last Tier 2 mtd4 flash
├── pf11-backups/
│   └── <YYYY-MM-DDTHH-MM-SSZ>/
│       ├── mtd0_BOOT.bin .. mtd5_DATA.bin
│       ├── ext_etc.tar               # dropbear, keys, boot.sh, wifi_watchdog.sh, config.toml, state.json, etc.
│       ├── manifest.json             # MAC, device name, timestamps, partition sizes, versions, root check results
│       └── SHA256SUMS                # Read-back verified SHA-256 of every file
└── mf_repair/
    └── repair.sh.disabled            # Inert until armed automatically right before a Tier 2 mtd4 flash
```

### 3. `/ext/etc/libre-nibbles/` Persistent Files (tiny footprint, < 4 KB total)
- `update_state.json`: `last_known_good_sd`, `soak_started_at_unix`, `last_backup`, `last_flash_result`, `active_pending`.
- `sd_quarantine.txt`: newline-delimited lowercase 64-char SHA-256 hashes of SD binaries that failed verification or health checks. Readable directly by BusyBox `grep` in `wifi_watchdog.sh` without `jq`.

## microSD Failure Resilience

MicroSD cards frequently fail silently, enter read-only mode, corrupt after power loss, or fail to mount. Every layer treats the SD card as untrusted/ephemeral:

1. **Explicit SD health states** (`src/update/sd.rs`, bounded timeouts, never hangs daemon):
   - `missing` — neither `/dev/mmcblk0p1` nor `/dev/mmcblk0` present.
   - `unmounted` — block device present, not mounted at `/mnt/s0` (UI offers diagnostic + explicit `POST /api/v1/update/sd/mount`).
   - `read_only` — mounted `ro` or write probe fails with `EROFS` (UI warns card is likely worn out and should be replaced with a fresh FAT32 MBR card).
   - `corrupted_or_io_error` — write→`fsync`→readback→delete probe fails, `EIO`, missing/corrupt `.sha256`, or checksum mismatch.
   - `insufficient_space` — `< 64 MiB` free for Tier 1/backup, `< 128 MiB` free for Tier 2 repack.
   - `healthy` — mounted `rw`, probe passes, space sufficient.
2. **Runtime & boot isolation**:
   - `wifi_watchdog.sh` waits at most `6s` for `/mnt/s0` at boot.
   - Copies `/mnt/s0/libre-nibbles` to `/tmp/libre-nibbles` (RAM) **before** executing, so sudden hot-eject or hardware failure never causes `SIGBUS`.
   - Runs `/fm/usr/bin/libre-nibbles --verify-sha256 /tmp/libre-nibbles <expected>` **on the RAM copy** (catching flaky-card read flips).
   - Any mount timeout, copy error, hash mismatch, or quarantine hit writes the reason to `/tmp/libre-nibbles.sd_error` (shown in Web UI) and immediately boots immutable `/fm/usr/bin/libre-nibbles`.
   - All schedules (`state.json`), config (`config.toml`), Wi-Fi credentials, SSH/root access, and quarantine records live on `/ext` (`mtd5`), completely independent of the SD card.
3. **Mid-operation failure**:
   - Tier 1 stages to `.nibbles-update/staging/`, `fsync`s, and reads back full SHA-256 *before* swapping. Any `EIO`/`EROFS` aborts cleanly without touching the active SD binary or flash.
   - Tier 2 **hard-blocks** `mtd4` promotion if SD fails the write/readback probe or backup verification.
   - `deploy/flash-mtd4.sh` stages and re-hashes `mtd4.new.bin` **in RAM (`/tmp`)** *before* stopping services or calling `flashcp`, so an SD failure mid-flash cannot corrupt the flash write.
4. **Off-device backup copy**:
   - `GET /api/v1/update/backup/download` streams the latest verified backup directory as a `.tar` bundle so the user retains a copy even if the SD card dies physically.

## Root-Preservation Guardrails

Shared `check_root_integrity()` runs before backup, stage, apply, promote, and on post-flash startup:
- `/etc/init.d/rcS` contains `/ext/etc/boot.sh`.
- `/ext/etc/dropbear` exists, executable, size > 0.
- `/ext/etc/dropbear_ecdsa_host_key` exists, mode `0600`.
- `/ext/etc/authorized_keys` exists, non-empty, mode `0600`.
- `/ext/etc/boot.sh` and `/ext/etc/wifi_watchdog.sh` exist, executable.
- `/ext/etc/libre-nibbles/config.toml` and `state.json` exist and parse cleanly.
- `/fm/usr/bin/libre-nibbles` exists and is executable.

Any failure hard-blocks mutating update/promote operations and surfaces the exact failing check in the Web UI.

## Flows

### Flow A: SD Backup & Recovery Kit (`POST /api/v1/update/backup`)
1. Verify `update_lock` acquired, `sd_health == healthy` (`>= 64 MiB` free), and `check_root_integrity()` passes.
2. Create `/mnt/s0/pf11-backups/<timestamp>.tmp/`.
3. Stream-dump `mtd0..mtd5` from `/dev/mtdNro` (fallback `/dev/mtdN`), computing source SHA-256 during read.
4. Archive `/ext/etc/{dropbear,dropbear_ecdsa_host_key,authorized_keys,boot.sh,wifi_watchdog.sh,wpa_supplicant.conf}`, `/ext/etc/libre-nibbles/{config.toml,state.json,update_state.json,sd_quarantine.txt}`, `/ext/TotalDebug` (if present), and `/ext/config/serial_com_cfg.json` into uncompressed `ext_etc.tar`.
5. Write `manifest.json` and `SHA256SUMS`; `sync_all()` every file.
6. **Read-back verify** every `mtdN_*.bin` from SD against exact `/proc/mtd` size and source SHA-256; verify SquashFS `hsqs` magic on `mtd3_ROOTFS.bin` and `mtd4_CUSFM.bin`; verify required root/config entries exist in `ext_etc.tar`.
7. Atomic rename `<timestamp>.tmp/` → `<timestamp>/`.
8. Write/refresh self-disarming recovery script `/mnt/s0/mf_repair/repair.sh.disabled` referencing `<timestamp>/mtd4_CUSFM.bin` and its SHA-256. When armed, it:
   - Immediately renames itself `mv "$0" "$0.done"` (prevents boot loops).
   - Logs to `/mnt/s0/mf_repair/repair.log`.
   - Verifies exact size `12,124,160 B` and copies `mtd4_CUSFM.bin` to `/tmp/mtd4_restore.bin` (RAM).
   - Runs `/usr/sbin/flashcp /tmp/mtd4_restore.bin /dev/mtd4` (only `mtd4`; never `mtd0..mtd3` or `/ext`).
   - Writes `restored_at` marker, `sync`, reboots.
9. Prune old backups keeping newest 3 (never delete the oldest baseline backup or newest backup).
10. Update `last_backup` in `update_state.json`.

### Flow B: Tier 1 — Check for Update & Safe SD Binary Update
1. **Check for Update (browser-mediated)**:
   - User clicks **Check for Update** in Web UI.
   - Browser fetches `https://api.github.com/repos/craigcabrey/libre-nibbles/releases/latest` and `SHA256SUMS` asset.
   - Compares tag against `firmware_version`/`build_sha` from `GET /api/v1/update/status`.
   - Shows current version/source, latest version, release notes summary, binary size, expected SHA-256.
   - If browser is offline/blocked, displays a clear non-fatal notice directing to the **Manual Binary Upload** panel.
2. **Stage (`POST /api/v1/update/stage`)**:
   - Browser downloads `libre-nibbles-armv7-musl`, verifies SHA-256 via `crypto.subtle.digest`, and uploads raw uncompressed ELF with `X-Expected-Sha256` and optional `X-Target-Version` (and optional `X-Clear-Quarantine`).
   - Daemon enforces: lock free, `sd_health == healthy` (`>= 64 MiB`), verified backup exists, `check_root_integrity()` green, size `<= 2,621,440 B`, `MemAvailable >= 16 MiB`, hash not quarantined (unless explicitly cleared).
   - Streams to `/mnt/s0/.nibbles-update/staging/libre-nibbles.new`, `sync_all()`.
   - Re-reads from SD and verifies SHA-256 == `X-Expected-Sha256`.
   - Validates static ARM32 ELF header (`verify.rs`).
   - Copies to RAM `/tmp/libre-nibbles.stage` and executes with 5s timeouts: `--version` (matches expected tag if given) and `--health-check --help` (ensures watchdog health-check contract preserved). Deletes `/tmp/libre-nibbles.stage`.
3. **Apply (`POST /api/v1/update/apply`)**:
   - Backs up existing `/mnt/s0/libre-nibbles` (if present) → `/mnt/s0/.nibbles-update/prev/libre-nibbles` + `.sha256` (read-back verified).
   - Writes `/mnt/s0/.nibbles-update/pending` with `{ sha256, version, started_at_unix, prev_exists }`.
   - Writes `/mnt/s0/libre-nibbles.new`, `fsync`, atomic rename to `/mnt/s0/libre-nibbles`, writes `/mnt/s0/libre-nibbles.sha256`, `sync`.
   - Touches `/tmp/libre-nibbles.restart` and exits `0` so `wifi_watchdog.sh` immediately takes over.
4. **Watchdog Health Gate (`deploy/wifi_watchdog.sh`)**:
   - Copies `/mnt/s0/libre-nibbles` → `/tmp/libre-nibbles`, verifies SHA-256 on RAM copy using trusted `/fm/usr/bin/libre-nibbles --verify-sha256`.
   - Checks hash is not in `/ext/etc/libre-nibbles/sd_quarantine.txt` or `/tmp/libre-nibbles.sd_bad`.
   - Launches and probes with `/fm/usr/bin/libre-nibbles --health-check --port 80 --timeout 2` for up to 30s (non-strict: HTTP `200`/`503` with `checks.mcu_connected == true`).
   - **Pass**: removes `.nibbles-update/pending`, updates `last_known_good_sd` and `soak_started_at_unix` in `update_state.json`.
   - **Fail**: kills bad process, removes `/tmp/libre-nibbles`, appends SHA-256 to `/ext/etc/libre-nibbles/sd_quarantine.txt` and `/tmp/libre-nibbles.sd_bad`, writes error reason to `/tmp/libre-nibbles.sd_error`, removes `.nibbles-update/pending`, and immediately starts immutable `/fm/usr/bin/libre-nibbles`.
5. **1-Click Rollback (`POST /api/v1/update/rollback`)**:
   - `{"target": "prev_sd"}`: verifies `.nibbles-update/prev/libre-nibbles` against `.sha256`, restores atomically, restarts via watchdog.
   - `{"target": "flash"}`: appends current SD SHA-256 to quarantine (or renames active SD binary to `.disabled`) and restarts on `/fm/usr/bin/libre-nibbles`.

### Flow C: Tier 2 — Promote to Built-In Flash (`mtd4`) & Manual `mtd4.bin` Fallback
1. **Preflight Gates** (all required; `412 Precondition Failed` on any failure):
   - Active `binary_source == "sd"` and `sd_fallback_active == false`.
   - Strict `/health` returns `200 OK` (`mcu_connected`, `rtsp_online`, `ntp_synced`, `sepcam_ipc_connected` all `true`).
   - Continuous healthy soak duration `>= 24h` (overridable only with explicit `allow_short_soak: true` confirmation).
   - `sd_health == healthy` (`>= 128 MiB` free).
   - Fresh verified backup exists on SD with `repair.sh.disabled` present.
   - `check_root_integrity()` all green.
   - `MemAvailable >= 24 MiB`.
   - Explicit `confirm: true` from user.
2. **Primary Path (`POST /api/v1/update/promote`) — On-device repack**:
   - Requires static ARMv7 `unsquashfs` and `mksquashfs` in `/mnt/s0/.nibbles-update/tools/` (uploaded via `POST /api/v1/update/tools` by browser from matching GitHub Release or manually, verified for SHA-256 + static ARM32 ELF).
   - Unpacks verified backup `mtd4_CUSFM.bin` to `/mnt/s0/.nibbles-update/staging/cusfm-root`.
   - Confirms `usr/bin/sepcamera`, `usr/bin/libre-nibbles`, and `system/modules/` exist.
   - Copies verified active `/mnt/s0/libre-nibbles` to `cusfm-root/usr/bin/libre-nibbles` (`chmod 0755`) and verifies SHA-256.
   - Repacks: `mksquashfs cusfm-root staging/mtd4.new.bin -comp xz -b 65536 -noappend -all-root -processors 1 -mem 16M` (bounded 180s timeout). Cleans `cusfm-root/`.
   - Exhaustively verifies `staging/mtd4.new.bin`:
     - Size `1,048,576..=12,124,160 B`.
     - SquashFS v4.0 header (`hsqs`, `v4.0`, `block_size=65536`, `xz`, flags `0x00c0`).
     - `unsquashfs -l` confirms `usr/bin/sepcamera`, `usr/bin/libre-nibbles`, `system/modules/` present.
     - Extracts `usr/bin/libre-nibbles` to `/tmp` and verifies SHA-256 + `--version` match active SD binary.
3. **Manual Fallback Path (`POST /api/v1/update/promote/upload`)**:
   - Accepts pre-packed `mtd4.bin` (from `deploy/pack-cusfm.sh` or `pf11-root`) with `X-Expected-Sha256`.
   - Streams to `/mnt/s0/.nibbles-update/staging/mtd4.new.bin` (`<= 12,124,160 B`) and runs the exact same preflight gates and SquashFS/SHA-256 verification checks.
4. **Flash Execution (`deploy/flash-mtd4.sh`)**:
   - Copies `staging/mtd4.new.bin` to **RAM** (`/tmp/mtd4.new.bin`) and re-verifies SHA-256 from RAM.
   - Arms recovery: renames `/mnt/s0/mf_repair/repair.sh.disabled` → `/mnt/s0/mf_repair/repair.sh` (`sync`).
   - Writes `in_progress` marker to `/ext/etc/libre-nibbles/last_flash.log` and `/mnt/s0/.nibbles-update/last_flash.json`.
   - Launches detached `deploy/flash-mtd4.sh` via subshell (no `nohup`/`setsid`):
     - Re-checks `MemAvailable >= 20 MiB` and exact `/dev/mtd4` target (`0xB90000`).
     - Stops watchdog/apps/holders of `/fm|/sgsys|/sgusr`, unloads drivers, `drop_caches`, `umount /fm` (on failure: abort, disarm `repair.sh`, log error, reboot untouched).
     - Runs `/usr/sbin/flashcp /tmp/mtd4.new.bin /dev/mtd4`, records `FLASHCP_RC`, `sync`, `/sbin/reboot`.
5. **Post-flash Boot Verification**:
   - On startup, if `last_flash.json` is `in_progress`:
     - Runs `check_root_integrity()`.
     - Verifies `/fm/usr/bin/libre-nibbles --version` matches target version.
     - Waits for `mcu_connected == true`.
     - Disarms `/mnt/s0/mf_repair/repair.sh` → `repair.sh.disabled`.
     - Records `succeeded` in `last_flash.json` and `update_state.json`.
   - If the feeder fails to boot after flash, power-cycling once executes `mf_repair/repair.sh`, restoring the verified `mtd4_CUSFM.bin` backup from SD and disarming itself.

## REST API Surface (`src/web/api.rs`)

| Method | Path | Purpose |
| :--- | :--- | :--- |
| `GET` | `/api/v1/update/status` | Full update/SD/backup/root/soak/job status |
| `POST` | `/api/v1/update/sd/mount` | Safe explicit mount attempt if `unmounted` |
| `POST` | `/api/v1/update/backup` | Create & read-back verify SD backup + `repair.sh.disabled` |
| `GET` | `/api/v1/update/backup/download` | Stream latest verified backup as `.tar` |
| `POST` | `/api/v1/update/stage` | Upload & verify raw ARMv7 `libre-nibbles` binary to SD staging |
| `POST` | `/api/v1/update/apply` | Atomically activate staged SD binary with health gate |
| `POST` | `/api/v1/update/rollback` | Revert to `prev_sd` or immutable `flash` |
| `POST` | `/api/v1/update/quarantine/clear` | Clear one or all hashes from `sd_quarantine.txt` |
| `POST` | `/api/v1/update/tools` | Upload & verify static ARMv7 `unsquashfs`/`mksquashfs` to SD |
| `POST` | `/api/v1/update/promote` | Tier 2 on-device `mtd4` repack, verify, arm recovery, flash |
| `POST` | `/api/v1/update/promote/upload` | Manual `mtd4.bin` upload fallback through identical gates |

## Web UI (`ui/index.html`)

Add a compact **Updates** section inside the existing **Settings & Diagnostics** tab (keeping total gzipped UI well under `25 KB`):
- **Status strip**: version/SHA, running source (`Built-in flash` / `SD card`), SD health badge + failure-specific remediation guidance, root integrity badge (`Protected` / failing item), last backup timestamp.
- **Step 1 — Backup & Recovery**: *Create SD Backup* button + *Download Backup (.tar)* link.
- **Step 2 — Tier 1: Safe SD Update**: *Check for Update* button (browser GitHub fetch), *Download & Stage to SD*, preflight checklist readout, *Apply Update (Restart on SD)*, collapsible *Manual Binary Upload*, and *Rollback* buttons (`Previous SD` / `Built-in Flash`).
- **Step 3 — Tier 2: Promote to Built-In Flash (`mtd4`)**: collapsible panel with all 8 preflight gates, *Promote SD Build to Built-In Flash (`mtd4`)* button (with confirmation + optional short-soak override), and collapsible *Manual `mtd4.bin` Upload* fallback.

## CI & Release Workflows (Existing `.github/workflows/`)

Preserve existing workflow structure and artifact names in `.github/workflows/ci.yml` and `.github/workflows/release.yml`:
- Existing `release.yml` already publishes:
  - `libre-nibbles-armv7-musl` (uncompressed static ELF — used directly by Web UI)
  - `libre-nibbles-armv7-musl.xz`
  - `SHA256SUMS`
- Extend `release.yml` to also build/publish static ARMv7 musl `unsquashfs-armv7-musl` and `mksquashfs-armv7-musl` and include them in `SHA256SUMS`.
- Keep existing `ci.yml` checks (`fmt`, `clippy -D warnings`, `test`, `sh -n`, ARMv7 `<= 2.5 MB` gate, `tools/pf11-root` checks).

## Testing Strategy

### Host Unit & Integration Tests (`cargo test`)
- Pure-Rust SHA-256 against NIST test vectors and streaming chunk boundaries.
- ELF validator: valid ARM32 static, x86_64 reject, 64-bit reject, big-endian reject, `PT_INTERP` dynamic reject, truncated reject.
- SquashFS v4.0 header validator: valid stock header, wrong magic, wrong version, wrong block size, wrong compression, wrong flags, oversized reject.
- SD health classifier: `missing`, `unmounted`, `read_only`, `corrupted_or_io_error`, `insufficient_space`, `healthy`.
- `update_state.json` & `sd_quarantine.txt` atomic persistence and corrupt-file recovery.
- `check_root_integrity()` for every failure case (missing `rcS` hook, missing `dropbear`, bad key permissions, missing `config.toml`/`state.json`).
- Backup manifest & `mf_repair/repair.sh.disabled` generator (asserts self-disarming `mv "$0" "$0.done"` first and targets `/dev/mtd4` only).
- Axum API tests: `409 Conflict` lock, `412 Precondition Failed` promote gates, bad SHA-256 rejection, oversized payload rejection, rollback endpoints.

### Hardware Verification (`192.168.100.92`, extend `docs/hardware-test-matrix.md`)
- `UPD-01`: Create SD backup + read-back verify + browser `.tar` download.
- `UPD-02`: Tier 1 browser-mediated & manual SD update end-to-end.
- `UPD-03`: Bad SHA-256 / corrupt ELF / dynamic binary rejected at stage.
- `UPD-04`: Broken SD binary fails health gate → quarantined persistently across reboot → auto-fallback to `flash`.
- `UPD-05`: SD removed / read-only / corrupted / unmounted → accurate UI state + feeder remains healthy on `flash`.
- `UPD-06`: 1-click rollback (`prev_sd` and `flash`).
- `UPD-07`: Tier 2 on-device `mtd4` promote end-to-end; verify `repair.sh.disabled` armed/disarmed and root/SSH/schedule/RTSP intact.
- `UPD-08`: Tier 2 manual `mtd4.bin` upload fallback.
- `UPD-09`: Simulated `mtd4` boot failure → power-cycle → `mf_repair/repair.sh` restores backup and disarms itself.
