pub mod dp;
pub mod frame;
pub mod sepcam_ipc;
pub mod uart;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::ntp;
use crate::state::{RawDpRecord, SharedState, StateEvent};
use crate::wifi::WifiHandle;

use self::dp::{
    self as mcu_dp, DpEntry, DpWireType, MealSlot, DP_FAULT_BITMAP, DP_FEED_REPORT, DP_FEED_STATE,
    DP_INDICATOR_LED, DP_MANUAL_FEED, DP_MEAL_PLAN, DP_PLAY_MEAL_CALL_AUDIO,
};
use self::frame::{Command, Frame};

pub trait McuTransport: Send {
    fn send_frame<'a>(
        &'a mut self,
        frame: &'a Frame,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    fn recv_frame<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Frame, String>> + Send + 'a>>;

    #[allow(dead_code)] // Transport liveness hook reserved for diagnostics/Phase 2.
    fn is_connected(&self) -> bool;
}

#[derive(Debug)]
pub enum FeedOutcome {
    Dispatched { portions: u8 },
    Cooldown { retry_after_secs: u64 },
    InvalidPortions { requested: u8, max: u8 },
    TransportError(String),
}

#[derive(Debug)]
pub enum McuCommand {
    Feed {
        portions: u8,
        source: String,
        force: bool,
        reply: oneshot::Sender<FeedOutcome>,
    },
    SetIndicatorLed {
        on: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    WriteMealPlanRaw {
        bytes: Vec<u8>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    WriteMealPlanSlots {
        slots: Vec<MealSlot>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    #[allow(dead_code)] // Reserved for Phase 2 audio playback control.
    PlayAudio {
        index: u32,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RawDp {
        dp_id: u8,
        wire_type: DpWireType,
        value: Vec<u8>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    #[allow(dead_code)] // Reserved for Phase 2 manual DP refresh.
    QueryAll {
        reply: oneshot::Sender<Result<(), String>>,
    },
    SyncTimeNow {
        reply: oneshot::Sender<Result<(), String>>,
    },
    NotifyWifiStatus {
        code: u8,
    },
}

#[derive(Clone)]
pub struct CommandHandle {
    tx: mpsc::Sender<McuCommand>,
}

impl CommandHandle {
    pub fn new(tx: mpsc::Sender<McuCommand>) -> Self {
        Self { tx }
    }

    pub async fn feed(&self, portions: u8, source: impl Into<String>, force: bool) -> FeedOutcome {
        let (reply, rx) = oneshot::channel();
        let cmd = McuCommand::Feed {
            portions,
            source: source.into(),
            force,
            reply,
        };
        if self.tx.send(cmd).await.is_err() {
            return FeedOutcome::TransportError("MCU supervisor channel closed".to_string());
        }
        rx.await.unwrap_or_else(|_| {
            FeedOutcome::TransportError("MCU supervisor dropped reply".to_string())
        })
    }

    pub async fn set_indicator_led(&self, on: bool) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::SetIndicatorLed { on, reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    pub async fn write_meal_plan_raw(&self, bytes: Vec<u8>) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::WriteMealPlanRaw { bytes, reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    pub async fn write_meal_plan_slots(&self, slots: Vec<MealSlot>) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::WriteMealPlanSlots { slots, reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    #[allow(dead_code)] // Reserved for Phase 2 audio playback control.
    pub async fn play_audio(&self, index: u32) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::PlayAudio { index, reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    pub async fn send_raw_dp(
        &self,
        dp_id: u8,
        wire_type: DpWireType,
        value: Vec<u8>,
    ) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::RawDp {
                dp_id,
                wire_type,
                value,
                reply,
            })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    #[allow(dead_code)] // Reserved for Phase 2 manual DP refresh.
    pub async fn query_all(&self) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::QueryAll { reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    pub async fn sync_time_now(&self) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(McuCommand::SyncTimeNow { reply })
            .await
            .map_err(|_| "MCU supervisor channel closed".to_string())?;
        rx.await
            .map_err(|_| "MCU supervisor dropped reply".to_string())?
    }

    pub async fn notify_wifi_status(&self, code: u8) {
        let _ = self.tx.send(McuCommand::NotifyWifiStatus { code }).await;
    }
}

pub struct McuSupervisor<T: McuTransport> {
    transport: T,
    shared: SharedState,
    rx: mpsc::Receiver<McuCommand>,
    startup_done: bool,
    pending_meal_plan_echo: Option<Vec<u8>>,
    wifi: Option<WifiHandle>,
}

impl<T: McuTransport> McuSupervisor<T> {
    pub fn new(transport: T, shared: SharedState, rx: mpsc::Receiver<McuCommand>) -> Self {
        Self {
            transport,
            shared,
            rx,
            startup_done: false,
            pending_meal_plan_echo: None,
            wifi: None,
        }
    }

    pub fn set_wifi_handle(&mut self, wifi: WifiHandle) {
        self.wifi = Some(wifi);
    }

    async fn run_startup(&mut self) {
        let frames = [
            Frame::product_info_query(),
            Frame::init(),
            Frame::dp_query_all(),
            self.build_time_sync_frame(),
            Frame::wifi_online(),
        ];
        for frame in frames {
            if let Err(e) = self.transport.send_frame(&frame).await {
                warn!(cmd = ?frame.cmd, error = %e, "MCU startup frame failed");
                self.startup_done = false;
                self.set_connected(false).await;
                return;
            }
        }
        self.startup_done = true;
        self.set_connected(true).await;
        info!("MCU startup sequence completed");
    }

    fn build_time_sync_frame(&self) -> Frame {
        let local = ntp::now_local(&self.shared.tz);
        Frame::time_sync_reply(local.to_mcu_time_payload())
    }

    async fn set_connected(&self, connected: bool) {
        let changed = {
            let mut st = self.shared.state.write().await;
            let prev = st.mcu_connected;
            st.mcu_connected = connected;
            prev != connected
        };
        if changed {
            self.shared.emit(StateEvent::McuConnected { connected });
        }
    }

    async fn handle_command(&mut self, cmd: McuCommand) {
        match cmd {
            McuCommand::Feed {
                portions,
                source,
                force,
                reply,
            } => {
                let max = self.shared.config.max_portions;
                if portions == 0 || portions > max {
                    let _ = reply.send(FeedOutcome::InvalidPortions {
                        requested: portions,
                        max,
                    });
                    return;
                }
                if !force {
                    let now_u = ntp::now_unix_secs();
                    let rem = self
                        .shared
                        .state
                        .read()
                        .await
                        .cooldown_remaining_secs(now_u);
                    if rem > 0 {
                        let _ = reply.send(FeedOutcome::Cooldown {
                            retry_after_secs: rem,
                        });
                        return;
                    }
                }
                let dp = DpEntry::value_u32(DP_MANUAL_FEED, portions as u32);
                let frame = Frame::new(Command::DpCommand, dp.encode());
                match self.transport.send_frame(&frame).await {
                    Ok(()) => {
                        let ts_unix = ntp::now_unix_secs();
                        {
                            let mut st = self.shared.state.write().await;
                            st.record_feed(
                                portions,
                                &source,
                                Some(if force { "forced" } else { "manual" }.to_string()),
                                &self.shared.tz,
                            );
                            st.feed_state = "feeding".to_string();
                        }
                        self.shared.emit(StateEvent::FeedCompleted {
                            portions,
                            source,
                            ts_unix,
                        });
                        self.shared.emit(StateEvent::StateUpdated);
                        info!(portions, force, "dispatched manual feed command to MCU");
                        let _ = reply.send(FeedOutcome::Dispatched { portions });
                    }
                    Err(e) => {
                        self.startup_done = false;
                        self.set_connected(false).await;
                        let _ = reply.send(FeedOutcome::TransportError(e));
                    }
                }
            }
            McuCommand::SetIndicatorLed { on, reply } => {
                let dp = DpEntry::bool(DP_INDICATOR_LED, on);
                let frame = Frame::new(Command::DpCommand, dp.encode());
                let res = self.transport.send_frame(&frame).await;
                if res.is_ok() {
                    self.shared.state.write().await.indicator_led = on;
                    let _ = self.shared.persist().await;
                    self.shared.emit(StateEvent::StateUpdated);
                } else {
                    self.startup_done = false;
                    self.set_connected(false).await;
                }
                let _ = reply.send(res);
            }
            McuCommand::WriteMealPlanRaw { bytes, reply } => {
                let res = self.write_meal_plan(bytes).await;
                let _ = reply.send(res);
            }
            McuCommand::WriteMealPlanSlots { slots, reply } => {
                let max = self.shared.config.max_portions;
                for s in &slots {
                    if let Err(e) = s.validate(max) {
                        let _ = reply.send(Err(e));
                        return;
                    }
                }
                let raw = mcu_dp::encode_meal_plan(&slots);
                let res = self.write_meal_plan(raw).await;
                let _ = reply.send(res);
            }
            McuCommand::PlayAudio { index, reply } => {
                let dp = DpEntry::value_u32(DP_PLAY_MEAL_CALL_AUDIO, index);
                let frame = Frame::new(Command::DpCommand, dp.encode());
                let res = self.transport.send_frame(&frame).await;
                let _ = reply.send(res);
            }
            McuCommand::RawDp {
                dp_id,
                wire_type,
                value,
                reply,
            } => {
                let dp = DpEntry {
                    id: dp_id,
                    wire_type,
                    value,
                };
                let frame = Frame::new(Command::DpCommand, dp.encode());
                let res = self.transport.send_frame(&frame).await;
                let _ = reply.send(res);
            }
            McuCommand::QueryAll { reply } => {
                let res = self.transport.send_frame(&Frame::dp_query_all()).await;
                let _ = reply.send(res);
            }
            McuCommand::SyncTimeNow { reply } => {
                let frame = self.build_time_sync_frame();
                let res = self.transport.send_frame(&frame).await;
                let _ = reply.send(res);
            }
            McuCommand::NotifyWifiStatus { code } => {
                let frame = Frame::new(Command::WifiStatus, vec![code]);
                let _ = self.transport.send_frame(&frame).await;
            }
        }
    }

    async fn write_meal_plan(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        let hex = mcu_dp::encode_hex(&bytes);
        let dp = DpEntry::raw(DP_MEAL_PLAN, bytes.clone());
        let frame = Frame::new(Command::DpCommand, dp.encode());
        self.transport.send_frame(&frame).await?;
        self.pending_meal_plan_echo = Some(bytes.clone());
        {
            let mut st = self.shared.state.write().await;
            st.meal_plan_raw_hex = Some(hex);
            st.meal_plan_verified = false;
            st.meal_plan_slots = mcu_dp::decode_meal_plan(&bytes).unwrap_or_default();
        }
        let _ = self.shared.persist().await;
        // Request immediate status readback to verify MCU echo.
        let _ = self.transport.send_frame(&Frame::dp_query_all()).await;
        self.shared.emit(StateEvent::ScheduleUpdated);
        self.shared.emit(StateEvent::StateUpdated);
        Ok(())
    }

    async fn handle_incoming_frame(&mut self, frame: Frame) {
        let now_u = ntp::now_unix_secs();
        self.shared.state.write().await.mcu_last_rx_unix = Some(now_u);
        self.set_connected(true).await;

        match frame.cmd {
            Command::Heartbeat => {
                self.shared.state.write().await.mcu_last_heartbeat_unix = Some(now_u);
                let _ = self.transport.send_frame(&Frame::heartbeat_reply()).await;
            }
            Command::ProductInfo => {
                let text = String::from_utf8_lossy(&frame.payload).trim().to_string();
                info!(product_info = %text, "received MCU product info");
                self.shared.state.write().await.mcu_product_info = Some(text);
                self.shared.emit(StateEvent::StateUpdated);
            }
            Command::TimeSync => {
                info!("MCU requested time sync; replying with local POSIX TZ time");
                let reply = self.build_time_sync_frame();
                let _ = self.transport.send_frame(&reply).await;
            }
            Command::FactoryTest => {
                debug!("replying to MCU factory test");
                let _ = self
                    .transport
                    .send_frame(&Frame::factory_test_reply())
                    .await;
            }
            Command::ResetRequest => {
                // SAFETY: never wipe SSH/Wi-Fi/root config on MCU reset button press!
                warn!("MCU sent ResetRequest (0x04); ignoring destructive reset and emitting event only");
                self.shared.state.write().await.reset_requests_seen += 1;
                self.shared.emit(StateEvent::ResetRequested);
                self.shared.emit(StateEvent::StateUpdated);
                if self.shared.config.wifi.reset_button_triggers_ap
                    && self.shared.config.wifi.enabled
                {
                    if let Some(ref wifi) = self.wifi {
                        info!("physical reset button triggering Rescue AP mode");
                        if let Err(e) = wifi.enter_ap_mode("physical reset button").await {
                            warn!(error = %e, "failed to request Rescue AP mode from reset button");
                        }
                    }
                }
            }
            Command::DpStatus | Command::DpQuery | Command::DpCommand => {
                match mcu_dp::parse_dps(&frame.payload) {
                    Ok(dps) => self.apply_dps(dps, now_u).await,
                    Err(e) => warn!(error = %e, cmd = ?frame.cmd, "failed to parse MCU DP TLV"),
                }
            }
            Command::WifiStatus | Command::Init | Command::Unknown(_) => {
                debug!(cmd = ?frame.cmd, len = frame.payload.len(), "ignoring unhandled MCU frame");
            }
        }
    }

    async fn apply_dps(&mut self, dps: Vec<DpEntry>, now_u: u64) {
        let mut emit_state = false;
        let mut emit_schedule = false;
        let mut emit_fault: Option<(u8, bool)> = None;
        let mut emit_feed_report: Option<u8> = None;

        {
            let mut st = self.shared.state.write().await;
            for dp in dps {
                let hex = mcu_dp::encode_hex(&dp.value);
                let decoded = dp.describe();
                st.raw_dps.insert(
                    dp.id,
                    RawDpRecord {
                        dp_id: dp.id,
                        wire_type: dp.wire_type.to_byte(),
                        value_hex: hex.clone(),
                        decoded,
                        updated_unix: now_u,
                    },
                );
                emit_state = true;

                match dp.id {
                    DP_MEAL_PLAN => {
                        let is_empty_clear_echo = dp.value == [0x00]
                            && matches!(self.pending_meal_plan_echo.as_deref(), Some(&[]));
                        let verified = match self.pending_meal_plan_echo.as_ref() {
                            Some(_) if is_empty_clear_echo => {
                                self.pending_meal_plan_echo = None;
                                true
                            }
                            Some(expected) if expected == &dp.value => {
                                self.pending_meal_plan_echo = None;
                                true
                            }
                            Some(_) => false,
                            None => true,
                        };
                        st.meal_plan_raw_hex = Some(hex);
                        st.meal_plan_verified = verified;
                        st.meal_plan_slots = if is_empty_clear_echo {
                            Vec::new()
                        } else {
                            mcu_dp::decode_meal_plan(&dp.value).unwrap_or_default()
                        };
                        emit_schedule = true;
                    }
                    DP_FEED_STATE => {
                        if let Some(code) = dp.as_u8() {
                            st.feed_state = mcu_dp::feed_state_label(code).to_string();
                        }
                    }
                    DP_FAULT_BITMAP => {
                        if let Some(bm) = dp.as_u8() {
                            if st.set_fault_bitmap(bm) {
                                emit_fault = Some((bm, st.low_food));
                            }
                        }
                    }
                    DP_FEED_REPORT => {
                        if let Some(val) = dp.as_u32() {
                            let portions = val.clamp(0, 255) as u8;
                            if portions > 0 {
                                st.record_feed(
                                    portions,
                                    "mcu_report",
                                    Some("MCU DP 0x0E report".to_string()),
                                    &self.shared.tz,
                                );
                                st.feed_state = "done".to_string();
                                emit_feed_report = Some(portions);
                            }
                        }
                    }
                    DP_INDICATOR_LED => {
                        if let Some(on) = dp.as_bool() {
                            st.indicator_led = on;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some((bm, low_food)) = emit_fault {
            self.shared.emit(StateEvent::FaultChanged {
                fault_bitmap: bm,
                low_food,
            });
        }
        if let Some(portions) = emit_feed_report {
            self.shared.emit(StateEvent::FeedCompleted {
                portions,
                source: "mcu_report".to_string(),
                ts_unix: now_u,
            });
        }
        if emit_schedule {
            self.shared.emit(StateEvent::ScheduleUpdated);
        }
        if emit_state {
            self.shared.emit(StateEvent::StateUpdated);
        }
    }

    pub async fn run(mut self) {
        let mut hb_tick = tokio::time::interval(Duration::from_secs(
            self.shared.config.heartbeat_interval_secs,
        ));
        let mut time_tick = tokio::time::interval(Duration::from_secs(
            self.shared.config.time_sync_interval_secs,
        ));
        // Skip immediate duplicate ticks; startup handles initial queries.
        hb_tick.tick().await;
        time_tick.tick().await;

        loop {
            if !self.startup_done {
                self.run_startup().await;
                if !self.startup_done {
                    // Drain any queued command errors promptly while disconnected.
                    if let Ok(cmd) = self.rx.try_recv() {
                        self.handle_command(cmd).await;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }

            tokio::select! {
                incoming = self.transport.recv_frame() => {
                    match incoming {
                        Ok(frame) => self.handle_incoming_frame(frame).await,
                        Err(e) => {
                            warn!(error = %e, "MCU transport read error; reconnecting");
                            self.startup_done = false;
                            self.set_connected(false).await;
                        }
                    }
                }
                maybe_cmd = self.rx.recv() => {
                    match maybe_cmd {
                        Some(cmd) => self.handle_command(cmd).await,
                        None => {
                            info!("MCU command channel closed; stopping supervisor");
                            break;
                        }
                    }
                }
                _ = hb_tick.tick() => {
                    if let Err(e) = self.transport.send_frame(&Frame::heartbeat_query()).await {
                        warn!(error = %e, "MCU heartbeat send failed");
                        self.startup_done = false;
                        self.set_connected(false).await;
                    }
                }
                _ = time_tick.tick() => {
                    let frame = self.build_time_sync_frame();
                    if let Err(e) = self.transport.send_frame(&frame).await {
                        warn!(error = %e, "periodic MCU time sync send failed");
                        self.startup_done = false;
                        self.set_connected(false).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, PersistedState};
    use crate::state::LogRing;
    use std::sync::{Arc, Mutex};

    struct MockTransport {
        sent: Arc<Mutex<Vec<Frame>>>,
        incoming: mpsc::Receiver<Frame>,
    }

    impl McuTransport for MockTransport {
        fn send_frame<'a>(
            &'a mut self,
            frame: &'a Frame,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            self.sent.lock().unwrap().push(frame.clone());
            Box::pin(async { Ok(()) })
        }

        fn recv_frame<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = Result<Frame, String>> + Send + 'a>> {
            Box::pin(async move {
                self.incoming
                    .recv()
                    .await
                    .ok_or_else(|| "mock closed".to_string())
            })
        }

        fn is_connected(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn feed_guard_enforces_max_portions_and_cooldown() {
        let cfg = Config {
            max_portions: 6,
            feed_cooldown_secs: 15,
            state_path: std::env::temp_dir()
                .join(format!(
                    "libre_nibbles_mcu_test_{}.json",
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
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_in_tx, in_rx) = mpsc::channel(16);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mock = MockTransport {
            sent: sent.clone(),
            incoming: in_rx,
        };
        let handle = CommandHandle::new(cmd_tx);
        let sup = McuSupervisor::new(mock, shared.clone(), cmd_rx);
        let task = tokio::spawn(sup.run());

        // Invalid portions rejected.
        assert!(matches!(
            handle.feed(0, "test", false).await,
            FeedOutcome::InvalidPortions {
                requested: 0,
                max: 6
            }
        ));
        assert!(matches!(
            handle.feed(7, "test", false).await,
            FeedOutcome::InvalidPortions {
                requested: 7,
                max: 6
            }
        ));

        // Valid feed dispatched.
        assert!(matches!(
            handle.feed(2, "test", false).await,
            FeedOutcome::Dispatched { portions: 2 }
        ));

        // Second feed within cooldown rejected unless forced.
        assert!(matches!(
            handle.feed(1, "test", false).await,
            FeedOutcome::Cooldown { .. }
        ));
        assert!(matches!(
            handle.feed(1, "test", true).await,
            FeedOutcome::Dispatched { portions: 1 }
        ));

        drop(handle);
        let _ = task.await;
        let _ = std::fs::remove_file(&cfg.state_path);
    }

    #[tokio::test]
    async fn startup_sends_wifi_online_and_verifies_empty_clear_echo() {
        let cfg = Config {
            state_path: std::env::temp_dir()
                .join(format!(
                    "libre_nibbles_mcu_clear_test_{}.json",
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
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (in_tx, in_rx) = mpsc::channel(16);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mock = MockTransport {
            sent: sent.clone(),
            incoming: in_rx,
        };
        let handle = CommandHandle::new(cmd_tx);
        let sup = McuSupervisor::new(mock, shared.clone(), cmd_rx);
        let task = tokio::spawn(sup.run());

        // Wait briefly for startup frames to be dispatched.
        tokio::time::sleep(Duration::from_millis(25)).await;
        {
            let frames = sent.lock().unwrap();
            assert!(
                frames
                    .iter()
                    .any(|f| f.cmd == Command::WifiStatus && f.payload == vec![0x04]),
                "expected cmd=0x02 [0x04] wifi_online frame during startup"
            );
        }

        // Write an empty meal plan (clear).
        handle.write_meal_plan_slots(vec![]).await.unwrap();
        assert!(!shared.state.read().await.meal_plan_verified);

        // MCU echoes DP 0x01 = [0x00] to confirm empty clear.
        let echo_dp = DpEntry::raw(DP_MEAL_PLAN, vec![0x00]);
        in_tx
            .send(Frame::new(Command::DpStatus, echo_dp.encode()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        {
            let st = shared.state.read().await;
            assert!(st.meal_plan_verified);
            assert!(st.meal_plan_slots.is_empty());
        }

        // Writing a non-empty slot then receiving [0x00] must NOT mark verified.
        handle
            .write_meal_plan_slots(vec![MealSlot {
                days_mask: mcu_dp::DAY_MON,
                hour: 10,
                minute: 1,
                portions: 1,
                enabled: true,
            }])
            .await
            .unwrap();
        in_tx
            .send(Frame::new(Command::DpStatus, echo_dp.encode()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!shared.state.read().await.meal_plan_verified);

        drop(handle);
        drop(in_tx);
        let _ = task.await;
        let _ = std::fs::remove_file(&cfg.state_path);
    }
}
