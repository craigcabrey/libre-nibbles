//! Rescue AP Mode and Wi-Fi provisioning manager.

pub mod dns;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::mcu::CommandHandle;
use crate::state::{ScannedNetwork, SharedState, StateEvent, WifiMode};

pub const AP_SENTINEL_PATH: &str = "/tmp/libre-nibbles.ap_mode";
pub const WIFI_RUN_DIR: &str = "/tmp/wifi";
pub const HOSTAPD_BIN: &str = "/sgsys/custom/bin/hostapd";
pub const HOSTAPD_CLI_BIN: &str = "/sgsys/custom/bin/hostapd_cli";
pub const WPA_CLI_BIN: &str = "/sgsys/custom/bin/wpa_cli";
pub const WPA_SUPPLICANT_BIN: &str = "/sgsys/custom/bin/wpa_supplicant";
pub const IWLIST_BIN: &str = "/sgsys/custom/bin/iwlist";
pub const HOSTAPD_CONF_PATH: &str = "/tmp/libre-nibbles-hostapd.conf";
pub const UDHCPD_CONF_PATH: &str = "/tmp/libre-nibbles-udhcpd.conf";
pub const UDHCPD_LEASES_PATH: &str = "/tmp/wifi/udhcpd.leases";
pub const UDHCPD_PID_PATH: &str = "/tmp/wifi/udhcpd.pid";
pub const CANDIDATE_WPA_CONF_PATH: &str = "/tmp/wpa_supplicant.candidate.conf";
pub const UDHCPC_SCRIPT_PATH: &str = "/etc/init.d/udhcpc.script";

const STA_POLL_INTERVAL_SECS: u64 = 10;
const CANDIDATE_CONNECT_TIMEOUT_SECS: u64 = 25;
const AUTO_RETRY_STA_TIMEOUT_SECS: u64 = 45;
const MCU_WIFI_AP_MODE: u8 = 0x00;

#[derive(Debug)]
pub enum WifiCommand {
    EnterApMode {
        reason: String,
    },
    Scan {
        reply: oneshot::Sender<Result<Vec<ScannedNetwork>, String>>,
    },
    Connect {
        ssid: String,
        psk: Option<String>,
    },
}

#[derive(Clone)]
pub struct WifiHandle {
    tx: mpsc::Sender<WifiCommand>,
}

impl WifiHandle {
    pub fn new(tx: mpsc::Sender<WifiCommand>) -> Self {
        Self { tx }
    }

    pub async fn enter_ap_mode(&self, reason: impl Into<String>) -> Result<(), String> {
        self.tx
            .send(WifiCommand::EnterApMode {
                reason: reason.into(),
            })
            .await
            .map_err(|_| "Wi-Fi manager channel closed".to_string())
    }

    pub async fn scan(&self) -> Result<Vec<ScannedNetwork>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WifiCommand::Scan { reply })
            .await
            .map_err(|_| "Wi-Fi manager channel closed".to_string())?;
        rx.await
            .map_err(|_| "Wi-Fi manager dropped scan reply".to_string())?
    }

    pub async fn connect(&self, ssid: String, psk: Option<String>) -> Result<(), String> {
        self.tx
            .send(WifiCommand::Connect { ssid, psk })
            .await
            .map_err(|_| "Wi-Fi manager channel closed".to_string())
    }
}

/// Derives `<prefix>-<LAST4_MAC_UPPER>` (e.g., `libre-nibbles-BBCC`).
pub fn derive_ap_ssid(prefix: &str, mac: &str) -> String {
    let cleaned: String = mac
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let suffix = if cleaned.len() >= 4 {
        &cleaned[cleaned.len() - 4..]
    } else {
        "0000"
    };
    format!("{prefix}-{suffix}")
}

/// Renders `hostapd.conf` for either an open setup network (`passphrase = None`)
/// or WPA2-PSK CCMP (`passphrase = Some(p)` with `8..=63` characters).
pub fn render_hostapd_conf(
    iface: &str,
    ssid: &str,
    channel: u8,
    passphrase: Option<&str>,
) -> Result<String, String> {
    let ch = channel.clamp(1, 11);
    let mut out = format!(
        "interface={iface}\n\
         driver=nl80211\n\
         ssid={ssid}\n\
         hw_mode=g\n\
         channel={ch}\n\
         wme_enabled=1\n\
         max_num_sta=4\n\
         ctrl_interface={WIFI_RUN_DIR}/hostapd\n\
         auth_algs=1\n"
    );

    if let Some(p) = passphrase {
        let len = p.len();
        if !(8..=63).contains(&len) {
            return Err(format!("AP passphrase must be 8..=63 chars, got {len}"));
        }
        if p.contains('\n') || p.contains('\r') {
            return Err("AP passphrase must not contain newlines".to_string());
        }
        out.push_str(&format!(
            "wpa=2\n\
             wpa_passphrase={p}\n\
             wpa_key_mgmt=WPA-PSK\n\
             wpa_pairwise=CCMP\n\
             wpa_group_rekey=86400\n"
        ));
    }

    Ok(out)
}

