use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ntp;
use crate::update::sd::{classify_sd, SdHealth, TIER1_MIN_FREE_BYTES};
use crate::update::verify::{to_hex, verify_file_sha256, Sha256};
use crate::update::{
    check_root_integrity, sync_parent_dir, write_bytes_atomic, BackupSummary, UpdatePaths,
};

const SQUASHFS_MAGIC_BYTES: [u8; 4] = *b"hsqs";
const COPY_BUF_SIZE: usize = 16 * 1024;
const KEEP_NEWEST_BACKUPS: usize = 3;
const REPAIR_SCRIPT_DISABLED: &str = "repair.sh.disabled";
const REPAIR_SCRIPT_ARMED: &str = "repair.sh";

const REQUIRED_EXT_TAR_ENTRIES: &[&str] = &[
    "ext/etc/dropbear",
    "ext/etc/dropbear_ecdsa_host_key",
    "ext/etc/authorized_keys",
    "ext/etc/boot.sh",
    "ext/etc/wifi_watchdog.sh",
    "ext/etc/libre-nibbles/config.toml",
    "ext/etc/libre-nibbles/state.json",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MtdPart {
    pub index: u8,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub id: String,
    pub created_at_unix: u64,
    pub version: String,
    pub build_sha: String,
    pub binary_source: String,
    pub mac: String,
    pub device_name: String,
    pub partitions: Vec<MtdPart>,
    pub mtd4_sha256: String,
    pub mtd4_size_bytes: u64,
    pub total_bytes: u64,
    pub verified: bool,
    pub root_integrity_ok: bool,
    pub files: Vec<BackupFileEntry>,
}

/// Parses `/proc/mtd` into ordered `MtdPart` entries with exact byte sizes.
pub fn parse_proc_mtd(raw: &str) -> Vec<MtdPart> {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(idx_str) = dev.strip_prefix("mtd").and_then(|s| s.strip_suffix(':')) else {
            continue;
        };
        let Ok(index) = idx_str.parse::<u8>() else {
            continue;
        };
        let Some(size_hex) = fields.next() else {
            continue;
        };
        let Ok(size) = u64::from_str_radix(size_hex, 16) else {
            continue;
        };
        let Some(_erasesize) = fields.next() else {
            continue;
        };
        let rest_name = fields.collect::<Vec<_>>().join(" ");
        let name = rest_name.trim_matches('"').to_string();
        if name.is_empty() {
            continue;
        }
        parts.push(MtdPart { index, name, size });
    }
    parts
}

/// Generates the self-disarming `mf_repair/repair.sh.disabled` recovery script.
///
/// The script:
/// - immediately renames itself with `mv "$0" "$0.done"` so it can never boot-loop,
/// - logs exclusively to `/mnt/s0/mf_repair/repair.log`,
/// - verifies `mtd4_CUSFM.bin` size and copies it to `/tmp/mtd4_restore.bin` (RAM),
/// - flashes ONLY `/dev/mtd4` via `/usr/sbin/flashcp`,
/// - syncs and reboots.
pub fn render_repair_script(backup_id: &str, mtd4_sha256: &str, mtd4_size: u64) -> String {
    format!(
        r#"#!/bin/sh
mv "$0" "$0.done" || exit 1
LOG="/mnt/s0/mf_repair/repair.log"
BACKUP_ID="{backup_id}"
SRC="/mnt/s0/pf11-backups/$BACKUP_ID/mtd4_CUSFM.bin"
RAM_IMG="/tmp/mtd4_restore.bin"
EXPECTED_SIZE="{mtd4_size}"
EXPECTED_SHA256="{mtd4_sha256}"

log() {{
    echo "$(date -u '+%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || date) $*" >> "$LOG"
}}

posix_size() {{
    SZ=$(wc -c < "$1")
    # shellcheck disable=SC2086
    set -- $SZ
    echo "$1"
}}

log "mf_repair starting backup=$BACKUP_ID expected_size=$EXPECTED_SIZE expected_sha256=$EXPECTED_SHA256"

if [ ! -f "$SRC" ]; then
    log "ERROR: missing backup image $SRC"
    exit 1
fi

ACTUAL_SIZE=$(posix_size "$SRC")
if [ "$ACTUAL_SIZE" != "$EXPECTED_SIZE" ]; then
    log "ERROR: size mismatch for $SRC got=$ACTUAL_SIZE expected=$EXPECTED_SIZE"
    exit 1
fi

if ! cp "$SRC" "$RAM_IMG"; then
    log "ERROR: failed copying $SRC to $RAM_IMG"
    exit 1
fi
sync

RAM_SIZE=$(posix_size "$RAM_IMG")
if [ "$RAM_SIZE" != "$EXPECTED_SIZE" ]; then
    log "ERROR: RAM copy size mismatch got=$RAM_SIZE expected=$EXPECTED_SIZE"
    rm -f "$RAM_IMG"
    exit 1
fi

if [ ! -x /usr/sbin/flashcp ]; then
    log "ERROR: /usr/sbin/flashcp not executable"
    rm -f "$RAM_IMG"
    exit 1
fi

if [ ! -e /dev/mtd4 ]; then
    log "ERROR: /dev/mtd4 does not exist"
    rm -f "$RAM_IMG"
    exit 1
fi

log "flashing $RAM_IMG to /dev/mtd4"
/usr/sbin/flashcp "$RAM_IMG" /dev/mtd4 >> "$LOG" 2>&1
FLASHCP_RC=$?
if [ "$FLASHCP_RC" -ne 0 ]; then
    log "ERROR: flashcp failed rc=$FLASHCP_RC"
    rm -f "$RAM_IMG"
    exit "$FLASHCP_RC"
fi

echo "restored_at=$(date -u '+%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || date) backup=$BACKUP_ID" > /mnt/s0/mf_repair/restored_at
rm -f "$RAM_IMG"
log "mf_repair complete; rebooting"
sync && /sbin/reboot
"#
    )
}

