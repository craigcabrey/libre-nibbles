mod docker;
mod patch;
mod phases;
mod runner;
mod serial;
mod ssh;
mod state;

use anyhow::Result;
use clap::{Parser, Subcommand};
use phases::{Phase, VerifyMode};
use runner::{home_dir, run_all, RunMode, RunOptions};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "pf11-root",
    version,
    about = "End-to-end host CLI for rooting and provisioning stock Oneisall PF11 / H1-C pet feeders"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// List all phases and exit.
    #[arg(long)]
    list_phases: bool,

    /// First phase to run (inclusive).
    #[arg(long, value_enum, global = true)]
    from: Option<Phase>,

    /// Last phase to run (inclusive).
    #[arg(long, value_enum, global = true)]
    to: Option<Phase>,

    /// Unit name used for the backup directory (~/pf11_backups/<unit>).
    #[arg(long, default_value = "default", global = true)]
    unit: String,

    /// Override backup/state directory (defaults to ~/pf11_backups/<unit>).
    #[arg(long, global = true)]
    backup_dir: Option<PathBuf>,

    /// Serial UART device path (auto-detected if omitted).
    #[arg(long, global = true)]
    port: Option<PathBuf>,

    /// Target device IPv4/hostname for SSH phases (otherwise loaded from state.json).
    #[arg(long, global = true)]
    ssh_host: Option<String>,

    /// SSH port on the feeder (Dropbear listens on both 22 and 2222).
    #[arg(long, default_value_t = 2222, global = true)]
    ssh_port: u16,

    /// Path to SSH public key file (defaults to ~/.ssh/pub, ~/.ssh/*.pub, or ssh-add -L).
    #[arg(long, global = true)]
    ssh_pubkey: Option<PathBuf>,

    /// Wi-Fi SSID (prompted interactively if omitted).
    #[arg(long, env = "PF11_WIFI_SSID", global = true)]
    wifi_ssid: Option<String>,

    /// Wi-Fi PSK (prompted with hidden input if omitted; never logged or saved).
    #[arg(long, env = "PF11_WIFI_PSK", global = true)]
    wifi_psk: Option<String>,

    /// Skip the interactive WAN-block confirmation prompt after printing wlan0 MAC.
    #[arg(long, global = true)]
    skip_wan_confirm: bool,

    /// Overwrite an existing mtd3_ROOTFS.bin stock backup.
    #[arg(long, global = true)]
    force_backup: bool,

    /// Reflash mtd3 even if /etc/init.d/rcS already contains the boot.sh hook.
    #[arg(long, global = true)]
    force_flash_rootfs: bool,

    /// Leave /ext/config/serial_com_cfg.json untouched instead of detaching sepcamera from /dev/ttyS2.
    #[arg(long, global = true)]
    keep_sepcam_uart: bool,

    /// Optional path to static ARMv7 libre-nibbles binary to bake into mtd4 (CUSFM).
    #[arg(long, global = true)]
    libre_nibbles_bin: Option<PathBuf>,

    /// Optional path to an ARMv7 sepcamera binary (e.g. stock FmVer=2.0.26) to replace /usr/bin/sepcamera when repacking mtd4 (CUSFM) while keeping the unit's own /system/modules.
    #[arg(long, global = true)]
    sepcamera_bin: Option<PathBuf>,

    /// Reflash mtd4 even if /fm already matches the target libre-nibbles / sepcamera binaries and has vendor cloud apps stripped.
    #[arg(long, global = true)]
    force_flash_cusfm: bool,

    /// Optional path to libre-nibbles config.toml to install at /ext/etc/libre-nibbles/config.toml.
    #[arg(long, global = true)]
    config_toml: Option<PathBuf>,

    /// Do not trigger a reboot during verify.
    #[arg(long, global = true)]
    no_reboot: bool,

    /// Force a clean reboot in verify even when no flash occurred during this run.
    #[arg(long, global = true)]
    force_reboot: bool,

    /// Verify rooting checks only (skip RTSP port 554, ffprobe, and /health).
    #[arg(long, global = true)]
    root_only: bool,

    /// Seconds to wait for the feeder to be powered on when the UART is silent.
    #[arg(long, default_value_t = 120, global = true)]
    wait_power_timeout: u64,

    /// Boot normally via U-Boot instead of transiently overriding bootargs with init=/bin/sh.
    #[arg(long, global = true)]
    uboot_normal_boot: bool,

    /// Do not stream live UART output to stdout (still logged to serial.log).
    #[arg(long, global = true)]
    quiet_uart: bool,

    /// Print the planned steps without touching UART, SSH, Docker, or flash.
    #[arg(long, global = true)]
    dry_run: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Root a stock feeder only (no mtd4 changes; root-only verify).
    Root,
    /// Install or update libre-nibbles and/or sepcamera over SSH (no UART needed).
    Install,
    /// Run standalone health verification over SSH (no UART needed).
    Verify,
    /// List all provisioning phases and workflow presets.
    ListPhases,
}

