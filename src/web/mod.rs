pub mod api;

use axum::routing::{get, patch, post};
use axum::Router;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::mcu::CommandHandle;
use crate::state::SharedState;
use crate::wifi::WifiHandle;

use self::api::AppContext;

pub fn build_router(shared: SharedState, mcu: CommandHandle, wifi: WifiHandle) -> Router {
    let ctx = AppContext { shared, mcu, wifi };
    Router::new()
        .route("/", get(api::serve_index))
        .route("/health", get(api::get_health))
        .route("/healthz", get(api::get_health))
        .route("/api/v1/status", get(api::get_status))
        .route("/api/v1/feed", post(api::post_feed))
        .route(
            "/api/v1/schedule",
            get(api::get_schedule).put(api::put_schedule),
        )
        .route("/api/v1/settings", patch(api::patch_settings))
        .route("/api/v1/desiccant/reset", post(api::post_desiccant_reset))
        .route("/api/v1/history", get(api::get_history))
        .route("/api/v1/events", get(api::get_events))
        .route(
            "/api/v1/dp/raw",
            get(api::get_raw_dps).post(api::post_raw_dp),
        )
        .route("/api/v1/system/logs", get(api::get_logs))
        .route("/api/v1/system/reboot", post(api::post_reboot))
        .route("/api/v1/wifi/status", get(api::get_wifi_status))
        .route("/api/v1/wifi/scan", post(api::post_wifi_scan))
        .route("/api/v1/wifi/connect", post(api::post_wifi_connect))
        .route("/api/v1/wifi/ap-mode", post(api::post_wifi_ap_mode))
        .route("/generate_204", get(api::captive_probe))
        .route("/gen_204", get(api::captive_probe))
        .route("/hotspot-detect.html", get(api::captive_probe))
        .route("/library/test/success.html", get(api::captive_probe))
        .route("/connecttest.txt", get(api::captive_probe))
        .route("/ncsi.txt", get(api::captive_probe))
        .route("/redirect", get(api::captive_probe))
        .fallback(api::captive_probe)
        .with_state(ctx)
}