fn sanitize_part_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn part_filename(part: &MtdPart) -> String {
    format!("mtd{}_{}.bin", part.index, sanitize_part_name(&part.name))
}

fn format_backup_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    let (year, month, day) = ntp::civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}Z")
}

fn unique_backup_id(backups_dir: &Path, base: &str) -> String {
    if !backups_dir.join(base).exists() && !backups_dir.join(format!("{base}.tmp")).exists() {
        return base.to_string();
    }
    for n in 1..10_000u32 {
        let candidate = format!("{base}-{n}");
        if !backups_dir.join(&candidate).exists()
            && !backups_dir.join(format!("{candidate}.tmp")).exists()
        {
            return candidate;
        }
    }
    format!("{base}-{}", std::process::id())
}

// --- Minimal 512-byte POSIX ustar writer & header validator ---

struct UstarWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> UstarWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    fn write_raw(&mut self, data: &[u8]) -> Result<(), String> {
        self.inner
            .write_all(data)
            .map_err(|e| format!("tar write failed: {e}"))?;
        self.hasher.update(data);
        self.bytes_written = self
            .bytes_written
            .checked_add(data.len() as u64)
            .ok_or_else(|| "tar byte count overflow".to_string())?;
        Ok(())
    }

    fn write_padding(&mut self, data_len: u64) -> Result<(), String> {
        let rem = (data_len % 512) as usize;
        if rem != 0 {
            let zeros = [0u8; 512];
            self.write_raw(&zeros[..512 - rem])?;
        }
        Ok(())
    }

    fn write_header(
        &mut self,
        archive_path: &str,
        mode: u32,
        size: u64,
        mtime: u64,
        typeflag: u8,
    ) -> Result<(), String> {
        let rel = archive_path.trim_start_matches('/');
        if rel.is_empty() {
            return Err("tar entry path must not be empty".to_string());
        }
        let (prefix, name) = split_ustar_path(rel)?;

        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut hdr[100..108], (mode & 0o7777) as u64)?;
        write_octal(&mut hdr[108..116], 0)?; // uid
        write_octal(&mut hdr[116..124], 0)?; // gid
        write_octal(&mut hdr[124..136], size)?;
        write_octal(&mut hdr[136..148], mtime)?;
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        hdr[265..269].copy_from_slice(b"root");
        hdr[297..301].copy_from_slice(b"root");
        write_octal(&mut hdr[329..337], 0)?; // devmajor
        write_octal(&mut hdr[337..345], 0)?; // devminor
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        }

        let checksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let chksum_str = format!("{checksum:06o}\0 ");
        hdr[148..156].copy_from_slice(chksum_str.as_bytes());

        self.write_raw(&hdr)
    }

    fn append_file(
        &mut self,
        archive_path: &str,
        src_path: &Path,
        mode: u32,
    ) -> Result<(), String> {
        let meta = fs::metadata(src_path)
            .map_err(|e| format!("stat {} for tar: {e}", src_path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", src_path.display()));
        }
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        self.write_header(archive_path, mode, size, mtime, b'0')?;

        let mut file = File::open(src_path)
            .map_err(|e| format!("open {} for tar: {e}", src_path.display()))?;
        let mut buf = [0u8; COPY_BUF_SIZE];
        let mut copied = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("read {} for tar: {e}", src_path.display()))?;
            if n == 0 {
                break;
            }
            self.write_raw(&buf[..n])?;
            copied = copied
                .checked_add(n as u64)
                .ok_or_else(|| "tar file copy overflow".to_string())?;
        }
        if copied != size {
            return Err(format!(
                "file size changed while archiving {}: expected {size}, read {copied}",
                src_path.display()
            ));
        }

        self.write_padding(size)
    }

    fn append_dir_recursive(&mut self, archive_prefix: &str, src_dir: &Path) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(src_dir)
            .map_err(|e| format!("read_dir {} for tar: {e}", src_dir.display()))?
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| format!("iterate {} for tar: {e}", src_dir.display()))?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let path = entry.path();
            let file_name = entry.file_name();
            let name_str = file_name.to_string_lossy();
            let arch_name = format!("{archive_prefix}/{name_str}");
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("lstat {} for tar: {e}", path.display()))?;
            if meta.is_dir() {
                self.write_header(&format!("{arch_name}/"), 0o755, 0, 0, b'5')?;
                self.append_dir_recursive(&arch_name, &path)?;
            } else if meta.is_file() {
                let mode = meta.permissions().mode() & 0o777;
                self.append_file(&arch_name, &path, mode)?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(W, u64, String), String> {
        let end_blocks = [0u8; 1024];
        self.write_raw(&end_blocks)?;
        let sha = to_hex(&self.hasher.finalize());
        Ok((self.inner, self.bytes_written, sha))
    }
}

fn split_ustar_path(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    for (idx, b) in path.bytes().enumerate().rev() {
        if b == b'/' {
            let prefix = &path[..idx];
            let name = &path[idx + 1..];
            if !name.is_empty() && name.len() <= 100 && prefix.len() <= 155 {
                return Ok((prefix, name));
            }
        }
    }
    Err(format!("path too long for POSIX ustar header: {path}"))
}

fn write_octal(field: &mut [u8], value: u64) -> Result<(), String> {
    let digits = field.len().saturating_sub(1);
    let formatted = format!("{value:0digits$o}");
    if formatted.len() > digits {
        return Err(format!(
            "value {value} overflows {digits}-digit ustar octal field"
        ));
    }
    field[..digits].copy_from_slice(formatted.as_bytes());
    field[digits] = 0;
    Ok(())
}

fn read_cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    let raw = read_cstr(field);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8)
        .map_err(|e| format!("invalid ustar octal field '{trimmed}': {e}"))
}

