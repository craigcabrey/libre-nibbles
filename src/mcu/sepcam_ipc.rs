use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tracing::{debug, info, warn};

use super::frame::{Frame, FrameDecoder};
use super::McuTransport;

#[allow(dead_code)] // Documented default sepcamera IPC socket path.
pub const DEFAULT_SEPCAM_SOCKET: &str = "/tmp/.SDK_IPC_LINK";
pub const IPC_HEADER_LEN: usize = 28;
pub const IPC_BINARY_HEAD_LEN: usize = 8;
pub const IPC_CLIENT_NAME: &[u8] = b"tuya";

pub const MSG_ID_MCU_TX: u16 = 0x0104;
pub const MSG_ID_MCU_RX: u16 = 0x272a;
pub const BINARY_MAGIC: u16 = 0xAA55;
pub const BINARY_KIND_TX: u16 = 1;
pub const BINARY_KIND_RX: u16 = 2;

/// Wrap a raw UART frame into a `/tmp/.SDK_IPC_LINK` TX packet (`msg_id = 0x0104`).
pub fn encode_ipc_tx_packet(uart_frame: &[u8]) -> Vec<u8> {
    let bin_len = (IPC_BINARY_HEAD_LEN + uart_frame.len()) as u16;
    let total_len = (IPC_HEADER_LEN + IPC_BINARY_HEAD_LEN + uart_frame.len()) as u32;

    let mut buf = Vec::with_capacity(total_len as usize);
    // client_name[15] + nul
    let mut name = [0u8; 16];
    let n = IPC_CLIENT_NAME.len().min(15);
    name[..n].copy_from_slice(&IPC_CLIENT_NAME[..n]);
    buf.extend_from_slice(&name);
    // msg_id: u16 LE, reserved: u16 LE
    buf.extend_from_slice(&MSG_ID_MCU_TX.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    // total_len: u32 LE, reserved2: u32 LE
    buf.extend_from_slice(&total_len.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    // 8-byte LE binary_head { magic: 0xAA55, kind: 1, len: 8 + frame_len, rsv: 0 }
    buf.extend_from_slice(&BINARY_MAGIC.to_le_bytes());
    buf.extend_from_slice(&BINARY_KIND_TX.to_le_bytes());
    buf.extend_from_slice(&bin_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    // Raw UART frame bytes.
    buf.extend_from_slice(uart_frame);
    buf
}

#[derive(Debug, Default)]
pub struct IpcPacketDecoder {
    buf: Vec<u8>,
    frame_decoder: FrameDecoder,
}

impl IpcPacketDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
            frame_decoder: FrameDecoder::new(),
        }
    }

    /// Feed raw bytes read from `/tmp/.SDK_IPC_LINK`, extracting UART frames from
    /// `msg_id = 0x272a` packets whose `binary_head` has `magic == 0xAA55 && kind == 2`.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        while self.buf.len() >= IPC_HEADER_LEN {
            let msg_id = u16::from_le_bytes([self.buf[16], self.buf[17]]);
            let total_len =
                u32::from_le_bytes([self.buf[20], self.buf[21], self.buf[22], self.buf[23]])
                    as usize;

            if !(IPC_HEADER_LEN..=65_536).contains(&total_len) {
                // Corrupt header; drop 1 byte and continue scanning.
                self.buf.drain(..1);
                continue;
            }
            if self.buf.len() < total_len {
                break;
            }
            let payload = &self.buf[IPC_HEADER_LEN..total_len];
            if msg_id == MSG_ID_MCU_RX && payload.len() >= IPC_BINARY_HEAD_LEN {
                let magic = u16::from_le_bytes([payload[0], payload[1]]);
                let kind = u16::from_le_bytes([payload[2], payload[3]]);
                let bin_len = u16::from_le_bytes([payload[4], payload[5]]) as usize;
                if magic == BINARY_MAGIC && kind == BINARY_KIND_RX {
                    let end = bin_len.min(payload.len());
                    if end >= IPC_BINARY_HEAD_LEN {
                        let uart_bytes = &payload[IPC_BINARY_HEAD_LEN..end];
                        frames.extend(self.frame_decoder.feed(uart_bytes));
                    }
                }
            }
            self.buf.drain(..total_len);
        }
        frames
    }
}

pub struct SepcamIpcTransport {
    socket_path: String,
    stream: Option<UnixStream>,
    decoder: IpcPacketDecoder,
    rx_queue: Vec<Frame>,
    tmp: [u8; 1024],
    backoff_ms: u64,
}

impl SepcamIpcTransport {
    pub fn new(socket_path: String) -> Self {
        Self {
            socket_path,
            stream: None,
            decoder: IpcPacketDecoder::new(),
            rx_queue: Vec::new(),
            tmp: [0u8; 1024],
            backoff_ms: 250,
        }
    }

