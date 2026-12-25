mod camera;
mod config;
mod mcu;
mod mqtt;
mod ntp;
mod state;
mod sysinfo;
mod web;
mod wifi;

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

fn touch_time_sync_flag() {
    let _ = std::fs::write(TIME_SYNC_FLAG_PATH, "");
}

struct CliArgs {
    config_path: PathBuf,
    show_version: bool,
}

fn parse_args() -> CliArgs {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut show_version = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-v" | "--version" => show_version = true,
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
                    "libre-nibbles {}\nUsage: libre-nibbles [--config PATH] [--version]",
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
    }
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

#[tokio::main(flavor = "current_thread")]
async fn main() {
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
    let shared = SharedState::new(cfg.clone(), &persisted, logs);

    if ntp::now_unix_secs() >= MIN_VALID_UNIX_2026 {
        touch_time_sync_flag();
    }

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let mcu_handle = CommandHandle::new(cmd_tx);

    // Boot-time SNTP sync (tries local gateway first, then IP-based fallbacks).
    let ntp_shared = shared.clone();
    let ntp_mcu = mcu_handle.clone();
    tokio::spawn(async move {
        let servers = ntp_shared.config.effective_ntp_servers();
        let mut interval = tokio::time::interval(Duration::from_secs(
            ntp_shared.config.ntp_sync_interval_secs.max(60),
        ));
        loop {
            interval.tick().await;
            match ntp::sync_any(&servers, ntp_shared.config.ntp_port).await {
                Ok((server, ts)) => {
                    info!(server = %server, unix_secs = ts, "SNTP sync complete");
                    touch_time_sync_flag();
                    {
                        let mut st = ntp_shared.state.write().await;
                        st.ntp_last_sync_unix = Some(ts);
                        st.refresh_sysinfo(ntp_shared.config.rtsp_port, &ntp_shared.tz);
                    }
                    ntp_shared.emit(StateEvent::StateUpdated);
                    if let Err(e) = ntp_mcu.sync_time_now().await {
                        warn!(error = %e, "failed to push synced time to MCU");
                    }
                }
                Err(e) => warn!(error = %e, "SNTP sync failed"),
            }
        }
    });

    // Periodic sysinfo + RTSP liveness probe.
    let sys_shared = shared.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            sys_shared
                .state
                .write()
                .await
                .refresh_sysinfo(sys_shared.config.rtsp_port, &sys_shared.tz);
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

    let web_shared = shared.clone();
    let web_mcu = mcu_handle.clone();
    let web_wifi = wifi_handle.clone();
    tokio::spawn(web::run_http(web_shared, web_mcu, web_wifi));

    wait_for_shutdown().await;
    info!("shutdown signal received; cleaning up and exiting");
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
