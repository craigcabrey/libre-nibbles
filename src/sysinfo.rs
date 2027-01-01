use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::StreamMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RtspProbe {
    pub rtsp_online: bool,
    pub stitched_online: Option<bool>,
    pub separate_online: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SysInfo {
    pub uptime_secs: u64,
    pub mem_total_kb: u64,
    pub mem_free_kb: u64,
    pub mem_available_kb: u64,
    pub rss_kb: Option<u64>,
    pub wifi_rssi_dbm: Option<i32>,
    pub mac_address: String,
    pub ip_address: Option<String>,
    pub rtsp_online: bool,
    #[serde(default)]
    pub stitched_online: Option<bool>,
    #[serde(default)]
    pub separate_online: Option<bool>,
}

pub fn collect(rtsp_port: u16, separate_rtsp_port: u16, stream_mode: StreamMode) -> SysInfo {
    let uptime_secs = read_uptime_secs();
    let (mem_total_kb, mem_free_kb, mem_available_kb) = read_meminfo();
    let rss_kb = read_self_rss_kb();
    let wifi_rssi_dbm = read_wifi_rssi();
    let mac_address = read_mac_address();
    let ip_address = detect_local_ip();
    let probe = probe_rtsp_for_mode(rtsp_port, separate_rtsp_port, stream_mode);

    SysInfo {
        uptime_secs,
        mem_total_kb,
        mem_free_kb,
        mem_available_kb,
        rss_kb,
        wifi_rssi_dbm,
        mac_address,
        ip_address,
        rtsp_online: probe.rtsp_online,
        stitched_online: probe.stitched_online,
        separate_online: probe.separate_online,
    }
}

pub fn read_uptime_secs() -> u64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| parse_uptime(&s))
        .unwrap_or(0)
}

pub fn parse_uptime(s: &str) -> Option<u64> {
    let first = s.split_whitespace().next()?;
    let secs: f64 = first.parse().ok()?;
    Some(secs as u64)
}

pub fn read_meminfo() -> (u64, u64, u64) {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .map(|s| parse_meminfo(&s))
        .unwrap_or((0, 0, 0))
}

pub fn parse_meminfo(s: &str) -> (u64, u64, u64) {
    let mut total = 0u64;
    let mut free = 0u64;
    let mut available = None;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemFree:") {
            free = parse_kb(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = Some(parse_kb(rest));
        }
    }
    (total, free, available.unwrap_or(free))
}

pub fn read_self_rss_kb() -> Option<u64> {
    let raw = fs::read_to_string("/proc/self/status").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return Some(parse_kb(rest));
        }
    }
    None
}

fn parse_kb(s: &str) -> u64 {
    s.split_whitespace()
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn read_wifi_rssi() -> Option<i32> {
    let raw = fs::read_to_string("/proc/net/wireless").ok()?;
    parse_wifi_rssi(&raw)
}

pub fn parse_wifi_rssi(raw: &str) -> Option<i32> {
    for line in raw.lines().skip(2) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Format: "wlan0: 0000   70.  -40.  -256 ..."
        let after_colon = match trimmed.split_once(':') {
            Some((_, rest)) => rest,
            None => continue,
        };
        let mut cols = after_colon.split_whitespace();
        let _status = cols.next()?;
        let _link = cols.next()?;
        let level_raw = cols.next()?.trim_end_matches('.');
        if let Ok(level) = level_raw.parse::<i32>() {
            return Some(level);
        }
    }
    None
}

pub fn read_mac_address() -> String {
    for iface in ["wlan0", "eth0"] {
        let path = format!("/sys/class/net/{iface}/address");
        if let Ok(mac) = fs::read_to_string(path) {
            let trimmed = mac.trim().to_ascii_lowercase();
            if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                return trimmed;
            }
        }
    }
    "00:00:00:00:00:00".to_string()
}

pub fn device_id_from_mac(mac: &str) -> String {
    let cleaned: String = mac
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() >= 6 && cleaned.chars().any(|c| c != '0') {
        format!("pf11_{}", &cleaned[cleaned.len() - 6..])
    } else {
        "pf11_local".to_string()
    }
}

pub fn detect_local_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // UDP connect selects the outbound interface without sending any packets.
    sock.connect("1.1.1.1:80").ok()?;
    let addr = sock.local_addr().ok()?;
    let ip = addr.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        None
    } else {
        Some(ip.to_string())
    }
}

pub const BINARY_SOURCE_PATH: &str = "/tmp/libre-nibbles.source";
pub const SD_FALLBACK_FLAG_PATH: &str = "/tmp/libre-nibbles.sd_bad";
pub const SD_ERROR_PATH: &str = "/tmp/libre-nibbles.sd_error";

pub fn read_binary_source() -> String {
    fs::read_to_string(BINARY_SOURCE_PATH)
        .ok()
        .and_then(|s| parse_binary_source(&s))
        .unwrap_or_else(|| "unknown".to_string())
}

