# Safe Software Update Flow Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a manual-only, two-tier safe software update flow (Tier 1: microSD-only binary updates with persistent quarantine and immutable built-in flash fallback; Tier 2: gated on-device `mtd4` promotion with manual `mtd4.bin` upload fallback, verified full-flash SD backups, and `mf_repair/repair.sh` recovery) to `libre-nibbles`.

**Architecture:** Implement a bounded, unit-testable `src/update/` module (`verify`, `mod`, `sd`, `backup`, `promote`) with zero new crypto/HTTP/TLS crate dependencies (pure-Rust FIPS 180-4 SHA-256 + browser-mediated GitHub Releases check + LAN upload). Harden `deploy/wifi_watchdog.sh` and `deploy/flash-mtd4.sh` using the daemon's new `--verify-sha256` / `--verify-elf` subcommands so BusyBox gaps (`sha256sum`, `curl`, `wget`, `nohup`, `setsid`) never weaken verification. Expose 11 REST routes in `src/web/api.rs` and a compact **Updates** panel inside the Settings tab of `ui/index.html`.

**Tech Stack:** Rust 2021 (`tokio`, `axum 0.8`, `serde`, `serde_json`, `libc`, `bytes`), vanilla HTML/CSS/JS (embedded gzipped), BusyBox `sh`, GitHub Actions.

## Global Constraints

- **Production Safety Gate**: Both `192.168.100.92` (formerly bench) and `192.168.100.192` are **production** feeders. **NEVER** SSH into, HTTP-hit, upload to, or run commands on either feeder without explicit user consent. Automated tests run strictly on host.
- **No automatic updates**: Nothing is checked, downloaded, staged, or applied without an explicit user action.
- **WAN-blocked feeders**: The daemon makes zero outbound internet calls and adds zero TLS/HTTP client crates (`rustls` forbidden).
- **Binary size budget**: Static ARMv7 musl ELF `<= 2,621,440 B` (2.5 MiB), verified via `./cross/build-armv7.sh`.
- **UI size budget**: Gzipped `ui/index.html` `< 25 KB` (`25,600 B`), enforced by `src/web/mod.rs` test.
- **Root-preservation invariant**: `mtd0` (`BOOT`), `mtd1` (`ENV`), `mtd2` (`KERNEL`), `mtd3` (`ROOTFS` with `/etc/init.d/rcS` hook), and `/ext/etc/*` (`dropbear`, host key, `authorized_keys`, `boot.sh`, `wifi_watchdog.sh`, `config.toml`, `state.json`) are strictly read-only to the updater.
- **Tiny `/ext` (`mtd5`, 640 KB JFFS2)**: Never stage binaries or flash images on `/ext`. Store only `update_state.json` (< 2 KB) and `sd_quarantine.txt` (64 B/line).
- **Authenticity**: SHA-256 checksums only (no Ed25519 / asymmetric signing key management).
- **BusyBox compatibility**: Shell scripts must not rely on `sha256sum`, `curl`, `wget`, `nohup`, `setsid`, `tr`, `tee`, `nc`, or full `comm` names (`wifi_watchdog.sh` truncates to 15 chars).
- **Existing release artifact names**: Preserve `libre-nibbles-armv7-musl`, `libre-nibbles-armv7-musl.xz`, and `SHA256SUMS` in `.github/workflows/release.yml`; add `unsquashfs-armv7-musl` and `mksquashfs-armv7-musl`.
- **Spec**: `docs/superpowers/specs/2026-12-29-safe-update-flow-design.md`.

## File Structure

| File | Responsibility |
| :--- | :--- |
| `src/update/verify.rs` | Create — Pure-Rust streaming SHA-256, hex helpers, static ARM32 ELF validator, SquashFS v4.0 header validator |
| `src/update/mod.rs` | Create — `UpdatePaths`, `UpdateState`, `sd_quarantine.txt`, `RootIntegrityReport`, `check_root_integrity`, `UpdateJob`, `UpdateManager` (with mutex lock) |
| `src/update/sd.rs` | Create — `SdHealth`, `SdStatus`, non-blocking microSD health probe, safe mount helper, staging/prev/backup path helpers |
| `src/update/backup.rs` | Create — `mtd0..mtd5` dump + minimal uncompressed POSIX ustar writer for `/ext/etc`, `manifest.json`, `SHA256SUMS`, read-back verification, `mf_repair/repair.sh.disabled` generator, pruning, streaming `.tar` download |
| `src/update/promote.rs` | Create — Tier 1 `stage`/`apply`/`rollback`, Tier 2 preflight gate evaluator, `unsquashfs`/`mksquashfs` tool staging, on-device `mtd4` repack + verification, manual `mtd4.bin` upload, RAM staging, `repair.sh` arming/disarming, detached `flash-mtd4.sh` launcher, post-flash boot verification |
| `src/main.rs` | Modify — Add `mod update;`, CLI `--verify-sha256` and `--verify-elf`, create `UpdateManager`, run post-flash verification task on startup |
| `src/state.rs` | Modify — Add `StateEvent::UpdateProgress(String)` variant (or serialize into SSE) |
| `src/sysinfo.rs` | Modify — Add `SD_ERROR_PATH` (`/tmp/libre-nibbles.sd_error`) and `read_sd_error()` helper |
| `deploy/wifi_watchdog.sh` | Modify — Persistent `sd_quarantine.txt`, RAM-copy SHA-256 verify via flash binary, `.nibbles-update/pending` handling, `/tmp/libre-nibbles.restart` fast handoff, `/tmp/libre-nibbles.sd_error` logging |
| `deploy/flash-mtd4.sh` | Modify — Strict `/dev/mtd4` size check, optional SHA-256 check via flash binary, `last_flash.json` status, disarm `repair.sh` on abort before `flashcp` |
| `src/web/mod.rs` | Modify — Register 11 `/api/v1/update/*` routes and update `build_router` signature (passing `UpdateManager`) + unit tests |
| `src/web/api.rs` | Modify — Implement 11 `/api/v1/update/*` handlers + SSE `update_progress` forwarding + `AppContext.update` |
| `ui/index.html` | Modify — Add compact **Updates** panel inside Settings & Diagnostics tab (status strip, backup/download, browser GitHub check, manual upload, rollback, gated Tier 2 promote + manual `mtd4.bin` fallback) |
| `.github/workflows/release.yml` | Modify — Cross-compile and publish static ARMv7 musl `unsquashfs-armv7-musl` and `mksquashfs-armv7-musl` alongside existing artifacts in `SHA256SUMS` |
| `docs/hardware-test-matrix.md` | Modify — Add `UPD-01`..`UPD-09` test procedures (marked gated on explicit consent for production units) |

