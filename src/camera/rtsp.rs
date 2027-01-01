//! Minimal pure-Rust TCP-interleaved RTSP/1.0 server for dual bowl streams.
//!
//! Serves `/left` (`SCL(0,0,0) -> VENC(0,2,0)`) and `/right`
//! (`SCL(0,1,0) -> VENC(0,3,0)`) using RFC 6184 (H.264) or RFC 7798 (H.265)
//! RTP packetization over RFC 2326 TCP interleaved framing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch, RwLock, Semaphore};
use tracing::{debug, info, warn};

use crate::camera::venc::{
    extract_h264_params, extract_h265_params, is_keyframe, split_annexb_nals, BowlChannel,
    ReadError, ReadOutcome, VencChannel, VencDevice,
};
use crate::config::{CameraConfig, VideoCodec};
use crate::state::{SharedState, StateEvent};

pub const DEFAULT_MTU: usize = 1400;
const RTP_HEADER_LEN: usize = 12;
const MAX_RTSP_HEADER_BYTES: usize = 8192;
const MAX_RTSP_BODY_BYTES: usize = 4096;
const MAX_RTSP_CLIENTS: usize = 4;
const BROADCAST_CAPACITY: usize = 6;
const VENC_READ_TIMEOUT_MS: u32 = 30;
const ENCODER_STACK_BYTES: usize = 128 * 1024;
const ENCODER_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const PUMP_RECONNECT_WAIT: Duration = Duration::from_millis(500);
const RTSP_PRE_PLAY_TIMEOUT: Duration = Duration::from_secs(10);
const RTSP_PLAY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RTSP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RTP_PAYLOAD_TYPE: u8 = 96;
const RTSP_503_RESPONSE: &[u8] = b"RTSP/1.0 503 Service Unavailable\r\nConnection: close\r\n\r\n";

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(0x1000_0001);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncoderStatus {
    Stopped,
    Starting,
    Active,
    Failed,
}

#[derive(Debug, Clone)]
struct EncodedFrame {
    data: Vec<u8>,
    pts_90k: u32,
    is_key: bool,
}

#[derive(Debug, Clone, Default)]
struct CodecParams {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PumpMode {
    Running,
    Stopping,
    Exiting,
}

struct PumpControl {
    mode: PumpMode,
    left_subs: usize,
    right_subs: usize,
    left_gen: u64,
    right_gen: u64,
}

impl PumpControl {
    fn inc(&mut self, ch: BowlChannel) -> usize {
        match ch {
            BowlChannel::Left => {
                let prev = self.left_subs;
                self.left_subs += 1;
                if prev == 0 {
                    self.left_gen = self.left_gen.wrapping_add(1);
                }
                prev
            }
            BowlChannel::Right => {
                let prev = self.right_subs;
                self.right_subs += 1;
                if prev == 0 {
                    self.right_gen = self.right_gen.wrapping_add(1);
                }
                prev
            }
        }
    }

    fn dec(&mut self, ch: BowlChannel) {
        match ch {
            BowlChannel::Left => self.left_subs = self.left_subs.saturating_sub(1),
            BowlChannel::Right => self.right_subs = self.right_subs.saturating_sub(1),
        }
    }
}

struct PumpThread {
    ctl: Arc<Mutex<PumpControl>>,
    handle: JoinHandle<()>,
}

struct ChannelFeed {
    channel: BowlChannel,
    cfg: CameraConfig,
    tx: broadcast::Sender<Arc<EncodedFrame>>,
    params: Arc<RwLock<CodecParams>>,
    status_tx: watch::Sender<EncoderStatus>,
}

impl ChannelFeed {
    fn new(channel: BowlChannel, cfg: CameraConfig) -> Arc<Self> {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (status_tx, _) = watch::channel(EncoderStatus::Stopped);
        Arc::new(Self {
            channel,
            cfg,
            tx,
            params: Arc::new(RwLock::new(CodecParams::default())),
            status_tx,
        })
    }

    async fn build_sdp(&self, base_uri: &str) -> String {
        let params = self.params.read().await.clone();
        build_sdp(self.channel, self.cfg.separate_codec, &params, base_uri)
    }
}

struct Subscription {
    channel: BowlChannel,
    ctl: Arc<Mutex<PumpControl>>,
    rx: broadcast::Receiver<Arc<EncodedFrame>>,
    status_rx: watch::Receiver<EncoderStatus>,
    dropped: bool,
}

impl Subscription {
    fn release(&mut self) {
        if self.dropped {
            return;
        }
        self.dropped = true;
        if let Ok(mut c) = self.ctl.lock() {
            c.dec(self.channel);
            if c.left_subs == 0 && c.right_subs == 0 && c.mode == PumpMode::Running {
                c.mode = PumpMode::Stopping;
            }
        }
    }

    fn unsubscribe(mut self) {
        self.release();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.release();
    }
}

struct PumpChannelState {
    feed: Arc<ChannelFeed>,
    chn: Option<VencChannel>,
    is_active: bool,
    failed_gen: Option<u64>,
    consecutive_errs: u32,
}

impl PumpChannelState {
    fn new(feed: Arc<ChannelFeed>) -> Self {
        Self {
            feed,
            chn: None,
            is_active: false,
            failed_gen: None,
            consecutive_errs: 0,
        }
    }

    fn set_active(&mut self, active_encoders: &AtomicUsize, active: bool) {
        if self.is_active == active {
            return;
        }
        self.is_active = active;
        if active {
            active_encoders.fetch_add(1, Ordering::AcqRel);
            let _ = self.feed.status_tx.send(EncoderStatus::Active);
        } else {
            active_encoders.fetch_sub(1, Ordering::AcqRel);
            let _ = self.feed.status_tx.send(EncoderStatus::Stopped);
        }
    }

