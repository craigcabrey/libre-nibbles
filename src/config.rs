use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_PATH: &str = "/ext/etc/libre-nibbles/config.toml";
pub const DEFAULT_STATE_PATH: &str = "/ext/etc/libre-nibbles/state.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    SepcamIpc,
    #[default]
    Uart,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MqttConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub prefix: String,
    pub discovery_prefix: String,
    pub client_id: Option<String>,
    pub keep_alive_secs: u64,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "192.168.1.10".to_string(),
            port: 1883,
            username: None,
            password: None,
            prefix: "libre-nibbles".to_string(),
            discovery_prefix: "homeassistant".to_string(),
            client_id: None,
            keep_alive_secs: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WifiConfig {
    pub enabled: bool,
    pub interface: String,
    pub wpa_conf_path: String,
    pub ap_ssid_prefix: String,
    pub ap_passphrase: Option<String>,
    pub ap_ip: String,
    pub ap_channel: u8,
    pub ap_fallback_timeout_secs: u64,
    pub ap_retry_sta_secs: u64,
    pub reset_button_triggers_ap: bool,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interface: "wlan0".to_string(),
            wpa_conf_path: "/ext/etc/wpa_supplicant.conf".to_string(),
            ap_ssid_prefix: "libre-nibbles".to_string(),
            ap_passphrase: None,
            ap_ip: "192.168.175.1".to_string(),
            ap_channel: 6,
            ap_fallback_timeout_secs: 180,
            ap_retry_sta_secs: 600,
            reset_button_triggers_ap: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectionConfig {
    pub enabled: bool,
    pub motion_hold_secs: u64,
    pub sound_hold_secs: u64,
    pub pet_timeout_secs: u64,
    pub eating_area_threshold: u32,
    pub presence_dwell_secs: u64,
    pub eating_dwell_secs: u64,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            motion_hold_secs: 15,
            sound_hold_secs: 15,
            pet_timeout_secs: 10,
            eating_area_threshold: 460_800,
            presence_dwell_secs: 5,
            eating_dwell_secs: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub device_name: String,
    pub transport: TransportKind,
    pub sepcam_socket: String,
    pub uart_device: String,
    pub uart_baud: u32,
    pub http_bind: String,
    pub http_port: u16,
    pub state_path: String,
    pub posix_tz: String,
    pub ntp_server: Option<String>,
    pub ntp_servers: Vec<String>,
    pub ntp_port: u16,
    pub ntp_sync_interval_secs: u64,
    pub max_portions: u8,
    pub default_portions: u8,
    pub feed_cooldown_secs: u64,
    pub desiccant_interval_days: u32,
    pub heartbeat_interval_secs: u64,
    pub time_sync_interval_secs: u64,
    pub rtsp_port: u16,
    pub log_level: String,
    pub mqtt: MqttConfig,
    pub wifi: WifiConfig,
    pub detection: DetectionConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: "Oneisall PF11".to_string(),
            transport: TransportKind::Uart,
            sepcam_socket: "/tmp/.SDK_IPC_LINK".to_string(),
            uart_device: "/dev/ttyS2".to_string(),
            uart_baud: 115_200,
            http_bind: "0.0.0.0".to_string(),
            http_port: 80,
            state_path: DEFAULT_STATE_PATH.to_string(),
            posix_tz: "UTC0".to_string(),
            ntp_server: None,
            ntp_servers: vec![
                "pool.ntp.org".to_string(),
                "162.159.200.1".to_string(),
                "216.239.35.0".to_string(),
            ],
            ntp_port: 123,
            ntp_sync_interval_secs: 6 * 3600,
            max_portions: 12,
            default_portions: 1,
            feed_cooldown_secs: 15,
            desiccant_interval_days: 30,
            heartbeat_interval_secs: 15,
            time_sync_interval_secs: 3600,
            rtsp_port: 554,
            log_level: "info".to_string(),
            mqtt: MqttConfig::default(),
            wifi: WifiConfig::default(),
            detection: DetectionConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => return Err(format!("failed to read config {}: {e}", path.display())),
        };
        let mut cfg: Self =
            toml::from_str(&raw).map_err(|e| format!("invalid TOML {}: {e}", path.display()))?;
        cfg.clamp();
        Ok(cfg)
    }

    pub fn clamp(&mut self) {
        self.max_portions = self.max_portions.clamp(1, 12);
        if self.default_portions == 0 {
            self.default_portions = 1;
        }
        if self.default_portions > self.max_portions {
            self.default_portions = self.max_portions;
        }
        if self.desiccant_interval_days == 0 {
            self.desiccant_interval_days = 30;
        }
        if self.heartbeat_interval_secs < 5 {
            self.heartbeat_interval_secs = 5;
        }
        if self.time_sync_interval_secs < 60 {
            self.time_sync_interval_secs = 60;
        }
        self.wifi.ap_channel = self.wifi.ap_channel.clamp(1, 11);
        if self.wifi.ap_fallback_timeout_secs < 30 {
            self.wifi.ap_fallback_timeout_secs = 30;
        }
        if self.wifi.ap_retry_sta_secs < 60 {
            self.wifi.ap_retry_sta_secs = 60;
        }
        if let Some(ref p) = self.wifi.ap_passphrase {
            if p.is_empty() {
                self.wifi.ap_passphrase = None;
            }
        }
    }

    pub fn state_path(&self) -> PathBuf {
        PathBuf::from(&self.state_path)
    }

    /// Returns ordered list of NTP servers to try, honoring explicit `ntp_server` first if set.
    pub fn effective_ntp_servers(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref primary) = self.ntp_server {
            let trimmed = primary.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        for s in &self.ntp_servers {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }
}

