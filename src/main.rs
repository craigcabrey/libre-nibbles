mod camera;
mod config;
mod mcu;
mod mqtt;
mod ntp;
mod state;
mod sysinfo;
mod update;
mod web;
mod wifi;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::{Config, PersistedState, TransportKind, DEFAULT_CONFIG_PATH};
use crate::mcu::sepcam_ipc::SepcamIpcTransport;
use crate::mcu::uart::DirectUartTransport;
use crate::mcu::{CommandHandle, McuSupervisor};
use crate::state::{LogRing, LogRingLayer, SharedState, StateEvent};

const TIME_SYNC_FLAG_PATH: &str = "/tmp/time_sync.txt";
const MIN_VALID_UNIX_2026: u64 = 1_767_225_600;
const CLOCK_WATCH_INTERVAL_SECS: u64 = 10;

fn touch_time_sync_flag() {
    let _ = std::fs::write(TIME_SYNC_FLAG_PATH, "");
}

fn ensure_time_sync_flag() {
    if !std::path::Path::new(TIME_SYNC_FLAG_PATH).exists() {
        touch_time_sync_flag();
    }
}

struct CliArgs {
    config_path: PathBuf,
    show_version: bool,
    health_check: bool,
    health_port: u16,
    health_timeout_secs: u64,
    health_strict: bool,
    verify_sha256: Option<(PathBuf, String)>,
    verify_elf: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut show_version = false;
    let mut health_check = false;
    let mut health_port = 80u16;
    let mut health_timeout_secs = 3u64;
    let mut health_strict = false;
    let mut verify_sha256 = None;
    let mut verify_elf = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-v" | "--version" => show_version = true,
            "--health-check" => health_check = true,
            "--strict" => health_strict = true,
            "--verify-sha256" => {
                let path = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-sha256 requires <path> <expected_hex>");
                    std::process::exit(2);
                });
                let expected = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-sha256 requires <path> <expected_hex>");
                    std::process::exit(2);
                });
                verify_sha256 = Some((PathBuf::from(path), expected));
            }
            "--verify-elf" => {
                let path = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-elf requires <path>");
                    std::process::exit(2);
                });
                verify_elf = Some(PathBuf::from(path));
            }
            "--port" => {
                if let Some(p) = args.next() {
                    health_port = p.parse().unwrap_or_else(|_| {
                        eprintln!("error: invalid --port '{p}'");
                        std::process::exit(2);
                    });
                } else {
                    eprintln!("error: --port requires a port number");
                    std::process::exit(2);
                }
            }
            "--timeout" => {
                if let Some(t) = args.next() {
                    health_timeout_secs = t.parse().unwrap_or_else(|_| {
                        eprintln!("error: invalid --timeout '{t}'");
                        std::process::exit(2);
                    });
                } else {
                    eprintln!("error: --timeout requires seconds");
                    std::process::exit(2);
                }
            }
            "-c" | "--config" => {
                if let Some(p) = args.next() {
                    config_path = PathBuf::from(p);
                } else {
                    eprintln!("error: --config requires a path");
                    std::process::exit(2);
                }
            }
            "-h" | "--help" => {
                println!(
                    "libre-nibbles {}\nUsage: libre-nibbles [--config PATH] [--version] [--health-check [--port PORT] [--timeout SECS] [--strict]] [--verify-sha256 PATH HEX] [--verify-elf PATH]",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("error: unknown argument '{other}'");
                std::process::exit(2);
            }
        }
    }
    CliArgs {
        config_path,
        show_version,
        health_check,
        health_port,
        health_timeout_secs,
        health_strict,
        verify_sha256,
        verify_elf,
    }
}

fn evaluate_health_response(raw_http: &str, strict: bool) -> Result<(), String> {
    let (headers, body) = raw_http
        .split_once("\r\n\r\n")
        .or_else(|| raw_http.split_once("\n\n"))
        .ok_or_else(|| "missing HTTP header/body separator".to_string())?;
    let status_line = headers
        .lines()
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?
        .parse()
        .map_err(|_| format!("invalid HTTP status code in: {status_line}"))?;
    let json: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("invalid JSON body: {e}"))?;

    if strict {
        if status == 200 && json["healthy"].as_bool() == Some(true) {
            Ok(())
        } else {
            Err(format!(
                "strict check failed (http={status}, healthy={})",
                json["healthy"]
            ))
        }
    } else if (status == 200 || status == 503)
        && json["checks"]["mcu_connected"].as_bool() == Some(true)
    {
        Ok(())
    } else {
        Err(format!(
            "supervisor check failed (http={status}, mcu_connected={})",
            json["checks"]["mcu_connected"]
        ))
    }
}