fn verify_tar_entries(tar_path: &Path, required: &[&str]) -> Result<Vec<(String, u32)>, String> {
    let mut file = File::open(tar_path)
        .map_err(|e| format!("open {} for tar verify: {e}", tar_path.display()))?;
    let mut hdr = [0u8; 512];
    let mut entries = Vec::new();
    let mut skip_buf = [0u8; COPY_BUF_SIZE];

    loop {
        let mut got = 0usize;
        while got < 512 {
            let n = file
                .read(&mut hdr[got..])
                .map_err(|e| format!("read {} header: {e}", tar_path.display()))?;
            if n == 0 {
                if got == 0 {
                    return Err(format!(
                        "unexpected EOF in tar {} (missing end-of-archive blocks)",
                        tar_path.display()
                    ));
                }
                return Err(format!("truncated tar header in {}", tar_path.display()));
            }
            got += n;
        }

        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        let stored_sum = parse_octal(&hdr[148..156])?;
        let computed_sum: u64 = hdr
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    b' ' as u64
                } else {
                    b as u64
                }
            })
            .sum();
        if stored_sum != computed_sum {
            return Err(format!(
                "tar header checksum mismatch in {} (stored {stored_sum:#o}, computed {computed_sum:#o})",
                tar_path.display()
            ));
        }

        let name = read_cstr(&hdr[..100]);
        let prefix = read_cstr(&hdr[345..500]);
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let mode = parse_octal(&hdr[100..108])? as u32;
        let size = parse_octal(&hdr[124..136])?;
        entries.push((full_name, mode));

        let padded = size.div_ceil(512).saturating_mul(512);
        let mut rem = padded;
        while rem > 0 {
            let want = (rem as usize).min(skip_buf.len());
            let n = file
                .read(&mut skip_buf[..want])
                .map_err(|e| format!("skip tar payload in {}: {e}", tar_path.display()))?;
            if n == 0 {
                return Err(format!("truncated tar payload in {}", tar_path.display()));
            }
            rem -= n as u64;
        }
    }

    for req in required {
        if !entries.iter().any(|(name, _)| name == req) {
            return Err(format!(
                "required entry '{req}' missing from {}",
                tar_path.display()
            ));
        }
    }

    Ok(entries)
}

fn verify_squashfs_magic(path: &Path) -> Result<(), String> {
    let mut f = File::open(path)
        .map_err(|e| format!("open {} for SquashFS magic check: {e}", path.display()))?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)
        .map_err(|e| format!("read SquashFS magic from {}: {e}", path.display()))?;
    if magic != SQUASHFS_MAGIC_BYTES {
        return Err(format!(
            "invalid SquashFS magic in {}: {:02x?} (expected 'hsqs')",
            path.display(),
            magic
        ));
    }
    Ok(())
}

fn dump_partition(
    mtd_dir: &Path,
    part: &MtdPart,
    dst_path: &Path,
) -> Result<(u64, String), String> {
    let ro_path = mtd_dir.join(format!("mtd{}ro", part.index));
    let rw_path = mtd_dir.join(format!("mtd{}", part.index));
    let src_path = if ro_path.exists() { ro_path } else { rw_path };

    let mut src = File::open(&src_path).map_err(|e| {
        format!(
            "failed to open MTD device {} for {}: {e}",
            src_path.display(),
            part.name
        )
    })?;
    let mut dst = File::create(dst_path)
        .map_err(|e| format!("failed to create backup file {}: {e}", dst_path.display()))?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; COPY_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("read {} failed: {e}", src_path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])
            .map_err(|e| format!("write {} failed: {e}", dst_path.display()))?;
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| "MTD copy byte count overflow".to_string())?;
    }
    dst.sync_all()
        .map_err(|e| format!("fsync {} failed: {e}", dst_path.display()))?;

    if total != part.size {
        return Err(format!(
            "MTD size mismatch for mtd{} ({}): read {total} bytes, expected {} bytes",
            part.index, part.name, part.size
        ));
    }

    Ok((total, to_hex(&hasher.finalize())))
}

fn write_ext_etc_tar(paths: &UpdatePaths, tar_path: &Path) -> Result<(u64, String), String> {
    let file = File::create(tar_path)
        .map_err(|e| format!("failed to create {}: {e}", tar_path.display()))?;
    let mut writer = UstarWriter::new(file);

    let required_files: [(&str, &Path, u32); 7] = [
        ("ext/etc/dropbear", &paths.dropbear, 0o755),
        ("ext/etc/dropbear_ecdsa_host_key", &paths.host_key, 0o600),
        ("ext/etc/authorized_keys", &paths.authorized_keys, 0o600),
        ("ext/etc/boot.sh", &paths.boot_sh, 0o755),
        ("ext/etc/wifi_watchdog.sh", &paths.watchdog_sh, 0o755),
        (
            "ext/etc/libre-nibbles/config.toml",
            &paths.config_toml,
            0o600,
        ),
        ("ext/etc/libre-nibbles/state.json", &paths.state_json, 0o600),
    ];
    for (arch_name, src, mode) in required_files {
        writer.append_file(arch_name, src, mode)?;
    }

    if paths.update_state.is_file() {
        writer.append_file(
            "ext/etc/libre-nibbles/update_state.json",
            &paths.update_state,
            0o600,
        )?;
    }
    if paths.quarantine_file.is_file() {
        writer.append_file(
            "ext/etc/libre-nibbles/sd_quarantine.txt",
            &paths.quarantine_file,
            0o600,
        )?;
    }

    if let Some(etc_dir) = paths.dropbear.parent() {
        let wpa = etc_dir.join("wpa_supplicant.conf");
        if wpa.is_file() {
            writer.append_file("ext/etc/wpa_supplicant.conf", &wpa, 0o600)?;
        }
        if let Some(ext_root) = etc_dir.parent() {
            let total_debug = ext_root.join("TotalDebug");
            if total_debug.is_file() {
                let mode = fs::metadata(&total_debug)
                    .map(|m| m.permissions().mode() & 0o777)
                    .unwrap_or(0o600);
                writer.append_file("ext/TotalDebug", &total_debug, mode)?;
            } else if total_debug.is_dir() {
                writer.append_dir_recursive("ext/TotalDebug", &total_debug)?;
            }

            let serial_cfg = ext_root.join("config").join("serial_com_cfg.json");
            if serial_cfg.is_file() {
                writer.append_file("ext/config/serial_com_cfg.json", &serial_cfg, 0o600)?;
            }
        }
    }

    let (file, total_bytes, sha256) = writer.finish()?;
    file.sync_all()
        .map_err(|e| format!("fsync {} failed: {e}", tar_path.display()))?;
    Ok((total_bytes, sha256))
}