/// Renders `udhcpd.conf` with a `.20`–`.100` pool in the `ap_ip` /24 subnet.
pub fn render_udhcpd_conf(iface: &str, ap_ip: &str) -> Result<String, String> {
    let ip: Ipv4Addr = ap_ip
        .parse()
        .map_err(|e| format!("invalid ap_ip '{ap_ip}': {e}"))?;
    let [a, b, c, _] = ip.octets();
    Ok(format!(
        "start {a}.{b}.{c}.20\n\
         end {a}.{b}.{c}.100\n\
         interface {iface}\n\
         pidfile {UDHCPD_PID_PATH}\n\
         lease_file {UDHCPD_LEASES_PATH}\n\
         opt dns {ap_ip}\n\
         option router {ap_ip}\n\
         option subnet 255.255.255.0\n\
         option lease 300\n"
    ))
}

/// Escapes `\` and `"` for quoted strings inside `wpa_supplicant.conf`.
pub fn escape_wpa_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

/// Renders a minimal `wpa_supplicant.conf` for either open or WPA-PSK networks.
pub fn render_wpa_supplicant_conf(ssid: &str, psk: Option<&str>) -> String {
    let essid = escape_wpa_quoted(ssid);
    let mut out = format!(
        "ctrl_interface=/var/run/wpa_supplicant\n\
         update_config=1\n\
         \n\
         network={{\n\
             ssid=\"{essid}\"\n"
    );
    match psk.filter(|p| !p.is_empty()) {
        Some(p) => {
            let epsk = escape_wpa_quoted(p);
            out.push_str(&format!("    psk=\"{epsk}\"\n"));
        }
        None => {
            out.push_str("    key_mgmt=NONE\n");
        }
    }
    out.push_str("}\n");
    out
}

/// Returns `true` if `path` exists and contains an uncommented `network={...}`
/// block with a non-empty `ssid="..."` entry.
pub fn wpa_conf_has_network(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let mut in_network = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("network=") && trimmed.contains('{') {
            in_network = true;
            continue;
        }
        if in_network {
            if let Some(rest) = trimmed.strip_prefix("ssid=") {
                let val = rest.trim().trim_matches('"');
                if !val.is_empty() {
                    return true;
                }
            }
            if trimmed.contains('}') {
                in_network = false;
            }
        }
    }
    false
}

/// Validates SSID and optional PSK for STA connection attempts.
pub fn validate_connect_params(
    ssid: &str,
    psk: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let clean_ssid = ssid.trim();
    if clean_ssid.is_empty() {
        return Err("SSID must not be empty".to_string());
    }
    if clean_ssid.len() > 32 {
        return Err("SSID must be at most 32 bytes".to_string());
    }
    if clean_ssid.contains('\r') || clean_ssid.contains('\n') {
        return Err("SSID must not contain newlines".to_string());
    }

    let clean_psk = match psk {
        None => None,
        Some("") => None,
        Some(p) => {
            if p.contains('\r') || p.contains('\n') {
                return Err("PSK must not contain newlines".to_string());
            }
            let len = p.len();
            if !(8..=63).contains(&len) {
                return Err("PSK must be empty (open network) or 8..=63 characters".to_string());
            }
            Some(p.to_string())
        }
    };

    Ok((clean_ssid.to_string(), clean_psk))
}

fn dedup_and_sort_networks(networks: Vec<ScannedNetwork>) -> Vec<ScannedNetwork> {
    let mut best: BTreeMap<String, ScannedNetwork> = BTreeMap::new();
    for net in networks {
        if net.ssid.is_empty() || net.ssid.starts_with("\\x00") {
            continue;
        }
        match best.get(&net.ssid) {
            Some(existing) if existing.rssi_dbm >= net.rssi_dbm => {}
            _ => {
                best.insert(net.ssid.clone(), net);
            }
        }
    }
    let mut out: Vec<ScannedNetwork> = best.into_values().collect();
    out.sort_by(|a, b| {
        b.rssi_dbm
            .cmp(&a.rssi_dbm)
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    out
}

/// Parses `wpa_cli -i <iface> scan_results` output.
/// Deduplicates by SSID keeping strongest RSSI, skips empty/hidden SSIDs,
/// and sorts descending by RSSI.
pub fn parse_wpa_scan_results(stdout: &str) -> Vec<ScannedNetwork> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("bssid") {
            continue;
        }
        let cols: Vec<&str> = line.splitn(5, '\t').collect();
        if cols.len() < 5 {
            continue;
        }
        let bssid = cols[0].trim().to_ascii_lowercase();
        let Ok(rssi_dbm) = cols[2].trim().parse::<i32>() else {
            continue;
        };
        let flags = cols[3];
        let secured = flags.contains("WPA")
            || flags.contains("WEP")
            || flags.contains("RSN")
            || flags.contains("PSK")
            || flags.contains("SAE");
        let ssid = cols[4].trim().to_string();
        if ssid.is_empty() || ssid.starts_with("\\x00") || ssid.bytes().all(|b| b == 0) {
            continue;
        }
        out.push(ScannedNetwork {
            ssid,
            rssi_dbm,
            secured,
            bssid,
        });
    }
    dedup_and_sort_networks(out)
}

