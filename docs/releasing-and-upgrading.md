# Releasing & Upgrading `libre-nibbles`

`libre-nibbles` uses a **manual-only, two-tier** software update flow designed for **WAN-blocked** Oneisall PF11 / H1-C feeders. Nothing is ever downloaded, staged, or applied automatically.

- **Tier 1 (Routine Updates)**: Runs the new binary from a microSD card (`/mnt/s0/libre-nibbles`), keeping immutable built-in flash (`/fm/usr/bin/libre-nibbles` in `mtd4`) as a guaranteed fallback. **Never writes SPI NOR flash.**
- **Tier 2 (Promote to Built-In Flash)**: Explicitly promotes a proven SD build into `mtd4` (`CUSFM`) after 8 preflight gates, a verified full-flash SD backup, RAM staging, and automatic `mf_repair/repair.sh` arming.

---

## 1. Cutting a Release (Maintainer)

1. Bump `version` in `Cargo.toml` (and `Cargo.lock`) and commit on `main`.
2. Ensure CI is green (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `sh -n deploy/*.sh cross/*.sh`, ARMv7 `<= 2.5 MiB` budget).
3. Tag and push:

   ```sh
   git tag -a v0.2.0 -m "Release v0.2.0"
   git push origin main --tags
   ```

4. `.github/workflows/release.yml` automatically builds and publishes:

   | Artifact | Purpose |
   | :--- | :--- |
   | `libre-nibbles-armv7-musl` | Uncompressed static ARMv7 ELF (uploaded directly via Web UI) |
   | `libre-nibbles-armv7-musl.xz` | Compressed binary for manual/CLI download |
   | `unsquashfs-armv7-musl` | Static ARMv7 tool for Tier 2 on-device `mtd4` repack (staged on SD only) |
   | `mksquashfs-armv7-musl` | Static ARMv7 tool for Tier 2 on-device `mtd4` repack (staged on SD only) |
   | `SHA256SUMS` | SHA-256 digests for all four release artifacts |

   > **Why no prebuilt `mtd4` image?** `mtd4` (`CUSFM`) contains proprietary vendor binaries (`sepcamera`, `/system/modules/*.ko`). GitHub Releases publishes only open-source binaries (`libre-nibbles` and `squashfs-tools`).

---

## 2. Preparing the Feeder (One-Time Backup & SD Card)

Before upgrading any feeder:

1. Insert a **FAT32 MBR** microSD card with at least **128 MiB free** (64 MiB minimum for Tier 1 + backup; 128 MiB required for Tier 2 on-device `mtd4` repack).
2. Open the feeder Web UI → **Settings & Diagnostics → Updates**.
3. Confirm:
   - **SD Health** is `healthy` (if `unmounted`, click **Mount SD**; if `read_only`, replace the card).
   - **Root Integrity** is `Protected` (verifies `/etc/init.d/rcS` boot hook, `dropbear`, `dropbear_ecdsa_host_key` `0600`, `authorized_keys` `0600`, `boot.sh`, `wifi_watchdog.sh`, `config.toml`, `state.json`, and `/fm/usr/bin/libre-nibbles`).
4. Click **Create SD Backup**. This dumps `mtd0..mtd5` + `/ext/etc` (`ext_etc.tar`) + `manifest.json` + `SHA256SUMS`, read-back verifies every partition and hash, and writes an **inert** recovery script to `/mnt/s0/mf_repair/repair.sh.disabled`.
5. Click **Download Backup (.tar)** to save an off-device copy in case the microSD card ever fails physically.

> **Root-Preservation Guarantee**: `mtd0` (`BOOT`), `mtd1` (`ENV`), `mtd2` (`KERNEL`), `mtd3` (`ROOTFS` with `/etc/init.d/rcS` hook), and `/ext/etc/*` (`dropbear`, keys, `boot.sh`, `wifi_watchdog.sh`, `config.toml`, `state.json`) are **strictly read-only** during both Tier 1 and Tier 2 updates.

---

## 3. Tier 1: Safe SD Binary Update

Both feeders are normally blocked from the internet (`VLAN 100`). The feeder daemon **never** calls GitHub directly; your browser mediates the check and upload over LAN.

