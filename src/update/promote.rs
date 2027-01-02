use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::ntp;
use crate::state::SharedState;
use crate::sysinfo;
use crate::update::backup::{arm_repair_script, disarm_repair_script, find_latest_verified_backup};
use crate::update::sd::{
    classify_sd, write_fsync_readback_verify, SdHealth, TIER1_MIN_FREE_BYTES, TIER2_MIN_FREE_BYTES,
};
use crate::update::verify::{
    normalize_sha256_hex, sha256_bytes, sha256_file, to_hex, verify_file_sha256,
    verify_squashfs_v4_xz_file, verify_static_arm32_elf_bytes, verify_static_arm32_elf_file,
    MAX_DAEMON_BYTES, MTD4_MAX_BYTES, MTD4_MIN_BYTES,
};
use crate::update::{
    append_quarantine, check_root_integrity, clear_quarantine as clear_quarantine_file,
    read_quarantine, sync_parent_dir, write_bytes_atomic, FlashStatus, StagedBinaryInfo,
    UpdateManager, UpdatePaths, UpdateState,
};

pub const TIER1_MIN_MEM_KB: u64 = 16 * 1024; // 16 MiB
pub const TIER2_MIN_MEM_KB: u64 = 24 * 1024; // 24 MiB
pub const MIN_SOAK_SECS: u64 = 86_400; // 24 hours
pub const MAX_TOOL_BYTES: usize = 8 * 1024 * 1024; // 8 MiB

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const UNSQUASHFS_TIMEOUT: Duration = Duration::from_secs(60);
const MKSQUASHFS_TIMEOUT: Duration = Duration::from_secs(180);
const CMD_POLL_INTERVAL: Duration = Duration::from_millis(25);
const POST_FLASH_MCU_WAIT_SECS: u64 = 60;
const RESTART_DELAY: Duration = Duration::from_millis(500);

const TMP_STAGE_PATH: &str = "/tmp/libre-nibbles.stage";
const TMP_RESTART_FLAG: &str = "/tmp/libre-nibbles.restart";
const TMP_MTD4_PATH: &str = "/tmp/mtd4.new.bin";
const TMP_EXTRACT_DIR: &str = "/tmp/libre-nibbles.mtd4check";
const TMP_CUSFM_ROOT_DIR: &str = "/tmp/cusfm-root";
const TMP_FLASH_SCRIPT_PATH: &str = "/tmp/flash-mtd4.sh";

const UNSQUASHFS_MEM: &str = "16M";
const MKSQUASHFS_MEM: &str = "8M";
const EMBEDDED_FLASH_MTD4_SH: &str = include_str!("../../deploy/flash-mtd4.sh");

const REPAIR_SCRIPT_DISABLED: &str = "repair.sh.disabled";
const STAGED_BIN_NAME: &str = "libre-nibbles.new";
const ACTIVE_BIN_NAME: &str = "libre-nibbles";
const ACTIVE_SHA_NAME: &str = "libre-nibbles.sha256";
const STAGED_MTD4_NAME: &str = "mtd4.new.bin";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromoteGate {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    pub overridable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromoteReadiness {
    pub ready: bool,
    pub gates: Vec<PromoteGate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingMarker {
    sha256: String,
    version: Option<String>,
    started_at_unix: u64,
    prev_exists: bool,
}

/// Evaluates all 8 Tier 2 (`mtd4`) promotion preflight gates.
pub fn evaluate_promote_gates(
    paths: &UpdatePaths,
    binary_source: &str,
    sd_fallback_active: bool,
    strict_healthy: bool,
    soak_secs: u64,
    mem_available_kb: u64,
    allow_short_soak: bool,
) -> PromoteReadiness {
    let sd_status = classify_sd(paths, TIER2_MIN_FREE_BYTES);
    let sd_ok = sd_status.health == SdHealth::Healthy;

    let backup_opt = find_latest_verified_backup(paths);
    let repair_disabled = paths.sd_repair_dir.join(REPAIR_SCRIPT_DISABLED);
    let repair_ok = repair_disabled.is_file();
    let backup_and_repair_ok = backup_opt.is_some() && repair_ok;
    let backup_detail = match (backup_opt.as_ref(), repair_ok) {
        (Some(b), true) => format!("verified backup {} and repair.sh.disabled present", b.id),
        (None, true) => "no verified backup found on SD".to_string(),
        (Some(b), false) => format!(
            "verified backup {} present, but {} missing",
            b.id,
            repair_disabled.display()
        ),
        (None, false) => "no verified backup and repair.sh.disabled missing".to_string(),
    };

    let root_report = check_root_integrity(paths);
    let root_detail = if root_report.ok {
        "all root/SSH/boot/config checks passed".to_string()
    } else {
        let failing: Vec<&str> = root_report
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.name)
            .collect();
        format!("failing checks: {}", failing.join(", "))
    };

    let soak_ok = soak_secs >= MIN_SOAK_SECS || allow_short_soak;
    let soak_detail = if soak_secs >= MIN_SOAK_SECS {
        format!("soak {soak_secs}s >= {MIN_SOAK_SECS}s")
    } else if allow_short_soak {
        format!("soak {soak_secs}s < {MIN_SOAK_SECS}s (overridden via allow_short_soak)")
    } else {
        format!("soak {soak_secs}s < {MIN_SOAK_SECS}s required")
    };

    let gates = vec![
        PromoteGate {
            name: "binary_source_sd",
            ok: binary_source == "sd",
            detail: format!("active binary_source is '{binary_source}' (expected 'sd')"),
            overridable: false,
        },
        PromoteGate {
            name: "no_sd_fallback",
            ok: !sd_fallback_active,
            detail: if sd_fallback_active {
                "SD fallback flag is active".to_string()
            } else {
                "SD fallback flag not active".to_string()
            },
            overridable: false,
        },
        PromoteGate {
            name: "strict_health",
            ok: strict_healthy,
            detail: if strict_healthy {
                "strict /health check passed".to_string()
            } else {
                "strict /health check is degraded".to_string()
            },
            overridable: false,
        },
        PromoteGate {
            name: "soak_duration",
            ok: soak_ok,
            detail: soak_detail,
            overridable: true,
        },
        PromoteGate {
            name: "sd_health",
            ok: sd_ok,
            detail: sd_status.message,
            overridable: false,
        },
        PromoteGate {
            name: "backup_and_repair",
            ok: backup_and_repair_ok,
            detail: backup_detail,
            overridable: false,
        },
        PromoteGate {
            name: "root_integrity",
            ok: root_report.ok,
            detail: root_detail,
            overridable: false,
        },
        PromoteGate {
            name: "mem_available",
            ok: mem_available_kb >= TIER2_MIN_MEM_KB,
            detail: format!("MemAvailable {mem_available_kb} KiB (need >= {TIER2_MIN_MEM_KB} KiB)"),
            overridable: false,
        },
    ];

    let ready = gates.iter().all(|g| g.ok);
    PromoteReadiness { ready, gates }
}

fn sd_error_status(health: SdHealth) -> u16 {
    if health == SdHealth::InsufficientSpace {
        507
    } else {
        503
    }
}

fn format_root_failures(paths: &UpdatePaths) -> Option<String> {
    let report = check_root_integrity(paths);
    if report.ok {
        return None;
    }
    let failing: Vec<&str> = report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name)
        .collect();
    Some(failing.join(", "))
}

fn parse_sha256_sidecar(path: &Path) -> Result<String, String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let first = raw
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("empty SHA-256 sidecar {}", path.display()))?;
    normalize_sha256_hex(first)
}

fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command {cmd:?}: {e}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("command timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(CMD_POLL_INTERVAL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting for command: {e}"));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn extract_version_token(output: &str) -> Option<String> {
    let mut parts = output.split_whitespace();
    let first = parts.next()?;
    if first == "libre-nibbles" {
        parts.next().map(str::to_string)
    } else {
        Some(first.to_string())
    }
}

fn version_matches(output: &str, want: &str) -> bool {
    let want = want.trim();
    if want.is_empty() {
        return false;
    }
    extract_version_token(output).as_deref() == Some(want)
}

fn probe_binary(path: &Path) -> Result<Option<String>, String> {
    let mut ver_cmd = Command::new(path);
    ver_cmd.arg("--version");
    let ver_out = run_command_with_timeout(&mut ver_cmd, PROBE_TIMEOUT)
        .map_err(|e| format!("--version probe failed: {e}"))?;
    if !ver_out.status.success() {
        let stderr = String::from_utf8_lossy(&ver_out.stderr);
        return Err(format!(
            "--version exited with {}: {}",
            ver_out.status,
            stderr.trim()
        ));
    }
    let ver_text = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();
    let detected_version = if ver_text.is_empty() {
        None
    } else {
        Some(ver_text)
    };

    let mut hc_cmd = Command::new(path);
    hc_cmd.args(["--health-check", "--help"]);
    let hc_out = run_command_with_timeout(&mut hc_cmd, PROBE_TIMEOUT)
        .map_err(|e| format!("--health-check --help probe failed: {e}"))?;
    if !hc_out.status.success() {
        let stderr = String::from_utf8_lossy(&hc_out.stderr);
        return Err(format!(
            "--health-check --help exited with {}: {}",
            hc_out.status,
            stderr.trim()
        ));
    }

    Ok(detected_version)
}

fn copy_file_fsync_readback(src: &Path, dst: &Path) -> Result<String, String> {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
    }
    let mut reader = File::open(src).map_err(|e| format!("open {} failed: {e}", src.display()))?;
    let mut writer =
        File::create(dst).map_err(|e| format!("create {} failed: {e}", dst.display()))?;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read {} failed: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write {} failed: {e}", dst.display()))?;
    }
    writer
        .sync_all()
        .map_err(|e| format!("fsync {} failed: {e}", dst.display()))?;
    drop(writer);
    sha256_file(dst)
}

fn compute_md5_hex(path: &Path) -> Result<String, String> {
    let mut cmd = Command::new("md5sum");
    cmd.arg(path);
    match run_command_with_timeout(&mut cmd, Duration::from_secs(30)) {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let digest = text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(digest);
            }
            Err(format!("unexpected md5sum output for {}", path.display()))
        }
        _ => {
            let mut fallback = Command::new("md5");
            fallback.args(["-q"]).arg(path);
            let out = run_command_with_timeout(&mut fallback, Duration::from_secs(30))
                .map_err(|e| format!("failed to compute md5 for {}: {e}", path.display()))?;
            if !out.status.success() {
                return Err(format!("md5 exited with {}", out.status));
            }
            let digest = String::from_utf8_lossy(&out.stdout)
                .trim()
                .to_ascii_lowercase();
            if digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                Ok(digest)
            } else {
                Err(format!("unexpected md5 output for {}", path.display()))
            }
        }
    }
}

fn touch_restart_and_schedule_exit(flag_path: &Path) {
    let _ = fs::write(flag_path, "");
    tokio::spawn(async {
        tokio::time::sleep(RESTART_DELAY).await;
        info!("sending self SIGTERM for clean watchdog handoff");
        unsafe {
            libc::kill(libc::getpid(), libc::SIGTERM);
        }
    });
}

