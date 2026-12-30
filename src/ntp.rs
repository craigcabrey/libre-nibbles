use std::net::ToSocketAddrs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// Minimum divergence between expected monotonic progression and wall clock
/// that triggers an immediate SNTP re-sync.
pub const CLOCK_JUMP_THRESHOLD_SECS: u64 = 60;

/// Detect whether the system wall clock jumped relative to monotonic time since
/// the last successful SNTP sync. Returns `Some(drift_secs)` when the absolute
/// drift exceeds `threshold_secs`.
pub fn detect_clock_jump(
    synced_unix: u64,
    elapsed_monotonic_secs: u64,
    current_unix: u64,
    threshold_secs: u64,
) -> Option<i64> {
    let expected = synced_unix.saturating_add(elapsed_monotonic_secs) as i128;
    let drift = (current_unix as i128) - expected;
    if drift.unsigned_abs() > threshold_secs as u128 {
        Some(drift.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    } else {
        None
    }
}

/// Civil date/time broken down for MCU `cmd=0x06` time sync replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,   // 1..=12
    pub day: u8,     // 1..=31
    pub hour: u8,    // 0..=23
    pub minute: u8,  // 0..=59
    pub second: u8,  // 0..=59
    pub weekday: u8, // 0=Sun..=6=Sat (matches C tm_wday)
    pub is_dst: bool,
    pub utc_offset_secs: i32, // seconds east of UTC (e.g. PST = -28800, PDT = -25200)
}

impl LocalDateTime {
    /// 8-byte MCU `cmd=0x06` reply payload:
    /// `[0x01, year-2000, month, day, hour, min, sec, weekday]`
    pub fn to_mcu_time_payload(self) -> [u8; 8] {
        let yr = (self.year - 2000).clamp(0, 255) as u8;
        [
            0x01,
            yr,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.weekday,
        ]
    }

    pub fn date_key(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn format_iso_local(&self) -> String {
        let sign = if self.utc_offset_secs >= 0 { '+' } else { '-' };
        let abs = self.utc_offset_secs.unsigned_abs();
        let oh = abs / 3600;
        let om = (abs % 3600) / 60;
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second, sign, oh, om
        )
    }
}

/// Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
pub fn civil_from_days(days_since_epoch: i64) -> (i32, u8, u8) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = y + if m <= 2 { 1 } else { 0 };
    (y as i32, m as u8, d as u8)
}

pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Returns C `tm_wday`: 0 = Sunday .. 6 = Saturday.
pub fn weekday_from_days(days_since_epoch: i64) -> u8 {
    // 1970-01-01 was Thursday (4).
    ((days_since_epoch + 4).rem_euclid(7)) as u8
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DstRule {
    month: u8,          // 1..=12
    week: u8,           // 1..=5 (5 = last occurrence)
    weekday: u8,        // 0=Sun..=6=Sat
    time_of_day_s: i64, // seconds after local midnight (default 7200 = 02:00:00)
}

/// Pure-Rust POSIX TZ parser supporting `STDoffset[DST[offset],start/time,end/time]`
/// with `Mm.w.d[/time]` rules (no zoneinfo files needed on embedded Linux).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PosixTz {
    /// Standard offset east of UTC in seconds (POSIX sign inverted: `PST8` => `-28800`).
    pub std_offset_secs: i32,
    /// Optional DST rule: (dst_offset_secs, start_rule, end_rule).
    dst: Option<(i32, DstRule, DstRule)>,
}

impl Default for PosixTz {
    fn default() -> Self {
        Self::parse("UTC0").unwrap()
    }
}

impl PosixTz {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let s = spec.trim();
        if s.is_empty() {
            return Err("empty POSIX TZ string".to_string());
        }
        let (std_name, rest) = take_tz_name(s)?;
        if std_name.is_empty() {
            return Err(format!("missing std name in TZ '{spec}'"));
        }
        let (std_posix_offset, rest) = parse_offset(rest).unwrap_or((0, rest));
        let std_offset_secs = -std_posix_offset;

