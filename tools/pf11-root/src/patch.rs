use anyhow::{bail, Context, Result};
use md5::{Digest as _, Md5};
use sha2::Sha256;

pub const WIFI_WATCHDOG_SH: &str = include_str!("../../../deploy/wifi_watchdog.sh");
pub const FLASH_MTD4_SH: &str = include_str!("../../../deploy/flash-mtd4.sh");

pub const SERIAL_COM_CFG_DETACHED: &str = r#"{"ComList":[],"Version":2}"#;
pub const RCS_HOOK_LINE: &str = "[ -x /ext/etc/boot.sh ] && /ext/etc/boot.sh &";
pub const PF11_STOCK_BOOTARGS: &str = "console=ttyS0,115200n8r root=/dev/mtdblock3 ro init=/linuxrc LX_MEM=0x8000000 mma_heap=mma_heap_name0,miu=0,sz=0x2000000 mma_memblock_remove=1 cma=1M mtdparts=nor0:0x3F000(BOOT),0x11000(ENV),0x240000(KERNEL),0x140000(ROOTFS),0xB90000(CUSFM),0xA0000(DATA)";
pub const REQUIRED_MOUNTS: [&str; 7] = ["/proc", "/sys", "/dev/pts", "/tmp", "/var", "/fm", "/ext"];

pub const MTD3_MAX_BYTES: usize = 0x0014_0000; // 1,310,720 B
pub const MTD4_MAX_BYTES: usize = 0x00b9_0000; // 12,124,160 B
pub const DROPBEAR_MAX_BYTES: usize = 350 * 1024;
pub const LIBRE_NIBBLES_MAX_BYTES: usize = 2_621_440; // 2.5 MiB
pub const SEPCAMERA_MAX_BYTES: usize = 4 * 1024 * 1024; // 4 MiB (stock 2.0.26 is ~2.81 MB)

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct MtdPartitionSpec {
    pub index: u8,
    pub size: u64,
    pub name: &'static str,
    pub filename: &'static str,
    pub live_snapshot: bool,
}

pub const PF11_MTD_LAYOUT: [MtdPartitionSpec; 6] = [
    MtdPartitionSpec {
        index: 0,
        size: 0x0003_f000,
        name: "BOOT",
        filename: "mtd0_BOOT.bin",
        live_snapshot: false,
    },
    MtdPartitionSpec {
        index: 1,
        size: 0x0001_1000,
        name: "ENV",
        filename: "mtd1_ENV.bin",
        live_snapshot: false,
    },
    MtdPartitionSpec {
        index: 2,
        size: 0x0024_0000,
        name: "KERNEL",
        filename: "mtd2_KERNEL.bin",
        live_snapshot: false,
    },
    MtdPartitionSpec {
        index: 3,
        size: 0x0014_0000,
        name: "ROOTFS",
        filename: "mtd3_ROOTFS.bin",
        live_snapshot: false,
    },
    MtdPartitionSpec {
        index: 4,
        size: 0x00b9_0000,
        name: "CUSFM",
        filename: "mtd4_CUSFM.bin",
        live_snapshot: false,
    },
    MtdPartitionSpec {
        index: 5,
        size: 0x000a_0000,
        name: "DATA",
        filename: "mtd5_DATA.bin",
        live_snapshot: true,
    },
];

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct MtdEntry {
    pub index: u8,
    pub size: u64,
    pub erasesize: u64,
    pub name: String,
}

pub fn parse_proc_mtd(text: &str) -> Result<Vec<MtdEntry>> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("dev:") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let dev = parts
            .next()
            .with_context(|| format!("missing dev column in /proc/mtd line: {line}"))?;
        let size_hex = parts
            .next()
            .with_context(|| format!("missing size column in /proc/mtd line: {line}"))?;
        let erase_hex = parts
            .next()
            .with_context(|| format!("missing erasesize column in /proc/mtd line: {line}"))?;
        let name_tok = parts
            .next()
            .with_context(|| format!("missing name column in /proc/mtd line: {line}"))?;

        let idx_str = dev
            .strip_prefix("mtd")
            .and_then(|s| s.strip_suffix(':'))
            .with_context(|| format!("unexpected mtd device token: {dev}"))?;
        let index: u8 = idx_str
            .parse()
            .with_context(|| format!("invalid mtd index: {idx_str}"))?;
        let size = u64::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid mtd size hex: {size_hex}"))?;
        let erasesize = u64::from_str_radix(erase_hex, 16)
            .with_context(|| format!("invalid mtd erasesize hex: {erase_hex}"))?;
        let name = name_tok.trim_matches('"').to_string();

        entries.push(MtdEntry {
            index,
            size,
            erasesize,
            name,
        });
    }
    Ok(entries)
}

