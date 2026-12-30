//! A launchd job of one's own on macOS, and an end to everything it started.
//!
//! macOS has no `PR_SET_CHILD_SUBREAPER` and no cgroups: a process that
//! forks twice and calls `setsid` leaves its parent, group and session, and
//! nothing public says where it came from. launchd puts each job in a
//! *coalition* of its own, though, which every process the job starts
//! inherits and cannot leave without root. `Job` runs a program as a
//! temporary job of the user's, and ends it by killing whatever is in that
//! job's coalition.
//!
//! Which coalition a process is in is a private call (see `sys.rs`), so
//! this refuses rather than guesses: a job whose coalition cannot be made
//! out is not started, and an end that cannot be shown is an error.
//!
//! Not covered: work handed to another service, which is in that service's
//! coalition (`open`, `launchctl`, `at`, Docker); a process of another user,
//! such as root's through `sudo`, which is reported and not killed; and a
//! program that forks and exits faster than the processes can be listed,
//! which is reported if it is seen, and may be missed.
#![cfg(target_os = "macos")]

mod sys;

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long launchd may take over a request.
const LAUNCHD: Duration = Duration::from_secs(20);
/// How long an end may take before it is an error.
const END: Duration = Duration::from_secs(5);
/// How long killing one process group may take.
const GROUP: Duration = Duration::from_secs(1);

const SIGKILL: i32 = 9;
const SIGCONT: i32 = 19;

/// A program running as a launchd job of its own, ended with everything it
/// started by [`Job::end`] or when this is dropped.
///
/// Its folder holds its record: a lock held for as long as this lives, and
/// its coalition and the boot that counts in. [`clear`] ends the jobs whose
/// lock nobody holds.
#[derive(Debug)]
pub struct Job {
    folder: PathBuf,
    label: String,
    keeper: sys::Process,
    ended: bool,
    _lock: File,
}

impl Job {
    /// Starts a job under `jobs`, a folder made if need be and kept to its
    /// user. The job is labelled `prefix`, a dot and a random number.
    ///
    /// `prepare` is given the job's own empty folder before it starts, and
    /// returns its program, by its full path, and arguments. These, like
    /// all of a job's file, can be read by any process of the user: a
    /// secret goes through a pipe in the folder instead. The program must do
    /// nothing until it is told to, as the job is only checked once it runs.
    ///
    /// # Errors
    ///
    /// When launchd does not start it, or its coalition cannot be made out.
    /// Nothing is left running then.
    pub fn start(
        jobs: &Path,
        prefix: &str,
        prepare: impl FnOnce(&Path) -> io::Result<Vec<String>>,
    ) -> io::Result<Self> {
        let label = format!("{prefix}.{}", random()?);
        let folder = jobs.join(&label);
        let lock = {
            let _still = lock_jobs(jobs)?;
            DirBuilder::new().mode(0o700).create(&folder)?;
            let lock = private(&folder.join("lock"))?;
            lock.lock()?;
            lock
        };
        let started = Self::launch(&folder, &label, lock, prepare);
        if started.is_err() {
            // The job was told nothing yet, so it alone can be running.
            if remove(&label).is_ok() {
                let _ = discard(&folder);
            }
        }
        started
    }

    fn launch(
        folder: &Path,
        label: &str,
        lock: File,
        prepare: impl FnOnce(&Path) -> io::Result<Vec<String>>,
    ) -> io::Result<Self> {
        let program = prepare(folder)?;
        // launchd reads only a file whose name ends so.
        let file = folder.join("job.plist");
        private(&file)?.write_all(plist(label, &program).as_bytes())?;

        // The job belongs where the user's own programs run, when they are
        // logged in at the screen, and otherwise where their services do.
        let user = fs::metadata(folder)?.uid();
        let mut refused = String::new();
        let accepted = ["gui", "user"].into_iter().any(|domain| {
            let domain = format!("{domain}/{user}");
            match launchctl(&["bootstrap".as_ref(), domain.as_ref(), file.as_os_str()]) {
                Ok(answer) if answer.done => true,
                Ok(answer) => {
                    refused = answer.said;
                    false
                }
                Err(error) => {
                    refused = error.to_string();
                    false
                }
            }
        });
        if !accepted {
            return Err(io::Error::other(format!(
                "launchd refused the job: {}",
                refused.trim()
            )));
        }

        let keeper = keeper(label)?;
        let own = i32::try_from(std::process::id())
            .map_err(io::Error::other)
            .and_then(sys::look)?
            .ok_or_else(|| odd("this process is in no coalition"))?;
        if keeper.coalition == 0 || own.coalition == 0 || keeper.coalition == own.coalition {
            return Err(odd("the job has no coalition of its own"));
        }
        // Shows that the call that kills is there and answers. It takes no
        // signal 0, and going on is what the program does anyway.
        if !sys::signal(&keeper, SIGCONT)? {
            return Err(odd("the job's process cannot be signalled"));
        }
        // Written under another name first, so that it is whole or absent.
        let part = folder.join("record.part");
        let mut record = private(&part)?;
        writeln!(record, "{} {}", boot()?, keeper.coalition)?;
        record.sync_all()?;
        fs::rename(&part, folder.join("record"))?;
        Ok(Self {
            folder: folder.to_owned(),
            label: label.to_owned(),
            keeper,
            ended: false,
            _lock: lock,
        })
    }

