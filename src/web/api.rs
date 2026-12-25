use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;
use tracing::{info, warn};

use crate::mcu::dp::{self as mcu_dp, DpWireType, MealSlot};
use crate::mcu::{CommandHandle, FeedOutcome};
use crate::mqtt::trigger_system_reboot;
use crate::ntp;
use crate::state::{SharedState, StateEvent, WifiMode};
use crate::wifi::{validate_connect_params, WifiHandle};

static INDEX_HTML_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/index.html.gz"));

#[derive(Clone)]
pub struct AppContext {
    pub shared: SharedState,
    pub mcu: CommandHandle,
    pub wifi: WifiHandle,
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