fn write_file_synced(path: &Path, data: &[u8]) -> Result<String, String> {
    let mut file =
        File::create(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    file.write_all(data)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("failed to fsync {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(data);
    Ok(to_hex(&hasher.finalize()))
}

fn load_verified_backup_manifest(dir: &Path) -> Option<BackupManifest> {
    let manifest_path = dir.join("manifest.json");
    let sums_path = dir.join("SHA256SUMS");
    let raw_manifest = fs::read_to_string(&manifest_path).ok()?;
    let manifest: BackupManifest = serde_json::from_str(&raw_manifest).ok()?;
    if !manifest.verified || manifest.files.is_empty() {
        return None;
    }
    let sums_raw = fs::read_to_string(&sums_path).ok()?;
    if sums_raw.trim().is_empty() {
        return None;
    }
    for entry in &manifest.files {
        let p = dir.join(&entry.file);
        let meta = fs::metadata(&p).ok()?;
        if !meta.is_file() || meta.len() != entry.size_bytes {
            return None;
        }
        let expected_line = format!("{}  {}", entry.sha256, entry.file);
        if !sums_raw.lines().any(|line| line == expected_line) {
            return None;
        }
    }
    Some(manifest)
}

fn prune_old_backups(backups_dir: &Path, protect_id: &str) {
    let Ok(read_dir) = fs::read_dir(backups_dir) else {
        return;
    };
    let mut verified: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            continue;
        }
        if let Some(manifest) = load_verified_backup_manifest(&path) {
            verified.push((manifest.created_at_unix, manifest.id, path));
        }
    }
    verified.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    if verified.len() > KEEP_NEWEST_BACKUPS {
        let newest_start = verified.len() - KEEP_NEWEST_BACKUPS;
        for (_, id, dir) in &verified[1..newest_start] {
            if id == protect_id {
                continue;
            }
            let _ = fs::remove_dir_all(dir);
        }
        sync_parent_dir(backups_dir);
    }
}

/// Creates a verified full-flash SD backup (`mtd0..mtd5`, `ext_etc.tar`, `manifest.json`,
/// `SHA256SUMS`), writes `/mnt/s0/mf_repair/repair.sh.disabled`, and prunes old backups
/// keeping the newest 3 plus the oldest baseline backup.
#[allow(dead_code)] // Called by /api/v1/update/backup in upcoming task.
pub fn create_backup(
    paths: &UpdatePaths,
    version: &str,
    build_sha: &str,
    binary_source: &str,
    mac: &str,
    device_name: &str,
) -> Result<BackupSummary, String> {
    create_backup_with_mtd_dir(
        paths,
        Path::new("/dev"),
        version,
        build_sha,
        binary_source,
        mac,
        device_name,
    )
}