async fn strict_healthy_now(shared: &SharedState) -> bool {
    let st = shared.state.read().await;
    st.mcu_connected && st.camera.rtsp_online && !st.fault_active
}

fn current_soak_secs(state: &UpdateState, binary_source: &str) -> u64 {
    if binary_source != "sd" {
        return 0;
    }
    state
        .soak_started_at_unix
        .map(|started| ntp::now_unix_secs().saturating_sub(started))
        .unwrap_or(0)
}

/// Validates and stages a new static ARM32 `libre-nibbles` binary for Tier 1 SD activation.
pub async fn stage_binary(
    mgr: &UpdateManager,
    data: &[u8],
    expected_sha256: &str,
    target_version: Option<&str>,
    clear_quarantine: bool,
) -> Result<StagedBinaryInfo, (u16, String)> {
    let mem_kb = sysinfo::read_meminfo().2;
    stage_binary_inner(
        mgr,
        data,
        expected_sha256,
        target_version,
        clear_quarantine,
        mem_kb,
    )
    .await
}

pub(crate) async fn stage_binary_inner(
    mgr: &UpdateManager,
    data: &[u8],
    expected_sha256: &str,
    target_version: Option<&str>,
    clear_quarantine: bool,
    mem_available_kb: u64,
) -> Result<StagedBinaryInfo, (u16, String)> {
    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    let paths = mgr.paths().clone();
    let expected = normalize_sha256_hex(expected_sha256).map_err(|e| (400, e))?;

    if data.is_empty() {
        return Err((400, "binary payload is empty".to_string()));
    }
    if data.len() > MAX_DAEMON_BYTES {
        return Err((
            413,
            format!(
                "binary size {} bytes exceeds maximum {MAX_DAEMON_BYTES} bytes",
                data.len()
            ),
        ));
    }

    mgr.set_job(
        "stage",
        "validating",
        Some("checking hash and ELF header".to_string()),
    );
    let actual_in_mem = to_hex(&sha256_bytes(data));
    if actual_in_mem != expected {
        mgr.clear_job();
        return Err((
            400,
            format!("SHA-256 mismatch: expected {expected}, got {actual_in_mem}"),
        ));
    }

    let quarantine = read_quarantine(&paths.quarantine_file);
    if !clear_quarantine && quarantine.iter().any(|h| h == &expected) {
        mgr.clear_job();
        return Err((
            409,
            format!("binary {expected} is quarantined; pass clear_quarantine=true to override"),
        ));
    }

    if let Err(e) = verify_static_arm32_elf_bytes(data) {
        mgr.clear_job();
        return Err((400, format!("ELF validation failed: {e}")));
    }

    let sd_status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
    if sd_status.health != SdHealth::Healthy {
        mgr.clear_job();
        return Err((sd_error_status(sd_status.health), sd_status.message));
    }

    if find_latest_verified_backup(&paths).is_none() {
        mgr.clear_job();
        return Err((
            409,
            "no verified flash backup on SD; create a backup before staging".to_string(),
        ));
    }

    if let Some(failing) = format_root_failures(&paths) {
        mgr.clear_job();
        return Err((409, format!("root integrity check failed: {failing}")));
    }

    if mem_available_kb < TIER1_MIN_MEM_KB {
        mgr.clear_job();
        return Err((
            503,
            format!(
                "insufficient memory: MemAvailable {mem_available_kb} KiB < {TIER1_MIN_MEM_KB} KiB"
            ),
        ));
    }

    mgr.set_job(
        "stage",
        "writing_sd",
        Some("writing and verifying on SD".to_string()),
    );
    let payload = data.to_vec();
    let expected_clone = expected.clone();
    let target_ver = target_version
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let paths_clone = paths.clone();
    let mgr_job = mgr.clone();

    let res = tokio::task::spawn_blocking(move || -> Result<StagedBinaryInfo, (u16, String)> {
        let staged_path = paths_clone.sd_staging.join(STAGED_BIN_NAME);
        let written_sha = write_fsync_readback_verify(&staged_path, &payload)
            .map_err(|e| (503, format!("SD write/readback failed: {e}")))?;
        if written_sha != expected_clone {
            let _ = fs::remove_file(&staged_path);
            return Err((
                503,
                format!(
                    "SD readback SHA-256 mismatch: expected {expected_clone}, got {written_sha}"
                ),
            ));
        }
        let _ = fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o755));
        sync_parent_dir(&paths_clone.sd_staging);

        if let Err(e) = verify_static_arm32_elf_file(&staged_path) {
            let _ = fs::remove_file(&staged_path);
            return Err((400, format!("staged ELF verification failed: {e}")));
        }

        mgr_job.set_job(
            "stage",
            "probing",
            Some("running --version and --health-check --help in RAM".to_string()),
        );
        let tmp_stage = Path::new(TMP_STAGE_PATH);
        let probe_res = (|| -> Result<Option<String>, String> {
            let ram_sha = copy_file_fsync_readback(&staged_path, tmp_stage)?;
            if ram_sha != expected_clone {
                return Err(format!(
                    "RAM copy SHA-256 mismatch: expected {expected_clone}, got {ram_sha}"
                ));
            }
            fs::set_permissions(tmp_stage, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod {} failed: {e}", tmp_stage.display()))?;
            let detected = probe_binary(tmp_stage)?;
            if let Some(ref want) = target_ver {
                let got = detected.as_deref().unwrap_or("");
                if !version_matches(got, want) {
                    return Err(format!(
                        "version mismatch: expected '{want}', probe returned '{got}'"
                    ));
                }
            }
            Ok(detected)
        })();
        let _ = fs::remove_file(tmp_stage);

        let detected_version = match probe_res {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&staged_path);
                return Err((400, format!("staged binary probe failed: {e}")));
            }
        };

        if clear_quarantine {
            clear_quarantine_file(&paths_clone.quarantine_file, Some(&expected_clone))
                .map_err(|e| (500, format!("failed to clear quarantine: {e}")))?;
        }

        let info = StagedBinaryInfo {
            sha256: expected_clone,
            version: target_ver.or(detected_version),
            size_bytes: payload.len() as u64,
            staged_at_unix: ntp::now_unix_secs(),
        };

        let mut st = UpdateState::load(&paths_clone.update_state);
        st.staged = Some(info.clone());
        st.save_atomic(&paths_clone.update_state)
            .map_err(|e| (500, format!("failed to persist update state: {e}")))?;

        Ok(info)
    })
    .await
    .map_err(|e| (500, format!("stage task panicked: {e}")))?;

    mgr.clear_job();
    res
}

/// Atomically activates the staged SD binary, saves the previous SD binary for rollback,
/// writes `.nibbles-update/pending`, touches `/tmp/libre-nibbles.restart`, and exits cleanly.
pub async fn apply_staged(mgr: &UpdateManager) -> Result<(), (u16, String)> {
    apply_staged_inner(mgr, Path::new(TMP_RESTART_FLAG), true).await
}

pub(crate) async fn apply_staged_inner(
    mgr: &UpdateManager,
    restart_flag: &Path,
    trigger_restart: bool,
) -> Result<(), (u16, String)> {
    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    let paths = mgr.paths().clone();
    let sd_status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
    if sd_status.health != SdHealth::Healthy {
        return Err((sd_error_status(sd_status.health), sd_status.message));
    }
    if let Some(failing) = format_root_failures(&paths) {
        return Err((409, format!("root integrity check failed: {failing}")));
    }

    let state = UpdateState::load(&paths.update_state);
    let staged = state
        .staged
        .ok_or_else(|| (409, "no staged SD binary ready to apply".to_string()))?;

    mgr.set_job(
        "apply",
        "swapping",
        Some("activating staged SD binary".to_string()),
    );
    let paths_clone = paths.clone();
    let staged_clone = staged.clone();

    let res = tokio::task::spawn_blocking(move || -> Result<(), (u16, String)> {
        let staged_path = paths_clone.sd_staging.join(STAGED_BIN_NAME);
        verify_file_sha256(&staged_path, &staged_clone.sha256)
            .map_err(|e| (409, format!("staged binary integrity failed: {e}")))?;
        verify_static_arm32_elf_file(&staged_path)
            .map_err(|e| (400, format!("staged binary ELF check failed: {e}")))?;

        let prev_exists = if paths_clone.sd_active_bin.is_file() {
            let prev_bytes = fs::read(&paths_clone.sd_active_bin)
                .map_err(|e| (503, format!("failed reading active SD binary: {e}")))?;
            if prev_bytes.len() > MAX_DAEMON_BYTES {
                return Err((409, "active SD binary exceeds MAX_DAEMON_BYTES".to_string()));
            }
            let prev_expected = to_hex(&sha256_bytes(&prev_bytes));
            let prev_bin_path = paths_clone.sd_prev_dir.join(ACTIVE_BIN_NAME);
            let prev_sha = write_fsync_readback_verify(&prev_bin_path, &prev_bytes)
                .map_err(|e| (503, format!("failed backing up active SD binary: {e}")))?;
            if prev_sha != prev_expected {
                return Err((503, "prev SD backup readback SHA-256 mismatch".to_string()));
            }
            let _ = fs::set_permissions(&prev_bin_path, fs::Permissions::from_mode(0o755));
            let prev_sha_path = paths_clone.sd_prev_dir.join(ACTIVE_SHA_NAME);
            write_bytes_atomic(
                &prev_sha_path,
                format!("{prev_sha}  {ACTIVE_BIN_NAME}\n").as_bytes(),
            )
            .map_err(|e| (503, format!("failed writing prev sha256: {e}")))?;
            sync_parent_dir(&paths_clone.sd_prev_dir);
            true
        } else {
            false
        };

        let pending = PendingMarker {
            sha256: staged_clone.sha256.clone(),
            version: staged_clone.version.clone(),
            started_at_unix: ntp::now_unix_secs(),
            prev_exists,
        };
        let pending_bytes = serde_json::to_vec_pretty(&pending)
            .map_err(|e| (500, format!("failed serializing pending marker: {e}")))?;
        write_bytes_atomic(&paths_clone.sd_pending, &pending_bytes)
            .map_err(|e| (503, format!("failed writing pending marker: {e}")))?;

        let new_bytes = fs::read(&staged_path)
            .map_err(|e| (503, format!("failed reading staged binary: {e}")))?;
        let swap_tmp = paths_clone.sd_root.join(STAGED_BIN_NAME);
        let swap_sha = write_fsync_readback_verify(&swap_tmp, &new_bytes)
            .map_err(|e| (503, format!("failed writing {}: {e}", swap_tmp.display())))?;
        if swap_sha != staged_clone.sha256 {
            let _ = fs::remove_file(&swap_tmp);
            return Err((503, "swap temp readback SHA-256 mismatch".to_string()));
        }
        let _ = fs::set_permissions(&swap_tmp, fs::Permissions::from_mode(0o755));
        fs::rename(&swap_tmp, &paths_clone.sd_active_bin).map_err(|e| {
            let _ = fs::remove_file(&swap_tmp);
            (503, format!("atomic swap failed: {e}"))
        })?;
        write_bytes_atomic(
            &paths_clone.sd_active_sha,
            format!("{}  {ACTIVE_BIN_NAME}\n", staged_clone.sha256).as_bytes(),
        )
        .map_err(|e| (503, format!("failed writing active sha256: {e}")))?;
        sync_parent_dir(&paths_clone.sd_root);
        let _ = fs::remove_file(&staged_path);

        let mut next_state = UpdateState::load(&paths_clone.update_state);
        next_state.active_pending = Some(staged_clone);
        next_state.staged = None;
        next_state.soak_started_at_unix = Some(ntp::now_unix_secs());
        next_state
            .save_atomic(&paths_clone.update_state)
            .map_err(|e| (500, format!("failed persisting update state: {e}")))?;

        Ok(())
    })
    .await
    .map_err(|e| (500, format!("apply task panicked: {e}")))?;

    mgr.clear_job();
    res?;

    if trigger_restart {
        touch_restart_and_schedule_exit(restart_flag);
    } else {
        let _ = fs::write(restart_flag, "");
    }
    Ok(())
}