---

### Task 1: Pure-Rust SHA-256, ELF & SquashFS Validators + CLI Subcommands

**Files:**
- Create: `src/update/verify.rs`
- Modify: `src/main.rs`
- Test: inline `#[cfg(test)]` in `src/update/verify.rs`

**Interfaces:**
- Produces:
  - `pub const MAX_DAEMON_BYTES: usize = 2_621_440;`
  - `pub const MTD4_MAX_BYTES: usize = 12_124_160;`
  - `pub const MTD4_MIN_BYTES: usize = 1_048_576;`
  - `pub struct Sha256` with `new() -> Self`, `update(&mut self, data: &[u8])`, `finalize(self) -> [u8; 32]`
  - `pub fn sha256_bytes(data: &[u8]) -> [u8; 32]`
  - `pub fn sha256_file(path: &std::path::Path) -> Result<String, String>`
  - `pub fn verify_file_sha256(path: &std::path::Path, expected_hex: &str) -> Result<(), String>`
  - `pub fn normalize_sha256_hex(raw: &str) -> Result<String, String>`
  - `pub fn to_hex(bytes: &[u8]) -> String`
  - `pub fn verify_static_arm32_elf_bytes(header: &[u8]) -> Result<(), String>`
  - `pub fn verify_static_arm32_elf_file(path: &std::path::Path) -> Result<(), String>`
  - `pub fn verify_squashfs_v4_xz_header(header: &[u8], file_size: u64) -> Result<(), String>`
  - `pub fn verify_squashfs_v4_xz_file(path: &std::path::Path) -> Result<(), String>`
  - CLI: `libre-nibbles --verify-sha256 <path> <hex>` and `libre-nibbles --verify-elf <path>`

- [ ] **Step 1: Create `src/update/verify.rs` with full FIPS 180-4 SHA-256, ELF, SquashFS validators, and unit tests**

