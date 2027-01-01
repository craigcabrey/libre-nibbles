use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tracing::warn;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    #[default]
    Stitched,
    Separate,
    Both,
}

impl StreamMode {
    pub fn enables_separate(self) -> bool {
        matches!(self, Self::Separate | Self::Both)
    }

    pub fn enables_stitched(self) -> bool {
        matches!(self, Self::Stitched | Self::Both)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraConfig {
    pub stream_mode: StreamMode,
    pub separate_codec: VideoCodec,
    pub separate_rtsp_port: u16,
    pub separate_bitrate_kbps: u32,
    pub separate_fps: u8,
    pub separate_gop: u16,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            stream_mode: StreamMode::Stitched,
            separate_codec: VideoCodec::H264,
            separate_rtsp_port: 8554,
            separate_bitrate_kbps: 1024,
            separate_fps: 15,
            separate_gop: 30,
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
    pub camera: CameraConfig,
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
            camera: CameraConfig::default(),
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
        let mut val: toml::Value =
            toml::from_str(&raw).map_err(|e| format!("invalid TOML {}: {e}", path.display()))?;
        let raw_camera = val.as_table_mut().and_then(|t| t.remove("camera"));
        let mut cfg: Self = val
            .try_into()
            .map_err(|e| format!("invalid TOML {}: {e}", path.display()))?;
        if let Some(cam_val) = raw_camera {
            match cam_val.try_into::<CameraConfig>() {
                Ok(cam) => cfg.camera = cam,
                Err(e) => {
                    warn!(
                        path = %path.display(),
                        error = %e,
                        "invalid [camera] section in config; falling back to defaults"
                    );
                    cfg.camera = CameraConfig::default();
                }
            }
        }
        cfg.clamp();
        Ok(cfg)
    }

    pub fn is_reserved_separate_rtsp_port(&self, port: u16) -> bool {
        matches!(port, 0 | 22 | 123 | 2222) || port == self.rtsp_port || port == self.http_port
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
        if self.is_reserved_separate_rtsp_port(self.camera.separate_rtsp_port) {
            let fallback = if self.is_reserved_separate_rtsp_port(8554) {
                8555
            } else {
                8554
            };
            warn!(
                port = self.camera.separate_rtsp_port,
                fallback,
                "separate_rtsp_port is reserved or conflicts with another service port; resetting"
            );
            self.camera.separate_rtsp_port = fallback;
        }
        self.camera.separate_bitrate_kbps = self.camera.separate_bitrate_kbps.clamp(256, 4096);
        self.camera.separate_fps = self.camera.separate_fps.clamp(5, 30);
        self.camera.separate_gop = self.camera.separate_gop.clamp(5, 120);
    }

    /// Atomic write: write temp file (preserving existing mode or 0o600) ->
    /// fsync -> rename -> fsync parent dir. Cleans up temp file on any error.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;

        let data =
            toml::to_string_pretty(self).map_err(|e| format!("failed to serialize config: {e}"))?;

        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o7777)
                .unwrap_or(0o600)
        };

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tmp.{}.{seq}",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("config.toml"),
            std::process::id(),
        );
        let tmp_path = parent.join(tmp_name);

        let write_res = (|| -> Result<(), String> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            let mut file = opts
                .open(&tmp_path)
                .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(mode))
                    .map_err(|e| {
                        format!("failed to set permissions on {}: {e}", tmp_path.display())
                    })?;
            }
            file.write_all(data.as_bytes())
                .map_err(|e| format!("failed to write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("failed to fsync temp file: {e}"))?;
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

        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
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
        assert_eq!(cfg.camera.stream_mode, StreamMode::Stitched);
        assert_eq!(cfg.camera.separate_codec, VideoCodec::H264);
        assert_eq!(cfg.camera.separate_rtsp_port, 8554);
        assert_eq!(cfg.camera.separate_bitrate_kbps, 1024);
        assert_eq!(cfg.camera.separate_fps, 15);
        assert_eq!(cfg.camera.separate_gop, 30);
    }

    #[test]
    fn camera_config_backwards_compat_and_clamp() {
        // Legacy TOML without [camera] parses cleanly with defaults.
        let legacy: Config = toml::from_str("http_port = 80\n").unwrap();
        assert_eq!(legacy.camera, CameraConfig::default());

        // Custom [camera] values parse and out-of-range values clamp.
        let src = r#"
[camera]
stream_mode = "both"
separate_codec = "h265"
separate_rtsp_port = 0
separate_bitrate_kbps = 99999
separate_fps = 1
separate_gop = 500
"#;
        let mut cfg: Config = toml::from_str(src).unwrap();
        cfg.clamp();
        assert_eq!(cfg.camera.stream_mode, StreamMode::Both);
        assert_eq!(cfg.camera.separate_codec, VideoCodec::H265);
        assert_eq!(cfg.camera.separate_rtsp_port, 8554);
        assert_eq!(cfg.camera.separate_bitrate_kbps, 4096);
        assert_eq!(cfg.camera.separate_fps, 5);
        assert_eq!(cfg.camera.separate_gop, 120);
    }

    #[test]
    fn config_save_atomic_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_save_cfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut cfg = Config::default();
        cfg.camera.stream_mode = StreamMode::Separate;
        cfg.camera.separate_codec = VideoCodec::H265;
        cfg.camera.separate_bitrate_kbps = 2048;
        cfg.save_atomic(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.camera, cfg.camera);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600, "new config.toml should default to 0600");

            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            cfg.camera.separate_fps = 20;
            cfg.save_atomic(&path).unwrap();
            let preserved = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(
                preserved, 0o640,
                "save_atomic must preserve existing file mode"
            );
        }

        // No stray temp files left behind.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_camera_section_falls_back_to_defaults() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_bad_cam_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        for bad_cam in [
            "http_port = 8080\n[camera]\nstream_mode = \"bogus\"\n",
            "http_port = 8080\n[camera]\nseparate_rtsp_port = \"not_a_port\"\n",
            "http_port = 8080\ncamera = \"not_a_table\"\n",
        ] {
            fs::write(&path, bad_cam).unwrap();
            let loaded = Config::load(&path).expect("invalid [camera] must not fail load");
            assert_eq!(loaded.http_port, 8080);
            assert_eq!(loaded.camera, CameraConfig::default());
        }

        // Invalid TOML syntax outside [camera] still fails.
        fs::write(&path, "http_port = [unclosed\n").unwrap();
        assert!(Config::load(&path).is_err());

        // Invalid type outside [camera] still fails.
        fs::write(&path, "http_port = \"not_a_number\"\n").unwrap();
        assert!(Config::load(&path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserved_separate_rtsp_ports_clamp_to_safe_default() {
        for reserved in [0u16, 22, 123, 2222, 80, 554] {
            let mut cfg = Config::default();
            cfg.camera.separate_rtsp_port = reserved;
            cfg.clamp();
            assert_eq!(
                cfg.camera.separate_rtsp_port, 8554,
                "reserved port {reserved} should reset to 8554"
            );
        }

        let mut cfg = Config {
            http_port: 8554,
            ..Default::default()
        };
        cfg.camera.separate_rtsp_port = 8554;
        cfg.clamp();
        assert_eq!(cfg.camera.separate_rtsp_port, 8555);
    }

    #[test]
    fn save_atomic_cleans_up_temp_file_on_rename_error() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_save_err_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Make target path a non-empty directory so rename(file -> dir) fails.
        let target = dir.join("config.toml");
        fs::create_dir_all(target.join("nested")).unwrap();
        let cfg = Config::default();
        assert!(cfg.save_atomic(&target).is_err());

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);
        let _ = fs::remove_dir_all(&dir);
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