pub fn parse_binary_source(raw: &str) -> Option<String> {
    match raw.trim() {
        "sd" => Some("sd".to_string()),
        "flash" => Some("flash".to_string()),
        _ => None,
    }
}

pub fn read_sd_fallback_active() -> bool {
    std::path::Path::new(SD_FALLBACK_FLAG_PATH).exists()
}

pub fn read_sd_error() -> Option<String> {
    fs::read_to_string(SD_ERROR_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn probe_rtsp_tcp(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

pub fn probe_rtsp_for_mode(
    stitched_port: u16,
    separate_port: u16,
    stream_mode: StreamMode,
) -> RtspProbe {
    let stitched_online = if stream_mode.enables_stitched() {
        Some(probe_rtsp_tcp(stitched_port))
    } else {
        None
    };
    let separate_online = if stream_mode.enables_separate() {
        Some(probe_rtsp_tcp(separate_port))
    } else {
        None
    };
    let rtsp_online = match stream_mode {
        StreamMode::Stitched => stitched_online.unwrap_or(false),
        StreamMode::Separate => separate_online.unwrap_or(false),
        StreamMode::Both => stitched_online.unwrap_or(false) || separate_online.unwrap_or(false),
    };
    RtspProbe {
        rtsp_online,
        stitched_online,
        separate_online,
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    #[test]
    fn parses_proc_files() {
        assert_eq!(parse_uptime("12345.67 98765.43\n"), Some(12345));
        assert_eq!(
            parse_meminfo(
                "MemTotal:       95128 kB\nMemFree:        40000 kB\nMemAvailable:   60320 kB\n"
            ),
            (95128, 40000, 60320)
        );
        assert_eq!(
            parse_meminfo("MemTotal: 95128 kB\nMemFree: 40000 kB\n"),
            (95128, 40000, 40000)
        );
        let wireless = "Inter-| sta-|   Quality        |   Discarded packets\n face | tus | link level noise |\n wlan0: 0000   64.  -46.  -256  0 0 0 0 0 0\n";
        assert_eq!(parse_wifi_rssi(wireless), Some(-46));
        assert_eq!(device_id_from_mac("02:00:5e:aa:bb:cc"), "pf11_aabbcc");
        assert_eq!(parse_binary_source("sd\n"), Some("sd".to_string()));
        assert_eq!(parse_binary_source("flash"), Some("flash".to_string()));
        assert_eq!(parse_binary_source("other"), None);
    }

    #[test]
    fn probe_rtsp_for_mode_respects_stream_mode() {
        let stitched_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stitched_up = stitched_listener.local_addr().unwrap().port();
        let separate_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let separate_up = separate_listener.local_addr().unwrap().port();
        let down_a = closed_port();
        let down_b = closed_port();

        // Stitched only probes stitched_port.
        assert_eq!(
            probe_rtsp_for_mode(stitched_up, down_b, StreamMode::Stitched),
            RtspProbe {
                rtsp_online: true,
                stitched_online: Some(true),
                separate_online: None,
            }
        );
        assert_eq!(
            probe_rtsp_for_mode(down_a, separate_up, StreamMode::Stitched),
            RtspProbe {
                rtsp_online: false,
                stitched_online: Some(false),
                separate_online: None,
            }
        );

        // Separate only probes separate_port.
        assert_eq!(
            probe_rtsp_for_mode(down_a, separate_up, StreamMode::Separate),
            RtspProbe {
                rtsp_online: true,
                stitched_online: None,
                separate_online: Some(true),
            }
        );
        assert_eq!(
            probe_rtsp_for_mode(stitched_up, down_b, StreamMode::Separate),
            RtspProbe {
                rtsp_online: false,
                stitched_online: None,
                separate_online: Some(false),
            }
        );

        // Both passes if either port is up.
        assert_eq!(
            probe_rtsp_for_mode(down_a, down_b, StreamMode::Both),
            RtspProbe {
                rtsp_online: false,
                stitched_online: Some(false),
                separate_online: Some(false),
            }
        );
        assert_eq!(
            probe_rtsp_for_mode(stitched_up, down_b, StreamMode::Both),
            RtspProbe {
                rtsp_online: true,
                stitched_online: Some(true),
                separate_online: Some(false),
            }
        );
        assert_eq!(
            probe_rtsp_for_mode(down_a, separate_up, StreamMode::Both),
            RtspProbe {
                rtsp_online: true,
                stitched_online: Some(false),
                separate_online: Some(true),
            }
        );
        assert_eq!(
            probe_rtsp_for_mode(stitched_up, separate_up, StreamMode::Both),
            RtspProbe {
                rtsp_online: true,
                stitched_online: Some(true),
                separate_online: Some(true),
            }
        );
    }
}