fn run_health_check(port: u16, timeout_secs: u64, strict: bool) -> Result<(), String> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(b"GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("write request: {e}"))?;
    let mut buf = Vec::with_capacity(1024);
    stream
        .take(16 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read response: {e}"))?;
    let raw = String::from_utf8_lossy(&buf);
    evaluate_health_response(&raw, strict)
}

fn parse_max_level(level: &str) -> tracing::Level {
    match level.trim().to_ascii_lowercase().as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warn" | "warning" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    }
}

fn main() {
    let cli = parse_args();
    if cli.show_version {
        println!(
            "libre-nibbles {} ({}, built {})",
            env!("CARGO_PKG_VERSION"),
            env!("BUILD_GIT_SHA"),
            env!("BUILD_TIMESTAMP")
        );
        return;
    }
    if cli.health_check {
        match run_health_check(cli.health_port, cli.health_timeout_secs, cli.health_strict) {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("health-check failed: {msg}");
                std::process::exit(1);
            }
        }
    }
    if let Some((path, expected)) = cli.verify_sha256 {
        match crate::update::verify::verify_file_sha256(&path, &expected) {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("verify-sha256 failed: {msg}");
                std::process::exit(1);
            }
        }
    }
    if let Some(path) = cli.verify_elf {
        match crate::update::verify::verify_static_arm32_elf_file(&path) {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("verify-elf failed: {msg}");
                std::process::exit(1);
            }
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    rt.block_on(async_main(cli));
}