pub fn validate_pf11_mtd(text: &str) -> Result<Vec<MtdEntry>> {
    let entries = parse_proc_mtd(text)?;
    if entries.len() != PF11_MTD_LAYOUT.len() {
        bail!(
            "/proc/mtd partition count mismatch: expected {}, got {}",
            PF11_MTD_LAYOUT.len(),
            entries.len()
        );
    }

    for (entry, expected) in entries.iter().zip(PF11_MTD_LAYOUT.iter()) {
        if entry.index != expected.index {
            bail!(
                "/proc/mtd index mismatch: expected mtd{}, got mtd{}",
                expected.index,
                entry.index
            );
        }
        if entry.size != expected.size {
            bail!(
                "/proc/mtd size mismatch on mtd{} ({}): expected 0x{:08x} ({} B), got 0x{:08x} ({} B)",
                expected.index,
                expected.name,
                expected.size,
                expected.size,
                entry.size,
                entry.size
            );
        }
        if entry.name != expected.name {
            bail!(
                "/proc/mtd name mismatch on mtd{}: expected \"{}\", got \"{}\"",
                expected.index,
                expected.name,
                entry.name
            );
        }
    }

    Ok(entries)
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum RcsPatchOutcome {
    Patched(String),
    AlreadyPatched,
}

pub fn patch_rcs(rcs: &str) -> Result<RcsPatchOutcome> {
    if rcs.contains("/ext/etc/boot.sh") {
        return Ok(RcsPatchOutcome::AlreadyPatched);
    }

    let mut out = String::with_capacity(rcs.len() + RCS_HOOK_LINE.len() + 2);
    let mut inserted = false;

    for chunk in rcs.split_inclusive('\n') {
        out.push_str(chunk);
        if !inserted && chunk.trim() == "telnetd &" {
            let line_ending = if chunk.ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            out.push_str(RCS_HOOK_LINE);
            out.push_str(line_ending);
            inserted = true;
        }
    }

    // Handle last line without trailing newline
    if !inserted && !rcs.ends_with('\n') && rcs.lines().last().map(str::trim) == Some("telnetd &") {
        out.push('\n');
        out.push_str(RCS_HOOK_LINE);
        out.push('\n');
        inserted = true;
    }

    if !inserted {
        bail!("could not find `telnetd &` line in /etc/init.d/rcS; refusing to patch blindly");
    }

    Ok(RcsPatchOutcome::Patched(out))
}

pub fn patch_base_network_cfg_ini(input: &str) -> String {
    let mut lines: Vec<String> = input
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();

    let mut base_info_idx = None;
    let mut next_section_idx = lines.len();

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "[base_info]" {
            base_info_idx = Some(i);
        } else if base_info_idx.is_some() && trimmed.starts_with('[') && trimmed.ends_with(']') {
            next_section_idx = i;
            break;
        }
    }

    if let Some(start) = base_info_idx {
        for line in &mut lines[start + 1..next_section_idx] {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("rtsp_enable") {
                if rest.trim_start().starts_with('=') {
                    *line = "rtsp_enable=1".to_string();
                    return format!("{}\n", lines.join("\n"));
                }
            }
        }
        lines.insert(next_section_idx, "rtsp_enable=1".to_string());
    } else {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.is_empty()) {
            lines.push(String::new());
        }
        lines.push("[base_info]".to_string());
        lines.push("rtsp_enable=1".to_string());
    }

    format!("{}\n", lines.join("\n"))
}

