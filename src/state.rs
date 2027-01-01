use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, RwLock};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use crate::camera::CameraInfo;
use crate::config::{CameraConfig, Config, PersistedState, DEFAULT_CONFIG_PATH};
use crate::mcu::dp::MealSlot;
use crate::ntp::{self, PosixTz};
use crate::sysinfo::{self, RtspProbe, SysInfo};

pub const MAX_HISTORY_ENTRIES: usize = 200;
pub const MAX_LOG_LINES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedHistoryEntry {
    pub ts_unix: u64,
    pub ts_local: String,
    pub source: String,
    pub portions: u8,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawDpRecord {
    pub dp_id: u8,
    pub wire_type: u8,
    pub value_hex: String,
    pub decoded: String,
    pub updated_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts_unix: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct LogRing {
    inner: Arc<Mutex<VecDeque<LogEntry>>>,
}

impl Default for LogRing {
    fn default() -> Self {
        Self::new()
    }
}

impl LogRing {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES))),
        }
    }

    pub fn push(&self, entry: LogEntry) {
        if let Ok(mut buf) = self.inner.lock() {
            if buf.len() >= MAX_LOG_LINES {
                buf.pop_front();
            }
            buf.push_back(entry);
        }
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.inner
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_default()
    }
}

struct MessageVisitor {
    message: String,
    extras: Vec<String>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            extras: Vec::new(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.extras.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.extras.push(format!("{}={value}", field.name()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.extras.push(format!("{}={value}", field.name()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.extras.push(format!("{}={value}", field.name()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.extras.push(format!("{}={value}", field.name()));
    }
}

pub struct LogRingLayer {
    ring: LogRing,
}

impl LogRingLayer {
    pub fn new(ring: LogRing) -> Self {
        Self { ring }
    }
}

impl<S: Subscriber> Layer<S> for LogRingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);
        let message = if visitor.extras.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.extras.join(" ")
        } else {
            format!("{} ({})", visitor.message, visitor.extras.join(" "))
        };
        let meta = event.metadata();
        self.ring.push(LogEntry {
            ts_unix: ntp::now_unix_secs(),
            level: meta.level().to_string(),
            target: meta.target().to_string(),
            message,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiMode {
    StaConnected,
    #[default]
    StaConnecting,
    ApRescue,
    TestingCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedNetwork {
    pub ssid: String,
    pub rssi_dbm: i32,
    pub secured: bool,
    pub bssid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiState {
    pub mode: WifiMode,
    pub ssid: Option<String>,
    pub ap_ssid: String,
    pub ap_ip: String,
    pub last_error: Option<String>,
    pub cached_scan: Vec<ScannedNetwork>,
    pub ap_clients: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DetectionState {
    pub ipc_connected: bool,
    pub motion_active: bool,
    pub pet_detected: bool,
    pub pet_eating: bool,
    pub sound_active: bool,
    pub last_motion_unix: Option<u64>,
    pub last_pet_unix: Option<u64>,
    pub last_eating_unix: Option<u64>,
    pub last_sound_unix: Option<u64>,
    pub last_eating_duration_secs: Option<u32>,
    pub last_pet_area: Option<u32>,
    pub pet_visits_today: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateEvent {
    StateUpdated,
    FeedCompleted {
        portions: u8,
        source: String,
        ts_unix: u64,
    },
    FaultChanged {
        fault_bitmap: u8,
        low_food: bool,
    },
    ResetRequested,
    ScheduleUpdated,
    McuConnected {
        connected: bool,
    },
    WifiChanged,
    DetectionChanged,
    PetVisitCompleted {
        mode: String,
        duration_secs: u32,
        ts_unix: u64,
    },
    UpdateProgress(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeederState {
    pub device_id: String,
    pub device_name: String,
    pub firmware_version: String,
    pub build_sha: String,
    pub build_timestamp: String,
    pub binary_source: String,
    pub sd_fallback_active: bool,
    pub mcu_connected: bool,
    pub mcu_product_info: Option<String>,
    pub mcu_last_rx_unix: Option<u64>,
    pub mcu_last_heartbeat_unix: Option<u64>,
    pub feed_state: String,
    pub fault_bitmap: u8,
    pub faults: Vec<String>,
    pub food_jam: bool,
    pub low_food: bool,
    pub fault_active: bool,
    pub indicator_led: bool,
    pub default_portions: u8,
    pub max_portions: u8,
    pub feed_cooldown_secs: u64,
    pub last_feed_unix: Option<u64>,
    pub last_feed_portions: Option<u8>,
    pub today_key: String,
    pub today_portions: u32,
    pub desiccant_interval_days: u32,
    pub desiccant_reset_unix: u64,
    pub desiccant_days_remaining: u32,
    pub meal_plan_raw_hex: Option<String>,
    pub meal_plan_verified: bool,
    pub meal_plan_slots: Vec<MealSlot>,
    pub schedule_labels: Vec<String>,
    pub raw_dps: BTreeMap<u8, RawDpRecord>,
    pub history: VecDeque<FeedHistoryEntry>,
    pub sysinfo: SysInfo,
    pub camera: CameraInfo,
    pub posix_tz: String,
    pub ntp_last_sync_unix: Option<u64>,
    pub local_time_iso: String,
    pub reset_requests_seen: u32,
    pub mqtt_connected: bool,
    pub wifi: WifiState,
    pub detection: DetectionState,
}

impl FeederState {
    pub fn from_config_and_persisted(
        cfg: &Config,
        persisted: &PersistedState,
        tz: &PosixTz,
    ) -> Self {
        let info = sysinfo::collect(
            cfg.rtsp_port,
            cfg.camera.separate_rtsp_port,
            cfg.camera.stream_mode,
        );
        let device_id = sysinfo::device_id_from_mac(&info.mac_address);
        let ap_ssid = crate::wifi::derive_ap_ssid(&cfg.wifi.ap_ssid_prefix, &info.mac_address);
        let probe = RtspProbe {
            rtsp_online: info.rtsp_online,
            stitched_online: info.stitched_online,
            separate_online: info.separate_online,
        };
        let camera = CameraInfo::build(
            info.ip_address.as_deref(),
            cfg.rtsp_port,
            probe,
            &cfg.camera,
            false,
        );
        let now_u = ntp::now_unix_secs();
        let local = ntp::now_local(tz);
        let today_key = local.date_key();
        let today_portions = if persisted.today_key == today_key {
            persisted.today_portions
        } else {
            0
        };
        let desiccant_days_remaining = compute_desiccant_days_remaining(
            persisted.desiccant_reset_unix,
            persisted.desiccant_interval_days,
            now_u,
        );

        let meal_plan_slots = persisted
            .meal_plan_raw_hex
            .as_deref()
            .and_then(crate::mcu::dp::decode_hex)
            .and_then(|bytes| crate::mcu::dp::decode_meal_plan(&bytes))
            .unwrap_or_default();

        Self {
            device_id,
            device_name: cfg.device_name.clone(),
            firmware_version: env!("CARGO_PKG_VERSION").to_string(),
            build_sha: env!("BUILD_GIT_SHA").to_string(),
            build_timestamp: env!("BUILD_TIMESTAMP").to_string(),
            binary_source: sysinfo::read_binary_source(),
            sd_fallback_active: sysinfo::read_sd_fallback_active(),
            mcu_connected: false,
            mcu_product_info: None,
            mcu_last_rx_unix: None,
            mcu_last_heartbeat_unix: None,
            feed_state: "idle".to_string(),
            fault_bitmap: 0,
            faults: Vec::new(),
            food_jam: false,
            low_food: false,
            fault_active: false,
            indicator_led: persisted.indicator_led,
            default_portions: persisted.default_portions.clamp(1, cfg.max_portions),
            max_portions: cfg.max_portions,
            feed_cooldown_secs: persisted.feed_cooldown_secs,
            last_feed_unix: persisted.last_feed_unix,
            last_feed_portions: persisted.last_feed_portions,
            today_key,
            today_portions,
            desiccant_interval_days: persisted.desiccant_interval_days,
            desiccant_reset_unix: persisted.desiccant_reset_unix,
            desiccant_days_remaining,
            meal_plan_raw_hex: persisted.meal_plan_raw_hex.clone(),
            meal_plan_verified: false,
            meal_plan_slots,
            schedule_labels: persisted.schedule_labels.clone(),
            raw_dps: BTreeMap::new(),
            history: VecDeque::with_capacity(MAX_HISTORY_ENTRIES),
            sysinfo: info,
            camera,
            posix_tz: cfg.posix_tz.clone(),
            ntp_last_sync_unix: None,
            local_time_iso: local.format_iso_local(),
            reset_requests_seen: 0,
            mqtt_connected: false,
            wifi: WifiState {
                mode: WifiMode::StaConnecting,
                ssid: None,
                ap_ssid,
                ap_ip: cfg.wifi.ap_ip.clone(),
                last_error: None,
                cached_scan: Vec::new(),
                ap_clients: 0,
            },
            detection: DetectionState::default(),
        }
    }

    pub fn to_persisted(&self) -> PersistedState {
        PersistedState {
            default_portions: self.default_portions,
            indicator_led: self.indicator_led,
            feed_cooldown_secs: self.feed_cooldown_secs,
            desiccant_interval_days: self.desiccant_interval_days,
            desiccant_reset_unix: self.desiccant_reset_unix,
            last_feed_unix: self.last_feed_unix,
            last_feed_portions: self.last_feed_portions,
            today_key: self.today_key.clone(),
            today_portions: self.today_portions,
            meal_plan_raw_hex: self.meal_plan_raw_hex.clone(),
            schedule_labels: self.schedule_labels.clone(),
        }
    }

    fn maybe_rollover_date(&mut self, key: String) {
        if self.today_key.is_empty() {
            self.today_key = key;
        } else if key > self.today_key {
            self.today_key = key;
            self.today_portions = 0;
            self.detection.pet_visits_today = 0;
        }
    }

    pub fn record_feed(&mut self, portions: u8, source: &str, note: Option<String>, tz: &PosixTz) {
        let now_u = ntp::now_unix_secs();
        let local = tz.local_from_unix(now_u as i64);
        self.maybe_rollover_date(local.date_key());
        self.today_portions = self.today_portions.saturating_add(portions as u32);
        self.last_feed_unix = Some(now_u);
        self.last_feed_portions = Some(portions);
        self.local_time_iso = local.format_iso_local();

        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(FeedHistoryEntry {
            ts_unix: now_u,
            ts_local: self.local_time_iso.clone(),
            source: source.to_string(),
            portions,
            note,
        });
    }

    pub fn refresh_sysinfo(
        &mut self,
        rtsp_port: u16,
        tz: &PosixTz,
        camera_cfg: &CameraConfig,
        separate_active: bool,
    ) {
        let info = sysinfo::collect(
            rtsp_port,
            camera_cfg.separate_rtsp_port,
            camera_cfg.stream_mode,
        );
        let probe = RtspProbe {
            rtsp_online: info.rtsp_online,
            stitched_online: info.stitched_online,
            separate_online: info.separate_online,
        };
        self.camera = CameraInfo::build(
            info.ip_address.as_deref(),
            rtsp_port,
            probe,
            camera_cfg,
            separate_active,
        );
        self.sysinfo = info;
        self.binary_source = sysinfo::read_binary_source();
        self.sd_fallback_active = sysinfo::read_sd_fallback_active();
        let now_u = ntp::now_unix_secs();
        let local = tz.local_from_unix(now_u as i64);
        self.maybe_rollover_date(local.date_key());
        self.local_time_iso = local.format_iso_local();
        self.desiccant_days_remaining = compute_desiccant_days_remaining(
            self.desiccant_reset_unix,
            self.desiccant_interval_days,
            now_u,
        );
    }

    pub fn cooldown_remaining_secs(&self, now_u: u64) -> u64 {
        if self.feed_cooldown_secs == 0 {
            return 0;
        }
        let Some(last) = self.last_feed_unix else {
            return 0;
        };
        let elapsed = now_u.saturating_sub(last);
        self.feed_cooldown_secs.saturating_sub(elapsed)
    }

    pub fn set_fault_bitmap(&mut self, bitmap: u8) -> bool {
        let changed = bitmap != self.fault_bitmap;
        self.fault_bitmap = bitmap;
        self.food_jam = (bitmap & crate::mcu::dp::FAULT_FOOD_JAM) != 0;
        self.low_food = (bitmap & crate::mcu::dp::FAULT_LOW_FOOD) != 0;
        self.faults = crate::mcu::dp::decode_faults(bitmap);
        self.fault_active = bitmap != 0;
        changed
    }
}

pub fn compute_desiccant_days_remaining(reset_unix: u64, interval_days: u32, now_unix: u64) -> u32 {
    if reset_unix == 0 {
        return interval_days;
    }
    let elapsed_days = now_unix.saturating_sub(reset_unix) / 86_400;
    interval_days.saturating_sub(elapsed_days as u32)
}

#[derive(Clone)]
pub struct SharedState {
    pub state: Arc<RwLock<FeederState>>,
    pub events: broadcast::Sender<StateEvent>,
    pub logs: LogRing,
    pub tz: Arc<PosixTz>,
    pub config: Arc<Config>,
    pub config_path: PathBuf,
    pub config_write_lock: Arc<tokio::sync::Mutex<()>>,
    pub camera_cfg: Arc<RwLock<CameraConfig>>,
    pub camera_reload: watch::Sender<CameraConfig>,
    pub rtsp_shutdown: watch::Sender<bool>,
    pub separate_active_encoders: Arc<AtomicUsize>,
    pub separate_encoder_alive: Arc<AtomicBool>,
}

impl SharedState {
    pub fn new(config: Arc<Config>, persisted: &PersistedState, logs: LogRing) -> Self {
        let tz = Arc::new(PosixTz::parse(&config.posix_tz).unwrap_or_else(|_| PosixTz::default()));
        let initial = FeederState::from_config_and_persisted(&config, persisted, &tz);
        let (events, _) = broadcast::channel(64);
        let (camera_reload, _) = watch::channel(config.camera.clone());
        let (rtsp_shutdown, _) = watch::channel(false);
        let camera_cfg = Arc::new(RwLock::new(config.camera.clone()));
        Self {
            state: Arc::new(RwLock::new(initial)),
            events,
            logs,
            tz,
            config,
            config_path: PathBuf::from(DEFAULT_CONFIG_PATH),
            config_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            camera_cfg,
            camera_reload,
            rtsp_shutdown,
            separate_active_encoders: Arc::new(AtomicUsize::new(0)),
            separate_encoder_alive: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = path;
        self
    }

    pub fn separate_active(&self) -> bool {
        self.separate_active_encoders.load(Ordering::Acquire) > 0
    }

    pub async fn refresh_rtsp_probe(&self) {
        let cam_cfg = self.camera_cfg.read().await.clone();
        let stitched_port = self.config.rtsp_port;
        let sep_port = cam_cfg.separate_rtsp_port;
        let mode = cam_cfg.stream_mode;
        let probe = tokio::task::spawn_blocking(move || {
            sysinfo::probe_rtsp_for_mode(stitched_port, sep_port, mode)
        })
        .await
        .unwrap_or_default();
        let sep_active = self.separate_active();
        let changed = {
            let mut st = self.state.write().await;
            if st.camera.stream_mode == mode && st.camera.separate_rtsp_port == sep_port {
                let prev = (
                    st.camera.rtsp_online,
                    st.camera.stitched_online,
                    st.camera.separate_online,
                );
                st.sysinfo.rtsp_online = probe.rtsp_online;
                st.sysinfo.stitched_online = probe.stitched_online;
                st.sysinfo.separate_online = probe.separate_online;
                st.camera = CameraInfo::build(
                    st.sysinfo.ip_address.as_deref(),
                    stitched_port,
                    probe,
                    &cam_cfg,
                    sep_active,
                );
                prev != (
                    probe.rtsp_online,
                    probe.stitched_online,
                    probe.separate_online,
                )
            } else {
                false
            }
        };
        if changed {
            self.emit(StateEvent::StateUpdated);
        }
    }

    pub fn emit(&self, ev: StateEvent) {
        let _ = self.events.send(ev);
    }

    pub async fn persist(&self) -> Result<(), String> {
        let persisted = self.state.read().await.to_persisted();
        persisted.save_atomic(&self.config.state_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(today_key: &str, today_portions: u32, pet_visits: u32) -> FeederState {
        let cfg = Config::default();
        let persisted = PersistedState::default();
        let tz = PosixTz::default();
        let mut st = FeederState::from_config_and_persisted(&cfg, &persisted, &tz);
        st.today_key = today_key.to_string();
        st.today_portions = today_portions;
        st.detection.pet_visits_today = pet_visits;
        st
    }

    #[test]
    fn date_rollover_ignores_backward_and_same_date() {
        let mut st = test_state("2026-12-30", 5, 3);

        st.maybe_rollover_date("2026-12-30".to_string());
        assert_eq!(st.today_key, "2026-12-30");
        assert_eq!(st.today_portions, 5);
        assert_eq!(st.detection.pet_visits_today, 3);

        // Yesterday.
        st.maybe_rollover_date("2026-12-29".to_string());
        assert_eq!(st.today_key, "2026-12-30");
        assert_eq!(st.today_portions, 5);
        assert_eq!(st.detection.pet_visits_today, 3);

        // Stale RTC / Unix epoch jump.
        st.maybe_rollover_date("1970-01-01".to_string());
        assert_eq!(st.today_key, "2026-12-30");
        assert_eq!(st.today_portions, 5);
        assert_eq!(st.detection.pet_visits_today, 3);
    }

    #[test]
    fn date_rollover_resets_on_forward_date_and_sets_when_empty() {
        let mut st = test_state("", 2, 1);
        st.maybe_rollover_date("2026-12-30".to_string());
        assert_eq!(st.today_key, "2026-12-30");
        assert_eq!(st.today_portions, 2);
        assert_eq!(st.detection.pet_visits_today, 1);

        st.maybe_rollover_date("2026-12-31".to_string());
        assert_eq!(st.today_key, "2026-12-31");
        assert_eq!(st.today_portions, 0);
        assert_eq!(st.detection.pet_visits_today, 0);
    }
}
