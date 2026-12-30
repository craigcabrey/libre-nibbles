use crate::docker::{
    build_dropbear_armv7, ensure_docker_available, generate_ecdsa_host_key, repack_mtd3_rootfs,
    repack_mtd4_cusfm, RootfsRepackResult,
};
use crate::patch::{
    detect_sepcamera_fmver, extract_md5_token, is_rtsp_disabled_fmver, md5_hex, normalize_mac,
    parse_iwconfig, patch_base_network_cfg_ini, patch_human_detect_cfg_json, render_boot_sh,
    render_wpa_supplicant_conf, sha256_hex, unit_slug_from_mac, validate_arm32_elf,
    validate_pf11_mtd, validate_required_mounts, DROPBEAR_MAX_BYTES, FLASH_MTD4_SH,
    LIBRE_NIBBLES_MAX_BYTES, PF11_MTD_LAYOUT, SEPCAMERA_MAX_BYTES, SERIAL_COM_CFG_DETACHED,
    WIFI_WATCHDOG_SH,
};
use crate::phases::{Phase, VerifyMode};
use crate::serial::{detect_serial_port, SerialSession};
use crate::ssh::{close_all_control_masters, wait_for_tcp_port, SshClient};
use crate::state::{
    now_unix, write_backup_metadata, BackupManifest, BackupManifestEntry, UnitState,
};
use anyhow::{bail, Context, Result};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RunMode {
    Root,
    Install,
    Verify,
    Custom,
}

impl fmt::Display for RunMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunMode::Root => f.write_str("root"),
            RunMode::Install => f.write_str("install"),
            RunMode::Verify => f.write_str("verify"),
            RunMode::Custom => f.write_str("custom"),
        }
    }
}

struct ControlMasterGuard;

impl Drop for ControlMasterGuard {
    fn drop(&mut self) {
        close_all_control_masters();
    }
}

pub struct RunOptions {
    pub mode: RunMode,
    pub verify_mode: VerifyMode,
    pub unit: String,
    pub backup_dir: PathBuf,
    pub port: Option<PathBuf>,
    pub ssh_host: Option<String>,
    pub ssh_port: u16,
    pub ssh_pubkey: Option<PathBuf>,
    pub wifi_ssid: Option<String>,
    pub wifi_psk: Option<String>,
    pub skip_wan_confirm: bool,
    pub force_backup: bool,
    pub force_flash_rootfs: bool,
    pub keep_sepcam_uart: bool,
    pub libre_nibbles_bin: Option<PathBuf>,
    pub sepcamera_bin: Option<PathBuf>,
    pub force_flash_cusfm: bool,
    pub config_toml: Option<PathBuf>,
    pub no_reboot: bool,
    pub force_reboot: bool,
    pub wait_power_timeout_secs: u64,
    pub uboot_normal_boot: bool,
    pub quiet_uart: bool,
    pub dry_run: bool,
    pub phases: Vec<Phase>,
}

pub struct RuntimeContext {
    pub dropbear_path: PathBuf,
    pub authorized_keys: String,
    pub serial_port: Option<PathBuf>,
    pub ffprobe_available: bool,
    pub flashed_in_this_run: bool,
    pub serial: Option<SerialSession>,
}

impl RuntimeContext {
    pub fn new(dropbear_path: PathBuf) -> Self {
        Self {
            dropbear_path,
            authorized_keys: String::new(),
            serial_port: None,
            ffprobe_available: false,
            flashed_in_this_run: false,
            serial: None,
        }
    }
}

pub fn home_dir() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(h));
    }
    bail!("HOME environment variable is not set")
}

pub fn default_dropbear_cache_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".cache/pf11-root/dropbear"))
}

pub fn run_all(opts: &RunOptions) -> Result<()> {
    if opts.dry_run {
        print_dry_run_plan(opts);
        return Ok(());
    }

    let _ssh_guard = ControlMasterGuard;

    fs::create_dir_all(&opts.backup_dir)
        .with_context(|| format!("creating backup dir {}", opts.backup_dir.display()))?;
    let mut state = UnitState::load(&opts.backup_dir, &opts.unit)?;
    if state.unit.is_empty() {
        state.unit = opts.unit.clone();
    }
    if let Some(ref h) = opts.ssh_host {
        state.ip = Some(h.clone());
    }

    let mut ctx = RuntimeContext::new(default_dropbear_cache_path()?);
    ctx.ffprobe_available = command_exists("ffprobe");

    for phase in &opts.phases {
        println!("\n=== Phase: {} ===", phase.slug());
        match phase {
            Phase::Preflight => phase_preflight(opts, &mut ctx, &state)?,
            Phase::SerialInit => phase_serial_init(opts, &mut ctx, &mut state)?,
            Phase::WifiSsh => phase_wifi_ssh(opts, &mut ctx, &mut state)?,
            Phase::Backup => phase_backup(opts, &mut state)?,
            Phase::Configure => phase_configure(opts, &mut state)?,
            Phase::FlashRootfs => phase_flash_rootfs(opts, &mut ctx, &mut state)?,
            Phase::InstallDaemon => phase_install_daemon(opts, &mut ctx, &mut state)?,
            Phase::Verify => phase_verify(opts, &mut ctx, &mut state)?,
        }
        state.mark_completed(phase.slug());
        state.save(&opts.backup_dir)?;
    }

    println!("\nAll requested phases completed successfully.");
    println!(
        "State file: {}",
        UnitState::path_in(&opts.backup_dir).display()
    );
    Ok(())
}

pub fn print_dry_run_plan(opts: &RunOptions) {
    println!("=== pf11-root DRY RUN ===");
    println!("Mode:       {}", opts.mode);
    println!("Verify:     {}", opts.verify_mode);
    println!("Unit:       {}", opts.unit);
    println!("Backup dir: {}", opts.backup_dir.display());
    println!(
        "Serial:     {}",
        opts.port
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<auto-detect>".to_string())
    );
    println!(
        "SSH target: {}:{}",
        opts.ssh_host.as_deref().unwrap_or("<from state.json>"),
        opts.ssh_port
    );
    println!("Phases:");
    for phase in &opts.phases {
        println!("  - {:<15} {}", phase.slug(), phase.description());
        match phase {
            Phase::Preflight => {
                println!("      check ssh, docker, optional ffprobe");
                println!("      resolve SSH public key (--ssh-pubkey / ~/.ssh/pub / ~/.ssh/*.pub / ssh-add -L)");
                println!("      verify or build ~/.cache/pf11-root/dropbear (ARM32 ELF <= 350 KB)");
            }
            Phase::SerialInit => {
                println!(
                    "      open UART 115200 8N1 raw, tee -> {}",
                    opts.backup_dir.join("serial.log").display()
                );
                println!(
                    "      catch U-Boot on power-on (timeout={}s, boot mode={}), bootstrap mounts, validate /proc/mtd",
                    opts.wait_power_timeout_secs,
                    if opts.uboot_normal_boot {
                        "normal"
                    } else {
                        "transient init=/bin/sh"
                    }
                );
            }
            Phase::WifiSsh => {
                println!("      load aic_load_fw.ko + aic8800_fdrv.ko, wait for wlan0");
                println!(
                    "      WAN-block confirmation gate ({})",
                    if opts.skip_wan_confirm {
                        "skipped"
                    } else {
                        "interactive prompt"
                    }
                );
                println!(
                    "      generate/reuse {}/dropbear_ecdsa_host_key",
                    opts.backup_dir.display()
                );
                println!("      upload dropbear (700B base64 chunks), authorized_keys, wpa_supplicant.conf (redacted)");
                println!("      chown root:root /ext /ext/etc/*, bring up wlan0, start dropbear on 22 + 2222");
            }
            Phase::Backup => {
                println!(
                    "      dump mtd0..mtd5 -> {} (force={})",
                    opts.backup_dir.display(),
                    opts.force_backup
                );
                println!("      verify sizes + MD5 (mtd0..mtd4), write SHA256SUMS & MANIFEST.json");
            }
            Phase::Configure => {
                println!("      patch /ext/config/base_network_cfg.ini (rtsp_enable=1)");
                println!(
                    "      serial_com_cfg.json -> {}",
                    if opts.keep_sepcam_uart {
                        "kept unchanged (--keep-sepcam-uart)"
                    } else {
                        SERIAL_COM_CFG_DETACHED
                    }
                );
                println!("      patch /ext/config/human_detect_cfg.json (\"Enable\":1)");
                println!(
                    "      install /ext/etc/boot.sh + /ext/etc/wifi_watchdog.sh, verify with sh -n"
                );
            }
            Phase::FlashRootfs => {
                println!(
                    "      unpack {}, patch /etc/init.d/rcS in Docker (force={})",
                    opts.backup_dir.join("mtd3_ROOTFS.bin").display(),
                    opts.force_flash_rootfs
                );
                println!(
                    "      flashcp -v /tmp/mtd3_new.sqsh /dev/mtd3 + full dd MD5 readback verify"
                );
            }
            Phase::InstallDaemon => {
                if opts.libre_nibbles_bin.is_none()
                    && opts.sepcamera_bin.is_none()
                    && opts.config_toml.is_none()
                {
                    if opts.mode == RunMode::Install {
                        println!("      ERROR in preflight (pass at least one of --libre-nibbles-bin, --sepcamera-bin, or --config-toml)");
                    } else {
                        println!("      SKIP (no --libre-nibbles-bin, --sepcamera-bin, or --config-toml provided)");
                    }
                } else {
                    if let Some(ref cfg) = opts.config_toml {
                        println!(
                            "      upload {} -> /ext/etc/libre-nibbles/config.toml (600, if changed)",
                            cfg.display()
                        );
                    }
                    if opts.libre_nibbles_bin.is_some() || opts.sepcamera_bin.is_some() {
                        let out_name = cusfm_output_filename(opts);
                        let mut parts = Vec::new();
                        if let Some(ref bin) = opts.libre_nibbles_bin {
                            parts.push(format!("libre-nibbles={}", bin.display()));
                        }
                        if let Some(ref sep) = opts.sepcamera_bin {
                            parts.push(format!("sepcamera={}", sep.display()));
                        }
                        println!(
                            "      repack mtd4_CUSFM.bin ({}) -> {} (force={})",
                            parts.join(", "),
                            opts.backup_dir.join(out_name).display(),
                            opts.force_flash_cusfm
                        );
                        println!(
                            "      skip repack & flash if live /fm already matches target binaries with cloud apps stripped"
                        );
                        println!(
                            "      upload embedded flash-mtd4.sh and flash detached (auto-reboots)"
                        );
                    }
                }
            }
            Phase::Verify => {
                println!(
                    "      reboot: {}",
                    if opts.no_reboot {
                        "disabled (--no-reboot)"
                    } else if opts.force_reboot {
                        "forced (--force-reboot)"
                    } else {
                        "only if flashed in this run, reboot pending, or pid 1 is init=/bin/sh"
                    }
                );
                match opts.verify_mode {
                    VerifyMode::RootOnly => {
                        println!("      check SSH uid=0, uptime + real init (pid 1 != /bin/sh), boot hook + sh -n");
                        println!(
                            "      check iwconfig RSSI, vendor daemons absent, SSH ports 22/2222"
                        );
                        println!("      informational sepcamera FmVer check (skips RTSP port 554, ffprobe, and /health)");
                    }
                    VerifyMode::Full => {
                        println!("      check SSH uid=0, iwconfig RSSI, vendor daemons absent, ports 22/2222/554");
                        println!("      run ffprobe RTSP check if installed (with FmVer>=2.0.35 diagnostic hint)");
                        println!("      check last_flash.log if mtd4 flashed; check HTTP /health if daemon installed or present");
                    }
                }
            }
        }
    }
    println!("\n(dry-run: no UART, SSH, Docker, or flash operations were executed)");
}