    fn poll(
        &mut self,
        dev: &VencDevice,
        want: bool,
        open_gen: u64,
        start: Instant,
        active_encoders: &AtomicUsize,
    ) -> bool {
        if !want {
            self.set_active(active_encoders, false);
            return true;
        }

        if self.chn.is_none() {
            if self.failed_gen == Some(open_gen) {
                return true;
            }
            info!(
                channel = self.feed.channel.as_str(),
                codec = self.feed.cfg.separate_codec.as_str(),
                fps = self.feed.cfg.separate_fps,
                bitrate_kbps = self.feed.cfg.separate_bitrate_kbps,
                gop = self.feed.cfg.separate_gop,
                "opening MI_VENC sidecar channel"
            );
            match dev.open_channel(self.feed.channel, &self.feed.cfg) {
                Ok(c) => {
                    self.chn = Some(c);
                    self.failed_gen = None;
                    self.consecutive_errs = 0;
                    self.set_active(active_encoders, true);
                }
                Err(e) => {
                    warn!(
                        channel = self.feed.channel.as_str(),
                        error = %e,
                        "failed to open MI_VENC sidecar channel"
                    );
                    self.failed_gen = Some(open_gen);
                    let _ = self.feed.status_tx.send(EncoderStatus::Failed);
                    return true;
                }
            }
        } else if !self.is_active {
            self.set_active(active_encoders, true);
        }

        let Some(ref chn) = self.chn else {
            return true;
        };

        match dev.read_frame(chn, VENC_READ_TIMEOUT_MS) {
            Ok(ReadOutcome::Timeout) => true,
            Ok(ReadOutcome::Frame(data)) => {
                self.consecutive_errs = 0;
                let pts_90k = ((start.elapsed().as_micros() * 9) / 100) as u32;
                let nals = split_annexb_nals(&data);
                let is_key = is_keyframe(&nals, self.feed.cfg.separate_codec);

                // Cache parameter sets for instant SDP sprop-* generation.
                match self.feed.cfg.separate_codec {
                    VideoCodec::H264 => {
                        let (sps, pps) = extract_h264_params(&nals);
                        if sps.is_some() || pps.is_some() {
                            if let Ok(mut p) = self.feed.params.try_write() {
                                if let Some(v) = sps {
                                    p.sps = Some(v);
                                }
                                if let Some(v) = pps {
                                    p.pps = Some(v);
                                }
                            }
                        }
                    }
                    VideoCodec::H265 => {
                        let h265 = extract_h265_params(&nals);
                        if h265.vps.is_some() || h265.sps.is_some() || h265.pps.is_some() {
                            if let Ok(mut p) = self.feed.params.try_write() {
                                if let Some(v) = h265.vps {
                                    p.vps = Some(v);
                                }
                                if let Some(v) = h265.sps {
                                    p.sps = Some(v);
                                }
                                if let Some(v) = h265.pps {
                                    p.pps = Some(v);
                                }
                            }
                        }
                    }
                }

                let frame = Arc::new(EncodedFrame {
                    data,
                    pts_90k,
                    is_key,
                });
                let _ = self.feed.tx.send(frame);
                true
            }
            Err(ReadError::Fatal(e)) => {
                warn!(
                    channel = self.feed.channel.as_str(),
                    error = %e,
                    "fatal MI_VENC error (release failed); closing shared device immediately"
                );
                false
            }
            Err(ReadError::Transient(e)) => {
                self.consecutive_errs = self.consecutive_errs.saturating_add(1);
                if self.consecutive_errs == 1 || self.consecutive_errs.is_multiple_of(50) {
                    warn!(
                        channel = self.feed.channel.as_str(),
                        consecutive_errs = self.consecutive_errs,
                        error = %e,
                        "MI_VENC read_frame error"
                    );
                }
                if self.consecutive_errs >= 100 {
                    warn!(
                        channel = self.feed.channel.as_str(),
                        "too many consecutive MI_VENC errors; closing shared device"
                    );
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
                true
            }
        }
    }
}

struct PumpCleanupGuard {
    ctl: Arc<Mutex<PumpControl>>,
    left: PumpChannelState,
    right: PumpChannelState,
    active_encoders: Arc<AtomicUsize>,
    encoder_alive: Arc<AtomicBool>,
}

impl Drop for PumpCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = self.ctl.lock() {
            c.mode = PumpMode::Exiting;
        }
        self.left.set_active(&self.active_encoders, false);
        self.right.set_active(&self.active_encoders, false);
        if *self.left.feed.status_tx.borrow() != EncoderStatus::Failed {
            let _ = self.left.feed.status_tx.send(EncoderStatus::Stopped);
        }
        if *self.right.feed.status_tx.borrow() != EncoderStatus::Failed {
            let _ = self.right.feed.status_tx.send(EncoderStatus::Stopped);
        }
        self.encoder_alive.store(false, Ordering::Release);
    }
}

/// Single OS thread owning the one shared `VencDevice` (`sys_fd`, `venc_fd`,
/// `mem_fd`). All `MI_SYS`/`MI_VENC` ioctls execute strictly sequentially here.
#[allow(clippy::too_many_arguments)]
fn run_venc_pump(
    left_feed: Arc<ChannelFeed>,
    right_feed: Arc<ChannelFeed>,
    ctl: Arc<Mutex<PumpControl>>,
    shutting_down: Arc<AtomicBool>,
    active_encoders: Arc<AtomicUsize>,
    encoder_alive: Arc<AtomicBool>,
) {
    // Declare guard BEFORE `dev` so Rust drops `dev` (closing mem/venc/sys fds)
    // BEFORE `guard` clears `encoder_alive` and updates statuses.
    let mut guard = PumpCleanupGuard {
        ctl: ctl.clone(),
        left: PumpChannelState::new(left_feed),
        right: PumpChannelState::new(right_feed),
        active_encoders,
        encoder_alive,
    };

    let dev = match VencDevice::open() {
        Ok(d) => d,
        Err(e) => {
            warn!(error = %e, "failed to open shared MI_VENC device");
            if let Ok(mut c) = ctl.lock() {
                c.mode = PumpMode::Exiting;
                if c.left_subs > 0 {
                    let _ = guard.left.feed.status_tx.send(EncoderStatus::Failed);
                }
                if c.right_subs > 0 {
                    let _ = guard.right.feed.status_tx.send(EncoderStatus::Failed);
                }
            }
            return;
        }
    };

    info!("shared MI_VENC pump device opened");
    let start = Instant::now();

    loop {
        if shutting_down.load(Ordering::Acquire) {
            if let Ok(mut c) = ctl.lock() {
                c.mode = PumpMode::Exiting;
            }
            break;
        }

        let (want_left, want_right, left_gen, right_gen) = {
            let Ok(mut c) = ctl.lock() else {
                break;
            };
            if c.mode == PumpMode::Exiting || (c.left_subs == 0 && c.right_subs == 0) {
                c.mode = PumpMode::Exiting;
                break;
            }
            (c.left_subs > 0, c.right_subs > 0, c.left_gen, c.right_gen)
        };

        // Strictly sequential polling: left, then right.
        if !guard
            .left
            .poll(&dev, want_left, left_gen, start, &guard.active_encoders)
        {
            break;
        }
        if !shutting_down.load(Ordering::Acquire)
            && !guard
                .right
                .poll(&dev, want_right, right_gen, start, &guard.active_encoders)
        {
            break;
        }
    }

    // Explicitly close `dev` before `guard` drops and clears `encoder_alive`.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::drop_non_drop))]
    drop(dev);
    info!("shared MI_VENC pump device closed");
}

struct RtspState {
    left: Arc<ChannelFeed>,
    right: Arc<ChannelFeed>,
    pump: Mutex<Option<PumpThread>>,
    shutting_down: Arc<AtomicBool>,
    active_encoders: Arc<AtomicUsize>,
    encoder_alive: Arc<AtomicBool>,
}

