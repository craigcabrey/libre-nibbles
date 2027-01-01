use std::convert::Infallible;
use std::io::{self, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;
use tracing::{info, warn};

use crate::camera::{CameraInfo, STITCHED_CODEC};
use crate::config::{Config, StreamMode, VideoCodec};
use crate::mcu::dp::{self as mcu_dp, DpWireType, MealSlot};
use crate::mcu::{CommandHandle, FeedOutcome};
use crate::mqtt::trigger_system_reboot;
use crate::ntp;
use crate::state::{SharedState, StateEvent, WifiMode};
use crate::sysinfo;
use crate::update::sd::SdHealth;
use crate::update::verify::{normalize_sha256_hex, sha256_bytes, to_hex};
use crate::update::{
    backup, check_root_integrity, clear_quarantine, promote, sd, UpdateManager, UpdateState,
};
use crate::wifi::{validate_connect_params, WifiHandle};

static INDEX_HTML_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/index.html.gz"));
const BACKUP_STREAM_CHUNK: usize = 16 * 1024;

#[derive(Clone)]
pub struct AppContext {
    pub shared: SharedState,
    pub mcu: CommandHandle,
    pub wifi: WifiHandle,
    pub update: UpdateManager,
}

pub async fn serve_index() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_ENCODING, "gzip"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX_HTML_GZ,
    )
        .into_response()
}

pub async fn get_status(State(ctx): State<AppContext>) -> impl IntoResponse {
    let st = ctx.shared.state.read().await.clone();
    let now_u = ntp::now_unix_secs();
    let cooldown_remaining_secs = st.cooldown_remaining_secs(now_u);
    Json(json!({
        "status": st,
        "cooldown_remaining_secs": cooldown_remaining_secs,
    }))
}

pub async fn get_health(State(ctx): State<AppContext>) -> Response {
    let st = ctx.shared.state.read().await;
    let now_u = ntp::now_unix_secs();
    let mcu_heartbeat_age_secs = st
        .mcu_last_heartbeat_unix
        .map(|ts| now_u.saturating_sub(ts));
    let ntp_synced = st.ntp_last_sync_unix.is_some() || now_u >= 1_767_225_600;
    let mqtt_enabled = ctx.shared.config.mqtt.enabled;
    let healthy = st.mcu_connected && st.camera.rtsp_online && !st.fault_active;
    let code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let status = if healthy { "ok" } else { "degraded" };
    (
        code,
        Json(json!({
            "healthy": healthy,
            "status": status,
            "binary_source": st.binary_source,
            "sd_fallback_active": st.sd_fallback_active,
            "checks": {
                "mcu_connected": st.mcu_connected,
                "mcu_heartbeat_age_secs": mcu_heartbeat_age_secs,
                "rtsp_online": st.camera.rtsp_online,
                "sepcam_ipc_connected": st.detection.ipc_connected,
                "ntp_synced": ntp_synced,
                "mqtt_enabled": mqtt_enabled,
                "mqtt_connected": st.mqtt_connected,
                "fault_active": st.fault_active,
                "low_food": st.low_food,
                "food_jam": st.food_jam,
                "schedule_verified": st.meal_plan_verified,
            },
            "faults": st.faults,
            "fault_bitmap": format!("0x{:02x}", st.fault_bitmap),
            "uptime_secs": st.sysinfo.uptime_secs,
            "mem_available_kb": st.sysinfo.mem_available_kb,
            "rss_kb": st.sysinfo.rss_kb,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct FeedRequest {
    pub portions: Option<u8>,
    #[serde(default)]
    pub force: bool,
}

pub async fn post_feed(State(ctx): State<AppContext>, body: Option<Json<FeedRequest>>) -> Response {
    let req = body.map(|b| b.0).unwrap_or(FeedRequest {
        portions: None,
        force: false,
    });
    let default_p = ctx.shared.state.read().await.default_portions;
    let portions = req.portions.unwrap_or(default_p);

    match ctx.mcu.feed(portions, "web", req.force).await {
        FeedOutcome::Dispatched { portions } => (
            StatusCode::OK,
            Json(json!({ "ok": true, "portions": portions, "forced": req.force })),
        )
            .into_response(),
        FeedOutcome::Cooldown { retry_after_secs } => (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after_secs.to_string())],
            Json(json!({
                "ok": false,
                "error": "feed cooldown active",
                "retry_after_secs": retry_after_secs,
            })),
        )
            .into_response(),
        FeedOutcome::InvalidPortions { requested, max } => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!("portions {requested} out of range 1..={max}"),
            })),
        )
            .into_response(),
        FeedOutcome::TransportError(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_schedule(State(ctx): State<AppContext>) -> impl IntoResponse {
    let st = ctx.shared.state.read().await;
    Json(json!({
        "raw_hex": st.meal_plan_raw_hex,
        "verified": st.meal_plan_verified,
        "slots": st.meal_plan_slots,
        "labels": st.schedule_labels,
        "format_note": "Stored on the feeder MCU — runs even without Wi-Fi or AC power.",
    }))
}

#[derive(Debug, Deserialize)]
pub struct PutScheduleRequest {
    pub raw_hex: Option<String>,
    pub slots: Option<Vec<MealSlot>>,
    pub labels: Option<Vec<String>>,
}

pub async fn put_schedule(
    State(ctx): State<AppContext>,
    Json(req): Json<PutScheduleRequest>,
) -> Response {
    let res = if let Some(hex) = req.raw_hex {
        match mcu_dp::decode_hex(&hex) {
            Some(bytes) => ctx.mcu.write_meal_plan_raw(bytes).await,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "invalid hex string" })),
                )
                    .into_response();
            }
        }
    } else if let Some(slots) = req.slots {
        ctx.mcu.write_meal_plan_slots(slots).await
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "provide either 'raw_hex' or 'slots'" })),
        )
            .into_response();
    };

    match res {
        Ok(()) => {
            if let Some(labels) = req.labels {
                let cleaned: Vec<String> = labels
                    .into_iter()
                    .map(|s| s.trim().chars().take(64).collect())
                    .collect();
                ctx.shared.state.write().await.schedule_labels = cleaned;
                if let Err(e) = ctx.shared.persist().await {
                    warn!(error = %e, "failed to persist schedule labels");
                }
                ctx.shared.emit(StateEvent::ScheduleUpdated);
            }
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "message": "meal plan sent; awaiting MCU echo verification" })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct PatchSettingsRequest {
    pub default_portions: Option<u8>,
    pub indicator_led: Option<bool>,
    pub feed_cooldown_secs: Option<u64>,
    pub desiccant_interval_days: Option<u32>,
}