pub(crate) fn create_backup_with_mtd_dir(
    paths: &UpdatePaths,
    mtd_dir: &Path,
    version: &str,
    build_sha: &str,
    binary_source: &str,
    mac: &str,
    device_name: &str,
) -> Result<BackupSummary, String> {
    let sd_status = classify_sd(paths, TIER1_MIN_FREE_BYTES);
    if sd_status.health != SdHealth::Healthy {
        return Err(format!(
            "SD card not ready for backup: {}",
            sd_status.message
        ));
    }

    let root_report = check_root_integrity(paths);
    if !root_report.ok {
        let failing: Vec<&str> = root_report
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.name)
            .collect();
        return Err(format!(
            "root integrity check failed ({}): refusing backup",
            failing.join(", ")
        ));
    }

    let proc_mtd_raw = fs::read_to_string(&paths.proc_mtd)
        .map_err(|e| format!("failed to read {}: {e}", paths.proc_mtd.display()))?;
    let partitions = parse_proc_mtd(&proc_mtd_raw);
    if partitions.is_empty() {
        return Err(format!(
            "no MTD partitions parsed from {}",
            paths.proc_mtd.display()
        ));
    }
    if !partitions.iter().any(|p| p.index == 4) {
        return Err("missing mtd4 (CUSFM) entry in /proc/mtd".to_string());
    }

    fs::create_dir_all(&paths.sd_backups_dir).map_err(|e| {
        format!(
            "failed to create backups dir {}: {e}",
            paths.sd_backups_dir.display()
        )
    })?;

    let created_at_unix = ntp::now_unix_secs();
    let base_id = format_backup_timestamp(created_at_unix);
    let backup_id = unique_backup_id(&paths.sd_backups_dir, &base_id);
    let tmp_dir = paths.sd_backups_dir.join(format!("{backup_id}.tmp"));
    let final_dir = paths.sd_backups_dir.join(&backup_id);

    fs::create_dir_all(&tmp_dir).map_err(|e| {
        format!(
            "failed to create temp backup dir {}: {e}",
            tmp_dir.display()
        )
    })?;

    let result = (|| -> Result<BackupSummary, String> {
        let mut files: Vec<BackupFileEntry> = Vec::new();
        let mut total_bytes = 0u64;
        let mut mtd4_sha256 = String::new();
        let mut mtd4_size_bytes = 0u64;

        for part in &partitions {
            let fname = part_filename(part);
            let dst = tmp_dir.join(&fname);
            let (sz, sha) = dump_partition(mtd_dir, part, &dst)?;
            if part.index == 4 {
                mtd4_sha256 = sha.clone();
                mtd4_size_bytes = sz;
            }
            total_bytes = total_bytes
                .checked_add(sz)
                .ok_or_else(|| "backup total size overflow".to_string())?;
            files.push(BackupFileEntry {
                file: fname,
                size_bytes: sz,
                sha256: sha,
            });
        }

        let tar_name = "ext_etc.tar".to_string();
        let tar_path = tmp_dir.join(&tar_name);
        let (tar_size, tar_sha) = write_ext_etc_tar(paths, &tar_path)?;
        total_bytes = total_bytes
            .checked_add(tar_size)
            .ok_or_else(|| "backup total size overflow".to_string())?;
        files.push(BackupFileEntry {
            file: tar_name,
            size_bytes: tar_size,
            sha256: tar_sha,
        });

        let manifest = BackupManifest {
            id: backup_id.clone(),
            created_at_unix,
            version: version.to_string(),
            build_sha: build_sha.to_string(),
            binary_source: binary_source.to_string(),
            mac: mac.to_string(),
            device_name: device_name.to_string(),
            partitions: partitions.clone(),
            mtd4_sha256: mtd4_sha256.clone(),
            mtd4_size_bytes,
            total_bytes,
            verified: true,
            root_integrity_ok: root_report.ok,
            files: files.clone(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| format!("failed to serialize manifest.json: {e}"))?;
        let manifest_path = tmp_dir.join("manifest.json");
        let manifest_sha = write_file_synced(&manifest_path, &manifest_bytes)?;

        let mut sums = String::new();
        for entry in &files {
            sums.push_str(&format!("{}  {}\n", entry.sha256, entry.file));
        }
        sums.push_str(&format!("{manifest_sha}  manifest.json\n"));
        let sums_path = tmp_dir.join("SHA256SUMS");
        write_file_synced(&sums_path, sums.as_bytes())?;

        // Read-back verification from SD.
        for part in &partitions {
            let fname = part_filename(part);
            let p = tmp_dir.join(&fname);
            let meta = fs::metadata(&p)
                .map_err(|e| format!("read-back stat {} failed: {e}", p.display()))?;
            if meta.len() != part.size {
                return Err(format!(
                    "read-back size mismatch for {fname}: got {}, expected {}",
                    meta.len(),
                    part.size
                ));
            }
            let entry = files
                .iter()
                .find(|f| f.file == fname)
                .ok_or_else(|| format!("missing manifest entry for {fname}"))?;
            verify_file_sha256(&p, &entry.sha256)?;
            if part.index == 3 || part.index == 4 {
                verify_squashfs_magic(&p)?;
            }
        }

        let tar_entry = files
            .iter()
            .find(|f| f.file == "ext_etc.tar")
            .ok_or_else(|| "missing manifest entry for ext_etc.tar".to_string())?;
        verify_file_sha256(&tar_path, &tar_entry.sha256)?;
        verify_tar_entries(&tar_path, REQUIRED_EXT_TAR_ENTRIES)?;

        verify_file_sha256(&manifest_path, &manifest_sha)?;

        sync_parent_dir(&tmp_dir);

        fs::rename(&tmp_dir, &final_dir).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {e}",
                tmp_dir.display(),
                final_dir.display()
            )
        })?;
        sync_parent_dir(&paths.sd_backups_dir);

        // Write inert self-disarming recovery script.
        fs::create_dir_all(&paths.sd_repair_dir).map_err(|e| {
            format!(
                "failed to create repair dir {}: {e}",
                paths.sd_repair_dir.display()
            )
        })?;
        let repair_path = paths.sd_repair_dir.join(REPAIR_SCRIPT_DISABLED);
        let repair_script = render_repair_script(&backup_id, &mtd4_sha256, mtd4_size_bytes);
        write_bytes_atomic(&repair_path, repair_script.as_bytes())?;
        let _ = fs::set_permissions(&repair_path, fs::Permissions::from_mode(0o755));
        sync_parent_dir(&paths.sd_repair_dir);

        prune_old_backups(&paths.sd_backups_dir, &backup_id);

        Ok(BackupSummary {
            id: backup_id,
            created_at_unix,
            dir: final_dir.display().to_string(),
            mtd4_sha256,
            total_bytes,
            verified: true,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    result
}

/// Returns the newest verified backup under `paths.sd_backups_dir`, if any.
#[allow(dead_code)] // Called by /api/v1/update/status, download, and promote in upcoming tasks.
pub fn find_latest_verified_backup(paths: &UpdatePaths) -> Option<BackupSummary> {
    let read_dir = fs::read_dir(&paths.sd_backups_dir).ok()?;
    let mut best: Option<(u64, String, PathBuf, BackupManifest)> = None;

    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            continue;
        }
        let Some(manifest) = load_verified_backup_manifest(&path) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((ts, id, _, _)) => {
                (manifest.created_at_unix, manifest.id.as_str()) > (*ts, id.as_str())
            }
        };
        if replace {
            best = Some((
                manifest.created_at_unix,
                manifest.id.clone(),
                path,
                manifest,
            ));
        }
    }

    best.map(|(_, _, path, manifest)| BackupSummary {
        id: manifest.id,
        created_at_unix: manifest.created_at_unix,
        dir: path.display().to_string(),
        mtd4_sha256: manifest.mtd4_sha256,
        total_bytes: manifest.total_bytes,
        verified: true,
    })
}

