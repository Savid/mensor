//! Private helper socket. Neither helper paths nor arguments come from tool calls.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Answer;

pub(super) struct Bridge {
    child: Child,
    io: BufReader<UnixStream>,
    buffer: Vec<u8>,
}

fn failed(e: &std::io::Error) -> String {
    format!("desktop helper unavailable ({e})")
}

impl Bridge {
    pub(super) fn start(policy: &Value) -> Result<Self, String> {
        let (socket, other) = UnixStream::pair().map_err(|e| failed(&e))?;
        socket
            .set_write_timeout(Some(Duration::from_secs(4)))
            .map_err(|e| failed(&e))?;
        let mac = policy["backend"] == "macos";
        let mut command = if mac {
            // The operator installs this sibling as a fixed transport to a Mac.
            // No host, command or credentials travel in the agent's requests.
            let exe = std::env::current_exe().map_err(|e| failed(&e))?;
            Command::new(exe.with_file_name("desktop-macos"))
        } else {
            let mut python = Command::new("/usr/bin/python3");
            python.args(["-I", "-u", "-c", include_str!("../linux/driver.py")]);
            python
        };
        let child = command
            .stdin(OwnedFd::from(other.try_clone().map_err(|e| failed(&e))?))
            .stdout(OwnedFd::from(other))
            // The helper's own diagnostics go to the daemon log, separate from replies.
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start {}: {e}",
                    command.get_program().to_string_lossy()
                )
            })?;
        let mut bridge = Self {
            child,
            io: BufReader::new(socket),
            buffer: Vec::new(),
        };
        if mac {
            bridge.send(&json!({"policy":policy}))?;
        } else {
            bridge.send(&json!({
                "policy":policy,
                "targets":include_str!("../linux/targets.py"),
                "accessibility":include_str!("../linux/accessibility.py"),
                "x11":include_str!("../linux/x11.py"),
                "wlroots":include_str!("../linux/wlroots.py"),
                "wayland":include_str!("../linux/wayland.py"),
                "video":include_str!("../linux/video.py")
            }))?;
        }
        Ok(bridge)
    }

    fn send(&mut self, value: &Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        self.io.get_mut().write_all(&bytes).map_err(|e| failed(&e))
    }

    pub(super) fn request(&mut self, request: &Value, timeout: u64) -> Result<Answer, String> {
        const LIMIT: usize = 6 * 1024 * 1024;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        self.send(request)?;
        self.buffer.clear();
        // A per-read timeout alone lets a trickling transport keep the lease forever.
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("desktop helper reply timed out".into());
            }
            self.io
                .get_ref()
                .set_read_timeout(Some(left))
                .map_err(|e| failed(&e))?;
            let chunk = self.io.fill_buf().map_err(|e| match e.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    "desktop helper reply timed out".to_owned()
                }
                _ => failed(&e),
            })?;
            if chunk.is_empty() {
                return Err("desktop helper closed the connection before a complete reply".into());
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let count = newline.map_or(chunk.len(), |n| n + 1);
            // The newline counts towards the limit.
            if self.buffer.len() + count + usize::from(newline.is_none()) > LIMIT {
                return Err("desktop helper reply exceeds 6 MiB".into());
            }
            self.buffer.extend_from_slice(&chunk[..count]);
            self.io.consume(count);
            if newline.is_some() {
                break;
            }
        }
        serde_json::from_slice(&self.buffer).map_err(|_| "invalid desktop helper reply".into())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Give a healthy helper time to close its portal session and release input.
        let grace = Duration::from_millis(700);
        let deadline = Instant::now() + grace;
        let socket = self.io.get_ref();
        let _ = socket.shutdown(std::net::Shutdown::Write);
        if socket.set_read_timeout(Some(grace)).is_ok()
            && matches!(socket.take(1).read(&mut [0]), Ok(0))
        {
            // EOF can precede process exit. Spend only the remainder of the
            // original shutdown budget on cleanup, even for a stuck transport.
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(_) => break,
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(10)));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
