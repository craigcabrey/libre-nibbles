# Dual-Stream Hardware-Accelerated RTSP Architecture

`libre-nibbles` includes an optional, pure-Rust RTSP/1.0 server that taps the SigmaStar SSC373D scaler outputs directly to spare hardware `MI_VENC` channels, exposing independent **left** and **right** bowl video streams alongside the stock stitched `sepcamera` stream.

See also: [README](../README.md) · [Hardware & Integration Test Matrix](hardware-test-matrix.md) · [Example Config](../deploy/libre-nibbles.toml.example)

---

## Overview

The `[camera]` section of `/ext/etc/libre-nibbles/config.toml` (and `GET`/`PATCH /api/v1/camera/config`) controls stream modes and encoder parameters:

| Field | Default | Allowed / Clamped | Description |
| :--- | :--- | :--- | :--- |
| `stream_mode` | `"stitched"` | `"stitched"`, `"separate"`, `"both"` | Selects native `sepcamera` `:554`, sidecar `:8554`, or both |
| `separate_codec` | `"h264"` | `"h264"`, `"h265"` | Hardware encoder codec for `:8554/left` and `:8554/right` |
| `separate_rtsp_port` | `8554` | Non-reserved `u16` | Sidecar RTSP listen port (resets `0`, `22`, `123`, `2222`, `rtsp_port`, or `http_port` to `8554`, or `8555` if that conflicts) |
| `separate_bitrate_kbps` | `1024` | `256..=4096` | VBR target bitrate for each sidecar encoder channel |
| `separate_fps` | `15` | `5..=30` | Bind and encoder frame rate |
| `separate_gop` | `30` | `5..=120` | Keyframe interval (GOP length in frames) |

If `[camera]` contains invalid TOML types or enum values, `Config::load` logs a warning and falls back to `CameraConfig::default()` without breaking feeder boot. Updates through `PATCH /api/v1/camera/config` persist atomically (`Config::save_atomic`, preserving file mode or defaulting to `0o600`) and trigger a live reload via `shared.camera_reload`.

### RTSP Endpoints

| Endpoint | Owner | Media | Codec & Resolution | Lifecycle |
| :--- | :--- | :--- | :--- | :--- |
| `rtsp://<host>:554/av0_0` | `sepcamera` | Video + Audio | Stitched H.265 `1280×1440 @ 15 fps` + `adpcm_g726le 8000 Hz` | Always owned by `sepcamera` |
| `rtsp://<host>:554/av0_1` | `sepcamera` | Video + Audio | Stitched sub-stream (H.265) | Always owned by `sepcamera` |
| `rtsp://<host>:8554/left` | `libre-nibbles` | **Video only** | H.264 or H.265 `1280×720` (`SCL(0,0,0) -> VENC(0,2,0)`) | On-demand, idle teardown |
| `rtsp://<host>:8554/right` | `libre-nibbles` | **Video only** | H.264 or H.265 `1280×720` (`SCL(0,1,0) -> VENC(0,3,0)`) | On-demand, idle teardown |

Paths also accept a trailing `/` or `/trackID=0` (for example `/left/trackID=0`). Only **RFC 2326 §10.12 TCP interleaved** transport (`RTP/AVP/TCP;unicast;interleaved=...`) is supported; non-TCP `SETUP` requests return `461 Unsupported Transport`.

`GET /api/v1/status` reports the active camera state via `CameraInfo` (`rtsp_online`, `stitched_online`, `separate_online`, `rtsp_port`, `main_url`, `sub_url`, `stream_mode`, `stitched_codec`, `separate_codec`, `separate_rtsp_port`, `left_url`, `right_url`, `separate_active`). `stitched_codec` is always `"h265"`.

### Mode-Aware `rtsp_online` Health Probe

`rtsp_online` (used by `GET /health`, `GET /api/v1/status`, update promotion gates, and Home Assistant `camera_rtsp_online`) adapts to `camera.stream_mode`:

- **`"stitched"`** (default): probes only `rtsp_port` (`:554`). `stitched_online` is `Some(bool)`, `separate_online` is `None`.
- **`"separate"`**: probes only `separate_rtsp_port` (`:8554`). `stitched_online` is `None`, `separate_online` is `Some(bool)`.
- **`"both"`**: probes both ports and stays healthy if **either** is reachable (`stitched_online || separate_online`).

