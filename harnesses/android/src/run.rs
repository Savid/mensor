//! Running the device's own tools in `/system/bin`: one program at a time, with a time limit and a cap on what it
//! writes. Its output lands in a buffer reused from one run to the next; a screen capture is tens of megabytes.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

/// Where the tools are.
pub const BIN: &str = "/system/bin";

/// Runs one program and gives what it wrote to stdout.
pub trait Run {
    /// Runs `program` in `/system/bin` with `args`. A program that cannot run, exits other than 0, or writes only to
    /// stderr is an error that says what it wrote.
    fn run(&mut self, program: &str, args: &[&str]) -> Result<&[u8], String>;
}

/// Runs programs as processes.
pub struct System {
    /// How long one program may run.
    pub timeout: Duration,
    /// The most bytes kept of its stdout. A capture of a 1440x3040 screen is 17.5 MB.
    pub max_output: usize,
    out: Vec<u8>,
}

impl Default for System {
    fn default() -> System {
        System {
            timeout: Duration::from_secs(30),
            max_output: 64 * 1024 * 1024,
            out: Vec::new(),
        }
    }
}

/// The most of stderr kept, to say why a program failed.
const MAX_STDERR: usize = 64 * 1024;

/// Reads `pipe` to its end into `buf`, keeping at most `max` bytes; whether more came.
fn drain(mut pipe: impl Read, buf: &mut Vec<u8>, max: usize) -> bool {
    buf.clear();
    let limit = u64::try_from(max).unwrap_or(u64::MAX) + 1;
    let _ = pipe.by_ref().take(limit).read_to_end(buf);
    let over = buf.len() > max;
    if over {
        buf.truncate(max);
        let _ = std::io::copy(&mut pipe, &mut std::io::sink());
    }
    over
}

fn said(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    text[..text.floor_char_boundary(500)].to_owned()
}

impl Run for System {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<&[u8], String> {
        let mut child = Command::new(Path::new(BIN).join(program))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group, so a timeout ends whatever it started too, and with it the pipes.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("{program} could not run: {e}"))?;
        // Each pipe is read on its own thread, so neither fills while the other is read; the threads say when
        // their pipe ends, and this one waits for that with a deadline.
        let (tx, rx) = mpsc::channel();
        let mut out = std::mem::take(&mut self.out);
        let max = self.max_output;
        if let Some(pipe) = child.stdout.take() {
            let tx = tx.clone();
            thread::spawn(move || {
                let over = drain(pipe, &mut out, max);
                let _ = tx.send((true, out, over));
            });
        }
        if let Some(pipe) = child.stderr.take() {
            thread::spawn(move || {
                let mut err = Vec::new();
                let over = drain(pipe, &mut err, MAX_STDERR);
                let _ = tx.send((false, err, over));
            });
        } else {
            drop(tx);
        }
        let deadline = Instant::now() + self.timeout;
        let (mut stdout, mut stderr, mut over) = (None, Vec::new(), false);
        for _ in 0..2 {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok((true, bytes, more)) => {
                    stdout = Some(bytes);
                    over = more;
                }
                Ok((false, bytes, _)) => stderr = bytes,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // The group's leader is not yet reaped, so its pid, the group's id, is not anyone else's.
                    if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                        let _ = kill_process_group(group, Signal::KILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} ran longer than {} s",
                        self.timeout.as_secs()
                    ));
                }
            }
        }
        let status = child
            .wait()
            .map_err(|e| format!("{program} could not be waited for: {e}"))?;
        self.out = stdout.unwrap_or_default();
        if !status.success() {
            let why = if stderr.is_empty() {
                &self.out
            } else {
                &stderr
            };
            return Err(format!("{program} failed ({status}): {}", said(why)));
        }
        // uiautomator says it failed only on stderr, and exits 0.
        if self.out.is_empty() && !stderr.is_empty() {
            return Err(format!("{program} failed: {}", said(&stderr)));
        }
        if over {
            return Err(format!(
                "{program} wrote more than {} bytes",
                self.max_output
            ));
        }
        Ok(&self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_that_is_not_there_is_an_error() {
        // /system/bin is not on the machine the tests run on; the runner says so rather than panicking.
        let mut system = System::default();
        if Path::new(BIN).join("no-such-tool").exists() {
            return;
        }
        let error = system.run("no-such-tool", &[]).unwrap_err();
        assert!(error.contains("could not run"), "{error}");
    }

    #[test]
    fn a_timeout_ends_what_the_tool_started_too() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let script = format!("(sleep 0.5; echo x > '{}') & sleep 30", mark.display());
        let mut system = System {
            timeout: Duration::from_millis(200),
            ..System::default()
        };
        let started = Instant::now();
        // An absolute program replaces /system/bin in the join.
        let error = system.run("/bin/sh", &["-c", &script]).unwrap_err();
        assert!(error.contains("ran longer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // Sleeps only to show the background job, which held the pipes, never gets to write.
        thread::sleep(Duration::from_secs(1));
        assert!(
            !mark.exists(),
            "the tool's background job outlived the timeout"
        );
    }

    #[test]
    fn a_pipe_past_its_cap_is_cut_and_drained() {
        let mut buf = vec![9; 3];
        assert!(!drain(&b"hello"[..], &mut buf, 10));
        assert_eq!(buf, b"hello");
        assert!(drain(&b"hello world"[..], &mut buf, 5));
        assert_eq!(buf, b"hello");
    }
}
