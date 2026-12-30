use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::update::verify::{to_hex, Sha256};
use crate::update::UpdatePaths;

/// Default `/mnt/s0` mount point checked in `/proc/mounts`.
const SD_MOUNT_POINT: &str = "/mnt/s0";

/// Exact message required when the SD card is mounted or becomes read-only.
const READ_ONLY_MSG: &str =
    "SD card is mounted read-only (likely worn out); replace with a fresh FAT32 MBR card.";

/// Bounded timeout for `mount` invocations in `try_mount_sd`.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(5);
const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Minimum free space on `/mnt/s0` required for Tier 1 (daemon binary) updates.
#[allow(dead_code)] // Consumed by staging/api handlers in upcoming tasks.
pub const TIER1_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

/// Minimum free space on `/mnt/s0` required for Tier 2 (flash/backup) updates.
#[allow(dead_code)] // Consumed by backup/flash/api handlers in upcoming tasks.
pub const TIER2_MIN_FREE_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdHealth {
    Missing,
    Unmounted,
    ReadOnly,
    CorruptedOrIoError,
    InsufficientSpace,
    Healthy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdStatus {
    pub health: SdHealth,
    pub block_device: Option<String>,
    pub mount_point: String,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub message: String,
}

struct ProbeError {
    is_rofs: bool,
    message: String,
}

impl ProbeError {
    fn from_io(context: &str, path: &Path, err: io::Error) -> Self {
        Self {
            is_rofs: err.raw_os_error() == Some(libc::EROFS),
            message: format!("{context} {}: {err}", path.display()),
        }
    }
}

/// Parses a `/proc/mounts` snapshot for `mount_point`, returning `(device, is_readonly)`.
/// If multiple entries share the same mount point (overmount), the last entry wins.
pub fn parse_mount_entry(proc_mounts: &str, mount_point: &str) -> Option<(String, bool)> {
    let mut found = None;
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let Some(device) = fields.next() else {
            continue;
        };
        let Some(mnt) = fields.next() else {
            continue;
        };
        let Some(_fstype) = fields.next() else {
            continue;
        };
        let Some(options) = fields.next() else {
            continue;
        };
        if mnt == mount_point {
            let is_ro = options.split(',').any(|opt| opt == "ro");
            found = Some((device.to_string(), is_ro));
        }
    }
    found
}

#[allow(clippy::unnecessary_cast)]
fn statvfs_bytes(path: &Path) -> io::Result<(u64, u64)> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut vfs) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = if vfs.f_frsize > 0 {
        vfs.f_frsize as u64
    } else {
        vfs.f_bsize as u64
    };
    let free = (vfs.f_bavail as u64).saturating_mul(unit);
    let total = (vfs.f_blocks as u64).saturating_mul(unit);
    Ok((free, total))
}

fn probe_write_readback(path: &Path, data: &[u8]) -> Result<String, ProbeError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| ProbeError::from_io("create dir", parent, e))?;
    }

    let mut file =
        File::create(path).map_err(|e| ProbeError::from_io("create", path, e))?;
    file.write_all(data)
        .map_err(|e| ProbeError::from_io("write", path, e))?;
    file.sync_all()
        .map_err(|e| ProbeError::from_io("fsync", path, e))?;
    drop(file);

    let mut reader = File::open(path).map_err(|e| ProbeError::from_io("open readback", path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut offset = 0usize;

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| ProbeError::from_io("readback", path, e))?;
        if n == 0 {
            break;
        }
        let end = offset.checked_add(n).ok_or_else(|| ProbeError {
            is_rofs: false,
            message: format!("readback overflow for {}", path.display()),
        })?;
        if end > data.len() || buf[..n] != data[offset..end] {
            return Err(ProbeError {
                is_rofs: false,
                message: format!(
                    "read-back verification mismatch for {} at offset {offset}",
                    path.display()
                ),
            });
        }
        hasher.update(&buf[..n]);
        offset = end;
    }

    if offset != data.len() {
        return Err(ProbeError {
            is_rofs: false,
            message: format!(
                "read-back length mismatch for {}: expected {} bytes, got {offset}",
                path.display(),
                data.len()
            ),
        });
    }

    Ok(to_hex(&hasher.finalize()))
}

