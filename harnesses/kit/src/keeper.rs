//! The keeper: `serve`, the daemon's parent, which outlives it to end what it started.
//!
//! It is the subreaper of all the daemon starts: a process whose parent dies becomes the keeper's child, whatever
//! process group or session it has moved to. So once the daemon is gone, however it went, the keeper kills every
//! process left and knows from `wait` when there is none. It holds the socket's lock until then, which is what `stop`
//! waits for. While the daemon runs, the keeper blocks in `wait` and reaps the orphans it is given.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, getpid, set_child_subreaper, wait};

use crate::Harness;
use crate::cli::{Args, spawn};
use crate::daemon::{Paths, hold, log};
use crate::session::{Process, Record, clear, kill_all, processes};

/// How long what the daemon left is killed for, before the keeper gives up on what does not die, such as another
/// user's process: less than `stop` waits.
const SWEEP: Duration = Duration::from_secs(4);

/// Runs the daemon for `args` as a child, waits for its end, and ends what it left: its processes, unless the harness
/// leaves them and it ended by itself, and its scratch folders. Returns the daemon's exit status.
pub(crate) fn keep<H: Harness>(args: &Args) -> std::io::Result<i32> {
    // Told from its daemon by name, so that `pkill` of the harness's name ends the daemon and leaves its keeper to work.
    let _ = rustix::thread::set_name(c"harness-keeper");
    let paths = Paths::new(&args.dir);
    let _held = hold(&paths)?;
    set_child_subreaper(Some(getpid()))?;
    // Left by a session whose keeper was killed.
    clear::<H>(&args.dir);
    let daemon = spawn(args, "daemon", Stdio::inherit(), Stdio::inherit())?;
    let pid = Pid::from_child(&daemon);
    let status = loop {
        match wait(WaitOptions::empty()) {
            Ok(Some((ended, status))) if ended == pid => break status,
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    let code = status.exit_status().unwrap_or(1);
    let left = if H::LEAVES && code == 0 {
        Vec::new()
    } else {
        sweep()
    };
    // The session's directory may have been removed since, and another made in its place, with a daemon of its own.
    let record = Record::read(&paths).filter(|r| r.pid == daemon.id());
    if record.is_some() {
        clear::<H>(&args.dir);
    }
    if !left.is_empty() {
        // The record stays, so that `stop` tells of it.
        log(format_args!(
            "still running after {} s of killing it: {}",
            SWEEP.as_secs(),
            left.join(", ")
        ));
        return Ok(1);
    }
    if let Some(record) = record {
        record.leave(&paths);
    }
    Ok(code)
}

/// Kills every descendant of this process until it has no child, and so no descendant, left: those that do not die,
/// each as its name and pid.
fn sweep() -> Vec<String> {
    let until = Instant::now() + SWEEP;
    let mut pause = Duration::from_millis(1);
    loop {
        kill_all(descendants());
        loop {
            match wait(WaitOptions::NOHANG) {
                Ok(Some(_)) | Err(Errno::INTR) => {}
                Ok(None) => break,
                Err(_) => return Vec::new(),
            }
        }
        if Instant::now() >= until {
            let left = descendants().into_iter().map(|p| {
                let name = std::fs::read_to_string(format!("/proc/{}/comm", p.pid));
                format!("{} ({})", name.unwrap_or_default().trim_end(), p.pid)
            });
            let left: Vec<String> = left.collect();
            // `/proc` may hide a harness's own processes, which are closed to others (`hidepid`).
            return if left.is_empty() {
                vec!["a process that /proc hides".to_owned()]
            } else {
                left
            };
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Every process this one started, and all that those did.
fn descendants() -> Vec<Process> {
    let me = getpid().as_raw_nonzero().get();
    let mut children: HashMap<i32, Vec<Process>> = HashMap::new();
    for process in processes() {
        children.entry(process.parent).or_default().push(process);
    }
    let mut found = Vec::new();
    let mut parents = vec![me];
    while let Some(parent) = parents.pop() {
        for child in children.remove(&parent).into_iter().flatten() {
            parents.push(child.pid);
            found.push(child);
        }
    }
    found
}
