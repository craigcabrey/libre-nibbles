use anyhow::{bail, Result};
use clap::ValueEnum;
use std::fmt;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VerifyMode {
    RootOnly,
    Full,
}

impl fmt::Display for VerifyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifyMode::RootOnly => f.write_str("root-only"),
            VerifyMode::Full => f.write_str("full"),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum Phase {
    Preflight,
    SerialInit,
    WifiSsh,
    Backup,
    Configure,
    FlashRootfs,
    InstallDaemon,
    Verify,
}

impl Phase {
    pub const ALL: [Phase; 8] = [
        Phase::Preflight,
        Phase::SerialInit,
        Phase::WifiSsh,
        Phase::Backup,
        Phase::Configure,
        Phase::FlashRootfs,
        Phase::InstallDaemon,
        Phase::Verify,
    ];

    pub const ROOT_PHASES: [Phase; 7] = [
        Phase::Preflight,
        Phase::SerialInit,
        Phase::WifiSsh,
        Phase::Backup,
        Phase::Configure,
        Phase::FlashRootfs,
        Phase::Verify,
    ];

    pub const INSTALL_PHASES: [Phase; 3] = [Phase::Preflight, Phase::InstallDaemon, Phase::Verify];

    pub const VERIFY_PHASES: [Phase; 2] = [Phase::Preflight, Phase::Verify];

    pub fn slug(self) -> &'static str {
        match self {
            Phase::Preflight => "preflight",
            Phase::SerialInit => "serial-init",
            Phase::WifiSsh => "wifi-ssh",
            Phase::Backup => "backup",
            Phase::Configure => "configure",
            Phase::FlashRootfs => "flash-rootfs",
            Phase::InstallDaemon => "install-daemon",
            Phase::Verify => "verify",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Phase::Preflight => {
                "Check host tools, resolve SSH pubkey, ensure cached ARMv7 dropbear, find UART port"
            }
            Phase::SerialInit => {
                "Attach UART (115200 8N1), boot Linux if in U-Boot, silence vendor apps, validate /proc/mtd"
            }
            Phase::WifiSsh => {
                "Load AIC8800 Wi-Fi, WAN-block safety gate, upload dropbear & keys, bring up wlan0 + SSH"
            }
            Phase::Backup => {
                "Dump mtd0..mtd5 over SSH, verify sizes & MD5s, write SHA256SUMS and MANIFEST.json"
            }
            Phase::Configure => {
                "Enable RTSP + NPU pet detection, detach sepcamera UART, install boot.sh & wifi_watchdog.sh"
            }
            Phase::FlashRootfs => {
                "Unpack/patch/repack mtd3 ROOTFS rcS in Docker, flash with flashcp, verify readback MD5"
            }
            Phase::InstallDaemon => {
                "Optionally install libre-nibbles config.toml and repack/flash mtd4 CUSFM"
            }
            Phase::Verify => {
                "Reboot (if needed), wait for SSH+RTSP, verify services, RSSI, ffprobe, and /health"
            }
        }
    }

    pub fn needs_serial(self) -> bool {
        matches!(self, Phase::SerialInit | Phase::WifiSsh)
    }

    pub fn select_range(from: Phase, to: Phase) -> Result<Vec<Phase>> {
        Self::select_subset(&Self::ALL, Some(from), Some(to))
    }

    pub fn select_subset(
        subset: &[Phase],
        from: Option<Phase>,
        to: Option<Phase>,
    ) -> Result<Vec<Phase>> {
        let min = from.unwrap_or(subset[0]);
        let max = to.unwrap_or(subset[subset.len() - 1]);
        if min > max {
            bail!(
                "invalid phase range: --from {} comes after --to {}",
                min.slug(),
                max.slug()
            );
        }
        let selected: Vec<Phase> = subset
            .iter()
            .copied()
            .filter(|p| *p >= min && *p <= max)
            .collect();
        if selected.is_empty() {
            bail!(
                "no phases in this workflow match --from {} --to {}",
                min.slug(),
                max.slug()
            );
        }
        Ok(selected)
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_range_returns_all_phases_in_order() {
        let selected = Phase::select_range(Phase::Preflight, Phase::Verify).unwrap();
        assert_eq!(selected, Phase::ALL);
    }

    #[test]
    fn sub_range_selects_inclusive_slice() {
        let selected = Phase::select_range(Phase::Backup, Phase::FlashRootfs).unwrap();
        assert_eq!(
            selected,
            vec![Phase::Backup, Phase::Configure, Phase::FlashRootfs]
        );
    }

    #[test]
    fn single_phase_range_works() {
        let selected = Phase::select_range(Phase::Verify, Phase::Verify).unwrap();
        assert_eq!(selected, vec![Phase::Verify]);
    }

    #[test]
    fn invalid_range_returns_error() {
        let err = Phase::select_range(Phase::Verify, Phase::Backup).unwrap_err();
        assert!(err.to_string().contains("invalid phase range"));
    }

    #[test]
    fn serial_requirement_only_for_serial_phases() {
        assert!(Phase::SerialInit.needs_serial());
        assert!(Phase::WifiSsh.needs_serial());
        assert!(!Phase::Backup.needs_serial());
        assert!(!Phase::Verify.needs_serial());
    }

    #[test]
    fn root_subset_excludes_install_daemon() {
        let selected = Phase::select_subset(&Phase::ROOT_PHASES, None, None).unwrap();
        assert!(!selected.contains(&Phase::InstallDaemon));
        assert_eq!(selected, Phase::ROOT_PHASES);
    }

    #[test]
    fn root_subset_supports_from_override() {
        let selected =
            Phase::select_subset(&Phase::ROOT_PHASES, Some(Phase::Configure), None).unwrap();
        assert_eq!(
            selected,
            vec![Phase::Configure, Phase::FlashRootfs, Phase::Verify]
        );
    }

    #[test]
    fn subset_rejects_disjoint_range() {
        let err = Phase::select_subset(
            &Phase::ROOT_PHASES,
            Some(Phase::InstallDaemon),
            Some(Phase::InstallDaemon),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no phases in this workflow"));
    }
}
