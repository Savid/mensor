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
//! The user has to be logged in at the Mac's screen: the job belongs to that
//! login, and is refused without one. The calls need macOS 14.2.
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
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// A Perl program that kills everything in its own coalition but itself, for
/// a job's program to end with, by `exec /usr/bin/perl -e`, once it sees that
/// its owner is gone. It ends what the owner, killed, could not.
pub const END: &str = include_str!("end.pl");

/// How long launchd may take to start a job.
const STARTING: Duration = Duration::from_secs(20);
/// How long an end may take, launchd's part included, before it is an error:
/// less than a program that stops waits for what it still runs.
const ENDING: Duration = Duration::from_secs(4);
/// How long killing one process group may take.
const GROUP: Duration = Duration::from_secs(1);

/// A program running as a launchd job of its own, ended with everything it
/// started by [`Job::end`] or when this is dropped.
///
/// macOS gives a launchd job none of the privacy access of the app that asked
/// for it, and finds the job's own by its first process. For one of Apple's
/// programs, such as bash, it refuses without asking, and a grant would be
/// every job's that runs bash. So the first process is this very program,
/// which runs the job's as its child: macOS asks in this program's name, once.
///
/// Its folder holds its record: a lock held for as long as this lives, and
/// its coalition and the boot that counts in. [`clear`] ends the jobs whose
/// lock nobody holds.
#[derive(Debug)]
pub struct Job {
    folder: PathBuf,
    service: String,
    keeper: sys::Process,
    /// Whether launchd has it no more, once an end was tried.
    removed: Mutex<Option<bool>>,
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
    /// It leads a process group of its own.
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
            let _still = lock_jobs(jobs, Instant::now() + STARTING)?;
            DirBuilder::new().mode(0o700).create(&folder)?;
            let lock = private(&folder.join("lock"))?;
            lock.try_lock()?;
            lock
        };
        let started = Self::launch(&folder, &label, lock, prepare);
        if started.is_err() {
            // The job was told nothing yet, so it alone can be running.
            let _ = service(&folder, &label).and_then(|service| end(&folder, &service, None));
        }
        started
    }

    fn launch(
        folder: &Path,
        label: &str,
        lock: File,
        prepare: impl FnOnce(&Path) -> io::Result<Vec<String>>,
    ) -> io::Result<Self> {
        let own = std::env::current_exe()?.canonicalize()?;
        let own = own
            .to_str()
            .ok_or_else(|| odd("this program's path is not UTF-8"))?;
        let mut program = vec![own.into(), sys::FIRST.to_string_lossy().into()];
        program.extend(prepare(folder)?);
        // launchd reads only a file whose name ends so.
        let file = folder.join("job.plist");
        private(&file)?.write_all(plist(label, &program).as_bytes())?;

        let service = service(folder, label)?;
        let (domain, _) = service.rsplit_once('/').unwrap_or_default();
        let deadline = Instant::now() + STARTING;
        let asked = ["bootstrap".as_ref(), domain.as_ref(), file.as_os_str()];
        let answer = run(LAUNCHCTL, &asked, deadline)?;
        if answer.code != Some(0) {
            return Err(io::Error::other(format!(
                "launchd refused the job, which needs its user logged in at the Mac's screen: {}",
                answer.said.trim()
            )));
        }

        let keeper = keeper(&service, deadline)?;
        let own = i32::try_from(std::process::id())
            .map_err(io::Error::other)
            .and_then(sys::look)?
            .ok_or_else(|| odd("this process is in no coalition"))?;
        if keeper.coalition == 0 || own.coalition == 0 || keeper.coalition == own.coalition {
            return Err(odd("the job has no coalition of its own"));
        }
        // Shows that the call that kills is there and answers. It takes no
        // signal 0, and going on is what the program does anyway.
        if !sys::signal(&keeper, libc::SIGCONT)? {
            return Err(odd("the job's process cannot be signalled"));
        }
        // Written under another name first, so that it is whole or absent.
        let part = folder.join("record.part");
        let mut record = private(&part)?;
        writeln!(record, "{} {}", boot(deadline)?, keeper.coalition)?;
        record.sync_all()?;
        fs::rename(&part, folder.join("record"))?;
        Ok(Self {
            folder: folder.to_owned(),
            service,
            keeper,
            removed: Mutex::new(None),
            _lock: lock,
        })
    }

    /// The job's own folder, which only its user can enter.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Whether the job's program, and the process that runs it, are there.
    pub fn is_running(&self) -> bool {
        matches!(sys::look(self.keeper.pid), Ok(Some(now)) if now == self.keeper)
    }

    /// Kills every process of this job in the process group `group`.
    ///
    /// # Errors
    ///
    /// When some are left after a second or refuse the signal, or it cannot
    /// be told.
    pub fn kill_group(&self, group: i32) -> io::Result<()> {
        sweep(self.keeper.coalition, Some(group), Instant::now() + GROUP)
    }

    /// Kills everything the job started and removes the job. Called again,
    /// it tries again, and tells what is left still.
    ///
    /// # Errors
    ///
    /// When some of it is left after a few seconds, or it cannot be told:
    /// the job's record is kept then, for [`clear`] to try again. Also when
    /// some of it refuses the signal, as root's does, but as that always
    /// will, the job is removed.
    pub fn end(&self) -> io::Result<()> {
        let mut removed = self.removed.lock().unwrap_or_else(PoisonError::into_inner);
        let coalition = self.keeper.coalition;
        if *removed == Some(true) {
            return sweep(coalition, None, Instant::now() + ENDING);
        }
        let ended = end(&self.folder, &self.service, Some(coalition));
        *removed = Some(!self.folder.exists());
        ended
    }
}