pub async fn patch_settings(
    State(ctx): State<AppContext>,
    Json(req): Json<PatchSettingsRequest>,
) -> Response {
    let max_p = ctx.shared.config.max_portions;
    if let Some(p) = req.default_portions {
        if p == 0 || p > max_p {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "error": format!("default_portions must be 1..={max_p}"),
                })),
            )
                .into_response();
        }
    }
    if let Some(on) = req.indicator_led {
        if let Err(e) = ctx.mcu.set_indicator_led(on).await {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    }
    {
        let mut st = ctx.shared.state.write().await;
        if let Some(p) = req.default_portions {
            st.default_portions = p;
        }
        if let Some(cd) = req.feed_cooldown_secs {
            st.feed_cooldown_secs = cd;
        }
        if let Some(days) = req.desiccant_interval_days {
            if days > 0 {
                st.desiccant_interval_days = days;
                st.desiccant_days_remaining = crate::state::compute_desiccant_days_remaining(
                    st.desiccant_reset_unix,
                    days,
                    ntp::now_unix_secs(),
                );
            }
        }
    }
    if let Err(e) = ctx.shared.persist().await {
        warn!(error = %e, "failed to persist settings");
    }
    ctx.shared.emit(StateEvent::StateUpdated);
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

pub async fn get_camera_config(State(ctx): State<AppContext>) -> impl IntoResponse {
    let camera_config = ctx.shared.camera_cfg.read().await.clone();
    let camera = ctx.shared.state.read().await.camera.clone();
    Json(json!({
        "camera_config": camera_config,
        "stitched_codec": STITCHED_CODEC,
        "camera": camera,
        "live_reload": true,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct PatchCameraConfigRequest {
    pub stream_mode: Option<StreamMode>,
    pub separate_codec: Option<VideoCodec>,
    pub separate_rtsp_port: Option<u16>,
    pub separate_bitrate_kbps: Option<u32>,
    pub separate_fps: Option<u8>,
    pub separate_gop: Option<u16>,
}

pub async fn patch_camera_config(
    State(ctx): State<AppContext>,
    Json(req): Json<PatchCameraConfigRequest>,
) -> Response {
    if let Some(port) = req.separate_rtsp_port {
        if port == 0 {
            return json_error(
                StatusCode::BAD_REQUEST,
                "separate_rtsp_port must be 1..=65535",
            );
        }
        if ctx.shared.config.is_reserved_separate_rtsp_port(port) {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "separate_rtsp_port {port} is reserved or conflicts with existing service port"
                ),
            );
        }
    }
    if let Some(bitrate) = req.separate_bitrate_kbps {
        if !(256..=4096).contains(&bitrate) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "separate_bitrate_kbps must be 256..=4096",
            );
        }
    }
    if let Some(fps) = req.separate_fps {
        if !(5..=30).contains(&fps) {
            return json_error(StatusCode::BAD_REQUEST, "separate_fps must be 5..=30");
        }
    }
    if let Some(gop) = req.separate_gop {
        if !(5..=120).contains(&gop) {
            return json_error(StatusCode::BAD_REQUEST, "separate_gop must be 5..=120");
        }
    }

    let _write_guard = ctx.shared.config_write_lock.lock().await;

    // Load current disk config (fail closed on any error other than NotFound).
    let load_path = ctx.shared.config_path.clone();
    let fallback_cfg = (*ctx.shared.config).clone();
    let mut disk_cfg =
        match tokio::task::spawn_blocking(move || match std::fs::metadata(&load_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(fallback_cfg),
            _ => Config::load(&load_path),
        })
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to load config.toml: {e}"),
                );
            }
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("config load task failed: {e}"),
                );
            }
        };

    let mut new_cam_cfg = ctx.shared.camera_cfg.read().await.clone();
    if let Some(mode) = req.stream_mode {
        new_cam_cfg.stream_mode = mode;
    }
    if let Some(codec) = req.separate_codec {
        new_cam_cfg.separate_codec = codec;
    }
    if let Some(port) = req.separate_rtsp_port {
        if disk_cfg.is_reserved_separate_rtsp_port(port) {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "separate_rtsp_port {port} is reserved or conflicts with existing service port"
                ),
            );
        }
        new_cam_cfg.separate_rtsp_port = port;
    }
    if let Some(bitrate) = req.separate_bitrate_kbps {
        new_cam_cfg.separate_bitrate_kbps = bitrate;
    }
    if let Some(fps) = req.separate_fps {
        new_cam_cfg.separate_fps = fps;
    }
    if let Some(gop) = req.separate_gop {
        new_cam_cfg.separate_gop = gop;
    }

    // Persist full Config atomically off the async runtime thread.
    disk_cfg.camera = new_cam_cfg.clone();
    disk_cfg.clamp();
    let new_cam_cfg = disk_cfg.camera.clone();
    let save_path = ctx.shared.config_path.clone();
    match tokio::task::spawn_blocking(move || disk_cfg.save_atomic(&save_path)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to persist config.toml: {e}"),
            );
        }
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("config save task failed: {e}"),
            );
        }
    }

    *ctx.shared.camera_cfg.write().await = new_cam_cfg.clone();
    let _ = ctx.shared.camera_reload.send(new_cam_cfg.clone());

    let stitched_port = ctx.shared.config.rtsp_port;
    let sep_port = new_cam_cfg.separate_rtsp_port;
    let stream_mode = new_cam_cfg.stream_mode;
    let probe = tokio::task::spawn_blocking(move || {
        sysinfo::probe_rtsp_for_mode(stitched_port, sep_port, stream_mode)
    })
    .await
    .unwrap_or_default();

    let camera = {
        let mut st = ctx.shared.state.write().await;
        st.sysinfo.rtsp_online = probe.rtsp_online;
        st.sysinfo.stitched_online = probe.stitched_online;
        st.sysinfo.separate_online = probe.separate_online;
        let sep_active = ctx.shared.separate_active();
        let cam = CameraInfo::build(
            st.sysinfo.ip_address.as_deref(),
            stitched_port,
            probe,
            &new_cam_cfg,
            sep_active,
        );
        st.camera = cam.clone();
        cam
    };
    ctx.shared.emit(StateEvent::StateUpdated);

    info!(
        mode = ?new_cam_cfg.stream_mode,
        codec = new_cam_cfg.separate_codec.as_str(),
        port = new_cam_cfg.separate_rtsp_port,
        bitrate_kbps = new_cam_cfg.separate_bitrate_kbps,
        fps = new_cam_cfg.separate_fps,
        gop = new_cam_cfg.separate_gop,
        "camera streaming config updated"
    );

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "camera_config": new_cam_cfg,
            "stitched_codec": STITCHED_CODEC,
            "camera": camera,
            "live_reload": true,
        })),
    )
        .into_response()
}

