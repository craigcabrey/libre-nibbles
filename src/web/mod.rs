pub mod api;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, patch, post};
use axum::Router;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::mcu::CommandHandle;
use crate::state::SharedState;
use crate::update::UpdateManager;
use crate::wifi::WifiHandle;

use self::api::AppContext;

pub fn build_router(
    shared: SharedState,
    mcu: CommandHandle,
    wifi: WifiHandle,
    update: UpdateManager,
) -> Router {
    let ctx = AppContext {
        shared,
        mcu,
        wifi,
        update,
    };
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
        .route(
            "/api/v1/camera/config",
            get(api::get_camera_config).patch(api::patch_camera_config),
        )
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
        .route("/api/v1/update/status", get(api::get_update_status))
        .route("/api/v1/update/sd/mount", post(api::post_update_sd_mount))
        .route("/api/v1/update/backup", post(api::post_update_backup))
        .route(
            "/api/v1/update/backup/download",
            get(api::get_update_backup_download),
        )
        .route(
            "/api/v1/update/stage",
            post(api::post_update_stage).layer(DefaultBodyLimit::max(3_000_000)),
        )
        .route("/api/v1/update/apply", post(api::post_update_apply))
        .route("/api/v1/update/rollback", post(api::post_update_rollback))
        .route(
            "/api/v1/update/quarantine/clear",
            post(api::post_update_quarantine_clear),
        )
        .route(
            "/api/v1/update/tools",
            post(api::post_update_tools).layer(DefaultBodyLimit::max(12_500_000)),
        )
        .route("/api/v1/update/promote", post(api::post_update_promote))
        .route(
            "/api/v1/update/promote/upload",
            post(api::post_update_promote_upload).layer(DefaultBodyLimit::max(12_500_000)),
        )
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

pub async fn run_http(
    shared: SharedState,
    mcu: CommandHandle,
    wifi: WifiHandle,
    update: UpdateManager,
) {
    let bind = format!("{}:{}", shared.config.http_bind, shared.config.http_port);
    let listener = match TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            error!(addr = %bind, error = %e, "failed to bind HTTP server");
            return;
        }
    };
    info!(addr = %bind, "HTTP server listening");
    let app = build_router(shared, mcu, wifi, update);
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

    fn make_test_update_paths(root: &std::path::Path) -> crate::update::UpdatePaths {
        let ext_dir = root.join("ext/etc/libre-nibbles");
        let sd_root = root.join("mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
        crate::update::UpdatePaths {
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

    fn make_test_update_mgr(
        shared: &SharedState,
        tag: &str,
    ) -> (UpdateManager, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "libre_nibbles_web_upd_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = make_test_update_paths(&root);
        (UpdateManager::new(paths, shared.clone()), root)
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
        let (update, tmp_root) = make_test_update_mgr(&shared, "index");
        let app = build_router(shared, mcu, wifi, update);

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
        let _ = std::fs::remove_dir_all(&tmp_root);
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
        let (update, tmp_root) = make_test_update_mgr(&shared, "captive");
        let app = build_router(shared.clone(), mcu, wifi, update);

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
        let _ = std::fs::remove_dir_all(&tmp_root);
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
        let (update, tmp_root) = make_test_update_mgr(&shared, "wifi");
        let app = build_router(shared, mcu, wifi, update);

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
        let _ = std::fs::remove_dir_all(&tmp_root);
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
        let (update, tmp_root) = make_test_update_mgr(&shared, "sched");
        let app = build_router(shared, mcu, wifi, update);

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
        let _ = std::fs::remove_dir_all(&tmp_root);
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
        let (update, tmp_root) = make_test_update_mgr(&shared, "health");
        let app = build_router(shared.clone(), mcu, wifi, update);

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
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn update_status_stage_promote_and_lock_guards() {
        use crate::update::verify::{sha256_bytes, to_hex};

        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let (update, tmp_root) = make_test_update_mgr(&shared, "api");
        let app = build_router(shared, mcu, wifi, update.clone());

        // GET /api/v1/update/status returns 200 with expected keys.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/update/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(v.get("running").is_some());
        assert!(v.get("sd").is_some());
        assert_eq!(v["sd"]["health"], "missing");
        assert!(v.get("root_integrity").is_some());
        assert!(v.get("state").is_some());
        assert!(v.get("quarantine").is_some());
        assert_eq!(v["busy"], false);
        assert_eq!(v["promote"]["ready"], false);
        assert_eq!(v["promote"]["gates"].as_array().unwrap().len(), 8);

        // POST /api/v1/update/stage rejects missing X-Expected-Sha256 (400).
        let payload = b"test-payload-bytes";
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/stage")
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Rejects invalid X-Expected-Sha256 (400).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/stage")
                    .header("x-expected-sha256", "not-hex")
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Rejects mismatched X-Expected-Sha256 (400).
        let wrong_sha = "0".repeat(64);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/stage")
                    .header("x-expected-sha256", &wrong_sha)
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Fails closed when SD missing (412).
        let good_sha = to_hex(&sha256_bytes(payload));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/stage")
                    .header("x-expected-sha256", &good_sha)
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // POST /api/v1/update/promote rejects unconfirmed (412) and unmet gates (412).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/promote")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"confirm":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/promote")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"confirm":true,"allow_short_soak":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // POST /api/v1/update/promote/upload rejects missing header (400) and unconfirmed (412).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/promote/upload")
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/promote/upload")
                    .header("x-expected-sha256", &good_sha)
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

        // POST /api/v1/update/rollback rejects invalid target (400).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/rollback")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"target":"bogus"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Holding the lock causes mutating routes to return 409 Conflict.
        let guard = update.try_lock().expect("lock should be free");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/stage")
                    .header("x-expected-sha256", &good_sha)
                    .body(Body::from(&payload[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/backup")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/quarantine/clear")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        drop(guard);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn update_backup_download_streams_tar_and_quarantine_clear_works() {
        use crate::update::append_quarantine;
        use crate::update::backup::{BackupFileEntry, BackupManifest};
        use crate::update::verify::{sha256_bytes, to_hex};

        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let (update, tmp_root) = make_test_update_mgr(&shared, "tar");
        let paths = update.paths().clone();

        // Create a valid backup dir fixture under sd_backups_dir.
        let bdir = paths.sd_backups_dir.join("2026-12-30T00-00-00Z");
        std::fs::create_dir_all(&bdir).unwrap();
        let data = b"fake-mtd4-image-bytes";
        let data_sha = to_hex(&sha256_bytes(data));
        std::fs::write(bdir.join("mtd4_CUSFM.bin"), data).unwrap();
        let manifest = BackupManifest {
            id: "2026-12-30T00-00-00Z".to_string(),
            created_at_unix: 1_767_225_600,
            version: "0.1.0".to_string(),
            build_sha: "abc1234".to_string(),
            binary_source: "flash".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            device_name: "Test".to_string(),
            partitions: vec![],
            mtd4_sha256: data_sha.clone(),
            mtd4_size_bytes: data.len() as u64,
            total_bytes: data.len() as u64,
            verified: true,
            root_integrity_ok: true,
            files: vec![BackupFileEntry {
                file: "mtd4_CUSFM.bin".to_string(),
                size_bytes: data.len() as u64,
                sha256: data_sha.clone(),
            }],
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        std::fs::write(bdir.join("manifest.json"), &manifest_bytes).unwrap();
        std::fs::write(
            bdir.join("SHA256SUMS"),
            format!("{data_sha}  mtd4_CUSFM.bin\n"),
        )
        .unwrap();

        let app = build_router(shared, mcu, wifi, update);

        // GET /api/v1/update/backup/download streams valid POSIX ustar archive.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/update/backup/download")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/x-tar");
        assert_eq!(resp.headers()["x-backup-id"], "2026-12-30T00-00-00Z");
        let tar_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(tar_bytes.len() >= 1536);
        assert_eq!(&tar_bytes[257..262], b"ustar");

        // POST /api/v1/update/quarantine/clear removes targeted and all entries.
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        append_quarantine(&paths.quarantine_file, &h1).unwrap();
        append_quarantine(&paths.quarantine_file, &h2).unwrap();

        // Empty or whitespace-only sha256 must return 400 (only absent/null clears all).
        for bad_body in [r#"{"sha256":""}"#, r#"{"sha256":"   "}"#] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/update/quarantine/clear")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for body {bad_body}"
            );
        }

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/quarantine/clear")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(r#"{{"sha256":"{h1}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["removed"], 1);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/update/quarantine/clear")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["removed"], 1);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn sse_events_forward_update_progress_as_named_event() {
        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        );
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let (update, tmp_root) = make_test_update_mgr(&shared, "sse");
        let app = build_router(shared.clone(), mcu, wifi, update);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        shared.emit(crate::state::StateEvent::UpdateProgress(
            r#"{"op":"stage","phase":"probing"}"#.to_string(),
        ));

        let mut body = resp.into_body();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
            .await
            .expect("SSE frame timed out")
            .expect("SSE stream ended")
            .expect("SSE frame error");
        let text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
        assert!(
            text.contains("event: update_progress"),
            "missing named event in SSE frame: {text:?}"
        );
        assert!(
            text.contains(r#"data: {"op":"stage","phase":"probing"}"#),
            "missing payload in SSE frame: {text:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn camera_config_get_patch_validation_and_persistence() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_cam_api_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let cfg = Config::default();
        let shared = SharedState::new(
            Arc::new(cfg.clone()),
            &PersistedState::from_config(&cfg),
            LogRing::new(),
        )
        .with_config_path(cfg_path.clone());
        let mcu = spawn_mock_mcu(shared.clone());
        let (wifi, _) = spawn_mock_wifi();
        let (update, tmp_root) = make_test_update_mgr(&shared, "camcfg");
        let app = build_router(shared, mcu, wifi, update);

        // GET /api/v1/camera/config returns defaults + stitched_codec=h265.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/camera/config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["stitched_codec"], "h265");
        assert_eq!(v["camera_config"]["stream_mode"], "stitched");
        assert_eq!(v["camera_config"]["separate_codec"], "h264");
        assert!(v["camera"]["left_url"].is_null());

        // Reject out-of-range and reserved fields with 400.
        for bad in [
            r#"{"separate_bitrate_kbps":100}"#,
            r#"{"separate_bitrate_kbps":5000}"#,
            r#"{"separate_fps":4}"#,
            r#"{"separate_fps":31}"#,
            r#"{"separate_gop":2}"#,
            r#"{"separate_gop":200}"#,
            r#"{"separate_rtsp_port":0}"#,
            r#"{"separate_rtsp_port":22}"#,
            r#"{"separate_rtsp_port":80}"#,
            r#"{"separate_rtsp_port":123}"#,
            r#"{"separate_rtsp_port":554}"#,
            r#"{"separate_rtsp_port":2222}"#,
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/camera/config")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {bad}"
            );
        }

        // Valid PATCH updates runtime state, persists config.toml, and exposes /left + /right.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/camera/config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"stream_mode":"both","separate_codec":"h265","separate_rtsp_port":8555,"separate_bitrate_kbps":1536,"separate_fps":20,"separate_gop":40}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["camera_config"]["stream_mode"], "both");
        assert_eq!(v["camera_config"]["separate_codec"], "h265");
        assert_eq!(v["camera_config"]["separate_rtsp_port"], 8555);
        assert!(v["camera"]["left_url"]
            .as_str()
            .unwrap()
            .ends_with(":8555/left"));
        assert!(v["camera"]["right_url"]
            .as_str()
            .unwrap()
            .ends_with(":8555/right"));

        // Verify persisted config.toml reloads identically.
        let reloaded = Config::load(&cfg_path).unwrap();
        assert_eq!(reloaded.camera.stream_mode, crate::config::StreamMode::Both);
        assert_eq!(
            reloaded.camera.separate_codec,
            crate::config::VideoCodec::H265
        );
        assert_eq!(reloaded.camera.separate_rtsp_port, 8555);
        assert_eq!(reloaded.camera.separate_bitrate_kbps, 1536);
        assert_eq!(reloaded.camera.separate_fps, 20);
        assert_eq!(reloaded.camera.separate_gop, 40);

        // Verify GET /api/v1/status reflects extended camera fields.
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
        let st: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(st["status"]["camera"]["stream_mode"], "both");
        assert_eq!(st["status"]["camera"]["stitched_codec"], "h265");
        assert_eq!(st["status"]["camera"]["separate_codec"], "h265");
        assert_eq!(st["status"]["camera"]["separate_rtsp_port"], 8555);
        assert_eq!(st["status"]["camera"]["separate_active"], false);

        // Corrupt TOML on disk must fail closed with 500 without overwriting disk.
        let corrupt = "http_port = [unclosed\n";
        std::fs::write(&cfg_path, corrupt).unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/camera/config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"separate_fps":25}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), corrupt);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
