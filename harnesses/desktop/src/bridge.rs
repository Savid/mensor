//! Private helper socket. Neither helper paths nor arguments come from tool calls.
use std::io::{BufRead, BufReader, PipeReader, PipeWriter, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_kit::caller;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use serde_json::{Value, json};

use super::Answer;

pub(super) struct Bridge {
    child: Child,
    io: BufReader<UnixStream>,
    buffer: Vec<u8>,
    gone: Gone,
}

/// Tells the helper that nobody waits for the request under way: its end can be read from then on. The helper only
/// looks, between two whole key presses or clicks, and reads nothing, so what is told late counts for no later request.
struct Gone {
    seen: PipeReader,
    tell: PipeWriter,
    told: bool,
}

impl Gone {
    /// Waits for `most` at most and says whether `reply` can be read. Tells of a caller that goes meanwhile.
    fn wait(&mut self, reply: &UnixStream, most: Duration) -> std::io::Result<bool> {
        let most = Timespec::try_from(most).unwrap_or_default();
        let mut on = vec![PollFd::new(reply, PollFlags::IN)];
        let caller = caller::fd().filter(|_| !self.told);
        on.extend((caller.iter()).map(|fd| PollFd::new(fd, PollFlags::IN)));
        match poll(&mut on, Some(&most)) {
            Err(Errno::INTR) => return Ok(false),
            done => done?,
        };
        let ready = !on[0].revents().is_empty();
        if on.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
            self.told = true;
            self.tell.write_all(&[0])?;
        }
        Ok(ready)
    }

    /// Before the next request.
    fn forget(&mut self) -> std::io::Result<()> {
        if std::mem::take(&mut self.told) {
            self.seen.read_exact(&mut [0])?;
        }
        Ok(())
    }
}

fn failed(e: &std::io::Error) -> String {
    format!("desktop helper unavailable ({e})")
}

impl Bridge {
    /// Starts the helper of the policy's backend. On a Mac it asks a person for the access it lacks, but no question in `asked`.
    pub(super) fn start(policy: &Value, asked: &[Value]) -> Result<Self, String> {
        let (socket, other) = UnixStream::pair().map_err(|e| failed(&e))?;
        socket
            .set_write_timeout(Some(Duration::from_secs(4)))
            .map_err(|e| failed(&e))?;
        let (seen, tell) = std::io::pipe().map_err(|e| failed(&e))?;
        let mac = policy["backend"] == "macos";
        let mut command = if mac {
            // The helper lies beside the program itself, not beside a link to it.
            let exe = std::env::current_exe().and_then(|exe| exe.canonicalize());
            let exe = exe.map_err(|e| failed(&e))?;
            let mut helper = Command::new(
                exe.with_file_name("desktop-harness.app/Contents/MacOS/desktop-macos"),
            );
            // Nothing in it can lead code into the helper, which has access to the screen.
            helper.env_clear();
            helper
        } else {
            let mut python = Command::new("/usr/bin/python3");
            python.args(["-I", "-u", "-c", include_str!("../linux/driver.py")]);
            python
        };
        let child = command
            // It answers there too, and has the end of `Gone` as its standard output.
            .stdin(OwnedFd::from(other))
            .stdout(seen.try_clone().map_err(|e| failed(&e))?)
            // The helper's own diagnostics go to the daemon log, separate from replies.
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                let program = command.get_program().to_string_lossy();
                let build = if mac && e.kind() == std::io::ErrorKind::NotFound {
                    ". Build it with harnesses/desktop/macos/build.sh, into the folder of desktop-harness"
                } else {
                    ""
                };
                format!("cannot start {program}: {e}{build}")
            })?;
        let mut bridge = Self {
            child,
            io: BufReader::new(socket),
            buffer: Vec::new(),
            gone: Gone {
                seen,
                tell,
                told: false,
            },
        };
        if mac {
            bridge.send(&json!({"policy":policy, "asked":asked}))?;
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
        const LIMIT: usize = 6 * 1024 * 1024;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        self.gone.forget().map_err(|e| failed(&e))?;
        self.send(request)?;
        self.buffer.clear();
        // A per-read timeout alone lets a trickling transport keep the lease forever.
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("desktop helper reply timed out".into());
            }
            if self.io.buffer().is_empty()
                && !(self.gone.wait(self.io.get_ref(), left)).map_err(|e| failed(&e))?
            {
                continue;
            }
            let chunk = self.io.fill_buf().map_err(|e| failed(&e))?;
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