/// Rolls back either to `"prev_sd"` (verified previous SD binary) or `"flash"`
/// (quarantining the active SD SHA-256 and restarting on immutable `/fm/usr/bin/libre-nibbles`).
pub async fn rollback(mgr: &UpdateManager, target: &str) -> Result<(), (u16, String)> {
    rollback_inner(mgr, target, Path::new(TMP_RESTART_FLAG), true).await
}

pub(crate) async fn rollback_inner(
    mgr: &UpdateManager,
    target: &str,
    restart_flag: &Path,
    trigger_restart: bool,
) -> Result<(), (u16, String)> {
    if target != "prev_sd" && target != "flash" {
        return Err((
            400,
            format!("invalid rollback target '{target}' (expected 'prev_sd' or 'flash')"),
        ));
    }

    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    let paths = mgr.paths().clone();
    mgr.set_job(
        "rollback",
        target,
        Some(format!("rolling back to {target}")),
    );

    let res = match target {
        "prev_sd" => {
            let sd_status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
            if sd_status.health != SdHealth::Healthy {
                mgr.clear_job();
                return Err((sd_error_status(sd_status.health), sd_status.message));
            }
            let prev_bin = paths.sd_prev_dir.join(ACTIVE_BIN_NAME);
            let prev_sha_path = paths.sd_prev_dir.join(ACTIVE_SHA_NAME);
            let expected_sha = parse_sha256_sidecar(&prev_sha_path)
                .map_err(|e| (409, format!("no valid previous SD checksum: {e}")))?;
            verify_file_sha256(&prev_bin, &expected_sha)
                .map_err(|e| (409, format!("previous SD binary failed verification: {e}")))?;
            verify_static_arm32_elf_file(&prev_bin)
                .map_err(|e| (409, format!("previous SD binary failed ELF check: {e}")))?;

            let prev_bytes = fs::read(&prev_bin)
                .map_err(|e| (503, format!("failed reading previous SD binary: {e}")))?;
            let swap_tmp = paths.sd_root.join(STAGED_BIN_NAME);
            let written_sha = write_fsync_readback_verify(&swap_tmp, &prev_bytes)
                .map_err(|e| (503, format!("failed restoring previous SD binary: {e}")))?;
            if written_sha != expected_sha {
                let _ = fs::remove_file(&swap_tmp);
                mgr.clear_job();
                return Err((
                    503,
                    "restored SD binary readback SHA-256 mismatch".to_string(),
                ));
            }
            let _ = fs::set_permissions(&swap_tmp, fs::Permissions::from_mode(0o755));
            fs::rename(&swap_tmp, &paths.sd_active_bin).map_err(|e| {
                let _ = fs::remove_file(&swap_tmp);
                (503, format!("atomic rollback rename failed: {e}"))
            })?;
            write_bytes_atomic(
                &paths.sd_active_sha,
                format!("{expected_sha}  {ACTIVE_BIN_NAME}\n").as_bytes(),
            )
            .map_err(|e| (503, format!("failed writing active sha256: {e}")))?;
            sync_parent_dir(&paths.sd_root);
            let _ = fs::remove_file(&paths.sd_pending);

            let mut st = UpdateState::load(&paths.update_state);
            st.active_pending = None;
            st.last_known_good_sd = Some(expected_sha);
            st.soak_started_at_unix = Some(ntp::now_unix_secs());
            st.save_atomic(&paths.update_state)
                .map_err(|e| (500, format!("failed saving update state: {e}")))?;
            Ok(())
        }
        "flash" => {
            let active_sha = if paths.sd_active_bin.is_file() {
                sha256_file(&paths.sd_active_bin).ok()
            } else {
                parse_sha256_sidecar(&paths.sd_active_sha).ok()
            };
            if let Some(sha) = active_sha {
                append_quarantine(&paths.quarantine_file, &sha)
                    .map_err(|e| (500, format!("failed quarantining active SD binary: {e}")))?;
            }
            let _ = fs::remove_file(&paths.sd_pending);

            let mut st = UpdateState::load(&paths.update_state);
            st.active_pending = None;
            st.soak_started_at_unix = None;
            st.save_atomic(&paths.update_state)
                .map_err(|e| (500, format!("failed saving update state: {e}")))?;
            Ok(())
        }
        _ => unreachable!(),
    };

    mgr.clear_job();
    res?;

    if trigger_restart {
        touch_restart_and_schedule_exit(restart_flag);
    } else {
        let _ = fs::write(restart_flag, "");
    }
    Ok(())
}

fn expected_tool_version_prefix(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "unsquashfs" => Some("unsquashfs version"),
        "mksquashfs" => Some("mksquashfs version"),
        _ => None,
    }
}

