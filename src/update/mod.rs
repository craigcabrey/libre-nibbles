pub mod backup;
pub mod promote;
pub mod sd;
pub mod verify;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::config::{Config, PersistedState, DEFAULT_CONFIG_PATH, DEFAULT_STATE_PATH};
use crate::ntp;
use crate::state::{SharedState, StateEvent};
use crate::sysinfo;
use crate::update::verify::normalize_sha256_hex;

/// All filesystem paths touched by the two-tier update subsystem.
#[allow(dead_code)] // Fields are consumed across upcoming update tasks (sd/backup/promote/api).
#[derive(Debug, Clone)]
pub struct UpdatePaths {
    pub ext_dir: PathBuf,
    pub update_state: PathBuf,
    pub quarantine_file: PathBuf,
    pub last_flash_log: PathBuf,
    pub sd_root: PathBuf,
    pub sd_active_bin: PathBuf,
    pub sd_active_sha: PathBuf,
    pub sd_update_dir: PathBuf,
    pub sd_staging: PathBuf,
    pub sd_prev_dir: PathBuf,
    pub sd_tools_dir: PathBuf,
    pub sd_pending: PathBuf,
    pub sd_last_flash_json: PathBuf,
    pub sd_backups_dir: PathBuf,
    pub sd_repair_dir: PathBuf,
    pub flash_bin: PathBuf,
    pub rcs_path: PathBuf,
    pub dropbear: PathBuf,
    pub host_key: PathBuf,
    pub authorized_keys: PathBuf,
    pub boot_sh: PathBuf,
    pub watchdog_sh: PathBuf,
    pub config_toml: PathBuf,
    pub state_json: PathBuf,
    pub proc_mounts: PathBuf,
    pub proc_mtd: PathBuf,
    pub mmc_devs: Vec<PathBuf>,
}

