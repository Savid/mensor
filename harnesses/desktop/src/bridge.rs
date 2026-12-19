//! Private helper socket. Neither helper paths nor arguments come from tool calls.
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use super::Answer;

pub(super) struct Bridge {
    child: Child,
    io: BufReader<UnixStream>,
    buffer: Vec<u8>,
}

fn failed(e: &std::io::Error) -> String {
    format!("desktop helper unavailable ({e}), check the session before retrying")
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
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| failed(&e))?;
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
                "wayland":include_str!("../linux/wayland.py")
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
        self.send(request)?;
        self.io
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(timeout)))
            .map_err(|e| failed(&e))?;
        self.buffer.clear();
        (&mut self.io)
            .take(6 * 1024 * 1024)
            .read_until(b'\n', &mut self.buffer)
            .map_err(|e| failed(&e))?;
        if self.buffer.last() != Some(&b'\n') {
            return Err(
                "desktop helper lost or reply too large, check the session before retrying".into(),
            );
        }
        serde_json::from_slice(&self.buffer).map_err(|_| "invalid desktop helper reply".into())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Give a healthy helper time to close its portal session and release input.
        let socket = self.io.get_ref();
        let _ = socket.shutdown(std::net::Shutdown::Write);
        if socket
            .set_read_timeout(Some(Duration::from_millis(700)))
            .is_err()
            || !matches!(socket.take(1).read(&mut [0]), Ok(0))
        {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
