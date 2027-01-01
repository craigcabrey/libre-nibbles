//! Hardware-accelerated SigmaStar SSC373D MI_VENC sidecar reader.
//!
//! Binds the stock `sepcamera` scaler outputs directly to spare hardware
//! encoder channels over ONE shared set of `/dev/mi_sys`, `/dev/mi_venc`, and
//! `/dev/mem` file descriptors (`VencDevice`):
//! - Left bowl:  `SCL(0, 0, 0) -> VENC(0, 2, 0)`
//! - Right bowl: `SCL(0, 1, 0) -> VENC(0, 3, 0)`
//!
//! All `MI_SYS` and `MI_VENC` ioctls MUST run sequentially on a single thread
//! because `mi_venc.ko` can deadlock in kernel D-state when two threads issue
//! `RingPoolGetHeadRecord` and `RingPoolReleaseHeadRecord` concurrently.
//!
//! Closing `mem_fd`, then `venc_fd`, then `sys_fd` allows the kernel driver to
//! tear down the sidecar channels automatically.

use std::fmt;

use crate::config::VideoCodec;

#[cfg(any(target_os = "linux", test))]
const MIU_BASE_OFFSET: u32 = 0x2000_0000;
#[cfg(any(target_os = "linux", test))]
const DDR_SIZE_BYTES: u32 = 128 * 1024 * 1024;
#[cfg(any(target_os = "linux", test))]
const MIU_END_OFFSET: u32 = MIU_BASE_OFFSET + DDR_SIZE_BYTES;

#[cfg(any(target_os = "linux", test))]
fn resolve_validated_phys_addr(miu_phy: u32, len: usize) -> Option<u32> {
    let len_u32 = u32::try_from(len).ok()?;
    if len_u32 == 0 {
        return None;
    }
    let phys = if miu_phy < MIU_BASE_OFFSET {
        MIU_BASE_OFFSET.checked_add(miu_phy)?
    } else {
        miu_phy
    };
    if phys < MIU_BASE_OFFSET {
        return None;
    }
    let end = phys.checked_add(len_u32)?;
    if end > MIU_END_OFFSET {
        return None;
    }
    Some(phys)
}

#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum ReadError {
    Transient(String),
    Fatal(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(msg) | Self::Fatal(msg) => f.write_str(msg),
        }
    }
}

#[cfg(target_os = "linux")]
pub const FRAME_WIDTH: u32 = 1280;
#[cfg(target_os = "linux")]
pub const FRAME_HEIGHT: u32 = 720;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BowlChannel {
    Left,
    Right,
}

impl BowlChannel {
    #[cfg(target_os = "linux")]
    pub fn scl_chn(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }

    pub fn venc_chn(self) -> u32 {
        match self {
            Self::Left => 2,
            Self::Right => 3,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Split an Annex-B bitstream frame into individual NAL unit payloads
/// (without start codes). Supports both 3-byte (`00 00 01`) and 4-byte
/// (`00 00 00 01`) start codes.
pub fn split_annexb_nals(frame: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = frame.len();

    // Locate first start code.
    let mut nal_start = match find_start_code(frame, 0) {
        Some((pos, sc_len)) => pos + sc_len,
        None => return nals,
    };
    let mut i = nal_start;

    while i < len {
        if let Some((pos, sc_len)) = find_start_code(frame, i) {
            let nal = &frame[nal_start..pos];
            if !nal.is_empty() {
                nals.push(nal);
            }
            nal_start = pos + sc_len;
            i = nal_start;
        } else {
            break;
        }
    }

    if nal_start < len {
        let nal = &frame[nal_start..len];
        if !nal.is_empty() {
            nals.push(nal);
        }
    }

    nals
}

/// Find the earliest Annex-B start code at or after `from`.
/// Returns `(byte_offset, start_code_len)` where `start_code_len` is 3 or 4.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    let len = data.len();
    while i + 3 <= len {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

/// Extract H.264 SPS (type 7) and PPS (type 8) NAL units, if present.
pub fn extract_h264_params(nals: &[&[u8]]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1f {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

/// Extracted H.265 parameter set NAL units (VPS, SPS, PPS).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct H265Params {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

/// Extract H.265 VPS (type 32), SPS (type 33), and PPS (type 34) NAL units, if present.
pub fn extract_h265_params(nals: &[&[u8]]) -> H265Params {
    let mut out = H265Params::default();
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        match (nal[0] >> 1) & 0x3f {
            32 => out.vps = Some(nal.to_vec()),
            33 => out.sps = Some(nal.to_vec()),
            34 => out.pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    out
}

/// Return `true` if the NAL list begins a random-access keyframe.
pub fn is_keyframe(nals: &[&[u8]], codec: VideoCodec) -> bool {
    nals.iter().any(|nal| {
        if nal.is_empty() {
            return false;
        }
        match codec {
            VideoCodec::H264 => matches!(nal[0] & 0x1f, 5 | 7),
            VideoCodec::H265 => matches!((nal[0] >> 1) & 0x3f, 19..=21 | 32),
        }
    })
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::os::unix::io::RawFd;
    use std::ptr;

    use super::{resolve_validated_phys_addr, BowlChannel, ReadError, FRAME_HEIGHT, FRAME_WIDTH};
    use crate::config::{CameraConfig, VideoCodec};

    const MI_MOD_VENC: u32 = 2;
    const MI_MOD_SCL: u32 = 34;
    const MI_SYS_BIND_FRAME_BASE: u32 = 1;
    const PAGE_SIZE_MASK: u32 = 0x0fff;
    const MAX_FRAME_BYTES: usize = 1_048_576;
    const VENC_BUF_SIZE: u32 = 230_400;

    // Verified SigmaStar SSC373D ioctl commands.
    const CMD_GET_CHN_ATTR: u32 = 0xc058_6909;
    const CMD_CREATE_CHN: u32 = 0x4058_6900;
    const CMD_START_RECV_PIC: u32 = 0x4008_6904;
    const CMD_BIND_CHN_PORT2: u32 = 0x4038_6903;
    const CMD_GET_CHN_BUF_MAP: u32 = 0xc010_6936;
    const CMD_GET_STREAM_PACK: u32 = 0xc050_6939;
    const CMD_RELEASE_STREAM_PACK: u32 = 0x4010_693c;

    #[repr(C)]
    struct MiIoctlWrap {
        pad: u32,
        size: u32,
        p_arg: usize,
    }

    struct OwnedFd(RawFd);

    impl Drop for OwnedFd {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }

    fn open_dev(path: &str, flags: libc::c_int) -> Result<OwnedFd, String> {
        let cpath = CString::new(path).map_err(|e| format!("invalid path {path}: {e}"))?;
        let fd = unsafe { libc::open(cpath.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("open({path}) failed: {err}"));
        }
        Ok(OwnedFd(fd))
    }

    unsafe fn mi_ioctl_raw(fd: RawFd, cmd: u32, body_ptr: *mut u8, body_sz: usize) -> libc::c_int {
        let mut wrap = MiIoctlWrap {
            pad: 0,
            size: body_sz as u32,
            p_arg: body_ptr as usize,
        };
        libc::ioctl(fd, cmd as _, &mut wrap)
    }

    unsafe fn mi_ioctl<T>(fd: RawFd, cmd: u32, body: &mut T) -> Result<(), (libc::c_int, i32)> {
        let ret = mi_ioctl_raw(
            fd,
            cmd,
            (body as *mut T).cast::<u8>(),
            std::mem::size_of::<T>(),
        );
        if ret == 0 {
            Ok(())
        } else {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            Err((ret, errno))
        }
    }

    pub enum ReadOutcome {
        #[allow(dead_code)]
        Frame(Vec<u8>),
        Timeout,
    }

    /// Shared MI_VENC/MI_SYS device handle owning a single set of file
    /// descriptors so all ioctls execute sequentially on one OS thread.
    ///
    /// Drop order matters: `mem_fd` -> `venc_fd` -> `sys_fd`.
    pub struct VencDevice {
        mem_fd: OwnedFd,
        venc_fd: OwnedFd,
        sys_fd: OwnedFd,
    }

    /// Lightweight handle to a sidecar VENC channel opened on a `VencDevice`.
    #[derive(Debug)]
    pub struct VencChannel {
        channel: BowlChannel,
        venc_chn: u32,
        h_lo: u32,
        h_hi: u32,
    }

    impl VencChannel {
        #[allow(dead_code)]
        pub fn channel(&self) -> BowlChannel {
            self.channel
        }

        #[allow(dead_code)]
        pub fn venc_chn(&self) -> u32 {
            self.venc_chn
        }
    }

    impl VencDevice {
        pub fn open() -> Result<Self, String> {
            let sys_fd = open_dev("/dev/mi_sys", libc::O_RDWR)?;
            let venc_fd = open_dev("/dev/mi_venc", libc::O_RDWR)?;
            let mem_fd = open_dev("/dev/mem", libc::O_RDONLY | libc::O_SYNC)?;
            Ok(Self {
                mem_fd,
                venc_fd,
                sys_fd,
            })
        }

        pub fn open_channel(
            &self,
            channel: BowlChannel,
            cfg: &CameraConfig,
        ) -> Result<VencChannel, String> {
            let venc_chn = channel.venc_chn();
            let scl_chn = channel.scl_chn();

            // 1. Query VENC(0, 0) template attributes (88 bytes = 22 u32 words).
            let mut attr = [0u32; 22];
            unsafe {
                mi_ioctl(self.venc_fd.0, CMD_GET_CHN_ATTR, &mut attr).map_err(|(ret, errno)| {
                    format!("GetChnAttr(0,0) failed: ret={ret} errno={errno}")
                })?;
            }

            // 2. Configure sidecar channel attributes.
            let (codec_type, rc_mode) = match cfg.separate_codec {
                VideoCodec::H264 => (2u32, 2u32),  // H.264 VBR
                VideoCodec::H265 => (3u32, 10u32), // H.265 VBR
            };
            let fps = cfg.separate_fps.clamp(5, 30) as u32;
            let gop = cfg.separate_gop.clamp(5, 120) as u32;
            let bitrate_bps = cfg.separate_bitrate_kbps.clamp(256, 4096) * 1000;

            attr[1] = venc_chn;
            attr[2] = codec_type;
            attr[3] = FRAME_WIDTH;
            attr[4] = FRAME_HEIGHT;
            attr[5] = VENC_BUF_SIZE;
            attr[6] = 0;
            attr[7] = 1;
            attr[8] = FRAME_WIDTH;
            attr[9] = FRAME_HEIGHT;
            attr[12] = rc_mode;
            attr[13] = gop;
            attr[14] = 0;
            attr[15] = fps;
            attr[16] = 1;
            attr[17] = bitrate_bps;
            attr[18] = 48;
            attr[19] = 12;

            unsafe {
                mi_ioctl(self.venc_fd.0, CMD_CREATE_CHN, &mut attr).map_err(|(ret, errno)| {
                    format!("CreateChn(0,{venc_chn}) failed: ret={ret} errno={errno}")
                })?;
            }

            // 3. Start receiving pictures on the new VENC channel.
            let mut start_arg = [0u32, venc_chn];
            unsafe {
                mi_ioctl(self.venc_fd.0, CMD_START_RECV_PIC, &mut start_arg).map_err(
                    |(ret, errno)| {
                        format!("StartRecvPic(0,{venc_chn}) failed: ret={ret} errno={errno}")
                    },
                )?;
            }

            // 4. Bind SCL(0, scl_chn, 0) -> VENC(0, venc_chn, 0).
            let mut bind_arg = [0u32; 14];
            bind_arg[0] = MI_MOD_SCL;
            bind_arg[1] = 0;
            bind_arg[2] = scl_chn;
            bind_arg[3] = 0;
            bind_arg[4] = MI_MOD_VENC;
            bind_arg[5] = 0;
            bind_arg[6] = venc_chn;
            bind_arg[7] = 0;
            bind_arg[8] = fps;
            bind_arg[9] = fps;
            bind_arg[10] = MI_SYS_BIND_FRAME_BASE;

            unsafe {
                mi_ioctl(self.sys_fd.0, CMD_BIND_CHN_PORT2, &mut bind_arg).map_err(
                    |(ret, errno)| {
                        format!(
                            "BindChnPort2(SCL {scl_chn} -> VENC {venc_chn}) failed: ret={ret} errno={errno}"
                        )
                    },
                )?;
            }

            // 5. Retrieve buffer map handle (CRITICAL for safe release).
            let mut map_arg = [0u32, venc_chn, 0, 0];
            unsafe {
                mi_ioctl(self.venc_fd.0, CMD_GET_CHN_BUF_MAP, &mut map_arg).map_err(
                    |(ret, errno)| {
                        format!("GET_CHN_BUF_MAP(0,{venc_chn}) failed: ret={ret} errno={errno}")
                    },
                )?;
            }
            let h_lo = map_arg[2];
            let h_hi = map_arg[3];
            if h_lo == 0 && h_hi == 0 {
                return Err(format!(
                    "GET_CHN_BUF_MAP(0,{venc_chn}) returned null handle"
                ));
            }

            Ok(VencChannel {
                channel,
                venc_chn,
                h_lo,
                h_hi,
            })
        }

        pub fn read_frame(
            &self,
            chn: &VencChannel,
            timeout_ms: u32,
        ) -> Result<ReadOutcome, ReadError> {
            let mut pack = [0u32; 20];
            pack[0] = 0;
            pack[1] = chn.venc_chn;
            pack[2] = chn.h_lo;
            pack[3] = chn.h_hi;
            pack[15] = timeout_ms;

            let res = unsafe { mi_ioctl(self.venc_fd.0, CMD_GET_STREAM_PACK, &mut pack) };
            if let Err((ret, errno)) = res {
                // Treat timeout / SigmaStar E_MI_ERR_NOBUF (0xa009_201f) as non-fatal poll timeout.
                if errno == libc::EAGAIN
                    || errno == libc::ETIMEDOUT
                    || errno == libc::EINTR
                    || (ret as u32) == 0xa009_201f
                {
                    return Ok(ReadOutcome::Timeout);
                }
                return Err(ReadError::Transient(format!(
                    "GET_STREAM_PACK(0,{}) failed: ret={ret} errno={errno}",
                    chn.venc_chn
                )));
            }

            let miu_phy = pack[12];
            let len = pack[14] as usize;

            let copy_result = if len == 0 || len > MAX_FRAME_BYTES {
                Err(ReadError::Transient(format!(
                    "GET_STREAM_PACK(0,{}) returned invalid length {len}",
                    chn.venc_chn
                )))
            } else if let Some(phys) = resolve_validated_phys_addr(miu_phy, len) {
                let offset = (phys & PAGE_SIZE_MASK) as usize;
                let base = (phys & !PAGE_SIZE_MASK) as libc::off_t;
                let mlen = offset + len;

                let ptr = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        mlen,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        self.mem_fd.0,
                        base,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    let err = std::io::Error::last_os_error();
                    Err(ReadError::Transient(format!(
                        "mmap(phys=0x{phys:08x}, len={mlen}) failed: {err}"
                    )))
                } else {
                    let mut data = Vec::new();
                    let alloc_res = data.try_reserve_exact(len);
                    let res = match alloc_res {
                        Ok(()) => {
                            unsafe {
                                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), mlen);
                                data.extend_from_slice(&slice[offset..offset + len]);
                            }
                            Ok(data)
                        }
                        Err(e) => Err(ReadError::Transient(format!(
                            "frame allocation failed (len={len}): {e}"
                        ))),
                    };
                    unsafe {
                        libc::munmap(ptr, mlen);
                    }
                    res
                }
            } else {
                tracing::warn!(
                    venc_chn = chn.venc_chn,
                    miu_phy = format_args!("0x{miu_phy:08x}"),
                    len,
                    "rejecting out-of-bounds MI_VENC physical address"
                );
                Err(ReadError::Transient(format!(
                    "GET_STREAM_PACK(0,{}) returned out-of-bounds phys=0x{miu_phy:08x} len={len}",
                    chn.venc_chn
                )))
            };

            // CRITICAL: Always release using hBufHandle (h_lo, h_hi), NEVER phyAddr.
            // Passing phyAddr instead of hBufHandle causes an uninterruptible kernel D-state hang.
            let mut rel_arg = [0u32, chn.venc_chn, chn.h_lo, chn.h_hi];
            if let Err((ret, errno)) =
                unsafe { mi_ioctl(self.venc_fd.0, CMD_RELEASE_STREAM_PACK, &mut rel_arg) }
            {
                return Err(ReadError::Fatal(format!(
                    "RELEASE_STREAM_PACK(0,{}) failed: ret={ret} errno={errno}",
                    chn.venc_chn
                )));
            }

            copy_result.map(ReadOutcome::Frame)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::{BowlChannel, ReadError};
    use crate::config::CameraConfig;

    pub enum ReadOutcome {
        #[allow(dead_code)]
        Frame(Vec<u8>),
        Timeout,
    }

    pub struct VencDevice;

    #[derive(Debug)]
    #[allow(dead_code)]
    pub struct VencChannel {
        channel: BowlChannel,
        venc_chn: u32,
    }

    impl VencChannel {
        #[allow(dead_code)]
        pub fn channel(&self) -> BowlChannel {
            self.channel
        }

        #[allow(dead_code)]
        pub fn venc_chn(&self) -> u32 {
            self.venc_chn
        }
    }

    impl VencDevice {
        pub fn open() -> Result<Self, String> {
            Err(
                "MI_VENC hardware encoder is only supported on Linux (SigmaStar SSC373D)"
                    .to_string(),
            )
        }

        pub fn open_channel(
            &self,
            _channel: BowlChannel,
            _cfg: &CameraConfig,
        ) -> Result<VencChannel, String> {
            Err(
                "MI_VENC hardware encoder is only supported on Linux (SigmaStar SSC373D)"
                    .to_string(),
            )
        }

        pub fn read_frame(
            &self,
            _chn: &VencChannel,
            _timeout_ms: u32,
        ) -> Result<ReadOutcome, ReadError> {
            Ok(ReadOutcome::Timeout)
        }
    }
}

pub use platform::{ReadOutcome, VencChannel, VencDevice};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annexb_handles_3_and_4_byte_start_codes() {
        let stream: Vec<u8> = vec![
            0xaa, 0xbb, // leading garbage before first start code
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1f, // SPS (4-byte sc)
            0x00, 0x00, 0x01, 0x68, 0xce, 0x38, 0x80, // PPS (3-byte sc)
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x01, // IDR (4-byte sc)
        ];
        let nals = split_annexb_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0xe0, 0x1f]);
        assert_eq!(nals[1], &[0x68, 0xce, 0x38, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x01]);

        let (sps, pps) = extract_h264_params(&nals);
        assert_eq!(sps.as_deref(), Some(&[0x67, 0x42, 0xe0, 0x1f][..]));
        assert_eq!(pps.as_deref(), Some(&[0x68, 0xce, 0x38, 0x80][..]));
        assert!(is_keyframe(&nals, VideoCodec::H264));
    }

    #[test]
    fn split_annexb_extracts_h265_params_and_keyframes() {
        let stream: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, // VPS (type 32)
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, // SPS (type 33)
            0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0xf2, // PPS (type 34)
            0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaf, // IDR_W_RADL (type 19)
        ];
        let nals = split_annexb_nals(&stream);
        assert_eq!(nals.len(), 4);
        let h265 = extract_h265_params(&nals);
        assert_eq!(h265.vps.as_deref(), Some(&[0x40, 0x01, 0x0c, 0x01][..]));
        assert_eq!(h265.sps.as_deref(), Some(&[0x42, 0x01, 0x01, 0x01][..]));
        assert_eq!(h265.pps.as_deref(), Some(&[0x44, 0x01, 0xc0, 0xf2][..]));
        assert!(is_keyframe(&nals, VideoCodec::H265));

        let non_key: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xd0]; // TRAIL_R (type 1)
        let nk_nals = split_annexb_nals(&non_key);
        assert!(!is_keyframe(&nk_nals, VideoCodec::H265));
    }

    #[test]
    fn split_annexb_empty_and_no_start_code() {
        assert!(split_annexb_nals(&[]).is_empty());
        assert!(split_annexb_nals(&[1, 2, 3, 4, 5]).is_empty());
        assert!(split_annexb_nals(&[0, 0, 0, 1]).is_empty());
    }

    #[test]
    fn phys_addr_bounds_validation() {
        // Valid relative and absolute addresses inside 128 MB DDR window.
        assert_eq!(
            resolve_validated_phys_addr(0x0010_0000, 1024),
            Some(0x2010_0000)
        );
        assert_eq!(
            resolve_validated_phys_addr(0x27ff_fc00, 1024),
            Some(0x27ff_fc00)
        );
        // Zero length rejected.
        assert_eq!(resolve_validated_phys_addr(0x2010_0000, 0), None);
        // Past 128 MB end rejected.
        assert_eq!(resolve_validated_phys_addr(0x27ff_fc01, 1024), None);
        assert_eq!(resolve_validated_phys_addr(0x2800_0000, 16), None);
        assert_eq!(resolve_validated_phys_addr(0x0800_0000, 16), None);
        // Overflow rejected.
        assert_eq!(resolve_validated_phys_addr(u32::MAX, 16), None);
    }
}