fn verify_tool_identity(tool_name: &str, output: &Output) -> Result<(), String> {
    let prefix = expected_tool_version_prefix(tool_name)
        .ok_or_else(|| format!("unknown tool name '{tool_name}'"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(format!(
            "{tool_name} -version exited with {}: {detail}",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let matches =
        stdout.trim_start().starts_with(prefix) || stderr.trim_start().starts_with(prefix);
    if !matches {
        let sample = if !stdout.trim().is_empty() {
            stdout.lines().next().unwrap_or("").trim()
        } else {
            stderr.lines().next().unwrap_or("").trim()
        };
        return Err(format!(
            "unexpected {tool_name} -version output (expected prefix '{prefix}', got '{sample}')"
        ));
    }
    Ok(())
}

fn probe_tool_identity(tool_name: &str, tool_path: &Path) -> Result<(), String> {
    let mut cmd = Command::new(tool_path);
    cmd.arg("-version");
    let out = run_command_with_timeout(&mut cmd, PROBE_TIMEOUT)
        .map_err(|e| format!("{tool_name} -version probe failed: {e}"))?;
    verify_tool_identity(tool_name, &out)
}

/// Uploads and verifies a static ARM32 `unsquashfs` or `mksquashfs` binary into `sd_tools_dir`.
pub async fn stage_tool(
    mgr: &UpdateManager,
    tool_name: &str,
    data: &[u8],
    expected_sha256: &str,
) -> Result<(), (u16, String)> {
    if tool_name != "unsquashfs" && tool_name != "mksquashfs" {
        return Err((
            400,
            format!("invalid tool name '{tool_name}' (expected 'unsquashfs' or 'mksquashfs')"),
        ));
    }

    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    let expected = normalize_sha256_hex(expected_sha256).map_err(|e| (400, e))?;
    if data.is_empty() {
        return Err((400, "tool payload is empty".to_string()));
    }
    if data.len() > MAX_TOOL_BYTES {
        return Err((
            413,
            format!(
                "tool size {} bytes exceeds maximum {MAX_TOOL_BYTES} bytes",
                data.len()
            ),
        ));
    }
    let actual = to_hex(&sha256_bytes(data));
    if actual != expected {
        return Err((
            400,
            format!("tool SHA-256 mismatch: expected {expected}, got {actual}"),
        ));
    }
    verify_static_arm32_elf_bytes(data)
        .map_err(|e| (400, format!("tool ELF validation failed: {e}")))?;

    let paths = mgr.paths().clone();
    let sd_status = classify_sd(&paths, TIER1_MIN_FREE_BYTES);
    if sd_status.health != SdHealth::Healthy {
        return Err((sd_error_status(sd_status.health), sd_status.message));
    }

    let tool_path = paths.sd_tools_dir.join(tool_name);
    let written_sha = write_fsync_readback_verify(&tool_path, data)
        .map_err(|e| (503, format!("failed writing tool to SD: {e}")))?;
    if written_sha != expected {
        let _ = fs::remove_file(&tool_path);
        return Err((503, "tool readback SHA-256 mismatch".to_string()));
    }
    let _ = fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755));
    sync_parent_dir(&paths.sd_tools_dir);

    if let Err(e) = verify_static_arm32_elf_file(&tool_path) {
        let _ = fs::remove_file(&tool_path);
        return Err((400, format!("staged tool ELF check failed: {e}")));
    }

    let tool_name_owned = tool_name.to_string();
    let tool_path_probe = tool_path.clone();
    let probe_res = tokio::task::spawn_blocking(move || {
        probe_tool_identity(&tool_name_owned, &tool_path_probe)
    })
    .await
    .map_err(|e| {
        let _ = fs::remove_file(&tool_path);
        sync_parent_dir(&paths.sd_tools_dir);
        (500, format!("tool identity probe task panicked: {e}"))
    })?;
    if let Err(e) = probe_res {
        let _ = fs::remove_file(&tool_path);
        sync_parent_dir(&paths.sd_tools_dir);
        return Err((400, format!("tool identity verification failed: {e}")));
    }
    Ok(())
}

fn verify_mtd4_image_with_unsquashfs(
    mtd4_path: &Path,
    unsquashfs_bin: Option<&Path>,
    expected_bin_sha: Option<&str>,
    expected_version: Option<&str>,
    extract_dir: &Path,
) -> Result<Option<String>, String> {
    verify_squashfs_v4_xz_file(mtd4_path)?;

    let Some(unsquashfs) = unsquashfs_bin else {
        return Ok(None);
    };

    let mut list_cmd = Command::new(unsquashfs);
    list_cmd.args(["-mem", UNSQUASHFS_MEM, "-l"]).arg(mtd4_path);
    let list_out = run_command_with_timeout(&mut list_cmd, UNSQUASHFS_TIMEOUT)
        .map_err(|e| format!("unsquashfs -l failed: {e}"))?;
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr);
        return Err(format!(
            "unsquashfs -l exited with {}: {}",
            list_out.status,
            stderr.trim()
        ));
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    for required in [
        "usr/bin/sepcamera",
        "usr/bin/libre-nibbles",
        "system/modules",
    ] {
        if !listing.lines().any(|line| line.contains(required)) {
            return Err(format!("mtd4 listing missing required entry '{required}'"));
        }
    }

    let _ = fs::remove_dir_all(extract_dir);
    let extract_res = (|| -> Result<Option<String>, String> {
        let mut ext_cmd = Command::new(unsquashfs);
        ext_cmd
            .args(["-mem", UNSQUASHFS_MEM, "-f", "-d"])
            .arg(extract_dir)
            .arg(mtd4_path)
            .arg("usr/bin/libre-nibbles");
        let ext_out = run_command_with_timeout(&mut ext_cmd, UNSQUASHFS_TIMEOUT)
            .map_err(|e| format!("unsquashfs extract failed: {e}"))?;
        if !ext_out.status.success() {
            let stderr = String::from_utf8_lossy(&ext_out.stderr);
            return Err(format!(
                "unsquashfs extract exited with {}: {}",
                ext_out.status,
                stderr.trim()
            ));
        }

        let extracted = extract_dir.join("usr/bin/libre-nibbles");
        verify_static_arm32_elf_file(&extracted)?;
        if let Some(want_sha) = expected_bin_sha {
            verify_file_sha256(&extracted, want_sha)?;
        }
        let _ = fs::set_permissions(&extracted, fs::Permissions::from_mode(0o755));
        let mut ver_cmd = Command::new(&extracted);
        ver_cmd.arg("--version");
        let ver_out = run_command_with_timeout(&mut ver_cmd, PROBE_TIMEOUT)
            .map_err(|e| format!("extracted binary --version failed: {e}"))?;
        if !ver_out.status.success() {
            return Err(format!(
                "extracted binary --version exited with {}",
                ver_out.status
            ));
        }
        let got = String::from_utf8_lossy(&ver_out.stdout);
        if let Some(want_ver) = expected_version {
            if !version_matches(&got, want_ver) {
                return Err(format!(
                    "extracted binary version mismatch: expected '{want_ver}', got '{}'",
                    got.trim()
                ));
            }
        }
        Ok(extract_version_token(&got))
    })();
    let _ = fs::remove_dir_all(extract_dir);
    extract_res
}

fn resolve_flash_mtd4_script(paths: &UpdatePaths, fallback_path: &Path) -> Result<PathBuf, String> {
    let ext_script = paths.ext_dir.join("flash-mtd4.sh");
    if ext_script.is_file() {
        return Ok(ext_script);
    }
    if let Some(fm_bin_dir) = paths.flash_bin.parent() {
        let fm_script = fm_bin_dir.join("flash-mtd4.sh");
        if fm_script.is_file() {
            return Ok(fm_script);
        }
    }
    warn!(
        fallback = %fallback_path.display(),
        "flash-mtd4.sh not found in /ext/etc/libre-nibbles or /fm/usr/bin; extracting embedded copy"
    );
    write_bytes_atomic(fallback_path, EMBEDDED_FLASH_MTD4_SH.as_bytes())
        .map_err(|e| format!("failed writing embedded {}: {e}", fallback_path.display()))?;
    fs::set_permissions(fallback_path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed chmod 0755 on {}: {e}", fallback_path.display()))?;
    Ok(fallback_path.to_path_buf())
}

fn save_flash_status(paths: &UpdatePaths, status: &FlashStatus) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(status)
        .map_err(|e| format!("failed serializing FlashStatus: {e}"))?;
    write_bytes_atomic(&paths.sd_last_flash_json, &bytes)?;

    let mut st = UpdateState::load(&paths.update_state);
    st.last_flash_result = Some(status.clone());
    st.save_atomic(&paths.update_state)?;
    Ok(())
}

fn stage_ram_arm_and_launch_flash(
    paths: &UpdatePaths,
    staged_mtd4: &Path,
    tmp_mtd4: &Path,
    expected_mtd4_sha: &str,
    target_version: Option<String>,
) -> Result<FlashStatus, (u16, String)> {
    let script_path =
        resolve_flash_mtd4_script(paths, Path::new(TMP_FLASH_SCRIPT_PATH)).map_err(|e| (500, e))?;

    let ram_sha = copy_file_fsync_readback(staged_mtd4, tmp_mtd4)
        .map_err(|e| (503, format!("failed copying mtd4 image to RAM: {e}")))?;
    if ram_sha != expected_mtd4_sha {
        let _ = fs::remove_file(tmp_mtd4);
        return Err((
            503,
            format!("RAM mtd4 SHA-256 mismatch: expected {expected_mtd4_sha}, got {ram_sha}"),
        ));
    }

    let md5_hex = match compute_md5_hex(tmp_mtd4) {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_file(tmp_mtd4);
            return Err((500, e));
        }
    };

    if let Err(e) = arm_repair_script(paths) {
        let _ = fs::remove_file(tmp_mtd4);
        return Err((500, format!("failed arming repair.sh: {e}")));
    }

    let status = FlashStatus {
        state: "in_progress".to_string(),
        target_version,
        target_sha256: Some(expected_mtd4_sha.to_string()),
        updated_at_unix: ntp::now_unix_secs(),
        detail: Some("launched flash-mtd4.sh".to_string()),
    };
    if let Err(e) = save_flash_status(paths, &status) {
        let _ = disarm_repair_script(paths);
        let _ = fs::remove_file(tmp_mtd4);
        return Err((500, format!("failed recording in_progress status: {e}")));
    }

    let log_path = paths.last_flash_log.display().to_string();
    let launch = Command::new("sh")
        .args([
            "-c",
            "(sh \"$1\" \"$2\" \"$3\" \"$4\" </dev/null >>\"$5\" 2>&1 &)",
            "_",
            &script_path.display().to_string(),
            &tmp_mtd4.display().to_string(),
            &md5_hex,
            expected_mtd4_sha,
            &log_path,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let launch_err = match launch {
        Ok(exit) if exit.success() => None,
        Ok(exit) => Some(format!("flash-mtd4.sh launcher exited with {exit}")),
        Err(e) => Some(format!("failed spawning flash-mtd4.sh: {e}")),
    };
    if let Some(detail) = launch_err {
        let _ = disarm_repair_script(paths);
        let _ = fs::remove_file(tmp_mtd4);
        let failed = FlashStatus {
            state: "failed".to_string(),
            target_version: status.target_version.clone(),
            target_sha256: status.target_sha256.clone(),
            updated_at_unix: ntp::now_unix_secs(),
            detail: Some(detail.clone()),
        };
        let _ = save_flash_status(paths, &failed);
        return Err((500, detail));
    }

    Ok(status)
}

async fn check_promote_preflight(
    mgr: &UpdateManager,
    confirm: bool,
    allow_short_soak: bool,
    mem_available_kb: u64,
) -> Result<(), (u16, String)> {
    if !confirm {
        return Err((412, "promotion requires explicit confirm=true".to_string()));
    }
    let paths = mgr.paths();
    let (binary_source, sd_fallback_active, strict_healthy) = {
        let st = mgr.shared().state.read().await;
        let healthy = st.mcu_connected && st.camera.rtsp_online && !st.fault_active;
        (st.binary_source.clone(), st.sd_fallback_active, healthy)
    };
    let update_state = UpdateState::load(&paths.update_state);
    let soak_secs = current_soak_secs(&update_state, &binary_source);
    let readiness = evaluate_promote_gates(
        paths,
        &binary_source,
        sd_fallback_active,
        strict_healthy,
        soak_secs,
        mem_available_kb,
        allow_short_soak,
    );
    if !readiness.ready {
        let failed: Vec<String> = readiness
            .gates
            .iter()
            .filter(|g| !g.ok)
            .map(|g| format!("{}: {}", g.name, g.detail))
            .collect();
        return Err((
            412,
            format!("promote preflight failed: {}", failed.join("; ")),
        ));
    }
    Ok(())
}

/// Tier 2 primary path: unpacks verified backup `mtd4_CUSFM.bin`, swaps in the active SD
/// `libre-nibbles` binary, repacks with constrained XZ settings, verifies thoroughly,
/// copies to RAM, arms `repair.sh`, and launches detached `flash-mtd4.sh`.
pub async fn promote_on_device(
    mgr: &UpdateManager,
    confirm: bool,
    allow_short_soak: bool,
) -> Result<FlashStatus, (u16, String)> {
    promote_on_device_inner(
        mgr,
        confirm,
        allow_short_soak,
        sysinfo::read_meminfo().2,
        Path::new(TMP_CUSFM_ROOT_DIR),
        Path::new(TMP_MTD4_PATH),
        Path::new(TMP_EXTRACT_DIR),
    )
    .await
}

pub(crate) async fn promote_on_device_inner(
    mgr: &UpdateManager,
    confirm: bool,
    allow_short_soak: bool,
    mem_available_kb: u64,
    cusfm_root_dir: &Path,
    tmp_mtd4_path: &Path,
    tmp_extract_dir: &Path,
) -> Result<FlashStatus, (u16, String)> {
    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    check_promote_preflight(mgr, confirm, allow_short_soak, mem_available_kb).await?;

    let paths = mgr.paths().clone();
    let unsquashfs = paths.sd_tools_dir.join("unsquashfs");
    let mksquashfs = paths.sd_tools_dir.join("mksquashfs");
    if !unsquashfs.is_file() || !mksquashfs.is_file() {
        return Err((
            412,
            format!(
                "missing unsquashfs/mksquashfs in {}",
                paths.sd_tools_dir.display()
            ),
        ));
    }

    let backup = find_latest_verified_backup(&paths)
        .ok_or_else(|| (412, "no verified backup found on SD".to_string()))?;
    let active_version = {
        let st = mgr.shared().state.read().await;
        st.firmware_version.clone()
    };

    mgr.set_job(
        "promote",
        "repacking",
        Some("unpacking backup mtd4_CUSFM.bin".to_string()),
    );
    let mgr_job = mgr.clone();
    let cusfm_root = cusfm_root_dir.to_path_buf();
    let tmp_mtd4 = tmp_mtd4_path.to_path_buf();
    let extract_dir = tmp_extract_dir.to_path_buf();

    let res = tokio::task::spawn_blocking(move || -> Result<FlashStatus, (u16, String)> {
        let stock_mtd4 = PathBuf::from(&backup.dir).join("mtd4_CUSFM.bin");
        verify_file_sha256(&stock_mtd4, &backup.mtd4_sha256).map_err(|e| {
            (
                412,
                format!("backup mtd4_CUSFM.bin failed verification: {e}"),
            )
        })?;

        let active_sha = sha256_file(&paths.sd_active_bin)
            .map_err(|e| (503, format!("failed hashing active SD binary: {e}")))?;
        let sidecar_sha = parse_sha256_sidecar(&paths.sd_active_sha)
            .map_err(|e| (412, format!("invalid active SD sha256 sidecar: {e}")))?;
        if active_sha != sidecar_sha {
            return Err((
                412,
                format!("active SD binary mismatch: file={active_sha}, sidecar={sidecar_sha}"),
            ));
        }

        // Unpack into tmpfs (/tmp/cusfm-root) so POSIX symlinks and permissions survive;
        // FAT32 (/mnt/s0) cannot store symlinks.
        let staged_mtd4 = paths.sd_staging.join(STAGED_MTD4_NAME);
        let _ = fs::remove_dir_all(&cusfm_root);
        let _ = fs::remove_file(&staged_mtd4);
        fs::create_dir_all(&paths.sd_staging)
            .map_err(|e| (503, format!("failed creating staging dir: {e}")))?;

        let pack_res = (|| -> Result<String, String> {
            let mut unpack_cmd = Command::new(&unsquashfs);
            unpack_cmd
                .args(["-mem", UNSQUASHFS_MEM, "-f", "-d"])
                .arg(&cusfm_root)
                .arg(&stock_mtd4);
            let unpack_out = run_command_with_timeout(&mut unpack_cmd, UNSQUASHFS_TIMEOUT)?;
            if !unpack_out.status.success() {
                let stderr = String::from_utf8_lossy(&unpack_out.stderr);
                return Err(format!(
                    "unsquashfs failed ({}): {}",
                    unpack_out.status,
                    stderr.trim()
                ));
            }

            if !cusfm_root.join("usr/bin/sepcamera").exists() {
                return Err("unpacked mtd4 missing usr/bin/sepcamera".to_string());
            }
            if !cusfm_root.join("usr/bin/libre-nibbles").exists() {
                return Err("unpacked mtd4 missing usr/bin/libre-nibbles".to_string());
            }
            if !cusfm_root.join("system/modules").is_dir() {
                return Err("unpacked mtd4 missing system/modules/".to_string());
            }

            let target_bin = cusfm_root.join("usr/bin/libre-nibbles");
            let copied_sha = copy_file_fsync_readback(&paths.sd_active_bin, &target_bin)?;
            if copied_sha != active_sha {
                return Err(format!(
                    "copied libre-nibbles SHA-256 mismatch: expected {active_sha}, got {copied_sha}"
                ));
            }
            fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod target binary failed: {e}"))?;

            mgr_job.set_job(
                "promote",
                "repacking",
                Some("running mksquashfs (xz, 64K)".to_string()),
            );
            let mut pack_cmd = Command::new(&mksquashfs);
            pack_cmd.arg(&cusfm_root).arg(&staged_mtd4).args([
                "-comp",
                "xz",
                "-b",
                "65536",
                "-noappend",
                "-all-root",
                "-processors",
                "1",
                "-mem",
                MKSQUASHFS_MEM,
            ]);
            let pack_out = run_command_with_timeout(&mut pack_cmd, MKSQUASHFS_TIMEOUT)?;
            if !pack_out.status.success() {
                let stderr = String::from_utf8_lossy(&pack_out.stderr);
                return Err(format!(
                    "mksquashfs failed ({}): {}",
                    pack_out.status,
                    stderr.trim()
                ));
            }
            sha256_file(&staged_mtd4)
        })();

        // Always free tmpfs unpacked tree on both success and error before verifying
        // or copying mtd4.new.bin into /tmp RAM.
        let _ = fs::remove_dir_all(&cusfm_root);

        let mtd4_sha = match pack_res {
            Ok(s) => s,
            Err(e) => {
                let _ = fs::remove_file(&staged_mtd4);
                return Err((500, format!("mtd4 repack failed: {e}")));
            }
        };

        mgr_job.set_job(
            "promote",
            "verifying",
            Some("verifying repacked mtd4 image".to_string()),
        );
        if let Err(e) = verify_mtd4_image_with_unsquashfs(
            &staged_mtd4,
            Some(&unsquashfs),
            Some(&active_sha),
            Some(&active_version),
            &extract_dir,
        ) {
            let _ = fs::remove_file(&staged_mtd4);
            return Err((500, format!("repacked mtd4 verification failed: {e}")));
        }

        mgr_job.set_job(
            "promote",
            "flashing",
            Some("staging in RAM and launching flash-mtd4.sh".to_string()),
        );
        stage_ram_arm_and_launch_flash(
            &paths,
            &staged_mtd4,
            &tmp_mtd4,
            &mtd4_sha,
            Some(active_version),
        )
    })
    .await
    .map_err(|e| (500, format!("promote task panicked: {e}")))?;

    mgr.clear_job();
    res
}

/// Tier 2 fallback path: validates an uploaded pre-packed `mtd4.bin` through the exact same
/// preflight gates, SquashFS checks, RAM staging, `repair.sh` arming, and detached `flash-mtd4.sh`.
pub async fn promote_uploaded_mtd4(
    mgr: &UpdateManager,
    data: &[u8],
    expected_sha256: &str,
    confirm: bool,
    allow_short_soak: bool,
) -> Result<FlashStatus, (u16, String)> {
    promote_uploaded_mtd4_inner(
        mgr,
        data,
        expected_sha256,
        confirm,
        allow_short_soak,
        sysinfo::read_meminfo().2,
        Path::new(TMP_MTD4_PATH),
    )
    .await
}

pub(crate) async fn promote_uploaded_mtd4_inner(
    mgr: &UpdateManager,
    data: &[u8],
    expected_sha256: &str,
    confirm: bool,
    allow_short_soak: bool,
    mem_available_kb: u64,
    tmp_mtd4_path: &Path,
) -> Result<FlashStatus, (u16, String)> {
    let _guard = mgr.try_lock().ok_or_else(|| {
        (
            409,
            "another update operation is already in progress".to_string(),
        )
    })?;

    check_promote_preflight(mgr, confirm, allow_short_soak, mem_available_kb).await?;

    let expected = normalize_sha256_hex(expected_sha256).map_err(|e| (400, e))?;
    if data.len() > MTD4_MAX_BYTES {
        return Err((
            413,
            format!(
                "mtd4 image size {} exceeds maximum {MTD4_MAX_BYTES}",
                data.len()
            ),
        ));
    }
    if data.len() < MTD4_MIN_BYTES {
        return Err((
            400,
            format!(
                "mtd4 image size {} below minimum {MTD4_MIN_BYTES}",
                data.len()
            ),
        ));
    }
    let actual_in_mem = to_hex(&sha256_bytes(data));
    if actual_in_mem != expected {
        return Err((
            400,
            format!("mtd4 SHA-256 mismatch: expected {expected}, got {actual_in_mem}"),
        ));
    }

    let paths = mgr.paths().clone();
    let payload = data.to_vec();
    let tmp_mtd4 = tmp_mtd4_path.to_path_buf();

    mgr.set_job(
        "promote_upload",
        "verifying",
        Some("writing and verifying uploaded mtd4".to_string()),
    );
    let mgr_job = mgr.clone();

    let res = tokio::task::spawn_blocking(move || -> Result<FlashStatus, (u16, String)> {
        let staged_mtd4 = paths.sd_staging.join(STAGED_MTD4_NAME);
        let written_sha = write_fsync_readback_verify(&staged_mtd4, &payload)
            .map_err(|e| (503, format!("failed writing mtd4 to SD: {e}")))?;
        if written_sha != expected {
            let _ = fs::remove_file(&staged_mtd4);
            return Err((503, "mtd4 SD readback SHA-256 mismatch".to_string()));
        }

        let unsquashfs_tool = paths.sd_tools_dir.join("unsquashfs");
        let unsquashfs_opt = if unsquashfs_tool.is_file() {
            Some(unsquashfs_tool.as_path())
        } else {
            None
        };
        let target_version = verify_mtd4_image_with_unsquashfs(
            &staged_mtd4,
            unsquashfs_opt,
            None,
            None,
            Path::new(TMP_EXTRACT_DIR),
        )
        .map_err(|e| {
            let _ = fs::remove_file(&staged_mtd4);
            (400, format!("uploaded mtd4 verification failed: {e}"))
        })?;

        mgr_job.set_job(
            "promote_upload",
            "flashing",
            Some("staging in RAM and launching flash-mtd4.sh".to_string()),
        );
        stage_ram_arm_and_launch_flash(&paths, &staged_mtd4, &tmp_mtd4, &expected, target_version)
    })
    .await
    .map_err(|e| (500, format!("promote upload task panicked: {e}")))?;

    mgr.clear_job();
    res
}

/// Verifies post-flash health on startup when `last_flash.json` reports `"in_progress"`.
/// Disarms `repair.sh` -> `repair.sh.disabled` and records `"succeeded"` only after root
/// integrity, flash binary version, and MCU connectivity all pass.
pub async fn verify_post_flash_on_startup(mgr: UpdateManager) {
    let paths = mgr.paths().clone();
    let Ok(raw) = fs::read_to_string(&paths.sd_last_flash_json) else {
        return;
    };
    let Ok(status) = serde_json::from_str::<FlashStatus>(&raw) else {
        return;
    };
    if status.state != "in_progress" {
        return;
    }

    info!(
        target_version = ?status.target_version,
        "verifying post-flash mtd4 boot"
    );

    if let Some(failing) = format_root_failures(&paths) {
        error!(failing = %failing, "post-flash root integrity check failed; leaving repair.sh armed");
        let failed = FlashStatus {
            state: "failed".to_string(),
            target_version: status.target_version,
            target_sha256: status.target_sha256,
            updated_at_unix: ntp::now_unix_secs(),
            detail: Some(format!("root integrity check failed: {failing}")),
        };
        let _ = save_flash_status(&paths, &failed);
        return;
    }

    let flash_bin = paths.flash_bin.clone();
    let target_ver = status.target_version.clone();
    let ver_check = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let mut cmd = Command::new(&flash_bin);
        cmd.arg("--version");
        let out = run_command_with_timeout(&mut cmd, PROBE_TIMEOUT)?;
        if !out.status.success() {
            return Err(format!(
                "{} --version exited with {}",
                flash_bin.display(),
                out.status
            ));
        }
        let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if let Some(ref want) = target_ver {
            if !version_matches(&got, want) {
                return Err(format!("version mismatch: expected '{want}', got '{got}'"));
            }
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|e| Err(format!("version check task panicked: {e}")));

    if let Err(e) = ver_check {
        error!(error = %e, "post-flash version check failed; leaving repair.sh armed");
        let failed = FlashStatus {
            state: "failed".to_string(),
            target_version: status.target_version,
            target_sha256: status.target_sha256,
            updated_at_unix: ntp::now_unix_secs(),
            detail: Some(e),
        };
        let _ = save_flash_status(&paths, &failed);
        return;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(POST_FLASH_MCU_WAIT_SECS);
    let mut mcu_ok = false;
    while tokio::time::Instant::now() < deadline {
        if mgr.shared().state.read().await.mcu_connected {
            mcu_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    if !mcu_ok {
        warn!("post-flash MCU did not connect within {POST_FLASH_MCU_WAIT_SECS}s; leaving repair.sh armed");
        let failed = FlashStatus {
            state: "failed".to_string(),
            target_version: status.target_version,
            target_sha256: status.target_sha256,
            updated_at_unix: ntp::now_unix_secs(),
            detail: Some(format!(
                "MCU did not connect within {POST_FLASH_MCU_WAIT_SECS}s"
            )),
        };
        let _ = save_flash_status(&paths, &failed);
        return;
    }

    if let Err(e) = disarm_repair_script(&paths) {
        error!(error = %e, "failed to disarm repair.sh after post-flash check");
        let failed = FlashStatus {
            state: "failed".to_string(),
            target_version: status.target_version,
            target_sha256: status.target_sha256,
            updated_at_unix: ntp::now_unix_secs(),
            detail: Some(format!("failed to disarm repair.sh: {e}")),
        };
        let _ = save_flash_status(&paths, &failed);
        return;
    }

    let succeeded = FlashStatus {
        state: "succeeded".to_string(),
        target_version: status.target_version,
        target_sha256: status.target_sha256,
        updated_at_unix: ntp::now_unix_secs(),
        detail: Some("post-flash integrity, version, and MCU checks passed".to_string()),
    };
    if let Err(e) = save_flash_status(&paths, &succeeded) {
        error!(error = %e, "failed saving post-flash succeeded status");
    }
    info!("post-flash verification succeeded and repair.sh disarmed");
}

#[allow(dead_code)] // Convenience accessor for Task 7 status endpoint.
pub async fn current_promote_readiness(
    mgr: &UpdateManager,
    allow_short_soak: bool,
) -> PromoteReadiness {
    let (binary_source, sd_fallback_active) = {
        let st = mgr.shared().state.read().await;
        (st.binary_source.clone(), st.sd_fallback_active)
    };
    let strict_healthy = strict_healthy_now(mgr.shared()).await;
    let update_state = UpdateState::load(&mgr.paths().update_state);
    let soak_secs = current_soak_secs(&update_state, &binary_source);
    let mem_kb = sysinfo::read_meminfo().2;
    evaluate_promote_gates(
        mgr.paths(),
        &binary_source,
        sd_fallback_active,
        strict_healthy,
        soak_secs,
        mem_kb,
        allow_short_soak,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, PersistedState};
    use crate::state::LogRing;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "libre_nibbles_promote_{label}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(path: &Path, contents: &[u8], mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn make_valid_arm32_elf(extra: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 52 + 32];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1; // ELFCLASS32
        buf[5] = 1; // ELFDATA2LSB
        buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        buf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        buf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
        buf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        buf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        buf[52..56].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        buf.extend_from_slice(extra);
        buf
    }

    fn make_dynamic_arm32_elf() -> Vec<u8> {
        let mut buf = make_valid_arm32_elf(b"");
        buf[52..56].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
        buf
    }

    fn make_fixture(root: &Path, with_backup: bool) -> (UpdatePaths, UpdateManager) {
        let ext_dir = root.join("ext/etc/libre-nibbles");
        let sd_root = root.join("mnt/s0");
        let sd_update_dir = sd_root.join(".nibbles-update");
        fs::create_dir_all(&sd_root).unwrap();
        fs::create_dir_all(root.join("proc")).unwrap();

        let paths = UpdatePaths {
            update_state: ext_dir.join("update_state.json"),
            quarantine_file: ext_dir.join("sd_quarantine.txt"),
            last_flash_log: ext_dir.join("last_flash.log"),
            config_toml: ext_dir.join("config.toml"),
            state_json: ext_dir.join("state.json"),
            ext_dir,
            sd_active_bin: sd_root.join("libre-nibbles"),
            sd_active_sha: sd_root.join("libre-nibbles.sha256"),
            sd_staging: sd_update_dir.join("staging"),
            sd_prev_dir: sd_update_dir.join("prev"),
            sd_tools_dir: sd_update_dir.join("tools"),
            sd_pending: sd_update_dir.join("pending"),
            sd_last_flash_json: sd_update_dir.join("last_flash.json"),
            sd_backups_dir: sd_root.join("pf11-backups"),
            sd_repair_dir: sd_root.join("mf_repair"),
            sd_update_dir,
            sd_root,
            flash_bin: root.join("fm/usr/bin/libre-nibbles"),
            rcs_path: root.join("etc/init.d/rcS"),
            dropbear: root.join("ext/etc/dropbear"),
            host_key: root.join("ext/etc/dropbear_ecdsa_host_key"),
            authorized_keys: root.join("ext/etc/authorized_keys"),
            boot_sh: root.join("ext/etc/boot.sh"),
            watchdog_sh: root.join("ext/etc/wifi_watchdog.sh"),
            proc_mounts: root.join("proc/mounts"),
            proc_mtd: root.join("proc/mtd"),
            mmc_devs: vec![root.join("dev/mmcblk0p1"), root.join("dev/mmcblk0")],
        };

        write_file(
            &paths.proc_mounts,
            b"/dev/mmcblk0p1 /mnt/s0 vfat rw,sync 0 0\n",
            0o644,
        );
        write_file(&paths.rcs_path, b"#!/bin/sh\n/ext/etc/boot.sh &\n", 0o755);
        write_file(&paths.dropbear, b"\x7fELFdropbear", 0o755);
        write_file(&paths.host_key, b"ecdsa-host-key", 0o600);
        write_file(&paths.authorized_keys, b"ssh-ed25519 AAAA test\n", 0o600);
        write_file(&paths.boot_sh, b"#!/bin/sh\n", 0o755);
        write_file(&paths.watchdog_sh, b"#!/bin/sh\n", 0o755);
        write_file(&paths.config_toml, b"device_name = \"Test PF11\"\n", 0o600);
        write_file(&paths.state_json, b"{}\n", 0o600);
        write_file(&paths.flash_bin, b"\x7fELFflash", 0o755);

        if with_backup {
            let bdir = paths.sd_backups_dir.join("2026-12-30T00-00-00Z");
            let mtd4_bytes = b"hsqs-fake-mtd4";
            let mtd4_sha = to_hex(&sha256_bytes(mtd4_bytes));
            write_file(&bdir.join("mtd4_CUSFM.bin"), mtd4_bytes, 0o644);
            let manifest = serde_json::json!({
                "id": "2026-12-30T00-00-00Z",
                "created_at_unix": 1_767_225_600u64,
                "version": "0.1.0",
                "build_sha": "abc",
                "binary_source": "flash",
                "mac": "02:00:00:00:00:01",
                "device_name": "Test PF11",
                "partitions": [],
                "mtd4_sha256": mtd4_sha,
                "mtd4_size_bytes": mtd4_bytes.len(),
                "total_bytes": mtd4_bytes.len(),
                "verified": true,
                "root_integrity_ok": true,
                "files": [{
                    "file": "mtd4_CUSFM.bin",
                    "size_bytes": mtd4_bytes.len(),
                    "sha256": mtd4_sha,
                }],
            });
            write_file(
                &bdir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap().as_bytes(),
                0o644,
            );
            write_file(
                &bdir.join("SHA256SUMS"),
                format!("{mtd4_sha}  mtd4_CUSFM.bin\n").as_bytes(),
                0o644,
            );
            write_file(
                &paths.sd_repair_dir.join("repair.sh.disabled"),
                b"#!/bin/sh\nmv \"$0\" \"$0.done\"\n",
                0o755,
            );
        }

        let shared = SharedState::new(
            Arc::new(Config::default()),
            &PersistedState::default(),
            LogRing::new(),
        );
        let mgr = UpdateManager::new(paths.clone(), shared);
        (paths, mgr)
    }

    fn failed_gate_names(readiness: &PromoteReadiness) -> Vec<&'static str> {
        readiness
            .gates
            .iter()
            .filter(|g| !g.ok)
            .map(|g| g.name)
            .collect()
    }

    #[test]
    fn evaluate_promote_gates_checks_all_eight_gates_and_short_soak_override() {
        let dir = TempDir::new("gates");
        let (paths, _mgr) = make_fixture(&dir.path, true);

        let ok = evaluate_promote_gates(&paths, "sd", false, true, 86_400, 32 * 1024, false);
        assert!(ok.ready, "expected ready, gates={:?}", ok.gates);
        assert_eq!(ok.gates.len(), 8);

        // binary_source != sd
        let r = evaluate_promote_gates(&paths, "flash", false, true, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["binary_source_sd"]);

        // sd_fallback_active == true
        let r = evaluate_promote_gates(&paths, "sd", true, true, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["no_sd_fallback"]);

        // strict_healthy == false
        let r = evaluate_promote_gates(&paths, "sd", false, false, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["strict_health"]);

        // short soak without override fails
        let r = evaluate_promote_gates(&paths, "sd", false, true, 300, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["soak_duration"]);
        assert!(
            r.gates
                .iter()
                .find(|g| g.name == "soak_duration")
                .unwrap()
                .overridable
        );

        // short soak WITH override passes
        let r = evaluate_promote_gates(&paths, "sd", false, true, 300, 32 * 1024, true);
        assert!(
            r.ready,
            "short soak override should allow ready: {:?}",
            r.gates
        );

        // insufficient memory
        let r = evaluate_promote_gates(&paths, "sd", false, true, 86_400, 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["mem_available"]);

        // SD not healthy (read-only)
        write_file(
            &paths.proc_mounts,
            b"/dev/mmcblk0p1 /mnt/s0 vfat ro,sync 0 0\n",
            0o644,
        );
        let r = evaluate_promote_gates(&paths, "sd", false, true, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["sd_health"]);
        write_file(
            &paths.proc_mounts,
            b"/dev/mmcblk0p1 /mnt/s0 vfat rw,sync 0 0\n",
            0o644,
        );

        // missing repair.sh.disabled
        fs::remove_file(paths.sd_repair_dir.join("repair.sh.disabled")).unwrap();
        let r = evaluate_promote_gates(&paths, "sd", false, true, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["backup_and_repair"]);
        write_file(
            &paths.sd_repair_dir.join("repair.sh.disabled"),
            b"#!/bin/sh\n",
            0o755,
        );

        // root integrity failure
        fs::remove_file(&paths.dropbear).unwrap();
        let r = evaluate_promote_gates(&paths, "sd", false, true, 86_400, 32 * 1024, false);
        assert!(!r.ready);
        assert_eq!(failed_gate_names(&r), vec!["root_integrity"]);
    }

    #[tokio::test]
    async fn stage_binary_rejects_bad_sha_elf_oversized_quarantined_and_missing_backup() {
        let dir = TempDir::new("stage_reject");
        let (paths, mgr) = make_fixture(&dir.path, true);

        let elf = make_valid_arm32_elf(b"payload");
        let good_sha = to_hex(&sha256_bytes(&elf));
        let wrong_sha = "0000000000000000000000000000000000000000000000000000000000000000";

        // Bad SHA format
        let (code, _) = stage_binary_inner(&mgr, &elf, "not-a-sha", None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 400);

        // Mismatched SHA-256
        let (code, _) = stage_binary_inner(&mgr, &elf, wrong_sha, None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 400);

        // Oversized binary
        let huge = vec![0u8; MAX_DAEMON_BYTES + 1];
        let huge_sha = to_hex(&sha256_bytes(&huge));
        let (code, _) = stage_binary_inner(&mgr, &huge, &huge_sha, None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 413);

        // Bad ELF (dynamically linked with PT_INTERP)
        let dyn_elf = make_dynamic_arm32_elf();
        let dyn_sha = to_hex(&sha256_bytes(&dyn_elf));
        let (code, msg) = stage_binary_inner(&mgr, &dyn_elf, &dyn_sha, None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 400);
        assert!(msg.contains("ELF"), "unexpected msg: {msg}");

        // Quarantined hash
        append_quarantine(&paths.quarantine_file, &good_sha).unwrap();
        let (code, msg) = stage_binary_inner(&mgr, &elf, &good_sha, None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 409);
        assert!(msg.contains("quarantined"), "unexpected msg: {msg}");

        // Missing backup
        let dir_nobak = TempDir::new("stage_nobak");
        let (_paths_nb, mgr_nb) = make_fixture(&dir_nobak.path, false);
        let (code, msg) = stage_binary_inner(&mgr_nb, &elf, &good_sha, None, false, 32 * 1024)
            .await
            .unwrap_err();
        assert_eq!(code, 409);
        assert!(msg.contains("backup"), "unexpected msg: {msg}");
    }

    #[tokio::test]
    async fn rollback_restores_prev_sd_and_quarantines_for_flash() {
        let dir = TempDir::new("rollback");
        let (paths, mgr) = make_fixture(&dir.path, true);
        let restart_flag = dir.path.join("libre-nibbles.restart");

        let prev_bin = make_valid_arm32_elf(b"previous-good");
        let prev_sha = to_hex(&sha256_bytes(&prev_bin));
        let curr_bin = make_valid_arm32_elf(b"current-bad");
        let curr_sha = to_hex(&sha256_bytes(&curr_bin));

        write_file(&paths.sd_prev_dir.join("libre-nibbles"), &prev_bin, 0o755);
        write_file(
            &paths.sd_prev_dir.join("libre-nibbles.sha256"),
            format!("{prev_sha}  libre-nibbles\n").as_bytes(),
            0o644,
        );
        write_file(&paths.sd_active_bin, &curr_bin, 0o755);
        write_file(
            &paths.sd_active_sha,
            format!("{curr_sha}  libre-nibbles\n").as_bytes(),
            0o644,
        );
        write_file(&paths.sd_pending, b"{}", 0o644);

        // prev_sd restores previous binary and clears pending.
        rollback_inner(&mgr, "prev_sd", &restart_flag, false)
            .await
            .unwrap();
        assert!(restart_flag.exists());
        assert!(!paths.sd_pending.exists());
        assert_eq!(fs::read(&paths.sd_active_bin).unwrap(), prev_bin);
        assert!(fs::read_to_string(&paths.sd_active_sha)
            .unwrap()
            .starts_with(&prev_sha));
        let st = UpdateState::load(&paths.update_state);
        assert_eq!(st.last_known_good_sd.as_deref(), Some(prev_sha.as_str()));

        // flash quarantines active SD SHA-256 and touches restart flag.
        let _ = fs::remove_file(&restart_flag);
        rollback_inner(&mgr, "flash", &restart_flag, false)
            .await
            .unwrap();
        assert!(restart_flag.exists());
        assert_eq!(read_quarantine(&paths.quarantine_file), vec![prev_sha]);
        let st = UpdateState::load(&paths.update_state);
        assert_eq!(st.soak_started_at_unix, None);

        // invalid target returns 400.
        let (code, _) = rollback_inner(&mgr, "invalid", &restart_flag, false)
            .await
            .unwrap_err();
        assert_eq!(code, 400);
    }

    #[tokio::test]
    async fn apply_staged_backs_up_active_and_swaps_atomically() {
        let dir = TempDir::new("apply");
        let (paths, mgr) = make_fixture(&dir.path, true);
        let restart_flag = dir.path.join("libre-nibbles.restart");

        let old_bin = make_valid_arm32_elf(b"old-active");
        let old_sha = to_hex(&sha256_bytes(&old_bin));
        let new_bin = make_valid_arm32_elf(b"new-staged");
        let new_sha = to_hex(&sha256_bytes(&new_bin));

        write_file(&paths.sd_active_bin, &old_bin, 0o755);
        write_file(
            &paths.sd_active_sha,
            format!("{old_sha}  libre-nibbles\n").as_bytes(),
            0o644,
        );
        write_file(&paths.sd_staging.join("libre-nibbles.new"), &new_bin, 0o755);

        let st = UpdateState {
            staged: Some(StagedBinaryInfo {
                sha256: new_sha.clone(),
                version: Some("0.2.0".to_string()),
                size_bytes: new_bin.len() as u64,
                staged_at_unix: 1_767_225_600,
            }),
            ..UpdateState::default()
        };
        st.save_atomic(&paths.update_state).unwrap();

        apply_staged_inner(&mgr, &restart_flag, false)
            .await
            .unwrap();

        assert!(restart_flag.exists());
        assert!(paths.sd_pending.exists());
        assert_eq!(fs::read(&paths.sd_active_bin).unwrap(), new_bin);
        assert!(fs::read_to_string(&paths.sd_active_sha)
            .unwrap()
            .starts_with(&new_sha));
        assert_eq!(
            fs::read(paths.sd_prev_dir.join("libre-nibbles")).unwrap(),
            old_bin
        );
        assert!(
            fs::read_to_string(paths.sd_prev_dir.join("libre-nibbles.sha256"))
                .unwrap()
                .starts_with(&old_sha)
        );
        assert!(!paths.sd_staging.join("libre-nibbles.new").exists());
        let saved = UpdateState::load(&paths.update_state);
        assert!(saved.staged.is_none());
        assert_eq!(
            saved.active_pending.as_ref().map(|p| p.sha256.as_str()),
            Some(new_sha.as_str())
        );
    }

    #[tokio::test]
    async fn verify_post_flash_disarms_repair_and_marks_succeeded() {
        let dir = TempDir::new("post_flash");
        let (paths, mgr) = make_fixture(&dir.path, true);

        // Use a harmless host shell script as fake flash_bin so `--version` runs on macOS.
        write_file(
            &paths.flash_bin,
            b"#!/bin/sh\necho 'libre-nibbles 0.2.0 (abc, built now)'\n",
            0o755,
        );
        let armed = paths.sd_repair_dir.join("repair.sh");
        let disabled = paths.sd_repair_dir.join("repair.sh.disabled");
        fs::rename(&disabled, &armed).unwrap();

        let in_prog = FlashStatus {
            state: "in_progress".to_string(),
            target_version: Some("0.2.0".to_string()),
            target_sha256: Some("aa".repeat(32)),
            updated_at_unix: 1_767_225_600,
            detail: None,
        };
        save_flash_status(&paths, &in_prog).unwrap();

        mgr.shared().state.write().await.mcu_connected = true;
        verify_post_flash_on_startup(mgr).await;

        assert!(!armed.exists(), "repair.sh must be disarmed");
        assert!(disabled.exists(), "repair.sh.disabled must exist");
        let saved: FlashStatus =
            serde_json::from_str(&fs::read_to_string(&paths.sd_last_flash_json).unwrap()).unwrap();
        assert_eq!(saved.state, "succeeded");
    }

    #[tokio::test]
    async fn verify_post_flash_marks_failed_when_disarm_fails() {
        let dir = TempDir::new("post_flash_disarm_fail");
        let (paths, mgr) = make_fixture(&dir.path, true);

        write_file(
            &paths.flash_bin,
            b"#!/bin/sh\necho 'libre-nibbles 0.2.0 (abc, built now)'\n",
            0o755,
        );
        let armed = paths.sd_repair_dir.join("repair.sh");
        let disabled = paths.sd_repair_dir.join("repair.sh.disabled");
        fs::rename(&disabled, &armed).unwrap();
        // Force fs::rename(armed, disabled) to fail with EISDIR/ENOTDIR portably.
        fs::create_dir_all(disabled.join("blocker")).unwrap();

        let in_prog = FlashStatus {
            state: "in_progress".to_string(),
            target_version: Some("0.2.0".to_string()),
            target_sha256: Some("bb".repeat(32)),
            updated_at_unix: 1_767_225_600,
            detail: None,
        };
        save_flash_status(&paths, &in_prog).unwrap();

        mgr.shared().state.write().await.mcu_connected = true;
        verify_post_flash_on_startup(mgr).await;

        assert!(armed.exists(), "repair.sh remains armed on disarm failure");
        let saved_sd: FlashStatus =
            serde_json::from_str(&fs::read_to_string(&paths.sd_last_flash_json).unwrap()).unwrap();
        assert_eq!(saved_sd.state, "failed");
        assert!(saved_sd
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("failed to disarm repair.sh"));
        let st = UpdateState::load(&paths.update_state);
        assert_eq!(
            st.last_flash_result.as_ref().map(|r| r.state.as_str()),
            Some("failed")
        );
    }

    #[test]
    fn version_matches_uses_exact_token() {
        assert!(version_matches(
            "libre-nibbles 0.1.0 (abc, built now)",
            "0.1.0"
        ));
        assert!(!version_matches(
            "libre-nibbles 0.1.01 (abc, built now)",
            "0.1.0"
        ));
        assert!(!version_matches(
            "libre-nibbles 0.2.0 (0.1.0, built now)",
            "0.1.0"
        ));
        assert!(version_matches("0.2.0\n", "0.2.0"));
        assert!(!version_matches("", "0.2.0"));
    }

    #[tokio::test]
    async fn promote_uploaded_mtd4_sets_target_version_none_without_unsquashfs() {
        let dir = TempDir::new("promote_upload_ver");
        let (paths, mgr) = make_fixture(&dir.path, true);
        let tmp_mtd4 = dir.path.join("ram_mtd4.new.bin");

        // Configure passing preflight state with running version 0.1.0.
        {
            let mut st = mgr.shared().state.write().await;
            st.binary_source = "sd".to_string();
            st.sd_fallback_active = false;
            st.mcu_connected = true;
            st.camera.rtsp_online = true;
            st.fault_active = false;
            st.firmware_version = "0.1.0".to_string();
        }
        let update_state = UpdateState {
            soak_started_at_unix: Some(ntp::now_unix_secs().saturating_sub(MIN_SOAK_SECS + 60)),
            ..UpdateState::default()
        };
        update_state.save_atomic(&paths.update_state).unwrap();

        // Fake flash-mtd4.sh that records argv into last_flash.log.
        write_file(
            &paths.ext_dir.join("flash-mtd4.sh"),
            b"#!/bin/sh\necho \"args=$1|$2|$3\"\n",
            0o755,
        );

        // Minimal valid SquashFS v4.0 xz header padded to MTD4_MIN_BYTES.
        let mut img = vec![0u8; MTD4_MIN_BYTES];
        img[0..4].copy_from_slice(&0x7371_7368u32.to_le_bytes()); // "hsqs"
        img[12..16].copy_from_slice(&65_536u32.to_le_bytes());
        img[20..22].copy_from_slice(&4u16.to_le_bytes()); // xz
        img[24..26].copy_from_slice(&0x00c0u16.to_le_bytes());
        img[28..30].copy_from_slice(&4u16.to_le_bytes());
        img[30..32].copy_from_slice(&0u16.to_le_bytes());
        let expected_sha = to_hex(&sha256_bytes(&img));

        let status = promote_uploaded_mtd4_inner(
            &mgr,
            &img,
            &expected_sha,
            true,
            false,
            32 * 1024,
            &tmp_mtd4,
        )
        .await
        .expect("promote_uploaded_mtd4 should succeed");

        assert_eq!(status.state, "in_progress");
        assert_eq!(
            status.target_version, None,
            "must NOT stamp running daemon version onto unprobed uploaded mtd4"
        );
        assert_eq!(status.target_sha256.as_deref(), Some(expected_sha.as_str()));

        // Wait briefly for the detached fake flash-mtd4.sh to append its args line.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut logged = String::new();
        while tokio::time::Instant::now() < deadline {
            if let Ok(s) = fs::read_to_string(&paths.last_flash_log) {
                if s.contains("args=") {
                    logged = s;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            logged.contains(&expected_sha),
            "flash-mtd4.sh should receive expected sha256 as 3rd arg, got: {logged:?}"
        );
    }

    #[test]
    fn verify_tool_identity_accepts_matching_and_rejects_mismatch() {
        use std::os::unix::process::ExitStatusExt;

        let mk_out = |code: i32, stdout: &[u8], stderr: &[u8]| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        };

        assert!(verify_tool_identity(
            "unsquashfs",
            &mk_out(0, b"unsquashfs version 4.7.5 (2026/03/01)\n", b"")
        )
        .is_ok());
        assert!(verify_tool_identity(
            "mksquashfs",
            &mk_out(0, b"", b"mksquashfs version 4.7.5 (2026/03/01)\n")
        )
        .is_ok());

        // Swapped tools must fail.
        let err =
            verify_tool_identity("unsquashfs", &mk_out(0, b"mksquashfs version 4.7.5\n", b""))
                .unwrap_err();
        assert!(err.contains("unsquashfs version"), "unexpected err: {err}");

        let err =
            verify_tool_identity("mksquashfs", &mk_out(0, b"unsquashfs version 4.7.5\n", b""))
                .unwrap_err();
        assert!(err.contains("mksquashfs version"), "unexpected err: {err}");

        // Non-zero exit fails.
        let err =
            verify_tool_identity("unsquashfs", &mk_out(1, b"", b"FATAL ERROR: bad")).unwrap_err();
        assert!(err.contains("exited with"), "unexpected err: {err}");

        // Unknown tool fails.
        assert!(verify_tool_identity("other", &mk_out(0, b"other version 1\n", b"")).is_err());
    }

    #[test]
    fn resolve_flash_mtd4_script_prefers_disk_and_falls_back_to_embedded() {
        let dir = TempDir::new("flash_script_resolve");
        let (paths, _mgr) = make_fixture(&dir.path, true);
        let fallback = dir.path.join("tmp_flash-mtd4.sh");

        // Neither on-disk location exists -> extracts embedded copy with mode 0755.
        let resolved = resolve_flash_mtd4_script(&paths, &fallback).unwrap();
        assert_eq!(resolved, fallback);
        assert_eq!(
            fs::read_to_string(&fallback).unwrap(),
            EMBEDDED_FLASH_MTD4_SH
        );
        let mode = fs::metadata(&fallback).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        // /fm/usr/bin/flash-mtd4.sh wins over embedded fallback.
        let fm_script = paths.flash_bin.parent().unwrap().join("flash-mtd4.sh");
        write_file(&fm_script, b"#!/bin/sh\n# fm\n", 0o755);
        assert_eq!(
            resolve_flash_mtd4_script(&paths, &fallback).unwrap(),
            fm_script
        );

        // /ext/etc/libre-nibbles/flash-mtd4.sh wins over /fm/usr/bin/flash-mtd4.sh.
        let ext_script = paths.ext_dir.join("flash-mtd4.sh");
        write_file(&ext_script, b"#!/bin/sh\n# ext\n", 0o755);
        assert_eq!(
            resolve_flash_mtd4_script(&paths, &fallback).unwrap(),
            ext_script
        );
    }

    #[tokio::test]
    async fn promote_on_device_uses_mem_flags_and_cleans_cusfm_root() {
        let dir = TempDir::new("promote_on_device");
        let (paths, mgr) = make_fixture(&dir.path, true);
        let cusfm_root = dir.path.join("tmp-cusfm-root");
        let tmp_mtd4 = dir.path.join("tmp-mtd4.new.bin");
        let extract_dir = dir.path.join("tmp-extract");
        let cmd_log = dir.path.join("cmd.log");

        {
            let mut st = mgr.shared().state.write().await;
            st.binary_source = "sd".to_string();
            st.sd_fallback_active = false;
            st.mcu_connected = true;
            st.camera.rtsp_online = true;
            st.fault_active = false;
            st.firmware_version = "0.2.1".to_string();
        }
        let update_state = UpdateState {
            soak_started_at_unix: Some(ntp::now_unix_secs().saturating_sub(MIN_SOAK_SECS + 60)),
            ..UpdateState::default()
        };
        update_state.save_atomic(&paths.update_state).unwrap();

        // Active SD binary (valid static ARM32 ELF header so verify_static_arm32_elf_file passes).
        let active_bin = make_valid_arm32_elf(b"active-v021");
        let active_sha = to_hex(&sha256_bytes(&active_bin));
        write_file(&paths.sd_active_bin, &active_bin, 0o755);
        write_file(
            &paths.sd_active_sha,
            format!("{active_sha}  libre-nibbles\n").as_bytes(),
            0o644,
        );

        // Fake unsquashfs/mksquashfs that log argv and fail on repack for cleanup assertion.
        let unsq = format!(
            "#!/bin/sh\necho \"unsq $*\" >> \"{log}\"\nif [ \"$3\" = \"-l\" ]; then\n  echo \"usr/bin/sepcamera\"\n  echo \"usr/bin/libre-nibbles\"\n  echo \"system/modules\"\n  exit 0\nfi\ndest=\"$5\"\nif [ -f \"$dest\" ]; then exit 0; fi\nmkdir -p \"$dest/usr/bin\" \"$dest/system/modules\"\n: > \"$dest/usr/bin/sepcamera\"\n: > \"$dest/usr/bin/libre-nibbles\"\n",
            log = cmd_log.display()
        );
        let mksq_fail = format!(
            "#!/bin/sh\necho \"mksq $*\" >> \"{log}\"\necho \"simulated failure\" >&2\nexit 1\n",
            log = cmd_log.display()
        );
        write_file(
            &paths.sd_tools_dir.join("unsquashfs"),
            unsq.as_bytes(),
            0o755,
        );
        write_file(
            &paths.sd_tools_dir.join("mksquashfs"),
            mksq_fail.as_bytes(),
            0o755,
        );

        let err = promote_on_device_inner(
            &mgr,
            true,
            false,
            32 * 1024,
            &cusfm_root,
            &tmp_mtd4,
            &extract_dir,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, 500);
        assert!(
            err.1.contains("simulated failure"),
            "unexpected error: {}",
            err.1
        );
        assert!(
            !cusfm_root.exists(),
            "cusfm_root must be removed on mksquashfs error"
        );
        assert!(
            !paths.sd_staging.join("cusfm-root").exists(),
            "must NOT unpack into FAT32 sd_staging/cusfm-root"
        );
        assert!(!paths.sd_staging.join(STAGED_MTD4_NAME).exists());

        let logged = fs::read_to_string(&cmd_log).unwrap();
        assert!(
            logged.contains(&format!(
                "unsq -mem {UNSQUASHFS_MEM} -f -d {}",
                cusfm_root.display()
            )),
            "unpack unsquashfs missing -mem {UNSQUASHFS_MEM} or wrong dest: {logged}"
        );
        assert!(
            logged.contains(&format!("mksq {} ", cusfm_root.display()))
                && logged.contains(&format!("-mem {MKSQUASHFS_MEM}")),
            "mksquashfs missing -mem {MKSQUASHFS_MEM} or wrong src: {logged}"
        );

        // Also assert verify_mtd4_image_with_unsquashfs passes -mem 16M to both -l and extract.
        let _ = fs::remove_file(&cmd_log);
        let mut fake_img = vec![0u8; MTD4_MIN_BYTES];
        fake_img[0..4].copy_from_slice(&0x7371_7368u32.to_le_bytes());
        fake_img[12..16].copy_from_slice(&65_536u32.to_le_bytes());
        fake_img[20..22].copy_from_slice(&4u16.to_le_bytes());
        fake_img[24..26].copy_from_slice(&0x00c0u16.to_le_bytes());
        fake_img[28..30].copy_from_slice(&4u16.to_le_bytes());
        fake_img[30..32].copy_from_slice(&0u16.to_le_bytes());
        let img_path = dir.path.join("verify.sqsh");
        write_file(&img_path, &fake_img, 0o644);
        let _ = verify_mtd4_image_with_unsquashfs(
            &img_path,
            Some(&paths.sd_tools_dir.join("unsquashfs")),
            None,
            None,
            &extract_dir,
        );
        let verify_log = fs::read_to_string(&cmd_log).unwrap();
        assert!(
            verify_log.contains(&format!(
                "unsq -mem {UNSQUASHFS_MEM} -l {}",
                img_path.display()
            )),
            "verify -l missing -mem {UNSQUASHFS_MEM}: {verify_log}"
        );
        assert!(
            verify_log.contains(&format!(
                "unsq -mem {UNSQUASHFS_MEM} -f -d {}",
                extract_dir.display()
            )),
            "verify extract missing -mem {UNSQUASHFS_MEM}: {verify_log}"
        );
        assert!(!extract_dir.exists(), "extract_dir must be cleaned up");
    }

    #[test]
    fn real_squashfs_tools_preserve_symlinks_with_mem_caps() {
        let has_tools = Command::new("unsquashfs")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
            && Command::new("mksquashfs")
                .arg("-version")
                .output()
                .is_ok_and(|o| o.status.success());
        if !has_tools {
            return;
        }

        let dir = TempDir::new("real_sqsh_symlink");
        let src = dir.path.join("src");
        fs::create_dir_all(src.join("system/config/iqfile")).unwrap();
        fs::write(
            src.join("system/config/iqfile/imx307_iqfile.bin"),
            b"iqdata",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "imx307_iqfile.bin",
            src.join("system/config/iqfile/iqfile0.bin"),
        )
        .unwrap();

        let img = dir.path.join("test.sqsh");
        let pack = Command::new("mksquashfs")
            .arg(&src)
            .arg(&img)
            .args([
                "-comp",
                "xz",
                "-b",
                "65536",
                "-noappend",
                "-all-root",
                "-processors",
                "1",
                "-mem",
                MKSQUASHFS_MEM,
            ])
            .output()
            .unwrap();
        assert!(pack.status.success(), "mksquashfs failed: {pack:?}");

        let list = Command::new("unsquashfs")
            .args(["-mem", UNSQUASHFS_MEM, "-l"])
            .arg(&img)
            .output()
            .unwrap();
        assert!(list.status.success(), "unsquashfs -l failed: {list:?}");

        let out_dir = dir.path.join("unpacked");
        let unpack = Command::new("unsquashfs")
            .args(["-mem", UNSQUASHFS_MEM, "-f", "-d"])
            .arg(&out_dir)
            .arg(&img)
            .output()
            .unwrap();
        assert!(unpack.status.success(), "unsquashfs failed: {unpack:?}");

        let link = out_dir.join("system/config/iqfile/iqfile0.bin");
        let meta = fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink(), "symlink was not preserved");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("imx307_iqfile.bin")
        );
    }
}