/// Parses `iwlist <iface> scan` output.
/// Deduplicates by SSID keeping strongest RSSI, skips empty/hidden SSIDs,
/// and sorts descending by RSSI.
pub fn parse_iwlist_scan(stdout: &str) -> Vec<ScannedNetwork> {
    let mut out = Vec::new();
    let mut cur_bssid = String::new();
    let mut cur_ssid: Option<String> = None;
    let mut cur_rssi: Option<i32> = None;
    let mut cur_secured = false;
    let mut in_cell = false;

    let flush = |in_cell: bool,
                 bssid: &str,
                 ssid: &mut Option<String>,
                 rssi: &mut Option<i32>,
                 secured: bool,
                 out: &mut Vec<ScannedNetwork>| {
        if in_cell {
            if let (Some(s), Some(r)) = (ssid.take(), rssi.take()) {
                if !s.is_empty() && !s.starts_with("\\x00") {
                    out.push(ScannedNetwork {
                        ssid: s,
                        rssi_dbm: r,
                        secured,
                        bssid: bssid.to_ascii_lowercase(),
                    });
                }
            } else {
                *ssid = None;
                *rssi = None;
            }
        }
    };

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.contains("Cell ") && trimmed.contains("Address:") {
            flush(
                in_cell,
                &cur_bssid,
                &mut cur_ssid,
                &mut cur_rssi,
                cur_secured,
                &mut out,
            );
            in_cell = true;
            cur_secured = false;
            cur_bssid = trimmed
                .split_once("Address:")
                .map(|(_, rest)| rest.trim().to_ascii_lowercase())
                .unwrap_or_default();
            continue;
        }
        if !in_cell {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("ESSID:") {
            let val = rest.trim().trim_matches('"').to_string();
            cur_ssid = if val.is_empty() { None } else { Some(val) };
        } else if let Some(rest) = trimmed.strip_prefix("Encryption key:") {
            cur_secured = rest.trim().eq_ignore_ascii_case("on");
        } else if let Some(idx) = trimmed.find("Signal level") {
            let after = &trimmed[idx + "Signal level".len()..];
            let after = after.trim_start_matches(['=', ':', ' ']);
            let num_str: String = after
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if let Ok(v) = num_str.parse::<i32>() {
                cur_rssi = Some(v);
            }
        }
    }

    flush(
        in_cell,
        &cur_bssid,
        &mut cur_ssid,
        &mut cur_rssi,
        cur_secured,
        &mut out,
    );

    dedup_and_sort_networks(out)
}

/// Parses `(wpa_state, ssid)` from `wpa_cli -i <iface> status`.
pub fn parse_wpa_status(stdout: &str) -> (Option<String>, Option<String>) {
    let mut state = None;
    let mut ssid = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("wpa_state=") {
            state = Some(v.trim().to_string());
        } else if let Some(v) = trimmed.strip_prefix("ssid=") {
            let s = v.trim();
            if !s.is_empty() {
                ssid = Some(s.to_string());
            }
        }
    }
    (state, ssid)
}

