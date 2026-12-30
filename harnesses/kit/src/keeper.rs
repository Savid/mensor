//! The keeper: `serve`, which starts the daemon and outlives it to end what it started, whatever process group or
//! session that has moved to. How that is found is the system's: see `system`. It holds the socket's lock until all is
//! gone, which is what `stop` waits for.

use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::Harness;
use crate::cli::Args;
use crate::daemon::{Paths, hold, log};
use crate::session::{Record, clear, names, settle, still_or};
use crate::system;

/// How long a program has to end by itself once a daemon that failed or was killed has gone, as one that holds a
/// key down does.
const LAST_ACT: Duration = Duration::from_millis(500);

/// Runs the daemon for `args`, waits for its end, and ends what it left: its processes, unless the harness leaves them
/// and it ended by itself, and its scratch folders. Returns the daemon's exit status.
pub(crate) fn keep<H: Harness>(args: &Args) -> std::io::Result<i32> {
    let folder = File::open(&args.dir)?;
    let paths = Paths::new(&args.dir);
    let _held = hold(&paths)?;
    // Whoever asked for this session has gone: a `stop` may have come since, and found none.
    let client = std::io::stdout();
    let mut client = [PollFd::new(&client, PollFlags::HUP)];
    if poll(&mut client, Some(&Timespec::default())).is_ok_and(|n| n > 0) {
        return Err(std::io::Error::other("the client has gone"));
    }
    settle::<H>(&paths, &args.dir)?;
    let mut daemon = system::Daemon::start(args)?;
    let code = daemon.wait()?;
    let left = if H::LEAVES && code == 0 {
        daemon.leave().map(|()| Vec::new())
    } else {
        daemon.end(if code == 0 { Duration::ZERO } else { LAST_ACT })
    }?;
    if !left.is_empty() {
        log(format_args!("still running: {}", names(&left)));
    }
    // Where the session's directory is by now, unless it was removed.
    let id = |folder: std::fs::Metadata| (folder.dev(), folder.ino());
    let now = system::path_of(&folder).ok().filter(|dir| {
        let found = dir.metadata().map(id);
        found.is_ok_and(|found| folder.metadata().map(id).is_ok_and(|mine| found == mine))
    });
    let Some(dir) = now else {
        return Ok(code);
    };
    let paths = Paths::new(&dir);
    let Some(mut record) = Record::read(&paths)? else {
        return Ok(code);
    };
    clear::<H>(&dir);
    // With what the session before could not end.
    record.left = still_or(record.left, left);
    if record.left.is_empty() {
        record.leave(&paths);
        return Ok(code);
    }
    // The record stays, so that `stop` tells of it.
    record.write(&paths)?;
    Ok(1)
}
