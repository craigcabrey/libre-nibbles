use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tracing::{debug, info, warn};

use crate::mcu::sepcam_ipc::IPC_HEADER_LEN;
use crate::ntp;
use crate::state::{FeedHistoryEntry, SharedState, StateEvent, MAX_HISTORY_ENTRIES};

/// `sepcamera` alarm report IPC message ID (1502 decimal).
pub const MSG_ID_ALARM_REPORT: u16 = 0x05de;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlarmEvent {
    Pet { cx: i32, cy: i32, area: u32 },
    Motion { state: i32 },
    Sound { state: i32 },
    CatFace { id: i32, cx: i32, area: u32 },
}

/// Parse a single `/tmp/.SDK_IPC_LINK` frame payload into a typed `AlarmEvent`.
/// Only handles `msg_id == 0x05de` (1502) with NUL-terminated JSON:
/// `{"AlarmReport.info":{"AlarmType":21,"Idx":cx,"Val":cy,"AlarmSta":area_px2,...}}`
pub fn parse_ipc_alarm_frame(msg_id: u16, payload: &[u8]) -> Option<AlarmEvent> {
    if msg_id != MSG_ID_ALARM_REPORT {
        return None;
    }
    let end = payload
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(payload.len());
    if end == 0 {
        return None;
    }
    let root: Value = serde_json::from_slice(&payload[..end]).ok()?;
    let info = root.get("AlarmReport.info")?.as_object()?;
    let alarm_type = info.get("AlarmType")?.as_i64()?;
    let idx = info.get("Idx").and_then(Value::as_i64).unwrap_or(0) as i32;
    let val = info.get("Val").and_then(Value::as_i64).unwrap_or(0) as i32;
    let sta_raw = info.get("AlarmSta").and_then(Value::as_i64).unwrap_or(0);

    match alarm_type {
        21 => Some(AlarmEvent::Pet {
            cx: idx,
            cy: val,
            area: sta_raw.clamp(0, u32::MAX as i64) as u32,
        }),
        2 => Some(AlarmEvent::Motion {
            state: sta_raw as i32,
        }),
        13 => Some(AlarmEvent::Sound {
            state: sta_raw as i32,
        }),
        23 => Some(AlarmEvent::CatFace {
            id: idx,
            cx: val,
            area: sta_raw.clamp(0, u32::MAX as i64) as u32,
        }),
        _ => None,
    }
}

/// Completed pet visit emitted by `PetSessionTracker::tick` when a session
/// times out and lasted at least its mode-specific dwell duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PetVisitCompleted {
    pub mode: String,
    pub duration_secs: u32,
    pub ts_unix: u64,
}

/// Tracks a single active pet presence/eating session with sticky eating promotion
/// and dwell-time filtering.
#[derive(Debug, Clone)]
pub struct PetSessionTracker {
    eating_area_threshold: u32,
    pet_timeout_secs: u64,
    presence_dwell_secs: u64,
    eating_dwell_secs: u64,
    pub active: bool,
    pub mode_eating: bool,
    pub started_at: u64,
    pub last_seen_at: u64,
    pub reported: bool,
}

impl PetSessionTracker {
    pub fn new(
        eating_area_threshold: u32,
        pet_timeout_secs: u64,
        presence_dwell_secs: u64,
        eating_dwell_secs: u64,
    ) -> Self {
        Self {
            eating_area_threshold,
            pet_timeout_secs,
            presence_dwell_secs,
            eating_dwell_secs,
            active: false,
            mode_eating: false,
            started_at: 0,
            last_seen_at: 0,
            reported: false,
        }
    }

    /// Record a pet detection event at `now_secs` with bounding-box `area`.
    /// Returns `true` if `active` or `mode_eating` changed.
    pub fn on_pet(&mut self, now_secs: u64, area: u32) -> bool {
        let is_eating = area > self.eating_area_threshold;
        if !self.active {
            self.active = true;
            self.mode_eating = is_eating;
            self.started_at = now_secs;
            self.last_seen_at = now_secs;
            self.reported = false;
            return true;
        }
        self.last_seen_at = now_secs;
        if !self.mode_eating && is_eating {
            self.mode_eating = true;
            return true;
        }
        false
    }

