use std::fs::File;
use std::io::Read;
use std::path::Path;

#[allow(dead_code)] // Reserved for subsequent update tasks (staging/apply).
pub const MAX_DAEMON_BYTES: usize = 2_621_440; // 2.5 MiB
#[allow(dead_code)] // Reserved for subsequent update tasks (mtd4 validation/apply).
pub const MTD4_MAX_BYTES: usize = 12_124_160; // 0xB90000
#[allow(dead_code)] // Reserved for subsequent update tasks (mtd4 validation/apply).
pub const MTD4_MIN_BYTES: usize = 1_048_576; // 1 MiB

// ELF constants
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3; // static-pie allowed only with zero PT_INTERP
const EM_ARM: u16 = 40;
const PT_INTERP: u32 = 3;

// SquashFS v4.0 constants matching PF11 mtd4 (CUSFM)
#[allow(dead_code)] // Used by verify_squashfs_v4_xz_header (reserved for later update tasks).
const SQUASHFS_MAGIC: u32 = 0x7371_7368; // "hsqs" LE
#[allow(dead_code)]
const SQUASHFS_BLOCK_SIZE: u32 = 65_536;
#[allow(dead_code)]
const SQUASHFS_COMP_XZ: u16 = 4;
#[allow(dead_code)]
const SQUASHFS_MAJOR: u16 = 4;
#[allow(dead_code)]
const SQUASHFS_MINOR: u16 = 0;
#[allow(dead_code)]
const SQUASHFS_FLAGS_DUPLICATE_EXPORT: u16 = 0x00c0;

// FIPS 180-4 initial hash values
const H0: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

// FIPS 180-4 round constants
const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            *slot = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[allow(dead_code)] // Convenience API reserved for subsequent update tasks and tests.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn normalize_sha256_hex(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid SHA-256 hex digest (expected 64 hex chars, got {})",
            trimmed.len()
        ));
    }
    Ok(trimmed)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|e| format!("open {} for sha256: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {} for sha256: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let expected = normalize_sha256_hex(expected_hex)?;
    let actual = sha256_file(path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for {}: expected {expected}, got {actual}",
            path.display()
        ));
    }
    Ok(())
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, String> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| "header offset overflow".to_string())?;
    let slice = bytes
        .get(off..end)
        .ok_or_else(|| "truncated header".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, String> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| "header offset overflow".to_string())?;
    let slice = bytes
        .get(off..end)
        .ok_or_else(|| "truncated header".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub fn verify_static_arm32_elf_bytes(data: &[u8]) -> Result<(), String> {
    if data.len() < 52 {
        return Err(format!("file too small to be ELF32 ({} bytes)", data.len()));
    }
    if data[0..4] != ELF_MAGIC {
        return Err("missing ELF magic header".to_string());
    }
    if data[4] != ELFCLASS32 {
        return Err(format!("expected ELFCLASS32 (1), got {}", data[4]));
    }
    if data[5] != ELFDATA2LSB {
        return Err(format!(
            "expected little-endian ELFDATA2LSB (1), got {}",
            data[5]
        ));
    }
    let e_type = read_u16_le(data, 16)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(format!(
            "expected ET_EXEC (2) or static ET_DYN (3), got {e_type}"
        ));
    }
    let e_machine = read_u16_le(data, 18)?;
    if e_machine != EM_ARM {
        return Err(format!("expected EM_ARM (40), got {e_machine}"));
    }
    let e_phoff = read_u32_le(data, 28)? as usize;
    let e_phentsize = read_u16_le(data, 42)? as usize;
    let e_phnum = read_u16_le(data, 44)? as usize;
    if e_phentsize < 32 {
        return Err(format!("invalid ELF32 e_phentsize ({e_phentsize})"));
    }
    for i in 0..e_phnum {
        let off = e_phoff
            .checked_add(i * e_phentsize)
            .ok_or_else(|| "ELF program header offset overflow".to_string())?;
        let p_type =
            read_u32_le(data, off).map_err(|_| "truncated ELF program header table".to_string())?;
        if p_type == PT_INTERP {
            return Err("ELF is dynamically linked (contains PT_INTERP)".to_string());
        }
    }
    Ok(())
}

pub fn verify_static_arm32_elf_file(path: &Path) -> Result<(), String> {
    let mut f =
        File::open(path).map_err(|e| format!("open {} for ELF check: {e}", path.display()))?;
    let mut buf = vec![0u8; 4096];
    let n = f
        .read(&mut buf)
        .map_err(|e| format!("read {} for ELF check: {e}", path.display()))?;
    buf.truncate(n);
    verify_static_arm32_elf_bytes(&buf)
}

#[allow(dead_code)] // Reserved for subsequent update tasks (mtd4 SquashFS validation).
pub fn verify_squashfs_v4_xz_header(header: &[u8], file_size: u64) -> Result<(), String> {
    if !(MTD4_MIN_BYTES as u64..=MTD4_MAX_BYTES as u64).contains(&file_size) {
        return Err(format!(
            "mtd4 size out of range ({file_size} bytes; expected {MTD4_MIN_BYTES}..={MTD4_MAX_BYTES})"
        ));
    }
    if header.len() < 96 {
        return Err(format!(
            "truncated SquashFS superblock ({} bytes; need >= 96)",
            header.len()
        ));
    }
    let magic = read_u32_le(header, 0)?;
    if magic != SQUASHFS_MAGIC {
        return Err(format!(
            "invalid SquashFS magic 0x{magic:08x} (expected hsqs)"
        ));
    }
    let block_size = read_u32_le(header, 12)?;
    if block_size != SQUASHFS_BLOCK_SIZE {
        return Err(format!(
            "invalid SquashFS block size {block_size} (expected {SQUASHFS_BLOCK_SIZE})"
        ));
    }
    let compression = read_u16_le(header, 20)?;
    if compression != SQUASHFS_COMP_XZ {
        return Err(format!(
            "invalid SquashFS compression {compression} (expected xz=4)"
        ));
    }
    let flags = read_u16_le(header, 24)?;
    if flags & SQUASHFS_FLAGS_DUPLICATE_EXPORT != SQUASHFS_FLAGS_DUPLICATE_EXPORT {
        return Err(format!(
            "missing required SquashFS flags 0x{SQUASHFS_FLAGS_DUPLICATE_EXPORT:04x} (got 0x{flags:04x})"
        ));
    }
    let major = read_u16_le(header, 28)?;
    let minor = read_u16_le(header, 30)?;
    if major != SQUASHFS_MAJOR || minor != SQUASHFS_MINOR {
        return Err(format!(
            "invalid SquashFS version {major}.{minor} (expected 4.0)"
        ));
    }
    Ok(())
}