pub async fn post_desiccant_reset(State(ctx): State<AppContext>) -> Response {
    let now_u = ntp::now_unix_secs();
    {
        let mut st = ctx.shared.state.write().await;
        st.desiccant_reset_unix = now_u;
        st.desiccant_days_remaining = st.desiccant_interval_days;
    }
    if let Err(e) = ctx.shared.persist().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response();
    }
    ctx.shared.emit(StateEvent::StateUpdated);
    info!("desiccant timer reset via web API");
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "reset_unix": now_u })),
    )
        .into_response()
}

pub async fn get_history(State(ctx): State<AppContext>) -> impl IntoResponse {
    let st = ctx.shared.state.read().await;
    let items: Vec<_> = st.history.iter().rev().cloned().collect();
    Json(json!({ "history": items }))
}

struct BroadcastEventStream {
    rx: Receiver<StateEvent>,
}

impl Stream for BroadcastEventStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.rx.try_recv() {
                Ok(StateEvent::UpdateProgress(json)) => {
                    return Poll::Ready(Some(Ok(Event::default()
                        .event("update_progress")
                        .data(json))));
                }
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                    return Poll::Ready(Some(Ok(Event::default().data(data))));
                }
                Err(TryRecvError::Lagged(_)) => continue,
                Err(TryRecvError::Closed) => return Poll::Ready(None),
                Err(TryRecvError::Empty) => {
                    // Yield pending; Axum keepalive keeps connection alive and we poll again
                    // via a short waker timer to stay zero-extra-crate.
                    let waker = cx.waker().clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        waker.wake();
                    });
                    return Poll::Pending;
                }
            }
        }
    }
}