    async fn ensure_connected(&mut self) -> Result<&mut UnixStream, String> {
        if self.stream.is_none() {
            match UnixStream::connect(&self.socket_path).await {
                Ok(s) => {
                    info!(socket = %self.socket_path, "connected to sepcamera IPC link");
                    self.backoff_ms = 250;
                    self.decoder = IpcPacketDecoder::new();
                    self.stream = Some(s);
                }
                Err(e) => {
                    let delay = Duration::from_millis(self.backoff_ms);
                    self.backoff_ms = (self.backoff_ms * 2).min(10_000);
                    warn!(socket = %self.socket_path, error = %e, retry_ms = delay.as_millis() as u64, "sepcamera IPC connect failed");
                    tokio::time::sleep(delay).await;
                    return Err(format!("IPC connect failed: {e}"));
                }
            }
        }
        Ok(self.stream.as_mut().unwrap())
    }
}

impl McuTransport for SepcamIpcTransport {
    fn send_frame<'a>(
        &'a mut self,
        frame: &'a Frame,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let wire = encode_ipc_tx_packet(&frame.encode());
            let stream = self.ensure_connected().await?;
            match stream.write_all(&wire).await {
                Ok(()) => {
                    debug!(cmd = ?frame.cmd, len = frame.payload.len(), "sent IPC MCU frame");
                    Ok(())
                }
                Err(e) => {
                    self.stream = None;
                    Err(format!("IPC write failed: {e}"))
                }
            }
        })
    }

    fn recv_frame<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Frame, String>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                if !self.rx_queue.is_empty() {
                    return Ok(self.rx_queue.remove(0));
                }
                self.ensure_connected().await?;
                let (stream, tmp) = (self.stream.as_mut().unwrap(), &mut self.tmp);
                match stream.read(tmp).await {
                    Ok(0) => {
                        self.stream = None;
                        return Err("sepcamera IPC EOF".to_string());
                    }
                    Ok(n) => {
                        let parsed = self.decoder.feed(&self.tmp[..n]);
                        self.rx_queue.extend(parsed);
                    }
                    Err(e) => {
                        self.stream = None;
                        return Err(format!("sepcamera IPC read failed: {e}"));
                    }
                }
            }
        })
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcu::frame::Command;

    #[test]
    fn ipc_tx_packet_matches_spec() {
        let uart = Frame::heartbeat_query().encode();
        let pkt = encode_ipc_tx_packet(&uart);
        assert_eq!(pkt.len(), IPC_HEADER_LEN + IPC_BINARY_HEAD_LEN + uart.len());
        assert_eq!(&pkt[..4], b"tuya");
        assert_eq!(&pkt[4..16], &[0u8; 12]);
        assert_eq!(u16::from_le_bytes([pkt[16], pkt[17]]), MSG_ID_MCU_TX);
        assert_eq!(
            u32::from_le_bytes([pkt[20], pkt[21], pkt[22], pkt[23]]) as usize,
            pkt.len()
        );
        assert_eq!(u16::from_le_bytes([pkt[28], pkt[29]]), BINARY_MAGIC);
        assert_eq!(u16::from_le_bytes([pkt[30], pkt[31]]), BINARY_KIND_TX);
        assert_eq!(
            u16::from_le_bytes([pkt[32], pkt[33]]) as usize,
            IPC_BINARY_HEAD_LEN + uart.len()
        );
        assert_eq!(&pkt[36..], uart.as_slice());
    }

    #[test]
    fn ipc_rx_decoder_extracts_uart_and_ignores_unrelated_msgs() {
        let mut dec = IpcPacketDecoder::new();

        // Unrelated IPC packet (msg_id = 0x0846).
        let mut noise = vec![0u8; IPC_HEADER_LEN + 4];
        noise[16..18].copy_from_slice(&0x0846u16.to_le_bytes());
        noise[20..24].copy_from_slice(&((IPC_HEADER_LEN + 4) as u32).to_le_bytes());
        assert!(dec.feed(&noise).is_empty());

        // Real MCU RX packet (msg_id = 0x272a, magic = 0xAA55, kind = 2).
        let uart = Frame::new(Command::DpStatus, vec![0x0D, 0x05, 0x00, 0x01, 0x02]).encode();
        let bin_len = (IPC_BINARY_HEAD_LEN + uart.len()) as u16;
        let total_len = (IPC_HEADER_LEN + IPC_BINARY_HEAD_LEN + uart.len()) as u32;
        let mut rx = vec![0u8; total_len as usize];
        rx[..4].copy_from_slice(b"sepc");
        rx[16..18].copy_from_slice(&MSG_ID_MCU_RX.to_le_bytes());
        rx[20..24].copy_from_slice(&total_len.to_le_bytes());
        rx[28..30].copy_from_slice(&BINARY_MAGIC.to_le_bytes());
        rx[30..32].copy_from_slice(&BINARY_KIND_RX.to_le_bytes());
        rx[32..34].copy_from_slice(&bin_len.to_le_bytes());
        rx[36..].copy_from_slice(&uart);

        // Split across two reads.
        assert!(dec.feed(&rx[..19]).is_empty());
        let frames = dec.feed(&rx[19..]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].cmd, Command::DpStatus);
        assert_eq!(frames[0].payload, vec![0x0D, 0x05, 0x00, 0x01, 0x02]);
    }
}