impl UpdatePaths {
    #[allow(dead_code)] // Used by main.rs and web/api.rs in upcoming tasks.
    pub fn default_device() -> Self {
        let ext_dir = PathBuf::from("/ext/etc/libre-nibbles");
        let sd_root = PathBuf::from("/mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
        Self {
            update_state: ext_dir.join("update_state.json"),
            quarantine_file: ext_dir.join("sd_quarantine.txt"),
            last_flash_log: ext_dir.join("last_flash.log"),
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
            flash_bin: PathBuf::from("/fm/usr/bin/libre-nibbles"),
            rcs_path: PathBuf::from("/etc/init.d/rcS"),
            dropbear: PathBuf::from("/ext/etc/dropbear"),
            host_key: PathBuf::from("/ext/etc/dropbear_ecdsa_host_key"),
            authorized_keys: PathBuf::from("/ext/etc/authorized_keys"),
            boot_sh: PathBuf::from("/ext/etc/boot.sh"),
            watchdog_sh: PathBuf::from("/ext/etc/wifi_watchdog.sh"),
            config_toml: PathBuf::from(DEFAULT_CONFIG_PATH),
            state_json: PathBuf::from(DEFAULT_STATE_PATH),
            proc_mounts: PathBuf::from("/proc/mounts"),
            proc_mtd: PathBuf::from("/proc/mtd"),
            mmc_devs: vec![
                PathBuf::from("/dev/mmcblk0p1"),
                PathBuf::from("/dev/mmcblk0"),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub id: String,
    pub created_at_unix: u64,
    pub dir: String,
    pub mtd4_sha256: String,
    pub total_bytes: u64,
    pub verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedBinaryInfo {
    pub sha256: String,
    pub version: Option<String>,
    pub size_bytes: u64,
    pub staged_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashStatus {
    pub state: String,
    pub target_version: Option<String>,
    pub target_sha256: Option<String>,
    pub updated_at_unix: u64,
    pub detail: Option<String>,
}

/// Persistent update metadata stored at `/ext/etc/libre-nibbles/update_state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    pub last_known_good_sd: Option<String>,
    pub soak_started_at_unix: Option<u64>,
    pub last_backup: Option<BackupSummary>,
    pub last_flash_result: Option<FlashStatus>,
    pub active_pending: Option<StagedBinaryInfo>,
    pub staged: Option<StagedBinaryInfo>,
}

impl UpdateState {
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<UpdateState>(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    #[allow(dead_code)] // Called by backup/promote handlers in upcoming tasks.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("failed to serialize update state: {e}"))?;
        write_bytes_atomic(path, &data)
    }
}

/// Atomic file write following `tmp -> sync_all -> rename -> parent dir sync_all`.
pub(crate) fn write_bytes_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;

    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("update_state.json")
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut file = File::create(&tmp_path)
            .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
        file.write_all(data)
            .map_err(|e| format!("failed to write temp file {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to fsync temp file {}: {e}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ));
    }

    sync_parent_dir(parent);
    Ok(())
}

pub(crate) fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// Reads validated, deduplicated lowercase 64-char SHA-256 hashes from `sd_quarantine.txt`.
pub fn read_quarantine(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Ok(hash) = normalize_sha256_hex(line) {
            if !out.iter().any(|existing| existing == &hash) {
                out.push(hash);
            }
        }
    }
    out
}

/// Appends a validated lowercase SHA-256 hash to `sd_quarantine.txt` if not already present.
#[allow(dead_code)] // Called by promote/rollback/api handlers in upcoming tasks.
pub fn append_quarantine(path: &Path, hash: &str) -> Result<(), String> {
    let normalized = normalize_sha256_hex(hash)?;
    let mut entries = read_quarantine(path);
    if entries.iter().any(|existing| existing == &normalized) {
        return Ok(());
    }
    entries.push(normalized);
    let mut content = entries.join("\n");
    content.push('\n');
    write_bytes_atomic(path, content.as_bytes())
}

/// Removes one hash (or all hashes when `target` is `None`) from `sd_quarantine.txt`.
/// Returns the number of entries removed.
#[allow(dead_code)] // Called by quarantine clear API handler in upcoming tasks.
pub fn clear_quarantine(path: &Path, target: Option<&str>) -> Result<usize, String> {
    let entries = read_quarantine(path);
    match target {
        None => {
            if path.exists() {
                fs::remove_file(path).map_err(|e| {
                    format!("failed to remove quarantine file {}: {e}", path.display())
                })?;
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                sync_parent_dir(parent);
            }
            Ok(entries.len())
        }
        Some(raw) => {
            let needle = normalize_sha256_hex(raw)?;
            let orig_len = entries.len();
            let remaining: Vec<String> = entries.into_iter().filter(|h| h != &needle).collect();
            let removed = orig_len - remaining.len();
            if removed > 0 {
                if remaining.is_empty() {
                    fs::remove_file(path).map_err(|e| {
                        format!("failed to remove quarantine file {}: {e}", path.display())
                    })?;
                    let parent = path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."));
                    sync_parent_dir(parent);
                } else {
                    let mut content = remaining.join("\n");
                    content.push('\n');
                    write_bytes_atomic(path, content.as_bytes())?;
                }
            }
            Ok(removed)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootIntegrityCheck {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootIntegrityReport {
    pub ok: bool,
    pub checks: Vec<RootIntegrityCheck>,
}

fn check_executable_file(name: &'static str, path: &Path) -> RootIntegrityCheck {
    match fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!("{} is not a regular file", path.display()),
                };
            }
            if meta.len() == 0 {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!("{} is empty", path.display()),
                };
            }
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!(
                        "{} is not executable (mode {:04o})",
                        path.display(),
                        mode & 0o777
                    ),
                };
            }
            RootIntegrityCheck {
                name,
                ok: true,
                detail: format!("ok ({} bytes, mode {:04o})", meta.len(), mode & 0o777),
            }
        }
        Err(e) => RootIntegrityCheck {
            name,
            ok: false,
            detail: format!("missing {}: {e}", path.display()),
        },
    }
}

fn check_mode_0600_file(name: &'static str, path: &Path) -> RootIntegrityCheck {
    match fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!("{} is not a regular file", path.display()),
                };
            }
            if meta.len() == 0 {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!("{} is empty", path.display()),
                };
            }
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o600 {
                return RootIntegrityCheck {
                    name,
                    ok: false,
                    detail: format!("{} has mode {:04o} (expected 0600)", path.display(), mode),
                };
            }
            RootIntegrityCheck {
                name,
                ok: true,
                detail: format!("ok ({} bytes, mode 0600)", meta.len()),
            }
        }
        Err(e) => RootIntegrityCheck {
            name,
            ok: false,
            detail: format!("missing {}: {e}", path.display()),
        },
    }
}