```rust
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const MAX_DAEMON_BYTES: usize = 2_621_440; // 2.5 MiB
pub const MTD4_MAX_BYTES: usize = 12_124_160; // 0xB90000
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
const SQUASHFS_MAGIC: u32 = 0x7371_7368; // "hsqs" LE
const SQUASHFS_BLOCK_SIZE: u32 = 65_536;
const SQUASHFS_COMP_XZ: u16 = 4;
const SQUASHFS_MAJOR: u16 = 4;
const SQUASHFS_MINOR: u16 = 0;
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
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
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
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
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
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| "truncated header".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice = bytes
        .get(off..off + 4)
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
        let p_type = read_u32_le(data, off)
            .map_err(|_| "truncated ELF program header table".to_string())?;
        if p_type == PT_INTERP {
            return Err("ELF is dynamically linked (contains PT_INTERP)".to_string());
        }
    }
    Ok(())
}

pub fn verify_static_arm32_elf_file(path: &Path) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("open {} for ELF check: {e}", path.display()))?;
    let mut buf = vec![0u8; 4096];
    let n = f
        .read(&mut buf)
        .map_err(|e| format!("read {} for ELF check: {e}", path.display()))?;
    buf.truncate(n);
    verify_static_arm32_elf_bytes(&buf)
}

pub fn verify_squashfs_v4_xz_header(header: &[u8], file_size: u64) -> Result<(), String> {
    if file_size < MTD4_MIN_BYTES as u64 || file_size > MTD4_MAX_BYTES as u64 {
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
        return Err(format!("invalid SquashFS magic 0x{magic:08x} (expected hsqs)"));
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

    fn make_squashfs_hdr(magic: u32, block_size: u32, comp: u16, flags: u16, maj: u16, min: u16) -> [u8; 96] {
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
        assert!(verify_static_arm32_elf_bytes(&make_elf32(ELFCLASS32, ELFDATA2LSB, ET_EXEC, EM_ARM, false)).is_ok());
        assert!(verify_static_arm32_elf_bytes(&make_elf32(2, ELFDATA2LSB, ET_EXEC, EM_ARM, false)).is_err());
        assert!(verify_static_arm32_elf_bytes(&make_elf32(ELFCLASS32, 2, ET_EXEC, EM_ARM, false)).is_err());
        assert!(verify_static_arm32_elf_bytes(&make_elf32(ELFCLASS32, ELFDATA2LSB, ET_EXEC, 62, false)).is_err());
        assert!(verify_static_arm32_elf_bytes(&make_elf32(ELFCLASS32, ELFDATA2LSB, ET_EXEC, EM_ARM, true)).is_err());
        assert!(verify_static_arm32_elf_bytes(b"not an elf").is_err());
    }

    #[test]
    fn squashfs_validator_checks_all_fields() {
        let valid = make_squashfs_hdr(SQUASHFS_MAGIC, SQUASHFS_BLOCK_SIZE, SQUASHFS_COMP_XZ, SQUASHFS_FLAGS_DUPLICATE_EXPORT, 4, 0);
        assert!(verify_squashfs_v4_xz_header(&valid, 7_000_000).is_ok());
        assert!(verify_squashfs_v4_xz_header(&valid, MTD4_MAX_BYTES as u64 + 1).is_err());
        assert!(verify_squashfs_v4_xz_header(&valid, 512).is_err());
        let bad_magic = make_squashfs_hdr(0xdead_beef, SQUASHFS_BLOCK_SIZE, SQUASHFS_COMP_XZ, SQUASHFS_FLAGS_DUPLICATE_EXPORT, 4, 0);
        assert!(verify_squashfs_v4_xz_header(&bad_magic, 7_000_000).is_err());
        let bad_comp = make_squashfs_hdr(SQUASHFS_MAGIC, SQUASHFS_BLOCK_SIZE, 1, SQUASHFS_FLAGS_DUPLICATE_EXPORT, 4, 0);
        assert!(verify_squashfs_v4_xz_header(&bad_comp, 7_000_000).is_err());
        let bad_bs = make_squashfs_hdr(SQUASHFS_MAGIC, 131_072, SQUASHFS_COMP_XZ, SQUASHFS_FLAGS_DUPLICATE_EXPORT, 4, 0);
        assert!(verify_squashfs_v4_xz_header(&bad_bs, 7_000_000).is_err());
    }
}
```

- [ ] **Step 2: Run unit tests**

Run: `cargo test update::verify` (after adding `mod update;` and an empty `src/update/mod.rs` placeholder temporarily, OR add both `src/update/mod.rs` in Task 2).
Actually, add `pub mod verify;` in `src/update/mod.rs` right away so Task 1 compiles and passes independently.

- [ ] **Step 3: Wire `--verify-sha256` and `--verify-elf` in `src/main.rs`**

Add to `CliArgs`, `parse_args()`, and `main()` in `src/main.rs`:
```rust
    verify_sha256: Option<(PathBuf, String)>,
    verify_elf: Option<PathBuf>,
```
In `parse_args()`:
```rust
            "--verify-sha256" => {
                let path = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-sha256 requires <path> <expected_hex>");
                    std::process::exit(2);
                });
                let expected = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-sha256 requires <path> <expected_hex>");
                    std::process::exit(2);
                });
                verify_sha256 = Some((PathBuf::from(path), expected));
            }
            "--verify-elf" => {
                let path = args.next().unwrap_or_else(|| {
                    eprintln!("error: --verify-elf requires <path>");
                    std::process::exit(2);
                });
                verify_elf = Some(PathBuf::from(path));
            }
```
In `main()` right after `if cli.health_check`:
```rust
    if let Some((path, expected)) = cli.verify_sha256 {
        match crate::update::verify::verify_file_sha256(&path, &expected) {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("verify-sha256 failed: {msg}");
                std::process::exit(1);
            }
        }
    }
    if let Some(path) = cli.verify_elf {
        match crate::update::verify::verify_static_arm32_elf_file(&path) {
            Ok(()) => std::process::exit(0),
            Err(msg) => {
                eprintln!("verify-elf failed: {msg}");
                std::process::exit(1);
            }
        }
    }
```

- [ ] **Step 4: Run tests & commit**

Run: `cargo test update::verify && cargo clippy --all-targets -- -D warnings`
Expected: PASS.
```bash
git add src/update/mod.rs src/update/verify.rs src/main.rs
git commit -m "feat(update): add pure-Rust SHA-256, ELF, and SquashFS validators"
```

---

### Task 2: Update State, Persistent Quarantine, Root Integrity & Lock Manager

**Files:**
- Modify: `src/update/mod.rs`
- Modify: `src/state.rs` (add `StateEvent::UpdateProgress(String)`)
- Modify: `src/sysinfo.rs` (add `SD_ERROR_PATH` and `read_sd_error()`)