#[allow(dead_code)] // Reserved for subsequent update tasks (mtd4 SquashFS validation).
pub fn verify_squashfs_v4_xz_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("stat {} for SquashFS check: {e}", path.display()))?;
    let mut f =
        File::open(path).map_err(|e| format!("open {} for SquashFS check: {e}", path.display()))?;
    let mut hdr = [0u8; 96];
    let n = f
        .read(&mut hdr)
        .map_err(|e| format!("read {} for SquashFS check: {e}", path.display()))?;
    verify_squashfs_v4_xz_header(&hdr[..n], meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_elf32(class: u8, data: u8, etype: u16, machine: u16, with_interp: bool) -> Vec<u8> {
        let mut buf = vec![0u8; 52 + 32];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = class;
        buf[5] = data;
        buf[16..18].copy_from_slice(&etype.to_le_bytes());
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
        buf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        buf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let p_type: u32 = if with_interp { PT_INTERP } else { 1 }; // PT_LOAD
        buf[52..56].copy_from_slice(&p_type.to_le_bytes());
        buf
    }

    fn make_squashfs_hdr(
        magic: u32,
        block_size: u32,
        comp: u16,
        flags: u16,
        maj: u16,
        min: u16,
    ) -> [u8; 96] {
        let mut h = [0u8; 96];
        h[0..4].copy_from_slice(&magic.to_le_bytes());
        h[12..16].copy_from_slice(&block_size.to_le_bytes());
        h[20..22].copy_from_slice(&comp.to_le_bytes());
        h[24..26].copy_from_slice(&flags.to_le_bytes());
        h[28..30].copy_from_slice(&maj.to_le_bytes());
        h[30..32].copy_from_slice(&min.to_le_bytes());
        h
    }

    #[test]
    fn sha256_nist_vectors_and_streaming() {
        assert_eq!(
            to_hex(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let mut h = Sha256::new();
        for chunk in msg.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(
            to_hex(&h.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn elf_validator_accepts_static_arm32_and_rejects_bad() {
        assert!(verify_static_arm32_elf_bytes(&make_elf32(
            ELFCLASS32,
            ELFDATA2LSB,
            ET_EXEC,
            EM_ARM,
            false
        ))
        .is_ok());
        assert!(
            verify_static_arm32_elf_bytes(&make_elf32(2, ELFDATA2LSB, ET_EXEC, EM_ARM, false))
                .is_err()
        );
        assert!(
            verify_static_arm32_elf_bytes(&make_elf32(ELFCLASS32, 2, ET_EXEC, EM_ARM, false))
                .is_err()
        );
        assert!(verify_static_arm32_elf_bytes(&make_elf32(
            ELFCLASS32,
            ELFDATA2LSB,
            ET_EXEC,
            62,
            false
        ))
        .is_err());
        assert!(verify_static_arm32_elf_bytes(&make_elf32(
            ELFCLASS32,
            ELFDATA2LSB,
            ET_EXEC,
            EM_ARM,
            true
        ))
        .is_err());
        assert!(verify_static_arm32_elf_bytes(b"not an elf").is_err());
    }

    #[test]
    fn squashfs_validator_checks_all_fields() {
        let valid = make_squashfs_hdr(
            SQUASHFS_MAGIC,
            SQUASHFS_BLOCK_SIZE,
            SQUASHFS_COMP_XZ,
            SQUASHFS_FLAGS_DUPLICATE_EXPORT,
            4,
            0,
        );
        assert!(verify_squashfs_v4_xz_header(&valid, 7_000_000).is_ok());
        assert!(verify_squashfs_v4_xz_header(&valid, MTD4_MAX_BYTES as u64 + 1).is_err());
        assert!(verify_squashfs_v4_xz_header(&valid, 512).is_err());
        let bad_magic = make_squashfs_hdr(
            0xdead_beef,
            SQUASHFS_BLOCK_SIZE,
            SQUASHFS_COMP_XZ,
            SQUASHFS_FLAGS_DUPLICATE_EXPORT,
            4,
            0,
        );
        assert!(verify_squashfs_v4_xz_header(&bad_magic, 7_000_000).is_err());
        let bad_comp = make_squashfs_hdr(
            SQUASHFS_MAGIC,
            SQUASHFS_BLOCK_SIZE,
            1,
            SQUASHFS_FLAGS_DUPLICATE_EXPORT,
            4,
            0,
        );
        assert!(verify_squashfs_v4_xz_header(&bad_comp, 7_000_000).is_err());
        let bad_bs = make_squashfs_hdr(
            SQUASHFS_MAGIC,
            131_072,
            SQUASHFS_COMP_XZ,
            SQUASHFS_FLAGS_DUPLICATE_EXPORT,
            4,
            0,
        );
        assert!(verify_squashfs_v4_xz_header(&bad_bs, 7_000_000).is_err());
    }
}
