use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitState {
    pub unit: String,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub uname: Option<String>,
    #[serde(default)]
    pub tuya_pid: Option<String>,
    #[serde(default)]
    pub devinfo_json: Option<String>,
    #[serde(default)]
    pub mtd_md5: BTreeMap<String, String>,
    #[serde(default)]
    pub mtd_sha256: BTreeMap<String, String>,
    #[serde(default)]
    pub patched_mtd3_md5: Option<String>,
    #[serde(default)]
    pub patched_mtd4_md5: Option<String>,
    #[serde(default)]
    pub install_daemon_ran: bool,
    #[serde(default)]
    pub reboot_triggered: bool,
    #[serde(default)]
    pub pre_reboot_uptime_secs: Option<f64>,
    #[serde(default)]
    pub completed_phases: Vec<String>,
    #[serde(default)]
    pub updated_at_unix: u64,
}

impl UnitState {
    pub fn new(unit: String) -> Self {
        Self {
            unit,
            ..Default::default()
        }
    }

    pub fn path_in(backup_dir: &Path) -> PathBuf {
        backup_dir.join("state.json")
    }

    pub fn load(backup_dir: &Path, fallback_unit: &str) -> Result<Self> {
        let path = Self::path_in(backup_dir);
        if !path.exists() {
            return Ok(Self::new(fallback_unit.to_string()));
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let state: Self =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(state)
    }

    pub fn save(&mut self, backup_dir: &Path) -> Result<()> {
        fs::create_dir_all(backup_dir)
            .with_context(|| format!("creating {}", backup_dir.display()))?;
        self.updated_at_unix = now_unix();
        let path = Self::path_in(backup_dir);
        let tmp = backup_dir.join("state.json.tmp");
        let data = serde_json::to_string_pretty(self)?;
        fs::write(&tmp, format!("{data}\n"))
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    }

    pub fn mark_completed(&mut self, phase: &str) {
        if !self.completed_phases.iter().any(|p| p == phase) {
            self.completed_phases.push(phase.to_string());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifestEntry {
    pub index: u8,
    pub name: String,
    pub filename: String,
    pub size_bytes: u64,
    pub md5: String,
    pub sha256: String,
    pub live_snapshot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub unit: String,
    pub mac: Option<String>,
    pub ip: Option<String>,
    pub uname: Option<String>,
    pub tuya_pid: Option<String>,
    pub created_at_unix: u64,
    pub partitions: Vec<BackupManifestEntry>,
}

pub fn write_backup_metadata(backup_dir: &Path, manifest: &BackupManifest) -> Result<()> {
    let manifest_path = backup_dir.join("MANIFEST.json");
    let manifest_json = serde_json::to_string_pretty(manifest)?;
    fs::write(&manifest_path, format!("{manifest_json}\n"))
        .with_context(|| format!("writing {}", manifest_path.display()))?;

    let mut sums = String::new();
    for entry in &manifest.partitions {
        sums.push_str(&format!("{}  {}\n", entry.sha256, entry.filename));
    }
    let sums_path = backup_dir.join("SHA256SUMS");
    fs::write(&sums_path, sums).with_context(|| format!("writing {}", sums_path.display()))?;
    Ok(())
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