/// Persistent user-mutable state saved atomically to `/ext/etc/libre-nibbles/state.json`.
/// Only written on explicit user mutations to minimize JFFS2 wear.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PersistedState {
    pub default_portions: u8,
    pub indicator_led: bool,
    pub feed_cooldown_secs: u64,
    pub desiccant_interval_days: u32,
    pub desiccant_reset_unix: u64,
    pub last_feed_unix: Option<u64>,
    pub last_feed_portions: Option<u8>,
    pub today_key: String,
    pub today_portions: u32,
    pub meal_plan_raw_hex: Option<String>,
    pub schedule_labels: Vec<String>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            default_portions: 1,
            indicator_led: true,
            feed_cooldown_secs: 15,
            desiccant_interval_days: 30,
            desiccant_reset_unix: 0,
            last_feed_unix: None,
            last_feed_portions: None,
            today_key: String::new(),
            today_portions: 0,
            meal_plan_raw_hex: None,
            schedule_labels: Vec::new(),
        }
    }
}

impl PersistedState {
    pub fn load(path: &Path, cfg: &Config) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<PersistedState>(&raw) {
                Ok(mut st) => {
                    st.default_portions = st.default_portions.clamp(1, cfg.max_portions);
                    if st.desiccant_interval_days == 0 {
                        st.desiccant_interval_days = cfg.desiccant_interval_days;
                    }
                    st
                }
                Err(_) => Self::from_config(cfg),
            },
            Err(_) => Self::from_config(cfg),
        }
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self {
            default_portions: cfg.default_portions.clamp(1, cfg.max_portions),
            indicator_led: true,
            feed_cooldown_secs: cfg.feed_cooldown_secs,
            desiccant_interval_days: cfg.desiccant_interval_days,
            desiccant_reset_unix: 0,
            last_feed_unix: None,
            last_feed_portions: None,
            today_key: String::new(),
            today_portions: 0,
            meal_plan_raw_hex: None,
            schedule_labels: Vec::new(),
        }
    }

    /// Atomic write: write temp file -> fsync -> rename -> fsync parent dir.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create state dir {}: {e}", parent.display()))?;

        let tmp_name = format!(
            ".{}.tmp",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("state.json")
        );
        let tmp_path = parent.join(tmp_name);
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("failed to serialize state: {e}"))?;

        {
            let mut file = File::create(&tmp_path)
                .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
            file.write_all(&data)
                .map_err(|e| format!("failed to write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("failed to fsync temp file: {e}"))?;
        }

        fs::rename(&tmp_path, path).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {e}",
                tmp_path.display(),
                path.display()
            )
        })?;

        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.transport, TransportKind::Uart);
        assert_eq!(cfg.http_port, 80);
        assert_eq!(cfg.posix_tz, "UTC0");
        assert_eq!(
            cfg.effective_ntp_servers(),
            vec!["pool.ntp.org", "162.159.200.1", "216.239.35.0"]
        );
        assert_eq!(cfg.max_portions, 12);
        assert_eq!(cfg.default_portions, 1);
        assert_eq!(cfg.feed_cooldown_secs, 15);
        assert_eq!(cfg.desiccant_interval_days, 30);
        assert!(!cfg.mqtt.enabled);
        assert_eq!(cfg.mqtt.host, "192.168.1.10");
        assert_eq!(cfg.mqtt.port, 1883);
        assert_eq!(cfg.mqtt.prefix, "libre-nibbles");
        assert!(cfg.wifi.enabled);
        assert_eq!(cfg.wifi.interface, "wlan0");
        assert_eq!(cfg.wifi.wpa_conf_path, "/ext/etc/wpa_supplicant.conf");
        assert_eq!(cfg.wifi.ap_ssid_prefix, "libre-nibbles");
        assert!(cfg.wifi.ap_passphrase.is_none());
        assert_eq!(cfg.wifi.ap_ip, "192.168.175.1");
        assert_eq!(cfg.wifi.ap_channel, 6);
        assert_eq!(cfg.wifi.ap_fallback_timeout_secs, 180);
        assert_eq!(cfg.wifi.ap_retry_sta_secs, 600);
        assert!(cfg.wifi.reset_button_triggers_ap);
        assert!(cfg.detection.enabled);
        assert_eq!(cfg.detection.motion_hold_secs, 15);
        assert_eq!(cfg.detection.sound_hold_secs, 15);
        assert_eq!(cfg.detection.pet_timeout_secs, 10);
        assert_eq!(cfg.detection.eating_area_threshold, 460_800);
        assert_eq!(cfg.detection.presence_dwell_secs, 5);
        assert_eq!(cfg.detection.eating_dwell_secs, 10);
    }

    #[test]
    fn config_toml_parses_partial() {
        let toml_src = r#"
transport = "uart"
http_port = 8080
max_portions = 20
default_portions = 15

[mqtt]
enabled = true
host = "10.0.0.5"
"#;
        let mut cfg: Config = toml::from_str(toml_src).unwrap();
        cfg.clamp();
        assert_eq!(cfg.transport, TransportKind::Uart);
        assert_eq!(cfg.http_port, 8080);
        assert_eq!(cfg.max_portions, 12);
        assert_eq!(cfg.default_portions, 12);
        assert!(cfg.mqtt.enabled);
        assert_eq!(cfg.mqtt.host, "10.0.0.5");
        assert_eq!(cfg.mqtt.port, 1883);
    }

    #[test]
    fn ntp_server_override_prepended() {
        let toml_src = r#"ntp_server = "192.0.2.1""#;
        let cfg: Config = toml::from_str(toml_src).unwrap();
        assert_eq!(
            cfg.effective_ntp_servers(),
            vec!["192.0.2.1", "pool.ntp.org", "162.159.200.1", "216.239.35.0"]
        );
    }

    #[test]
    fn persisted_state_atomic_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_cfg_test_{}", std::process::id()));
        let path = dir.join("state.json");
        let st = PersistedState {
            default_portions: 3,
            indicator_led: false,
            feed_cooldown_secs: 20,
            desiccant_interval_days: 30,
            desiccant_reset_unix: 1_700_000_000,
            last_feed_unix: Some(1_700_000_123),
            last_feed_portions: Some(2),
            today_key: "2026-12-25".to_string(),
            today_portions: 5,
            meal_plan_raw_hex: Some("7f08000201".to_string()),
            schedule_labels: vec!["Breakfast".to_string()],
        };
        st.save_atomic(&path).unwrap();
        let loaded = PersistedState::load(&path, &Config::default());
        assert_eq!(loaded, st);

        // Legacy state.json without schedule_labels defaults to empty Vec.
        let legacy_json = r#"{"default_portions":2,"indicator_led":true,"feed_cooldown_secs":15,"desiccant_interval_days":30,"desiccant_reset_unix":0,"last_feed_unix":null,"last_feed_portions":null,"today_key":"","today_portions":0,"meal_plan_raw_hex":null}"#;
        fs::write(&path, legacy_json).unwrap();
        let legacy = PersistedState::load(&path, &Config::default());
        assert_eq!(legacy.default_portions, 2);
        assert!(legacy.schedule_labels.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