pub fn patch_human_detect_cfg_json(input: &str) -> Result<String> {
    let mut val: serde_json::Value =
        serde_json::from_str(input).context("parsing human_detect_cfg.json")?;
    let obj = val
        .as_object_mut()
        .context("human_detect_cfg.json root is not a JSON object")?;
    obj.insert("Enable".to_string(), serde_json::Value::Number(1.into()));
    let mut out = serde_json::to_string_pretty(&val)?;
    out.push('\n');
    Ok(out)
}

pub fn render_wpa_supplicant_conf(ssid: &str, psk: &str) -> String {
    let escaped_ssid = escape_wpa_quoted(ssid);
    let escaped_psk = escape_wpa_quoted(psk);
    format!(
        "ctrl_interface=/var/run/wpa_supplicant\n\
         update_config=1\n\
         \n\
         network={{\n\
             ssid=\"{escaped_ssid}\"\n\
             psk=\"{escaped_psk}\"\n\
             key_mgmt=WPA-PSK\n\
             scan_ssid=1\n\
         }}\n"
    )
}

fn escape_wpa_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn render_boot_sh() -> &'static str {
    "#!/bin/sh\n\
# /ext/etc/boot.sh — Oneisall PF11 boot hook installed by pf11-root\n\
export LD_LIBRARY_PATH=/sgsys/lib:/sgsys/custom/lib:$LD_LIBRARY_PATH\n\
export PATH=/sgsys/bin:/sgusr/bin:/sgsys/custom/bin:/sbin:/usr/sbin:/bin:/usr/bin\n\
\n\
mkdir -p /ext/etc/libre-nibbles\n\
\n\
if [ -x /ext/etc/wifi_watchdog.sh ]; then\n\
    if [ -f /tmp/wifi_watchdog.pid ]; then\n\
        OLD_PID=\"$(cat /tmp/wifi_watchdog.pid 2>/dev/null)\"\n\
        if [ -n \"$OLD_PID\" ] && [ -d \"/proc/$OLD_PID\" ]; then\n\
            exit 0\n\
        fi\n\
    fi\n\
    /ext/etc/wifi_watchdog.sh >/dev/null 2>&1 &\n\
fi\n"
}

pub fn validate_arm32_elf(data: &[u8], label: &str, max_bytes: usize) -> Result<()> {
    if data.len() < 52 {
        bail!(
            "{label} is too small to be a valid ELF binary ({} bytes)",
            data.len()
        );
    }
    if &data[0..4] != b"\x7fELF" {
        bail!("{label} does not have ELF magic bytes");
    }
    if data[4] != 1 {
        bail!("{label} is not a 32-bit ELF (EI_CLASS={})", data[4]);
    }
    if data[5] != 1 {
        bail!("{label} is not little-endian ELF (EI_DATA={})", data[5]);
    }
    let e_machine = u16::from_le_bytes([data[18], data[19]]);
    if e_machine != 40 {
        bail!("{label} is not an ARM32 ELF (e_machine={e_machine}, expected 40 / EM_ARM)");
    }
    if data.len() > max_bytes {
        bail!(
            "{label} exceeds size budget: {} bytes (max {} bytes)",
            data.len(),
            max_bytes
        );
    }
    Ok(())
}

pub fn normalize_mac(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 12 {
        bail!("invalid MAC address: {:?}", raw.trim());
    }
    let parts = [
        &cleaned[0..2],
        &cleaned[2..4],
        &cleaned[4..6],
        &cleaned[6..8],
        &cleaned[8..10],
        &cleaned[10..12],
    ];
    Ok(parts.join(":"))
}

pub fn unit_slug_from_mac(raw_mac: &str) -> Result<String> {
    let norm = normalize_mac(raw_mac)?;
    let hex_only: String = norm.chars().filter(|c| *c != ':').collect();
    Ok(format!("pf11_{}", &hex_only[6..12]))
}

#[derive(Debug, Clone, Default)]
pub struct WifiSignalInfo {
    pub rssi_dbm: Option<i32>,
    pub bit_rate: Option<String>,
}