pub async fn get_events(
    State(ctx): State<AppContext>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = ctx.shared.events.subscribe();
    let stream = BroadcastEventStream { rx };
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

pub async fn get_raw_dps(State(ctx): State<AppContext>) -> impl IntoResponse {
    let st = ctx.shared.state.read().await;
    let dps: Vec<_> = st.raw_dps.values().cloned().collect();
    Json(json!({ "dps": dps }))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RawDpRequest {
    pub dp_id: u8,
    pub wire_type: u8,
    pub value_hex: String,
}

pub async fn post_raw_dp(State(ctx): State<AppContext>, Json(req): Json<RawDpRequest>) -> Response {
    let Some(wire_type) = DpWireType::from_byte(req.wire_type) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "wire_type must be 0..=5" })),
        )
            .into_response();
    };
    let Some(value) = mcu_dp::decode_hex(&req.value_hex) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid value_hex" })),
        )
            .into_response();
    };
    match ctx.mcu.send_raw_dp(req.dp_id, wire_type, value).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

pub async fn get_logs(State(ctx): State<AppContext>) -> impl IntoResponse {
    let entries = ctx.shared.logs.snapshot();
    Json(json!({ "logs": entries }))
}

pub async fn post_reboot() -> impl IntoResponse {
    warn!("system reboot requested via web API");
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger_system_reboot();
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "message": "rebooting" })),
    )
}

pub async fn get_wifi_status(State(ctx): State<AppContext>) -> impl IntoResponse {
    let wifi = ctx.shared.state.read().await.wifi.clone();
    Json(json!({
        "enabled": ctx.shared.config.wifi.enabled,
        "wifi": wifi,
    }))
}

pub async fn post_wifi_scan(State(ctx): State<AppContext>) -> Response {
    match ctx.wifi.scan().await {
        Ok(networks) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "networks": networks })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct WifiConnectRequest {
    pub ssid: String,
    pub psk: Option<String>,
}

pub async fn post_wifi_connect(
    State(ctx): State<AppContext>,
    Json(req): Json<WifiConnectRequest>,
) -> Response {
    let (ssid, psk) = match validate_connect_params(&req.ssid, req.psk.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    };
    match ctx.wifi.connect(ssid, psk).await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "status": "connecting" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

pub async fn post_wifi_ap_mode(State(ctx): State<AppContext>) -> Response {
    match ctx.wifi.enter_ap_mode("web UI request").await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "status": "entering_ap_mode" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": e })),
        )
            .into_response(),
    }
}

