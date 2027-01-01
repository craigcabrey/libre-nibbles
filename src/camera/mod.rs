pub mod alarm;
pub mod rtsp;
pub mod venc;

use serde::{Deserialize, Serialize};

use crate::config::{CameraConfig, StreamMode, VideoCodec};

pub const STITCHED_CODEC: &str = "h265";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraInfo {
    pub rtsp_online: bool,
    pub rtsp_port: u16,
    pub main_url: String,
    pub sub_url: String,
    pub stream_mode: StreamMode,
    pub stitched_codec: String,
    pub separate_codec: VideoCodec,
    pub separate_rtsp_port: u16,
    pub left_url: Option<String>,
    pub right_url: Option<String>,
    pub separate_active: bool,
}

impl CameraInfo {
    pub fn build(
        ip: Option<&str>,
        rtsp_port: u16,
        rtsp_online: bool,
        camera_cfg: &CameraConfig,
        separate_active: bool,
    ) -> Self {
        let host = ip.unwrap_or("127.0.0.1");
        let sep_port = camera_cfg.separate_rtsp_port;
        let (left_url, right_url) = if camera_cfg.stream_mode.enables_separate() {
            (
                Some(format!("rtsp://{host}:{sep_port}/left")),
                Some(format!("rtsp://{host}:{sep_port}/right")),
            )
        } else {
            (None, None)
        };
        Self {
            rtsp_online,
            rtsp_port,
            main_url: format!("rtsp://{host}:{rtsp_port}/av0_0"),
            sub_url: format!("rtsp://{host}:{rtsp_port}/av0_1"),
            stream_mode: camera_cfg.stream_mode,
            stitched_codec: STITCHED_CODEC.to_string(),
            separate_codec: camera_cfg.separate_codec,
            separate_rtsp_port: sep_port,
            left_url,
            right_url,
            separate_active,
        }
    }
}