pub fn parse_iwconfig(output: &str) -> WifiSignalInfo {
    let mut info = WifiSignalInfo::default();
    let sig_pos = output
        .find("Signal level=")
        .map(|p| p + "Signal level=".len())
        .or_else(|| {
            output
                .find("Signal level:")
                .map(|p| p + "Signal level:".len())
        });
    if let Some(pos) = sig_pos {
        let rest = &output[pos..];
        let num_str: String = rest
            .chars()
            .take_while(|c| *c == '-' || c.is_ascii_digit())
            .collect();
        if let Ok(val) = num_str.parse::<i32>() {
            info.rssi_dbm = Some(val);
        }
    }
    let rate_pos = output
        .find("Bit Rate=")
        .map(|p| p + "Bit Rate=".len())
        .or_else(|| output.find("Bit Rate:").map(|p| p + "Bit Rate:".len()));
    if let Some(pos) = rate_pos {
        let rest = &output[pos..];
        let mut tokens = rest.split_whitespace();
        if let Some(rate) = tokens.next() {
            let unit = tokens.next().unwrap_or("");
            if unit.ends_with("/s") {
                info.bit_rate = Some(format!("{rate} {unit}"));
            } else {
                info.bit_rate = Some(rate.to_string());
            }
        }
    }
    info
}

pub fn md5_hex(data: &[u8]) -> String {
    let digest = Md5::digest(data);
    to_hex(&digest)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    to_hex(&digest)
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

pub fn extract_uboot_bootargs(printenv_output: &str) -> Option<String> {
    for raw_line in printenv_output.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if let Some(value) = line.strip_prefix("bootargs=") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn rewrite_bootargs_for_init_sh(bootargs: &str) -> Result<String> {
    let trimmed = bootargs.trim();
    for required in ["console=ttyS0", "root=/dev/mtdblock3", "mtdparts="] {
        if !trimmed.contains(required) {
            bail!(
                "refusing to rewrite U-Boot bootargs missing required token '{required}': {trimmed}"
            );
        }
    }

    let mut replaced_init = false;
    let mut out_tokens = Vec::new();
    for tok in trimmed.split_whitespace() {
        if tok.starts_with("init=") {
            if !replaced_init {
                out_tokens.push("init=/bin/sh");
                replaced_init = true;
            }
        } else {
            out_tokens.push(tok);
        }
    }
    if !replaced_init {
        out_tokens.push("init=/bin/sh");
    }
    Ok(out_tokens.join(" "))
}

pub fn validate_required_mounts(mounts_text: &str) -> Result<()> {
    let mut seen: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for raw_line in mounts_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let mountpoint = cols[1].to_string();
        let opts: Vec<String> = cols[3].split(',').map(|s| s.to_string()).collect();
        seen.insert(mountpoint, opts);
    }

    let missing: Vec<&str> = REQUIRED_MOUNTS
        .iter()
        .copied()
        .filter(|mp| !seen.contains_key(*mp))
        .collect();
    if !missing.is_empty() {
        bail!("missing required mountpoint(s): {}", missing.join(", "));
    }

    let ext_opts = seen.get("/ext").expect("checked present above");
    if !ext_opts.iter().any(|o| o == "rw") {
        bail!(
            "/ext is not mounted read-write (options: {})",
            ext_opts.join(",")
        );
    }

    Ok(())
}

pub fn extract_md5_token(text: &str) -> Option<String> {
    for tok in text.split_whitespace() {
        if tok.len() == 32 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(tok.to_ascii_lowercase());
        }
    }
    None
}

pub fn detect_sepcamera_fmver(text: &str) -> Option<String> {
    let needle = "FmVer=";
    let mut rest = text;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let raw: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let trimmed = raw.trim_matches('.');
        if !trimmed.is_empty()
            && trimmed.contains('.')
            && trimmed
                .split('.')
                .all(|part| !part.is_empty() && part.parse::<u32>().is_ok())
        {
            return Some(trimmed.to_string());
        }
        rest = after;
    }
    None
}