pub async fn run_http(shared: SharedState, mcu: CommandHandle, wifi: WifiHandle) {
    let bind = format!("{}:{}", shared.config.http_bind, shared.config.http_port);
    let listener = match TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            error!(addr = %bind, error = %e, "failed to bind HTTP server");
            return;
        }
    };
    info!(addr = %bind, "HTTP server listening");
    let app = build_router(shared, mcu, wifi);
    if let Err(e) = axum::serve(listener, app).await {
        error!(error = %e, "HTTP server stopped with error");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, PersistedState};
    use crate::mcu::FeedOutcome;
    use crate::mcu::McuCommand;
    use crate::state::LogRing;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tower::ServiceExt;

    fn spawn_mock_mcu(shared: SharedState) -> CommandHandle {
        let (tx, mut rx) = mpsc::channel::<McuCommand>(16);
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    McuCommand::Feed {
                        portions,
                        force,
                        reply,
                        ..
                    } => {
                        let now_u = crate::ntp::now_unix_secs();
                        let rem = shared.state.read().await.cooldown_remaining_secs(now_u);
                        if !force && rem > 0 {
                            let _ = reply.send(FeedOutcome::Cooldown {
                                retry_after_secs: rem,
                            });
                        } else if portions == 0 || portions > shared.config.max_portions {
                            let _ = reply.send(FeedOutcome::InvalidPortions {
                                requested: portions,
                                max: shared.config.max_portions,
                            });
                        } else {
                            shared
                                .state
                                .write()
                                .await
                                .record_feed(portions, "web", None, &shared.tz);
                            let _ = reply.send(FeedOutcome::Dispatched { portions });
                        }
                    }
                    McuCommand::SetIndicatorLed { on, reply } => {
                        shared.state.write().await.indicator_led = on;
                        let _ = reply.send(Ok(()));
                    }
                    McuCommand::WriteMealPlanRaw { reply, .. }
                    | McuCommand::WriteMealPlanSlots { reply, .. }
                    | McuCommand::PlayAudio { reply, .. }
                    | McuCommand::RawDp { reply, .. }
                    | McuCommand::QueryAll { reply }
                    | McuCommand::SyncTimeNow { reply } => {
                        let _ = reply.send(Ok(()));
                    }
                    McuCommand::NotifyWifiStatus { .. } => {}
                }
            }
        });
        CommandHandle::new(tx)
    }

    fn spawn_mock_wifi() -> (WifiHandle, Arc<tokio::sync::Mutex<Vec<String>>>) {
        let (tx, mut rx) = mpsc::channel::<crate::wifi::WifiCommand>(16);
        let log = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let log_clone = log.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    crate::wifi::WifiCommand::EnterApMode { reason } => {
                        log_clone.lock().await.push(format!("ap:{reason}"));
                    }
                    crate::wifi::WifiCommand::Scan { reply } => {
                        let _ = reply.send(Ok(vec![]));
                    }
                    crate::wifi::WifiCommand::Connect { ssid, .. } => {
                        log_clone.lock().await.push(format!("connect:{ssid}"));
                    }
                }
            }
        });
        (WifiHandle::new(tx), log)
    }

    #[tokio::test]
    async fn gzipped_index_and_api_feed_cooldown() {
        let cfg = Config {
            feed_cooldown_secs: 30,
            state_path: std::env::temp_dir()
                .join(format!(
                    "libre_nibbles_web_test_{}.json",
                    std::process::id()
                ))
                .display()
                .to_string(),
            ..Default::default()
        };

        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let app = build_router(shared, mcu, wifi);

        // GET / returns gzipped HTML.
        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_ENCODING], "gzip");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!bytes.is_empty());
        assert!(bytes.len() < 25 * 1024, "gzipped UI exceeds 25 KB budget");

        // GET /api/v1/status returns JSON.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // First POST /api/v1/feed succeeds.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/feed")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"portions":2}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Second POST /api/v1/feed returns 429 cooldown.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/feed")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"portions":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Force feed bypasses cooldown.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/feed")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"portions":1,"force":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let _ = std::fs::remove_file(&cfg.state_path);
    }

    #[tokio::test]
    async fn captive_portal_probe_behavior_by_wifi_mode() {
        use crate::state::WifiMode;

        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg),
            &PersistedState::from_config(&Config::default()),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let app = build_router(shared.clone(), mcu, wifi);

        let probes = [
            "/generate_204",
            "/gen_204",
            "/hotspot-detect.html",
            "/library/test/success.html",
            "/connecttest.txt",
            "/ncsi.txt",
            "/redirect",
            "/some/unknown/probe",
        ];

        // In StaConnected, all probes and unknown paths return 404.
        shared.state.write().await.wifi.mode = WifiMode::StaConnected;
        for uri in probes {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "expected 404 for {uri}"
            );
        }

        // In ApRescue, all probes and unknown paths redirect 302 to http://<ap_ip>/#wifi.
        {
            let mut st = shared.state.write().await;
            st.wifi.mode = WifiMode::ApRescue;
            st.wifi.ap_ip = "192.168.175.1".to_string();
        }
        for uri in probes {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FOUND, "expected 302 for {uri}");
            assert_eq!(
                resp.headers()[header::LOCATION],
                "http://192.168.175.1/#wifi"
            );
        }
    }

    #[tokio::test]
    async fn wifi_connect_validation_and_accepted() {
        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg),
            &PersistedState::from_config(&Config::default()),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, log) = spawn_mock_wifi();
        let app = build_router(shared, mcu, wifi);

        // Empty SSID -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/wifi/connect")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ssid":"   ","psk":"12345678"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Short PSK -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/wifi/connect")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ssid":"HomeNet","psk":"short"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Open network (empty PSK) -> 202
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/wifi/connect")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ssid":"CafeOpen","psk":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // Valid WPA2 PSK -> 202
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/wifi/connect")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"ssid":"HomeNet","psk":"supersecret123"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // AP mode trigger -> 202
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/wifi/ap-mode")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let seen = log.lock().await.clone();
        assert!(seen.contains(&"connect:CafeOpen".to_string()));
        assert!(seen.contains(&"connect:HomeNet".to_string()));
        assert!(seen.iter().any(|s| s.starts_with("ap:")));
    }

    #[tokio::test]
    async fn schedule_api_persists_labels_and_returns_clean_note() {
        let state_path = std::env::temp_dir()
            .join(format!(
                "libre_nibbles_sched_api_test_{}.json",
                std::process::id()
            ))
            .display()
            .to_string();
        let cfg = Config {
            state_path: state_path.clone(),
            ..Default::default()
        };
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let app = build_router(shared, mcu, wifi);

        let body = r#"{
            "slots": [{"days_mask": 124, "hour": 7, "minute": 30, "portions": 2, "enabled": true}],
            "labels": ["  Breakfast  "]
        }"#;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/schedule")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/schedule")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["labels"], serde_json::json!(["Breakfast"]));
        assert_eq!(
            json["format_note"],
            "Stored on the feeder MCU — runs even without Wi-Fi or AC power."
        );

        let reloaded = PersistedState::load(std::path::Path::new(&state_path), &cfg);
        assert_eq!(reloaded.schedule_labels, vec!["Breakfast".to_string()]);
        let _ = std::fs::remove_file(&state_path);
    }

    #[tokio::test]
    async fn health_endpoint_returns_200_when_healthy_and_503_when_degraded() {
        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let app = build_router(shared.clone(), mcu, wifi);

        // Initially unhealthy (mcu_connected=false, rtsp_online=false) -> 503.
        for uri in ["/health", "/healthz"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["healthy"], false);
            assert_eq!(v["status"], "degraded");
            assert_eq!(v["fault_bitmap"], "0x00");
            assert!(v.get("checks").is_some());
            assert!(v["checks"].get("mcu_connected").is_some());
            assert!(v["checks"].get("mcu_heartbeat_age_secs").is_some());
            assert!(v["checks"].get("rtsp_online").is_some());
            assert!(v["checks"].get("sepcam_ipc_connected").is_some());
            assert!(v["checks"].get("ntp_synced").is_some());
            assert!(v["checks"].get("mqtt_enabled").is_some());
            assert!(v["checks"].get("mqtt_connected").is_some());
            assert!(v["checks"].get("fault_active").is_some());
            assert!(v["checks"].get("low_food").is_some());
            assert!(v["checks"].get("food_jam").is_some());
            assert!(v.get("uptime_secs").is_some());
            assert!(v.get("mem_available_kb").is_some());
            assert!(v.get("rss_kb").is_some());
        }

        // Healthy -> 200 OK.
        {
            let mut st = shared.state.write().await;
            st.mcu_connected = true;
            st.camera.rtsp_online = true;
            st.detection.ipc_connected = true;
            st.mcu_last_heartbeat_unix = Some(crate::ntp::now_unix_secs());
            st.set_fault_bitmap(0x00);
        }
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["healthy"], true);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["checks"]["sepcam_ipc_connected"], true);

        // Active fault (food_jam | low_food = 0x03) -> 503 with named faults.
        shared.state.write().await.set_fault_bitmap(0x03);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["healthy"], false);
        assert_eq!(v["status"], "degraded");
        assert_eq!(v["fault_bitmap"], "0x03");
        assert_eq!(v["faults"], serde_json::json!(["food_jam", "low_food"]));
        assert_eq!(v["checks"]["food_jam"], true);
        assert_eq!(v["checks"]["low_food"], true);
        assert_eq!(v["checks"]["fault_active"], true);
    }
}