fn phase_preflight(opts: &RunOptions, ctx: &mut RuntimeContext, state: &UnitState) -> Result<()> {
    // 1. Required host binaries
    for tool in ["ssh", "docker"] {
        if !command_exists(tool) {
            bail!("required host tool '{tool}' not found in PATH");
        }
        println!("[ok] host tool: {tool}");
    }
    if ctx.ffprobe_available {
        println!("[ok] optional host tool: ffprobe");
    } else {
        println!("[warn] optional host tool 'ffprobe' not found; RTSP codec probe will be skipped in verify");
    }

    // 2. Backup directory writability check
    fs::create_dir_all(&opts.backup_dir)
        .with_context(|| format!("creating backup dir {}", opts.backup_dir.display()))?;
    let probe_file = opts
        .backup_dir
        .join(format!(".pf11_write_probe_{}", std::process::id()));
    fs::write(&probe_file, b"ok")
        .with_context(|| format!("backup dir is not writable: {}", opts.backup_dir.display()))?;
    let _ = fs::remove_file(&probe_file);
    println!("[ok] backup dir writable: {}", opts.backup_dir.display());

    // 3. Validate input flags & resume prerequisites upfront (fail fast before touching UART)
    let has_wifi_ssh = opts.phases.contains(&Phase::WifiSsh);
    let has_backup = opts.phases.contains(&Phase::Backup);
    let has_flash_rootfs = opts.phases.contains(&Phase::FlashRootfs);
    let has_install_daemon = opts.phases.contains(&Phase::InstallDaemon);
    let needs_ssh_later = opts.phases.iter().any(|p| {
        matches!(
            p,
            Phase::Backup
                | Phase::Configure
                | Phase::FlashRootfs
                | Phase::InstallDaemon
                | Phase::Verify
        )
    });

    if needs_ssh_later && !has_wifi_ssh && opts.ssh_host.is_none() && state.ip.is_none() {
        bail!(
            "selected SSH phases without wifi-ssh, but target IP is unknown (pass --ssh-host <ip> or run wifi-ssh first)"
        );
    }

    if has_flash_rootfs && !has_backup {
        let stock_mtd3 = opts.backup_dir.join("mtd3_ROOTFS.bin");
        if !stock_mtd3.exists() {
            bail!(
                "flash-rootfs selected without backup, but stock backup is missing: {}",
                stock_mtd3.display()
            );
        }
        println!("[ok] stock mtd3 backup found: {}", stock_mtd3.display());
    }

    if has_install_daemon {
        if opts.mode == RunMode::Install
            && opts.libre_nibbles_bin.is_none()
            && opts.sepcamera_bin.is_none()
            && opts.config_toml.is_none()
        {
            bail!(
                "'pf11-root install' requires at least one of --libre-nibbles-bin, --sepcamera-bin, or --config-toml"
            );
        }
        if let Some(ref cfg) = opts.config_toml {
            let data = fs::read(cfg)
                .with_context(|| format!("reading --config-toml {}", cfg.display()))?;
            if data.is_empty() {
                bail!("--config-toml file is empty: {}", cfg.display());
            }
            println!(
                "[ok] config.toml readable: {} ({} B)",
                cfg.display(),
                data.len()
            );
        }
        if let Some(ref bin) = opts.libre_nibbles_bin {
            let data = fs::read(bin)
                .with_context(|| format!("reading --libre-nibbles-bin {}", bin.display()))?;
            validate_arm32_elf(&data, &bin.display().to_string(), LIBRE_NIBBLES_MAX_BYTES)?;
            println!(
                "[ok] libre-nibbles ARMv7 binary valid: {} ({} B)",
                bin.display(),
                data.len()
            );
        }
        if let Some(ref sep) = opts.sepcamera_bin {
            let data = fs::read(sep)
                .with_context(|| format!("reading --sepcamera-bin {}", sep.display()))?;
            validate_arm32_elf(&data, &sep.display().to_string(), SEPCAMERA_MAX_BYTES)?;
            println!(
                "[ok] sepcamera ARMv7 binary valid: {} ({} B)",
                sep.display(),
                data.len()
            );
        }
        if (opts.libre_nibbles_bin.is_some() || opts.sepcamera_bin.is_some()) && !has_backup {
            let stock_mtd4 = opts.backup_dir.join("mtd4_CUSFM.bin");
            if !stock_mtd4.exists() {
                bail!(
                    "install-daemon with --libre-nibbles-bin/--sepcamera-bin selected without backup, but stock backup is missing: {}",
                    stock_mtd4.display()
                );
            }
            println!("[ok] stock mtd4 backup found: {}", stock_mtd4.display());
        }
    }

    // 4. Interactive TTY check when prompts will be needed
    if has_wifi_ssh {
        let needs_prompt =
            !opts.skip_wan_confirm || opts.wifi_ssid.is_none() || opts.wifi_psk.is_none();
        let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) != 0 };
        if needs_prompt && !is_tty {
            bail!(
                "wifi-ssh requires interactive prompts (WAN confirm / SSID / PSK), but stdin is not a TTY; \
                 pass --wifi-ssid, PF11_WIFI_PSK (or --wifi-psk), and --skip-wan-confirm for non-interactive runs"
            );
        }
    }

    // 5. Docker daemon running check (whenever any selected phase needs Docker)
    let dropbear_cache_valid = ctx.dropbear_path.exists()
        && fs::read(&ctx.dropbear_path)
            .ok()
            .is_some_and(|b| validate_arm32_elf(&b, "cached dropbear", DROPBEAR_MAX_BYTES).is_ok());
    let need_dropbear = has_wifi_ssh || opts.phases.contains(&Phase::SerialInit);
    let host_key_path = opts.backup_dir.join("dropbear_ecdsa_host_key");
    let needs_docker = has_flash_rootfs
        || (has_install_daemon
            && (opts.libre_nibbles_bin.is_some() || opts.sepcamera_bin.is_some()))
        || (has_wifi_ssh && !host_key_path.exists())
        || (need_dropbear && !dropbear_cache_valid);

    if needs_docker {
        ensure_docker_available()
            .context("Docker daemon is not running (start OrbStack / Docker Desktop and retry)")?;
        println!("[ok] docker daemon is running");
    } else {
        println!("[info] docker daemon check skipped (not required for selected phases)");
    }

    // 6. SSH public key resolution & private-key / ssh-agent usability check
    if let Ok(keys) = resolve_ssh_pubkeys(opts.ssh_pubkey.as_deref()) {
        let count = keys.lines().filter(|l| !l.trim().is_empty()).count();
        println!("[ok] resolved {count} SSH public key(s)");
        if has_wifi_ssh {
            verify_ssh_private_key_available(&keys)?;
            println!("[ok] matching SSH private key available (ssh-agent or ~/.ssh/id_*)");
        }
        ctx.authorized_keys = keys;
    } else if has_wifi_ssh {
        return Err(resolve_ssh_pubkeys(opts.ssh_pubkey.as_deref()).unwrap_err());
    } else {
        println!("[warn] no SSH public key found (not required for selected phases)");
    }

    // 7. Cached static ARMv7 dropbear check / build
    if ctx.dropbear_path.exists() {
        let bytes = fs::read(&ctx.dropbear_path)
            .with_context(|| format!("reading {}", ctx.dropbear_path.display()))?;
        match validate_arm32_elf(&bytes, "cached dropbear", DROPBEAR_MAX_BYTES) {
            Ok(()) => {
                println!(
                    "[ok] cached dropbear: {} ({} B, md5={})",
                    ctx.dropbear_path.display(),
                    bytes.len(),
                    md5_hex(&bytes)
                );
            }
            Err(e) if need_dropbear => {
                println!("[warn] cached dropbear invalid ({e}); rebuilding in Docker...");
                build_dropbear_armv7(&ctx.dropbear_path)?;
            }
            Err(e) => {
                println!("[warn] cached dropbear invalid ({e})");
            }
        }
    } else if need_dropbear {
        println!("[info] dropbear not cached; building in Docker...");
        build_dropbear_armv7(&ctx.dropbear_path)?;
    } else {
        println!(
            "[info] dropbear cache not present at {} (not required for selected phases)",
            ctx.dropbear_path.display()
        );
    }

    // 8. Pre-generate per-unit ECDSA P-256 host key now (also verifies Docker can run alpine:3.20)
    if has_wifi_ssh {
        if host_key_path.exists() {
            println!(
                "[ok] existing per-unit host key: {}",
                host_key_path.display()
            );
        } else {
            generate_ecdsa_host_key(&host_key_path)?;
        }
    }

    // 9. Serial port detection, busy check (lsof), and non-blocking open test
    if opts.phases.iter().any(|p| p.needs_serial()) {
        let port = detect_serial_port(opts.port.as_deref())?;
        check_serial_port_ready(&port)?;
        println!("[ok] serial port ready & unused: {}", port.display());
        ctx.serial_port = Some(port);
    } else {
        println!("[info] serial port check skipped (no serial phases selected)");
    }

    Ok(())
}

fn ssh_key_finger_pair(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.split_whitespace();
    let ty = parts.next()?;
    let blob = parts.next()?;
    if ty.starts_with("ssh-") || ty.starts_with("ecdsa-") || ty.starts_with("sk-") {
        Some((ty, blob))
    } else {
        None
    }
}

fn authorized_keys_match_agent(authorized_keys: &str, agent_output: &str) -> bool {
    let auth_pairs: Vec<(&str, &str)> = authorized_keys
        .lines()
        .filter_map(ssh_key_finger_pair)
        .collect();
    if auth_pairs.is_empty() {
        return false;
    }
    agent_output
        .lines()
        .filter_map(ssh_key_finger_pair)
        .any(|p| auth_pairs.contains(&p))
}

fn verify_ssh_private_key_available(authorized_keys: &str) -> Result<()> {
    if command_exists("ssh-add") {
        if let Ok(out) = Command::new("ssh-add").arg("-L").output() {
            if out.status.success() {
                let agent_text = String::from_utf8_lossy(&out.stdout);
                if authorized_keys_match_agent(authorized_keys, &agent_text) {
                    return Ok(());
                }
            }
        }
    }

    if let Ok(home) = home_dir() {
        let ssh_dir = home.join(".ssh");
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            if ssh_dir.join(name).is_file() {
                return Ok(());
            }
        }
    }

    bail!(
        "no matching private key found in ssh-agent (`ssh-add -L`) or ~/.ssh/id_* for authorized_keys; \
         unlock your SSH agent (e.g. Bitwarden/keychain) or load the key with `ssh-add` before continuing"
    )
}

fn check_serial_port_ready(port: &Path) -> Result<()> {
    if command_exists("lsof") {
        if let Ok(out) = Command::new("lsof").arg(port).output() {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let holders: Vec<&str> = stdout.lines().skip(1).collect();
                if !holders.is_empty() {
                    bail!(
                        "serial port {} is currently in use by another process (close screen/picocom/etc. first):\n{}",
                        port.display(),
                        holders.join("\n")
                    );
                }
            }
        }
    }

    use std::os::unix::fs::OpenOptionsExt;
    let _f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(port)
        .with_context(|| {
            format!(
                "cannot open serial port {} (check permissions or USB cable)",
                port.display()
            )
        })?;
    Ok(())
}

fn ensure_serial<'a>(
    opts: &RunOptions,
    ctx: &'a mut RuntimeContext,
) -> Result<&'a mut SerialSession> {
    if ctx.serial.is_none() {
        let port = match ctx.serial_port.clone() {
            Some(p) => p,
            None => {
                let p = detect_serial_port(opts.port.as_deref())?;
                ctx.serial_port = Some(p.clone());
                p
            }
        };
        let log_path = opts.backup_dir.join("serial.log");
        if opts.quiet_uart {
            println!(
                "UART output suppressed (--quiet-uart); watch live log with:\n  tail -f \"{}\"",
                log_path.display()
            );
        } else {
            println!(
                "Streaming live UART output directly below (also logged to \"{}\")",
                log_path.display()
            );
        }
        let session = SerialSession::open(&port, &log_path, !opts.quiet_uart)?;
        ctx.serial = Some(session);
    }
    Ok(ctx.serial.as_mut().unwrap())
}