    /// The job's own folder, which only its user can enter.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Whether the program launchd started is still running.
    pub fn is_running(&self) -> bool {
        matches!(sys::look(self.keeper.pid), Ok(Some(now)) if now == self.keeper)
    }

    /// Kills every process of this job in the process group `group`.
    ///
    /// # Errors
    ///
    /// When some are left after a second, or it cannot be told.
    pub fn kill_group(&self, group: i32) -> io::Result<()> {
        sweep(self.keeper.coalition, Some(group), GROUP)
    }

    /// Kills everything the job started and removes the job.
    ///
    /// # Errors
    ///
    /// When some of it is left after a few seconds, or it cannot be told.
    /// The job's record is kept then, for [`clear`] to try again.
    pub fn end(mut self) -> io::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.ended {
            return Ok(());
        }
        self.ended = true;
        sweep(self.keeper.coalition, None, END)?;
        remove(&self.label)?;
        discard(&self.folder)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Ends the jobs under `jobs`, labelled `prefix`, whose owner died without
/// ending them, and gives how many there were. A job whose owner lives, and
/// anything else in the folder, is left alone.
///
/// # Errors
///
/// The first failure, once every job was tried. What failed is kept, to be
/// tried again.
pub fn clear(jobs: &Path, prefix: &str) -> io::Result<usize> {
    let mut left = Vec::new();
    {
        let _still = lock_jobs(jobs)?;
        for entry in fs::read_dir(jobs)? {
            let entry = entry?;
            let name = entry.file_name();
            let label = name.to_str().filter(|name| is_label(name, prefix));
            if let Some(label) = label
                && entry.file_type()?.is_dir()
                && let Some(lock) = abandoned(&entry.path())?
            {
                left.push((entry.path(), label.to_owned(), lock));
            }
        }
    }
    let mut cleared = 0;
    let mut failed = None;
    for (folder, label, _lock) in left {
        match clear_one(&folder, &label) {
            Ok(()) => cleared += 1,
            Err(error) => {
                failed.get_or_insert(io::Error::new(error.kind(), format!("{label}: {error}")));
            }
        }
    }
    failed.map_or(Ok(cleared), Err)
}

/// Takes the lock of a job whose owner is gone, or gives `None` if its
/// owner, or another clear, holds it.
fn abandoned(folder: &Path) -> io::Result<Option<File>> {
    // Its owner may have died before it made the lock.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(folder.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn clear_one(folder: &Path, label: &str) -> io::Result<()> {
    match fs::read_to_string(folder.join("record")) {
        Ok(record) => {
            let (when, coalition) = record
                .trim()
                .split_once(' ')
                .and_then(|(when, id)| Some((when, id.parse::<u64>().ok()?)))
                .ok_or_else(|| odd("the job's record cannot be read"))?;
            // An id is not used twice in one boot, and means nothing in
            // another, where none of the job's processes can be left.
            if when == boot()? {
                sweep(coalition, None, END)?;
            }
        }
        // Its owner died before it told the job to do anything.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    remove(label)?;
    discard(folder)
}

/// Removes a job's folder, its lock with it.
fn discard(folder: &Path) -> io::Result<()> {
    let _still = lock_jobs(folder.parent().unwrap_or(folder))?;
    fs::remove_dir_all(folder)
}

/// Kills what is in `coalition`, or in its process group `group`, until two
/// looks in a row find nothing: a process that forked during the first may
/// have left a child the list did not have.
fn sweep(coalition: u64, group: Option<i32>, limit: Duration) -> io::Result<()> {
    let own = i32::try_from(std::process::id()).map_err(io::Error::other)?;
    if coalition == 0 || sys::look(own)?.is_none_or(|own| own.coalition == coalition) {
        return Err(odd("a coalition that is not a job's own is never killed"));
    }
    let deadline = Instant::now() + limit;
    let mut empty = 0;
    loop {
        let mut left = None;
        for pid in sys::pids()? {
            let Some(process) = sys::look(pid)? else {
                continue;
            };
            if process.coalition != coalition || group.is_some_and(|group| group != process.group) {
                continue;
            }
            left = Some(match sys::signal(&process, SIGKILL) {
                Ok(_) => format!("process {pid} is still there"),
                Err(error) => format!("process {pid} cannot be killed: {error}"),
            });
        }
        let Some(left) = left else {
            empty += 1;
            if empty == 2 {
                return Ok(());
            }
            continue;
        };
        empty = 0;
        if Instant::now() > deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, left));
        }
        sleep(Duration::from_millis(1));
    }
}

