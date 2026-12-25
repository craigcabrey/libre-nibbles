use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsFd;
use std::pin::Pin;
use std::time::Duration;

use nix::sys::termios::{
    cfmakeraw, cfsetspeed, tcsetattr, BaudRate, ControlFlags, SetArg, Termios,
};
use tokio::io::unix::AsyncFd;
use tracing::{debug, info, warn};

use super::frame::{Frame, FrameDecoder};
use super::McuTransport;

pub struct DirectUartTransport {
    device: String,
    baud: u32,
    fd: Option<AsyncFd<File>>,
    decoder: FrameDecoder,
    rx_queue: Vec<Frame>,
    tmp: [u8; 512],
    backoff_ms: u64,
}

impl DirectUartTransport {
    pub fn new(device: String, baud: u32) -> Self {
        Self {
            device,
            baud,
            fd: None,
            decoder: FrameDecoder::new(),
            rx_queue: Vec::new(),
            tmp: [0u8; 512],
            backoff_ms: 250,
        }
    }

    fn open_port(device: &str, baud: u32) -> Result<AsyncFd<File>, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(device)
            .map_err(|e| format!("failed to open UART {device}: {e}"))?;

        let mut termios: Termios = nix::sys::termios::tcgetattr(file.as_fd())
            .map_err(|e| format!("tcgetattr failed on {device}: {e}"))?;
        cfmakeraw(&mut termios);
        termios
            .control_flags
            .insert(ControlFlags::CLOCAL | ControlFlags::CREAD);
        termios.control_flags.remove(
            ControlFlags::PARENB
                | ControlFlags::CSTOPB
                | ControlFlags::CSIZE
                | ControlFlags::CRTSCTS,
        );
        termios.control_flags.insert(ControlFlags::CS8);

        let baud_rate = match baud {
            9_600 => BaudRate::B9600,
            19_200 => BaudRate::B19200,
            38_400 => BaudRate::B38400,
            57_600 => BaudRate::B57600,
            115_200 => BaudRate::B115200,
            other => return Err(format!("unsupported UART baud rate: {other}")),
        };
        cfsetspeed(&mut termios, baud_rate)
            .map_err(|e| format!("cfsetspeed failed on {device}: {e}"))?;
        tcsetattr(file.as_fd(), SetArg::TCSANOW, &termios)
            .map_err(|e| format!("tcsetattr failed on {device}: {e}"))?;

        // SAFETY: `file` is a newly opened, uniquely owned `std::fs::File` registered for the
        // entire lifetime of the returned `AsyncFd`.
        unsafe { AsyncFd::register(file) }
            .map_err(|e| format!("AsyncFd::register failed for {device}: {e}"))
    }

    async fn ensure_open(&mut self) -> Result<&mut AsyncFd<File>, String> {
        if self.fd.is_none() {
            match Self::open_port(&self.device, self.baud) {
                Ok(fd) => {
                    info!(device = %self.device, baud = self.baud, "opened direct UART transport");
                    self.backoff_ms = 250;
                    self.decoder = FrameDecoder::new();
                    self.fd = Some(fd);
                }
                Err(e) => {
                    let delay = Duration::from_millis(self.backoff_ms);
                    self.backoff_ms = (self.backoff_ms * 2).min(10_000);
                    warn!(device = %self.device, error = %e, retry_ms = delay.as_millis() as u64, "UART open failed");
                    tokio::time::sleep(delay).await;
                    return Err(e);
                }
            }
        }
        Ok(self.fd.as_mut().unwrap())
    }
}

impl McuTransport for DirectUartTransport {
    fn send_frame<'a>(
        &'a mut self,
        frame: &'a Frame,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let wire = frame.encode();
            let fd = self.ensure_open().await?;
            let mut written = 0usize;
            while written < wire.len() {
                let mut guard = fd
                    .writable()
                    .await
                    .map_err(|e| format!("UART writable error: {e}"))?;
                match guard.try_io(|inner| inner.get_ref().write(&wire[written..])) {
                    Ok(Ok(n)) => written += n,
                    Ok(Err(e)) => {
                        self.fd = None;
                        return Err(format!("UART write failed: {e}"));
                    }
                    Err(_would_block) => continue,
                }
            }
            debug!(cmd = ?frame.cmd, len = frame.payload.len(), "sent UART frame");
            Ok(())
        })
    }

    fn recv_frame<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Frame, String>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                if !self.rx_queue.is_empty() {
                    return Ok(self.rx_queue.remove(0));
                }
                self.ensure_open().await?;
                let (fd, tmp) = (self.fd.as_mut().unwrap(), &mut self.tmp);
                let mut guard = fd
                    .readable()
                    .await
                    .map_err(|e| format!("UART readable error: {e}"))?;
                match guard.try_io(|inner| inner.get_ref().read(tmp)) {
                    Ok(Ok(0)) => {
                        self.fd = None;
                        return Err("UART EOF".to_string());
                    }
                    Ok(Ok(n)) => {
                        let parsed = self.decoder.feed(&self.tmp[..n]);
                        self.rx_queue.extend(parsed);
                    }
                    Ok(Err(e)) => {
                        self.fd = None;
                        return Err(format!("UART read failed: {e}"));
                    }
                    Err(_would_block) => continue,
                }
            }
        })
    }

    fn is_connected(&self) -> bool {
        self.fd.is_some()
    }
}
