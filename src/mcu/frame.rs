//! Wire framing for the Oneisall PF11 companion MCU UART protocol.
//!
//! Frame layout:
//! `[0x55, 0xAA, 0x00, cmd:u8, len_hi:u8, len_lo:u8, payload:len, checksum:u8]`
//! where `checksum = sum(bytes[0..6+len]) & 0xFF`.

pub const FRAME_SYNC_0: u8 = 0x55;
pub const FRAME_SYNC_1: u8 = 0xAA;
pub const FRAME_VERSION: u8 = 0x00;
pub const HEADER_LEN: usize = 6;
pub const MAX_PAYLOAD_LEN: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Heartbeat,
    ProductInfo,
    WifiStatus,
    ResetRequest,
    DpStatus,
    TimeSync,
    FactoryTest,
    DpQuery,
    #[allow(clippy::enum_variant_names)]
    DpCommand,
    Init,
    Unknown(u8),
}

impl Command {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0x00 => Self::Heartbeat,
            0x01 => Self::ProductInfo,
            0x02 => Self::WifiStatus,
            0x04 => Self::ResetRequest,
            0x05 => Self::DpStatus,
            0x06 => Self::TimeSync,
            0x07 => Self::FactoryTest,
            0x08 => Self::DpQuery,
            0x09 => Self::DpCommand,
            0x34 => Self::Init,
            other => Self::Unknown(other),
        }
    }

    pub fn to_byte(self) -> u8 {
        match self {
            Self::Heartbeat => 0x00,
            Self::ProductInfo => 0x01,
            Self::WifiStatus => 0x02,
            Self::ResetRequest => 0x04,
            Self::DpStatus => 0x05,
            Self::TimeSync => 0x06,
            Self::FactoryTest => 0x07,
            Self::DpQuery => 0x08,
            Self::DpCommand => 0x09,
            Self::Init => 0x34,
            Self::Unknown(b) => b,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub cmd: Command,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(cmd: Command, payload: Vec<u8>) -> Self {
        Self { cmd, payload }
    }

    pub fn encode(&self) -> Vec<u8> {
        encode_frame(self.cmd, &self.payload)
    }

    pub fn heartbeat_query() -> Self {
        Self::new(Command::Heartbeat, Vec::new())
    }

    pub fn heartbeat_reply() -> Self {
        Self::new(Command::Heartbeat, vec![0x01])
    }

    pub fn product_info_query() -> Self {
        Self::new(Command::ProductInfo, Vec::new())
    }

    pub fn init() -> Self {
        Self::new(Command::Init, vec![0x05, 0x02])
    }

    pub fn factory_test_reply() -> Self {
        Self::new(Command::FactoryTest, vec![0x50, 0x00])
    }

    pub fn dp_query_all() -> Self {
        Self::new(Command::DpQuery, Vec::new())
    }

    pub fn time_sync_reply(payload: [u8; 8]) -> Self {
        Self::new(Command::TimeSync, payload.to_vec())
    }

    /// Report Wi-Fi online status (`cmd=0x02, payload=[0x04]`), prompting the MCU
    /// to emit its initial DP state snapshot (`0x01`, `0x04`, `0x0A`, `0x0D`, `0x0B`).
    pub fn wifi_online() -> Self {
        Self::new(Command::WifiStatus, vec![0x04])
    }
}

pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, b| acc.wrapping_add(*b))
}