### Option A: Browser-Mediated Check & Stage (Recommended)
1. In **Settings & Diagnostics → Updates**, click **Check for Update**.
   - Your browser queries `api.github.com/repos/craigcabrey/libre-nibbles/releases/latest` and fetches `SHA256SUMS`.
2. If a newer version is shown, click **Download & Stage to SD**.
   - Over HTTPS origins, the browser pre-verifies SHA-256 via `crypto.subtle.digest`. Over plain HTTP LAN origins, the browser skips client-side pre-hash and relies on full on-device pure-Rust SHA-256 verification.
   - On-device `POST /api/v1/update/stage` enforces: concurrency lock free, SD healthy (`>= 64 MiB`), verified backup present, root integrity green, size `<= 2.5 MiB`, `MemAvailable >= 16 MiB`, hash not quarantined, write→`fsync`→read-back SHA-256 match, static ARM32 ELF check (no `PT_INTERP`), and RAM dry-run `--version` + `--health-check --help`.
3. Click **Apply Update (Restart on SD)**.
   - Saves previous SD binary to `/mnt/s0/.nibbles-update/prev/`.
   - Writes `/mnt/s0/.nibbles-update/pending`, atomically swaps `/mnt/s0/libre-nibbles` + `.sha256`, and signals `wifi_watchdog.sh` via `/tmp/libre-nibbles.restart`.
4. **Automatic Health Gate**: `wifi_watchdog.sh` copies `/mnt/s0/libre-nibbles` to RAM (`/tmp/libre-nibbles`), verifies SHA-256 **on the RAM copy** via `/fm/usr/bin/libre-nibbles --verify-sha256`, and probes `/health` for up to 30s (`mcu_connected == true`).
   - **Pass**: Clears `.nibbles-update/pending` and records `last_known_good_sd` + `soak_started_at_unix`.
   - **Fail**: Kills the bad process, appends the SHA-256 to persistent `/ext/etc/libre-nibbles/sd_quarantine.txt` (survives reboots!), writes the reason to `/tmp/libre-nibbles.sd_error`, and immediately boots immutable `/fm/usr/bin/libre-nibbles` from built-in flash.

### Option B: Offline Manual Upload
If your browser is offline or GitHub is unreachable:
1. Obtain `libre-nibbles-armv7-musl` and its 64-char SHA-256 from `SHA256SUMS`.
2. Expand **Manual Binary Upload**, select the file, paste the expected SHA-256, and upload. It runs through the exact same staging, verification, and apply steps above.

### 1-Click Rollback
- **Revert to Previous SD**: Verifies `/mnt/s0/.nibbles-update/prev/libre-nibbles` against its `.sha256`, restores atomically, and restarts via watchdog.
- **Fall back to Built-in Flash**: Quarantines the active SD SHA-256 and restarts cleanly on immutable `/fm/usr/bin/libre-nibbles`.

---

## 4. Tier 2: Promote SD Build to Built-In Flash (`mtd4`)

Once an SD build has proven healthy (recommended: **24+ hours** soak):

### Preflight Gates (All 8 Required)
1. Active running binary source is `sd` (`sd_fallback_active == false`).
2. Strict `GET /health` returns `200 OK` (`mcu_connected`, `rtsp_online`, `ntp_synced`, `sepcam_ipc_connected` all `true`).
3. Healthy soak duration `>= 24h` (overridable only with explicit short-soak confirmation checkbox).
4. SD card is `healthy` (`>= 128 MiB` free).
5. Verified backup exists on SD with `mf_repair/repair.sh.disabled` present.
6. Root integrity passes all 9 checks.
7. `MemAvailable >= 24 MiB`.
8. Explicit user confirmation checkbox checked.