fn print_phases() {
    println!("Available pf11-root phases (in order):");
    for (i, phase) in Phase::ALL.iter().enumerate() {
        println!("  {}. {:<15} {}", i + 1, phase.slug(), phase.description());
    }
    println!("\nWorkflows:");
    println!("  root         Root a stock feeder only (no mtd4 changes, root-only verify)");
    println!(
        "               phases: {}",
        format_phase_list(&Phase::ROOT_PHASES)
    );
    println!("  install      Install/update libre-nibbles and/or sepcamera over SSH (no UART)");
    println!(
        "               phases: {}",
        format_phase_list(&Phase::INSTALL_PHASES)
    );
    println!(
        "  verify       Standalone SSH health verification (--root-only for rooting checks only)"
    );
    println!(
        "               phases: {}",
        format_phase_list(&Phase::VERIFY_PHASES)
    );
    println!("  (none)       Custom phase range using --from / --to (defaults to all phases)");
}

fn format_phase_list(phases: &[Phase]) -> String {
    phases
        .iter()
        .map(|p| p.slug())
        .collect::<Vec<_>>()
        .join(" -> ")
}

fn build_run_options(cli: Cli) -> Result<RunOptions> {
    let (mode, verify_mode, phases) = match cli.command {
        Some(Commands::Root) => (
            RunMode::Root,
            VerifyMode::RootOnly,
            Phase::select_subset(&Phase::ROOT_PHASES, cli.from, cli.to)?,
        ),
        Some(Commands::Install) => (
            RunMode::Install,
            VerifyMode::Full,
            Phase::select_subset(&Phase::INSTALL_PHASES, cli.from, cli.to)?,
        ),
        Some(Commands::Verify) => (
            RunMode::Verify,
            if cli.root_only {
                VerifyMode::RootOnly
            } else {
                VerifyMode::Full
            },
            Phase::select_subset(&Phase::VERIFY_PHASES, cli.from, cli.to)?,
        ),
        Some(Commands::ListPhases) => unreachable!("list-phases handled before build_run_options"),
        None => (
            RunMode::Custom,
            if cli.root_only {
                VerifyMode::RootOnly
            } else {
                VerifyMode::Full
            },
            Phase::select_range(
                cli.from.unwrap_or(Phase::Preflight),
                cli.to.unwrap_or(Phase::Verify),
            )?,
        ),
    };

    let backup_dir = match cli.backup_dir {
        Some(p) => p,
        None => home_dir()?.join("pf11_backups").join(&cli.unit),
    };

    Ok(RunOptions {
        mode,
        verify_mode,
        unit: cli.unit,
        backup_dir,
        port: cli.port,
        ssh_host: cli.ssh_host,
        ssh_port: cli.ssh_port,
        ssh_pubkey: cli.ssh_pubkey,
        wifi_ssid: cli.wifi_ssid,
        wifi_psk: cli.wifi_psk,
        skip_wan_confirm: cli.skip_wan_confirm,
        force_backup: cli.force_backup,
        force_flash_rootfs: cli.force_flash_rootfs,
        keep_sepcam_uart: cli.keep_sepcam_uart,
        libre_nibbles_bin: cli.libre_nibbles_bin,
        sepcamera_bin: cli.sepcamera_bin,
        force_flash_cusfm: cli.force_flash_cusfm,
        config_toml: cli.config_toml,
        no_reboot: cli.no_reboot,
        force_reboot: cli.force_reboot,
        wait_power_timeout_secs: cli.wait_power_timeout,
        uboot_normal_boot: cli.uboot_normal_boot,
        quiet_uart: cli.quiet_uart,
        dry_run: cli.dry_run,
        phases,
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list_phases || matches!(cli.command, Some(Commands::ListPhases)) {
        print_phases();
        return Ok(());
    }

    let opts = build_run_options(cli)?;
    run_all(&opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_root_subcommand_flags_before_and_after() {
        let after = Cli::try_parse_from([
            "pf11-root",
            "root",
            "--unit",
            "kitchen",
            "--wifi-ssid",
            "MyWiFi",
        ])
        .unwrap();
        let opts_after = build_run_options(after).unwrap();
        assert_eq!(opts_after.mode, RunMode::Root);
        assert_eq!(opts_after.verify_mode, VerifyMode::RootOnly);
        assert_eq!(opts_after.unit, "kitchen");
        assert_eq!(opts_after.wifi_ssid.as_deref(), Some("MyWiFi"));
        assert_eq!(opts_after.phases, Phase::ROOT_PHASES);

        let before = Cli::try_parse_from([
            "pf11-root",
            "--unit",
            "kitchen",
            "--wifi-ssid",
            "MyWiFi",
            "root",
        ])
        .unwrap();
        let opts_before = build_run_options(before).unwrap();
        assert_eq!(opts_before.mode, RunMode::Root);
        assert_eq!(opts_before.unit, "kitchen");
        assert_eq!(opts_before.wifi_ssid.as_deref(), Some("MyWiFi"));
    }

    #[test]
    fn parse_root_with_from_override() {
        let cli =
            Cli::try_parse_from(["pf11-root", "root", "--unit", "prod", "--from", "configure"])
                .unwrap();
        let opts = build_run_options(cli).unwrap();
        assert_eq!(opts.mode, RunMode::Root);
        assert_eq!(opts.verify_mode, VerifyMode::RootOnly);
        assert_eq!(
            opts.phases,
            vec![Phase::Configure, Phase::FlashRootfs, Phase::Verify]
        );
    }

    #[test]
    fn parse_install_subcommand_flags_before_and_after() {
        let cli = Cli::try_parse_from([
            "pf11-root",
            "install",
            "--unit",
            "kitchen",
            "--libre-nibbles-bin",
            "/tmp/libre-nibbles",
            "--sepcamera-bin",
            "/tmp/sepcamera",
            "--config-toml",
            "/tmp/config.toml",
            "--force-flash-cusfm",
        ])
        .unwrap();
        let opts = build_run_options(cli).unwrap();
        assert_eq!(opts.mode, RunMode::Install);
        assert_eq!(opts.verify_mode, VerifyMode::Full);
        assert_eq!(opts.phases, Phase::INSTALL_PHASES);
        assert_eq!(opts.unit, "kitchen");
        assert!(opts.force_flash_cusfm);
        assert_eq!(
            opts.libre_nibbles_bin,
            Some(PathBuf::from("/tmp/libre-nibbles"))
        );
        assert_eq!(opts.sepcamera_bin, Some(PathBuf::from("/tmp/sepcamera")));
        assert_eq!(opts.config_toml, Some(PathBuf::from("/tmp/config.toml")));

        let before = Cli::try_parse_from([
            "pf11-root",
            "--unit",
            "kitchen",
            "--ssh-host",
            "192.168.1.42",
            "install",
            "--libre-nibbles-bin",
            "/tmp/libre-nibbles",
        ])
        .unwrap();
        let opts_before = build_run_options(before).unwrap();
        assert_eq!(opts_before.unit, "kitchen");
        assert_eq!(opts_before.ssh_host.as_deref(), Some("192.168.1.42"));
    }

    #[test]
    fn parse_verify_subcommand_modes() {
        let full = Cli::try_parse_from(["pf11-root", "verify", "--unit", "kitchen"]).unwrap();
        let full_opts = build_run_options(full).unwrap();
        assert_eq!(full_opts.mode, RunMode::Verify);
        assert_eq!(full_opts.verify_mode, VerifyMode::Full);
        assert_eq!(full_opts.phases, Phase::VERIFY_PHASES);

        let root_only =
            Cli::try_parse_from(["pf11-root", "verify", "--unit", "kitchen", "--root-only"])
                .unwrap();
        let root_opts = build_run_options(root_only).unwrap();
        assert_eq!(root_opts.mode, RunMode::Verify);
        assert_eq!(root_opts.verify_mode, VerifyMode::RootOnly);

        let before =
            Cli::try_parse_from(["pf11-root", "--root-only", "verify", "--unit", "kitchen"])
                .unwrap();
        assert_eq!(
            build_run_options(before).unwrap().verify_mode,
            VerifyMode::RootOnly
        );
    }

    #[test]
    fn parse_list_phases_subcommand_and_flag() {
        let sub = Cli::try_parse_from(["pf11-root", "list-phases"]).unwrap();
        assert!(matches!(sub.command, Some(Commands::ListPhases)));

        let flag = Cli::try_parse_from(["pf11-root", "--list-phases"]).unwrap();
        assert!(flag.list_phases);
    }

    #[test]
    fn parse_legacy_no_subcommand_range() {
        let cli = Cli::try_parse_from([
            "pf11-root",
            "--unit",
            "foo",
            "--from",
            "backup",
            "--to",
            "flash-rootfs",
        ])
        .unwrap();
        let opts = build_run_options(cli).unwrap();
        assert_eq!(opts.mode, RunMode::Custom);
        assert_eq!(opts.verify_mode, VerifyMode::Full);
        assert_eq!(
            opts.phases,
            vec![Phase::Backup, Phase::Configure, Phase::FlashRootfs]
        );

        let root_only = Cli::try_parse_from(["pf11-root", "--unit", "foo", "--root-only"]).unwrap();
        let ro_opts = build_run_options(root_only).unwrap();
        assert_eq!(ro_opts.mode, RunMode::Custom);
        assert_eq!(ro_opts.verify_mode, VerifyMode::RootOnly);
        assert_eq!(ro_opts.phases, Phase::ALL);
    }
}