    /// Advance the session timer. When timed out (`now - last_seen_at >= pet_timeout_secs`),
    /// closes the session and returns `Some(PetVisitCompleted)` if it met its dwell threshold.
    pub fn tick(&mut self, now_secs: u64) -> Option<PetVisitCompleted> {
        if !self.active {
            return None;
        }
        if now_secs.saturating_sub(self.last_seen_at) < self.pet_timeout_secs {
            return None;
        }
        let duration = self.last_seen_at.saturating_sub(self.started_at);
        let eating = self.mode_eating;
        let dwell = if eating {
            self.eating_dwell_secs
        } else {
            self.presence_dwell_secs
        };
        let completed = if !self.reported && duration >= dwell {
            Some(PetVisitCompleted {
                mode: if eating {
                    "eating".to_string()
                } else {
                    "presence".to_string()
                },
                duration_secs: duration.min(u32::MAX as u64) as u32,
                ts_unix: self.last_seen_at,
            })
        } else {
            None
        };
        self.active = false;
        self.mode_eating = false;
        self.reported = true;
        completed
    }
}

/// Incremental decoder for 28-byte LE `sepcam_ipc_hdr` frames from `/tmp/.SDK_IPC_LINK`.
#[derive(Debug, Default)]
struct AlarmFrameDecoder {
    buf: Vec<u8>,
}

impl AlarmFrameDecoder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
        }
    }

    fn feed(&mut self, data: &[u8]) -> Vec<AlarmEvent> {
        self.buf.extend_from_slice(data);
        let mut events = Vec::new();
        while self.buf.len() >= IPC_HEADER_LEN {
            let msg_id = u16::from_le_bytes([self.buf[16], self.buf[17]]);
            let total_len =
                u32::from_le_bytes([self.buf[20], self.buf[21], self.buf[22], self.buf[23]])
                    as usize;
            if !(IPC_HEADER_LEN..=65_536).contains(&total_len) {
                self.buf.drain(..1);
                continue;
            }
            if self.buf.len() < total_len {
                break;
            }
            if let Some(ev) = parse_ipc_alarm_frame(msg_id, &self.buf[IPC_HEADER_LEN..total_len]) {
                events.push(ev);
            }
            self.buf.drain(..total_len);
        }
        events
    }
}

async fn set_ipc_connected(shared: &SharedState, connected: bool) {
    let changed = {
        let mut st = shared.state.write().await;
        let prev = st.detection.ipc_connected;
        st.detection.ipc_connected = connected;
        prev != connected
    };
    if changed {
        shared.emit(StateEvent::DetectionChanged);
    }
}

async fn handle_alarm_event(
    shared: &SharedState,
    tracker: &mut PetSessionTracker,
    event: AlarmEvent,
    now_u: u64,
) {
    let mut emit_change = false;
    {
        let mut st = shared.state.write().await;
        match event {
            AlarmEvent::Pet { cx, cy, area } => {
                debug!(cx, cy, area, "IPC pet alarm");
                st.detection.last_pet_unix = Some(now_u);
                st.detection.last_pet_area = Some(area);
                let changed = tracker.on_pet(now_u, area);
                st.detection.pet_detected = tracker.active;
                st.detection.pet_eating = tracker.mode_eating;
                if tracker.mode_eating {
                    st.detection.last_eating_unix = Some(now_u);
                }
                emit_change = changed;
            }
            AlarmEvent::Motion { state } => {
                debug!(state, "IPC motion alarm");
                if state != 0 {
                    if !st.detection.motion_active {
                        emit_change = true;
                    }
                    st.detection.motion_active = true;
                    st.detection.last_motion_unix = Some(now_u);
                }
            }
            AlarmEvent::Sound { state } => {
                debug!(state, "IPC sound alarm");
                if state != 0 {
                    if !st.detection.sound_active {
                        emit_change = true;
                    }
                    st.detection.sound_active = true;
                    st.detection.last_sound_unix = Some(now_u);
                }
            }
            AlarmEvent::CatFace { id, cx, area } => {
                debug!(id, cx, area, "IPC cat face alarm");
            }
        }
    }
    if emit_change {
        shared.emit(StateEvent::DetectionChanged);
    }
}

