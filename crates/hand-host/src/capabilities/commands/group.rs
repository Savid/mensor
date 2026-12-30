//! A command as a child of the hand's process, in a process group of its own.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

/// The process groups of the commands run, which every copy of a
/// [`Commands`] shares, killed when the last copy is dropped.
#[derive(Debug, Default)]
pub(super) struct Started(Mutex<Vec<Leader>>);

/// A command's first process, whose id is its group's, and when it started.
/// A group keeps its id from being taken while any process is in it, but a
/// group that has ended frees it for another, which the start tells apart.
#[derive(Debug)]
struct Leader {
    pid: Pid,
    since: Option<u64>,
}

impl Started {
    /// Records the group `leader` leads, and forgets every group that has
    /// no process left.
    fn add(&self, leader: u32) {
        let Ok(pid) = i32::try_from(leader) else {
            return;
        };
        let mut groups = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        groups.retain(|group| killpg(group.pid, None).is_ok());
        groups.push(Leader {
            pid: Pid::from_raw(pid),
            since: started(leader),
        });
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let groups = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        for group in groups.iter() {
            let taken = u32::try_from(group.pid.as_raw())
                .ok()
                .and_then(started)
                .is_some_and(|since| Some(since) != group.since);
            if !taken {
                let _ = killpg(group.pid, Signal::SIGKILL);
            }
        }
    }
}

/// When the process `pid` started, in clock ticks since boot, if it is
/// there.
#[cfg(target_os = "linux")]
fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    // After the name: the state, the field numbered 3, then on to the
    // start, numbered 22.
    fields.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn started(_: u32) -> Option<u64> {
    None
}

impl Started {
    /// Starts `command` with bash in `directory`, in a process group of its
    /// own, without the variables `hidden`. It does so at once: the future
    /// is for macOS, where starting a command waits.
    pub(super) fn start(
        &self,
        command: &str,
        directory: &Path,
        hidden: &[String],
    ) -> impl Future<Output = io::Result<Running>> {
        std::future::ready(self.spawn(command, directory, hidden))
    }

    fn spawn(&self, command: &str, directory: &Path, hidden: &[String]) -> io::Result<Running> {
        let mut bash = Command::new("bash");
        bash.arg("-c")
            .arg(command)
            .current_dir(directory)
            .env("PWD", directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        for name in hidden {
            bash.env_remove(name);
        }
        let child = bash.spawn()?;
        let leader = child.id();
        if let Some(leader) = leader {
            self.add(leader);
        }
        Ok(Running {
            child,
            leader,
            armed: true,
        })
    }
}

/// A command, killed with its process group if it is dropped before it
/// ends.
pub(super) struct Running {
    child: Child,
    leader: Option<u32>,
    armed: bool,
}

impl Running {
    /// Its two output streams, once.
    pub(super) fn output(&mut self) -> (Option<ChildStdout>, Option<ChildStderr>) {
        (self.child.stdout.take(), self.child.stderr.take())
    }

    /// Waits for it to end, and gives its exit code if it exited.
    pub(super) async fn wait(&mut self) -> io::Result<Option<i32>> {
        let status = self.child.wait().await?;
        self.armed = false;
        Ok(status.code())
    }

    /// Kills it and everything in its group.
    pub(super) fn kill(&self) {
        let leader = self.leader.and_then(|leader| i32::try_from(leader).ok());
        if let Some(leader) = leader {
            let _ = killpg(Pid::from_raw(leader), Signal::SIGKILL);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.armed {
            self.kill();
        }
    }
}