        if rest.is_empty() {
            return Ok(Self {
                std_offset_secs,
                dst: None,
            });
        }

        let (dst_name, rest) = take_tz_name(rest)?;
        if dst_name.is_empty() {
            return Ok(Self {
                std_offset_secs,
                dst: None,
            });
        }
        let (dst_offset_secs, rest) = if rest.starts_with(',') || rest.is_empty() {
            (std_offset_secs + 3600, rest)
        } else {
            let (off, r) = parse_offset(rest)?;
            (-off, r)
        };

        let rest = rest
            .strip_prefix(',')
            .ok_or_else(|| format!("missing DST start rule in TZ '{spec}'"))?;
        let (start_s, end_s) = rest
            .split_once(',')
            .ok_or_else(|| format!("missing DST end rule in TZ '{spec}'"))?;

        let start = parse_dst_rule(start_s)?;
        let end = parse_dst_rule(end_s)?;
        Ok(Self {
            std_offset_secs,
            dst: Some((dst_offset_secs, start, end)),
        })
    }

    pub fn local_from_unix(&self, unix_secs: i64) -> LocalDateTime {
        let (offset_secs, is_dst) = self.offset_and_dst(unix_secs);
        let local_secs = unix_secs + offset_secs as i64;
        let days = local_secs.div_euclid(86_400);
        let sod = local_secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let weekday = weekday_from_days(days);
        LocalDateTime {
            year,
            month,
            day,
            hour: (sod / 3600) as u8,
            minute: ((sod % 3600) / 60) as u8,
            second: (sod % 60) as u8,
            weekday,
            is_dst,
            utc_offset_secs: offset_secs,
        }
    }

    pub fn offset_and_dst(&self, unix_secs: i64) -> (i32, bool) {
        let Some((dst_offset_secs, start, end)) = self.dst else {
            return (self.std_offset_secs, false);
        };
        let approx_days = (unix_secs + self.std_offset_secs as i64).div_euclid(86_400);
        let (year, _, _) = civil_from_days(approx_days);

        // Start transition occurs while standard time is active.
        let start_utc = rule_to_unix(year, start, self.std_offset_secs);
        // End transition occurs while DST is active.
        let end_utc = rule_to_unix(year, end, dst_offset_secs);

        let is_dst = if start_utc < end_utc {
            // Northern hemisphere
            unix_secs >= start_utc && unix_secs < end_utc
        } else {
            // Southern hemisphere
            unix_secs >= start_utc || unix_secs < end_utc
        };

        if is_dst {
            (dst_offset_secs, true)
        } else {
            (self.std_offset_secs, false)
        }
    }
}

fn rule_to_unix(year: i32, rule: DstRule, offset_secs: i32) -> i64 {
    let first_day = days_from_civil(year, rule.month, 1);
    let first_wday = weekday_from_days(first_day);
    let delta = (rule.weekday as i64 - first_wday as i64).rem_euclid(7);
    let mut day_of_month = 1 + delta + ((rule.week as i64 - 1) * 7);
    let dim = days_in_month(year, rule.month) as i64;
    while day_of_month > dim {
        day_of_month -= 7;
    }
    let local_midnight_days = days_from_civil(year, rule.month, day_of_month as u8);
    local_midnight_days * 86_400 + rule.time_of_day_s - offset_secs as i64
}

fn take_tz_name(s: &str) -> Result<(&str, &str), String> {
    if let Some(after_lt) = s.strip_prefix('<') {
        let end = after_lt
            .find('>')
            .ok_or_else(|| format!("unterminated '<' in TZ name '{s}'"))?;
        Ok((&after_lt[..end], &after_lt[end + 1..]))
    } else {
        let end = s
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(s.len());
        Ok((&s[..end], &s[end..]))
    }
}

/// Parses POSIX offset `[+-]hh[:mm[:ss]]`.
fn parse_offset(s: &str) -> Result<(i32, &str), String> {
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1i32, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1i32, r)
    } else {
        (1i32, s)
    };
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == ':'))
        .unwrap_or(rest.len());
    if end == 0 {
        return Err(format!("expected offset in '{s}'"));
    }
    let secs = parse_hms(&rest[..end])?;
    Ok((sign * secs as i32, &rest[end..]))
}