**Interfaces:**
- Produces:
  - `pub struct UpdatePaths` (with `default_device()`, paths for `ext_dir`, `update_state`, `quarantine_file`, `last_flash_log`, `sd_root`, `sd_active_bin`, `sd_active_sha`, `sd_update_dir`, `sd_staging`, `sd_prev_dir`, `sd_tools_dir`, `sd_pending`, `sd_last_flash_json`, `sd_backups_dir`, `sd_repair_dir`, `flash_bin`, `rcs_path`, `dropbear`, `host_key`, `authorized_keys`, `boot_sh`, `watchdog_sh`, `config_toml`, `state_json`, `proc_mounts`, `proc_mtd`, `mmc_devs`)
  - `pub struct BackupSummary { pub id: String, pub created_at_unix: u64, pub dir: String, pub mtd4_sha256: String, pub total_bytes: u64, pub verified: bool }`
  - `pub struct StagedBinaryInfo { pub sha256: String, pub version: Option<String>, pub size_bytes: u64, pub staged_at_unix: u64 }`
  - `pub struct FlashStatus { pub state: String, pub target_version: Option<String>, pub target_sha256: Option<String>, pub updated_at_unix: u64, pub detail: Option<String> }`
  - `pub struct UpdateState` (`load(path)`, `save_atomic(path)`)
  - `pub fn read_quarantine(path: &Path) -> Vec<String>`
  - `pub fn append_quarantine(path: &Path, hash: &str) -> Result<(), String>`
  - `pub fn clear_quarantine(path: &Path, target: Option<&str>) -> Result<usize, String>`
  - `pub struct RootIntegrityCheck { pub name: &'static str, pub ok: bool, pub detail: String }`
  - `pub struct RootIntegrityReport { pub ok: bool, pub checks: Vec<RootIntegrityCheck> }`
  - `pub fn check_root_integrity(paths: &UpdatePaths) -> RootIntegrityReport`
  - `pub struct UpdateManager` (`new(paths: UpdatePaths, shared: SharedState)`, `try_lock()`, `set_job(...)`, `status(&self)`)

- [ ] **Step 1: Add `SD_ERROR_PATH` + `read_sd_error()` to `src/sysinfo.rs`**

```rust
pub const SD_ERROR_PATH: &str = "/tmp/libre-nibbles.sd_error";

pub fn read_sd_error() -> Option<String> {
    fs::read_to_string(SD_ERROR_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
```

- [ ] **Step 2: Add `UpdateProgress(String)` to `StateEvent` in `src/state.rs`**

Find `pub enum StateEvent` and add variant:
```rust
    UpdateProgress(String),
```

- [ ] **Step 3: Implement `src/update/mod.rs` with `UpdatePaths`, `UpdateState`, quarantine helpers, `check_root_integrity`, `UpdateManager`, and unit tests**

Include complete unit tests covering:
- `UpdateState::load` returns default on missing or corrupt JSON.
- `UpdateState::save_atomic` round-trips cleanly.
- `append_quarantine` deduplicates lowercase 64-char SHA-256 hashes; `clear_quarantine(Some(hash))` removes only that hash; `clear_quarantine(None)` clears all.
- `check_root_integrity` passes against a valid temp fixture and flags missing `rcS` hook, missing `dropbear`, bad `0644` key perms, missing `config.toml`/`state.json`.
- `UpdateManager` concurrency lock allows one guard at a time.

- [ ] **Step 4: Run tests & commit**