`PATCH /api/v1/camera/config` re-probes immediately after reloading, and the RTSP supervisor refreshes the probe after binding or disabling `:8554`. Note that `pf11-root verify` still expects `:554` for stock stitched installs.

### On-Demand Encoder Lifecycle & Idle Teardown

The `:8554` server (`src/camera/rtsp.rs`) keeps the hardware encoder completely closed when no viewer is playing:

1. `run_rtsp_supervisor` binds `0.0.0.0:<separate_rtsp_port>` only when `stream_mode` is `"separate"` or `"both"`.
2. `OPTIONS`, `DESCRIBE`, and `SETUP` do **not** open `/dev/mi_venc`. Once seen on a previous frame, parameter sets (`sps`/`pps` for H.264; `vps`/`sps`/`pps` for H.265) are cached in `CodecParams` for instant SDP `sprop-*` generation.
3. On `PLAY`, `RtspState::subscribe` spawns the single shared `venc-pump` OS thread (128 KiB stack) if none is running, or attaches to the existing pump (canceling a pending `PumpMode::Stopping` transition on rapid reconnects).
4. Each channel uses a per-channel broadcast ring (`BROADCAST_CAPACITY = 6`). New or lagged clients wait for the next random-access keyframe (`is_keyframe`) before emitting RTP packets.
5. When a channel drops to zero subscribers while the other channel is still active, `PumpChannelState::poll` marks it inactive and stops polling it, keeping the shared `VencDevice` open.
6. When **both** channels reach zero subscribers, `Subscription::release` sets `PumpMode::Stopping`. The pump loop exits, explicitly drops `VencDevice` (closing `mem_fd`, `venc_fd`, `sys_fd` in order), and only then clears `encoder_alive`.
7. Rapid client reconnects (`ffprobe` → `ffmpeg` → Homebridge) wait up to `PUMP_RECONNECT_WAIT` (`500 ms`) for an exiting pump thread to finish. Shutdown/reloads wait up to `ENCODER_STOP_TIMEOUT` (`2 s`); if the thread has not exited, `encoder_alive` stays `true` and reopening `/dev/mi_venc` is refused to prevent concurrent device handles.

Server limits and timeouts:
- `MAX_RTSP_CLIENTS = 4` (excess connections receive `503 Service Unavailable`)
- `MAX_RTSP_HEADER_BYTES = 8192`, `MAX_RTSP_BODY_BYTES = 4096` (`413 Payload Too Large`)
- `RTSP_PRE_PLAY_TIMEOUT = 10s`, `RTSP_PLAY_IDLE_TIMEOUT = 60s`, `RTSP_WRITE_TIMEOUT = 5s`
- `DEFAULT_MTU = 1400`, `RTP_PAYLOAD_TYPE = 96` (RFC 6184 H.264 FU-A / RFC 7798 H.265 FU)
- `SSRC = 0x4c4e_0000 | ch.venc_chn()` (`0x4c4e0002` left, `0x4c4e0003` right)

---

## Hardware Pipeline

`sepcamera` initializes and owns the sensor capture, scaling, stitching, and primary encoding pipeline. `libre-nibbles` performs a cross-process bind from the existing scaler output ports into two spare `MI_VENC` channels (`2` and `3`):

```mermaid
flowchart LR
    subgraph SEPCAM["sepcamera (vendor process)"]
        VIF["VIF"] --> ISP["ISP"]
        ISP --> SCL0["SCL(0, 0, 0)\nleft 1280×720"]
        ISP --> SCL1["SCL(0, 1, 0)\nright 1280×720"]
        SCL0 --> VDISP["VDISP\n(stitch)"]
        SCL1 --> VDISP
        VDISP --> VENC0["VENC(0, 0/1, 0)\nH.265"]
        VENC0 --> RTSP554[":554/av0_0, /av0_1\n(video + audio)"]
    end

    subgraph LN["libre-nibbles (single venc-pump thread)"]
        VENC2["VENC(0, 2, 0)\nH.264 / H.265"]
        VENC3["VENC(0, 3, 0)\nH.264 / H.265"]
        PUMP["MI_SYS / MI_VENC\n/dev/mem mmap"]
        RTSP8554[":8554/left, /right\n(video-only, on-demand)"]
        VENC2 --> PUMP
        VENC3 --> PUMP
        PUMP --> RTSP8554
    end

    SCL0 -.->|"BindChnPort2\n(MI_SYS_BIND_FRAME_BASE)"| VENC2
    SCL1 -.->|"BindChnPort2\n(MI_SYS_BIND_FRAME_BASE)"| VENC3
```