impl RtspState {
    fn new(
        cfg: CameraConfig,
        shutting_down: Arc<AtomicBool>,
        active_encoders: Arc<AtomicUsize>,
        encoder_alive: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            left: ChannelFeed::new(BowlChannel::Left, cfg.clone()),
            right: ChannelFeed::new(BowlChannel::Right, cfg),
            pump: Mutex::new(None),
            shutting_down,
            active_encoders,
            encoder_alive,
        })
    }

    fn feed_for(&self, ch: BowlChannel) -> &Arc<ChannelFeed> {
        match ch {
            BowlChannel::Left => &self.left,
            BowlChannel::Right => &self.right,
        }
    }

    fn subscribe(&self, ch: BowlChannel) -> Option<Subscription> {
        if self.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.pump.lock().ok()?;
        if self.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        let feed = self.feed_for(ch);

        if let Some(enc) = guard.as_ref() {
            if !enc.handle.is_finished() {
                let reused = {
                    let mut c = enc.ctl.lock().ok()?;
                    match c.mode {
                        PumpMode::Running | PumpMode::Stopping => {
                            // Cancel any pending stop and attach to the active pump.
                            c.mode = PumpMode::Running;
                            let prev = c.inc(ch);
                            if prev == 0
                                && matches!(
                                    *feed.status_tx.borrow(),
                                    EncoderStatus::Stopped | EncoderStatus::Failed
                                )
                            {
                                let _ = feed.status_tx.send(EncoderStatus::Starting);
                            }
                            Some(enc.ctl.clone())
                        }
                        PumpMode::Exiting => None,
                    }
                };
                if let Some(ctl) = reused {
                    let status_rx = feed.status_tx.subscribe();
                    let rx = feed.tx.subscribe();
                    return Some(Subscription {
                        channel: ch,
                        ctl,
                        rx,
                        status_rx,
                        dropped: false,
                    });
                }

                // Pump is exiting: wait briefly (up to 500 ms) so rapid client
                // reconnects (ffprobe -> ffmpeg -> Homebridge) succeed cleanly.
                let deadline = Instant::now() + PUMP_RECONNECT_WAIT;
                while !enc.handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }

            if enc.handle.is_finished() {
                if let Some(finished) = guard.take() {
                    let _ = finished.handle.join();
                }
            } else {
                warn!(
                    channel = ch.as_str(),
                    "previous MI_VENC pump thread still exiting; refusing to reopen device"
                );
                return None;
            }
        }

        // Never open a second venc_fd/sys_fd while an old pump thread is still alive
        // (including across RTSP server reloads).
        if self
            .encoder_alive
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!(
                channel = ch.as_str(),
                "previous MI_VENC pump thread is still alive; refusing to reopen device"
            );
            return None;
        }

        let ctl = Arc::new(Mutex::new(PumpControl {
            mode: PumpMode::Running,
            left_subs: usize::from(ch == BowlChannel::Left),
            right_subs: usize::from(ch == BowlChannel::Right),
            left_gen: u64::from(ch == BowlChannel::Left),
            right_gen: u64::from(ch == BowlChannel::Right),
        }));
        let _ = feed.status_tx.send(EncoderStatus::Starting);
        let status_rx = feed.status_tx.subscribe();
        let rx = feed.tx.subscribe();

        let left_feed = self.left.clone();
        let right_feed = self.right.clone();
        let ctl_thread = ctl.clone();
        let shutting_down = self.shutting_down.clone();
        let active_encoders = self.active_encoders.clone();
        let encoder_alive = self.encoder_alive.clone();

        let builder = std::thread::Builder::new()
            .name("venc-pump".to_string())
            .stack_size(ENCODER_STACK_BYTES);

        match builder.spawn(move || {
            run_venc_pump(
                left_feed,
                right_feed,
                ctl_thread,
                shutting_down,
                active_encoders,
                encoder_alive,
            );
        }) {
            Ok(handle) => {
                *guard = Some(PumpThread {
                    ctl: ctl.clone(),
                    handle,
                });
                Some(Subscription {
                    channel: ch,
                    ctl,
                    rx,
                    status_rx,
                    dropped: false,
                })
            }
            Err(e) => {
                self.encoder_alive.store(false, Ordering::Release);
                let _ = feed.status_tx.send(EncoderStatus::Failed);
                warn!(channel = ch.as_str(), error = %e, "failed to spawn venc-pump thread");
                None
            }
        }
    }

    fn stop_pump_bounded(&self, timeout: Duration) {
        let taken = match self.pump.lock() {
            Ok(mut g) => {
                if let Some(enc) = g.as_ref() {
                    if let Ok(mut c) = enc.ctl.lock() {
                        if c.mode != PumpMode::Exiting {
                            c.mode = PumpMode::Stopping;
                        }
                    }
                }
                g.take()
            }
            Err(_) => None,
        };
        if let Some(enc) = taken {
            let deadline = Instant::now() + timeout;
            while !enc.handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if enc.handle.is_finished() {
                let _ = enc.handle.join();
            } else {
                warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "MI_VENC pump thread did not exit before timeout; keeping device locked"
                );
                if let Ok(mut g) = self.pump.lock() {
                    *g = Some(enc);
                }
            }
        }
    }

    async fn shutdown_all(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::Release);
        let rtsp = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            rtsp.stop_pump_bounded(ENCODER_STOP_TIMEOUT);
        })
        .await;
    }
}

/// Long-lived supervisor that starts, stops, and reloads the sidecar RTSP
/// server whenever `shared.camera_reload` changes, and exits cleanly when
/// `shared.rtsp_shutdown` becomes `true`.
pub async fn run_rtsp_supervisor(shared: SharedState) {
    let mut rx = shared.camera_reload.subscribe();
    let mut shutdown_rx = shared.rtsp_shutdown.subscribe();

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        let cfg = rx.borrow_and_update().clone();
        if !cfg.stream_mode.enables_separate() {
            debug!("separate RTSP server disabled (stream_mode = stitched)");
            shared.refresh_rtsp_probe().await;
            tokio::select! {
                res = rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
            }
            continue;
        }

        let bind_addr = format!("0.0.0.0:{}", cfg.separate_rtsp_port);
        let listener = match TcpListener::bind(&bind_addr).await {
            Ok(l) => l,
            Err(e) => {
                warn!(addr = %bind_addr, error = %e, "failed to bind separate RTSP server");
                tokio::select! {
                    res = rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                continue;
            }
        };

        info!(
            addr = %bind_addr,
            mode = ?cfg.stream_mode,
            codec = cfg.separate_codec.as_str(),
            fps = cfg.separate_fps,
            bitrate_kbps = cfg.separate_bitrate_kbps,
            "separate RTSP server listening"
        );
        shared.refresh_rtsp_probe().await;

        let shutting_down = Arc::new(AtomicBool::new(false));
        let rtsp = RtspState::new(
            cfg.clone(),
            shutting_down,
            shared.separate_active_encoders.clone(),
            shared.separate_encoder_alive.clone(),
        );
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let client_sem = Arc::new(Semaphore::new(MAX_RTSP_CLIENTS));

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        info!("shutting down separate RTSP server");
                        rtsp.shutting_down.store(true, Ordering::Release);
                        let _ = stop_tx.send(true);
                        rtsp.shutdown_all().await;
                        sync_separate_active(&shared).await;
                        return;
                    }
                }
                changed = rx.changed() => {
                    info!("camera config changed; reloading separate RTSP server");
                    rtsp.shutting_down.store(true, Ordering::Release);
                    let _ = stop_tx.send(true);
                    rtsp.shutdown_all().await;
                    sync_separate_active(&shared).await;
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, peer)) => {
                            let Ok(permit) = client_sem.clone().try_acquire_owned() else {
                                debug!(%peer, max = MAX_RTSP_CLIENTS, "RTSP client cap reached; rejecting with 503");
                                let _ = stream.try_write(RTSP_503_RESPONSE);
                                continue;
                            };
                            let _ = stream.set_nodelay(true);
                            let rtsp_c = rtsp.clone();
                            let stop_c = stop_rx.clone();
                            let shared_c = shared.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                debug!(%peer, "RTSP client connected");
                                if let Err(e) = handle_client(stream, rtsp_c, stop_c, shared_c).await {
                                    debug!(%peer, error = %e, "RTSP client disconnected");
                                }
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "RTSP accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }
}

