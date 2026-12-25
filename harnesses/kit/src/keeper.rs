//! The keeper: `serve`, the daemon's parent, which outlives it to end what it started.
//!
//! It is the subreaper of all the daemon starts: a process whose parent dies becomes the keeper's child, whatever
//! process group or session it has moved to. So once the daemon is gone, however it went, the keeper kills every
//! process left and knows from `wait` when there is none. It holds the socket's lock until then, which is what `stop`
//! waits for. While the daemon runs, the keeper blocks in `wait` and reaps the orphans it is given.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::process::Stdio;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, getpid, set_child_subreaper, wait};

use crate::Harness;
use crate::cli::{Args, spawn};
use crate::daemon::{Paths, hold, log};
use crate::session::{KEEPER, Left, Process, Record, clear, kill_all, nonce, processes, settle};

/// How long what the daemon left is killed for, before the keeper gives up on what does not die, such as another
/// user's process: less than `stop` waits.
const SWEEP: Duration = Duration::from_secs(4);
/// How much of that a program has to end by itself once a daemon that failed or was killed has gone, if it asked to hear
/// of its parent's death (`PR_SET_PDEATHSIG`), as one that holds a key down does.
const LAST_ACT: Duration = Duration::from_millis(500);

/// Runs the daemon for `args` as a child, waits for its end, and ends what it left: its processes, unless the harness
/// leaves them and it ended by itself, and its scratch folders. Returns the daemon's exit status.
pub(crate) fn keep<H: Harness>(args: &Args) -> std::io::Result<i32> {
    // Told from its daemon by name, so that `pkill` of the harness's name ends the daemon and leaves its keeper to work.
    let _ = rustix::thread::set_name(&CString::new(KEEPER)?);
    let folder = File::open(&args.dir)?;
    let paths = Paths::new(&args.dir);
    let _held = hold(&paths)?;
    // Whoever asked for this session has gone: a `stop` may have come since, and found none.
    let client = std::io::stdout();
    let mut client = [PollFd::new(&client, PollFlags::empty())];
    if poll(&mut client, Some(&Timespec::default())).is_ok_and(|n| n > 0) {
        return Err(std::io::Error::other("the client has gone"));
    }
    set_child_subreaper(Some(getpid()))?;
    let mut left = settle::<H>(&paths, &args.dir).left;
    let daemon = spawn(
        args,
        "daemon",
        Stdio::inherit(),
        Stdio::inherit(),
        Some(&nonce()),
    )?;
    let pid = Pid::from_child(&daemon);
    let status = loop {
        match wait(WaitOptions::empty()) {
            Ok(Some((ended, status))) if ended == pid => break status,
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    let code = status.exit_status().unwrap_or(1);
    if !(H::LEAVES && code == 0) {
        left.extend(sweep(if code == 0 { Duration::ZERO } else { LAST_ACT }));
    }
    // Where the session's directory is by now. One that was removed has no record.
    let dir = std::fs::read_link(format!("/proc/self/fd/{}", folder.as_raw_fd()))?;
    let paths = Paths::new(&dir);
    let Some(mut record) = Record::read(&paths) else {
        return Ok(code);
    };
    clear::<H>(&dir);
    if left.is_empty() {
        record.leave(&paths);
        return Ok(code);
    }
    // The record stays, so that `stop` tells of it.
    record.left = left;
    record.write(&paths)?;
    Ok(1)
}

/// Kills every descendant of this process, once `last_act` has passed, until it has no child, and so no descendant, left: those that do not die. It
/// does not return while there is one that `/proc` does not show (`hidepid`).
/// Another session's keeper is given half the time to end by itself, once its daemon is killed: it has files to remove.
fn sweep(last_act: Duration) -> Vec<Left> {
    let began = Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        let keepers_too = began.elapsed() > SWEEP / 2;
        if began.elapsed() >= last_act {
            kill_all(
                descendants()
                    .into_iter()
                    .filter(|p| keepers_too || !p.keeps()),
            );
        }
        loop {
            match wait(WaitOptions::NOHANG) {
                Ok(Some(_)) | Err(Errno::INTR) => {}
                Ok(None) => break,
                Err(_) => return Vec::new(),
            }
        }
        if began.elapsed() >= SWEEP {
            let left = descendants().into_iter().filter_map(Process::left);
            let left: Vec<Left> = left.filter(Left::runs).collect();
            if !left.is_empty() {
                return left;
            }
            // Nothing could tell a later `stop` when these have gone, so the keeper stays, and holds the lock, until then.
            log(format_args!(
                "something the daemon started still runs, and /proc does not show it"
            ));
            let _ = wait(WaitOptions::empty());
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