fn phase_serial_init(
    opts: &RunOptions,
    ctx: &mut RuntimeContext,
    state: &mut UnitState,
) -> Result<()> {
    let dropbear_md5 = if ctx.dropbear_path.exists() {
        fs::read(&ctx.dropbear_path).ok().map(|b| md5_hex(&b))
    } else {
        None
    };

    let serial = ensure_serial(opts, ctx)?;
    let uboot_printenv = serial.recover_and_ensure_linux_shell(
        Duration::from_secs(60),
        Duration::from_secs(opts.wait_power_timeout_secs),
        !opts.uboot_normal_boot,
    )?;
    println!("[ok] Linux shell ready");

    if let Some(ref env_text) = uboot_printenv {
        let env_path = opts.backup_dir.join("uboot_printenv.txt");
        fs::write(&env_path, format!("{env_text}\n"))
            .with_context(|| format!("writing {}", env_path.display()))?;
        println!("[ok] Saved U-Boot environment to {}", env_path.display());
    }

    // Complete idempotent virtual & flash filesystem bootstrap in strict dependency order
    // (works identically for both transient init=/bin/sh and normal rcS boots; `/` stays ro).
    serial.exec_checked(
        "mount -t proc proc /proc 2>/dev/null || true",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "mount -t sysfs sysfs /sys 2>/dev/null || true",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "grep -q ' /dev ' /proc/mounts || mount -t devtmpfs devtmpfs /dev 2>/dev/null || true",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "mkdir -p /dev/pts /dev/shm /tmp /var \
         && (grep -q ' /dev/pts ' /proc/mounts || mount -t devpts devpts /dev/pts) \
         && (grep -q ' /tmp ' /proc/mounts || mount -t tmpfs tmpfs /tmp) \
         && (grep -q ' /var ' /proc/mounts || mount -t tmpfs tmpfs /var) \
         && mkdir -p /var/lock /var/run /var/run/wpa_supplicant",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "echo /sbin/mdev > /proc/sys/kernel/hotplug 2>/dev/null || true; /sbin/mdev -s 2>/dev/null || true",
        Duration::from_secs(15),
    )?;
    serial.exec_checked(
        "grep -q ' /fm ' /proc/mounts || mount -t squashfs -o ro /dev/mtdblock4 /fm",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "grep -q ' /ext ' /proc/mounts || mount -t jffs2 /dev/mtdblock5 /ext",
        Duration::from_secs(10),
    )?;
    serial.exec_checked(
        "ifconfig lo 127.0.0.1 netmask 255.0.0.0 up 2>/dev/null || true; \
         export LD_LIBRARY_PATH=/sgsys/lib:/sgsys/custom/lib:$LD_LIBRARY_PATH; \
         export PATH=/sgsys/bin:/sgusr/bin:/sgsys/custom/bin:/sbin:/usr/sbin:/bin:/usr/bin",
        Duration::from_secs(10),
    )?;

    let mounts_text = serial.exec_checked("cat /proc/mounts", Duration::from_secs(10))?;
    validate_required_mounts(&mounts_text)
        .context("SAFETY ABORT: required filesystems are not properly mounted")?;
    println!("[ok] Virtual & flash filesystems mounted and verified (/proc, /sys, /dev/pts, /tmp, /var, /fm, /ext rw)");

    // Immediately silence kernel console spam & vendor apps before running /proc/mtd or df
    serial.exec(
        "echo 0 > /proc/sys/kernel/printk 2>/dev/null || true",
        Duration::from_secs(5),
    )?;
    serial.exec_checked("touch /ext/TotalDebug && sync", Duration::from_secs(10))?;
    serial.exec(
        "killall -9 daemon.sh sepcamera tuyaapp networksapp guide cmd_serverd hostapd udhcpd 2>/dev/null || true",
        Duration::from_secs(10),
    )?;
    println!("[ok] Vendor apps silenced (/ext/TotalDebug set)");

    // Validate /proc/mtd strictly
    let mtd_text = serial.exec_checked("cat /proc/mtd", Duration::from_secs(10))?;
    validate_pf11_mtd(&mtd_text)
        .context("SAFETY ABORT: /proc/mtd does not match PF11 16 MiB layout")?;
    println!("[ok] /proc/mtd matches exact PF11 6-partition layout (16 MiB)");

    // Check /ext free space (>= 300 KB unless dropbear already matches MD5)
    let dropbear_already_matches = if let Some(ref want) = dropbear_md5 {
        let out = serial.exec(
            "md5sum /ext/etc/dropbear 2>/dev/null || true",
            Duration::from_secs(10),
        )?;
        extract_md5_token(&out.body).as_deref() == Some(want.as_str())
    } else {
        false
    };

    if dropbear_already_matches {
        println!("[ok] /ext/etc/dropbear already matches local MD5; skipping free-space gate");
    } else {
        let df_out = serial.exec_checked("df -k /ext | tail -n 1", Duration::from_secs(10))?;
        let avail_kb = parse_df_avail_kb(&df_out)
            .with_context(|| format!("could not parse /ext free space from: {}", df_out.trim()))?;
        if avail_kb < 300 {
            bail!("insufficient free space on /ext: {avail_kb} KB available (need >= 300 KB)");
        }
        println!("[ok] /ext free space: {avail_kb} KB");
    }

    // Record device metadata
    let uname = serial
        .exec_checked("uname -a", Duration::from_secs(10))?
        .trim()
        .to_string();
    let devinfo = serial
        .exec(
            "cat /ext/devinfo.json 2>/dev/null || cat /ext/config/devinfo.json 2>/dev/null || true",
            Duration::from_secs(10),
        )?
        .body
        .trim()
        .to_string();
    let tuya_pid = serial
        .exec(
            "cat /ext/config/tuya_pid.ini 2>/dev/null || true",
            Duration::from_secs(10),
        )?
        .body
        .trim()
        .to_string();

    println!("[info] uname: {uname}");
    if !tuya_pid.is_empty() {
        println!("[info] tuya_pid.ini: {tuya_pid}");
    }

    state.uname = Some(uname);
    if !devinfo.is_empty() {
        state.devinfo_json = Some(devinfo.clone());
        let _ = fs::write(opts.backup_dir.join("devinfo.json"), format!("{devinfo}\n"));
    }
    if !tuya_pid.is_empty() {
        state.tuya_pid = Some(tuya_pid.clone());
        let _ = fs::write(
            opts.backup_dir.join("tuya_pid.ini"),
            format!("{tuya_pid}\n"),
        );
    }

    Ok(())
}