pub async fn captive_probe(State(ctx): State<AppContext>) -> Response {
    let (mode, ap_ip) = {
        let st = ctx.shared.state.read().await;
        (st.wifi.mode, st.wifi.ap_ip.clone())
    };
    if mode == WifiMode::ApRescue {
        let location = format!("http://{ap_ip}/#wifi");
        (
            StatusCode::FOUND,
            [
                (header::LOCATION, location),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
        )
            .into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

// --- Software Update API (Tier 1 SD & Tier 2 mtd4) ---

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn header_bool(headers: &HeaderMap, name: &str) -> bool {
    matches!(
        header_str(headers, name)
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": msg.into() }))).into_response()
}

fn map_update_err(code: u16, msg: String) -> Response {
    let mapped = if code == 409
        && (msg.starts_with("no verified flash backup")
            || msg.starts_with("root integrity check failed")
            || msg.starts_with("no staged SD binary")
            || msg.starts_with("staged binary integrity failed")
            || msg.starts_with("no valid previous SD checksum")
            || msg.starts_with("previous SD binary failed"))
    {
        StatusCode::PRECONDITION_FAILED
    } else {
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    };
    json_error(mapped, msg)
}

fn map_sd_unhealthy(sd_status: &sd::SdStatus) -> Response {
    (
        StatusCode::PRECONDITION_FAILED,
        Json(json!({
            "ok": false,
            "error": sd_status.message,
            "sd_health": sd_status.health,
        })),
    )
        .into_response()
}

fn check_lock_free(mgr: &UpdateManager) -> Option<Response> {
    if mgr.try_lock().is_none() {
        Some(json_error(
            StatusCode::CONFLICT,
            "another update operation is already in progress",
        ))
    } else {
        None
    }
}

struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(BACKUP_STREAM_CHUNK),
        }
    }

    fn send_bytes(&mut self, bytes: Bytes) -> io::Result<()> {
        self.tx
            .blocking_send(Ok(bytes))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client disconnected"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            if self.buf.is_empty() && rest.len() >= BACKUP_STREAM_CHUNK {
                self.send_bytes(Bytes::copy_from_slice(&rest[..BACKUP_STREAM_CHUNK]))?;
                rest = &rest[BACKUP_STREAM_CHUNK..];
            } else {
                let space = BACKUP_STREAM_CHUNK - self.buf.len();
                let take = space.min(rest.len());
                self.buf.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if self.buf.len() == BACKUP_STREAM_CHUNK {
                    let full =
                        std::mem::replace(&mut self.buf, Vec::with_capacity(BACKUP_STREAM_CHUNK));
                    self.send_bytes(Bytes::from(full))?;
                }
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let tail = std::mem::replace(&mut self.buf, Vec::with_capacity(BACKUP_STREAM_CHUNK));
            self.send_bytes(Bytes::from(tail))?;
        }
        Ok(())
    }
}

struct ReceiverStream<T> {
    rx: tokio::sync::mpsc::Receiver<T>,
}

impl<T> Stream for ReceiverStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

pub async fn get_update_status(State(ctx): State<AppContext>) -> Response {
    let (version, build_sha, build_timestamp, binary_source, sd_fallback_active, strict_healthy) = {
        let st = ctx.shared.state.read().await;
        (
            st.firmware_version.clone(),
            st.build_sha.clone(),
            st.build_timestamp.clone(),
            st.binary_source.clone(),
            st.sd_fallback_active,
            st.mcu_connected && st.camera.rtsp_online && !st.fault_active,
        )
    };
    let mgr = ctx.update.clone();
    let res = tokio::task::spawn_blocking(move || {
        let paths = mgr.paths();
        let status = mgr.status();
        let sd_status = sd::classify_sd(paths, sd::TIER1_MIN_FREE_BYTES);
        let latest_backup = backup::find_latest_verified_backup(paths);
        let soak_secs = if binary_source == "sd" {
            status
                .state
                .soak_started_at_unix
                .map(|started| ntp::now_unix_secs().saturating_sub(started))
                .unwrap_or(0)
        } else {
            0
        };
        let mem_kb = sysinfo::read_meminfo().2;
        let promote_readiness = promote::evaluate_promote_gates(
            paths,
            &binary_source,
            sd_fallback_active,
            strict_healthy,
            soak_secs,
            mem_kb,
            false,
        );
        let prev_sd_available = paths.sd_prev_dir.join("libre-nibbles").is_file()
            && paths.sd_prev_dir.join("libre-nibbles.sha256").is_file();
        let unsquashfs = paths.sd_tools_dir.join("unsquashfs").is_file();
        let mksquashfs = paths.sd_tools_dir.join("mksquashfs").is_file();
        let repair_disabled = paths.sd_repair_dir.join("repair.sh.disabled").is_file();
        let repair_armed = paths.sd_repair_dir.join("repair.sh").is_file();
        json!({
            "running": {
                "version": version,
                "build_sha": build_sha,
                "build_timestamp": build_timestamp,
                "binary_source": binary_source,
                "sd_fallback_active": sd_fallback_active,
                "soak_secs": soak_secs,
            },
            "sd": sd_status,
            "sd_error": status.sd_error,
            "root_integrity": status.root_integrity,
            "latest_backup": latest_backup,
            "state": status.state,
            "quarantine": status.quarantine,
            "busy": status.busy,
            "job": status.job,
            "prev_sd_available": prev_sd_available,
            "tools": {
                "unsquashfs": unsquashfs,
                "mksquashfs": mksquashfs,
                "repair_disabled": repair_disabled,
                "repair_armed": repair_armed,
            },
            "promote": promote_readiness,
        })
    })
    .await;

    match res {
        Ok(payload) => (StatusCode::OK, Json(payload)).into_response(),
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("update status task failed: {e}"),
        ),
    }
}