### Option A: On-Device `mtd4` Repack (One-Click)
1. If `unsquashfs` / `mksquashfs` are not yet on `/mnt/s0/.nibbles-update/tools/`, upload `unsquashfs-armv7-musl` and `mksquashfs-armv7-musl` (with their `SHA256SUMS` hashes) via the **Upload Tool** controls in the UI (or let the browser fetch them from the release).
2. Click **Promote SD Build to Built-In Flash (`mtd4`)**.
3. The daemon:
   - Unpacks the verified `mtd4_CUSFM.bin` backup onto SD scratch (never touches `/dev/mtd4` yet).
   - Verifies `usr/bin/sepcamera`, `usr/bin/libre-nibbles`, and `system/modules/` exist.
   - Replaces **only** `usr/bin/libre-nibbles` with the verified active SD binary.
   - Repacks with stock SquashFS flags (`-comp xz -b 65536 -noappend -all-root -processors 1 -mem 16M`).
   - Verifies output size (`1 MiB..=12,124,160 B`), SquashFS v4.0 XZ header/flags (`0x00c0`), required paths, and extracted binary SHA-256 + `--version`.
   - Copies `mtd4.new.bin` to **RAM (`/tmp/mtd4.new.bin`)** and re-verifies SHA-256 **from RAM** (so even an SD failure mid-flash cannot corrupt the write).
   - Arms `/mnt/s0/mf_repair/repair.sh` (renaming from `repair.sh.disabled`).
   - Writes `in_progress` to `last_flash.json` and launches detached `deploy/flash-mtd4.sh`.
4. `flash-mtd4.sh` verifies `/dev/mtd4` (`00b90000`) and `MemAvailable >= 20 MiB`, stops services, unloads drivers, unmounts `/fm` (if `umount /fm` or any pre-stop check fails, it **disarms `repair.sh`**, writes `aborted`, leaves `mtd4` untouched, and exits/reboots cleanly), runs `/usr/sbin/flashcp /tmp/mtd4.new.bin /dev/mtd4`, `sync`s, and reboots.
5. **Post-Flash Boot Check**: On first boot, the new daemon verifies `check_root_integrity()`, checks `--version` matches target, waits for `mcu_connected == true`, **disarms** `repair.sh` back to `repair.sh.disabled`, and records `succeeded` in `last_flash.json` and `update_state.json`. If disarming fails, it marks `failed` so you know `repair.sh` is still armed.

### Option B: Manual `mtd4.bin` Upload Fallback
If you packed `mtd4.bin` off-device using `deploy/pack-cusfm.sh` or `pf11-root`, expand **Manual `mtd4.bin` Upload** and submit it with its expected SHA-256. It runs through the exact same 8 preflight gates, SquashFS header/size checks, RAM staging, `repair.sh` arming, and `flash-mtd4.sh` flow.

---

## 5. microSD Failure & Disaster Recovery

| SD State | Behavior & Remediation |
| :--- | :--- |
| `missing` | Feeder runs normally from built-in flash. Insert a FAT32 MBR card to update/backup. |
| `unmounted` | Feeder runs normally from flash. Click **Mount SD** in Settings → Updates. |
| `read_only` | Classic end-of-life SD mode. Updates blocked; replace with a fresh FAT32 MBR card. |
| `corrupted_or_io_error` | Write/read-back probe or checksum failed. Feeder safely skips SD and runs from flash. Reformat or replace card. |
| `insufficient_space` | Free space below 64 MiB (Tier 1) or 128 MiB (Tier 2). Clear space or use a larger card. |
| Bad SD binary after update | Quarantined persistently in `/ext/etc/libre-nibbles/sd_quarantine.txt`; watchdog automatically boots built-in flash. |

### Zero-Teardown `mf_repair` Recovery
If a Tier 2 `mtd4` flash ever fails to boot before post-flash verification disarms `repair.sh`:
1. Power-cycle the feeder once (unplug power, wait 5s, plug back in).
2. Stock `/etc/init.d/rcS` runs `/mnt/s0/mf_repair/repair.sh` automatically.
3. The script **immediately renames itself to `repair.sh.done`** (preventing boot loops), copies the verified `mtd4_CUSFM.bin` backup to RAM (`/tmp/mtd4_restore.bin`), runs `/usr/sbin/flashcp /tmp/mtd4_restore.bin /dev/mtd4`, and reboots cleanly. `mtd0..mtd3` and `/ext` (root/SSH/config/schedules) are never touched.