/// Writes `data` to `path`, calls `sync_all`, reads the file back byte-for-byte to verify it,
/// and returns its lowercase SHA-256 hex digest.
#[allow(dead_code)] // Consumed by backup/staging tasks in upcoming update commits.
pub fn write_fsync_readback_verify(path: &Path, data: &[u8]) -> Result<String, String> {
    probe_write_readback(path, data).map_err(|e| e.message)
}

/// Classifies microSD health without blocking indefinitely on network or interactive input.
pub fn classify_sd(paths: &UpdatePaths, min_free_bytes: u64) -> SdStatus {
    let mount_entry = fs::read_to_string(&paths.proc_mounts)
        .ok()
        .and_then(|raw| parse_mount_entry(&raw, SD_MOUNT_POINT));

    let Some((device, is_readonly)) = mount_entry else {
        let present_dev = paths
            .mmc_devs
            .iter()
            .find(|p| p.exists())
            .map(|p| p.display().to_string());
        return match present_dev {
            None => SdStatus {
                health: SdHealth::Missing,
                block_device: None,
                mount_point: SD_MOUNT_POINT.to_string(),
                free_bytes: None,
                total_bytes: None,
                message: "No microSD card detected.".to_string(),
            },
            Some(dev) => SdStatus {
                health: SdHealth::Unmounted,
                block_device: Some(dev.clone()),
                mount_point: SD_MOUNT_POINT.to_string(),
                free_bytes: None,
                total_bytes: None,
                message: format!("SD device {dev} is present but not mounted at {SD_MOUNT_POINT}."),
            },
        };
    };

    if is_readonly {
        return SdStatus {
            health: SdHealth::ReadOnly,
            block_device: Some(device),
            mount_point: SD_MOUNT_POINT.to_string(),
            free_bytes: None,
            total_bytes: None,
            message: READ_ONLY_MSG.to_string(),
        };
    }

    let (free_bytes, total_bytes) = match statvfs_bytes(&paths.sd_root) {
        Ok(sizes) => sizes,
        Err(e) => {
            let health = if e.raw_os_error() == Some(libc::EROFS) {
                SdHealth::ReadOnly
            } else {
                SdHealth::CorruptedOrIoError
            };
            let message = if health == SdHealth::ReadOnly {
                READ_ONLY_MSG.to_string()
            } else {
                format!("statvfs failed on {}: {e}", paths.sd_root.display())
            };
            return SdStatus {
                health,
                block_device: Some(device),
                mount_point: SD_MOUNT_POINT.to_string(),
                free_bytes: None,
                total_bytes: None,
                message,
            };
        }
    };

    if free_bytes < min_free_bytes {
        return SdStatus {
            health: SdHealth::InsufficientSpace,
            block_device: Some(device),
            mount_point: SD_MOUNT_POINT.to_string(),
            free_bytes: Some(free_bytes),
            total_bytes: Some(total_bytes),
            message: format!(
                "Insufficient free space on SD card: {free_bytes} bytes available, {min_free_bytes} bytes required."
            ),
        };
    }

    static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let probe_path = paths
        .sd_staging
        .join(format!(".probe_{}_{seq}", std::process::id()));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe_payload = format!("libre-nibbles-sd-probe:{}:{nanos}\n", std::process::id());

    let probe_result = probe_write_readback(&probe_path, probe_payload.as_bytes());
    let remove_result = fs::remove_file(&probe_path);

    if let Err(err) = probe_result {
        if err.is_rofs {
            return SdStatus {
                health: SdHealth::ReadOnly,
                block_device: Some(device),
                mount_point: SD_MOUNT_POINT.to_string(),
                free_bytes: Some(free_bytes),
                total_bytes: Some(total_bytes),
                message: READ_ONLY_MSG.to_string(),
            };
        }
        return SdStatus {
            health: SdHealth::CorruptedOrIoError,
            block_device: Some(device),
            mount_point: SD_MOUNT_POINT.to_string(),
            free_bytes: Some(free_bytes),
            total_bytes: Some(total_bytes),
            message: err.message,
        };
    }

    if let Err(err) = remove_result {
        if err.kind() != io::ErrorKind::NotFound {
            if err.raw_os_error() == Some(libc::EROFS) {
                return SdStatus {
                    health: SdHealth::ReadOnly,
                    block_device: Some(device),
                    mount_point: SD_MOUNT_POINT.to_string(),
                    free_bytes: Some(free_bytes),
                    total_bytes: Some(total_bytes),
                    message: READ_ONLY_MSG.to_string(),
                };
            }
            return SdStatus {
                health: SdHealth::CorruptedOrIoError,
                block_device: Some(device),
                mount_point: SD_MOUNT_POINT.to_string(),
                free_bytes: Some(free_bytes),
                total_bytes: Some(total_bytes),
                message: format!("failed to delete probe {}: {err}", probe_path.display()),
            };
        }
    }

    SdStatus {
        health: SdHealth::Healthy,
        block_device: Some(device),
        mount_point: SD_MOUNT_POINT.to_string(),
        free_bytes: Some(free_bytes),
        total_bytes: Some(total_bytes),
        message: "SD card is mounted read-write and passed write/readback probe.".to_string(),
    }
}