/// Extracts IPv4 address from BusyBox or net-tools `ifconfig` output.
pub fn parse_ifconfig_ipv4(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.find("inet addr:") {
            let rest = &trimmed[pos + "inet addr:".len()..];
            let ip = rest.split_whitespace().next()?;
            if ip.parse::<Ipv4Addr>().is_ok() {
                return Some(ip.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("inet ") {
            let ip = rest.split_whitespace().next()?;
            if ip.parse::<Ipv4Addr>().is_ok() {
                return Some(ip.to_string());
            }
        }
    }
    None
}

/// Counts associated STA MAC entries from `hostapd_cli -i <iface> all_sta`.
pub fn count_hostapd_clients(stdout: &str) -> usize {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| {
            let parts: Vec<&str> = line.split(':').collect();
            parts.len() == 6
                && parts
                    .iter()
                    .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .count()
}

pub fn write_ap_sentinel() -> Result<(), String> {
    fs::write(AP_SENTINEL_PATH, b"ap_rescue\n")
        .map_err(|e| format!("failed to write sentinel {AP_SENTINEL_PATH}: {e}"))
}

pub fn remove_ap_sentinel() {
    let _ = fs::remove_file(AP_SENTINEL_PATH);
}

/// Best-effort synchronous cleanup invoked on daemon shutdown.
pub fn cleanup_ap_mode_sync() {
    if Path::new(AP_SENTINEL_PATH).exists() {
        let _ = Command::new("killall")
            .args(["udhcpd", "hostapd"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        remove_ap_sentinel();
    }
}

fn write_file_atomic(path: &Path, content: &[u8], mode_600: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
    let tmp_name = format!(
        ".{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file")
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("failed to create {}: {e}", tmp_path.display()))?;
        f.write_all(content)
            .map_err(|e| format!("failed to write {}: {e}", tmp_path.display()))?;
        #[cfg(unix)]
        if mode_600 {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.sync_all()
            .map_err(|e| format!("failed to fsync {}: {e}", tmp_path.display()))?;
    }
    #[cfg(unix)]
    if mode_600 {
        if let Ok(c_path) = std::ffi::CString::new(tmp_path.as_os_str().as_encoded_bytes()) {
            // SAFETY: c_path is a valid NUL-terminated path; chown is best-effort for root.
            unsafe {
                let _ = libc::chown(c_path.as_ptr(), 0, 0);
            }
        }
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

async fn run_cmd_capture(program: &'static str, args: Vec<String>) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let output = Command::new(program)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("{program} failed to spawn: {e}"))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "{program} exited {}: {err}",
                output.status.code().unwrap_or(-1)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    })
    .await
    .map_err(|e| format!("command task panicked: {e}"))?
}

async fn run_cmd_status(program: &'static str, args: Vec<String>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let status = Command::new(program)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("{program} failed to spawn: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{program} exited {}", status.code().unwrap_or(-1)))
        }
    })
    .await
    .map_err(|e| format!("command task panicked: {e}"))?
}

async fn kill_procs(names: &[&'static str]) {
    let args: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    let _ = run_cmd_status("killall", args).await;
}

pub struct WifiManager {
    shared: SharedState,
    rx: mpsc::Receiver<WifiCommand>,
    mcu: Option<CommandHandle>,
    dns_shutdown: Option<watch::Sender<bool>>,
    udhcpd_child: Option<Child>,
    ap_entered_at: Option<Instant>,
    offline_since: Option<Instant>,
}

impl WifiManager {
    pub fn new(
        shared: SharedState,
        rx: mpsc::Receiver<WifiCommand>,
        mcu: Option<CommandHandle>,
    ) -> Self {
        Self {
            shared,
            rx,
            mcu,
            dns_shutdown: None,
            udhcpd_child: None,
            ap_entered_at: None,
            offline_since: None,
        }
    }

    fn iface(&self) -> String {
        self.shared.config.wifi.interface.clone()
    }

    fn ap_ip(&self) -> String {
        self.shared.config.wifi.ap_ip.clone()
    }

    async fn current_mode(&self) -> WifiMode {
        self.shared.state.read().await.wifi.mode
    }

    async fn check_sta_online(&self) -> (bool, Option<String>) {
        let iface = self.iface();
        let wpa_out = run_cmd_capture(
            WPA_CLI_BIN,
            vec!["-i".into(), iface.clone(), "status".into()],
        )
        .await
        .ok();
        let (wpa_state, ssid) = wpa_out
            .as_deref()
            .map(parse_wpa_status)
            .unwrap_or((None, None));
        let ip_out = run_cmd_capture("ifconfig", vec![iface]).await.ok();
        let ipv4 = ip_out.as_deref().and_then(parse_ifconfig_ipv4);

        let completed = wpa_state.as_deref() == Some("COMPLETED");
        (completed && ipv4.is_some(), ssid)
    }

    async fn perform_sta_scan(&self) -> Result<Vec<ScannedNetwork>, String> {
        let iface = self.iface();
        // Trigger active scan via wpa_cli, wait ~2s, then collect scan_results.
        let wpa_ok = run_cmd_capture(WPA_CLI_BIN, vec!["-i".into(), iface.clone(), "scan".into()])
            .await
            .is_ok();
        if wpa_ok {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Ok(out) = run_cmd_capture(
                WPA_CLI_BIN,
                vec!["-i".into(), iface.clone(), "scan_results".into()],
            )
            .await
            {
                let nets = parse_wpa_scan_results(&out);
                if !nets.is_empty() {
                    return Ok(nets);
                }
            }
        }
        // Fallback to iwlist.
        let out = run_cmd_capture(IWLIST_BIN, vec![iface, "scan".into()]).await?;
        Ok(parse_iwlist_scan(&out))
    }

    async fn cache_scan_best_effort(&self) {
        match self.perform_sta_scan().await {
            Ok(nets) if !nets.is_empty() => {
                info!(count = nets.len(), "cached pre-AP Wi-Fi scan results");
                self.shared.state.write().await.wifi.cached_scan = nets;
                self.shared.emit(StateEvent::WifiChanged);
            }
            Ok(_) => debug!("pre-AP scan returned no networks"),
            Err(e) => debug!(error = %e, "pre-AP scan failed"),
        }
    }

    async fn teardown_ap_mode(&mut self) {
        if let Some(tx) = self.dns_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(mut child) = self.udhcpd_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        kill_procs(&["udhcpd", "hostapd"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    async fn enter_ap_mode(&mut self, reason: &str, scan_first: bool) {
        let cfg = self.shared.config.wifi.clone();
        let iface = cfg.interface.clone();
        let ap_ip_str = cfg.ap_ip.clone();
        let ap_ssid = self.shared.state.read().await.wifi.ap_ssid.clone();

        if scan_first {
            self.cache_scan_best_effort().await;
        }

        info!(reason = %reason, ap_ssid = %ap_ssid, ap_ip = %ap_ip_str, "entering Rescue AP mode");

        // Ensure clean slate before starting AP helpers.
        self.teardown_ap_mode().await;

        if let Err(e) = write_ap_sentinel() {
            warn!(error = %e, "failed to write AP sentinel");
        }
        let _ = fs::create_dir_all(WIFI_RUN_DIR);
        if !Path::new(UDHCPD_LEASES_PATH).exists() {
            let _ = fs::write(UDHCPD_LEASES_PATH, b"");
        }

        let passphrase = match cfg.ap_passphrase.as_deref() {
            Some(p) if !p.is_empty() && (8..=63).contains(&p.len()) => Some(p),
            Some(p) if !p.is_empty() => {
                warn!("configured ap_passphrase has invalid length; falling back to open AP");
                None
            }
            _ => None,
        };

        match render_hostapd_conf(&iface, &ap_ssid, cfg.ap_channel, passphrase) {
            Ok(conf) => {
                if let Err(e) =
                    write_file_atomic(Path::new(HOSTAPD_CONF_PATH), conf.as_bytes(), true)
                {
                    warn!(error = %e, "failed to write hostapd conf");
                }
            }
            Err(e) => warn!(error = %e, "failed to render hostapd conf"),
        }

        match render_udhcpd_conf(&iface, &ap_ip_str) {
            Ok(conf) => {
                if let Err(e) =
                    write_file_atomic(Path::new(UDHCPD_CONF_PATH), conf.as_bytes(), false)
                {
                    warn!(error = %e, "failed to write udhcpd conf");
                }
            }
            Err(e) => warn!(error = %e, "failed to render udhcpd conf"),
        }

        kill_procs(&["wpa_supplicant", "udhcpc"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let _ = run_cmd_status(
            "ifconfig",
            vec![
                iface.clone(),
                ap_ip_str.clone(),
                "netmask".into(),
                "255.255.255.0".into(),
                "up".into(),
            ],
        )
        .await;

        if let Err(e) =
            run_cmd_status(HOSTAPD_BIN, vec!["-B".into(), HOSTAPD_CONF_PATH.into()]).await
        {
            warn!(error = %e, "failed to start hostapd");
        }

        match Command::new("udhcpd")
            .args(["-fS", UDHCPD_CONF_PATH])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.udhcpd_child = Some(child);
            }
            Err(e) => warn!(error = %e, "failed to start udhcpd"),
        }

        if let Ok(ip) = ap_ip_str.parse::<Ipv4Addr>() {
            let (tx, rx) = watch::channel(false);
            self.dns_shutdown = Some(tx);
            tokio::spawn(dns::run_dns_server(ip, rx));
        }

        self.ap_entered_at = Some(Instant::now());
        self.offline_since = None;
        {
            let mut st = self.shared.state.write().await;
            st.wifi.mode = WifiMode::ApRescue;
            st.wifi.ssid = None;
            st.wifi.ap_clients = 0;
        }
        self.shared.emit(StateEvent::WifiChanged);

        if let Some(ref mcu) = self.mcu {
            mcu.notify_wifi_status(MCU_WIFI_AP_MODE).await;
        }
    }

    async fn try_connect_wpa_conf(
        &self,
        conf_path: &str,
        timeout_secs: u64,
    ) -> Result<String, &'static str> {
        let iface = self.iface();
        kill_procs(&["wpa_supplicant", "udhcpc"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let _ = run_cmd_status(
            "ifconfig",
            vec![iface.clone(), "0.0.0.0".into(), "up".into()],
        )
        .await;

        if run_cmd_status(
            WPA_SUPPLICANT_BIN,
            vec![
                "-B".into(),
                "-i".into(),
                iface.clone(),
                "-c".into(),
                conf_path.to_string(),
            ],
        )
        .await
        .is_err()
        {
            return Err("CONNECT_TIMEOUT");
        }

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut associated = false;
        let mut saw_handshake = false;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Ok(out) = run_cmd_capture(
                WPA_CLI_BIN,
                vec!["-i".into(), iface.clone(), "status".into()],
            )
            .await
            {
                let (state, _ssid) = parse_wpa_status(&out);
                match state.as_deref() {
                    Some("COMPLETED") => {
                        associated = true;
                        break;
                    }
                    Some("4WAY_HANDSHAKE") | Some("GROUP_HANDSHAKE") => {
                        saw_handshake = true;
                    }
                    _ => {}
                }
            }
        }

        if !associated {
            return Err(if saw_handshake {
                "AUTH_FAILED"
            } else {
                "CONNECT_TIMEOUT"
            });
        }

        let _ = run_cmd_status(
            "udhcpc",
            vec![
                "-i".into(),
                iface.clone(),
                "-s".into(),
                UDHCPC_SCRIPT_PATH.into(),
                "-n".into(),
                "-q".into(),
                "-T".into(),
                "3".into(),
                "-t".into(),
                "3".into(),
            ],
        )
        .await;

        if let Ok(ip_out) = run_cmd_capture("ifconfig", vec![iface]).await {
            if let Some(ip) = parse_ifconfig_ipv4(&ip_out) {
                return Ok(ip);
            }
        }

        Err("DHCP_TIMEOUT")
    }

    async fn handle_connect(&mut self, ssid: String, psk: Option<String>) {
        let (clean_ssid, clean_psk) = match validate_connect_params(&ssid, psk.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                self.shared.state.write().await.wifi.last_error = Some(e);
                self.shared.emit(StateEvent::WifiChanged);
                return;
            }
        };

        info!(ssid = %clean_ssid, secured = clean_psk.is_some(), "testing candidate Wi-Fi credentials");
        self.teardown_ap_mode().await;
        {
            let mut st = self.shared.state.write().await;
            st.wifi.mode = WifiMode::TestingCandidate;
            st.wifi.last_error = None;
            st.wifi.ap_clients = 0;
        }
        self.shared.emit(StateEvent::WifiChanged);

        let rendered = render_wpa_supplicant_conf(&clean_ssid, clean_psk.as_deref());
        let cand_path = Path::new(CANDIDATE_WPA_CONF_PATH);
        if let Err(e) = write_file_atomic(cand_path, rendered.as_bytes(), true) {
            warn!(error = %e, "failed to write candidate wpa_supplicant conf");
            self.shared.state.write().await.wifi.last_error =
                Some("CONFIG_WRITE_FAILED".to_string());
            self.enter_ap_mode("candidate config write failed", false)
                .await;
            return;
        }

        match self
            .try_connect_wpa_conf(CANDIDATE_WPA_CONF_PATH, CANDIDATE_CONNECT_TIMEOUT_SECS)
            .await
        {
            Ok(ip) => {
                let target = self.shared.config.wifi.wpa_conf_path.clone();
                if let Err(e) = write_file_atomic(Path::new(&target), rendered.as_bytes(), true) {
                    warn!(error = %e, path = %target, "connected but failed to save wpa_supplicant.conf");
                }
                let _ = fs::remove_file(cand_path);
                remove_ap_sentinel();
                self.ap_entered_at = None;
                self.offline_since = None;
                {
                    let mut st = self.shared.state.write().await;
                    st.wifi.mode = WifiMode::StaConnected;
                    st.wifi.ssid = Some(clean_ssid.clone());
                    st.wifi.last_error = None;
                    st.wifi.ap_clients = 0;
                }
                self.shared.emit(StateEvent::WifiChanged);
                info!(ssid = %clean_ssid, ip = %ip, "connected to Wi-Fi and saved credentials");
            }
            Err(code) => {
                warn!(ssid = %clean_ssid, error = code, "candidate Wi-Fi connection failed; restoring Rescue AP");
                kill_procs(&["wpa_supplicant", "udhcpc"]).await;
                let _ = fs::remove_file(cand_path);
                self.shared.state.write().await.wifi.last_error = Some(code.to_string());
                self.enter_ap_mode("candidate connect failed", false).await;
            }
        }
    }

    async fn poll_tick(&mut self) {
        let mode = self.current_mode().await;
        match mode {
            WifiMode::StaConnected | WifiMode::StaConnecting => {
                let (online, ssid) = self.check_sta_online().await;
                if online {
                    self.offline_since = None;
                    let mut changed = false;
                    {
                        let mut st = self.shared.state.write().await;
                        if st.wifi.mode != WifiMode::StaConnected {
                            st.wifi.mode = WifiMode::StaConnected;
                            changed = true;
                        }
                        if ssid.is_some() && st.wifi.ssid != ssid {
                            st.wifi.ssid = ssid;
                            changed = true;
                        }
                    }
                    if changed {
                        self.shared.emit(StateEvent::WifiChanged);
                    }
                } else {
                    if self.offline_since.is_none() {
                        self.offline_since = Some(Instant::now());
                    }
                    if mode == WifiMode::StaConnected {
                        self.shared.state.write().await.wifi.mode = WifiMode::StaConnecting;
                        self.shared.emit(StateEvent::WifiChanged);
                    }
                    let timeout =
                        Duration::from_secs(self.shared.config.wifi.ap_fallback_timeout_secs);
                    if self
                        .offline_since
                        .map(|t| t.elapsed() >= timeout)
                        .unwrap_or(false)
                    {
                        self.enter_ap_mode("STA offline timeout", true).await;
                    }
                }
            }
            WifiMode::ApRescue => {
                let iface = self.iface();
                let clients =
                    run_cmd_capture(HOSTAPD_CLI_BIN, vec!["-i".into(), iface, "all_sta".into()])
                        .await
                        .map(|out| count_hostapd_clients(&out))
                        .unwrap_or(0);

                {
                    let mut st = self.shared.state.write().await;
                    if st.wifi.ap_clients != clients {
                        st.wifi.ap_clients = clients;
                        drop(st);
                        self.shared.emit(StateEvent::WifiChanged);
                    }
                }

                let wpa_path = self.shared.config.wifi.wpa_conf_path.clone();
                let retry_after = Duration::from_secs(self.shared.config.wifi.ap_retry_sta_secs);
                let elapsed_ok = self
                    .ap_entered_at
                    .map(|t| t.elapsed() >= retry_after)
                    .unwrap_or(false);

                if clients == 0 && elapsed_ok && wpa_conf_has_network(Path::new(&wpa_path)) {
                    info!("attempting periodic STA auto-recovery from Rescue AP");
                    self.teardown_ap_mode().await;
                    match self
                        .try_connect_wpa_conf(&wpa_path, AUTO_RETRY_STA_TIMEOUT_SECS)
                        .await
                    {
                        Ok(ip) => {
                            let (_online, ssid) = self.check_sta_online().await;
                            remove_ap_sentinel();
                            self.ap_entered_at = None;
                            self.offline_since = None;
                            {
                                let mut st = self.shared.state.write().await;
                                st.wifi.mode = WifiMode::StaConnected;
                                st.wifi.ssid = ssid;
                                st.wifi.last_error = None;
                                st.wifi.ap_clients = 0;
                            }
                            self.shared.emit(StateEvent::WifiChanged);
                            info!(ip = %ip, "STA auto-recovery succeeded");
                        }
                        Err(code) => {
                            warn!(
                                error = code,
                                "STA auto-recovery failed; re-entering Rescue AP"
                            );
                            self.shared.state.write().await.wifi.last_error =
                                Some(code.to_string());
                            self.enter_ap_mode("STA auto-retry failed", false).await;
                        }
                    }
                }
            }
            WifiMode::TestingCandidate => {}
        }
    }

    pub async fn run(mut self) {
        if !self.shared.config.wifi.enabled {
            info!("Wi-Fi provisioning manager disabled by configuration");
            while let Some(cmd) = self.rx.recv().await {
                if let WifiCommand::Scan { reply } = cmd {
                    let _ = reply.send(Err("wifi management disabled".to_string()));
                }
            }
            return;
        }

        info!(
            iface = %self.iface(),
            ap_ip = %self.ap_ip(),
            wpa_conf = %self.shared.config.wifi.wpa_conf_path,
            "starting Wi-Fi provisioning manager"
        );

        let wpa_path = self.shared.config.wifi.wpa_conf_path.clone();
        if !wpa_conf_has_network(Path::new(&wpa_path)) {
            self.enter_ap_mode("no saved Wi-Fi network", true).await;
        } else {
            let (online, ssid) = self.check_sta_online().await;
            let mut st = self.shared.state.write().await;
            if online {
                st.wifi.mode = WifiMode::StaConnected;
                st.wifi.ssid = ssid;
            } else {
                st.wifi.mode = WifiMode::StaConnecting;
                self.offline_since = Some(Instant::now());
            }
            drop(st);
            self.shared.emit(StateEvent::WifiChanged);
        }

        let mut tick = tokio::time::interval(Duration::from_secs(STA_POLL_INTERVAL_SECS));
        tick.tick().await;

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    self.poll_tick().await;
                }
                maybe_cmd = self.rx.recv() => {
                    match maybe_cmd {
                        Some(WifiCommand::EnterApMode { reason }) => {
                            let scan_first = self.current_mode().await != WifiMode::ApRescue;
                            self.enter_ap_mode(&reason, scan_first).await;
                        }
                        Some(WifiCommand::Scan { reply }) => {
                            let mode = self.current_mode().await;
                            let res = if mode == WifiMode::ApRescue {
                                let st = self.shared.state.read().await;
                                let cached = st.wifi.cached_scan.clone();
                                let clients = st.wifi.ap_clients;
                                drop(st);
                                if cached.is_empty() && clients == 0 {
                                    match run_cmd_capture(IWLIST_BIN, vec![self.iface(), "scan".into()]).await {
                                        Ok(out) => {
                                            let nets = parse_iwlist_scan(&out);
                                            self.shared.state.write().await.wifi.cached_scan = nets.clone();
                                            self.shared.emit(StateEvent::WifiChanged);
                                            Ok(nets)
                                        }
                                        Err(_) => Ok(cached),
                                    }
                                } else {
                                    Ok(cached)
                                }
                            } else {
                                match self.perform_sta_scan().await {
                                    Ok(nets) => {
                                        self.shared.state.write().await.wifi.cached_scan = nets.clone();
                                        self.shared.emit(StateEvent::WifiChanged);
                                        Ok(nets)
                                    }
                                    Err(e) => Err(e),
                                }
                            };
                            let _ = reply.send(res);
                        }
                        Some(WifiCommand::Connect { ssid, psk }) => {
                            self.handle_connect(ssid, psk).await;
                        }
                        None => {
                            info!("Wi-Fi command channel closed; stopping manager");
                            self.teardown_ap_mode().await;
                            remove_ap_sentinel();
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ap_ssid_from_mac() {
        assert_eq!(
            derive_ap_ssid("libre-nibbles", "02:00:5e:aa:bb:cc"),
            "libre-nibbles-BBCC"
        );
        assert_eq!(derive_ap_ssid("feeder", "00:00:00:00:00:00"), "feeder-0000");
        assert_eq!(derive_ap_ssid("feeder", ""), "feeder-0000");
    }

    #[test]
    fn renders_open_and_wpa2_hostapd_conf() {
        let open = render_hostapd_conf("wlan0", "libre-nibbles-BBCC", 6, None).unwrap();
        assert!(open.contains("interface=wlan0\n"));
        assert!(open.contains("driver=nl80211\n"));
        assert!(open.contains("ssid=libre-nibbles-BBCC\n"));
        assert!(open.contains("hw_mode=g\n"));
        assert!(open.contains("channel=6\n"));
        assert!(open.contains("wme_enabled=1\n"));
        assert!(open.contains("max_num_sta=4\n"));
        assert!(open.contains("ctrl_interface=/tmp/wifi/hostapd\n"));
        assert!(open.contains("auth_algs=1\n"));
        assert!(!open.contains("wpa="));
        assert!(!open.contains("wpa_passphrase="));

        let wpa =
            render_hostapd_conf("wlan0", "libre-nibbles-BBCC", 99, Some("secret123")).unwrap();
        assert!(wpa.contains("channel=11\n"));
        assert!(wpa.contains("auth_algs=1\n"));
        assert!(wpa.contains("wpa=2\n"));
        assert!(wpa.contains("wpa_passphrase=secret123\n"));
        assert!(wpa.contains("wpa_key_mgmt=WPA-PSK\n"));
        assert!(wpa.contains("wpa_pairwise=CCMP\n"));
        assert!(wpa.contains("wpa_group_rekey=86400\n"));

        assert!(render_hostapd_conf("wlan0", "test", 6, Some("short")).is_err());
    }

    #[test]
    fn renders_udhcpd_conf() {
        let conf = render_udhcpd_conf("wlan0", "192.168.175.1").unwrap();
        assert!(conf.contains("start 192.168.175.20\n"));
        assert!(conf.contains("end 192.168.175.100\n"));
        assert!(conf.contains("interface wlan0\n"));
        assert!(conf.contains("pidfile /tmp/wifi/udhcpd.pid\n"));
        assert!(conf.contains("lease_file /tmp/wifi/udhcpd.leases\n"));
        assert!(conf.contains("opt dns 192.168.175.1\n"));
        assert!(conf.contains("option router 192.168.175.1\n"));
        assert!(conf.contains("option subnet 255.255.255.0\n"));
        assert!(conf.contains("option lease 300\n"));
        assert!(render_udhcpd_conf("wlan0", "not-an-ip").is_err());
    }

    #[test]
    fn renders_wpa_supplicant_with_escaping() {
        let open = render_wpa_supplicant_conf("Cafe \"Free\" \\ WiFi", None);
        assert!(open.contains("ctrl_interface=/var/run/wpa_supplicant\n"));
        assert!(open.contains("update_config=1\n"));
        assert!(open.contains("ssid=\"Cafe \\\"Free\\\" \\\\ WiFi\""));
        assert!(open.contains("key_mgmt=NONE\n"));
        assert!(!open.contains("psk="));

        let wpa = render_wpa_supplicant_conf("HomeNet", Some("p@ss\\\"word"));
        assert!(wpa.contains("ssid=\"HomeNet\""));
        assert!(wpa.contains("psk=\"p@ss\\\\\\\"word\""));
        assert!(!wpa.contains("key_mgmt=NONE"));
    }

    #[test]
    fn parses_wpa_scan_results_dedup_and_sort() {
        let sample = "\
bssid / frequency / signal level / flags / ssid
aa:bb:cc:dd:ee:01\t2412\t-70\t[WPA2-PSK-CCMP][ESS]\tHomeWiFi
aa:bb:cc:dd:ee:02\t2437\t-45\t[WPA2-PSK-CCMP][ESS]\tHomeWiFi
aa:bb:cc:dd:ee:03\t2462\t-60\t[ESS]\tGuest Open
aa:bb:cc:dd:ee:04\t2412\t-30\t[WPA2-PSK-CCMP][ESS]\t
aa:bb:cc:dd:ee:05\t2412\t-35\t[WPA2-PSK-CCMP][ESS]\t\\x00\\x00\\x00
";
        let nets = parse_wpa_scan_results(sample);
        assert_eq!(nets.len(), 2);
        assert_eq!(nets[0].ssid, "HomeWiFi");
        assert_eq!(nets[0].rssi_dbm, -45);
        assert!(nets[0].secured);
        assert_eq!(nets[0].bssid, "aa:bb:cc:dd:ee:02");
        assert_eq!(nets[1].ssid, "Guest Open");
        assert_eq!(nets[1].rssi_dbm, -60);
        assert!(!nets[1].secured);
    }

    #[test]
    fn parses_iwlist_scan_dedup_and_sort() {
        let sample = r#"
wlan0     Scan completed :
          Cell 01 - Address: AA:BB:CC:11:22:33
                    ESSID:"HomeNet"
                    Encryption key:on
                    Quality=42/70  Signal level=-68 dBm
          Cell 02 - Address: AA:BB:CC:11:22:44
                    ESSID:"HomeNet"
                    Encryption key:on
                    Quality=60/70  Signal level=-50 dBm
          Cell 03 - Address: DD:EE:FF:00:11:22
                    ESSID:""
                    Encryption key:on
                    Quality=70/70  Signal level=-30 dBm
          Cell 04 - Address: 11:22:33:44:55:66
                    ESSID:"CoffeeShop"
                    Encryption key:off
                    Quality=55/70  Signal level=-55 dBm
"#;
        let nets = parse_iwlist_scan(sample);
        assert_eq!(nets.len(), 2);
        assert_eq!(nets[0].ssid, "HomeNet");
        assert_eq!(nets[0].rssi_dbm, -50);
        assert!(nets[0].secured);
        assert_eq!(nets[1].ssid, "CoffeeShop");
        assert_eq!(nets[1].rssi_dbm, -55);
        assert!(!nets[1].secured);
    }

    #[test]
    fn wpa_conf_has_network_checks_file() {
        let dir =
            std::env::temp_dir().join(format!("libre_nibbles_wpa_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        let missing = dir.join("missing.conf");
        assert!(!wpa_conf_has_network(&missing));

        let empty = dir.join("empty.conf");
        fs::write(
            &empty,
            "ctrl_interface=/var/run/wpa_supplicant\nupdate_config=1\n",
        )
        .unwrap();
        assert!(!wpa_conf_has_network(&empty));

        let commented = dir.join("commented.conf");
        fs::write(&commented, "# network={\n# ssid=\"Nope\"\n# }\n").unwrap();
        assert!(!wpa_conf_has_network(&commented));

        let valid = dir.join("valid.conf");
        fs::write(
            &valid,
            render_wpa_supplicant_conf("MyNet", Some("12345678")),
        )
        .unwrap();
        assert!(wpa_conf_has_network(&valid));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_status_ifconfig_and_hostapd_clients() {
        let status =
            "bssid=aa:bb:cc:dd:ee:ff\nssid=HomeNet\nwpa_state=COMPLETED\nip_address=192.0.2.10\n";
        assert_eq!(
            parse_wpa_status(status),
            (Some("COMPLETED".to_string()), Some("HomeNet".to_string()))
        );

        let bb_if = "wlan0     Link encap:Ethernet  HWaddr 02:00:5e:aa:bb:cc\n          inet addr:192.0.2.10  Bcast:192.0.2.255  Mask:255.255.255.0\n";
        assert_eq!(parse_ifconfig_ipv4(bb_if), Some("192.0.2.10".to_string()));

        let linux_if = "wlan0: flags=4163<UP,BROADCAST,RUNNING>\n        inet 192.168.175.1  netmask 255.255.255.0\n";
        assert_eq!(
            parse_ifconfig_ipv4(linux_if),
            Some("192.168.175.1".to_string())
        );

        let all_sta =
            "aa:bb:cc:dd:ee:01\nflags=[AUTH][ASSOC][AUTHORIZED]\n11:22:33:44:55:66\nflags=[AUTH]\n";
        assert_eq!(count_hostapd_clients(all_sta), 2);
    }
}