/// Serializes a backup directory into an uncompressed POSIX ustar archive.
#[allow(dead_code)] // Called by /api/v1/update/backup/download in upcoming task.
pub fn stream_backup_tar(backup_dir: &Path) -> Result<Vec<u8>, String> {
    if !backup_dir.is_dir() {
        return Err(format!(
            "backup directory does not exist: {}",
            backup_dir.display()
        ));
    }
    let root_name = backup_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("pf11-backup");

    let mut entries: Vec<_> = fs::read_dir(backup_dir)
        .map_err(|e| format!("read_dir {} failed: {e}", backup_dir.display()))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| format!("iterate {} failed: {e}", backup_dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    let mut out = Vec::new();
    let mut writer = UstarWriter::new(&mut out);
    for entry in entries {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let mode = fs::metadata(&path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o644);
        writer.append_file(&format!("{root_name}/{name}"), &path, mode)?;
    }
    let (_, _, _) = writer.finish()?;
    Ok(out)
}

/// Arms `/mnt/s0/mf_repair/repair.sh` by renaming `repair.sh.disabled` -> `repair.sh`.
#[allow(dead_code)] // Called by Tier 2 promote in upcoming task.
pub fn arm_repair_script(paths: &UpdatePaths) -> Result<(), String> {
    let disabled = paths.sd_repair_dir.join(REPAIR_SCRIPT_DISABLED);
    let armed = paths.sd_repair_dir.join(REPAIR_SCRIPT_ARMED);
    let meta = fs::metadata(&disabled)
        .map_err(|e| format!("missing recovery script {}: {e}", disabled.display()))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(format!("invalid recovery script {}", disabled.display()));
    }
    let _ = fs::set_permissions(&disabled, fs::Permissions::from_mode(0o755));
    fs::rename(&disabled, &armed).map_err(|e| {
        format!(
            "failed to arm recovery script {} -> {}: {e}",
            disabled.display(),
            armed.display()
        )
    })?;
    sync_parent_dir(&paths.sd_repair_dir);
    Ok(())
}