pub async fn post_update_sd_mount(State(ctx): State<AppContext>) -> Response {
    let Some(guard) = ctx.update.try_lock() else {
        return json_error(
            StatusCode::CONFLICT,
            "another update operation is already in progress",
        );
    };
    let paths = ctx.update.paths().clone();
    match tokio::task::spawn_blocking(move || {
        let _guard = guard;
        sd::try_mount_sd(&paths)
    })
    .await
    {
        Ok(Ok(sd_status)) => {
            (StatusCode::OK, Json(json!({ "ok": true, "sd": sd_status }))).into_response()
        }
        Ok(Err(e)) => json_error(StatusCode::PRECONDITION_FAILED, e),
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("sd mount task failed: {e}"),
        ),
    }
}

pub async fn post_update_backup(State(ctx): State<AppContext>) -> Response {
    let Some(guard) = ctx.update.try_lock() else {
        return json_error(
            StatusCode::CONFLICT,
            "another update operation is already in progress",
        );
    };

    let (version, build_sha, binary_source, mac, device_name) = {
        let st = ctx.shared.state.read().await;
        (
            st.firmware_version.clone(),
            st.build_sha.clone(),
            st.binary_source.clone(),
            st.sysinfo.mac_address.clone(),
            st.device_name.clone(),
        )
    };

    let mgr_task = ctx.update.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        mgr_task.set_job(
            "backup",
            "checking",
            Some("checking SD card and root integrity".to_string()),
        );
        let outcome = (|| {
            let paths = mgr_task.paths();
            let sd_status = sd::classify_sd(paths, sd::TIER1_MIN_FREE_BYTES);
            if sd_status.health != SdHealth::Healthy {
                return Err((StatusCode::PRECONDITION_FAILED, sd_status.message));
            }
            let root_report = check_root_integrity(paths);
            if !root_report.ok {
                let failing: Vec<&str> = root_report
                    .checks
                    .iter()
                    .filter(|c| !c.ok)
                    .map(|c| c.name)
                    .collect();
                return Err((
                    StatusCode::PRECONDITION_FAILED,
                    format!("root integrity check failed: {}", failing.join(", ")),
                ));
            }
            mgr_task.set_job(
                "backup",
                "backing_up",
                Some("dumping MTD partitions and /ext/etc".to_string()),
            );
            let summary = backup::create_backup(
                paths,
                &version,
                &build_sha,
                &binary_source,
                &mac,
                &device_name,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

            let mut st = UpdateState::load(&paths.update_state);
            st.last_backup = Some(summary.clone());
            st.save_atomic(&paths.update_state)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            Ok(summary)
        })();
        mgr_task.clear_job();
        outcome
    })
    .await;

    match res {
        Ok(Ok(summary)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "backup": summary })),
        )
            .into_response(),
        Ok(Err((code, msg))) => json_error(code, msg),
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("backup task failed: {e}"),
        ),
    }
}