async fn async_main(cli: CliArgs) {
    let cfg = match Config::load(&cli.config_path) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    let logs = LogRing::new();
    let max_level = parse_max_level(&cfg.log_level);
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .without_time();
    tracing_subscriber::registry()
        .with(tracing::level_filters::LevelFilter::from_level(max_level))
        .with(fmt_layer)
        .with(LogRingLayer::new(logs.clone()))
        .init();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        sha = env!("BUILD_GIT_SHA"),
        config = %cli.config_path.display(),
        transport = ?cfg.transport,
        "starting libre-nibbles"
    );

    let persisted = PersistedState::load(&cfg.state_path(), &cfg);
    let shared =
        SharedState::new(cfg.clone(), &persisted, logs).with_config_path(cli.config_path.clone());

    if ntp::now_unix_secs() >= MIN_VALID_UNIX_2026 {
        touch_time_sync_flag();
    }

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let mcu_handle = CommandHandle::new(cmd_tx);

    // Boot-time SNTP sync (fast retry on boot until first sync, then periodic
    // with a monotonic watchdog to catch unexpected wall-clock jumps such as
    // stock sepcamera restoring a stale RTC).
    let ntp_shared = shared.clone();
    let ntp_mcu = mcu_handle.clone();
    tokio::spawn(async move {
        let servers = ntp_shared.config.effective_ntp_servers();
        let mut retry_secs = 5u64;
        let mut last_sync: Option<(u64, tokio::time::Instant)> = None;
        let mut re_sync_needed = false;
        loop {
            match ntp::sync_any(&servers, ntp_shared.config.ntp_port).await {
                Ok((server, ts)) => {
                    info!(server = %server, unix_secs = ts, "SNTP sync complete");
                    touch_time_sync_flag();
                    let sync_instant = tokio::time::Instant::now();
                    last_sync = Some((ts, sync_instant));
                    re_sync_needed = false;
                    let cam_cfg = ntp_shared.camera_cfg.read().await.clone();
                    let sep_active = ntp_shared.separate_active();
                    {
                        let mut st = ntp_shared.state.write().await;
                        st.ntp_last_sync_unix = Some(ts);
                        st.refresh_sysinfo(
                            ntp_shared.config.rtsp_port,
                            &ntp_shared.tz,
                            &cam_cfg,
                            sep_active,
                        );
                    }
                    ntp_shared.emit(StateEvent::StateUpdated);
                    if let Err(e) = ntp_mcu.sync_time_now().await {
                        warn!(error = %e, "failed to push synced time to MCU");
                    }
                    retry_secs = 5;

                    let sync_interval = ntp_shared.config.ntp_sync_interval_secs.max(60);
                    loop {
                        let elapsed = sync_instant.elapsed().as_secs();
                        if elapsed >= sync_interval {
                            break;
                        }
                        let sleep_secs = (sync_interval - elapsed).min(CLOCK_WATCH_INTERVAL_SECS);
                        tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                        ensure_time_sync_flag();
                        let elapsed = sync_instant.elapsed().as_secs();
                        if let Some(drift_secs) = ntp::detect_clock_jump(
                            ts,
                            elapsed,
                            ntp::now_unix_secs(),
                            ntp::CLOCK_JUMP_THRESHOLD_SECS,
                        ) {
                            warn!(
                                drift_secs,
                                "system wall clock jumped unexpectedly (e.g. sepcamera RTC restore); re-syncing SNTP immediately"
                            );
                            re_sync_needed = true;
                            retry_secs = 10;
                            break;
                        }
                    }
                }
                Err(e) => {
                    let clock_broken = last_sync.is_some_and(|(sync_unix, sync_instant)| {
                        re_sync_needed
                            && ntp::detect_clock_jump(
                                sync_unix,
                                sync_instant.elapsed().as_secs(),
                                ntp::now_unix_secs(),
                                ntp::CLOCK_JUMP_THRESHOLD_SECS,
                            )
                            .is_some()
                    });
                    if last_sync.is_none() || clock_broken {
                        warn!(error = %e, retry_secs, "SNTP sync failed; retrying soon");
                        tokio::time::sleep(Duration::from_secs(retry_secs)).await;
                        retry_secs = match retry_secs {
                            5 => 10,
                            10 => 15,
                            _ => 30,
                        };
                    } else {
                        warn!(error = %e, "SNTP sync failed");
                        re_sync_needed = false;
                        tokio::time::sleep(Duration::from_secs(
                            ntp_shared.config.ntp_sync_interval_secs.max(60),
                        ))
                        .await;
                    }
                }
            }
        }
    });

    // Periodic sysinfo + RTSP liveness probe.
    let sys_shared = shared.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            let cam_cfg = sys_shared.camera_cfg.read().await.clone();
            let sep_active = sys_shared.separate_active();
            sys_shared.state.write().await.refresh_sysinfo(
                sys_shared.config.rtsp_port,
                &sys_shared.tz,
                &cam_cfg,
                sep_active,
            );
            sys_shared.emit(StateEvent::StateUpdated);
        }
    });

    let (wifi_tx, wifi_rx) = mpsc::channel(16);
    let wifi_handle = wifi::WifiHandle::new(wifi_tx);

    match cfg.transport {
        TransportKind::SepcamIpc => {
            let transport = SepcamIpcTransport::new(cfg.sepcam_socket.clone());
            let mut sup = McuSupervisor::new(transport, shared.clone(), cmd_rx);
            sup.set_wifi_handle(wifi_handle.clone());
            tokio::spawn(sup.run());
        }
        TransportKind::Uart => {
            let transport = DirectUartTransport::new(cfg.uart_device.clone(), cfg.uart_baud);
            let mut sup = McuSupervisor::new(transport, shared.clone(), cmd_rx);
            sup.set_wifi_handle(wifi_handle.clone());
            tokio::spawn(sup.run());
        }
    }

    let wifi_mgr = wifi::WifiManager::new(shared.clone(), wifi_rx, Some(mcu_handle.clone()));
    tokio::spawn(wifi_mgr.run());

    let mqtt_shared = shared.clone();
    let mqtt_mcu = mcu_handle.clone();
    tokio::spawn(mqtt::run_mqtt(mqtt_shared, mqtt_mcu));

    if cfg.detection.enabled {
        tokio::spawn(camera::alarm::run_alarm_listener(shared.clone()));
    }

    let rtsp_handle = tokio::spawn(camera::rtsp::run_rtsp_supervisor(shared.clone()));

    let update_mgr = crate::update::UpdateManager::new(
        crate::update::UpdatePaths::default_device(),
        shared.clone(),
    );
    tokio::spawn(crate::update::promote::verify_post_flash_on_startup(
        update_mgr.clone(),
    ));

    let web_shared = shared.clone();
    let web_mcu = mcu_handle.clone();
    let web_wifi = wifi_handle.clone();
    tokio::spawn(web::run_http(web_shared, web_mcu, web_wifi, update_mgr));

    wait_for_shutdown().await;
    info!("shutdown signal received; cleaning up and exiting");
    let _ = shared.rtsp_shutdown.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), rtsp_handle).await;
    wifi::cleanup_ap_mode_sync();
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("failed to register SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::evaluate_health_response;

    #[test]
    fn health_response_200_healthy_passes_both() {
        let resp = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"healthy\":true,\"checks\":{\"mcu_connected\":true}}";
        assert!(evaluate_health_response(resp, false).is_ok());
        assert!(evaluate_health_response(resp, true).is_ok());
    }

    #[test]
    fn health_response_503_mcu_connected_only_passes_non_strict() {
        let resp = "HTTP/1.1 503 Service Unavailable\r\n\r\n{\"healthy\":false,\"checks\":{\"mcu_connected\":true}}";
        assert!(evaluate_health_response(resp, false).is_ok());
        assert!(evaluate_health_response(resp, true).is_err());
    }

    #[test]
    fn health_response_503_mcu_disconnected_fails_both() {
        let resp = "HTTP/1.0 503 Service Unavailable\n\n{\"healthy\":false,\"checks\":{\"mcu_connected\":false}}";
        assert!(evaluate_health_response(resp, false).is_err());
        assert!(evaluate_health_response(resp, true).is_err());
    }

    #[test]
    fn health_response_non_200_503_and_malformed_json_fail() {
        let bad_status = "HTTP/1.0 500 Internal Server Error\r\n\r\n{\"healthy\":true,\"checks\":{\"mcu_connected\":true}}";
        assert!(evaluate_health_response(bad_status, false).is_err());
        assert!(evaluate_health_response(bad_status, true).is_err());

        let bad_json = "HTTP/1.0 200 OK\r\n\r\n{not-json";
        assert!(evaluate_health_response(bad_json, false).is_err());
        assert!(evaluate_health_response(bad_json, true).is_err());
    }
}
