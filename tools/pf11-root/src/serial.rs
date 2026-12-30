use crate::patch::{
    extract_md5_token, extract_uboot_bootargs, md5_hex, rewrite_bootargs_for_init_sh,
    PF11_STOCK_BOOTARGS,
};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum PromptState {
    LinuxShell,
    UBoot,
    Continuation,
    Unknown,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct MarkerOutput {
    pub exit_code: i32,
    pub body: String,
}

pub struct SerialSession {
    file: File,
    log_file: File,
    log_path: PathBuf,
    counter: u64,
    echo_console: bool,
    suppress_console: bool,
}

impl SerialSession {
    pub fn open(port: &Path, log_path: &Path, echo_console: bool) -> Result<Self> {
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .with_context(|| format!("opening serial log {}", log_path.display()))?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(port)
            .with_context(|| format!("opening serial port {}", port.display()))?;

        configure_raw_115200(file.as_raw_fd())
            .with_context(|| format!("configuring {} for 115200 8N1 raw", port.display()))?;

        Ok(Self {
            file,
            log_file,
            log_path: log_path.to_path_buf(),
            counter: 0,
            echo_console,
            suppress_console: false,
        })
    }

    fn log_raw(&mut self, bytes: &[u8]) {
        let _ = self.log_file.write_all(bytes);
        let _ = self.log_file.flush();
    }

    fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        // Pace all UART TX (~16 bytes / 2ms ~= 8 KB/s < 11.5 KB/s wire rate) so
        // 3-wire 115200 UART RX FIFOs without hardware flow control never drop characters.
        let deadline = Instant::now() + Duration::from_secs(15);
        for chunk in bytes.chunks(16) {
            let mut written = 0;
            while written < chunk.len() {
                match self.file.write(&chunk[written..]) {
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            bail!("timed out writing to serial port");
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e).context("writing to serial port"),
                }
            }
            if bytes.len() > 16 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }

    fn read_chunk(&mut self, buf: &mut [u8], redact_log: bool) -> Result<usize> {
        match self.file.read(buf) {
            Ok(n) if n > 0 => {
                if !redact_log {
                    self.log_raw(&buf[..n]);
                    if self.echo_console && !self.suppress_console {
                        let mut stdout = io::stdout();
                        let _ = stdout.write_all(&buf[..n]);
                        let _ = stdout.flush();
                    }
                }
                Ok(n)
            }
            Ok(_) => Ok(0),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(0),
            Err(e) => Err(e).context("reading from serial port"),
        }
    }

    fn drain_input(&mut self, duration: Duration, redact_log: bool) -> Result<Vec<u8>> {
        let deadline = Instant::now() + duration;
        let mut out = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = self.read_chunk(&mut tmp, redact_log)?;
            if n > 0 {
                out.extend_from_slice(&tmp[..n]);
                continue;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(out)
    }

    fn probe_prompt_raw(&mut self) -> Result<(PromptState, String)> {
        self.drain_input(Duration::from_millis(150), false)?;
        self.write_all_bytes(b"\r\n")?;
        let raw = self.drain_input(Duration::from_millis(400), false)?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        Ok((classify_prompt(&text), text))
    }

    /// Ensures a live Linux shell is ready, intercepting U-Boot autoboot on power-on when silent.
    ///
    /// When U-Boot is entered, returns `Ok(Some(printenv_output))` so the caller can archive it.
    /// Never calls `saveenv`.
    pub fn recover_and_ensure_linux_shell(
        &mut self,
        boot_timeout: Duration,
        power_wait_timeout: Duration,
        use_init_sh: bool,
    ) -> Result<Option<String>> {
        let (state, text) = self.probe_prompt_raw()?;
        match state {
            PromptState::LinuxShell => return Ok(None),
            PromptState::Continuation => {
                eprintln!(
                    "[serial] Detected stuck continuation prompt '>'; sending Ctrl-D / Ctrl-C..."
                );
                self.write_all_bytes(&[0x04, 0x03, b'\r', b'\n'])?;
                let _ = self.drain_input(Duration::from_millis(500), false)?;
                let (re_state, _) = self.probe_prompt_raw()?;
                match re_state {
                    PromptState::LinuxShell => return Ok(None),
                    PromptState::UBoot => {
                        return self.handle_uboot_boot(boot_timeout, use_init_sh).map(Some);
                    }
                    _ => {
                        if self.probe_marker_ready(Duration::from_secs(2)) {
                            return Ok(None);
                        }
                    }
                }
            }
            PromptState::UBoot => {
                return self.handle_uboot_boot(boot_timeout, use_init_sh).map(Some);
            }
            PromptState::Unknown => {
                let noisy = !text.trim().is_empty();
                if noisy {
                    if detect_early_boot_banner(&text) {
                        eprintln!(
                            "[serial] Detected early boot output; pulsing CR to catch U-Boot..."
                        );
                        return self.wait_for_power_and_boot(
                            boot_timeout,
                            power_wait_timeout,
                            use_init_sh,
                            true,
                        );
                    }
                    if self.probe_marker_ready(Duration::from_secs(2)) {
                        return Ok(None);
                    }
                    self.write_all_bytes(&[0x03, b'\r', b'\n'])?;
                    let _ = self.drain_input(Duration::from_millis(400), false)?;
                    let (re_state, _) = self.probe_prompt_raw()?;
                    match re_state {
                        PromptState::LinuxShell => return Ok(None),
                        PromptState::UBoot => {
                            return self.handle_uboot_boot(boot_timeout, use_init_sh).map(Some);
                        }
                        _ => {
                            if self.probe_marker_ready(Duration::from_secs(2)) {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
        }

        eprintln!(
            "[serial] No response yet — power on the feeder now to catch U-Boot autoboot (waiting up to {}s)...",
            power_wait_timeout.as_secs()
        );
        self.wait_for_power_and_boot(boot_timeout, power_wait_timeout, use_init_sh, false)
    }

    fn wait_for_power_and_boot(
        &mut self,
        boot_timeout: Duration,
        power_wait_timeout: Duration,
        use_init_sh: bool,
        start_pulsing: bool,
    ) -> Result<Option<String>> {
        let deadline = Instant::now() + power_wait_timeout;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut pulsing = start_pulsing;
        let mut last_pulse = Instant::now() - Duration::from_millis(50);

        if pulsing {
            self.write_all_bytes(b"\r")?;
            last_pulse = Instant::now();
        }

        while Instant::now() < deadline {
            let n = self.read_chunk(&mut tmp, false)?;
            if n > 0 {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 8192 {
                    let keep_from = buf.len() - 4096;
                    buf.drain(..keep_from);
                }
                let tail = String::from_utf8_lossy(&buf);

                if tail.contains("SigmaStar #")
                    || matches!(classify_prompt(&tail), PromptState::UBoot)
                {
                    eprintln!("[serial] Caught U-Boot prompt (SigmaStar #)!");
                    return self.handle_uboot_boot(boot_timeout, use_init_sh).map(Some);
                }

                if tail.contains("can't access tty; job control turned off")
                    || tail.contains("/ #")
                    || tail.contains("~ #")
                    || matches!(classify_prompt(&tail), PromptState::LinuxShell)
                {
                    eprintln!(
                        "[serial] Detected Linux shell directly (U-Boot window already passed)"
                    );
                    let _ = self.drain_input(Duration::from_millis(250), false)?;
                    return Ok(None);
                }

                if !pulsing && detect_early_boot_banner(&tail) {
                    eprintln!(
                        "[serial] Early boot output detected; pulsing CR every 50ms to interrupt autoboot..."
                    );
                    pulsing = true;
                    self.write_all_bytes(b"\r")?;
                    last_pulse = Instant::now();
                } else if pulsing && tail.contains("Starting kernel") {
                    eprintln!(
                        "[serial] U-Boot already starting kernel; waiting for Linux shell..."
                    );
                    self.wait_for_linux_shell(boot_timeout)?;
                    return Ok(None);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }

            if pulsing && last_pulse.elapsed() >= Duration::from_millis(50) {
                self.write_all_bytes(b"\r")?;
                last_pulse = Instant::now();
            }
        }

        bail!(
            "timed out waiting {}s for feeder power-on / U-Boot autoboot (see {})",
            power_wait_timeout.as_secs(),
            self.log_path.display()
        )
    }

    fn read_until_uboot_prompt(&mut self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];

        while Instant::now() < deadline {
            let n = self.read_chunk(&mut tmp, false)?;
            if n > 0 {
                buf.extend_from_slice(&tmp[..n]);
                let text = String::from_utf8_lossy(&buf);
                if text.contains("SigmaStar #") {
                    return Ok(text.into_owned());
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        bail!(
            "timed out after {}s waiting for U-Boot prompt (see {})",
            timeout.as_secs(),
            self.log_path.display()
        )
    }

    fn write_uboot_paced(&mut self, bytes: &[u8]) -> Result<()> {
        // U-Boot uses polled UART without hardware flow control; pace long commands
        // (~2ms per 4 bytes) so its small RX FIFO never drops characters in `setenv bootargs`.
        for chunk in bytes.chunks(4) {
            self.write_all_bytes(chunk)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn uboot_exec(&mut self, cmd: &str, timeout: Duration) -> Result<String> {
        self.drain_input(Duration::from_millis(150), false)?;
        self.write_uboot_paced(format!("{cmd}\r\n").as_bytes())?;
        let raw = self.read_until_uboot_prompt(timeout)?;
        Ok(clean_uboot_output(&raw, cmd))
    }

    fn handle_uboot_boot(&mut self, boot_timeout: Duration, use_init_sh: bool) -> Result<String> {
        // Flush any queued CR pulses that arrived right as U-Boot stopped autoboot.
        let _ = self.drain_input(Duration::from_millis(350), false)?;
        eprintln!("[serial] Capturing U-Boot printenv (never calls saveenv)...");
        let printenv = self.uboot_exec("printenv", Duration::from_secs(10))?;

        if use_init_sh {
            let base_bootargs = match extract_uboot_bootargs(&printenv) {
                Some(b) => b,
                None => {
                    eprintln!(
                        "[warn] Could not parse bootargs from U-Boot printenv; falling back to known PF11 stock bootargs"
                    );
                    PF11_STOCK_BOOTARGS.to_string()
                }
            };
            let rewritten = rewrite_bootargs_for_init_sh(&base_bootargs)?;
            eprintln!(
                "[serial] Setting transient U-Boot bootargs with init=/bin/sh (no saveenv)..."
            );
            self.uboot_exec(
                &format!("setenv bootargs {rewritten}"),
                Duration::from_secs(10),
            )?;

            let verify = self.uboot_exec("printenv bootargs", Duration::from_secs(10))?;
            if !verify.contains("init=/bin/sh") || !verify.contains("mtdparts=") {
                bail!(
                    "U-Boot bootargs verification failed after setenv; got:\n{}",
                    verify.trim()
                );
            }
            eprintln!("[serial] Verified transient bootargs contain init=/bin/sh");
        } else {
            eprintln!("[serial] --uboot-normal-boot set; leaving U-Boot bootargs unchanged");
        }

        eprintln!("[serial] Running 'run bootcmd'...");
        self.drain_input(Duration::from_millis(50), false)?;
        self.write_all_bytes(b"run bootcmd\r\n")?;
        self.wait_for_linux_shell(boot_timeout)?;
        Ok(printenv)
    }

    fn probe_marker_ready(&mut self, timeout: Duration) -> bool {
        matches!(
            self.exec("echo READY", timeout),
            Ok(out) if out.exit_code == 0 && out.body.contains("READY")
        )
    }

    fn wait_for_linux_shell(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut last_nudge = Instant::now();
        let mut last_probe = Instant::now();

        while Instant::now() < deadline {
            let n = self.read_chunk(&mut tmp, false)?;
            if n > 0 {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 8192 {
                    let keep_from = buf.len() - 4096;
                    buf.drain(..keep_from);
                }
                let tail = String::from_utf8_lossy(&buf);
                if tail.contains("can't access tty; job control turned off") {
                    let _ = self.drain_input(Duration::from_millis(250), false)?;
                    return Ok(());
                }
                if tail.contains("/ #")
                    || tail.contains("~ #")
                    || matches!(classify_prompt(&tail), PromptState::LinuxShell)
                {
                    return Ok(());
                }
                if tail.contains("login:") {
                    self.write_all_bytes(b"\r\n")?;
                    let raw = self.drain_input(Duration::from_millis(800), false)?;
                    let after = String::from_utf8_lossy(&raw);
                    if matches!(classify_prompt(&after), PromptState::LinuxShell) {
                        return Ok(());
                    }
                    bail!(
                        "encountered login: prompt without passwordless root shell; \
                         ensure U-Boot boots with init=/bin/sh or log in manually (see {})",
                        self.log_path.display()
                    );
                }
                if tail.contains("Please press Enter") {
                    self.write_all_bytes(b"\r\n")?;
                    buf.clear();
                    last_nudge = Instant::now();
                }
            } else {
                if last_nudge.elapsed() >= Duration::from_secs(3) {
                    let _ = self.write_all_bytes(b"\r\n");
                    last_nudge = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            if last_probe.elapsed() >= Duration::from_secs(5) {
                if self.probe_marker_ready(Duration::from_secs(2)) {
                    return Ok(());
                }
                buf.clear();
                last_probe = Instant::now();
                last_nudge = Instant::now();
            }
        }

        // One final marker probe in case prompt is quiet or obscured
        if self.probe_marker_ready(Duration::from_secs(3)) {
            return Ok(());
        }

        bail!(
            "timed out waiting for Linux shell after {}s (see {})",
            timeout.as_secs(),
            self.log_path.display()
        )
    }

    pub fn exec(&mut self, cmd: &str, timeout: Duration) -> Result<MarkerOutput> {
        self.exec_inner(cmd, timeout, false)
    }

    pub fn exec_checked(&mut self, cmd: &str, timeout: Duration) -> Result<String> {
        let out = self.exec_inner(cmd, timeout, false)?;
        if out.exit_code != 0 {
            bail!(
                "serial command failed (rc={}): {}\n{}",
                out.exit_code,
                cmd,
                out.body.trim()
            );
        }
        Ok(out.body)
    }

    pub fn exec_sensitive_checked(&mut self, cmd: &str, timeout: Duration) -> Result<String> {
        let out = self.exec_inner(cmd, timeout, true)?;
        if out.exit_code != 0 {
            bail!("sensitive serial command failed (rc={})", out.exit_code);
        }
        Ok(out.body)
    }

    fn exec_inner(
        &mut self,
        cmd: &str,
        timeout: Duration,
        redact_log: bool,
    ) -> Result<MarkerOutput> {
        self.drain_input(Duration::from_millis(40), redact_log)?;
        self.counter += 1;
        let pid = std::process::id();
        let start_marker = format!("__PF11START_{pid}_{}__", self.counter);
        let end_marker = format!("__PF11DONE_{pid}_{}__", self.counter);
        let wire = format!(
            "echo {start_marker}; {cmd}; __pf11_rc=$?; echo \"\"; echo {end_marker}:$__pf11_rc\r\n"
        );
        self.write_all_bytes(wire.as_bytes())?;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            let n = self.read_chunk(&mut tmp, redact_log)?;
            if n > 0 {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(parsed) = extract_marker_result(&buf, &start_marker, &end_marker) {
                    if redact_log {
                        self.log_raw(
                            format!("\n[REDACTED sensitive command rc={}]\n", parsed.exit_code)
                                .as_bytes(),
                        );
                    }
                    return Ok(parsed);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        if redact_log {
            self.log_raw(b"\n[REDACTED sensitive command TIMEOUT]\n");
            bail!(
                "sensitive serial command timed out after {}s",
                timeout.as_secs()
            );
        }

        let partial = String::from_utf8_lossy(&buf);
        bail!(
            "serial command timed out after {}s: {}\npartial output:\n{}",
            timeout.as_secs(),
            cmd,
            partial
        )
    }

    pub fn upload_file_chunked(
        &mut self,
        bytes: &[u8],
        remote_path: &str,
        mode: &str,
        chunk_size: usize,
        sensitive: bool,
    ) -> Result<bool> {
        let local_md5 = md5_hex(bytes);

        // Skip upload if remote file already matches MD5 (redact serial log when sensitive)
        let md5_check_cmd = format!("md5sum '{remote_path}' 2>/dev/null || true");
        if let Ok(out) = self.exec_inner(&md5_check_cmd, Duration::from_secs(10), sensitive) {
            if extract_md5_token(&out.body).as_deref() == Some(local_md5.as_str()) {
                let label = if sensitive { "<redacted>" } else { remote_path };
                eprintln!("[upload] {label} already matches remote content; skipping");
                return Ok(false);
            }
        }

        let b64 = BASE64.encode(bytes);
        let tmp_chunk = "/tmp/_pf11_c";
        let tmp_b64 = "/tmp/_pf11_up.b64";
        let remote_tmp = format!("{remote_path}.tmp");
        let total = b64.len();

        let setup_cmd = format!("rm -f '{tmp_chunk}' '{tmp_b64}' '{remote_tmp}'");
        if sensitive {
            self.exec_sensitive_checked(&setup_cmd, Duration::from_secs(10))?;
        } else {
            self.exec_checked(&setup_cmd, Duration::from_secs(10))?;
        }

        let mut sent = 0;
        let mut step = 0;
        let t0 = Instant::now();
        let label = if sensitive { "<redacted>" } else { remote_path };
        eprintln!(
            "[upload] {label} ({} B, b64={total}, chunk={chunk_size}, md5={local_md5})",
            bytes.len()
        );

        const MAX_CHUNK_RETRIES: u32 = 3;
        let prev_suppress = self.suppress_console;
        self.suppress_console = true;
        let chunk_res: Result<()> = (|| {
            while sent < total {
                let end = (sent + chunk_size).min(total);
                let chunk = &b64[sent..end];
                let cmd = format!(
                    "printf '%s' '{chunk}' > '{tmp_chunk}' && cat '{tmp_chunk}' >> '{tmp_b64}'"
                );
                let mut last_err = None;
                for attempt in 0..=MAX_CHUNK_RETRIES {
                    if attempt > 0 {
                        eprintln!(
                            "  [retry {attempt}/{MAX_CHUNK_RETRIES}] chunk {} (offset {sent}/{total})",
                            step + 1
                        );
                        let clear_cmd = format!("rm -f '{tmp_chunk}'");
                        let _ = self.exec_inner(&clear_cmd, Duration::from_secs(5), sensitive);
                    }
                    let res = if sensitive {
                        self.exec_sensitive_checked(&cmd, Duration::from_secs(15))
                    } else {
                        self.exec_checked(&cmd, Duration::from_secs(15))
                    };
                    match res {
                        Ok(_) => {
                            last_err = None;
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                        }
                    }
                }
                if let Some(e) = last_err {
                    return Err(e).with_context(|| {
                        format!(
                            "chunk {} (offset {sent}/{total}) failed after {MAX_CHUNK_RETRIES} retries",
                            step + 1
                        )
                    });
                }
                sent = end;
                step += 1;
                if step % 50 == 0 || sent >= total {
                    let pct = (sent as f64) * 100.0 / (total.max(1) as f64);
                    let rate = (sent as f64) / t0.elapsed().as_secs_f64().max(0.01);
                    eprintln!("  chunk {step}: {sent}/{total} ({pct:.1}%) @ {rate:.0} B/s");
                }
            }
            Ok(())
        })();
        self.suppress_console = prev_suppress;

        let upload_res: Result<()> = (|| {
            chunk_res?;

            let decode_cmd = format!(
                "base64 -d '{tmp_b64}' > '{remote_tmp}' && rm -f '{tmp_chunk}' '{tmp_b64}'"
            );
            if sensitive {
                self.exec_sensitive_checked(&decode_cmd, Duration::from_secs(30))?;
            } else {
                self.exec_checked(&decode_cmd, Duration::from_secs(30))?;
            }

            let md5_out =
                self.exec_checked(&format!("md5sum '{remote_tmp}'"), Duration::from_secs(15))?;
            let remote_md5 = extract_md5_token(&md5_out).with_context(|| {
                format!("could not parse remote md5sum output: {}", md5_out.trim())
            })?;
            if remote_md5 != local_md5 {
                bail!("MD5 mismatch uploading {label}: local={local_md5}, remote={remote_md5}");
            }

            self.exec_checked(
                &format!(
                    "mv '{remote_tmp}' '{remote_path}' && chmod {mode} '{remote_path}' && sync"
                ),
                Duration::from_secs(15),
            )?;
            Ok(())
        })();

        if let Err(e) = upload_res {
            let cleanup_cmd = format!("rm -f '{tmp_chunk}' '{tmp_b64}' '{remote_tmp}'");
            let _ = self.exec_inner(&cleanup_cmd, Duration::from_secs(5), sensitive);
            return Err(e);
        }

        // Belt-and-suspenders cleanup on success
        let _ = self.exec_inner(
            &format!("rm -f '{tmp_chunk}' '{tmp_b64}'"),
            Duration::from_secs(5),
            sensitive,
        );

        if sensitive {
            eprintln!("[upload] OK: {label} (mode {mode})");
        } else {
            eprintln!("[upload] OK: {label} md5={local_md5} (mode {mode})");
        }
        Ok(true)
    }
}

pub fn detect_early_boot_banner(text: &str) -> bool {
    const TOKENS: [&str; 7] = [
        "IPL",
        "U-Boot",
        "Hit any key",
        "autoboot",
        "DRAM",
        "SF:",
        "Flash:",
    ];
    TOKENS.iter().any(|tok| text.contains(tok))
}

fn clean_uboot_output(raw: &str, cmd: &str) -> String {
    let trimmed = raw
        .rfind("SigmaStar #")
        .map(|idx| &raw[..idx])
        .unwrap_or(raw);
    let mut lines: Vec<&str> = trimmed.lines().map(|l| l.trim_end_matches('\r')).collect();
    if let Some(first) = lines.first() {
        if first.trim() == cmd.trim() {
            lines.remove(0);
        }
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

pub fn classify_prompt(text: &str) -> PromptState {
    let last_non_empty = text
        .lines()
        .rev()
        .map(str::trim_end)
        .find(|l| !l.trim().is_empty());

    if text.contains("SigmaStar #") || last_non_empty.is_some_and(|l| l.ends_with("SigmaStar #")) {
        return PromptState::UBoot;
    }

    if let Some(last) = last_non_empty {
        let trimmed = last.trim();
        if trimmed == ">" {
            return PromptState::Continuation;
        }
        if trimmed == "#"
            || trimmed.ends_with(" #")
            || trimmed.ends_with(":~#")
            || trimmed.ends_with("/ #")
        {
            return PromptState::LinuxShell;
        }
    }

    PromptState::Unknown
}

pub fn extract_marker_result(
    buf: &[u8],
    start_marker: &str,
    end_marker: &str,
) -> Option<MarkerOutput> {
    let text = String::from_utf8_lossy(buf);
    let end_needle = format!("{end_marker}:");

    // Only inspect '\n'-terminated complete lines so partial echoes/markers never match.
    let all_lines: Vec<&str> = text.split('\n').collect();
    let complete_lines = &all_lines[..all_lines.len().saturating_sub(1)];

    let start_idx = complete_lines
        .iter()
        .position(|line| line.trim_end_matches('\r') == start_marker)?;

    for (offset, line) in complete_lines[start_idx + 1..].iter().enumerate() {
        let clean_line = line.trim_end_matches('\r');
        if let Some(code_str) = clean_line.strip_prefix(&end_needle) {
            if !code_str.is_empty() && code_str.bytes().all(|b| b.is_ascii_digit()) {
                let exit_code = code_str.parse::<i32>().ok()?;
                let end_idx = start_idx + 1 + offset;
                let mut out_lines: Vec<&str> = complete_lines[start_idx + 1..end_idx]
                    .iter()
                    .map(|l| l.trim_end_matches('\r'))
                    .collect();
                // Drop the single trailing blank line emitted by `echo ""` before the end marker.
                if out_lines.last().is_some_and(|l| l.is_empty()) {
                    out_lines.pop();
                }
                return Some(MarkerOutput {
                    exit_code,
                    body: out_lines.join("\n"),
                });
            }
        }
    }

    None
}

pub fn detect_serial_port(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.exists() {
            bail!("specified serial port does not exist: {}", p.display());
        }
        return Ok(p.to_path_buf());
    }

    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("cu.usbserial-")
                || s.starts_with("cu.usbmodem")
                || s.starts_with("ttyUSB")
            {
                candidates.push(entry.path());
            }
        }
    }
    candidates.sort();

    match candidates.len() {
        0 => bail!(
            "no USB serial port found (/dev/cu.usbserial-*, /dev/cu.usbmodem*, /dev/ttyUSB*); pass --port <device>"
        ),
        1 => Ok(candidates.remove(0)),
        _ => {
            let list = candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("multiple USB serial ports found ({list}); pass --port <device>");
        }
    }
}

fn configure_raw_115200(fd: libc::c_int) -> Result<()> {
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return Err(io::Error::last_os_error()).context("tcgetattr failed");
        }
        libc::cfmakeraw(&mut tio);
        tio.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CS8;
        tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CSIZE);
        tio.c_cflag |= libc::CS8;
        // Disable hardware flow control (CRTSCTS)
        tio.c_cflag &= !libc::CRTSCTS;
        // Disable software flow control
        tio.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);

        if libc::cfsetispeed(&mut tio, libc::B115200) != 0 {
            return Err(io::Error::last_os_error()).context("cfsetispeed failed");
        }
        if libc::cfsetospeed(&mut tio, libc::B115200) != 0 {
            return Err(io::Error::last_os_error()).context("cfsetospeed failed");
        }

        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 1;

        if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
            return Err(io::Error::last_os_error()).context("tcsetattr failed");
        }
        let _ = libc::tcflush(fd, libc::TCIOFLUSH);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_parser_extracts_between_start_and_end_markers() {
        let raw = b"/ # echo __S__; uname -a; __pf11_rc=$?; echo \"\"; echo __E__:$__pf11_rc\r\n\
__S__\r\n\
Linux (none) 5.10.117 armv7l\r\n\
\r\n\
__E__:0\r\n\
/ # ";
        let parsed = extract_marker_result(raw, "__S__", "__E__").unwrap();
        assert_eq!(parsed.exit_code, 0);
        assert_eq!(parsed.body, "Linux (none) 5.10.117 armv7l");
    }

    #[test]
    fn marker_parser_handles_wrapped_echo_spam_and_fused_pre_end_line() {
        let raw =
            b"/ # echo __S__; ls /very/long/path/that/wraps/across/terminal/columns/on/ash\r\n\
; __pf11_rc=$?; echo \"\"; echo\r\n\
__E__:$__pf11_rc\r\n\
[  12.345] MI_VENC noise before start\r\n\
__S__\r\n\
ls: /nope: No such file\r\n\
[  12.400] MI_VENC interleaved spam\r\n\
fused_tail[  12.401] MI_SYS_DBG\r\n\
__E__:1\r\n\
/ # ";
        let parsed = extract_marker_result(raw, "__S__", "__E__").unwrap();
        assert_eq!(parsed.exit_code, 1);
        assert_eq!(
            parsed.body,
            "ls: /nope: No such file\n\
[  12.400] MI_VENC interleaved spam\n\
fused_tail[  12.401] MI_SYS_DBG"
        );
    }

    #[test]
    fn marker_parser_ignores_end_marker_before_start_marker() {
        let raw = b"stale __E__:0\r\n__E__:99\r\n__S__\r\nactual\r\n\r\n__E__:0\r\n";
        let parsed = extract_marker_result(raw, "__S__", "__E__").unwrap();
        assert_eq!(parsed.exit_code, 0);
        assert_eq!(parsed.body, "actual");
    }

    #[test]
    fn marker_parser_returns_none_until_complete_line() {
        let raw = b"__S__\r\noutput\r\n\r\n__E__:0";
        assert!(extract_marker_result(raw, "__S__", "__E__").is_none());
    }

    #[test]
    fn prompt_classifier_detects_uboot_linux_and_continuation() {
        assert_eq!(classify_prompt("SigmaStar # "), PromptState::UBoot);
        assert_eq!(classify_prompt("/ext # "), PromptState::LinuxShell);
        assert_eq!(classify_prompt(" #"), PromptState::LinuxShell);
        assert_eq!(classify_prompt("> "), PromptState::Continuation);
        assert_eq!(classify_prompt("booting kernel..."), PromptState::Unknown);
    }

    #[test]
    fn early_boot_banner_matches_uboot_signatures_only() {
        assert!(detect_early_boot_banner("IPL g123456\r\n"));
        assert!(detect_early_boot_banner("U-Boot 2015.01 (Aug 2024)\r\n"));
        assert!(detect_early_boot_banner("Hit any key to stop autoboot:  1"));
        assert!(detect_early_boot_banner("DRAM:  128 MiB"));
        assert!(detect_early_boot_banner("SF: Detected NOR flash"));
        assert!(detect_early_boot_banner("Flash: 16 MiB"));
        assert!(!detect_early_boot_banner(""));
        assert!(!detect_early_boot_banner("idle noise line\r\n"));
        assert!(!detect_early_boot_banner("   \r\n"));
    }

    #[test]
    fn clean_uboot_output_strips_echo_and_prompt() {
        let raw = "printenv\r\nbaudrate=115200\r\nbootargs=foo\r\nSigmaStar # ";
        assert_eq!(
            clean_uboot_output(raw, "printenv"),
            "baudrate=115200\nbootargs=foo"
        );
    }
}