/// Disarms `/mnt/s0/mf_repair/repair.sh` by renaming `repair.sh` -> `repair.sh.disabled`.
#[allow(dead_code)] // Called by post-flash verification and abort paths in upcoming task.
pub fn disarm_repair_script(paths: &UpdatePaths) -> Result<(), String> {
    let disabled = paths.sd_repair_dir.join(REPAIR_SCRIPT_DISABLED);
    let armed = paths.sd_repair_dir.join(REPAIR_SCRIPT_ARMED);
    if armed.exists() {
        fs::rename(&armed, &disabled).map_err(|e| {
            format!(
                "failed to disarm recovery script {} -> {}: {e}",
                armed.display(),
                disabled.display()
            )
        })?;
        sync_parent_dir(&paths.sd_repair_dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PF11_PROC_MTD: &str = "\
dev:    size   erasesize  name
mtd0: 0003f000 00010000 \"BOOT\"
mtd1: 00011000 00010000 \"ENV\"
mtd2: 00240000 00010000 \"KERNEL\"
mtd3: 00140000 00010000 \"ROOTFS\"
mtd4: 00b90000 00010000 \"CUSFM\"
mtd5: 000a0000 00010000 \"DATA\"
";

    const FAKE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "libre_nibbles_backup_{label}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(path: &Path, contents: &[u8], mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn make_fixture(root: &Path) -> (UpdatePaths, PathBuf) {
        let ext_dir = root.join("ext/etc/libre-nibbles");
        let sd_root = root.join("mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
        let mtd_dir = root.join("dev");
        fs::create_dir_all(&sd_root).unwrap();
        fs::create_dir_all(&mtd_dir).unwrap();

        let paths = UpdatePaths {
            update_state: ext_dir.join("update_state.json"),
            quarantine_file: ext_dir.join("sd_quarantine.txt"),
            last_flash_log: ext_dir.join("last_flash.log"),
            config_toml: ext_dir.join("config.toml"),
            state_json: ext_dir.join("state.json"),
            ext_dir,
            sd_active_bin: sd_root.join("libre-nibbles"),
            sd_active_sha: sd_root.join("libre-nibbles.sha256"),
            sd_staging: sd_update_dir.join("staging"),
            sd_prev_dir: sd_update_dir.join("prev"),
            sd_tools_dir: sd_update_dir.join("tools"),
            sd_pending: sd_update_dir.join("pending"),
            sd_last_flash_json: sd_update_dir.join("last_flash.json"),
            sd_backups_dir: sd_root.join("pf11-backups"),
            sd_repair_dir: sd_root.join("mf_repair"),
            sd_update_dir,
            sd_root,
            flash_bin: root.join("fm/usr/bin/libre-nibbles"),
            rcs_path: root.join("etc/init.d/rcS"),
            dropbear: root.join("ext/etc/dropbear"),
            host_key: root.join("ext/etc/dropbear_ecdsa_host_key"),
            authorized_keys: root.join("ext/etc/authorized_keys"),
            boot_sh: root.join("ext/etc/boot.sh"),
            watchdog_sh: root.join("ext/etc/wifi_watchdog.sh"),
            proc_mounts: root.join("proc/mounts"),
            proc_mtd: root.join("proc/mtd"),
            mmc_devs: vec![mtd_dir.join("mmcblk0p1"), mtd_dir.join("mmcblk0")],
        };

        write_file(
            &paths.proc_mounts,
            b"/dev/mmcblk0p1 /mnt/s0 vfat rw,sync 0 0\n",
            0o644,
        );
        write_file(&paths.rcs_path, b"#!/bin/sh\n/ext/etc/boot.sh &\n", 0o755);
        write_file(&paths.dropbear, b"\x7fELFdropbear", 0o755);
        write_file(&paths.host_key, b"ecdsa-host-key", 0o600);
        write_file(&paths.authorized_keys, b"ssh-ed25519 AAAA test\n", 0o600);
        write_file(&paths.boot_sh, b"#!/bin/sh\necho boot\n", 0o755);
        write_file(&paths.watchdog_sh, b"#!/bin/sh\necho watchdog\n", 0o755);
        write_file(&paths.config_toml, b"device_name = \"Test PF11\"\n", 0o600);
        write_file(&paths.state_json, b"{}\n", 0o600);
        write_file(&paths.flash_bin, b"\x7fELFflash", 0o755);
        write_file(
            &root.join("ext/etc/wpa_supplicant.conf"),
            b"network={}\n",
            0o600,
        );
        write_file(
            &root.join("ext/config/serial_com_cfg.json"),
            b"{\"baud\":115200}\n",
            0o600,
        );

        let fake_mtd = "\
dev:    size   erasesize  name
mtd0: 00000100 00000010 \"BOOT\"
mtd1: 00000080 00000010 \"ENV\"
mtd2: 00000200 00000010 \"KERNEL\"
mtd3: 00000200 00000010 \"ROOTFS\"
mtd4: 00000400 00000010 \"CUSFM\"
mtd5: 00000100 00000010 \"DATA\"
";
        write_file(&paths.proc_mtd, fake_mtd.as_bytes(), 0o644);

        let sizes = [
            (0u8, 0x100usize, false, true),
            (1u8, 0x080usize, false, false),
            (2u8, 0x200usize, false, true),
            (3u8, 0x200usize, true, true),
            (4u8, 0x400usize, true, false), // verify fallback to /dev/mtd4
            (5u8, 0x100usize, false, true),
        ];
        for (idx, len, squashfs, use_ro) in sizes {
            let mut data = vec![0xA0u8.wrapping_add(idx); len];
            if squashfs {
                data[0..4].copy_from_slice(&SQUASHFS_MAGIC_BYTES);
            }
            let dev_name = if use_ro {
                format!("mtd{idx}ro")
            } else {
                format!("mtd{idx}")
            };
            write_file(&mtd_dir.join(dev_name), &data, 0o644);
        }

        (paths, mtd_dir)
    }

    #[test]
    fn parse_proc_mtd_matches_exact_pf11_layout() {
        let parts = parse_proc_mtd(PF11_PROC_MTD);
        assert_eq!(
            parts,
            vec![
                MtdPart {
                    index: 0,
                    name: "BOOT".to_string(),
                    size: 0x03F000
                },
                MtdPart {
                    index: 1,
                    name: "ENV".to_string(),
                    size: 0x011000
                },
                MtdPart {
                    index: 2,
                    name: "KERNEL".to_string(),
                    size: 0x240000
                },
                MtdPart {
                    index: 3,
                    name: "ROOTFS".to_string(),
                    size: 0x140000
                },
                MtdPart {
                    index: 4,
                    name: "CUSFM".to_string(),
                    size: 0xB90000
                },
                MtdPart {
                    index: 5,
                    name: "DATA".to_string(),
                    size: 0x0A0000
                },
            ]
        );
    }

    #[test]
    fn render_repair_script_is_self_disarming_and_targets_mtd4_only() {
        let script = render_repair_script("2026-12-30T06-00-00Z", FAKE_SHA, 12_124_160);
        let mut lines = script.lines();
        assert_eq!(lines.next(), Some("#!/bin/sh"));
        assert!(
            lines
                .next()
                .unwrap_or("")
                .starts_with(r#"mv "$0" "$0.done""#),
            "first command must self-disarm: {script}"
        );
        assert!(script.contains("/mnt/s0/mf_repair/repair.log"));
        assert!(script.contains("/tmp/mtd4_restore.bin"));
        assert!(script.contains(r#"/usr/sbin/flashcp "$RAM_IMG" /dev/mtd4"#));
        assert!(script.contains("sync && /sbin/reboot"));
        assert!(script.contains("12124160"));
        assert!(script.contains(FAKE_SHA));

        for forbidden in ["mtd0", "mtd1", "mtd2", "mtd3", "mtd5", "/ext"] {
            assert!(
                !script.contains(forbidden),
                "repair script must never reference {forbidden}:\n{script}"
            );
        }

        let dir = TempDir::new("repair_sh_syntax");
        let sh_path = dir.path.join("repair.sh");
        fs::write(&sh_path, &script).unwrap();
        let status = Command::new("sh")
            .args(["-n"])
            .arg(&sh_path)
            .status()
            .expect("sh -n should execute");
        assert!(status.success(), "repair script failed sh -n");
    }

    #[test]
    fn create_backup_verifies_dumps_tar_manifest_sums_and_repair_script() {
        let dir = TempDir::new("create");
        let (paths, mtd_dir) = make_fixture(&dir.path);

        let summary = create_backup_with_mtd_dir(
            &paths,
            &mtd_dir,
            "0.1.0",
            "deadbeef",
            "flash",
            "aa:bb:cc:dd:ee:ff",
            "Test PF11",
        )
        .expect("backup should succeed");

        assert!(summary.verified);
        let bdir = PathBuf::from(&summary.dir);
        assert!(bdir.is_dir());
        assert!(!bdir.display().to_string().ends_with(".tmp"));

        // Verify SHA256SUMS entries match actual files on disk.
        let sums = fs::read_to_string(bdir.join("SHA256SUMS")).unwrap();
        let mut seen = Vec::new();
        for line in sums.lines() {
            let (hash, fname) = line.split_once("  ").unwrap();
            verify_file_sha256(&bdir.join(fname), hash).unwrap();
            seen.push(fname.to_string());
        }
        for expected in [
            "mtd0_BOOT.bin",
            "mtd1_ENV.bin",
            "mtd2_KERNEL.bin",
            "mtd3_ROOTFS.bin",
            "mtd4_CUSFM.bin",
            "mtd5_DATA.bin",
            "ext_etc.tar",
            "manifest.json",
        ] {
            assert!(
                seen.iter().any(|s| s == expected),
                "SHA256SUMS missing {expected}"
            );
        }

        // Verify manifest contents.
        let manifest: BackupManifest =
            serde_json::from_str(&fs::read_to_string(bdir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.id, summary.id);
        assert_eq!(manifest.mtd4_sha256, summary.mtd4_sha256);
        assert_eq!(manifest.mtd4_size_bytes, 0x400);
        assert_eq!(manifest.version, "0.1.0");
        assert_eq!(manifest.mac, "aa:bb:cc:dd:ee:ff");
        assert!(manifest.verified);
        assert!(manifest.root_integrity_ok);

        // Verify ext_etc.tar entries and exact file modes.
        let tar_entries =
            verify_tar_entries(&bdir.join("ext_etc.tar"), REQUIRED_EXT_TAR_ENTRIES).unwrap();
        let mode_of = |target: &str| {
            tar_entries
                .iter()
                .find(|(n, _)| n == target)
                .map(|(_, m)| *m)
        };
        assert_eq!(mode_of("ext/etc/dropbear"), Some(0o755));
        assert_eq!(mode_of("ext/etc/boot.sh"), Some(0o755));
        assert_eq!(mode_of("ext/etc/wifi_watchdog.sh"), Some(0o755));
        assert_eq!(mode_of("ext/etc/dropbear_ecdsa_host_key"), Some(0o600));
        assert_eq!(mode_of("ext/etc/authorized_keys"), Some(0o600));
        assert_eq!(mode_of("ext/etc/libre-nibbles/config.toml"), Some(0o600));
        assert_eq!(mode_of("ext/etc/libre-nibbles/state.json"), Some(0o600));
        assert_eq!(mode_of("ext/etc/wpa_supplicant.conf"), Some(0o600));
        assert_eq!(mode_of("ext/config/serial_com_cfg.json"), Some(0o600));

        // Verify repair.sh.disabled exists and arm/disarm work.
        let disabled = paths.sd_repair_dir.join("repair.sh.disabled");
        let armed = paths.sd_repair_dir.join("repair.sh");
        let repair_text = fs::read_to_string(&disabled).unwrap();
        assert!(repair_text.contains(&summary.id));
        assert!(repair_text.contains(&summary.mtd4_sha256));
        assert!(repair_text.contains("1024"));

        arm_repair_script(&paths).unwrap();
        assert!(!disabled.exists());
        assert!(armed.exists());
        disarm_repair_script(&paths).unwrap();
        assert!(disabled.exists());
        assert!(!armed.exists());

        // find_latest_verified_backup matches.
        assert_eq!(find_latest_verified_backup(&paths), Some(summary.clone()));

        // stream_backup_tar produces a valid POSIX ustar containing the backup files.
        let tar_bytes = stream_backup_tar(&bdir).unwrap();
        let bundle_path = dir.path.join("bundle.tar");
        fs::write(&bundle_path, &tar_bytes).unwrap();
        let expected_bundle = [
            format!("{}/mtd0_BOOT.bin", summary.id),
            format!("{}/mtd4_CUSFM.bin", summary.id),
            format!("{}/ext_etc.tar", summary.id),
            format!("{}/manifest.json", summary.id),
            format!("{}/SHA256SUMS", summary.id),
        ];
        let req_refs: Vec<&str> = expected_bundle.iter().map(|s| s.as_str()).collect();
        verify_tar_entries(&bundle_path, &req_refs).unwrap();
    }

    #[test]
    fn create_backup_rejects_bad_squashfs_magic_and_cleans_tmp() {
        let dir = TempDir::new("bad_magic");
        let (paths, mtd_dir) = make_fixture(&dir.path);

        // Corrupt mtd4 magic bytes.
        let bad_mtd4 = vec![0xFFu8; 0x400];
        write_file(&mtd_dir.join("mtd4"), &bad_mtd4, 0o644);

        let err = create_backup_with_mtd_dir(
            &paths,
            &mtd_dir,
            "0.1.0",
            "deadbeef",
            "flash",
            "aa:bb:cc:dd:ee:ff",
            "Test PF11",
        )
        .unwrap_err();
        assert!(err.contains("SquashFS magic"), "unexpected err: {err}");

        if paths.sd_backups_dir.exists() {
            let entries: Vec<_> = fs::read_dir(&paths.sd_backups_dir)
                .unwrap()
                .flatten()
                .collect();
            assert!(entries.is_empty(), "leftover tmp backup dir: {entries:?}");
        }
    }

    #[test]
    fn prune_old_backups_keeps_oldest_baseline_and_newest_three() {
        let dir = TempDir::new("prune");
        let (paths, mtd_dir) = make_fixture(&dir.path);

        let mut ids = Vec::new();
        for i in 0..5 {
            let s = create_backup_with_mtd_dir(
                &paths,
                &mtd_dir,
                "0.1.0",
                &format!("sha{i}"),
                "flash",
                "aa:bb:cc:dd:ee:ff",
                "Test PF11",
            )
            .unwrap();
            // Rewrite created_at_unix strictly increasing so ordering is deterministic.
            let bdir = PathBuf::from(&s.dir);
            let mut m: BackupManifest =
                serde_json::from_str(&fs::read_to_string(bdir.join("manifest.json")).unwrap())
                    .unwrap();
            m.created_at_unix = 1_767_225_600 + (i as u64) * 60;
            let bytes = serde_json::to_vec_pretty(&m).unwrap();
            write_file(&bdir.join("manifest.json"), &bytes, 0o644);
            ids.push(s.id);
        }

        // Prune explicitly with deterministic timestamps.
        prune_old_backups(&paths.sd_backups_dir, ids.last().unwrap());

        let remaining: Vec<String> = fs::read_dir(&paths.sd_backups_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            remaining.contains(&ids[0]),
            "baseline {} must be preserved",
            ids[0]
        );
        assert!(
            !remaining.contains(&ids[1]),
            "old {} should be pruned",
            ids[1]
        );
        assert!(
            remaining.contains(&ids[2]),
            "recent {} must be kept",
            ids[2]
        );
        assert!(
            remaining.contains(&ids[3]),
            "recent {} must be kept",
            ids[3]
        );
        assert!(
            remaining.contains(&ids[4]),
            "recent {} must be kept",
            ids[4]
        );
    }
}