async fn tick_expiries(shared: &SharedState, tracker: &mut PetSessionTracker, now_u: u64) {
    let det_cfg = &shared.config.detection;
    let was_active = tracker.active;
    let completed = tracker.tick(now_u);
    let session_closed = was_active && !tracker.active;

    let mut emit_change = session_closed;
    {
        let mut st = shared.state.write().await;
        if st.detection.motion_active {
            if let Some(last) = st.detection.last_motion_unix {
                if now_u.saturating_sub(last) >= det_cfg.motion_hold_secs {
                    st.detection.motion_active = false;
                    emit_change = true;
                }
            }
        }
        if st.detection.sound_active {
            if let Some(last) = st.detection.last_sound_unix {
                if now_u.saturating_sub(last) >= det_cfg.sound_hold_secs {
                    st.detection.sound_active = false;
                    emit_change = true;
                }
            }
        }
        if session_closed {
            st.detection.pet_detected = false;
            st.detection.pet_eating = false;
        }
        if let Some(ref visit) = completed {
            st.detection.pet_visits_today = st.detection.pet_visits_today.saturating_add(1);
            if visit.mode == "eating" {
                st.detection.last_eating_duration_secs = Some(visit.duration_secs);
            }
            let local = shared.tz.local_from_unix(visit.ts_unix as i64);
            if st.history.len() >= MAX_HISTORY_ENTRIES {
                st.history.pop_front();
            }
            st.history.push_back(FeedHistoryEntry {
                ts_unix: visit.ts_unix,
                ts_local: local.format_iso_local(),
                source: "pet_visit".to_string(),
                portions: 0,
                note: Some(format!("{} ({}s)", visit.mode, visit.duration_secs)),
            });
            info!(
                mode = %visit.mode,
                duration_secs = visit.duration_secs,
                "pet visit completed"
            );
        }
    }

    if let Some(visit) = completed {
        shared.emit(StateEvent::PetVisitCompleted {
            mode: visit.mode,
            duration_secs: visit.duration_secs,
            ts_unix: visit.ts_unix,
        });
    }
    if emit_change {
        shared.emit(StateEvent::DetectionChanged);
    }
}