---

## `sepcamera` Dependency

- **`sepcamera` must be running**: `libre-nibbles` does **not** initialize the camera sensor. It relies on `sepcamera` to bring up and keep alive the `VIF -> ISP -> SCL` pipeline before binding `SCL(0, 0, 0)` and `SCL(0, 1, 0)`.
- **Stitched streams (`:554/av0_0`, `:554/av0_1` — `stream_mode = "stitched"` and `"both"`) require RTSP-capable `sepcamera`**: Stock firmware `FmVer >= 2.0.35` removed the call to `init_rtsp_task` inside `/fm/usr/bin/sepcamera` (see [README](../README.md#3-install-libre-nibbles-over-ssh)), so port `554` refuses connections even when `rtsp_enable=1`. Units running `FmVer >= 2.0.35` must pass `--sepcamera-bin /path/to/sepcamera-2.0.26` (or equivalent) to `pf11-root install` (or `--sepcamera` to `deploy/pack-cusfm.sh`) to serve `:554` stitched streams.
- **Separate streams (`:8554/left`, `:8554/right`) do not use `sepcamera`'s RTSP task**: Because `libre-nibbles` reads directly from `SCL` via `MI_SYS`/`MI_VENC` and serves RTSP itself, `:8554` only depends on `sepcamera`'s `VIF -> ISP -> SCL` pipeline rather than `init_rtsp_task`. In `separate` mode (and `both` when `:554` is absent), `rtsp_online` stays healthy as long as `:8554` is listening. **Verified live with `rtsp_enable=0` on PF11 (port `554` closed, `sepcamera` running): both `:8554/left` and `:8554/right` decoded `h264 Baseline 1280×720 yuv420p @ 15000/1001` and `/health` returned `HTTP 200`.** (Testing on a stock `FmVer >= 2.0.35` binary itself is still pending.)

---

## `MI_SYS` / `MI_VENC` Kernel ABI Invariants & Gotchas

All verified SigmaStar SSC373D ioctl definitions live in `src/camera/venc.rs`. Ioctls are wrapped in `MiIoctlWrap { pad: u32, size: u32, p_arg: usize }`.

| Constant | Value | Device | Purpose |
| :--- | :--- | :--- | :--- |
| `MI_MOD_VENC` / `MI_MOD_SCL` | `2` / `34` | `/dev/mi_sys` | Module IDs for `BindChnPort2` |
| `MI_SYS_BIND_FRAME_BASE` | `1` | `/dev/mi_sys` | Frame-based bind mode |
| `CMD_GET_CHN_ATTR` | `0xc058_6909` | `/dev/mi_venc` | Query `VENC(0, 0)` template attributes (88 bytes / 22 `u32` words) |
| `CMD_CREATE_CHN` | `0x4058_6900` | `/dev/mi_venc` | Create `VENC(0, 2)` / `VENC(0, 3)` (`codec_type=2, rc_mode=2` for H.264 VBR; `codec_type=3, rc_mode=10` for H.265 VBR) |
| `CMD_START_RECV_PIC` | `0x4008_6904` | `/dev/mi_venc` | Start receiving frames on the sidecar channel |
| `CMD_BIND_CHN_PORT2` | `0x4038_6903` | `/dev/mi_sys` | Bind `SCL(0, scl_chn, 0) -> VENC(0, venc_chn, 0)` |
| `CMD_GET_CHN_BUF_MAP` | `0xc010_6936` | `/dev/mi_venc` | Fetch `(h_lo, h_hi)` `hBufHandle` (words `[2..4]`); null handle is rejected |
| `CMD_GET_STREAM_PACK` | `0xc050_6939` | `/dev/mi_venc` | Poll encoded frame (`pack[12]` = `miu_phy`, `pack[14]` = `len`, `pack[15]` = `timeout_ms`) |
| `CMD_RELEASE_STREAM_PACK` | `0x4010_693c` | `/dev/mi_venc` | Release frame buffer (`[0, venc_chn, h_lo, h_hi]`) |

### Critical Invariants

1. **Single shared `venc-pump` OS thread and FD set**:
   `VencDevice` owns one `sys_fd` (`/dev/mi_sys`), one `venc_fd` (`/dev/mi_venc`), and one `mem_fd` (`/dev/mem`, `O_RDONLY | O_SYNC`), and all `MI_SYS`/`MI_VENC` ioctls run strictly sequentially on the single `venc-pump` thread (left, then right). `mi_venc.ko` has a global `rwsem` deadlock that hangs in uninterruptible kernel `D`-state when two threads issue `GET_STREAM_PACK` (`RingPoolGetHeadRecord`) and `RELEASE_STREAM_PACK` (`RingPoolReleaseHeadRecord`) concurrently. Rust struct field order ensures `Drop` closes `mem_fd` → `venc_fd` → `sys_fd`, allowing the kernel driver to tear down sidecar channels cleanly.

2. **Pass `hBufHandle` to `CMD_RELEASE_STREAM_PACK`, never `phyAddr`**:
   `CMD_RELEASE_STREAM_PACK` **must** receive the `(h_lo, h_hi)` handle returned by `CMD_GET_CHN_BUF_MAP`. Passing `pack[12]` (`phyAddr`) instead triggers an uninterruptible kernel `D`-state hang. If `CMD_RELEASE_STREAM_PACK` fails, `read_frame` returns `ReadError::Fatal` and the pump immediately closes the shared device.

3. **`E_MI_ERR_NOBUF` (`0xa009_201f`) is a normal poll timeout**:
   `VencDevice::read_frame` polls with `VENC_READ_TIMEOUT_MS = 30`. Return code `0xa009_201f` (along with `EAGAIN`, `ETIMEDOUT`, and `EINTR`) maps to `ReadOutcome::Timeout` rather than an error.

4. **Physical memory bounds validation**:
   Before `mmap`ing `/dev/mem` (page-aligned via `PAGE_SIZE_MASK = 0x0fff`), `resolve_validated_phys_addr` normalizes MIU-relative addresses below `MIU_BASE_OFFSET` (`0x2000_0000`) and validates that `len > 0`, `len <= MAX_FRAME_BYTES` (`1_048_576`), and the full range fits within the 128 MiB DDR window (`0x2000_0000..=0x2800_0000`). Out-of-bounds addresses are rejected with a warning, while the buffer handle is still released cleanly.

5. **Stock `sepcamera` `codec_type=0` quirk**:
   In `sepcamera`'s `video_channel_cfg.ini`, changing `codec_type` from `2` to `0` only rewrites the RTSP SDP header to `H264/90000` while the binary continues emitting HEVC (H.265) NAL units. Leave `codec_type=2` for `:554/av0_0` and `:554/av0_1`; use `libre-nibbles`'s `:8554` streams when true hardware H.264 is required.

---

## Homebridge `Camera-ffmpeg` Passthrough Snippet

For lowest latency and zero transcoding on Homebridge, use `vcodec: "copy"` with `audio: false` and TCP RTSP transport. Omit `videoFilter`, `encoderOptions`, and `acodec` (the `:8554` endpoints are video-only, and `separate_codec = "h264"` passes straight into HomeKit):

```json
{
  "name": "Feeder Left Bowl",
  "videoConfig": {
    "source": "-rtsp_transport tcp -i rtsp://<feeder-ip>:8554/left",
    "stillImageSource": "-rtsp_transport tcp -i rtsp://<feeder-ip>:8554/left",
    "vcodec": "copy",
    "audio": false,
    "maxStreams": 2,
    "maxWidth": 1280,
    "maxHeight": 720,
    "maxFPS": 15
  }
}
```

Duplicate the entry pointing at `rtsp://<feeder-ip>:8554/right` for the right bowl.