fn phase_wifi_ssh(
    opts: &RunOptions,
    ctx: &mut RuntimeContext,
    state: &mut UnitState,
) -> Result<()> {
    if ctx.authorized_keys.trim().is_empty() {
        ctx.authorized_keys = resolve_ssh_pubkeys(opts.ssh_pubkey.as_deref())?;
    }
    let dropbear_bytes = fs::read(&ctx.dropbear_path).with_context(|| {
        format!(
            "reading cached dropbear at {} (run preflight first)",
            ctx.dropbear_path.display()
        )
    })?;
    validate_arm32_elf(&dropbear_bytes, "dropbear", DROPBEAR_MAX_BYTES)?;

    // Ensure per-unit ECDSA P-256 host key exists
    let host_key_path = opts.backup_dir.join("dropbear_ecdsa_host_key");
    if !host_key_path.exists() {
        generate_ecdsa_host_key(&host_key_path)?;
    } else {
        println!(
            "[ok] reusing existing host key: {}",
            host_key_path.display()
        );
    }
    let host_key_bytes =
        fs::read(&host_key_path).with_context(|| format!("reading {}", host_key_path.display()))?;

    let serial = ensure_serial(opts, ctx)?;

    // Load AIC8800 Wi-Fi driver from / (skip aic_btusb.ko)
    let wlan_exists = serial
        .exec(
            "test -d /sys/class/net/wlan0 && echo YES || echo NO",
            Duration::from_secs(5),
        )?
        .body
        .contains("YES");

    if !wlan_exists {
        println!("[info] Loading AIC8800 Wi-Fi driver...");
        serial.exec_checked(
            "(cd / && /sgsys/custom/bin/wifi_power.sh on) && sleep 1 && insmod /sgsys/custom/ko/aic_load_fw.ko aicwf_dbg_level=1 && insmod /sgsys/custom/ko/aic8800_fdrv.ko aicwf_dbg_level=1",
            Duration::from_secs(30),
        )?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(out) = serial.exec(
                "test -d /sys/class/net/wlan0 && echo YES || echo NO",
                Duration::from_secs(5),
            ) {
                if out.body.contains("YES") {
                    ready = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !ready {
            bail!("wlan0 did not appear within 20s after loading AIC8800 modules");
        }
    }

    let mac_raw =
        serial.exec_checked("cat /sys/class/net/wlan0/address", Duration::from_secs(10))?;
    let mac = normalize_mac(&mac_raw)?;
    let slug = unit_slug_from_mac(&mac)?;
    state.mac = Some(mac.clone());
    if state.unit.is_empty() || state.unit == "default" {
        state.unit = slug.clone();
    }

    println!();
    println!("============================================================");
    println!("  DEVICE wlan0 MAC:  {}", mac.to_ascii_uppercase());
    println!("  Suggested unit id: {slug}");
    println!("============================================================");

    if state.mac.as_deref() == Some(mac.as_str())
        && state.completed_phases.iter().any(|p| p == "wifi-ssh")
    {
        println!("[ok] MAC already WAN-block confirmed in state.json; skipping prompt");
    } else if !opts.skip_wan_confirm {
        print!(
            "Block MAC {} from WAN/internet in UniFi before connecting Wi-Fi, then press Enter to continue...",
            mac.to_ascii_uppercase()
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
    }

    let authorized_keys = ctx.authorized_keys.clone();
    let serial = ensure_serial(opts, ctx)?;
    serial.exec_checked("mkdir -p /ext/etc", Duration::from_secs(10))?;

    // Reuse existing wpa_supplicant.conf on device if neither --wifi-ssid nor --wifi-psk was passed.
    let remote_wpa_exists = serial
        .exec(
            "test -s /ext/etc/wpa_supplicant.conf && echo YES || echo NO",
            Duration::from_secs(5),
        )?
        .body
        .contains("YES");

    let wpa_changed = if opts.wifi_ssid.is_none() && opts.wifi_psk.is_none() && remote_wpa_exists {
        println!("[ok] Reusing existing /ext/etc/wpa_supplicant.conf (no --wifi-ssid / --wifi-psk provided)");
        false
    } else {
        // Prompt for Wi-Fi SSID and masked PSK (never logged or saved!)
        let ssid = match &opts.wifi_ssid {
            Some(s) if !s.is_empty() => s.clone(),
            _ => {
                print!("Wi-Fi SSID: ");
                io::stdout().flush()?;
                let mut s = String::new();
                io::stdin().read_line(&mut s)?;
                let s = s.trim_end_matches(&['\r', '\n'][..]).to_string();
                if s.is_empty() {
                    bail!("Wi-Fi SSID cannot be empty");
                }
                s
            }
        };
        let psk = match &opts.wifi_psk {
            Some(p) => p.clone(),
            None => rpassword::prompt_password("Wi-Fi PSK (hidden): ")?,
        };
        if psk.is_empty() {
            bail!("Wi-Fi PSK cannot be empty");
        }

        let wpa_conf = render_wpa_supplicant_conf(&ssid, &psk);
        let serial = ensure_serial(opts, ctx)?;
        // Upload sensitive wpa_supplicant.conf via redacted base64 chunks
        serial.upload_file_chunked(
            wpa_conf.as_bytes(),
            "/ext/etc/wpa_supplicant.conf",
            "600",
            700,
            true,
        )?
    };

    let serial = ensure_serial(opts, ctx)?;
    // Upload authorized_keys
    let auth_changed = serial.upload_file_chunked(
        authorized_keys.as_bytes(),
        "/ext/etc/authorized_keys",
        "600",
        700,
        false,
    )?;
    // Upload per-unit ECDSA host key
    let host_key_changed = serial.upload_file_chunked(
        &host_key_bytes,
        "/ext/etc/dropbear_ecdsa_host_key",
        "600",
        700,
        false,
    )?;
    // Upload static ARMv7 dropbear (skips automatically if remote MD5 already matches)
    let dropbear_changed =
        serial.upload_file_chunked(&dropbear_bytes, "/ext/etc/dropbear", "755", 700, false)?;

    let any_file_changed = wpa_changed || auth_changed || host_key_changed || dropbear_changed;
    if any_file_changed {
        // Critical ownership fix for JFFS2 (often defaults to UID 1000)
        serial.exec_checked(
            "chown root:root /ext /ext/etc /ext/etc/authorized_keys /ext/etc/wpa_supplicant.conf /ext/etc/dropbear /ext/etc/dropbear_ecdsa_host_key \
             && chmod 755 /ext \
             && chmod 700 /ext/etc \
             && chmod 600 /ext/etc/authorized_keys /ext/etc/wpa_supplicant.conf /ext/etc/dropbear_ecdsa_host_key \
             && chmod 755 /ext/etc/dropbear \
             && sync",
            Duration::from_secs(15),
        )?;
        println!("[ok] /ext/etc ownership & permissions fixed (root:root)");
    } else {
        println!("[ok] /ext/etc Wi-Fi & SSH files already up to date (unchanged)");
    }

    // Check if Wi-Fi is already associated with a valid IPv4 address when config was unchanged
    let mut existing_ip = None;
    if !wpa_changed {
        let wpa_status = serial
            .exec(
                "/sgsys/custom/bin/wpa_cli -i wlan0 status 2>/dev/null || true",
                Duration::from_secs(5),
            )?
            .body;
        if wpa_status.contains("wpa_state=COMPLETED") {
            let ip_candidate = serial
                .exec(
                    "ifconfig wlan0 | awk '/inet addr:/{print $2}' | cut -d: -f2",
                    Duration::from_secs(5),
                )?
                .body
                .trim()
                .to_string();
            if ip_candidate.parse::<std::net::Ipv4Addr>().is_ok() {
                existing_ip = Some(ip_candidate);
            }
        }
    }

    let ip = if let Some(ip) = existing_ip {
        println!("[ok] Wi-Fi already connected (IP={ip}); skipping Wi-Fi restart");
        ip
    } else {
        // Clean stale Wi-Fi/AP/route state and associate (absolute paths so init=/bin/sh works without PATH)
        serial.exec_checked(
            "killall hostapd udhcpd wpa_supplicant udhcpc 2>/dev/null || true; rm -rf /var/run/wpa_supplicant/*; ifconfig wlan0 0.0.0.0 2>/dev/null || true; route del default dev eth0 2>/dev/null || true; mkdir -p /var/run/wpa_supplicant; ifconfig wlan0 up",
            Duration::from_secs(20),
        )?;
        serial.exec_checked(
            "rm -f /tmp/wpa_boot.log; (/sgsys/custom/bin/wpa_supplicant -i wlan0 -c /ext/etc/wpa_supplicant.conf -D nl80211 </dev/null >/tmp/wpa_boot.log 2>&1 &) ; sleep 1",
            Duration::from_secs(10),
        )?;

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut connected = false;
        while Instant::now() < deadline {
            let status = serial
                .exec(
                    "/sgsys/custom/bin/wpa_cli -i wlan0 status 2>/dev/null || true",
                    Duration::from_secs(5),
                )?
                .body;
            if status.contains("wpa_state=COMPLETED") {
                connected = true;
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !connected {
            let wpa_log = serial
                .exec(
                    "cat /tmp/wpa_boot.log 2>/dev/null || true",
                    Duration::from_secs(5),
                )
                .map(|o| o.body)
                .unwrap_or_else(|e| format!("<failed to read /tmp/wpa_boot.log: {e}>"));
            let wpa_status = serial
                .exec(
                    "/sgsys/custom/bin/wpa_cli -i wlan0 status 2>/dev/null || true",
                    Duration::from_secs(5),
                )
                .map(|o| o.body)
                .unwrap_or_else(|e| format!("<failed to read wpa_cli status: {e}>"));
            let scan_results = serial
                .exec(
                    "/sgsys/custom/bin/wpa_cli -i wlan0 scan_results 2>/dev/null || true",
                    Duration::from_secs(5),
                )
                .map(|o| o.body)
                .unwrap_or_else(|e| format!("<failed to read wpa_cli scan_results: {e}>"));
            bail!(
                "wpa_supplicant did not reach COMPLETED state within 30s\n\
                 --- /tmp/wpa_boot.log ---\n{}\n\
                 --- wpa_cli status ---\n{}\n\
                 --- wpa_cli scan_results ---\n{}",
                wpa_log.trim(),
                wpa_status.trim(),
                scan_results.trim()
            );
        }

        let iw_out = serial
            .exec(
                "/sgsys/custom/bin/iwconfig wlan0 2>/dev/null || true",
                Duration::from_secs(5),
            )?
            .body;
        let sig = parse_iwconfig(&iw_out);
        match sig.rssi_dbm {
            Some(rssi) => {
                println!(
                    "[ok] Wi-Fi connected (RSSI={rssi} dBm, rate={})",
                    sig.bit_rate.as_deref().unwrap_or("unknown")
                );
                if rssi < -82 {
                    println!(
                        "[WARN] Very weak Wi-Fi signal ({rssi} dBm)! Verify the U.FL antenna is firmly attached."
                    );
                }
            }
            None => println!("[ok] Wi-Fi connected (RSSI unavailable)"),
        }

        // Acquire IPv4 via DHCP
        let dhcp_out = serial.exec(
            "killall udhcpc 2>/dev/null || true; udhcpc -i wlan0 -s /etc/init.d/udhcpc.script -n -q -T 3 -t 5",
            Duration::from_secs(25),
        )?;
        if dhcp_out.exit_code != 0 {
            let ifconfig_out = serial
                .exec("ifconfig wlan0 2>/dev/null || true", Duration::from_secs(5))
                .map(|o| o.body)
                .unwrap_or_default();
            let wpa_status = serial
                .exec(
                    "/sgsys/custom/bin/wpa_cli -i wlan0 status 2>/dev/null || true",
                    Duration::from_secs(5),
                )
                .map(|o| o.body)
                .unwrap_or_default();
            bail!(
                "udhcpc failed on wlan0 (rc={}):\n{}\n\
                 --- ifconfig wlan0 ---\n{}\n\
                 --- wpa_cli status ---\n{}",
                dhcp_out.exit_code,
                dhcp_out.body.trim(),
                ifconfig_out.trim(),
                wpa_status.trim()
            );
        }
        let ip_out = serial.exec_checked(
            "ifconfig wlan0 | awk '/inet addr:/{print $2}' | cut -d: -f2",
            Duration::from_secs(10),
        )?;
        let ip = ip_out.trim().to_string();
        if ip.is_empty() || ip.parse::<std::net::Ipv4Addr>().is_err() {
            let ifconfig_out = serial
                .exec("ifconfig wlan0 2>/dev/null || true", Duration::from_secs(5))
                .map(|o| o.body)
                .unwrap_or_default();
            let wpa_status = serial
                .exec(
                    "/sgsys/custom/bin/wpa_cli -i wlan0 status 2>/dev/null || true",
                    Duration::from_secs(5),
                )
                .map(|o| o.body)
                .unwrap_or_default();
            bail!(
                "failed to obtain valid IPv4 address on wlan0 (got: {ip:?})\n\
                 --- ifconfig wlan0 ---\n{}\n\
                 --- wpa_cli status ---\n{}",
                ifconfig_out.trim(),
                wpa_status.trim()
            );
        }
        println!("[ok] wlan0 IPv4: {ip}");
        ip
    };

    state.ip = Some(ip.clone());
    state.save(&opts.backup_dir)?;

    // Start Dropbear on 22 + 2222 unless files are unchanged and both ports are already listening
    let mut dropbear_running = false;
    if !dropbear_changed && !host_key_changed && !auth_changed {
        let netstat_out = serial
            .exec("netstat -lnt 2>/dev/null || true", Duration::from_secs(5))?
            .body;
        if netstat_out.contains(":22 ") && netstat_out.contains(":2222 ") {
            dropbear_running = true;
        }
    }

    if dropbear_running {
        println!("[ok] Dropbear already listening on :22 and :2222; skipping restart");
    } else {
        serial.exec_checked(
            "killall dropbear 2>/dev/null || true; /ext/etc/dropbear -s -g -p 22 -p 2222 -r /ext/etc/dropbear_ecdsa_host_key -D /ext/etc",
            Duration::from_secs(10),
        )?;
    }

    let ssh = SshClient::new(ip.clone(), opts.ssh_port);
    ssh.wait_for_ssh(Duration::from_secs(15))?;
    let id_out = ssh.exec("id")?;
    println!(
        "[ok] SSH verified ({}:{}): {}",
        ip,
        opts.ssh_port,
        id_out.trim()
    );
    Ok(())
}

fn require_ssh(opts: &RunOptions, state: &UnitState) -> Result<SshClient> {
    let host = opts
        .ssh_host
        .clone()
        .or_else(|| state.ip.clone())
        .context("target IP unknown; pass --ssh-host <ip> or run wifi-ssh first")?;
    Ok(SshClient::new(host, opts.ssh_port))
}

fn phase_backup(opts: &RunOptions, state: &mut UnitState) -> Result<()> {
    let ssh = require_ssh(opts, state)?;
    let mut entries = Vec::with_capacity(PF11_MTD_LAYOUT.len());

    // Fetch remote MD5 sums for mtd0..mtd5
    let remote_md5s_raw =
        ssh.exec("md5sum /dev/mtd0 /dev/mtd1 /dev/mtd2 /dev/mtd3 /dev/mtd4 /dev/mtd5")?;
    let mut remote_md5s = std::collections::BTreeMap::new();
    for line in remote_md5s_raw.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(dev)) = (parts.next(), parts.next()) {
            if hash.len() == 32 {
                remote_md5s.insert(dev.to_string(), hash.to_ascii_lowercase());
            }
        }
    }

    for spec in PF11_MTD_LAYOUT {
        let dev = format!("/dev/mtd{}", spec.index);
        let dest = opts.backup_dir.join(spec.filename);
        let remote_md5 = remote_md5s
            .get(&dev)
            .with_context(|| format!("missing remote md5sum for {dev}"))?
            .clone();

        // Never overwrite existing verified stock backups (mtd0..mtd4) unless --force-backup
        let reuse_existing = !spec.live_snapshot && dest.exists() && !opts.force_backup;
        if reuse_existing {
            let existing = fs::read(&dest)?;
            if existing.len() as u64 == spec.size {
                let md5 = md5_hex(&existing);
                let sha = sha256_hex(&existing);
                println!(
                    "[warn] Preserving existing stock {} ({} B, md5={md5}); pass --force-backup to overwrite",
                    dest.display(),
                    existing.len()
                );
                state.mtd_md5.insert(spec.filename.to_string(), md5.clone());
                state
                    .mtd_sha256
                    .insert(spec.filename.to_string(), sha.clone());
                entries.push(BackupManifestEntry {
                    index: spec.index,
                    name: spec.name.to_string(),
                    filename: spec.filename.to_string(),
                    size_bytes: spec.size,
                    md5,
                    sha256: sha,
                    live_snapshot: spec.live_snapshot,
                });
                continue;
            }
            println!(
                "[warn] Existing {} has wrong size ({} != {}); re-dumping",
                dest.display(),
                existing.len(),
                spec.size
            );
        }

        print!(
            "[backup] Dumping {dev} ({}) -> {} ... ",
            spec.name, spec.filename
        );
        io::stdout().flush()?;
        let written = ssh.download_to_file(&dev, &dest)?;
        if written != spec.size {
            bail!(
                "size mismatch on {}: expected {} bytes, got {} bytes",
                spec.filename,
                spec.size,
                written
            );
        }

        let bytes = fs::read(&dest)?;
        let local_md5 = md5_hex(&bytes);
        let local_sha256 = sha256_hex(&bytes);

        if spec.live_snapshot {
            println!("OK ({written} B, live JFFS2 md5={local_md5})");
        } else if local_md5 != remote_md5 {
            bail!(
                "MD5 mismatch on {}: local={local_md5}, remote={remote_md5}",
                spec.filename
            );
        } else {
            println!("OK ({written} B, md5={local_md5} verified)");
        }

        state
            .mtd_md5
            .insert(spec.filename.to_string(), local_md5.clone());
        state
            .mtd_sha256
            .insert(spec.filename.to_string(), local_sha256.clone());
        entries.push(BackupManifestEntry {
            index: spec.index,
            name: spec.name.to_string(),
            filename: spec.filename.to_string(),
            size_bytes: written,
            md5: local_md5,
            sha256: local_sha256,
            live_snapshot: spec.live_snapshot,
        });
    }

    let manifest = BackupManifest {
        unit: state.unit.clone(),
        mac: state.mac.clone(),
        ip: state.ip.clone().or_else(|| opts.ssh_host.clone()),
        uname: state.uname.clone(),
        tuya_pid: state.tuya_pid.clone(),
        created_at_unix: now_unix(),
        partitions: entries,
    };
    write_backup_metadata(&opts.backup_dir, &manifest)?;
    println!(
        "[ok] Wrote {} and {}",
        opts.backup_dir.join("SHA256SUMS").display(),
        opts.backup_dir.join("MANIFEST.json").display()
    );
    Ok(())
}

fn phase_configure(opts: &RunOptions, state: &mut UnitState) -> Result<()> {
    let ssh = require_ssh(opts, state)?;
    let mut any_changed = false;

    // 1. base_network_cfg.ini -> rtsp_enable=1
    ssh.exec(
        "if [ -f /ext/config/base_network_cfg.ini ] && [ ! -f /ext/config/base_network_cfg.ini.orig ]; then cp /ext/config/base_network_cfg.ini /ext/config/base_network_cfg.ini.orig; fi",
    )?;
    let (ok, net_cfg_raw) =
        ssh.exec_allow_fail("cat /ext/config/base_network_cfg.ini 2>/dev/null")?;
    let patched_net = if ok {
        patch_base_network_cfg_ini(&net_cfg_raw)
    } else {
        patch_base_network_cfg_ini("[base_info]\nrtsp_port=554\n")
    };
    let net_changed = ssh.upload_bytes_if_changed(
        patched_net.as_bytes(),
        "/ext/config/base_network_cfg.ini",
        "644",
    )?;
    any_changed |= net_changed;
    println!(
        "[ok] /ext/config/base_network_cfg.ini {} (rtsp_enable=1)",
        if net_changed {
            "updated"
        } else {
            "already up to date (unchanged)"
        }
    );

    // 2. serial_com_cfg.json -> detach sepcamera from /dev/ttyS2 unless --keep-sepcam-uart
    if opts.keep_sepcam_uart {
        println!("[info] Keeping /ext/config/serial_com_cfg.json unchanged (--keep-sepcam-uart)");
    } else {
        ssh.exec(
            "if [ -f /ext/config/serial_com_cfg.json ] && [ ! -f /ext/config/serial_com_cfg.json.bak ]; then cp /ext/config/serial_com_cfg.json /ext/config/serial_com_cfg.json.bak; fi",
        )?;
        let ser_changed = ssh.upload_bytes_if_changed(
            format!("{SERIAL_COM_CFG_DETACHED}\n").as_bytes(),
            "/ext/config/serial_com_cfg.json",
            "644",
        )?;
        any_changed |= ser_changed;
        println!(
            "[ok] /ext/config/serial_com_cfg.json {} (detached from /dev/ttyS2)",
            if ser_changed {
                "updated"
            } else {
                "already up to date (unchanged)"
            }
        );
    }

    // 3. human_detect_cfg.json -> "Enable":1
    ssh.exec(
        "if [ -f /ext/config/human_detect_cfg.json ] && [ ! -f /ext/config/human_detect_cfg.json.orig ]; then cp /ext/config/human_detect_cfg.json /ext/config/human_detect_cfg.json.orig; fi",
    )?;
    let (hd_ok, hd_raw) =
        ssh.exec_allow_fail("cat /ext/config/human_detect_cfg.json 2>/dev/null")?;
    let hd_payload = if hd_ok && !hd_raw.trim().is_empty() {
        patch_human_detect_cfg_json(&hd_raw)?
    } else {
        "{\n  \"Enable\": 1\n}\n".to_string()
    };
    let hd_changed = ssh.upload_bytes_if_changed(
        hd_payload.as_bytes(),
        "/ext/config/human_detect_cfg.json",
        "644",
    )?;
    any_changed |= hd_changed;
    println!(
        "[ok] /ext/config/human_detect_cfg.json {} (\"Enable\":1)",
        if hd_changed {
            "updated"
        } else {
            "already up to date (unchanged)"
        }
    );

    // 4. Install boot.sh and wifi_watchdog.sh
    ssh.exec("mkdir -p /ext/etc /ext/etc/libre-nibbles")?;
    let boot_changed =
        ssh.upload_bytes_if_changed(render_boot_sh().as_bytes(), "/ext/etc/boot.sh", "755")?;
    let watchdog_changed = ssh.upload_bytes_if_changed(
        WIFI_WATCHDOG_SH.as_bytes(),
        "/ext/etc/wifi_watchdog.sh",
        "755",
    )?;
    any_changed |= boot_changed || watchdog_changed;

    let (total_debug_exists, _) = ssh.exec_allow_fail("test -e /ext/TotalDebug")?;
    println!(
        "[ok] /ext/etc/boot.sh {}",
        if boot_changed {
            "updated"
        } else {
            "already up to date (unchanged)"
        }
    );
    println!(
        "[ok] /ext/etc/wifi_watchdog.sh {}",
        if watchdog_changed {
            "updated"
        } else {
            "already up to date (unchanged)"
        }
    );

    ssh.exec("sh -n /ext/etc/boot.sh && sh -n /ext/etc/wifi_watchdog.sh")?;
    if any_changed || !total_debug_exists {
        ssh.exec(
            "chown root:root /ext/etc/boot.sh /ext/etc/wifi_watchdog.sh && chmod 755 /ext/etc/boot.sh /ext/etc/wifi_watchdog.sh && touch /ext/TotalDebug && sync",
        )?;
        println!("[ok] Applied permissions, /ext/TotalDebug, and synced flash");
    } else {
        println!("[ok] Syntax check passed; no /ext writes needed");
    }
    Ok(())
}

fn phase_flash_rootfs(
    opts: &RunOptions,
    ctx: &mut RuntimeContext,
    state: &mut UnitState,
) -> Result<()> {
    let ssh = require_ssh(opts, state)?;
    let (rc_ok, live_rcs) = ssh.exec_allow_fail("cat /etc/init.d/rcS 2>/dev/null")?;
    if rc_ok && live_rcs.contains("/ext/etc/boot.sh") && !opts.force_flash_rootfs {
        println!(
            "[ok] Live /etc/init.d/rcS already contains /ext/etc/boot.sh hook; skipping flash (pass --force-flash-rootfs to override)"
        );
        return Ok(());
    }

    let stock_mtd3 = opts.backup_dir.join("mtd3_ROOTFS.bin");
    let out_mtd3 = opts.backup_dir.join("mtd3_ROOTFS_patched.sqsh");

    if !stock_mtd3.exists() {
        bail!(
            "stock backup missing: {} (run 'backup' phase first)",
            stock_mtd3.display()
        );
    }

    match repack_mtd3_rootfs(&stock_mtd3, &out_mtd3, opts.force_flash_rootfs)? {
        RootfsRepackResult::AlreadyPatched => {
            println!(
                "[ok] {} already contains /ext/etc/boot.sh hook; skipping flash (pass --force-flash-rootfs to override)",
                stock_mtd3.display()
            );
            return Ok(());
        }
        RootfsRepackResult::Patched { size, diff } => {
            println!(
                "[ok] Repacked patched mtd3 ({size} bytes) -> {}",
                out_mtd3.display()
            );
            if !diff.trim().is_empty() {
                println!("--- rcS diff ---\n{diff}----------------");
            }
        }
    }

    let bytes = fs::read(&out_mtd3)?;
    let local_md5 = md5_hex(&bytes);
    let blocks = bytes.len() / 4096;

    // Skip flashing if /dev/mtd3 already matches the patched image (e.g. flashed before reboot).
    if !opts.force_flash_rootfs {
        let (ok, existing_raw) = ssh.exec_allow_fail(&format!(
            "dd if=/dev/mtd3 bs=4096 count={blocks} 2>/dev/null | md5sum"
        ))?;
        if ok && extract_md5_token(&existing_raw).as_deref() == Some(local_md5.as_str()) {
            println!(
                "[ok] /dev/mtd3 already matches patched image (md5={local_md5}); skipping flash (reboot pending)"
            );
            state.patched_mtd3_md5 = Some(local_md5);
            ctx.flashed_in_this_run = true;
            return Ok(());
        }
    }

    let free_kb = check_remote_free_ram_kb(&ssh, 10_240)?;
    println!("[ok] Device free RAM: {free_kb} KB (>= 10240 KB required for mtd3)");

    let flash_res: Result<()> = (|| {
        println!(
            "[upload] Uploading {} ({} B, md5={local_md5}) -> /tmp/mtd3_new.sqsh",
            out_mtd3.display(),
            bytes.len()
        );
        ssh.upload_bytes(&bytes, "/tmp/mtd3_new.sqsh", "644")?;

        let remote_md5 = ssh.remote_md5("/tmp/mtd3_new.sqsh")?;
        if remote_md5 != local_md5 {
            bail!("uploaded mtd3 MD5 mismatch: local={local_md5}, remote={remote_md5}");
        }

        println!("[flash] Flashing /dev/mtd3 via flashcp -v...");
        let flash_out = ssh.exec("flashcp -v /tmp/mtd3_new.sqsh /dev/mtd3")?;
        println!("{}", flash_out.trim());

        println!("[verify] Reading back {blocks} x 4096B blocks from /dev/mtd3...");
        let readback_raw = ssh.exec(&format!(
            "dd if=/dev/mtd3 bs=4096 count={blocks} 2>/dev/null | md5sum"
        ))?;
        let readback_md5 = extract_md5_token(&readback_raw)
            .with_context(|| format!("could not parse readback md5sum: {}", readback_raw.trim()))?;
        if readback_md5 != local_md5 {
            bail!(
                "CRITICAL: /dev/mtd3 readback MD5 mismatch! expected={local_md5}, got={readback_md5} (DO NOT REBOOT until resolved!)"
            );
        }
        Ok(())
    })();

    if let Err(e) = flash_res {
        let _ = ssh.exec_allow_fail("rm -f /tmp/mtd3_new.sqsh");
        return Err(e);
    }

    ssh.exec("rm -f /tmp/mtd3_new.sqsh && sync")?;
    state.patched_mtd3_md5 = Some(local_md5.clone());
    ctx.flashed_in_this_run = true;
    println!("[ok] /dev/mtd3 flashed and readback MD5 verified: {local_md5}");
    Ok(())
}

fn cusfm_output_filename(opts: &RunOptions) -> &'static str {
    if opts.libre_nibbles_bin.is_some() {
        "mtd4_CUSFM_libre_nibbles.sqsh"
    } else {
        "mtd4_CUSFM_custom.sqsh"
    }
}

fn phase_install_daemon(
    opts: &RunOptions,
    ctx: &mut RuntimeContext,
    state: &mut UnitState,
) -> Result<()> {
    if opts.libre_nibbles_bin.is_none()
        && opts.sepcamera_bin.is_none()
        && opts.config_toml.is_none()
    {
        println!("Skipping install-daemon (pass --libre-nibbles-bin, --sepcamera-bin, and/or --config-toml)");
        return Ok(());
    }

    let ssh = require_ssh(opts, state)?;
    let mut config_changed = false;

    if let Some(ref cfg_path) = opts.config_toml {
        let cfg_bytes =
            fs::read(cfg_path).with_context(|| format!("reading config {}", cfg_path.display()))?;
        ssh.exec("mkdir -p /ext/etc/libre-nibbles")?;
        config_changed =
            ssh.upload_bytes_if_changed(&cfg_bytes, "/ext/etc/libre-nibbles/config.toml", "600")?;
        if config_changed {
            ssh.exec("chown root:root /ext/etc/libre-nibbles/config.toml && chmod 600 /ext/etc/libre-nibbles/config.toml && sync")?;
            println!(
                "[ok] Updated {} -> /ext/etc/libre-nibbles/config.toml (600)",
                cfg_path.display()
            );
        } else {
            println!("[ok] /ext/etc/libre-nibbles/config.toml already up to date (unchanged)");
        }
    }

    if opts.libre_nibbles_bin.is_some() || opts.sepcamera_bin.is_some() {
        let want_ln_md5 = match opts.libre_nibbles_bin {
            Some(ref p) => {
                let data = fs::read(p).with_context(|| format!("reading {}", p.display()))?;
                validate_arm32_elf(&data, &p.display().to_string(), LIBRE_NIBBLES_MAX_BYTES)?;
                Some(md5_hex(&data))
            }
            None => None,
        };
        let want_sec_md5 = match opts.sepcamera_bin {
            Some(ref p) => {
                let data = fs::read(p).with_context(|| format!("reading {}", p.display()))?;
                validate_arm32_elf(&data, &p.display().to_string(), SEPCAMERA_MAX_BYTES)?;
                Some(md5_hex(&data))
            }
            None => None,
        };

        // Idempotency check BEFORE Docker repack & flash.
        if !opts.force_flash_cusfm {
            let (cloud_stripped, _) = ssh.exec_allow_fail(
                "! [ -e /fm/usr/bin/tuyaapp ] && ! [ -e /fm/usr/bin/networksapp ] && ! [ -e /fm/usr/bin/p2papp ] && ! [ -e /fm/system/bin/guide ]",
            )?;
            let ln_matches = match want_ln_md5 {
                Some(ref want) => {
                    ssh.remote_md5_optional("/fm/usr/bin/libre-nibbles")?
                        .as_deref()
                        == Some(want.as_str())
                }
                None => true,
            };
            let sec_matches = match want_sec_md5 {
                Some(ref want) => {
                    ssh.remote_md5_optional("/fm/usr/bin/sepcamera")?.as_deref()
                        == Some(want.as_str())
                }
                None => true,
            };

            if cloud_stripped && ln_matches && sec_matches {
                println!(
                    "[ok] Live /fm (mtd4) already matches target binaries with vendor cloud apps stripped; skipping mtd4 repack & flash (pass --force-flash-cusfm to override)"
                );
                if config_changed {
                    let (_, ps_out) = ssh.exec_allow_fail("ps 2>/dev/null || ps w 2>/dev/null")?;
                    if ps_out.lines().any(|l| l.contains("libre-nibbles")) {
                        println!(
                            "[info] Restarting libre-nibbles to pick up updated config.toml..."
                        );
                        let _ = ssh.exec_allow_fail("killall libre-nibbles 2>/dev/null || true");
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
                if opts.libre_nibbles_bin.is_some() || opts.config_toml.is_some() {
                    state.install_daemon_ran = true;
                    state.save(&opts.backup_dir)?;
                }
                return Ok(());
            }
        }

        // Safety interlocks: never flash cloud-stripped mtd4 unless mtd3 & /ext/etc can boot SSH
        let live_rcs = ssh.exec("cat /etc/init.d/rcS")?;
        if !live_rcs.contains("/ext/etc/boot.sh") {
            bail!(
                "SAFETY ABORT: live /etc/init.d/rcS does not contain /ext/etc/boot.sh; \
                 refusing to flash cloud-stripped mtd4 (run 'flash-rootfs' first)"
            );
        }
        ssh.exec(
            "for f in /ext/etc/boot.sh /ext/etc/wifi_watchdog.sh /ext/etc/dropbear /ext/etc/dropbear_ecdsa_host_key /ext/etc/authorized_keys; do \
                [ -e \"$f\" ] || { echo \"MISSING: $f\"; exit 1; }; \
             done && sh -n /ext/etc/boot.sh && sh -n /ext/etc/wifi_watchdog.sh",
        )
        .context(
            "SAFETY ABORT: /ext/etc boot prerequisites missing or failed sh -n; refusing to flash mtd4",
        )?;
        println!("[ok] Safety interlocks passed (rcS hook + /ext/etc files + sh -n)");

        // flash-mtd4.sh ends with `/sbin/reboot` (without `-f`), which requires real BusyBox init
        // (`/linuxrc`) as pid 1 rather than a transient `init=/bin/sh` shell.
        let pid1_raw = ssh.exec("cat /proc/1/cmdline")?;
        let pid1_cmdline = format_proc_cmdline(&pid1_raw);
        if is_pid1_init_sh(&pid1_cmdline) {
            println!(
                "[info] Device is still in transient init=/bin/sh (pid 1); rebooting cleanly into patched mtd3 first to verify boot hook and activate /linuxrc before flashing mtd4..."
            );
            let prev_uptime = read_remote_uptime_secs(&ssh);
            let _ =
                ssh.exec_allow_fail("sync; (sleep 1; reboot -f) </dev/null >/dev/null 2>&1 & true");
            ssh.close_control_master();
            std::thread::sleep(Duration::from_secs(8));
            ssh.wait_for_ssh(Duration::from_secs(90))?;
            if let Some(prev) = prev_uptime {
                wait_for_uptime_reset(&ssh, prev, Duration::from_secs(90))?;
            }
            let new_pid1_raw = ssh.exec("cat /proc/1/cmdline")?;
            let new_pid1_cmdline = format_proc_cmdline(&new_pid1_raw);
            if is_pid1_init_sh(&new_pid1_cmdline) || !is_pid1_real_init(&new_pid1_cmdline) {
                bail!(
                    "SAFETY ABORT: expected pid 1 to be /linuxrc or init after reboot, got: {new_pid1_cmdline:?}"
                );
            }
            println!("[ok] Rebooted into patched mtd3; pid 1 is now '{new_pid1_cmdline}'");
        }

        let stock_mtd4 = opts.backup_dir.join("mtd4_CUSFM.bin");
        let out_mtd4 = opts.backup_dir.join(cusfm_output_filename(opts));
        let size = repack_mtd4_cusfm(
            &stock_mtd4,
            opts.libre_nibbles_bin.as_deref(),
            opts.sepcamera_bin.as_deref(),
            &out_mtd4,
        )?;
        let bytes = fs::read(&out_mtd4)?;
        let local_md5 = md5_hex(&bytes);
        let blocks = bytes.len() / 4096;
        println!(
            "[ok] Repacked mtd4 ({size} B, md5={local_md5}) -> {}",
            out_mtd4.display()
        );

        // Double-check /dev/mtd4 directly in case the exact SquashFS was already flashed prior to reboot.
        if !opts.force_flash_cusfm && blocks > 0 {
            let (ok, existing_raw) = ssh.exec_allow_fail(&format!(
                "dd if=/dev/mtd4 bs=4096 count={blocks} 2>/dev/null | md5sum"
            ))?;
            if ok && extract_md5_token(&existing_raw).as_deref() == Some(local_md5.as_str()) {
                println!(
                    "[ok] /dev/mtd4 already matches repacked image (md5={local_md5}); skipping flash (reboot pending)"
                );
                state.patched_mtd4_md5 = Some(local_md5);
                state.install_daemon_ran =
                    opts.libre_nibbles_bin.is_some() || opts.config_toml.is_some();
                ctx.flashed_in_this_run = true;
                state.save(&opts.backup_dir)?;
                return Ok(());
            }
        }

        let free_kb = check_remote_free_ram_kb(&ssh, 20_480)?;
        println!("[ok] Device free RAM: {free_kb} KB (>= 20480 KB required for mtd4)");

        let stage_res: Result<()> = (|| {
            ssh.upload_bytes(&bytes, "/tmp/mtd4_new.sqsh", "644")?;
            let remote_md5 = ssh.remote_md5("/tmp/mtd4_new.sqsh")?;
            if remote_md5 != local_md5 {
                bail!("uploaded mtd4 MD5 mismatch: local={local_md5}, remote={remote_md5}");
            }
            ssh.upload_bytes(FLASH_MTD4_SH.as_bytes(), "/tmp/flash-mtd4.sh", "755")?;
            ssh.exec("sh -n /tmp/flash-mtd4.sh")?;
            Ok(())
        })();
        if let Err(e) = stage_res {
            let _ = ssh.exec_allow_fail("rm -f /tmp/mtd4_new.sqsh /tmp/flash-mtd4.sh");
            return Err(e);
        }

        state.pre_reboot_uptime_secs = read_remote_uptime_secs(&ssh);
        if let Some(u) = state.pre_reboot_uptime_secs {
            println!("[info] Recorded pre-reboot uptime: {u:.1}s");
        }

        println!("[flash] Launching /tmp/flash-mtd4.sh detached (unmounts /fm, flashes mtd4, auto-reboots)...");
        // Note: PF11 BusyBox has no setsid/nohup applets; subshell with closed stdio detaches cleanly.
        let _ = ssh.exec_allow_fail(&format!(
            "(/tmp/flash-mtd4.sh /tmp/mtd4_new.sqsh {local_md5} </dev/null >/dev/null 2>&1 &) ; sleep 1"
        ));
        ssh.close_control_master();
        // Wait for flash-mtd4.sh to stop Wi-Fi/dropbear and finish flashing + rebooting (~25s+)
        println!("[info] Waiting 20s for mtd4 flash & reboot to begin...");
        std::thread::sleep(Duration::from_secs(20));
        ctx.flashed_in_this_run = true;
        state.patched_mtd4_md5 = Some(local_md5);
        state.install_daemon_ran = opts.libre_nibbles_bin.is_some() || opts.config_toml.is_some();
        state.reboot_triggered = true;
        state.save(&opts.backup_dir)?;
        println!("[ok] flash-mtd4.sh launched; device will reboot automatically");
    } else {
        state.install_daemon_ran = true;
        state.save(&opts.backup_dir)?;
    }

    Ok(())
}

fn phase_verify(opts: &RunOptions, ctx: &mut RuntimeContext, state: &mut UnitState) -> Result<()> {
    let ssh = require_ssh(opts, state)?;

    if opts.no_reboot {
        println!("[info] Reboot disabled (--no-reboot)");
    } else if state.reboot_triggered {
        println!("[info] Reboot already triggered; waiting for device to return...");
    } else {
        let mut pid1_is_init_sh = false;
        if !opts.force_reboot && !ctx.flashed_in_this_run {
            if let Ok((true, pid1_raw)) = ssh.exec_allow_fail("cat /proc/1/cmdline 2>/dev/null") {
                pid1_is_init_sh = is_pid1_init_sh(&format_proc_cmdline(&pid1_raw));
            }
        }
        let needs_reboot = opts.force_reboot || ctx.flashed_in_this_run || pid1_is_init_sh;
        if needs_reboot {
            state.pre_reboot_uptime_secs = read_remote_uptime_secs(&ssh);
            if let Some(u) = state.pre_reboot_uptime_secs {
                println!("[info] Recorded pre-reboot uptime: {u:.1}s");
            }
            println!("[info] Triggering clean reboot...");
            let _ =
                ssh.exec_allow_fail("sync; (sleep 1; reboot -f) </dev/null >/dev/null 2>&1 & true");
            ssh.close_control_master();
            state.reboot_triggered = true;
            state.save(&opts.backup_dir)?;
            std::thread::sleep(Duration::from_secs(8));
        } else {
            println!(
                "[ok] No flash occurred in this run and pid 1 is real init; skipping redundant reboot (pass --force-reboot to force)"
            );
        }
    }

    let ssh_wait_secs = if state.reboot_triggered { 180 } else { 90 };
    println!(
        "[info] Waiting up to {ssh_wait_secs}s for SSH at {}:{}...",
        ssh.host, ssh.port
    );
    ssh.wait_for_ssh(Duration::from_secs(ssh_wait_secs))?;

    let current_uptime = if let Some(prev_uptime) = state.pre_reboot_uptime_secs {
        Some(wait_for_uptime_reset(
            &ssh,
            prev_uptime,
            Duration::from_secs(90),
        )?)
    } else {
        read_remote_uptime_secs(&ssh)
    };

    if opts.verify_mode == VerifyMode::RootOnly {
        return verify_root_only(opts, &ssh, state, current_uptime);
    }

    verify_full(ctx, &ssh, state, current_uptime)
}

fn verify_root_only(
    opts: &RunOptions,
    ssh: &SshClient,
    state: &mut UnitState,
    current_uptime: Option<f64>,
) -> Result<()> {
    let mut checks: Vec<(&str, bool, String)> = Vec::new();
    let mut all_ok = true;

    // 1. SSH root check
    let id_out = ssh.exec("id")?;
    let ssh_ok = id_out.contains("uid=0(root)");
    checks.push(("SSH root login", ssh_ok, id_out.trim().to_string()));
    all_ok &= ssh_ok;

    // 2. System uptime + real init (pid 1 is /linuxrc or init, not /bin/sh)
    let pid1_raw = ssh
        .exec_allow_fail("cat /proc/1/cmdline 2>/dev/null || true")
        .map(|(_, s)| s)
        .unwrap_or_default();
    let pid1_cmdline = format_proc_cmdline(&pid1_raw);
    let pid1_ok = !is_pid1_init_sh(&pid1_cmdline) && is_pid1_real_init(&pid1_cmdline);
    let uptime_ok = current_uptime.is_some() && pid1_ok;
    let uptime_detail = format!(
        "uptime={}, pid1={}",
        current_uptime
            .map(|u| format!("{u:.1}s"))
            .unwrap_or_else(|| "unknown".to_string()),
        if pid1_cmdline.is_empty() {
            "unknown"
        } else {
            &pid1_cmdline
        }
    );
    checks.push(("System uptime / init", uptime_ok, uptime_detail));
    all_ok &= uptime_ok;

    // 3. Boot hook (/etc/init.d/rcS + /ext/etc/boot.sh + /ext/etc/wifi_watchdog.sh)
    let (hook_ok, hook_out) = ssh.exec_allow_fail(
        "grep -q '/ext/etc/boot.sh' /etc/init.d/rcS \
         && [ -f /ext/etc/boot.sh ] \
         && [ -f /ext/etc/wifi_watchdog.sh ] \
         && sh -n /ext/etc/boot.sh \
         && sh -n /ext/etc/wifi_watchdog.sh \
         && echo OK",
    )?;
    let boot_hook_ok = hook_ok && hook_out.contains("OK");
    checks.push((
        "Boot hook",
        boot_hook_ok,
        if boot_hook_ok {
            "rcS + boot.sh + wifi_watchdog.sh OK".to_string()
        } else {
            "missing hook/scripts or sh -n failed".to_string()
        },
    ));
    all_ok &= boot_hook_ok;

    // 4. Wi-Fi RSSI & bitrate
    let (_, iw_out) =
        ssh.exec_allow_fail("/sgsys/custom/bin/iwconfig wlan0 2>/dev/null || true")?;
    let sig = parse_iwconfig(&iw_out);
    let wifi_detail = format!(
        "RSSI={} dBm, rate={}",
        sig.rssi_dbm
            .map(|r| r.to_string())
            .unwrap_or_else(|| "?".to_string()),
        sig.bit_rate.as_deref().unwrap_or("?")
    );
    let wifi_ok = sig.rssi_dbm.map(|r| r >= -82).unwrap_or(true);
    checks.push(("Wi-Fi signal", wifi_ok, wifi_detail));

    // 5. Zero vendor cloud daemons
    let (_, ps_out) = ssh.exec_allow_fail("ps 2>/dev/null || ps w 2>/dev/null")?;
    let bad_procs: Vec<&str> = ["tuyaapp", "networksapp", "guide", "p2papp"]
        .into_iter()
        .filter(|name| ps_out.lines().any(|l| l.contains(name)))
        .collect();
    let no_vendor = bad_procs.is_empty();
    checks.push((
        "No vendor cloud daemons",
        no_vendor,
        if no_vendor {
            "clean".to_string()
        } else {
            format!("RUNNING: {}", bad_procs.join(", "))
        },
    ));
    all_ok &= no_vendor;

    // 6. SSH ports 22 / 2222
    let (_, netstat_out) = ssh.exec_allow_fail("netstat -lnt 2>/dev/null || true")?;
    let p22 = netstat_out.contains(":22 ");
    let p2222 = netstat_out.contains(":2222 ");
    let ports_ok = p22 && p2222;
    checks.push((
        "SSH ports 22 / 2222",
        ports_ok,
        format!("22={p22} 2222={p2222}"),
    ));
    all_ok &= ports_ok;

    // Informational sepcamera firmware version check
    let bin_out = ssh
        .exec_allow_fail("grep -ao 'FmVer=[0-9.]*' /fm/usr/bin/sepcamera 2>/dev/null || true")
        .ok()
        .map(|(_, s)| s)
        .unwrap_or_default();
    let detected_fmver = detect_sepcamera_fmver(&bin_out);
    let rtsp_disabled = detected_fmver
        .as_deref()
        .is_some_and(is_rtsp_disabled_fmver);

    println!("\n=== Verification Summary (root-only) ===");
    for (name, ok, detail) in &checks {
        let tag = if *ok { "PASS" } else { "FAIL" };
        println!("  [{tag}] {:<24} {detail}", name);
    }

    if let Some(ref ver) = detected_fmver {
        if rtsp_disabled {
            println!(
                "[info] Stock sepcamera FmVer={ver} detected (RTSP disabled in stock firmware; pass --sepcamera-bin <2.0.26> during 'pf11-root install' to enable RTSP)"
            );
        } else {
            println!("[info] Stock sepcamera FmVer={ver} detected");
        }
    }

    state.reboot_triggered = false;
    state.pre_reboot_uptime_secs = None;

    if !all_ok {
        bail!("one or more verification checks failed");
    }

    if opts.mode == RunMode::Root {
        let sepcam_hint = if rtsp_disabled {
            " --sepcamera-bin <2.0.26>"
        } else {
            ""
        };
        println!(
            "\nRooting complete! To install libre-nibbles over SSH (no UART needed):\n  pf11-root install --unit {} --libre-nibbles-bin <path> --config-toml <path>{sepcam_hint}",
            opts.unit
        );
    }
    Ok(())
}

fn verify_full(
    ctx: &RuntimeContext,
    ssh: &SshClient,
    state: &mut UnitState,
    current_uptime: Option<f64>,
) -> Result<()> {
    println!("[info] Waiting up to 45s for RTSP port 554...");
    let rtsp_port_up = wait_for_tcp_port(&ssh.host, 554, Duration::from_secs(45));

    let mut checks: Vec<(&str, bool, String)> = Vec::new();
    let mut all_ok = true;
    let mut rtsp_disabled_hint: Option<String> = None;

    // 1. SSH root check
    let id_out = ssh.exec("id")?;
    let ssh_ok = id_out.contains("uid=0(root)");
    checks.push(("SSH root login", ssh_ok, id_out.trim().to_string()));
    all_ok &= ssh_ok;

    // 1b. System uptime
    checks.push((
        "System uptime",
        current_uptime.is_some(),
        current_uptime
            .map(|u| format!("{u:.1}s"))
            .unwrap_or_else(|| "unknown".to_string()),
    ));

    // 2. Wi-Fi RSSI & bitrate (absolute path because dropbear default PATH omits /sgsys/custom/bin)
    let (_, iw_out) =
        ssh.exec_allow_fail("/sgsys/custom/bin/iwconfig wlan0 2>/dev/null || true")?;
    let sig = parse_iwconfig(&iw_out);
    let wifi_detail = format!(
        "RSSI={} dBm, rate={}",
        sig.rssi_dbm
            .map(|r| r.to_string())
            .unwrap_or_else(|| "?".to_string()),
        sig.bit_rate.as_deref().unwrap_or("?")
    );
    let wifi_ok = sig.rssi_dbm.map(|r| r >= -82).unwrap_or(true);
    checks.push(("Wi-Fi signal", wifi_ok, wifi_detail));

    // 3. Zero vendor cloud daemons
    let (_, ps_out) = ssh.exec_allow_fail("ps 2>/dev/null || ps w 2>/dev/null")?;
    let bad_procs: Vec<&str> = ["tuyaapp", "networksapp", "guide", "p2papp"]
        .into_iter()
        .filter(|name| ps_out.lines().any(|l| l.contains(name)))
        .collect();
    let no_vendor = bad_procs.is_empty();
    checks.push((
        "No vendor cloud daemons",
        no_vendor,
        if no_vendor {
            "clean".to_string()
        } else {
            format!("RUNNING: {}", bad_procs.join(", "))
        },
    ));
    all_ok &= no_vendor;

    // 4. Listening ports 22, 2222, 554
    let (_, netstat_out) = ssh.exec_allow_fail("netstat -lnt 2>/dev/null || true")?;
    let p22 = netstat_out.contains(":22 ");
    let p2222 = netstat_out.contains(":2222 ");
    let p554 = rtsp_port_up || netstat_out.contains(":554 ");
    let ports_ok = p22 && p2222 && p554;
    if !p554 {
        rtsp_disabled_hint = probe_rtsp_disabled_hint(ssh);
    }
    let mut ports_detail = format!("22={p22} 2222={p2222} 554={p554}");
    if !p554 {
        if let Some(ref hint) = rtsp_disabled_hint {
            ports_detail.push_str(&format!(" ({hint})"));
        }
    }
    checks.push(("Ports 22 / 2222 / 554", ports_ok, ports_detail));
    all_ok &= ports_ok;

    // 5. Optional ffprobe RTSP check (bounded by hard timeout so an unseated camera ribbon never hangs)
    if ctx.ffprobe_available {
        let rtsp_url = format!("rtsp://{}:554/av0_0", ssh.host);
        let probe = run_ffprobe_with_timeout(&rtsp_url, Duration::from_secs(25));
        match probe {
            Ok((true, stdout, _)) => {
                let s = stdout.trim().replace('\n', " | ");
                let codec_ok = s.contains("hevc")
                    && s.contains("1280")
                    && s.contains("1440")
                    && s.contains("adpcm_g726le")
                    && s.contains("8000");
                checks.push(("RTSP ffprobe", codec_ok, s));
                all_ok &= codec_ok;
            }
            Ok((false, _, stderr)) => {
                let mut detail = stderr.trim().to_string();
                if detail.contains("Connection refused") {
                    if rtsp_disabled_hint.is_none() {
                        rtsp_disabled_hint = probe_rtsp_disabled_hint(ssh);
                    }
                    if let Some(ref hint) = rtsp_disabled_hint {
                        detail.push_str(&format!(" ({hint})"));
                    }
                }
                checks.push(("RTSP ffprobe", false, detail));
                all_ok = false;
            }
            Err(e) => {
                checks.push(("RTSP ffprobe", false, e.to_string()));
                all_ok = false;
            }
        }
    } else {
        checks.push((
            "RTSP ffprobe",
            true,
            "skipped (ffprobe not installed)".to_string(),
        ));
    }

    // 6. Optional mtd4 flash log & libre-nibbles /health checks
    if state.patched_mtd4_md5.is_some() {
        let (log_ok, log_out) =
            ssh.exec_allow_fail("cat /ext/etc/libre-nibbles/last_flash.log 2>/dev/null || true")?;
        let flash_ok = log_ok && log_out.contains("FLASHCP_RC=0");
        checks.push((
            "mtd4 flash log",
            flash_ok,
            if flash_ok {
                "FLASHCP_RC=0".to_string()
            } else {
                "missing FLASHCP_RC=0".to_string()
            },
        ));
        all_ok &= flash_ok;
    }

    let (daemon_present, _) = ssh.exec_allow_fail("test -e /fm/usr/bin/libre-nibbles")?;
    if state.install_daemon_ran || daemon_present {
        let health_deadline = Instant::now() + Duration::from_secs(25);
        let mut last_health = fetch_health_json(&ssh.host, 80, Duration::from_secs(5));
        while Instant::now() < health_deadline {
            if let Ok((200, _)) = last_health {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
            last_health = fetch_health_json(&ssh.host, 80, Duration::from_secs(5));
        }
        match last_health {
            Ok((status, body)) => {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let detail = format!(
                    "http={status} mcu={} rtsp={} ipc={} ntp={}",
                    v["checks"]["mcu_connected"],
                    v["checks"]["rtsp_online"],
                    v["checks"]["sepcam_ipc_connected"],
                    v["checks"]["ntp_synced"]
                );
                let ok = status == 200;
                checks.push(("HTTP /health", ok, detail));
                all_ok &= ok;
            }
            Err(e) => {
                checks.push(("HTTP /health", false, e.to_string()));
                all_ok = false;
            }
        }
    }

    println!("\n=== Verification Summary ===");
    for (name, ok, detail) in &checks {
        let tag = if *ok { "PASS" } else { "FAIL" };
        println!("  [{tag}] {:<24} {detail}", name);
    }

    // Reset reboot tracking once verify completes
    state.reboot_triggered = false;
    state.pre_reboot_uptime_secs = None;

    if !all_ok {
        if let Some(hint) = rtsp_disabled_hint {
            bail!("one or more verification checks failed\nHint: {hint}");
        }
        bail!("one or more verification checks failed");
    }
    Ok(())
}

fn probe_rtsp_disabled_hint(ssh: &SshClient) -> Option<String> {
    let log_out = ssh
        .exec_allow_fail("cat /tmp/sepcam.log 2>/dev/null || true")
        .ok()
        .map(|(_, s)| s)
        .unwrap_or_default();
    let bin_out = ssh
        .exec_allow_fail("grep -ao 'FmVer=[0-9.]*' /fm/usr/bin/sepcamera 2>/dev/null || true")
        .ok()
        .map(|(_, s)| s)
        .unwrap_or_default();
    let ver = detect_sepcamera_fmver(&log_out).or_else(|| detect_sepcamera_fmver(&bin_out))?;
    if is_rtsp_disabled_fmver(&ver) {
        Some(format!(
            "stock sepcamera FmVer={ver} removed init_rtsp_task; re-run with `pf11-root install --sepcamera-bin <path-to-2.0.26-sepcamera>`"
        ))
    } else {
        None
    }
}

fn run_ffprobe_with_timeout(rtsp_url: &str, timeout: Duration) -> Result<(bool, String, String)> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-rtsp_transport",
            "tcp",
            "-timeout",
            "10000000",
            "-show_entries",
            "stream=codec_name,width,height,sample_rate",
            "-of",
            "csv=p=0",
            rtsp_url,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawning ffprobe")?;

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let mut stdout = String::new();
            let mut stderr = String::new();
            if let Some(mut s) = child.stdout.take() {
                let _ = s.read_to_string(&mut stdout);
            }
            if let Some(mut s) = child.stderr.take() {
                let _ = s.read_to_string(&mut stderr);
            }
            return Ok((status.success(), stdout, stderr));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "ffprobe timed out after {}s (check GC2083 camera FFC ribbons if port 554 is open but no frames arrive)",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn fetch_health_json(host: &str, port: u16, timeout: Duration) -> Result<(u16, String)> {
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let req = format!("GET /health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp)?;
    let status_line = resp.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = resp
        .split("\r\n\r\n")
        .nth(1)
        .or_else(|| resp.split("\n\n").nth(1))
        .unwrap_or("")
        .to_string();
    Ok((status, body))
}

fn resolve_ssh_pubkeys(explicit: Option<&Path>) -> Result<String> {
    if let Some(path) = explicit {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading SSH public key {}", path.display()))?;
        if text.trim().is_empty() {
            bail!("SSH public key file is empty: {}", path.display());
        }
        return Ok(ensure_trailing_newline(text));
    }

    let ssh_dir = home_dir()?.join(".ssh");
    let pub_file = ssh_dir.join("pub");
    if pub_file.is_file() {
        let text = fs::read_to_string(&pub_file)
            .with_context(|| format!("reading {}", pub_file.display()))?;
        if !text.trim().is_empty() {
            return Ok(ensure_trailing_newline(text));
        }
    }

    if ssh_dir.is_dir() {
        let mut keys = Vec::new();
        let mut entries: Vec<_> = fs::read_dir(&ssh_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("pub"))
            .collect();
        entries.sort();
        for p in entries {
            if let Ok(text) = fs::read_to_string(&p) {
                let t = text.trim();
                if !t.is_empty() {
                    keys.push(t.to_string());
                }
            }
        }
        if !keys.is_empty() {
            return Ok(format!("{}\n", keys.join("\n")));
        }
    }

    if command_exists("ssh-add") {
        let out = Command::new("ssh-add").arg("-L").output()?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if !text.trim().is_empty() && !text.contains("no identities") {
                return Ok(ensure_trailing_newline(text.into_owned()));
            }
        }
    }

    bail!("no SSH public key found (pass --ssh-pubkey <file>, create ~/.ssh/*.pub, or load a key into ssh-agent)")
}

fn ensure_trailing_newline(mut s: String) -> String {
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v '{name}' >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn parse_df_avail_kb(line: &str) -> Option<u64> {
    // BusyBox `df -k /ext` outputs: Filesystem 1K-blocks Used Available Use% Mounted
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() >= 4 {
        cols[3].parse::<u64>().ok()
    } else {
        None
    }
}

pub fn parse_meminfo_free_kb(meminfo: &str) -> Option<u64> {
    let mut mem_available = None;
    let mut mem_free = None;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_available = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemFree:") {
            mem_free = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok());
        }
    }
    mem_available.or(mem_free)
}

fn check_remote_free_ram_kb(ssh: &SshClient, min_kb: u64) -> Result<u64> {
    let meminfo = ssh.exec("cat /proc/meminfo")?;
    let free_kb = parse_meminfo_free_kb(&meminfo).with_context(|| {
        format!(
            "could not parse free RAM from /proc/meminfo:\n{}",
            meminfo.trim()
        )
    })?;
    if free_kb < min_kb {
        bail!("insufficient free RAM on device: {free_kb} KB available (need >= {min_kb} KB)");
    }
    Ok(free_kb)
}

pub fn parse_proc_uptime(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse::<f64>().ok()
}

fn read_remote_uptime_secs(ssh: &SshClient) -> Option<f64> {
    let (ok, out) = ssh.exec_allow_fail("cat /proc/uptime").ok()?;
    if !ok {
        return None;
    }
    parse_proc_uptime(&out)
}

fn wait_for_uptime_reset(ssh: &SshClient, prev_uptime: f64, timeout: Duration) -> Result<f64> {
    println!(
        "[info] Confirming reboot via /proc/uptime (pre-reboot={prev_uptime:.1}s, timeout={}s)...",
        timeout.as_secs()
    );
    let reboot_deadline = Instant::now() + timeout;
    let mut last_seen = None;
    loop {
        if let Some(cur) = read_remote_uptime_secs(ssh) {
            last_seen = Some(cur);
            if cur < prev_uptime || (prev_uptime > 60.0 && cur < 60.0) {
                println!(
                    "[ok] Reboot confirmed (uptime dropped from {prev_uptime:.1}s to {cur:.1}s)"
                );
                return Ok(cur);
            }
        }
        if Instant::now() >= reboot_deadline {
            bail!(
                "timed out after {}s waiting for actual reboot (pre-reboot uptime={prev_uptime:.1}s, last seen={last_seen:?})",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub fn format_proc_cmdline(raw: &str) -> String {
    raw.replace('\0', " ").trim().to_string()
}

pub fn is_pid1_init_sh(cmdline: &str) -> bool {
    let Some(argv0) = cmdline.split_whitespace().next() else {
        return false;
    };
    argv0 == "/bin/sh" || argv0 == "sh" || argv0.ends_with("/sh")
}

pub fn is_pid1_real_init(cmdline: &str) -> bool {
    let Some(argv0) = cmdline.split_whitespace().next() else {
        return false;
    };
    argv0 == "/linuxrc"
        || argv0 == "linuxrc"
        || argv0 == "init"
        || argv0.ends_with("/linuxrc")
        || argv0.ends_with("/init")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn df_parser_reads_available_kb() {
        let line = "/dev/mtdblock5             640       256       384  40% /ext";
        assert_eq!(parse_df_avail_kb(line), Some(384));
    }

    #[test]
    fn ssh_agent_key_matching_ignores_comments() {
        let auth = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTY= user@hostA\n";
        let agent = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTY= different-comment\n";
        assert!(authorized_keys_match_agent(auth, agent));
        assert!(!authorized_keys_match_agent(
            auth,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5 other\n"
        ));
    }

    #[test]
    fn meminfo_parser_prefers_memavailable_with_memfree_fallback() {
        let with_avail = "\
MemTotal:          61440 kB
MemFree:            8192 kB
MemAvailable:      24576 kB
Buffers:            1024 kB
";
        assert_eq!(parse_meminfo_free_kb(with_avail), Some(24576));

        let without_avail = "\
MemTotal:          61440 kB
MemFree:           15360 kB
Buffers:            1024 kB
";
        assert_eq!(parse_meminfo_free_kb(without_avail), Some(15360));
        assert_eq!(parse_meminfo_free_kb("MemTotal: 61440 kB\n"), None);
    }

    #[test]
    fn proc_uptime_parser_extracts_first_float() {
        assert_eq!(parse_proc_uptime("42.75 81.10\n"), Some(42.75));
        assert_eq!(parse_proc_uptime("0.12 0.24"), Some(0.12));
        assert_eq!(parse_proc_uptime(""), None);
        assert_eq!(parse_proc_uptime("bad data"), None);
    }

    #[test]
    fn pid1_cmdline_classification() {
        assert_eq!(format_proc_cmdline("/bin/sh\0"), "/bin/sh");
        assert!(is_pid1_init_sh("/bin/sh"));
        assert!(!is_pid1_real_init("/bin/sh"));

        let linuxrc = format_proc_cmdline("init\0");
        assert!(!is_pid1_init_sh(&linuxrc));
        assert!(is_pid1_real_init(&linuxrc));
        assert!(is_pid1_real_init("/linuxrc"));
        assert!(is_pid1_real_init("/sbin/init"));
    }
}
