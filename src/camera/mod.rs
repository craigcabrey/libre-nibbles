pub mod alarm;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraInfo {
    pub rtsp_online: bool,
    pub rtsp_port: u16,
    pub main_url: String,
    pub sub_url: String,
}

impl CameraInfo {
    pub fn build(ip: Option<&str>, rtsp_port: u16, rtsp_online: bool) -> Self {
        let host = ip.unwrap_or("127.0.0.1");
        Self {
            rtsp_online,
            rtsp_port,
            main_url: format!("rtsp://{host}:{rtsp_port}/av0_0"),
            sub_url: format!("rtsp://{host}:{rtsp_port}/av0_1"),
        }
    }
}