fn parse_hms(s: &str) -> Result<i64, String> {
    let mut parts = s.split(':');
    let h: i64 = parts
        .next()
        .ok_or_else(|| format!("invalid time '{s}'"))?
        .parse()
        .map_err(|_| format!("invalid hour in '{s}'"))?;
    let m: i64 = match parts.next() {
        Some(v) => v.parse().map_err(|_| format!("invalid minute in '{s}'"))?,
        None => 0,
    };
    let sec: i64 = match parts.next() {
        Some(v) => v.parse().map_err(|_| format!("invalid second in '{s}'"))?,
        None => 0,
    };
    if parts.next().is_some() {
        return Err(format!("too many fields in time '{s}'"));
    }
    Ok(h * 3600 + m * 60 + sec)
}

fn parse_dst_rule(s: &str) -> Result<DstRule, String> {
    let (date_part, time_part) = match s.split_once('/') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let rule = date_part
        .strip_prefix('M')
        .ok_or_else(|| format!("only M<m>.<w>.<d> DST rules supported, got '{s}'"))?;
    let mut parts = rule.split('.');
    let month: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .filter(|m| (1..=12).contains(m))
        .ok_or_else(|| format!("invalid month in rule '{s}'"))?;
    let week: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .filter(|w| (1..=5).contains(w))
        .ok_or_else(|| format!("invalid week in rule '{s}'"))?;
    let weekday: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .filter(|d| *d <= 6)
        .ok_or_else(|| format!("invalid weekday in rule '{s}'"))?;
    if parts.next().is_some() {
        return Err(format!("extra fields in DST rule '{s}'"));
    }
    let time_of_day_s = match time_part {
        Some(t) => parse_hms(t)?,
        None => 2 * 3600,
    };
    Ok(DstRule {
        month,
        week,
        weekday,
        time_of_day_s,
    })
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_local(tz: &PosixTz) -> LocalDateTime {
    tz.local_from_unix(now_unix_secs() as i64)
}

/// Build a standard 48-byte SNTP v4 client request packet (LI=0, VN=4, Mode=3).
pub fn build_sntp_request() -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0] = 0x23;
    pkt
}

/// Parse the Transmit Timestamp (bytes 40..48) from an SNTP response into Unix `(secs, nsecs)`.
pub fn parse_sntp_response(buf: &[u8]) -> Result<(u64, u32), String> {
    if buf.len() < 48 {
        return Err(format!("SNTP reply too short: {} bytes", buf.len()));
    }
    let mode = buf[0] & 0x07;
    if mode != 4 && mode != 5 {
        return Err(format!("unexpected SNTP mode: {mode}"));
    }
    let stratum = buf[1];
    if stratum == 0 {
        return Err("SNTP Kiss-o'-Death (stratum 0)".to_string());
    }
    let ntp_secs = u32::from_be_bytes([buf[40], buf[41], buf[42], buf[43]]) as u64;
    if ntp_secs < NTP_UNIX_OFFSET {
        return Err("SNTP timestamp predates Unix epoch".to_string());
    }
    let ntp_frac = u32::from_be_bytes([buf[44], buf[45], buf[46], buf[47]]) as u64;
    let unix_secs = ntp_secs - NTP_UNIX_OFFSET;
    let nsecs = ((ntp_frac * 1_000_000_000) >> 32) as u32;
    Ok((unix_secs, nsecs))
}

/// Query an NTP server over UDP and return Unix `(secs, nsecs)`.
pub async fn query_sntp(server: &str, port: u16, timeout: Duration) -> Result<(u64, u32), String> {
    let target = (server, port)
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve NTP server {server}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no addresses for NTP server {server}:{port}"))?;

    let bind_addr = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| format!("failed to bind UDP socket for SNTP: {e}"))?;
    sock.connect(target)
        .await
        .map_err(|e| format!("failed to connect SNTP socket to {target}: {e}"))?;

    let req = build_sntp_request();
    sock.send(&req)
        .await
        .map_err(|e| format!("SNTP send failed: {e}"))?;

    let mut resp = [0u8; 48];
    let n = tokio::time::timeout(timeout, sock.recv(&mut resp))
        .await
        .map_err(|_| format!("SNTP timeout querying {target}"))?
        .map_err(|e| format!("SNTP recv failed: {e}"))?;

    parse_sntp_response(&resp[..n])
}