fn run_mount_with_timeout(device: &Path, target: &Path, timeout: Duration) -> Result<(), String> {
    let mut child = Command::new("mount")
        .args(["-t", "vfat", "-o", "rw,sync"])
        .arg(device)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn mount for {}: {e}", device.display()))?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut stderr_buf = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut stderr_buf);
                }
                let detail = stderr_buf.trim();
                if detail.is_empty() {
                    return Err(format!(
                        "mount {} {} exited with {status}",
                        device.display(),
                        target.display()
                    ));
                }
                return Err(format!(
                    "mount {} {} failed ({status}): {detail}",
                    device.display(),
                    target.display()
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "mount {} {} timed out after {}s",
                        device.display(),
                        target.display(),
                        timeout.as_secs()
                    ));
                }
                thread::sleep(MOUNT_POLL_INTERVAL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed waiting for mount {}: {e}",
                    device.display()
                ));
            }
        }
    }
}

/// Attempts to mount the first present SD block device (`mmcblk0p1`, fallback `mmcblk0`)
/// as FAT32 with `rw,sync` within a 5s bounded wait, then re-classifies health.
#[allow(dead_code)] // Consumed by update/mount API handlers in upcoming tasks.
pub fn try_mount_sd(paths: &UpdatePaths) -> Result<SdStatus, String> {
    let candidates: Vec<&Path> = paths
        .mmc_devs
        .iter()
        .map(Path::new)
        .filter(|p| p.exists())
        .collect();
    if candidates.is_empty() {
        return Err("no SD block device present to mount".to_string());
    }

    fs::create_dir_all(&paths.sd_root)
        .map_err(|e| format!("failed to create mount dir {}: {e}", paths.sd_root.display()))?;

    let mut last_err = String::new();
    for dev in candidates {
        match run_mount_with_timeout(dev, &paths.sd_root, MOUNT_TIMEOUT) {
            Ok(()) => return Ok(classify_sd(paths, TIER1_MIN_FREE_BYTES)),
            Err(err) => last_err = err,
        }
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::verify::sha256_bytes;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "libre_nibbles_sd_{label}_{}_{n}",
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

    fn make_paths(root: &Path) -> UpdatePaths {
        let ext_dir = root.join("ext/etc/libre-nibbles");
        let sd_root = root.join("mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
        fs::create_dir_all(&sd_root).unwrap();
        fs::create_dir_all(root.join("proc")).unwrap();
        UpdatePaths {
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
            mmc_devs: vec![root.join("dev/mmcblk0p1"), root.join("dev/mmcblk0")],
        }
    }

    #[test]
    fn parse_mount_entry_handles_rw_ro_and_missing() {
        let rw_mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p1 /mnt/s0 vfat rw,sync,relatime,fmask=0022 0 0
";
        assert_eq!(
            parse_mount_entry(rw_mounts, "/mnt/s0"),
            Some(("/dev/mmcblk0p1".to_string(), false))
        );

        let ro_mounts = "\
/dev/mmcblk0 /mnt/s0 vfat ro,relatime 0 0
";
        assert_eq!(
            parse_mount_entry(ro_mounts, "/mnt/s0"),
            Some(("/dev/mmcblk0".to_string(), true))
        );

        // Overmount: last entry wins.
        let overmount = "\
/dev/mmcblk0p1 /mnt/s0 vfat rw,sync 0 0
/dev/mmcblk0p1 /mnt/s0 vfat ro,sync 0 0
";
        assert_eq!(
            parse_mount_entry(overmount, "/mnt/s0"),
            Some(("/dev/mmcblk0p1".to_string(), true))
        );

        // Missing mount & prefix non-match.
        let missing = "/dev/mmcblk0p1 /mnt/s0_other vfat rw 0 0\n";
        assert_eq!(parse_mount_entry(missing, "/mnt/s0"), None);
        assert_eq!(parse_mount_entry("", "/mnt/s0"), None);
    }

    #[test]
    fn classify_sd_reports_missing_unmounted_readonly_insufficient_and_healthy() {
        let dir = TempDir::new("classify");
        let paths = make_paths(&dir.path);

        // Missing: no mount entry, no mmc device node.
        fs::write(&paths.proc_mounts, "rootfs / rootfs rw 0 0\n").unwrap();
        let status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
        assert_eq!(status.health, SdHealth::Missing);
        assert_eq!(status.block_device, None);
        assert_eq!(status.mount_point, "/mnt/s0");

        // Unmounted: device node exists, no mount entry.
        fs::create_dir_all(paths.mmc_devs[0].parent().unwrap()).unwrap();
        fs::write(&paths.mmc_devs[0], b"").unwrap();
        let status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
        assert_eq!(status.health, SdHealth::Unmounted);
        assert_eq!(
            status.block_device,
            Some(paths.mmc_devs[0].display().to_string())
        );

        // Read-only mount entry.
        fs::write(
            &paths.proc_mounts,
            "/dev/mmcblk0p1 /mnt/s0 vfat ro,sync 0 0\n",
        )
        .unwrap();
        let status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
        assert_eq!(status.health, SdHealth::ReadOnly);
        assert_eq!(status.block_device, Some("/dev/mmcblk0p1".to_string()));
        assert_eq!(status.message, READ_ONLY_MSG);

        // Healthy: rw mount entry with generous space and working temp dir.
        fs::write(
            &paths.proc_mounts,
            "/dev/mmcblk0p1 /mnt/s0 vfat rw,sync 0 0\n",
        )
        .unwrap();
        let status = classify_sd(&paths, 1024);
        assert_eq!(status.health, SdHealth::Healthy, "status: {status:?}");
        assert_eq!(status.block_device, Some("/dev/mmcblk0p1".to_string()));
        assert!(status.free_bytes.unwrap() >= 1024);
        assert!(status.total_bytes.unwrap() >= status.free_bytes.unwrap());
        // Probe file must be cleaned up.
        let leftover: Vec<_> = fs::read_dir(&paths.sd_staging)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".probe_"))
            .collect();
        assert!(leftover.is_empty(), "leftover probe files: {leftover:?}");

        // Insufficient space when demanding u64::MAX.
        let status = classify_sd(&paths, u64::MAX);
        assert_eq!(status.health, SdHealth::InsufficientSpace);
        assert!(status.free_bytes.is_some());
        assert!(status.total_bytes.is_some());
    }

    #[test]
    fn write_fsync_readback_verify_writes_verifies_and_hashes() {
        let dir = TempDir::new("probe");
        let path = dir.path.join("nested/payload.bin");
        let payload = b"hello safe update probe\x00\xff".repeat(1024);
        let expected = to_hex(&sha256_bytes(&payload));

        let actual = write_fsync_readback_verify(&path, &payload).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(fs::read(&path).unwrap(), payload);

        // Empty payload roundtrip.
        let empty_path = dir.path.join("empty.bin");
        let empty_sha = write_fsync_readback_verify(&empty_path, b"").unwrap();
        assert_eq!(
            empty_sha,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