Run: `cargo test update:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.
```bash
git add src/update/mod.rs src/state.rs src/sysinfo.rs
git commit -m "feat(update): add update state, persistent quarantine, and root integrity checks"
```

---

### Task 3: Non-Blocking microSD Health Classifier & Safe Mount Helper

**Files:**
- Create: `src/update/sd.rs`
- Modify: `src/update/mod.rs` (add `pub mod sd;`)

**Interfaces:**
- Consumes: `UpdatePaths` from `src/update/mod.rs`
- Produces:
  - `pub const TIER1_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;`
  - `pub const TIER2_MIN_FREE_BYTES: u64 = 128 * 1024 * 1024;`
  - `pub enum SdHealth { Missing, Unmounted, ReadOnly, CorruptedOrIoError, InsufficientSpace, Healthy }`
  - `pub struct SdStatus { pub health: SdHealth, pub block_device: Option<String>, pub mount_point: String, pub free_bytes: Option<u64>, pub total_bytes: Option<u64>, pub message: String }`
  - `pub fn parse_mount_entry(proc_mounts: &str, mount_point: &str) -> Option<(String, bool)>` (returns `(device, is_readonly)`)
  - `pub fn classify_sd(paths: &UpdatePaths, min_free_bytes: u64) -> SdStatus`
  - `pub fn try_mount_sd(paths: &UpdatePaths) -> Result<SdStatus, String>`
  - `pub fn write_fsync_readback_verify(path: &Path, data: &[u8]) -> Result<String, String>` (returns SHA-256)

- [ ] **Step 1: Implement `src/update/sd.rs`**

Key logic:
1. Check `paths.proc_mounts` via `parse_mount_entry(raw, "/mnt/s0")`.
2. If not mounted: check `paths.mmc_devs` (`/dev/mmcblk0p1`, `/dev/mmcblk0`). None present -> `SdHealth::Missing`; present -> `SdHealth::Unmounted`.
3. If mounted `ro` -> `SdHealth::ReadOnly` with message `"SD card is mounted read-only (likely worn out); replace with a fresh FAT32 MBR card."`.
4. Query free/total bytes via `libc::statvfs` on `paths.sd_root`. If `< min_free_bytes` -> `SdHealth::InsufficientSpace`.
5. Run write -> `sync_all` -> read-back -> byte compare -> delete probe file inside `paths.sd_staging/.probe_<pid>`.
   - `EROFS` -> `SdHealth::ReadOnly`.
   - Any other error or read-back mismatch -> `SdHealth::CorruptedOrIoError`.
6. Otherwise -> `SdHealth::Healthy`.
7. `try_mount_sd` runs `mount -t vfat -o rw,sync /dev/mmcblk0p1 /mnt/s0` (fallback `/dev/mmcblk0`) with a 5s bounded wait and re-classifies.

- [ ] **Step 2: Write unit tests in `src/update/sd.rs`**

Test `parse_mount_entry` for `rw`, `ro`, missing mount, and `classify_sd` against temp dirs for `Missing`, `Unmounted`, `Healthy`, and `write_fsync_readback_verify`.

- [ ] **Step 3: Run tests & commit**

Run: `cargo test update::sd && cargo clippy --all-targets -- -D warnings`
Expected: PASS.
```bash
git add src/update/sd.rs src/update/mod.rs
git commit -m "feat(update): add microSD health classifier and safe write-readback probe"
```

---

### Task 4: Full-Flash SD Backup, Minimal Ustar Archiver & `mf_repair/repair.sh.disabled`

**Files:**
- Create: `src/update/backup.rs`
- Modify: `src/update/mod.rs` (add `pub mod backup;`)

**Interfaces:**
- Consumes: `UpdatePaths`, `BackupSummary`, `check_root_integrity`, `verify::{Sha256, to_hex, verify_file_sha256, verify_squashfs_v4_xz_header}`, `sd::{classify_sd, SdHealth, TIER1_MIN_FREE_BYTES}`
- Produces:
  - `pub struct MtdPart { pub index: u8, pub name: String, pub size: u64 }`
  - `pub fn parse_proc_mtd(raw: &str) -> Vec<MtdPart>`
  - `pub fn render_repair_script(backup_id: &str, mtd4_sha256: &str, mtd4_size: u64) -> String`
  - `pub fn create_backup(paths: &UpdatePaths, version: &str, build_sha: &str, binary_source: &str, mac: &str, device_name: &str) -> Result<BackupSummary, String>`
  - `pub fn find_latest_verified_backup(paths: &UpdatePaths) -> Option<BackupSummary>`
  - `pub fn stream_backup_tar(backup_dir: &Path) -> Result<Vec<u8>, String>` (or `File`/streaming helper)
  - `pub fn arm_repair_script(paths: &UpdatePaths) -> Result<(), String>`
  - `pub fn disarm_repair_script(paths: &UpdatePaths) -> Result<(), String>`

- [ ] **Step 1: Implement `src/update/backup.rs`**

Key details:
- Minimal 512-byte POSIX ustar writer (no external `tar` crate or BusyBox `tar` dependency!) writing `ext_etc.tar` with exact file modes (`0600` for keys/configs, `0755` for executables).
- `parse_proc_mtd` reads `mtd0..mtd5` exact sizes from `/proc/mtd`.
- Dumps each partition from `/dev/mtd{N}ro` (fallback `/dev/mtd{N}`), computing source SHA-256 during the read pass.
- Writes `manifest.json` + `SHA256SUMS`, calls `sync_all()` on every file.
- **Read-back verifies** every `mtdN_*.bin` from SD against exact size and source SHA-256, verifies `hsqs` magic on `mtd3_ROOTFS.bin` and `mtd4_CUSFM.bin`, and verifies required entries exist in `ext_etc.tar`.
- Atomic rename `<timestamp>.tmp` -> `<timestamp>`.
- Writes `/mnt/s0/mf_repair/repair.sh.disabled` via `render_repair_script`:
  - Immediately executes `mv "$0" "$0.done"` so it can never boot-loop.
  - Logs to `/mnt/s0/mf_repair/repair.log`.
  - Verifies size `12124160` (or exact backup size), copies `mtd4_CUSFM.bin` to `/tmp/mtd4_restore.bin` (RAM), runs `/usr/sbin/flashcp /tmp/mtd4_restore.bin /dev/mtd4` (only `mtd4`, never `mtd0..mtd3` or `/ext`).
  - `sync && /sbin/reboot`.
- Prunes old backups keeping newest 3 while **always preserving the oldest baseline backup**.

- [ ] **Step 2: Write unit tests in `src/update/backup.rs`**

Test:
- `parse_proc_mtd` against exact PF11 6-partition output.
- `render_repair_script` asserts it starts with self-disarming `mv "$0" "$0.done"`, targets `/dev/mtd4` only, never references `mtd0`/`mtd1`/`mtd2`/`mtd3`/`mtd5`.
- Full `create_backup` against a temp fixture with fake `mtd0..mtd5` files and `/ext/etc` files — verifies read-back `SHA256SUMS`, `ext_etc.tar` contents, `manifest.json`, and `repair.sh.disabled`.

- [ ] **Step 3: Run tests & commit**

Run: `cargo test update::backup && cargo clippy --all-targets -- -D warnings`
Expected: PASS.
```bash
git add src/update/backup.rs src/update/mod.rs
git commit -m "feat(update): add verified full-flash SD backup and mf_repair generator"
```

---

### Task 5: Tier 1 Stage/Apply/Rollback & Tier 2 `mtd4` Promotion Orchestrator

**Files:**
- Create: `src/update/promote.rs`
- Modify: `src/update/mod.rs` (add `pub mod promote;`)
- Modify: `src/main.rs` (instantiate `UpdateManager`, pass to `web::run_http`, spawn post-flash verification check)

**Interfaces:**
- Consumes: `verify`, `sd`, `backup`, `UpdateManager`, `UpdatePaths`, `UpdateState`, `SharedState`
- Produces:
  - `pub struct PromoteGate { pub name: &'static str, pub ok: bool, pub detail: String, pub overridable: bool }`
  - `pub struct PromoteReadiness { pub ready: bool, pub gates: Vec<PromoteGate> }`
  - `pub fn evaluate_promote_gates(paths: &UpdatePaths, binary_source: &str, sd_fallback_active: bool, strict_healthy: bool, soak_secs: u64, mem_available_kb: u64, allow_short_soak: bool) -> PromoteReadiness`
  - `pub async fn stage_binary(mgr: &UpdateManager, data: &[u8], expected_sha256: &str, target_version: Option<&str>, clear_quarantine: bool) -> Result<StagedBinaryInfo, (u16, String)>`
  - `pub async fn apply_staged(mgr: &UpdateManager) -> Result<(), (u16, String)>`
  - `pub async fn rollback(mgr: &UpdateManager, target: &str) -> Result<(), (u16, String)>`
  - `pub async fn stage_tool(mgr: &UpdateManager, tool_name: &str, data: &[u8], expected_sha256: &str) -> Result<(), (u16, String)>`
  - `pub async fn promote_on_device(mgr: &UpdateManager, confirm: bool, allow_short_soak: bool) -> Result<FlashStatus, (u16, String)>`
  - `pub async fn promote_uploaded_mtd4(mgr: &UpdateManager, data: &[u8], expected_sha256: &str, confirm: bool, allow_short_soak: bool) -> Result<FlashStatus, (u16, String)>`
  - `pub async fn verify_post_flash_on_startup(mgr: UpdateManager)`

- [ ] **Step 1: Implement `src/update/promote.rs`**

Key details:
- **Tier 1 `stage_binary`**: enforces lock, `sd_health == Healthy` (`>= 64 MiB`), verified backup exists, `check_root_integrity().ok`, size `1..=MAX_DAEMON_BYTES`, `MemAvailable >= 16 MiB`, hash not quarantined (unless `clear_quarantine`), write+`fsync`+readback SHA-256 to `staging/libre-nibbles.new`, `verify_static_arm32_elf_file`, copies to `/tmp/libre-nibbles.stage`, runs `--version` and `--health-check --help` with 5s timeout, deletes `/tmp/libre-nibbles.stage`, records `staged` metadata.
- **Tier 1 `apply_staged`**: backs up active `/mnt/s0/libre-nibbles` to `.nibbles-update/prev/libre-nibbles` (+ `.sha256`, read-back verified), writes `.nibbles-update/pending`, atomically swaps `/mnt/s0/libre-nibbles.new` -> `/mnt/s0/libre-nibbles` + `.sha256`, touches `/tmp/libre-nibbles.restart`, schedules clean process exit (`SIGTERM` self after 500ms so HTTP `202` flushes).
- **Tier 1 `rollback`**: `"prev_sd"` verifies `.nibbles-update/prev/libre-nibbles` against `.sha256` and restores atomically; `"flash"` appends active SD SHA-256 to `sd_quarantine.txt` and restarts so watchdog boots `/fm/usr/bin/libre-nibbles`.
- **Tier 2 `evaluate_promote_gates`**: checks all 8 gates (active source `sd`, `!sd_fallback_active`, strict `/health` `200`, soak `>= 86400s` or `allow_short_soak`, `sd_health == Healthy` with `>= 128 MiB`, verified backup + `repair.sh.disabled`, `check_root_integrity().ok`, `MemAvailable >= 24 MiB`).
- **Tier 2 `promote_on_device`**: requires `unsquashfs` + `mksquashfs` in `sd_tools_dir`, unpacks verified backup `mtd4_CUSFM.bin` to `staging/cusfm-root`, verifies `usr/bin/sepcamera`, `usr/bin/libre-nibbles`, and `system/modules/`, replaces `usr/bin/libre-nibbles` with verified active SD binary, repacks with `mksquashfs ... -comp xz -b 65536 -noappend -all-root -processors 1 -mem 16M`, cleans `cusfm-root/`, validates header/size/`unsquashfs -l`/extracted binary SHA-256 + `--version`, copies to `/tmp/mtd4.new.bin`, re-verifies SHA-256 **in RAM**, arms `repair.sh`, writes `in_progress` to `last_flash.json`, launches detached `/ext/etc/libre-nibbles/flash-mtd4.sh` (or `/fm/usr/bin/flash-mtd4.sh` — check both) via subshell.
- **Tier 2 `promote_uploaded_mtd4`**: validates uploaded `mtd4.bin` through the exact same preflight gates, SquashFS verification, RAM staging, `repair.sh` arming, and detached `flash-mtd4.sh`.
- **`verify_post_flash_on_startup`**: if `last_flash.json` says `in_progress`, verifies `check_root_integrity()`, checks `/fm/usr/bin/libre-nibbles --version` matches target, waits up to 60s for `mcu_connected == true`, disarms `repair.sh` -> `repair.sh.disabled`, marks `succeeded`.

- [ ] **Step 2: Write unit tests in `src/update/promote.rs`**

Test `evaluate_promote_gates` (every failing gate blocks `ready`, short-soak override works only when `allow_short_soak == true`), `stage_binary` rejects bad SHA-256/ELF/oversized/quarantined/missing-backup, `rollback` restores `prev_sd` and quarantines for `flash`.

- [ ] **Step 3: Wire `UpdateManager` into `src/main.rs` and run tests**

Run: `cargo test update::promote && cargo clippy --all-targets -- -D warnings`
Expected: PASS.
```bash
git add src/update/promote.rs src/update/mod.rs src/main.rs
git commit -m "feat(update): add Tier 1 SD staging/apply/rollback and Tier 2 mtd4 promote orchestration"
```

---

### Task 6: Harden `deploy/wifi_watchdog.sh` and `deploy/flash-mtd4.sh`

**Files:**
- Modify: `deploy/wifi_watchdog.sh`
- Modify: `deploy/flash-mtd4.sh`

- [ ] **Step 1: Update `deploy/wifi_watchdog.sh`**

Key additions:
- Add constants:
  ```sh
  SD_SHA_FILE=/mnt/s0/libre-nibbles.sha256
  SD_PENDING=/mnt/s0/.nibbles-update/pending
  SD_ERROR_FILE=/tmp/libre-nibbles.sd_error
  SD_QUARANTINE_FILE=/ext/etc/libre-nibbles/sd_quarantine.txt
  RESTART_FLAG=/tmp/libre-nibbles.restart
  ```
- Update `is_sd_hash_bad()` to check **both** `/tmp/libre-nibbles.sd_bad` and persistent `/ext/etc/libre-nibbles/sd_quarantine.txt`.
- In `start_daemon()`:
  - Copy `/mnt/s0/libre-nibbles` -> `/tmp/libre-nibbles` first (RAM copy).
  - If `SD_SHA_FILE` exists and `FLASH_BIN` is executable: verify SHA-256 **on the RAM copy** via `"$FLASH_BIN" --verify-sha256 "$SD_RUN" "$EXPECTED_SHA"`. On mismatch, write reason to `$SD_ERROR_FILE`, remove `$SD_RUN`, fall back to flash immediately.
  - Check quarantine against the verified hash (fallback to `md5sum` only if no `.sha256` file exists).
  - Probe health gate for up to `15 × 2s = 30s` (non-strict).
  - On pass: remove `$SD_PENDING` and `$SD_ERROR_FILE`.
  - On fail: append hash to both `$SD_BAD_FILE` and `$SD_QUARANTINE_FILE`, write reason to `$SD_ERROR_FILE`, remove `$SD_PENDING` and `$SD_RUN`, immediately boot `$FLASH_BIN`.
- In the main loop: if `$RESTART_FLAG` exists, remove it and call `start_daemon` immediately without waiting `INTERVAL` seconds.

- [ ] **Step 2: Update `deploy/flash-mtd4.sh`**

Key additions:
- Accept optional 3rd arg `<expected-sha256>` (in addition to existing `<image-path> <expected-md5>`).
- Verify `/dev/mtd4` exists and `/proc/mtd` reports exact size `00b90000` (`12,124,160 B`) before touching anything.
- Check `MemAvailable >= 20480` kB.
- If `expected-sha256` provided and `/fm/usr/bin/libre-nibbles` exists, run `/fm/usr/bin/libre-nibbles --verify-sha256 "$IMG" "$EXPECTED_SHA256"` before stopping services.
- On `umount /fm` failure (before `flashcp`): disarm `/mnt/s0/mf_repair/repair.sh` back to `repair.sh.disabled`, write `"aborted"` to `/mnt/s0/.nibbles-update/last_flash.json`, log error, `sync`, `/sbin/reboot`.

- [ ] **Step 3: Syntax check & commit**

Run: `sh -n deploy/*.sh cross/*.sh`
Expected: exit 0, no output.
```bash
git add deploy/wifi_watchdog.sh deploy/flash-mtd4.sh
git commit -m "feat(deploy): harden watchdog persistent quarantine/SHA-256 and flash-mtd4 safety checks"
```

---

### Task 7: REST API Endpoints & Web UI Updates Panel

**Files:**
- Modify: `src/web/mod.rs`
- Modify: `src/web/api.rs`
- Modify: `ui/index.html`

- [ ] **Step 1: Add `update: UpdateManager` to `AppContext`, update `build_router`, and register all 11 routes in `src/web/mod.rs`**

Routes:
- `GET /api/v1/update/status`
- `POST /api/v1/update/sd/mount`
- `POST /api/v1/update/backup`
- `GET /api/v1/update/backup/download`
- `POST /api/v1/update/stage`
- `POST /api/v1/update/apply`
- `POST /api/v1/update/rollback`
- `POST /api/v1/update/quarantine/clear`
- `POST /api/v1/update/tools`
- `POST /api/v1/update/promote`
- `POST /api/v1/update/promote/upload`

Also forward `StateEvent::UpdateProgress(json)` in `get_events` SSE handler as event name `update_progress`.

- [ ] **Step 2: Implement handlers in `src/web/api.rs`**

- Use `axum::extract::DefaultBodyLimit::max(3_000_000)` on `/api/v1/update/stage`, `max(12_500_000)` on `/api/v1/update/promote/upload` and `/api/v1/update/tools`.
- Return `409 Conflict` when `UpdateManager` lock is held, `412 Precondition Failed` when preflight/backup/SD/root gates fail, `400 Bad Request` on missing/invalid headers or SHA-256 mismatch.

- [ ] **Step 3: Add compact Updates panel inside Settings & Diagnostics in `ui/index.html`**

Include:
1. **Status strip**: running version/SHA, source badge (`Built-in flash` / `SD card`), SD health badge + failure-specific remediation text, root integrity badge, last backup age.
2. **Step 1 — Backup & Recovery**: *Create SD Backup* button + *Download Backup (.tar)* link.
3. **Step 2 — Check for Update (Tier 1: Safe SD Update)**:
   - *Check for Update* button (browser fetches `https://api.github.com/repos/craigcabrey/libre-nibbles/releases/latest` + `SHA256SUMS`; graceful offline notice pointing to manual upload).
   - *Download & Stage to SD* button (browser verifies SHA-256 with `crypto.subtle.digest`, streams to `/api/v1/update/stage`).
   - *Apply Update (Restart on SD)* button (enabled only when staged).
   - Collapsible *Manual Binary Upload* (`libre-nibbles` + expected SHA-256).
   - *Rollback* buttons (*Previous SD* / *Built-in Flash*).
4. **Step 3 — Promote to Built-In Flash (`mtd4`)** (collapsible/gated):
   - Live checklist of all 8 preflight gates.
   - *Promote SD Build to Built-In Flash (`mtd4`)* button (confirmation checkbox + optional short-soak override).
   - Collapsible *Manual `mtd4.bin` Upload* fallback.

- [ ] **Step 4: Add Axum router tests in `src/web/mod.rs` and verify UI gzipped budget**

Test:
- `GET /api/v1/update/status` returns `200` with expected fields.
- `POST /api/v1/update/stage` rejects missing/bad `X-Expected-Sha256` (`400`) and fails closed when SD missing (`412`).
- `POST /api/v1/update/promote` rejects unconfirmed (`400`/`412`) and unmet gates (`412`).
- Existing `gzipped_index_and_api_feed_cooldown` test confirms `ui/index.html.gz` `< 25 KB`.

- [ ] **Step 5: Run full host suite & ARMv7 cross-build + commit**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && ./cross/build-armv7.sh`
Expected: PASS, static ARMv7 binary `<= 2,621,440 B`.
```bash
git add src/web/mod.rs src/web/api.rs ui/index.html
git commit -m "feat(web): add update REST API and compact Updates panel in Settings UI"
```

---

### Task 8: Release Workflow & Hardware Test Matrix

**Files:**
- Modify: `.github/workflows/release.yml`
- Modify: `docs/hardware-test-matrix.md`

- [ ] **Step 1: Extend `.github/workflows/release.yml` to build & publish `unsquashfs-armv7-musl` and `mksquashfs-armv7-musl`**

Add a step building static ARMv7 musl `squashfs-tools` (with `XZ_SUPPORT=1`, `GZIP_SUPPORT=0`, `ZSTD_SUPPORT=0`, `LZ4_SUPPORT=0`, `LZO_SUPPORT=0`, `LDFLAGS="-static"`) using Zig as the C cross-compiler (`zig cc -target arm-linux-musleabihf`), copy binaries to `dist/unsquashfs-armv7-musl` and `dist/mksquashfs-armv7-musl`, include them in `SHA256SUMS`, and keep existing `libre-nibbles-armv7-musl` and `libre-nibbles-armv7-musl.xz` names verbatim.

- [ ] **Step 2: Add `UPD-01`..`UPD-09` to `docs/hardware-test-matrix.md`**

Note explicitly at the top of the new section: **Both `192.168.100.92` and `192.168.100.192` are production feeders. Run these procedures manually only with explicit user consent.**

- [ ] **Step 3: Validate YAML/shell & commit**

Run: `sh -n deploy/*.sh cross/*.sh && cargo test`
```bash
git add .github/workflows/release.yml docs/hardware-test-matrix.md
git commit -m "ci(release): publish static ARMv7 squashfs-tools and document UPD-01..09"
```

---

## Self-Review Checklist (Completed)

- **Spec coverage**: Every requirement in `docs/superpowers/specs/2026-12-29-safe-update-flow-design.md` maps to Tasks 1–8 (pure-Rust SHA-256, ELF & SquashFS validators, SD health & failure resilience, backup + read-back + `mf_repair/repair.sh.disabled`, off-device `.tar` download, root integrity, Tier 1 browser-mediated + manual SD update, persistent `/ext` quarantine, 1-click rollback, Tier 2 on-device `mtd4` repack + manual `mtd4.bin` fallback, RAM staging before `flashcp`, 11 REST routes, compact Web UI, existing `release.yml` artifact names preserved + `squashfs-tools` added, `UPD-01`..`UPD-09`).
- **Production safety**: Explicitly forbids touching `192.168.100.92` or `192.168.100.192` without explicit user consent.
- **No placeholders**: Every file, interface, constant, CLI flag, and route is specified concretely.
- **Type consistency**: `UpdatePaths`, `UpdateState`, `SdHealth`, `BackupSummary`, `StagedBinaryInfo`, `FlashStatus`, `RootIntegrityReport`, `PromoteReadiness`, and `UpdateManager` names match across Tasks 1–7.