fn check_rcs_hook(path: &Path) -> RootIntegrityCheck {
    const NAME: &str = "rcs_boot_hook";
    match fs::read_to_string(path) {
        Ok(raw) => {
            let found = raw.lines().any(|line| {
                let trimmed = line.trim_start();
                !trimmed.starts_with('#') && trimmed.contains("/ext/etc/boot.sh")
            });
            if found {
                RootIntegrityCheck {
                    name: NAME,
                    ok: true,
                    detail: "rcS contains active /ext/etc/boot.sh hook".to_string(),
                }
            } else {
                RootIntegrityCheck {
                    name: NAME,
                    ok: false,
                    detail: format!("{} missing active /ext/etc/boot.sh hook", path.display()),
                }
            }
        }
        Err(e) => RootIntegrityCheck {
            name: NAME,
            ok: false,
            detail: format!("cannot read {}: {e}", path.display()),
        },
    }
}

fn check_config_toml(path: &Path) -> RootIntegrityCheck {
    const NAME: &str = "config_toml";
    match fs::read_to_string(path) {
        Ok(raw) => match toml::from_str::<Config>(&raw) {
            Ok(_) => RootIntegrityCheck {
                name: NAME,
                ok: true,
                detail: "valid TOML".to_string(),
            },
            Err(e) => RootIntegrityCheck {
                name: NAME,
                ok: false,
                detail: format!("invalid TOML in {}: {e}", path.display()),
            },
        },
        Err(e) => RootIntegrityCheck {
            name: NAME,
            ok: false,
            detail: format!("missing {}: {e}", path.display()),
        },
    }
}

fn check_state_json(path: &Path) -> RootIntegrityCheck {
    const NAME: &str = "state_json";
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<PersistedState>(&raw) {
            Ok(_) => RootIntegrityCheck {
                name: NAME,
                ok: true,
                detail: "valid JSON".to_string(),
            },
            Err(e) => RootIntegrityCheck {
                name: NAME,
                ok: false,
                detail: format!("invalid JSON in {}: {e}", path.display()),
            },
        },
        Err(e) => RootIntegrityCheck {
            name: NAME,
            ok: false,
            detail: format!("missing {}: {e}", path.display()),
        },
    }
}