pub fn is_rtsp_disabled_fmver(fmver: &str) -> bool {
    let trimmed = fmver.trim();
    let trimmed = trimmed.strip_prefix("FmVer=").unwrap_or(trimmed);
    let mut nums = Vec::new();
    for part in trimmed.split('.') {
        if part.is_empty() {
            return false;
        }
        match part.parse::<u32>() {
            Ok(n) => nums.push(n),
            Err(_) => return false,
        }
    }
    if nums.len() < 2 {
        return false;
    }
    let tuple = (nums[0], nums[1], nums.get(2).copied().unwrap_or(0));
    tuple >= (2, 0, 35)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_MTD: &str = "\
dev:    size   erasesize  name
mtd0: 0003f000 00001000 \"BOOT\"
mtd1: 00011000 00001000 \"ENV\"
mtd2: 00240000 00001000 \"KERNEL\"
mtd3: 00140000 00001000 \"ROOTFS\"
mtd4: 00b90000 00001000 \"CUSFM\"
mtd5: 000a0000 00001000 \"DATA\"
";

    #[test]
    fn valid_pf11_mtd_layout_passes() {
        let parsed = validate_pf11_mtd(VALID_MTD).unwrap();
        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[3].name, "ROOTFS");
        assert_eq!(parsed[3].size, 0x0014_0000);
        assert_eq!(parsed[4].name, "CUSFM");
        assert_eq!(parsed[4].size, 0x00b9_0000);
    }

    #[test]
    fn mtd_wrong_size_fails() {
        let bad = VALID_MTD.replace("00140000", "00150000");
        let err = validate_pf11_mtd(&bad).unwrap_err();
        assert!(err.to_string().contains("size mismatch on mtd3"));
    }

    #[test]
    fn mtd_wrong_name_fails() {
        let bad = VALID_MTD.replace("\"CUSFM\"", "\"APP\"");
        let err = validate_pf11_mtd(&bad).unwrap_err();
        assert!(err.to_string().contains("name mismatch on mtd4"));
    }

    #[test]
    fn mtd_missing_partition_fails() {
        let bad = VALID_MTD.lines().take(6).collect::<Vec<_>>().join("\n");
        let err = validate_pf11_mtd(&bad).unwrap_err();
        assert!(err.to_string().contains("partition count mismatch"));
    }

    #[test]
    fn rcs_patch_inserts_after_telnetd() {
        let stock =
            "#!/bin/sh\nmount -t proc proc /proc\ntelnetd &\n[ -f /ext/TotalDebug ] && exit 0\n";
        let outcome = patch_rcs(stock).unwrap();
        match outcome {
            RcsPatchOutcome::Patched(patched) => {
                assert!(patched.contains("telnetd &\n[ -x /ext/etc/boot.sh ] && /ext/etc/boot.sh &\n[ -f /ext/TotalDebug ]"));
            }
            RcsPatchOutcome::AlreadyPatched => panic!("expected patched"),
        }
    }

    #[test]
    fn rcs_patch_is_idempotent() {
        let already = "#!/bin/sh\ntelnetd &\n[ -x /ext/etc/boot.sh ] && /ext/etc/boot.sh &\n";
        assert_eq!(patch_rcs(already).unwrap(), RcsPatchOutcome::AlreadyPatched);
    }

    #[test]
    fn rcs_patch_errors_when_telnetd_missing() {
        let bad = "#!/bin/sh\necho hi\n";
        let err = patch_rcs(bad).unwrap_err();
        assert!(err.to_string().contains("telnetd &"));
    }

    #[test]
    fn base_network_cfg_adds_missing_rtsp_enable() {
        let cfg = "[base_info]\nrtsp_port=554\ncmd_port=11111\n[other]\nfoo=bar\n";
        let patched = patch_base_network_cfg_ini(cfg);
        assert!(
            patched.contains("[base_info]\nrtsp_port=554\ncmd_port=11111\nrtsp_enable=1\n[other]")
        );
    }

    #[test]
    fn base_network_cfg_updates_existing_zero() {
        let cfg = "[base_info]\nrtsp_port=554\nrtsp_enable=0\n";
        let patched = patch_base_network_cfg_ini(cfg);
        assert_eq!(patched, "[base_info]\nrtsp_port=554\nrtsp_enable=1\n");
    }

    #[test]
    fn base_network_cfg_keeps_existing_one() {
        let cfg = "[base_info]\nrtsp_port=554\nrtsp_enable=1\n";
        let patched = patch_base_network_cfg_ini(cfg);
        assert_eq!(patched, cfg);
    }

    #[test]
    fn human_detect_cfg_sets_enable_to_one() {
        let input = r#"{"Enable":0,"Sensitivity":3}"#;
        let out = patch_human_detect_cfg_json(input).unwrap();
        let val: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["Enable"], 1);
        assert_eq!(val["Sensitivity"], 3);
    }

    #[test]
    fn mac_formatting_and_slug_generation() {
        assert_eq!(
            normalize_mac("AA:BB:CC:11:22:33\n").unwrap(),
            "aa:bb:cc:11:22:33"
        );
        assert_eq!(
            unit_slug_from_mac("AA:BB:CC:11:22:33").unwrap(),
            "pf11_112233"
        );
        assert!(normalize_mac("not-a-mac").is_err());
    }

    #[test]
    fn iwconfig_parser_extracts_rssi_and_bitrate() {
        let eq_sample = "wlan0     IEEE 802.11ax  ESSID:\"MyIoT-2G\"\n          Bit Rate=129 Mb/s   Signal level=-69 dBm\n";
        let eq_info = parse_iwconfig(eq_sample);
        assert_eq!(eq_info.rssi_dbm, Some(-69));
        assert_eq!(eq_info.bit_rate.as_deref(), Some("129 Mb/s"));

        let colon_sample = "wlan0     IEEE 802.11ax  ESSID:\"MyIoT-2G\"\n          Bit Rate:129 Mb/s   Signal level:-69 dBm\n";
        let colon_info = parse_iwconfig(colon_sample);
        assert_eq!(colon_info.rssi_dbm, Some(-69));
        assert_eq!(colon_info.bit_rate.as_deref(), Some("129 Mb/s"));
    }

    #[test]
    fn embedded_scripts_sanity_check() {
        assert!(WIFI_WATCHDOG_SH.starts_with("#!/bin/sh"));
        assert!(WIFI_WATCHDOG_SH.contains("dropbear"));
        assert!(WIFI_WATCHDOG_SH.contains("sepcamera"));
        assert!(WIFI_WATCHDOG_SH.contains("libre-nibbles"));

        assert!(FLASH_MTD4_SH.starts_with("#!/bin/sh"));
        assert!(FLASH_MTD4_SH.contains("flashcp"));
        assert!(FLASH_MTD4_SH.contains("umount /fm"));
        assert!(FLASH_MTD4_SH.contains("FLASHCP_RC"));
    }

    #[test]
    fn arm32_elf_validation_checks_header_and_size() {
        let mut elf = vec![0u8; 64];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1; // 32-bit
        elf[5] = 1; // little-endian
        elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        assert!(validate_arm32_elf(&elf, "test", 128).is_ok());
        assert!(validate_arm32_elf(&elf, "test", 32).is_err());

        elf[18..20].copy_from_slice(&183u16.to_le_bytes()); // AArch64
        assert!(validate_arm32_elf(&elf, "test", 128).is_err());
    }

    #[test]
    fn wpa_supplicant_conf_escapes_special_chars() {
        let conf = render_wpa_supplicant_conf("My\"Net", "p@ss\\word");
        assert!(conf.contains("ssid=\"My\\\"Net\""));
        assert!(conf.contains("psk=\"p@ss\\\\word\""));
    }

    #[test]
    fn extract_uboot_bootargs_parses_from_printenv() {
        let env = "\
printenv\r\n\
baudrate=115200\r\n\
extra_bootargs=ignored\r\n\
bootargs=console=ttyS0,115200n8r root=/dev/mtdblock3 ro init=/linuxrc mtdparts=nor0:0x3F000(BOOT)\r\n\
bootcmd=sf probe 0; sf read 0x23000000 0x50000 0x240000; bootm 0x23000000\r\n\
SigmaStar # ";
        assert_eq!(
            extract_uboot_bootargs(env).as_deref(),
            Some(
                "console=ttyS0,115200n8r root=/dev/mtdblock3 ro init=/linuxrc mtdparts=nor0:0x3F000(BOOT)"
            )
        );
        assert_eq!(extract_uboot_bootargs("baudrate=115200\n"), None);
    }

    #[test]
    fn rewrite_bootargs_handles_stock_missing_already_and_invalid() {
        let rewritten = rewrite_bootargs_for_init_sh(PF11_STOCK_BOOTARGS).unwrap();
        assert!(rewritten.contains("init=/bin/sh"));
        assert!(!rewritten.contains("init=/linuxrc"));

        // Idempotent when init=/bin/sh is already set
        let twice = rewrite_bootargs_for_init_sh(&rewritten).unwrap();
        assert_eq!(twice, rewritten);

        // Appends init=/bin/sh when no init= token exists
        let no_init =
            "console=ttyS0,115200n8r root=/dev/mtdblock3 ro mtdparts=nor0:0x140000(ROOTFS)";
        assert_eq!(
            rewrite_bootargs_for_init_sh(no_init).unwrap(),
            format!("{no_init} init=/bin/sh")
        );

        // Missing mtdparts= must fail
        let bad = "console=ttyS0,115200n8r root=/dev/mtdblock3 ro init=/linuxrc";
        assert!(rewrite_bootargs_for_init_sh(bad)
            .unwrap_err()
            .to_string()
            .contains("mtdparts="));
    }

    #[test]
    fn validate_required_mounts_checks_all_and_ext_rw() {
        let valid = "\
/dev/root / squashfs ro,relatime 0 0
proc /proc proc rw,relatime 0 0
sysfs /sys sysfs rw,relatime 0 0
devpts /dev/pts devpts rw,relatime,mode=600 0 0
tmpfs /tmp tmpfs rw,relatime 0 0
tmpfs /var tmpfs rw,relatime 0 0
/dev/mtdblock4 /fm squashfs ro,relatime 0 0
/dev/mtdblock5 /ext jffs2 rw,relatime 0 0
";
        assert!(validate_required_mounts(valid).is_ok());

        let missing_pts = valid.replace("devpts /dev/pts devpts rw,relatime,mode=600 0 0\n", "");
        assert!(validate_required_mounts(&missing_pts)
            .unwrap_err()
            .to_string()
            .contains("/dev/pts"));

        let missing_tmp = valid.replace("tmpfs /tmp tmpfs rw,relatime 0 0\n", "");
        assert!(validate_required_mounts(&missing_tmp)
            .unwrap_err()
            .to_string()
            .contains("/tmp"));

        let ext_ro = valid.replace(
            "/dev/mtdblock5 /ext jffs2 rw,relatime 0 0",
            "/dev/mtdblock5 /ext jffs2 ro,relatime 0 0",
        );
        assert!(validate_required_mounts(&ext_ro)
            .unwrap_err()
            .to_string()
            .contains("read-write"));
    }

    #[test]
    fn detect_sepcamera_fmver_extracts_version() {
        assert_eq!(
            detect_sepcamera_fmver("INFO boot FmVer=2.0.26 ok\n").as_deref(),
            Some("2.0.26")
        );
        assert_eq!(
            detect_sepcamera_fmver("prefix\0FmVer=2.0.35\0suffix").as_deref(),
            Some("2.0.35")
        );
        assert_eq!(
            detect_sepcamera_fmver("FmVer=%s real FmVer=2.0.35,").as_deref(),
            Some("2.0.35")
        );
        assert_eq!(
            detect_sepcamera_fmver("FmVer=2.0.35."),
            Some("2.0.35".to_string())
        );
        assert_eq!(detect_sepcamera_fmver("no version here"), None);
        assert_eq!(detect_sepcamera_fmver("FmVer=abc"), None);
    }

    #[test]
    fn is_rtsp_disabled_fmver_checks_threshold() {
        assert!(!is_rtsp_disabled_fmver("2.0.26"));
        assert!(!is_rtsp_disabled_fmver("2.0.34"));
        assert!(is_rtsp_disabled_fmver("2.0.35"));
        assert!(is_rtsp_disabled_fmver("2.0.36"));
        assert!(is_rtsp_disabled_fmver("2.1.0"));
        assert!(is_rtsp_disabled_fmver("3.0.0"));
        assert!(!is_rtsp_disabled_fmver("1.9.99"));
        assert!(is_rtsp_disabled_fmver("FmVer=2.0.35\n"));
        assert!(!is_rtsp_disabled_fmver(""));
        assert!(!is_rtsp_disabled_fmver("invalid"));
    }
}