/// Apply Unix timestamp to the system clock via `clock_settime(CLOCK_REALTIME, ...)`.
#[cfg(unix)]
pub fn set_system_clock(unix_secs: u64, nsecs: u32) -> Result<(), String> {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    ts.tv_sec = unix_secs
        .try_into()
        .map_err(|_| "timestamp overflow for timespec".to_string())?;
    ts.tv_nsec = nsecs as _;
    let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "clock_settime failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(unix))]
pub fn set_system_clock(_unix_secs: u64, _nsecs: u32) -> Result<(), String> {
    Err("clock_settime unsupported on this platform".to_string())
}

/// Perform one SNTP sync attempt and apply clock if permitted.
pub async fn sync_once(server: &str, port: u16) -> Result<u64, String> {
    let (unix_secs, nsecs) = query_sntp(server, port, Duration::from_secs(3)).await?;
    debug!(unix_secs, nsecs, server, "SNTP response received");
    match set_system_clock(unix_secs, nsecs) {
        Ok(()) => {
            info!(unix_secs, server, "system clock synchronized via SNTP");
        }
        Err(e) => {
            warn!(error = %e, server, "SNTP succeeded but failed to set system clock");
        }
    }
    Ok(unix_secs)
}

/// Try each configured NTP server in order until one succeeds.
pub async fn sync_any(servers: &[String], port: u16) -> Result<(String, u64), String> {
    if servers.is_empty() {
        return Err("no NTP servers configured".to_string());
    }
    let mut last_err = String::new();
    for server in servers {
        match sync_once(server, port).await {
            Ok(ts) => return Ok((server.clone(), ts)),
            Err(e) => {
                warn!(server = %server, error = %e, "SNTP server failed, trying next");
                last_err = format!("{server}: {e}");
            }
        }
    }
    Err(format!("all NTP servers failed (last: {last_err})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_and_weekday_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday_from_days(0), 4); // Thursday
        assert_eq!(days_from_civil(2026, 12, 25), 20812);
        assert_eq!(civil_from_days(20812), (2026, 12, 25));
        assert_eq!(weekday_from_days(20812), 5); // Friday
    }

    #[test]
    fn posix_tz_pst_pdt_spring_forward() {
        let tz = PosixTz::parse("PST8PDT,M3.2.0,M11.1.0").unwrap();
        // 2026 US spring forward: Sunday March 8, 2026 at 02:00 PST (10:00 UTC).
        let before = days_from_civil(2026, 3, 8) * 86_400 + 9 * 3600 + 59 * 60 + 59;
        let dt_before = tz.local_from_unix(before);
        assert!(!dt_before.is_dst);
        assert_eq!(
            (
                dt_before.month,
                dt_before.day,
                dt_before.hour,
                dt_before.minute
            ),
            (3, 8, 1, 59)
        );
        assert_eq!(dt_before.weekday, 0); // Sunday
        assert_eq!(dt_before.utc_offset_secs, -8 * 3600);

        let after = before + 1;
        let dt_after = tz.local_from_unix(after);
        assert!(dt_after.is_dst);
        assert_eq!(
            (dt_after.month, dt_after.day, dt_after.hour, dt_after.minute),
            (3, 8, 3, 0)
        );
        assert_eq!(dt_after.utc_offset_secs, -7 * 3600);
    }

    #[test]
    fn posix_tz_pst_pdt_fall_back() {
        let tz = PosixTz::parse("PST8PDT,M3.2.0,M11.1.0").unwrap();
        // 2026 US fall back: Sunday Nov 1, 2026 at 02:00 PDT (09:00 UTC).
        let before = days_from_civil(2026, 11, 1) * 86_400 + 8 * 3600 + 59 * 60 + 59;
        let dt_before = tz.local_from_unix(before);
        assert!(dt_before.is_dst);
        assert_eq!(
            (
                dt_before.month,
                dt_before.day,
                dt_before.hour,
                dt_before.minute
            ),
            (11, 1, 1, 59)
        );

        let after = before + 1;
        let dt_after = tz.local_from_unix(after);
        assert!(!dt_after.is_dst);
        assert_eq!(
            (dt_after.month, dt_after.day, dt_after.hour, dt_after.minute),
            (11, 1, 1, 0)
        );
        assert_eq!(dt_after.utc_offset_secs, -8 * 3600);
    }

    #[test]
    fn posix_tz_utc_and_mcu_payload() {
        let tz = PosixTz::parse("UTC0").unwrap();
        let unix = days_from_civil(2026, 12, 25) * 86_400 + 14 * 3600 + 30 * 60 + 45;
        let dt = tz.local_from_unix(unix);
        assert!(!dt.is_dst);
        assert_eq!(dt.to_mcu_time_payload(), [0x01, 26, 12, 25, 14, 30, 45, 5]);
    }

    #[test]
    fn sntp_request_and_response() {
        let req = build_sntp_request();
        assert_eq!(req.len(), 48);
        assert_eq!(req[0], 0x23);

        let mut resp = [0u8; 48];
        resp[0] = 0x24; // VN=4, Mode=4 (server)
        resp[1] = 2; // stratum 2
        let target_unix: u64 = 1_766_620_000;
        let ntp_secs = (target_unix + NTP_UNIX_OFFSET) as u32;
        resp[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
        resp[44..48].copy_from_slice(&0x8000_0000u32.to_be_bytes()); // 0.5s

        let (s, ns) = parse_sntp_response(&resp).unwrap();
        assert_eq!(s, target_unix);
        assert_eq!(ns, 500_000_000);
    }

    #[test]
    fn detect_clock_jump_normal_progression() {
        let base = 1_767_225_600u64;
        assert_eq!(
            detect_clock_jump(base, 120, base + 120, CLOCK_JUMP_THRESHOLD_SECS),
            None
        );
        assert_eq!(
            detect_clock_jump(base, 120, base + 150, CLOCK_JUMP_THRESHOLD_SECS),
            None
        );
        assert_eq!(
            detect_clock_jump(base, 120, base + 61, CLOCK_JUMP_THRESHOLD_SECS),
            None
        );
        assert_eq!(
            detect_clock_jump(base, 120, base + 180, CLOCK_JUMP_THRESHOLD_SECS),
            None
        );
        assert_eq!(
            detect_clock_jump(base, 120, base + 60, CLOCK_JUMP_THRESHOLD_SECS),
            None
        );
    }

    #[test]
    fn detect_clock_jump_backward() {
        let base = 1_767_225_600u64;
        // Observed sepcamera stale RTC restore (-9h53m = -35574s).
        assert_eq!(
            detect_clock_jump(base, 10, base + 10 - 35_574, CLOCK_JUMP_THRESHOLD_SECS),
            Some(-35_574)
        );
        assert_eq!(
            detect_clock_jump(base, 120, base + 59, CLOCK_JUMP_THRESHOLD_SECS),
            Some(-61)
        );
        // Jump back to 1970 epoch.
        let epoch_drift = -((base + 10) as i64);
        assert_eq!(
            detect_clock_jump(base, 10, 0, CLOCK_JUMP_THRESHOLD_SECS),
            Some(epoch_drift)
        );
    }

    #[test]
    fn detect_clock_jump_forward() {
        let base = 1_767_225_600u64;
        assert_eq!(
            detect_clock_jump(base, 10, base + 130, CLOCK_JUMP_THRESHOLD_SECS),
            Some(120)
        );
        assert_eq!(
            detect_clock_jump(base, 10, base + 3_610, CLOCK_JUMP_THRESHOLD_SECS),
            Some(3_600)
        );
    }
}