/// Verifies all root/SSH/boot/config invariants required before mutating update operations.
pub fn check_root_integrity(paths: &UpdatePaths) -> RootIntegrityReport {
    let mut authorized_keys_check = check_mode_0600_file("authorized_keys", &paths.authorized_keys);
    if authorized_keys_check.ok {
        match fs::read_to_string(&paths.authorized_keys) {
            Ok(raw) if raw.trim().is_empty() => {
                authorized_keys_check.ok = false;
                authorized_keys_check.detail =
                    format!("{} contains no keys", paths.authorized_keys.display());
            }
            Err(e) => {
                authorized_keys_check.ok = false;
                authorized_keys_check.detail =
                    format!("cannot read {}: {e}", paths.authorized_keys.display());
            }
            Ok(_) => {}
        }
    }

    let checks = vec![
        check_rcs_hook(&paths.rcs_path),
        check_executable_file("dropbear", &paths.dropbear),
        check_mode_0600_file("host_key", &paths.host_key),
        authorized_keys_check,
        check_executable_file("boot_sh", &paths.boot_sh),
        check_executable_file("watchdog_sh", &paths.watchdog_sh),
        check_config_toml(&paths.config_toml),
        check_state_json(&paths.state_json),
        check_executable_file("flash_bin", &paths.flash_bin),
    ];
    let ok = checks.iter().all(|c| c.ok);
    RootIntegrityReport { ok, checks }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateJob {
    pub op: String,
    pub phase: String,
    pub detail: Option<String>,
    pub started_at_unix: u64,
    pub updated_at_unix: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub state: UpdateState,
    pub quarantine: Vec<String>,
    pub root_integrity: RootIntegrityReport,
    pub sd_error: Option<String>,
    pub busy: bool,
    pub job: Option<UpdateJob>,
}

/// RAII lock guard ensuring only one mutating update operation runs at a time.
/// `Send + Sync` so it can be held cleanly across `.await` points.
#[derive(Debug)]
pub struct UpdateLockGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

struct UpdateManagerInner {
    paths: UpdatePaths,
    shared: SharedState,
    busy: Arc<AtomicBool>,
    job: Mutex<Option<UpdateJob>>,
}

#[allow(dead_code)] // Wired into main.rs and web/api.rs in upcoming tasks.
#[derive(Clone)]
pub struct UpdateManager {
    inner: Arc<UpdateManagerInner>,
}

#[allow(dead_code)] // Methods consumed across upcoming update tasks (backup/promote/api).
impl UpdateManager {
    pub fn new(paths: UpdatePaths, shared: SharedState) -> Self {
        Self {
            inner: Arc::new(UpdateManagerInner {
                paths,
                shared,
                busy: Arc::new(AtomicBool::new(false)),
                job: Mutex::new(None),
            }),
        }
    }

    pub fn paths(&self) -> &UpdatePaths {
        &self.inner.paths
    }

    pub fn shared(&self) -> &SharedState {
        &self.inner.shared
    }

    pub fn try_lock(&self) -> Option<UpdateLockGuard> {
        self.inner
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| UpdateLockGuard {
                flag: Arc::clone(&self.inner.busy),
            })
    }

    pub fn set_job(&self, op: &str, phase: &str, detail: Option<String>) {
        let now = ntp::now_unix_secs();
        let job = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            let started_at_unix = match guard.as_ref() {
                Some(prev) if prev.op == op && phase != "idle" => prev.started_at_unix,
                _ => now,
            };
            let job = UpdateJob {
                op: op.to_string(),
                phase: phase.to_string(),
                detail,
                started_at_unix,
                updated_at_unix: now,
            };
            *guard = Some(job.clone());
            job
        };
        if let Ok(json) = serde_json::to_string(&job) {
            self.inner.shared.emit(StateEvent::UpdateProgress(json));
        }
    }

    pub fn clear_job(&self) {
        if let Ok(mut guard) = self.inner.job.lock() {
            *guard = None;
        }
    }

    pub fn status(&self) -> UpdateStatus {
        let state = UpdateState::load(&self.inner.paths.update_state);
        let quarantine = read_quarantine(&self.inner.paths.quarantine_file);
        let root_integrity = check_root_integrity(&self.inner.paths);
        let sd_error = sysinfo::read_sd_error();
        let busy = self.inner.busy.load(Ordering::Acquire);
        let job = self
            .inner
            .job
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        UpdateStatus {
            state,
            quarantine,
            root_integrity,
            sd_error,
            busy,
            job,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::LogRing;
    use std::sync::atomic::AtomicU64;

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "libre_nibbles_update_mod_{label}_{}_{n}",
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
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).unwrap();
    }

    fn make_valid_paths(root: &Path) -> UpdatePaths {
        let ext_dir = root.join("ext/etc/libre-nibbles");
        let sd_root = root.join("mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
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
            mmc_devs: vec![root.join("dev/mmcblk0p1"), root.join("dev/mmcblk0")],
        };

        write_file(&paths.rcs_path, b"#!/bin/sh\n/ext/etc/boot.sh &\n", 0o755);
        write_file(&paths.dropbear, b"\x7fELFdropbear", 0o755);
        write_file(&paths.host_key, b"hostkeydata", 0o600);
        write_file(&paths.authorized_keys, b"ssh-ed25519 AAAA test\n", 0o600);
        write_file(&paths.boot_sh, b"#!/bin/sh\n", 0o755);
        write_file(&paths.watchdog_sh, b"#!/bin/sh\n", 0o755);
        write_file(&paths.config_toml, b"device_name = \"Test PF11\"\n", 0o600);
        write_file(&paths.state_json, b"{}\n", 0o600);
        write_file(&paths.flash_bin, b"\x7fELFflash", 0o755);
        paths
    }

    fn failed_names(report: &RootIntegrityReport) -> Vec<&'static str> {
        report
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.name)
            .collect()
    }

    #[test]
    fn update_state_load_handles_missing_and_corrupt_json() {
        let dir = TempDir::new("state_load");
        let path = dir.path.join("update_state.json");

        assert_eq!(UpdateState::load(&path), UpdateState::default());

        fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(UpdateState::load(&path), UpdateState::default());
    }

    #[test]
    fn update_state_save_atomic_roundtrips() {
        let dir = TempDir::new("state_roundtrip");
        let path = dir.path.join("nested/update_state.json");
        let state = UpdateState {
            last_known_good_sd: Some(HASH_A.to_string()),
            soak_started_at_unix: Some(1_767_225_600),
            last_backup: Some(BackupSummary {
                id: "2026-12-30T00-00-00Z".to_string(),
                created_at_unix: 1_767_225_600,
                dir: "/mnt/s0/pf11-backups/2026-12-30T00-00-00Z".to_string(),
                mtd4_sha256: HASH_B.to_string(),
                total_bytes: 12_124_160,
                verified: true,
            }),
            last_flash_result: Some(FlashStatus {
                state: "succeeded".to_string(),
                target_version: Some("0.1.0".to_string()),
                target_sha256: Some(HASH_A.to_string()),
                updated_at_unix: 1_767_226_000,
                detail: None,
            }),
            active_pending: Some(StagedBinaryInfo {
                sha256: HASH_A.to_string(),
                version: Some("0.1.0".to_string()),
                size_bytes: 1_500_000,
                staged_at_unix: 1_767_225_700,
            }),
            staged: None,
        };

        state.save_atomic(&path).unwrap();
        assert_eq!(UpdateState::load(&path), state);
    }

    #[test]
    fn quarantine_deduplicates_normalizes_and_clears() {
        let dir = TempDir::new("quarantine");
        let path = dir.path.join("sd_quarantine.txt");

        assert!(read_quarantine(&path).is_empty());
        assert!(append_quarantine(&path, "not-a-sha").is_err());

        append_quarantine(&path, &HASH_A.to_ascii_uppercase()).unwrap();
        append_quarantine(&path, HASH_A).unwrap();
        append_quarantine(&path, HASH_B).unwrap();
        assert_eq!(
            read_quarantine(&path),
            vec![HASH_A.to_string(), HASH_B.to_string()]
        );

        let removed = clear_quarantine(&path, Some(&HASH_A.to_ascii_uppercase())).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(read_quarantine(&path), vec![HASH_B.to_string()]);

        assert_eq!(clear_quarantine(&path, Some(HASH_A)).unwrap(), 0);
        assert_eq!(clear_quarantine(&path, None).unwrap(), 1);
        assert!(read_quarantine(&path).is_empty());
    }

    #[test]
    fn root_integrity_passes_valid_fixture_and_flags_violations() {
        let dir = TempDir::new("root_integrity");
        let paths = make_valid_paths(&dir.path);

        let ok_report = check_root_integrity(&paths);
        assert!(ok_report.ok, "unexpected failures: {:?}", ok_report.checks);

        // Missing rcS hook (commented out).
        write_file(&paths.rcs_path, b"#!/bin/sh\n# /ext/etc/boot.sh &\n", 0o755);
        assert_eq!(
            failed_names(&check_root_integrity(&paths)),
            vec!["rcs_boot_hook"]
        );
        write_file(&paths.rcs_path, b"#!/bin/sh\n/ext/etc/boot.sh &\n", 0o755);

        // Missing dropbear.
        fs::remove_file(&paths.dropbear).unwrap();
        assert_eq!(
            failed_names(&check_root_integrity(&paths)),
            vec!["dropbear"]
        );
        write_file(&paths.dropbear, b"\x7fELFdropbear", 0o755);

        // Bad 0644 key permissions.
        write_file(&paths.host_key, b"hostkeydata", 0o644);
        write_file(&paths.authorized_keys, b"ssh-ed25519 AAAA test\n", 0o644);
        assert_eq!(
            failed_names(&check_root_integrity(&paths)),
            vec!["host_key", "authorized_keys"]
        );
        write_file(&paths.host_key, b"hostkeydata", 0o600);
        write_file(&paths.authorized_keys, b"ssh-ed25519 AAAA test\n", 0o600);

        // Missing config.toml and state.json.
        fs::remove_file(&paths.config_toml).unwrap();
        fs::remove_file(&paths.state_json).unwrap();
        assert_eq!(
            failed_names(&check_root_integrity(&paths)),
            vec!["config_toml", "state_json"]
        );
    }

    #[test]
    fn update_manager_lock_allows_one_guard_at_a_time_and_tracks_job() {
        let dir = TempDir::new("manager");
        let paths = make_valid_paths(&dir.path);
        let shared = SharedState::new(
            Arc::new(Config::default()),
            &PersistedState::default(),
            LogRing::new(),
        );
        let mut rx = shared.events.subscribe();
        let mgr = UpdateManager::new(paths, shared);

        assert!(!mgr.status().busy);
        let guard = mgr.try_lock().expect("first lock should succeed");
        assert!(mgr.status().busy);
        assert!(mgr.try_lock().is_none(), "second lock must fail while held");

        mgr.set_job("stage", "hashing", Some("verifying sha256".to_string()));
        let status = mgr.status();
        assert!(status.root_integrity.ok);
        let job = status.job.expect("job should be set");
        assert_eq!(job.op, "stage");
        assert_eq!(job.phase, "hashing");
        assert_eq!(job.detail.as_deref(), Some("verifying sha256"));

        match rx.try_recv().expect("expected UpdateProgress event") {
            StateEvent::UpdateProgress(payload) => assert!(payload.contains("\"hashing\"")),
            other => panic!("unexpected event: {other:?}"),
        }

        drop(guard);
        assert!(!mgr.status().busy);
        let guard2 = mgr.try_lock().expect("lock should succeed after drop");
        drop(guard2);
    }
}