/// The process launchd runs as the job `label`. launchd names the same pid
/// before and after it is looked at, and starts a job once, so the pid was
/// the job's throughout.
fn keeper(label: &str) -> io::Result<sys::Process> {
    let deadline = Instant::now() + LAUNCHD;
    loop {
        if let Some(pid) = pid_of(label)?
            && let Some(process) = sys::look(pid)?
            && pid_of(label)? == Some(pid)
            // launchd's own helper becomes the program by an exec, which
            // changes its version.
            && sys::look(pid)? == Some(process)
        {
            return Ok(process);
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "launchd did not run the job",
            ));
        }
        sleep(Duration::from_millis(5));
    }
}

fn pid_of(label: &str) -> io::Result<Option<i32>> {
    let listed = launchctl(&["list".as_ref(), label.as_ref()])?;
    // `"PID" = 123;`, and no such line once it has ended.
    Ok(listed.said.lines().find_map(|line| {
        let value = line.trim().strip_prefix("\"PID\" = ")?;
        value.strip_suffix(';')?.parse().ok()
    }))
}

/// Removes the job `label` from launchd, if it is there.
fn remove(label: &str) -> io::Result<()> {
    let deadline = Instant::now() + LAUNCHD;
    loop {
        if !launchctl(&["list".as_ref(), label.as_ref()])?.done {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "launchd did not remove the job",
            ));
        }
        launchctl(&["remove".as_ref(), label.as_ref()])?;
    }
}

struct Answer {
    done: bool,
    said: String,
}

fn launchctl(arguments: &[&OsStr]) -> io::Result<Answer> {
    let mut child = Command::new("/bin/launchctl")
        .args(arguments)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + LAUNCHD;
    // What it says of one job fits its pipes, so it never waits on them.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "launchctl did not answer",
            ));
        }
        sleep(Duration::from_millis(2));
    };
    let mut said = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut said)?;
    }
    if let Some(mut err) = child.stderr.take() {
        err.read_to_string(&mut said)?;
    }
    Ok(Answer {
        done: status.success(),
        said,
    })
}

/// Names this boot, and no other.
fn boot() -> io::Result<String> {
    let asked = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .env_clear()
        .stdin(Stdio::null())
        .output()?;
    let boot = String::from_utf8_lossy(&asked.stdout).trim().to_owned();
    if !asked.status.success() || boot.len() != 36 {
        return Err(odd("macOS does not name its boot"));
    }
    Ok(boot)
}

/// Holds `jobs` still while a job's folder is made or removed, so that one
/// without its lock yet, or any more, is not taken for one left.
fn lock_jobs(jobs: &Path) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(jobs)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(jobs.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn random() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn is_label(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|random| random.len() == 32 && random.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn plist(label: &str, program: &[String]) -> String {
    let mut arguments = String::new();
    for argument in program {
        let _ = write!(arguments, "<string>{}</string>", escaped(argument));
    }
    // Without `Interactive`, launchd slows a job's work as a service's.
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\
         <key>Label</key><string>{}</string>\
         <key>ProgramArguments</key><array>{arguments}</array>\
         <key>RunAtLoad</key><true/>\
         <key>ProcessType</key><string>Interactive</string>\
         </dict></plist>\n",
        escaped(label)
    )
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn odd(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}