pub fn encode_frame(cmd: Command, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= u16::MAX as usize, "MCU payload too large");
    let len = payload.len() as u16;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + 1);
    out.push(FRAME_SYNC_0);
    out.push(FRAME_SYNC_1);
    out.push(FRAME_VERSION);
    out.push(cmd.to_byte());
    out.push((len >> 8) as u8);
    out.push((len & 0xFF) as u8);
    out.extend_from_slice(payload);
    let sum = checksum(&out);
    out.push(sum);
    out
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    pub bad_checksums: u64,
    pub dropped_bytes: u64,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            bad_checksums: 0,
            dropped_bytes: 0,
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            if self.buf.len() < 2 {
                break;
            }
            // Resync to 0x55 0xAA header.
            if self.buf[0] != FRAME_SYNC_0 || self.buf[1] != FRAME_SYNC_1 {
                if let Some(pos) = self.buf[1..].iter().position(|&b| b == FRAME_SYNC_0) {
                    let drop_n = pos + 1;
                    self.dropped_bytes += drop_n as u64;
                    self.buf.drain(..drop_n);
                    continue;
                } else {
                    self.dropped_bytes += self.buf.len() as u64;
                    self.buf.clear();
                    break;
                }
            }
            if self.buf.len() < HEADER_LEN {
                break;
            }
            if self.buf[2] != FRAME_VERSION {
                // False sync, advance past first byte.
                self.dropped_bytes += 1;
                self.buf.drain(..1);
                continue;
            }
            let payload_len = u16::from_be_bytes([self.buf[4], self.buf[5]]) as usize;
            if payload_len > MAX_PAYLOAD_LEN {
                self.dropped_bytes += 2;
                self.buf.drain(..2);
                continue;
            }
            let total_len = HEADER_LEN + payload_len + 1;
            if self.buf.len() < total_len {
                break;
            }
            let expected = checksum(&self.buf[..HEADER_LEN + payload_len]);
            let actual = self.buf[HEADER_LEN + payload_len];
            if expected != actual {
                self.bad_checksums += 1;
                self.dropped_bytes += 2;
                self.buf.drain(..2);
                continue;
            }
            let cmd = Command::from_byte(self.buf[3]);
            let payload = self.buf[HEADER_LEN..HEADER_LEN + payload_len].to_vec();
            self.buf.drain(..total_len);
            frames.push(Frame { cmd, payload });
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_frames_encode_and_decode() {
        // Golden manual feed (1 portion).
        let feed_wire = encode_frame(
            Command::DpCommand,
            &[0x03, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01],
        );
        assert_eq!(
            feed_wire,
            vec![
                0x55, 0xaa, 0x00, 0x09, 0x00, 0x08, 0x03, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01,
                0x1a
            ]
        );

        // Golden heartbeat & reply.
        assert_eq!(
            Frame::heartbeat_query().encode(),
            vec![0x55, 0xaa, 0x00, 0x00, 0x00, 0x00, 0xff]
        );
        assert_eq!(
            Frame::heartbeat_reply().encode(),
            vec![0x55, 0xaa, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01]
        );

        // Golden product info query.
        assert_eq!(
            Frame::product_info_query().encode(),
            vec![0x55, 0xaa, 0x00, 0x01, 0x00, 0x00, 0x00]
        );

        // Init and FactoryTest reply.
        assert_eq!(Frame::init().payload, vec![0x05, 0x02]);
        assert_eq!(Frame::factory_test_reply().payload, vec![0x50, 0x00]);

        let mut dec = FrameDecoder::new();
        let out = dec.feed(&feed_wire);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].cmd, Command::DpCommand);
        assert_eq!(
            out[0].payload,
            vec![0x03, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01]
        );
    }

    #[test]
    fn decoder_resyncs_through_garbage_and_bad_checksum() {
        let mut dec = FrameDecoder::new();
        let mut stream = vec![0xde, 0xad, 0x55, 0x11, 0xbe, 0xef];
        // Bad checksum heartbeat frame.
        stream.extend_from_slice(&[0x55, 0xaa, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // Valid product info frame split across two feeds.
        let good = Frame::new(Command::ProductInfo, b"{\"v\":\"2.24.24\"}".to_vec()).encode();
        stream.extend_from_slice(&good[..5]);

        assert!(dec.feed(&stream).is_empty());
        assert_eq!(dec.bad_checksums, 1);

        let frames = dec.feed(&good[5..]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].cmd, Command::ProductInfo);
        assert_eq!(frames[0].payload, b"{\"v\":\"2.24.24\"}");
        assert!(dec.dropped_bytes > 0);
    }
}