pub async fn get_update_backup_download(State(ctx): State<AppContext>) -> Response {
    let paths = ctx.update.paths().clone();
    let found = tokio::task::spawn_blocking(move || {
        let backup = backup::find_latest_verified_backup(&paths);
        let sd_status = if backup.is_none() {
            Some(sd::classify_sd(&paths, sd::TIER1_MIN_FREE_BYTES))
        } else {
            None
        };
        (backup, sd_status)
    })
    .await;

    let (summary, sd_status) = match found {
        Ok(pair) => pair,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("backup lookup failed: {e}"),
            );
        }
    };

    let Some(summary) = summary else {
        if let Some(sd_st) = sd_status {
            if sd_st.health != SdHealth::Healthy {
                return map_sd_unhealthy(&sd_st);
            }
        }
        return json_error(StatusCode::NOT_FOUND, "no verified backup found on SD");
    };

    let backup_dir = PathBuf::from(&summary.dir);
    let safe_id: String = summary
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();
    let filename = format!("pf11-backup-{safe_id}.tar");
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(4);

    tokio::task::spawn_blocking(move || {
        let mut writer = ChannelWriter::new(tx.clone());
        let res = backup::write_backup_tar_to(&backup_dir, &mut writer)
            .and_then(|_| writer.flush().map_err(|e| e.to_string()));
        if let Err(err) = res {
            if !err.contains("client disconnected") {
                let _ = tx.blocking_send(Err(io::Error::other(err)));
            }
        }
    });

    let body = Body::from_stream(ReceiverStream { rx });
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-tar"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Ok(val) = header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
    {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    if let Ok(val) = header::HeaderValue::from_str(&summary.id) {
        headers.insert("x-backup-id", val);
    }
    if let Ok(val) = header::HeaderValue::from_str(&summary.mtd4_sha256) {
        headers.insert("x-backup-mtd4-sha256", val);
    }
    resp
}

pub async fn post_update_stage(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(raw_sha) = header_str(&headers, "x-expected-sha256") else {
        return json_error(StatusCode::BAD_REQUEST, "missing X-Expected-Sha256 header");
    };
    let expected_sha = match normalize_sha256_hex(raw_sha) {
        Ok(h) => h,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    if body.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "binary payload is empty");
    }
    let actual_sha = to_hex(&sha256_bytes(&body));
    if actual_sha != expected_sha {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("SHA-256 mismatch: expected {expected_sha}, got {actual_sha}"),
        );
    }

    if let Some(resp) = check_lock_free(&ctx.update) {
        return resp;
    }

    let paths = ctx.update.paths().clone();
    let sd_status = match tokio::task::spawn_blocking(move || {
        sd::classify_sd(&paths, sd::TIER1_MIN_FREE_BYTES)
    })
    .await
    {
        Ok(st) => st,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("SD check task failed: {e}"),
            );
        }
    };
    if sd_status.health != SdHealth::Healthy {
        return map_sd_unhealthy(&sd_status);
    }

    let target_version = header_str(&headers, "x-target-version").map(str::to_string);
    let clear_q = header_bool(&headers, "x-clear-quarantine");

    match promote::stage_binary(
        &ctx.update,
        &body,
        &expected_sha,
        target_version.as_deref(),
        clear_q,
    )
    .await
    {
        Ok(info) => (StatusCode::OK, Json(json!({ "ok": true, "staged": info }))).into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}

pub async fn post_update_apply(State(ctx): State<AppContext>) -> Response {
    if let Some(resp) = check_lock_free(&ctx.update) {
        return resp;
    }
    let paths = ctx.update.paths().clone();
    let sd_status = match tokio::task::spawn_blocking(move || {
        sd::classify_sd(&paths, sd::TIER1_MIN_FREE_BYTES)
    })
    .await
    {
        Ok(st) => st,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("SD check task failed: {e}"),
            );
        }
    };
    if sd_status.health != SdHealth::Healthy {
        return map_sd_unhealthy(&sd_status);
    }

    match promote::apply_staged(&ctx.update).await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "message": "applying staged SD binary and restarting" })),
        )
            .into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}

#[derive(Debug, Deserialize)]
pub struct RollbackRequest {
    pub target: String,
}