async fn sync_separate_active(shared: &SharedState) {
    let active = shared.separate_active();
    {
        let mut st = shared.state.write().await;
        st.camera.separate_active = active;
    }
    shared.emit(StateEvent::StateUpdated);
}

struct RtspRequest {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
}

#[derive(Debug, PartialEq, Eq)]
enum RequestError {
    PayloadTooLarge,
    BadRequest(String),
    Io(String),
    Timeout,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PayloadTooLarge => f.write_str("RTSP payload too large"),
            Self::BadRequest(msg) => write!(f, "bad RTSP request: {msg}"),
            Self::Io(msg) => f.write_str(msg),
            Self::Timeout => f.write_str("RTSP read timed out"),
        }
    }
}

/// Read the next RTSP request, skipping any interleaved `$` RTCP frames.
async fn read_rtsp_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Option<RtspRequest>, RequestError> {
    loop {
        // Skip any client->server interleaved RTP/RTCP frames (RFC 2326 §10.12).
        while buf.first() == Some(&b'$') {
            if buf.len() < 4 {
                break;
            }
            let frame_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if buf.len() < 4 + frame_len {
                break;
            }
            buf.drain(..4 + frame_len);
        }

        if let Some(pos) = find_header_end(buf) {
            let header_bytes: Vec<u8> = buf.drain(..pos + 4).collect();
            let req = parse_rtsp_request(&header_bytes)?;
            if let Some(cl_raw) = req.headers.get("content-length") {
                let cl = cl_raw
                    .parse::<usize>()
                    .map_err(|_| RequestError::BadRequest("invalid Content-Length".to_string()))?;
                if cl > MAX_RTSP_BODY_BYTES {
                    return Err(RequestError::PayloadTooLarge);
                }
                while buf.len() < cl {
                    let remaining = (cl - buf.len()).min(512);
                    let mut tmp = [0u8; 512];
                    let n = stream
                        .read(&mut tmp[..remaining])
                        .await
                        .map_err(|e| RequestError::Io(format!("read body: {e}")))?;
                    if n == 0 {
                        return Ok(None);
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                buf.drain(..cl);
            }
            return Ok(Some(req));
        }

        if buf.len() > MAX_RTSP_HEADER_BYTES {
            return Err(RequestError::BadRequest(
                "RTSP header too large".to_string(),
            ));
        }

        let mut tmp = [0u8; 1024];
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| RequestError::Io(format!("read socket: {e}")))?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn read_rtsp_request_timeout(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    timeout: Duration,
) -> Result<Option<RtspRequest>, RequestError> {
    match tokio::time::timeout(timeout, read_rtsp_request(stream, buf)).await {
        Ok(res) => res,
        Err(_) => Err(RequestError::Timeout),
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn has_bad_ctl_or_nul(s: &str) -> bool {
    s.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
}

fn parse_rtsp_request(raw: &[u8]) -> Result<RtspRequest, RequestError> {
    if raw.contains(&0) {
        return Err(RequestError::BadRequest(
            "NUL byte in RTSP header".to_string(),
        ));
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| RequestError::BadRequest("invalid UTF-8 in RTSP header".to_string()))?;
    let mut lines = text.split("\r\n");
    let first = lines
        .next()
        .ok_or_else(|| RequestError::BadRequest("empty RTSP request".to_string()))?;
    if has_bad_ctl_or_nul(first) {
        return Err(RequestError::BadRequest(
            "bare CR/LF in RTSP request line".to_string(),
        ));
    }
    let mut parts = first.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| RequestError::BadRequest("missing RTSP method".to_string()))?
        .to_ascii_uppercase();
    let uri = parts
        .next()
        .ok_or_else(|| RequestError::BadRequest("missing RTSP URI".to_string()))?
        .to_string();
    if uri.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(RequestError::BadRequest(
            "control character in RTSP URI".to_string(),
        ));
    }

    let mut headers = HashMap::new();
    for line in lines {
        if has_bad_ctl_or_nul(line) {
            return Err(RequestError::BadRequest(
                "bare CR/LF in RTSP header".to_string(),
            ));
        }
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Ok(RtspRequest {
        method,
        uri,
        headers,
    })
}

fn parse_channel_from_uri(uri: &str) -> Option<BowlChannel> {
    let path_part = if let Some(rest) = uri.strip_prefix("rtsp://") {
        rest.find('/').map(|idx| &rest[idx..]).unwrap_or("/")
    } else {
        uri
    };
    let no_query = path_part.split('?').next().unwrap_or(path_part);
    let trimmed = no_query.trim_end_matches('/');
    let base = trimmed.strip_suffix("/trackID=0").unwrap_or(trimmed);
    match base {
        "/left" => Some(BowlChannel::Left),
        "/right" => Some(BowlChannel::Right),
        _ => None,
    }
}

fn parse_tcp_interleaved(transport: &str) -> Option<(u8, u8)> {
    // Example: "RTP/AVP/TCP;unicast;interleaved=0-1"
    for candidate in transport.split(',') {
        let lower = candidate.to_ascii_lowercase();
        if !lower.contains("rtp/avp/tcp") {
            continue;
        }
        for param in candidate.split(';') {
            let p = param.trim();
            if let Some(val) = p
                .strip_prefix("interleaved=")
                .or_else(|| p.strip_prefix("INTERLEAVED="))
            {
                if let Some((a, b)) = val.split_once('-') {
                    if let (Ok(rtp_ch), Ok(rtcp_ch)) = (a.parse::<u8>(), b.parse::<u8>()) {
                        return Some((rtp_ch, rtcp_ch));
                    }
                } else if let Ok(rtp_ch) = val.parse::<u8>() {
                    return Some((rtp_ch, rtp_ch.saturating_add(1)));
                }
            }
        }
        return Some((0, 1));
    }
    None
}

async fn write_rtsp_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    cseq: &str,
    extra_headers: &[(&str, String)],
    body: Option<&str>,
) -> Result<(), String> {
    let mut out = format!("RTSP/1.0 {code} {reason}\r\nCSeq: {cseq}\r\n");
    for (k, v) in extra_headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    if let Some(b) = body {
        out.push_str(&format!("Content-Length: {}\r\n", b.len()));
        out.push_str("\r\n");
        out.push_str(b);
    } else {
        out.push_str("\r\n");
    }
    tokio::time::timeout(RTSP_WRITE_TIMEOUT, stream.write_all(out.as_bytes()))
        .await
        .map_err(|_| "write RTSP response timed out".to_string())?
        .map_err(|e| format!("write RTSP response: {e}"))
}

async fn write_rtp_packet(
    stream: &mut TcpStream,
    data: &[u8],
    stop_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<bool, String> {
    if *stop_rx.borrow() {
        return Ok(false);
    }
    tokio::select! {
        _ = stop_rx.changed() => Ok(false),
        res = tokio::time::timeout(RTSP_WRITE_TIMEOUT, stream.write_all(data)) => {
            match res {
                Ok(Ok(())) => Ok(true),
                Ok(Err(e)) => Err(format!("write RTP: {e}")),
                Err(_) => Err("write RTP timed out".to_string()),
            }
        }
    }
}

async fn handle_client(
    mut stream: TcpStream,
    rtsp: Arc<RtspState>,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
    shared: SharedState,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut session_id: Option<String> = None;
    let mut selected_channel: Option<BowlChannel> = None;
    let mut rtp_ch: u8 = 0;

    loop {
        if rtsp.shutting_down.load(Ordering::Acquire) || *stop_rx.borrow() {
            return Ok(());
        }
        let req = tokio::select! {
            _ = stop_rx.changed() => return Ok(()),
            r = read_rtsp_request_timeout(&mut stream, &mut buf, RTSP_PRE_PLAY_TIMEOUT) => match r {
                Ok(Some(req)) => req,
                Ok(None) => return Ok(()),
                Err(RequestError::PayloadTooLarge) => {
                    let _ = write_rtsp_response(
                        &mut stream,
                        413,
                        "Payload Too Large",
                        "0",
                        &[("Connection", "close".to_string())],
                        None,
                    )
                    .await;
                    return Err("RTSP payload too large".to_string());
                }
                Err(RequestError::BadRequest(msg)) => {
                    let _ = write_rtsp_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        "0",
                        &[("Connection", "close".to_string())],
                        None,
                    )
                    .await;
                    return Err(msg);
                }
                Err(e) => return Err(e.to_string()),
            }
        };

        let cseq = req
            .headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "0".to_string());

        match req.method.as_str() {
            "OPTIONS" => {
                write_rtsp_response(
                    &mut stream,
                    200,
                    "OK",
                    &cseq,
                    &[(
                        "Public",
                        "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER".to_string(),
                    )],
                    None,
                )
                .await?;
            }
            "DESCRIBE" => {
                let Some(ch) = parse_channel_from_uri(&req.uri) else {
                    write_rtsp_response(&mut stream, 404, "Not Found", &cseq, &[], None).await?;
                    continue;
                };
                let feed = rtsp.feed_for(ch);
                let base_uri = format!("{}/", req.uri.trim_end_matches('/'));
                let sdp = feed.build_sdp(&base_uri).await;
                write_rtsp_response(
                    &mut stream,
                    200,
                    "OK",
                    &cseq,
                    &[
                        ("Content-Type", "application/sdp".to_string()),
                        ("Content-Base", base_uri),
                    ],
                    Some(&sdp),
                )
                .await?;
            }
            "SETUP" => {
                let Some(ch) = parse_channel_from_uri(&req.uri) else {
                    write_rtsp_response(&mut stream, 404, "Not Found", &cseq, &[], None).await?;
                    continue;
                };
                let transport = req
                    .headers
                    .get("transport")
                    .map(String::as_str)
                    .unwrap_or("");
                let Some((rc, rcc)) = parse_tcp_interleaved(transport) else {
                    write_rtsp_response(
                        &mut stream,
                        461,
                        "Unsupported Transport",
                        &cseq,
                        &[],
                        None,
                    )
                    .await?;
                    continue;
                };
                let sid = format!("{:08X}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
                selected_channel = Some(ch);
                rtp_ch = rc;
                session_id = Some(sid.clone());
                write_rtsp_response(
                    &mut stream,
                    200,
                    "OK",
                    &cseq,
                    &[
                        ("Session", format!("{sid};timeout=60")),
                        (
                            "Transport",
                            format!("RTP/AVP/TCP;unicast;interleaved={rtp_ch}-{rcc}"),
                        ),
                    ],
                    None,
                )
                .await?;
            }
            "PLAY" => {
                let (Some(ch), Some(sid)) = (selected_channel, session_id.clone()) else {
                    write_rtsp_response(&mut stream, 454, "Session Not Found", &cseq, &[], None)
                        .await?;
                    continue;
                };
                let feed = rtsp.feed_for(ch);
                let codec = feed.cfg.separate_codec;
                let mut seq: u16 = 1;
                let ssrc: u32 = 0x4c4e_0000 | ch.venc_chn();

                if rtsp.shutting_down.load(Ordering::Acquire) || *stop_rx.borrow() {
                    return Ok(());
                }

                let rtp_info = format!(
                    "url={}/trackID=0;seq={seq};rtptime=0",
                    req.uri.trim_end_matches('/')
                );
                write_rtsp_response(
                    &mut stream,
                    200,
                    "OK",
                    &cseq,
                    &[
                        ("Session", sid.clone()),
                        ("Range", "npt=0.000-".to_string()),
                        ("RTP-Info", rtp_info),
                    ],
                    None,
                )
                .await?;

                if rtsp.shutting_down.load(Ordering::Acquire) || *stop_rx.borrow() {
                    return Ok(());
                }

                let Some(mut sub) = rtsp.subscribe(ch) else {
                    debug!(
                        channel = ch.as_str(),
                        "RTSP channel unavailable; closing client"
                    );
                    return Ok(());
                };
                if *sub.status_rx.borrow() == EncoderStatus::Active {
                    sync_separate_active(&shared).await;
                }

                let mut waiting_for_key = true;
                let mut frame_buf = Vec::with_capacity(DEFAULT_MTU + 4);
                let stream_res = loop {
                    tokio::select! {
                        _ = stop_rx.changed() => break Ok(()),
                        st_res = sub.status_rx.changed() => {
                            if st_res.is_err() {
                                break Ok(());
                            }
                            let enc_status = *sub.status_rx.borrow_and_update();
                            sync_separate_active(&shared).await;
                            if matches!(enc_status, EncoderStatus::Failed | EncoderStatus::Stopped) {
                                debug!(channel = ch.as_str(), ?enc_status, "MI_VENC encoder stopped/failed; closing RTSP client");
                                break Ok(());
                            }
                        }
                        req_res = read_rtsp_request_timeout(&mut stream, &mut buf, RTSP_PLAY_IDLE_TIMEOUT) => {
                            match req_res {
                                Ok(Some(ctl)) => {
                                    let ctl_cseq = ctl.headers.get("cseq").cloned().unwrap_or_else(|| "0".to_string());
                                    match ctl.method.as_str() {
                                        "TEARDOWN" => {
                                            let _ = write_rtsp_response(&mut stream, 200, "OK", &ctl_cseq, &[("Session", sid.clone())], None).await;
                                            break Ok(());
                                        }
                                        "GET_PARAMETER" | "OPTIONS" => {
                                            let _ = write_rtsp_response(&mut stream, 200, "OK", &ctl_cseq, &[("Session", sid.clone())], None).await;
                                        }
                                        _ => {
                                            let _ = write_rtsp_response(&mut stream, 405, "Method Not Allowed", &ctl_cseq, &[], None).await;
                                        }
                                    }
                                }
                                Ok(None) => break Ok(()),
                                Err(RequestError::PayloadTooLarge) => {
                                    let _ = write_rtsp_response(
                                        &mut stream,
                                        413,
                                        "Payload Too Large",
                                        "0",
                                        &[("Connection", "close".to_string())],
                                        None,
                                    )
                                    .await;
                                    break Err("RTSP payload too large".to_string());
                                }
                                Err(RequestError::BadRequest(msg)) => {
                                    let _ = write_rtsp_response(
                                        &mut stream,
                                        400,
                                        "Bad Request",
                                        "0",
                                        &[("Connection", "close".to_string())],
                                        None,
                                    )
                                    .await;
                                    break Err(msg);
                                }
                                Err(e) => break Err(e.to_string()),
                            }
                        }
                        frame_res = sub.rx.recv() => {
                            match frame_res {
                                Ok(frame) => {
                                    if waiting_for_key {
                                        if !frame.is_key {
                                            continue;
                                        }
                                        waiting_for_key = false;
                                    }
                                    let nals = split_annexb_nals(&frame.data);
                                    let packets = packetize_access_unit(
                                        &nals,
                                        codec,
                                        &mut seq,
                                        frame.pts_90k,
                                        ssrc,
                                        DEFAULT_MTU,
                                    );
                                    let mut write_res = Ok(true);
                                    for pkt in packets {
                                        frame_buf.clear();
                                        frame_buf.push(b'$');
                                        frame_buf.push(rtp_ch);
                                        let plen = pkt.len() as u16;
                                        frame_buf.extend_from_slice(&plen.to_be_bytes());
                                        frame_buf.extend_from_slice(&pkt);
                                        match write_rtp_packet(&mut stream, &frame_buf, &mut stop_rx).await {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                write_res = Ok(false);
                                                break;
                                            }
                                            Err(e) => {
                                                write_res = Err(e);
                                                break;
                                            }
                                        }
                                    }
                                    match write_res {
                                        Ok(true) => {}
                                        Ok(false) => break Ok(()),
                                        Err(e) => break Err(e),
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => {
                                    debug!(channel = ch.as_str(), dropped = n, "RTSP client lagged; waiting for next keyframe");
                                    waiting_for_key = true;
                                }
                                Err(broadcast::error::RecvError::Closed) => break Ok(()),
                            }
                        }
                    }
                };

                sub.unsubscribe();
                sync_separate_active(&shared).await;
                return stream_res;
            }
            "GET_PARAMETER" => {
                let mut hdrs = Vec::new();
                if let Some(ref sid) = session_id {
                    hdrs.push(("Session", sid.clone()));
                }
                write_rtsp_response(&mut stream, 200, "OK", &cseq, &hdrs, None).await?;
            }
            "TEARDOWN" => {
                let mut hdrs = Vec::new();
                if let Some(ref sid) = session_id {
                    hdrs.push(("Session", sid.clone()));
                }
                write_rtsp_response(&mut stream, 200, "OK", &cseq, &hdrs, None).await?;
                return Ok(());
            }
            _ => {
                write_rtsp_response(&mut stream, 405, "Method Not Allowed", &cseq, &[], None)
                    .await?;
            }
        }
    }
}

fn build_sdp(
    channel: BowlChannel,
    codec: VideoCodec,
    params: &CodecParams,
    _base_uri: &str,
) -> String {
    let mut sdp = format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 0.0.0.0\r\n\
         s=libre-nibbles {}\r\n\
         c=IN IP4 0.0.0.0\r\n\
         t=0 0\r\n\
         m=video 0 RTP/AVP {RTP_PAYLOAD_TYPE}\r\n",
        channel.as_str()
    );
    match codec {
        VideoCodec::H264 => {
            sdp.push_str(&format!("a=rtpmap:{RTP_PAYLOAD_TYPE} H264/90000\r\n"));
            if let (Some(sps), Some(pps)) = (&params.sps, &params.pps) {
                sdp.push_str(&format!(
                    "a=fmtp:{RTP_PAYLOAD_TYPE} packetization-mode=1;sprop-parameter-sets={},{}\r\n",
                    base64_encode(sps),
                    base64_encode(pps)
                ));
            } else {
                sdp.push_str(&format!(
                    "a=fmtp:{RTP_PAYLOAD_TYPE} packetization-mode=1\r\n"
                ));
            }
        }
        VideoCodec::H265 => {
            sdp.push_str(&format!("a=rtpmap:{RTP_PAYLOAD_TYPE} H265/90000\r\n"));
            if let (Some(vps), Some(sps), Some(pps)) = (&params.vps, &params.sps, &params.pps) {
                sdp.push_str(&format!(
                    "a=fmtp:{RTP_PAYLOAD_TYPE} sprop-vps={};sprop-sps={};sprop-pps={}\r\n",
                    base64_encode(vps),
                    base64_encode(sps),
                    base64_encode(pps)
                ));
            }
        }
    }
    sdp.push_str("a=control:trackID=0\r\n");
    sdp
}

/// Packetize all NAL units in one video access unit into RTP packets.
pub fn packetize_access_unit(
    nals: &[&[u8]],
    codec: VideoCodec,
    seq: &mut u16,
    timestamp: u32,
    ssrc: u32,
    mtu: usize,
) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let count = nals.len();
    for (idx, nal) in nals.iter().enumerate() {
        let is_last_nal = idx + 1 == count;
        let pkts = match codec {
            VideoCodec::H264 => packetize_h264_nal(nal, seq, timestamp, ssrc, mtu, is_last_nal),
            VideoCodec::H265 => packetize_h265_nal(nal, seq, timestamp, ssrc, mtu, is_last_nal),
        };
        out.extend(pkts);
    }
    out
}

fn push_rtp_header(buf: &mut Vec<u8>, marker: bool, seq: u16, timestamp: u32, ssrc: u32) {
    buf.push(0x80); // V=2, P=0, X=0, CC=0
    buf.push(if marker {
        0x80 | RTP_PAYLOAD_TYPE
    } else {
        RTP_PAYLOAD_TYPE
    });
    buf.extend_from_slice(&seq.to_be_bytes());
    buf.extend_from_slice(&timestamp.to_be_bytes());
    buf.extend_from_slice(&ssrc.to_be_bytes());
}

/// RFC 6184 H.264 RTP packetization: single NAL unit or FU-A fragmentation.
pub fn packetize_h264_nal(
    nal: &[u8],
    seq: &mut u16,
    timestamp: u32,
    ssrc: u32,
    mtu: usize,
    marker: bool,
) -> Vec<Vec<u8>> {
    if nal.is_empty() {
        return Vec::new();
    }
    let max_payload = mtu.saturating_sub(RTP_HEADER_LEN).max(16);
    if nal.len() <= max_payload {
        let mut pkt = Vec::with_capacity(RTP_HEADER_LEN + nal.len());
        push_rtp_header(&mut pkt, marker, *seq, timestamp, ssrc);
        *seq = seq.wrapping_add(1);
        pkt.extend_from_slice(nal);
        return vec![pkt];
    }

    let nal_hdr = nal[0];
    let fu_indicator = (nal_hdr & 0xe0) | 28; // NRI preserved, Type = 28 (FU-A)
    let nal_type = nal_hdr & 0x1f;
    let chunk_size = max_payload - 2;
    let body = &nal[1..];
    let total = body.len().div_ceil(chunk_size);
    let mut out = Vec::with_capacity(total);

    for (i, chunk) in body.chunks(chunk_size).enumerate() {
        let start = if i == 0 { 0x80 } else { 0x00 };
        let is_last = i + 1 == total;
        let end = if is_last { 0x40 } else { 0x00 };
        let fu_header = start | end | nal_type;

        let mut pkt = Vec::with_capacity(RTP_HEADER_LEN + 2 + chunk.len());
        push_rtp_header(&mut pkt, marker && is_last, *seq, timestamp, ssrc);
        *seq = seq.wrapping_add(1);
        pkt.push(fu_indicator);
        pkt.push(fu_header);
        pkt.extend_from_slice(chunk);
        out.push(pkt);
    }

    out
}

/// RFC 7798 H.265 RTP packetization: single NAL unit or FU fragmentation.
pub fn packetize_h265_nal(
    nal: &[u8],
    seq: &mut u16,
    timestamp: u32,
    ssrc: u32,
    mtu: usize,
    marker: bool,
) -> Vec<Vec<u8>> {
    if nal.is_empty() {
        return Vec::new();
    }
    let max_payload = mtu.saturating_sub(RTP_HEADER_LEN).max(16);
    if nal.len() <= max_payload || nal.len() < 2 {
        let mut pkt = Vec::with_capacity(RTP_HEADER_LEN + nal.len());
        push_rtp_header(&mut pkt, marker, *seq, timestamp, ssrc);
        *seq = seq.wrapping_add(1);
        pkt.extend_from_slice(nal);
        return vec![pkt];
    }

    let nal_type = (nal[0] >> 1) & 0x3f;
    let payload_hdr_0 = (nal[0] & 0x81) | (49 << 1); // Type = 49 (FU)
    let payload_hdr_1 = nal[1];
    let chunk_size = max_payload - 3;
    let body = &nal[2..];
    let total = body.len().div_ceil(chunk_size);
    let mut out = Vec::with_capacity(total);

    for (i, chunk) in body.chunks(chunk_size).enumerate() {
        let start = if i == 0 { 0x80 } else { 0x00 };
        let is_last = i + 1 == total;
        let end = if is_last { 0x40 } else { 0x00 };
        let fu_header = start | end | nal_type;

        let mut pkt = Vec::with_capacity(RTP_HEADER_LEN + 3 + chunk.len());
        push_rtp_header(&mut pkt, marker && is_last, *seq, timestamp, ssrc);
        *seq = seq.wrapping_add(1);
        pkt.push(payload_hdr_0);
        pkt.push(payload_hdr_1);
        pkt.push(fu_header);
        pkt.extend_from_slice(chunk);
        out.push(pkt);
    }

    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_single_nal_packetization() {
        let nal = [0x67, 0x42, 0xe0, 0x1f];
        let mut seq = 10;
        let pkts = packetize_h264_nal(&nal, &mut seq, 90_000, 0x1234_5678, 1400, true);
        assert_eq!(pkts.len(), 1);
        assert_eq!(seq, 11);
        let p = &pkts[0];
        assert_eq!(p.len(), 12 + nal.len());
        assert_eq!(p[0], 0x80);
        assert_eq!(p[1], 0x80 | 96); // marker=1, pt=96
        assert_eq!(u16::from_be_bytes([p[2], p[3]]), 10);
        assert_eq!(u32::from_be_bytes([p[4], p[5], p[6], p[7]]), 90_000);
        assert_eq!(&p[12..], &nal);
    }

    #[test]
    fn h264_fua_fragmentation_and_reassembly() {
        let mut nal = vec![0x65]; // NRI=3, type=5 (IDR)
        nal.extend((0..3000).map(|i| (i & 0xff) as u8));

        let mut seq = 100;
        let pkts = packetize_h264_nal(&nal, &mut seq, 180_000, 0xdead_beef, 1400, true);
        assert_eq!(pkts.len(), 3);
        assert_eq!(seq, 103);

        // Verify FU indicator and Start/End bits.
        assert_eq!(pkts[0][12], 0x7c); // (0x65 & 0xe0) | 28
        assert_eq!(pkts[0][13], 0x85); // S=1, E=0, type=5
        assert_eq!(pkts[0][1] & 0x80, 0); // marker=0

        assert_eq!(pkts[1][12], 0x7c);
        assert_eq!(pkts[1][13], 0x05); // S=0, E=0, type=5
        assert_eq!(pkts[1][1] & 0x80, 0);

        assert_eq!(pkts[2][12], 0x7c);
        assert_eq!(pkts[2][13], 0x45); // S=0, E=1, type=5
        assert_eq!(pkts[2][1] & 0x80, 0x80); // marker=1

        // Reassemble payload and compare against original NAL body.
        let mut reassembled = vec![0x65];
        for p in &pkts {
            reassembled.extend_from_slice(&p[14..]);
        }
        assert_eq!(reassembled, nal);
    }

    #[test]
    fn h265_single_and_fu_fragmentation() {
        // Single NAL
        let small = [0x40, 0x01, 0x0c, 0x01];
        let mut seq = 1;
        let pkts = packetize_h265_nal(&small, &mut seq, 45_000, 1, 1400, false);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0][1], 96); // marker=0
        assert_eq!(&pkts[0][12..], &small);

        // Large IDR_W_RADL (type 19 -> header bytes 0x26, 0x01)
        let mut large = vec![0x26, 0x01];
        large.extend((0..3200).map(|i| ((i * 7) & 0xff) as u8));
        let pkts = packetize_h265_nal(&large, &mut seq, 90_000, 1, 1400, true);
        assert_eq!(pkts.len(), 3);

        let expected_hdr0 = 49 << 1; // F=0, LayerId=0, Type=49 (FU)
        assert_eq!(pkts[0][12], expected_hdr0);
        assert_eq!(pkts[0][13], 0x01);
        assert_eq!(pkts[0][14], 0x80 | 19); // S=1, E=0, type=19
        assert_eq!(pkts[0][1] & 0x80, 0);

        assert_eq!(pkts[1][14], 19); // S=0, E=0, type=19
        assert_eq!(pkts[2][14], 0x40 | 19); // S=0, E=1, type=19
        assert_eq!(pkts[2][1] & 0x80, 0x80); // marker=1

        let mut reassembled = vec![0x26, 0x01];
        for p in &pkts {
            reassembled.extend_from_slice(&p[15..]);
        }
        assert_eq!(reassembled, large);
    }

    #[test]
    fn route_and_transport_parsing() {
        assert_eq!(
            parse_channel_from_uri("rtsp://192.168.1.2:8554/left"),
            Some(BowlChannel::Left)
        );
        assert_eq!(
            parse_channel_from_uri("rtsp://192.168.1.2:8554/right/trackID=0"),
            Some(BowlChannel::Right)
        );
        assert_eq!(
            parse_channel_from_uri("rtsp://192.168.1.2:8554/av0_0"),
            None
        );
        assert_eq!(
            parse_tcp_interleaved("RTP/AVP/TCP;unicast;interleaved=2-3"),
            Some((2, 3))
        );
        assert_eq!(
            parse_tcp_interleaved("RTP/AVP;unicast;client_port=5000-5001"),
            None
        );
    }

    #[test]
    fn sdp_and_base64_generation() {
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");

        let params = CodecParams {
            vps: Some(vec![0x40, 0x01]),
            sps: Some(vec![0x67, 0x42]),
            pps: Some(vec![0x68, 0xce]),
        };
        let sdp264 = build_sdp(
            BowlChannel::Left,
            VideoCodec::H264,
            &params,
            "rtsp://h/left/",
        );
        assert!(sdp264.contains("a=rtpmap:96 H264/90000"));
        assert!(sdp264.contains("sprop-parameter-sets=Z0I=,aM4="));
        assert!(sdp264.contains("a=control:trackID=0"));

        let sdp265 = build_sdp(
            BowlChannel::Right,
            VideoCodec::H265,
            &params,
            "rtsp://h/right/",
        );
        assert!(sdp265.contains("a=rtpmap:96 H265/90000"));
        assert!(sdp265.contains("sprop-vps=QAE=;sprop-sps=Z0I=;sprop-pps=aM4="));
    }

    #[tokio::test]
    async fn content_length_limit_returns_payload_too_large() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();

        let req =
            b"OPTIONS rtsp://127.0.0.1/left RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 4097\r\n\r\n";
        client.write_all(req).await.unwrap();

        let mut buf = Vec::new();
        let res = read_rtsp_request(&mut server, &mut buf).await;
        assert!(matches!(res, Err(RequestError::PayloadTooLarge)));

        // Non-numeric Content-Length is rejected as BadRequest.
        let req2 =
            b"OPTIONS rtsp://127.0.0.1/left RTSP/1.0\r\nCSeq: 2\r\nContent-Length: nope\r\n\r\n";
        client.write_all(req2).await.unwrap();
        buf.clear();
        let res2 = read_rtsp_request(&mut server, &mut buf).await;
        assert!(matches!(res2, Err(RequestError::BadRequest(_))));
    }

    #[test]
    fn parse_rtsp_request_rejects_bare_cr_lf_and_nul() {
        assert!(matches!(
            parse_rtsp_request(b"OPTIONS /left\n RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
            Err(RequestError::BadRequest(_))
        ));
        assert!(matches!(
            parse_rtsp_request(b"OPTIONS /left RTSP/1.0\r\nCSeq: 1\rInjected: x\r\n\r\n"),
            Err(RequestError::BadRequest(_))
        ));
        assert!(matches!(
            parse_rtsp_request(b"OPTIONS /left RTSP/1.0\r\nCSeq: 1\nInjected: x\r\n\r\n"),
            Err(RequestError::BadRequest(_))
        ));
        assert!(matches!(
            parse_rtsp_request(b"OPTIONS /left\0 RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
            Err(RequestError::BadRequest(_))
        ));
        assert!(matches!(
            parse_rtsp_request(b"OPTIONS /left RTSP/1.0\r\nCSeq: 1\x00\r\n\r\n"),
            Err(RequestError::BadRequest(_))
        ));
        assert!(parse_rtsp_request(b"OPTIONS /left RTSP/1.0\r\nCSeq: 1\r\n\r\n").is_ok());
    }

    #[test]
    fn rtsp_state_refuses_reopen_while_alive_or_shutting_down() {
        let shutting_down = Arc::new(AtomicBool::new(false));
        let active_encoders = Arc::new(AtomicUsize::new(0));
        let encoder_alive = Arc::new(AtomicBool::new(true));
        let rtsp = RtspState::new(
            CameraConfig::default(),
            shutting_down.clone(),
            active_encoders,
            encoder_alive.clone(),
        );

        // Refuses both channels while previous shared pump is still marked alive.
        assert!(rtsp.subscribe(BowlChannel::Left).is_none());
        assert!(rtsp.subscribe(BowlChannel::Right).is_none());
        assert!(rtsp.pump.lock().unwrap().is_none());

        // Refuses when shutting_down is set even if pump is no longer alive.
        encoder_alive.store(false, Ordering::Release);
        shutting_down.store(true, Ordering::Release);
        assert!(rtsp.subscribe(BowlChannel::Left).is_none());
        assert!(rtsp.subscribe(BowlChannel::Right).is_none());
        assert!(rtsp.pump.lock().unwrap().is_none());
    }

    #[test]
    fn pump_control_tracks_gens_and_cancel_stop() {
        let mut ctl = PumpControl {
            mode: PumpMode::Running,
            left_subs: 0,
            right_subs: 0,
            left_gen: 0,
            right_gen: 0,
        };
        assert_eq!(ctl.inc(BowlChannel::Left), 0);
        assert_eq!(ctl.left_subs, 1);
        assert_eq!(ctl.left_gen, 1);

        // Second subscriber to same channel does not bump generation.
        assert_eq!(ctl.inc(BowlChannel::Left), 1);
        assert_eq!(ctl.left_subs, 2);
        assert_eq!(ctl.left_gen, 1);

        // Dropping back to zero then resubscribing bumps generation.
        ctl.dec(BowlChannel::Left);
        ctl.dec(BowlChannel::Left);
        ctl.mode = PumpMode::Stopping;
        assert_eq!(ctl.inc(BowlChannel::Right), 0);
        ctl.mode = PumpMode::Running;
        assert_eq!(ctl.right_subs, 1);
        assert_eq!(ctl.right_gen, 1);
        assert_eq!(ctl.inc(BowlChannel::Left), 0);
        assert_eq!(ctl.left_gen, 2);
    }
}