/// Read-only `/tmp/.SDK_IPC_LINK` alarm listener for `sepcamera` NPU detections.
/// Never writes to the IPC socket and never blocks MCU/HTTP if `sepcamera` is absent.
pub async fn run_alarm_listener(shared: SharedState) {
    let socket_path = shared.config.sepcam_socket.clone();
    let det_cfg = &shared.config.detection;
    let mut tracker = PetSessionTracker::new(
        det_cfg.eating_area_threshold,
        det_cfg.pet_timeout_secs,
        det_cfg.presence_dwell_secs,
        det_cfg.eating_dwell_secs,
    );
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut backoff_ms: u64 = 500;
    let mut buf = [0u8; 2048];

    info!(socket = %socket_path, "starting sepcamera IPC alarm listener");

    loop {
        match UnixStream::connect(&socket_path).await {
            Ok(mut stream) => {
                info!(socket = %socket_path, "alarm listener connected to sepcamera IPC");
                backoff_ms = 500;
                set_ipc_connected(&shared, true).await;
                let mut decoder = AlarmFrameDecoder::new();

                loop {
                    tokio::select! {
                        res = stream.read(&mut buf) => {
                            match res {
                                Ok(0) => {
                                    warn!(socket = %socket_path, "sepcamera IPC alarm socket closed");
                                    break;
                                }
                                Ok(n) => {
                                    let now_u = ntp::now_unix_secs();
                                    for ev in decoder.feed(&buf[..n]) {
                                        handle_alarm_event(&shared, &mut tracker, ev, now_u).await;
                                    }
                                }
                                Err(e) => {
                                    warn!(socket = %socket_path, error = %e, "sepcamera IPC alarm read failed");
                                    break;
                                }
                            }
                        }
                        _ = ticker.tick() => {
                            tick_expiries(&shared, &mut tracker, ntp::now_unix_secs()).await;
                        }
                    }
                }
                set_ipc_connected(&shared, false).await;
            }
            Err(e) => {
                debug!(socket = %socket_path, error = %e, retry_ms = backoff_ms, "alarm listener waiting for sepcamera IPC");
                set_ipc_connected(&shared, false).await;
                let deadline = tokio::time::Instant::now() + Duration::from_millis(backoff_ms);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = ticker.tick() => {
                            tick_expiries(&shared, &mut tracker, ntp::now_unix_secs()).await;
                        }
                    }
                }
                backoff_ms = (backoff_ms * 2).min(30_000);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_ipc_packet(msg_id: u16, payload: &[u8]) -> Vec<u8> {
        let total_len = (IPC_HEADER_LEN + payload.len()) as u32;
        let mut out = vec![0u8; IPC_HEADER_LEN];
        out[..4].copy_from_slice(b"sepc");
        out[16..18].copy_from_slice(&msg_id.to_le_bytes());
        out[20..24].copy_from_slice(&total_len.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_all_alarm_types_and_ignores_unrelated_msgs() {
        let pet_json =
            br#"{"AlarmReport.info":{"AlarmType":21,"Idx":320,"Val":240,"AlarmSta":512000}}"#;
        let mut pet_payload = pet_json.to_vec();
        pet_payload.push(0);
        assert_eq!(
            parse_ipc_alarm_frame(MSG_ID_ALARM_REPORT, &pet_payload),
            Some(AlarmEvent::Pet {
                cx: 320,
                cy: 240,
                area: 512_000,
            })
        );

        let motion_json = br#"{"AlarmReport.info":{"AlarmType":2,"Idx":0,"Val":0,"AlarmSta":1}}"#;
        assert_eq!(
            parse_ipc_alarm_frame(MSG_ID_ALARM_REPORT, motion_json),
            Some(AlarmEvent::Motion { state: 1 })
        );

        let sound_json = br#"{"AlarmReport.info":{"AlarmType":13,"AlarmSta":1}}"#;
        assert_eq!(
            parse_ipc_alarm_frame(MSG_ID_ALARM_REPORT, sound_json),
            Some(AlarmEvent::Sound { state: 1 })
        );

        let face_json =
            br#"{"AlarmReport.info":{"AlarmType":23,"Idx":7,"Val":410,"AlarmSta":98000}}"#;
        assert_eq!(
            parse_ipc_alarm_frame(MSG_ID_ALARM_REPORT, face_json),
            Some(AlarmEvent::CatFace {
                id: 7,
                cx: 410,
                area: 98_000,
            })
        );

        // Wrong msg_id ignored.
        assert_eq!(parse_ipc_alarm_frame(0x272a, pet_json), None);
        // Unknown AlarmType ignored.
        assert_eq!(
            parse_ipc_alarm_frame(
                MSG_ID_ALARM_REPORT,
                br#"{"AlarmReport.info":{"AlarmType":99,"AlarmSta":1}}"#
            ),
            None
        );
        // Invalid JSON ignored.
        assert_eq!(parse_ipc_alarm_frame(MSG_ID_ALARM_REPORT, b"{bad"), None);
    }

    #[test]
    fn alarm_frame_decoder_handles_split_reads_and_noise() {
        let mut dec = AlarmFrameDecoder::new();
        let noise = build_ipc_packet(0x0846, b"{\"other\":1}\0");
        let mut pet_payload =
            br#"{"AlarmReport.info":{"AlarmType":21,"Idx":100,"Val":200,"AlarmSta":300000}}"#
                .to_vec();
        pet_payload.push(0);
        let pet = build_ipc_packet(MSG_ID_ALARM_REPORT, &pet_payload);
        let mut stream = Vec::new();
        stream.extend_from_slice(&noise);
        stream.extend_from_slice(&pet);

        assert!(dec.feed(&stream[..17]).is_empty());
        let events = dec.feed(&stream[17..]);
        assert_eq!(
            events,
            vec![AlarmEvent::Pet {
                cx: 100,
                cy: 200,
                area: 300_000,
            }]
        );
    }

    #[test]
    fn pet_session_tracker_presence_vs_sticky_eating_and_dwell() {
        let mut t = PetSessionTracker::new(460_800, 10, 5, 10);

        // Presence session lasting 6s (>= 5s dwell) -> emits presence.
        assert!(t.on_pet(100, 200_000));
        assert!(t.active);
        assert!(!t.mode_eating);
        assert!(!t.on_pet(106, 200_000));
        assert!(t.tick(115).is_none()); // 9s since last seen < 10s timeout
        assert_eq!(
            t.tick(116),
            Some(PetVisitCompleted {
                mode: "presence".to_string(),
                duration_secs: 6,
                ts_unix: 106,
            })
        );
        assert!(!t.active);

        // Brief transient presence (3s < 5s dwell) -> suppressed.
        assert!(t.on_pet(200, 100_000));
        assert!(!t.on_pet(203, 100_000));
        assert_eq!(t.tick(213), None);
        assert!(!t.active);

        // Starts as presence, promotes to eating (sticky even when area drops), 12s >= 10s dwell.
        assert!(t.on_pet(300, 200_000));
        assert!(!t.mode_eating);
        assert!(t.on_pet(304, 500_000)); // promotes!
        assert!(t.mode_eating);
        assert!(!t.on_pet(312, 100_000)); // area drops, stays eating
        assert!(t.mode_eating);
        assert_eq!(
            t.tick(322),
            Some(PetVisitCompleted {
                mode: "eating".to_string(),
                duration_secs: 12,
                ts_unix: 312,
            })
        );

        // Eating session shorter than eating_dwell_secs (8s < 10s) -> suppressed.
        assert!(t.on_pet(400, 500_000));
        assert!(!t.on_pet(408, 500_000));
        assert_eq!(t.tick(418), None);
        assert!(!t.active);
    }
}