pub async fn post_update_rollback(
    State(ctx): State<AppContext>,
    Json(req): Json<RollbackRequest>,
) -> Response {
    let target = req.target.trim();
    if target != "prev_sd" && target != "flash" {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid rollback target '{target}' (expected 'prev_sd' or 'flash')"),
        );
    }
    if target == "prev_sd" {
        if let Some(resp) = check_lock_free(&ctx.update) {
            return resp;
        }
        let paths = ctx.update.paths().clone();
        let sd_status = match tokio::task::spawn_blocking(move || {
            sd::classify_sd(&paths, sd::TIER1_MIN_FREE_BYTES)
        })
        .await
        {
            Ok(st) => st,
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("SD check task failed: {e}"),
                );
            }
        };
        if sd_status.health != SdHealth::Healthy {
            return map_sd_unhealthy(&sd_status);
        }
    }

    match promote::rollback(&ctx.update, target).await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "target": target,
                "message": format!("rolling back to {target} and restarting"),
            })),
        )
            .into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ClearQuarantineRequest {
    pub sha256: Option<String>,
}

pub async fn post_update_quarantine_clear(State(ctx): State<AppContext>, body: Bytes) -> Response {
    let req: ClearQuarantineRequest = if body.is_empty() {
        ClearQuarantineRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        }
    };

    let target = match req.sha256.as_deref() {
        Some(raw) => match normalize_sha256_hex(raw) {
            Ok(h) => Some(h),
            Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
        },
        None => None,
    };

    let Some(guard) = ctx.update.try_lock() else {
        return json_error(
            StatusCode::CONFLICT,
            "another update operation is already in progress",
        );
    };

    let q_path = ctx.update.paths().quarantine_file.clone();
    match tokio::task::spawn_blocking(move || {
        let _guard = guard;
        clear_quarantine(&q_path, target.as_deref())
    })
    .await
    {
        Ok(Ok(removed)) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "removed": removed })),
        )
            .into_response(),
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, e),
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("quarantine clear task failed: {e}"),
        ),
    }
}

pub async fn post_update_tools(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(tool_name) = header_str(&headers, "x-tool-name").map(str::to_string) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "missing X-Tool-Name header (expected 'unsquashfs' or 'mksquashfs')",
        );
    };
    if tool_name != "unsquashfs" && tool_name != "mksquashfs" {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("invalid tool name '{tool_name}' (expected 'unsquashfs' or 'mksquashfs')"),
        );
    }
    let Some(raw_sha) = header_str(&headers, "x-expected-sha256") else {
        return json_error(StatusCode::BAD_REQUEST, "missing X-Expected-Sha256 header");
    };
    let expected_sha = match normalize_sha256_hex(raw_sha) {
        Ok(h) => h,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    if body.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "tool payload is empty");
    }

    if let Some(resp) = check_lock_free(&ctx.update) {
        return resp;
    }
    let paths = ctx.update.paths().clone();
    let sd_status = match tokio::task::spawn_blocking(move || {
        sd::classify_sd(&paths, sd::TIER1_MIN_FREE_BYTES)
    })
    .await
    {
        Ok(st) => st,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("SD check task failed: {e}"),
            );
        }
    };
    if sd_status.health != SdHealth::Healthy {
        return map_sd_unhealthy(&sd_status);
    }

    match promote::stage_tool(&ctx.update, &tool_name, &body, &expected_sha).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "tool": tool_name, "sha256": expected_sha })),
        )
            .into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PromoteRequest {
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub allow_short_soak: bool,
}

pub async fn post_update_promote(State(ctx): State<AppContext>, body: Bytes) -> Response {
    let req: PromoteRequest = if body.is_empty() {
        PromoteRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        }
    };
    match promote::promote_on_device(&ctx.update, req.confirm, req.allow_short_soak).await {
        Ok(flash) => (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "flash": flash })),
        )
            .into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}

pub async fn post_update_promote_upload(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(raw_sha) = header_str(&headers, "x-expected-sha256") else {
        return json_error(StatusCode::BAD_REQUEST, "missing X-Expected-Sha256 header");
    };
    let expected_sha = match normalize_sha256_hex(raw_sha) {
        Ok(h) => h,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let confirm = header_bool(&headers, "x-confirm");
    if !confirm {
        return json_error(
            StatusCode::PRECONDITION_FAILED,
            "promotion requires explicit X-Confirm: true header",
        );
    }
    let allow_short_soak = header_bool(&headers, "x-allow-short-soak");

    match promote::promote_uploaded_mtd4(
        &ctx.update,
        &body,
        &expected_sha,
        confirm,
        allow_short_soak,
    )
    .await
    {
        Ok(flash) => (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "flash": flash })),
        )
            .into_response(),
        Err((code, msg)) => map_update_err(code, msg),
    }
}
