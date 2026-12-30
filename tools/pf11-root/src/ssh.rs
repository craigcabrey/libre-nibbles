use crate::patch::{extract_md5_token, md5_hex};
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_CONTROL_PATH_BYTES: usize = 90;

#[derive(Debug, Clone)]
struct ControlEntry {
    path: PathBuf,
    target: String,
    port: u16,
}

static CONTROL_MASTERS: OnceLock<Mutex<Vec<ControlEntry>>> = OnceLock::new();

fn control_registry() -> &'static Mutex<Vec<ControlEntry>> {
    CONTROL_MASTERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_control_master(entry: ControlEntry) {
    if let Ok(mut guard) = control_registry().lock() {
        if !guard.iter().any(|e| e.path == entry.path) {
            guard.push(entry);
        }
    }
}

fn close_control_socket(path: &Path, port: u16, target: &str) {
    if path.exists() {
        let _ = Command::new("ssh")
            .arg("-p")
            .arg(port.to_string())
            .arg("-S")
            .arg(path)
            .arg("-O")
            .arg("exit")
            .arg("-o")
            .arg("LogLevel=ERROR")
            .arg(target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_file(path);
    }
}

pub fn close_all_control_masters() {
    let entries = match control_registry().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    for entry in entries {
        close_control_socket(&entry.path, entry.port, &entry.target);
    }
}

pub(crate) fn control_socket_path_in(
    base_dir: &Path,
    user: &str,
    host: &str,
    port: u16,
) -> PathBuf {
    let digest = md5_hex(format!("{user}@{host}:{port}").as_bytes());
    let hash8 = &digest[..8];
    let filename = format!("pf11-{}-{hash8}.sock", std::process::id());
    let candidate = base_dir.join(&filename);
    let candidate_str = candidate.to_string_lossy();
    if candidate.as_os_str().len() <= MAX_CONTROL_PATH_BYTES
        && !candidate_str.chars().any(|c| c.is_ascii_whitespace())
    {
        candidate
    } else {
        PathBuf::from("/tmp").join(filename)
    }
}

fn control_socket_path(user: &str, host: &str, port: u16) -> PathBuf {
    control_socket_path_in(&std::env::temp_dir(), user, host, port)
}

#[derive(Debug, Clone)]
pub struct SshClient {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub control_path: PathBuf,
}

impl SshClient {
    pub fn new(host: String, port: u16) -> Self {
        let user = "root".to_string();
        let control_path = control_socket_path(&user, &host, port);
        register_control_master(ControlEntry {
            path: control_path.clone(),
            target: format!("{user}@{host}"),
            port,
        });
        Self {
            host,
            port,
            user,
            control_path,
        }
    }

    pub fn close_control_master(&self) {
        let target = format!("{}@{}", self.user, self.host);
        close_control_socket(&self.control_path, self.port, &target);
    }

    fn base_cmd(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.arg("-p")
            .arg(self.port.to_string())
            .arg("-o")
            .arg("ControlMaster=auto")
            .arg("-o")
            .arg(format!("ControlPath={}", self.control_path.display()))
            .arg("-o")
            .arg("ControlPersist=120s")
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("StrictHostKeyChecking=no")
            .arg("-o")
            .arg("UserKnownHostsFile=/dev/null")
            .arg("-o")
            .arg("ConnectTimeout=5")
            .arg("-o")
            .arg("ServerAliveInterval=5")
            .arg("-o")
            .arg("ServerAliveCountMax=3")
            .arg("-o")
            .arg("LogLevel=ERROR")
            .arg(format!("{}@{}", self.user, self.host));
        cmd
    }

    pub fn exec(&self, remote_cmd: &str) -> Result<String> {
        let mut last_err = String::new();
        for attempt in 0..3 {
            let output = self.base_cmd().arg(remote_cmd).output().with_context(|| {
                format!("running ssh command against {}:{}", self.host, self.port)
            })?;
            if output.status.success() {
                return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            last_err = format!(
                "ssh command failed ({}): {}\nstdout: {}\nstderr: {}",
                output.status,
                remote_cmd,
                stdout.trim(),
                stderr.trim()
            );
            // OpenSSH returns 255 exclusively for transport/auth errors (e.g. transient ssh-agent hiccup)
            if output.status.code() == Some(255) && attempt < 2 {
                self.close_control_master();
                std::thread::sleep(Duration::from_millis(800 * (attempt as u64 + 1)));
                continue;
            }
            bail!("{last_err}");
        }
        bail!("{last_err}")
    }

    pub fn exec_allow_fail(&self, remote_cmd: &str) -> Result<(bool, String)> {
        for attempt in 0..3 {
            let output = self.base_cmd().arg(remote_cmd).output().with_context(|| {
                format!("running ssh command against {}:{}", self.host, self.port)
            })?;
            // OpenSSH returns 255 exclusively for transport/auth errors (e.g. transient ssh-agent hiccup)
            if output.status.code() == Some(255) && attempt < 2 {
                self.close_control_master();
                std::thread::sleep(Duration::from_millis(800 * (attempt as u64 + 1)));
                continue;
            }
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok((output.status.success(), combined));
        }
        unreachable!("loop always returns by final attempt")
    }

    pub fn upload_bytes_if_changed(
        &self,
        data: &[u8],
        remote_path: &str,
        mode: &str,
    ) -> Result<bool> {
        let local_md5 = md5_hex(data);
        if self.remote_md5_optional(remote_path)?.as_deref() == Some(local_md5.as_str()) {
            return Ok(false);
        }
        self.upload_bytes(data, remote_path, mode)?;
        Ok(true)
    }

    pub fn upload_bytes(&self, data: &[u8], remote_path: &str, mode: &str) -> Result<()> {
        let local_md5 = md5_hex(data);
        let remote_tmp = format!("{remote_path}.tmp");
        let remote_cmd = format!("cat > '{remote_tmp}'");

        let mut last_err = String::new();
        for attempt in 0..3 {
            let mut child = self
                .base_cmd()
                .arg(&remote_cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("spawning ssh upload to {remote_path}"))?;

            let mut write_failed = None;
            if let Some(mut stdin) = child.stdin.take() {
                if let Err(e) = stdin.write_all(data) {
                    write_failed = Some(e);
                }
            }

            let output = child
                .wait_with_output()
                .with_context(|| format!("waiting for ssh upload to {remote_path}"))?;
            if output.status.success() && write_failed.is_none() {
                last_err.clear();
                break;
            }

            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            last_err = if let Some(e) = write_failed {
                format!("piping data to remote {remote_tmp} failed: {e} (stderr: {stderr})")
            } else {
                format!("ssh upload to {remote_tmp} failed: {stderr}")
            };

            if output.status.code() == Some(255) && attempt < 2 {
                self.close_control_master();
                std::thread::sleep(Duration::from_millis(800 * (attempt as u64 + 1)));
                continue;
            }
            let _ = self.exec_allow_fail(&format!("rm -f '{remote_tmp}'"));
            bail!("{last_err}");
        }
        if !last_err.is_empty() {
            bail!("{last_err}");
        }

        let remote_md5 = match self.remote_md5(&remote_tmp) {
            Ok(m) => m,
            Err(e) => {
                let _ = self.exec_allow_fail(&format!("rm -f '{remote_tmp}'"));
                return Err(e);
            }
        };
        if remote_md5 != local_md5 {
            let _ = self.exec_allow_fail(&format!("rm -f '{remote_tmp}'"));
            bail!(
                "ssh upload MD5 mismatch for {remote_path}: local={local_md5}, remote={remote_md5}"
            );
        }

        if let Err(e) = self.exec(&format!(
            "chmod {mode} '{remote_tmp}' && mv '{remote_tmp}' '{remote_path}'"
        )) {
            let _ = self.exec_allow_fail(&format!("rm -f '{remote_tmp}'"));
            return Err(e);
        }
        Ok(())
    }

    pub fn download_to_file(&self, remote_path: &str, local_path: &Path) -> Result<u64> {
        let mut last_err = String::new();
        let mut stdout_bytes = Vec::new();
        for attempt in 0..3 {
            let output = self
                .base_cmd()
                .arg(format!("cat '{remote_path}'"))
                .output()
                .with_context(|| format!("downloading {remote_path} over ssh"))?;
            if output.status.success() {
                stdout_bytes = output.stdout;
                last_err.clear();
                break;
            }
            last_err = format!(
                "ssh download of {remote_path} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            if output.status.code() == Some(255) && attempt < 2 {
                self.close_control_master();
                std::thread::sleep(Duration::from_millis(800 * (attempt as u64 + 1)));
                continue;
            }
            bail!("{last_err}");
        }
        if !last_err.is_empty() {
            bail!("{last_err}");
        }
        let mut tmp_os = local_path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);

        let write_res: Result<()> = (|| {
            let mut f = File::create(&tmp_path)
                .with_context(|| format!("creating {}", tmp_path.display()))?;
            f.write_all(&stdout_bytes)
                .with_context(|| format!("writing {}", tmp_path.display()))?;
            f.flush()
                .with_context(|| format!("flushing {}", tmp_path.display()))?;
            drop(f);
            fs::rename(&tmp_path, local_path).with_context(|| {
                format!(
                    "renaming {} -> {}",
                    tmp_path.display(),
                    local_path.display()
                )
            })?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(stdout_bytes.len() as u64)
    }

    pub fn remote_md5(&self, remote_path: &str) -> Result<String> {
        let out = self.exec(&format!("md5sum '{remote_path}'"))?;
        extract_md5_token(&out)
            .with_context(|| format!("could not parse md5sum for {remote_path}: {}", out.trim()))
    }

    pub fn remote_md5_optional(&self, remote_path: &str) -> Result<Option<String>> {
        let out = self.exec(&format!("md5sum '{remote_path}' 2>/dev/null || true"))?;
        Ok(extract_md5_token(&out))
    }

    pub fn wait_for_ssh(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok((true, out)) = self.exec_allow_fail("id") {
                if out.contains("uid=0(root)") {
                    return Ok(());
                }
            }
            self.close_control_master();
            std::thread::sleep(Duration::from_secs(2));
        }
        bail!(
            "timed out after {}s waiting for SSH root login at {}:{}",
            timeout.as_secs(),
            self.host,
            self.port
        )
    }
}

pub fn wait_for_tcp_port(host: &str, port: u16, timeout: Duration) -> bool {
    let addr_str = format!("{host}:{port}");
    let addr: SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_socket_path_is_short_and_deterministic() {
        let p1 = control_socket_path("root", "192.168.1.50", 2222);
        let p2 = control_socket_path("root", "192.168.1.50", 2222);
        assert_eq!(p1, p2);
        assert!(
            p1.as_os_str().len() < 95,
            "control socket path too long ({} bytes): {}",
            p1.as_os_str().len(),
            p1.display()
        );
    }

    #[test]
    fn control_socket_path_varies_with_host_and_port() {
        let base = control_socket_path("root", "192.168.1.50", 2222);
        let diff_host = control_socket_path("root", "192.168.1.51", 2222);
        let diff_port = control_socket_path("root", "192.168.1.50", 22);
        assert_ne!(base, diff_host);
        assert_ne!(base, diff_port);
    }

    #[test]
    fn control_socket_path_falls_back_to_tmp_when_temp_dir_too_long() {
        let long_dir = PathBuf::from(
            "/var/folders/aa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/T",
        );
        let p = control_socket_path_in(&long_dir, "root", "192.168.1.50", 2222);
        assert!(p.starts_with("/tmp"));
        assert!(p.as_os_str().len() < 95);
    }
}