/// Ends the job, if nobody has tried to.
impl Drop for Job {
    fn drop(&mut self) {
        let removed = self.removed.get_mut();
        if removed.unwrap_or_else(PoisonError::into_inner).is_none() {
            let _ = self.end();
        }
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
    let mut failed = None;
    {
        let _still = lock_jobs(jobs, Instant::now() + ENDING)?;
        for entry in fs::read_dir(jobs)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(label) = name.to_str().filter(|name| is_label(name, prefix)) else {
                continue;
            };
            match abandoned(&entry.path()) {
                Ok(None) => {}
                Ok(Some(lock)) => left.push((entry.path(), label.to_owned(), lock)),
                Err(error) => {
                    failed.get_or_insert((label.to_owned(), error));
                }
            }
        }
    }
    let mut cleared = 0;
    for (folder, label, _lock) in left {
        match clear_one(&folder, &label) {
            Ok(()) => cleared += 1,
            Err(error) => {
                failed.get_or_insert((label, error));
            }
        }
    }
    failed.map_or(Ok(cleared), |(label, error)| {
        Err(io::Error::new(error.kind(), format!("{label}: {error}")))
    })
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
    let service = service(folder, label)?;
    let coalition = match fs::read_to_string(folder.join("record")) {
        Ok(record) => {
            let (when, coalition) = record
                .trim()
                .split_once(' ')
                .and_then(|(when, id)| Some((when, id.parse::<u64>().ok()?)))
                .ok_or_else(|| odd("the job's record cannot be read"))?;
            // An id is not used twice in one boot, and means nothing in
            // another, where none of the job's processes can be left.
            (when == boot(Instant::now() + ENDING)?).then_some(coalition)
        }
        // Its owner died before it told the job to do anything.
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    end(folder, &service, coalition)
}

/// Kills what is in `coalition`, removes the job, and then its folder.
fn end(folder: &Path, service: &str, coalition: Option<u64>) -> io::Result<()> {
    let deadline = Instant::now() + ENDING;
    let swept = coalition.map_or(Ok(()), |coalition| sweep(coalition, None, deadline));
    if let Err(error) = &swept
        && error.kind() != io::ErrorKind::PermissionDenied
    {
        return swept;
    }
    remove(service, deadline)?;
    // Its lock goes with it.
    let _still = lock_jobs(folder.parent().unwrap_or(folder), deadline)?;
    fs::remove_dir_all(folder)?;
    swept
}

/// Kills what is in `coalition`, or in its process group `group`, until two
/// looks in a row find nothing: a process that forked during the first may
/// have left a child the list did not have. What may not be killed is told
/// once nothing else is left.
fn sweep(coalition: u64, group: Option<i32>, deadline: Instant) -> io::Result<()> {
    let own = i32::try_from(std::process::id()).map_err(io::Error::other)?;
    if coalition == 0 || sys::look(own)?.is_none_or(|own| own.coalition == coalition) {
        return Err(odd("a coalition that is not a job's own is never killed"));
    }
    let mut empty = 0;
    loop {
        let (mut left, mut refused) = (None, None);
        for pid in sys::pids()? {
            let Some(process) = sys::look(pid)? else {
                continue;
            };
            if process.coalition != coalition || group.is_some_and(|group| group != process.group) {
                continue;
            }
            match sys::signal(&process, libc::SIGKILL) {
                Ok(_) => left = Some(format!("process {pid} is still there")),
                Err(error) => {
                    let kind = error.kind();
                    let error = format!("process {pid} cannot be killed: {error}");
                    if kind == io::ErrorKind::PermissionDenied {
                        refused = Some(io::Error::new(kind, error));
                    } else {
                        left = Some(error);
                    }
                }
            }
        }
        let Some(left) = left else {
            empty += 1;
            if empty == 2 {
                return refused.map_or(Ok(()), Err);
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

const LAUNCHCTL: &str = "/bin/launchctl";

/// What launchd calls the job `label` whose folder is `folder`: a job of its
/// user's login at the screen.
fn service(folder: &Path, label: &str) -> io::Result<String> {
    Ok(format!("gui/{}/{label}", fs::metadata(folder)?.uid()))
}

/// The process launchd runs as the job `service`. launchd names the same pid
/// before and after it is looked at, and starts a job once, so the pid was
/// the job's throughout.
fn keeper(service: &str, deadline: Instant) -> io::Result<sys::Process> {
    loop {
        if let Some(pid) = pid_of(service, deadline)?
            && let Some(process) = sys::look(pid)?
            && pid_of(service, deadline)? == Some(pid)
            // launchd's own helper becomes the program by an exec, which
            // changes its version.
            && sys::look(pid)? == Some(process)
        {
            return Ok(process);
        }
        if Instant::now() > deadline {
            return Err(late("launchd did not run the job"));
        }
        sleep(Duration::from_millis(5));
    }
}

fn pid_of(service: &str, deadline: Instant) -> io::Result<Option<i32>> {
    let told = run(LAUNCHCTL, &["print".as_ref(), service.as_ref()], deadline)?;
    // One tab in, and no such line once it has ended.
    let pid = |line: &str| line.strip_prefix("\tpid = ")?.parse().ok();
    Ok(told.said.lines().find_map(pid))
}

/// Removes the job `service` from launchd, if it is there.
fn remove(service: &str, deadline: Instant) -> io::Result<()> {
    loop {
        let answer = run(LAUNCHCTL, &["bootout".as_ref(), service.as_ref()], deadline)?;
        // `launchctl error` names them: no such process, domain or service.
        if matches!(answer.code, Some(3 | 112 | 113)) {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(late("launchd did not remove the job"));
        }
        sleep(Duration::from_millis(5));
    }
}

struct Answer {
    code: Option<i32>,
    said: String,
}

/// Runs one of macOS's own programs, killed if it is not done by `deadline`.
fn run(program: &str, arguments: &[&OsStr], deadline: Instant) -> io::Result<Answer> {
    let mut child = Command::new(program)
        .args(arguments)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // What it says fits its pipes, so it never waits on them.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(late(&format!("{program} did not answer")));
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
        code: status.code(),
        said,
    })
}

/// Names this boot, and no other.
fn boot(deadline: Instant) -> io::Result<String> {
    let asked = ["-n".as_ref(), "kern.bootsessionuuid".as_ref()];
    let boot = run("/usr/sbin/sysctl", &asked, deadline)?.said;
    let boot = boot.trim();
    if boot.len() != 36 {
        return Err(odd("macOS does not name its boot"));
    }
    Ok(boot.to_owned())
}

/// Holds `jobs` still while a job's folder is made or removed, so that one
/// without its lock yet, or any more, is not taken for one left.
fn lock_jobs(jobs: &Path, deadline: Instant) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(jobs)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(jobs.join("lock"))?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) if Instant::now() > deadline => {
                return Err(late("another process holds the jobs' folder"));
            }
            Err(TryLockError::WouldBlock) => sleep(Duration::from_millis(5)),
        }
    }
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

fn late(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, what)
}
