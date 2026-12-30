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
//! login, and is refused without one. What a logout does to it is not known.
//! The calls need macOS 14.2.
//!
//! launchd is asked through `launchctl`, whose text and exit codes are no
//! API. Were they to change, a job would not start, or its end would be an
//! error; neither would kill anything else.
//!
//! Not covered: work handed to another service, which is in that service's
//! coalition (`open`, `launchctl`, `at`, Docker); a process of another user,
//! such as root's through `sudo`, which is reported and not killed; and a
//! program that forks and exits faster than the processes can be listed,
//! which is reported if it is seen, and may be missed.
#![cfg(target_os = "macos")]

mod sys;

pub use sys::{Process, boot, look, set_environment};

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

/// The job's file in its folder. launchd reads only one whose name ends so.
const FILE: &str = "job.plist";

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
/// Its folder holds a lock, held for as long as this lives, and its record:
/// its coalition, its owner's, and the boot those count in. [`clear`] ends the
/// jobs whose lock nobody holds. The folder is there until this is dropped, so
/// whoever ends the owner's own job sees until then that it has a job to end.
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
            let _ = service(&folder, &label).and_then(|service| discard(&folder, &service));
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
        let file = folder.join(FILE);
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
        writeln!(
            record,
            "{} {} {} {} {}",
            boot()?,
            keeper.coalition,
            own.pid,
            own.version(),
            own.coalition
        )?;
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

    /// What marks everything the job starts: see [`processes`].
    pub fn coalition(&self) -> u64 {
        self.keeper.coalition
    }

    /// Whether the job's program, and the process that runs it, are there.
    pub fn is_running(&self) -> bool {
        matches!(sys::look(self.keeper.pid), Ok(Some(now)) if now.version() == self.keeper.version())
    }

    /// Kills every process of this job in the process group `group`.
    ///
    /// # Errors
    ///
    /// When some are left after a second or refuse the signal, or it cannot
    /// be told.
    pub fn kill_group(&self, group: i32) -> io::Result<()> {
        let sweep = Sweep::of(self.keeper.coalition, false)?;
        sweep.group(group, Instant::now() + GROUP)
    }

    /// Kills everything the job started and removes the job. Called again,
    /// it tries again, and tells what is left still.
    ///
    /// # Errors
    ///
    /// When some of it is left after a few seconds, or it cannot be told:
    /// the job's record is kept then, for [`clear`] to try again. Also when
    /// some of it refuses the signal, as root's does, but as that always
    /// will, the job is removed. [`left`] gives what is left.
    pub fn end(&self) -> io::Result<()> {
        let mut removed = self.removed.lock().unwrap_or_else(PoisonError::into_inner);
        let again = *removed.get_or_insert(false);
        let deadline = Instant::now() + ENDING;
        let jobs = self.folder.parent().unwrap_or(&self.folder);
        let swept = Sweep::of(self.keeper.coalition, false)?.all(jobs, deadline);
        if !again && is_over(&swept) {
            remove(&self.service, deadline)?;
            *removed = Some(true);
        }
        swept
    }

    /// Removes the job, and leaves what it started to run on.
    ///
    /// # Errors
    ///
    /// When launchd does not remove it within a few seconds.
    pub fn leave(&self) -> io::Result<()> {
        let mut removed = self.removed.lock().unwrap_or_else(PoisonError::into_inner);
        *removed = Some(false);
        // Nobody's to end from here on, whatever becomes of this process.
        fs::remove_file(self.folder.join("record"))?;
        remove(&self.service, Instant::now() + ENDING)?;
        *removed = Some(true);
        Ok(())
    }
}

/// Ends the job, if nobody has tried to, and removes its folder if it ended.
impl Drop for Job {
    fn drop(&mut self) {
        let removed = |job: &mut Self| {
            let removed = job.removed.get_mut();
            *removed.unwrap_or_else(PoisonError::into_inner)
        };
        if removed(self).is_none() {
            let _ = self.end();
        }
        if removed(self) == Some(true) {
            let _ = forget(&self.folder, Instant::now() + ENDING);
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
        match end(&folder, &label) {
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

/// Ends the one job under `jobs` that is labelled `label`, as [`clear`] does,
/// once its owner has gone, and gives whether there was one.
///
/// # Errors
///
/// As [`Job::end`], and when its owner is still there after a few seconds.
pub fn clear_job(jobs: &Path, label: &str) -> io::Result<bool> {
    let folder = jobs.join(label);
    if job_label(&folder).is_none() {
        return Err(odd("this is no job's label"));
    }
    let deadline = Instant::now() + ENDING;
    loop {
        match abandoned(&folder) {
            Ok(Some(_lock)) => return end(&folder, label).map(|()| true),
            Ok(None) if Instant::now() > deadline => {
                return Err(late("another process holds the job"));
            }
            Ok(None) => sleep(Duration::from_millis(5)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
    }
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

/// Kills what the job `label`, whose folder is `folder` and whose owner is
/// gone, started, removes the job, and then its folder.
fn end(folder: &Path, label: &str) -> io::Result<()> {
    let deadline = Instant::now() + ENDING;
    let service = service(folder, label)?;
    let swept = match Record::read(folder) {
        // An id is not used twice in one boot, and means nothing in
        // another, where none of the job's processes can be left.
        Ok(record)
            if record.boot == boot()?
                && is_its(folder, &service, &record, &processes(None)?, deadline)? =>
        {
            let jobs = folder.parent().unwrap_or(folder);
            Sweep::of(record.coalition, false)?.all(jobs, deadline)
        }
        Ok(_) => Ok(()),
        // Its owner died before it told the job to do anything, or left what
        // it started.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => return Err(error),
    };
    if is_over(&swept) {
        discard(folder, &service)?;
    }
    swept
}

/// Whether what `record` names is the job's, whose folder is `folder` and
/// which launchd calls `service`, among `all` processes. A record is a file,
/// which any program of the user can write, and what it names is killed.
///
/// launchd has to have the job, from this folder. While its first process
/// runs, launchd says which that is, and the kernel its coalition. Later
/// launchd says no more, but then nothing in the coalition can be older than
/// the owner, as Terminal and what it started would be. Whoever forges the
/// owner too could as well kill those processes itself.
///
/// If the coalition is empty, whose it was is no matter.
///
/// # Errors
///
/// When something runs there that is not shown to be the job's.
fn is_its(
    folder: &Path,
    service: &str,
    record: &Record,
    all: &[Process],
    deadline: Instant,
) -> io::Result<bool> {
    let mut there = all.iter().filter(|p| p.coalition == record.coalition);
    if there.clone().next().is_none() {
        return Ok(false);
    }
    let said = run(LAUNCHCTL, &["print".as_ref(), service.as_ref()], deadline)?.said;
    let file = said.lines().find_map(|line| line.strip_prefix("\tpath = "));
    let has_it = file.is_some_and(|file| {
        let file = Path::new(file).canonicalize();
        let own = folder.join(FILE).canonicalize();
        matches!((file, own), (Ok(file), Ok(own)) if file == own)
    });
    let first = pid_in(&said).map_or(Ok(None), look)?;
    let is_its = has_it
        && match first {
            Some(first) => first.coalition == record.coalition,
            // Each fork and exec takes the next version there is.
            None => there.all(|process| process.version() > record.owner.1),
        };
    if !is_its {
        return Err(odd(
            "a job's record names processes that are not shown to be the job's",
        ));
    }
    Ok(true)
}

/// Whether nothing is left that a later end could still kill.
fn is_over(swept: &io::Result<()>) -> bool {
    match swept {
        Ok(()) => true,
        Err(error) => unended(error).is_some_and(|unended| unended.is_over),
    }
}

/// Removes the job `service`, which runs nothing, and its folder.
fn discard(folder: &Path, service: &str) -> io::Result<()> {
    let deadline = Instant::now() + ENDING;
    remove(service, deadline)?;
    forget(folder, deadline)
}

/// Removes the folder of a job that has ended, and its lock with it.
fn forget(folder: &Path, deadline: Instant) -> io::Result<()> {
    let _still = lock_jobs(folder.parent().unwrap_or(folder), deadline)?;
    fs::remove_dir_all(folder)
}

/// What still runs in spite of an end that failed with `error`.
pub fn left(error: &io::Error) -> &[Process] {
    unended(error).map_or(&[], |unended| &unended.left)
}

fn unended(error: &io::Error) -> Option<&Unended> {
    error.get_ref()?.downcast_ref()
}

/// Why an end failed.
#[derive(Debug)]
struct Unended {
    left: Vec<Process>,
    /// Whether all of that refuses the signal, and nothing else is left.
    is_over: bool,
    why: String,
}

impl std::fmt::Display for Unended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Unended {}

/// What a job's folder says of it.
struct Record {
    /// The boot in which the rest counts.
    boot: String,
    coalition: u64,
    /// Its owner's pid, and that pid's version.
    owner: (i32, u32),
    /// The coalition its owner was in: another job's, if that started it.
    inside: u64,
}

impl Record {
    fn read(folder: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(folder.join("record"))?;
        let mut words = text.split_whitespace();
        let mut parsed = || {
            Some(Self {
                boot: words.next()?.to_owned(),
                coalition: words.next()?.parse().ok()?,
                owner: (words.next()?.parse().ok()?, words.next()?.parse().ok()?),
                inside: words.next()?.parse().ok()?,
            })
        };
        parsed().ok_or_else(|| odd("the job's record cannot be read"))
    }
}

/// A job whose owner was killed, kept by its own program instead, for as long
/// as this lives.
#[derive(Debug)]
pub struct Orphan {
    folder: PathBuf,
    _lock: File,
}

impl Orphan {
    /// Takes over the job this process is the program of, whose folder is
    /// `folder`, once its owner has gone. [`clear`] leaves it alone then.
    ///
    /// # Errors
    ///
    /// When the folder is gone, or a [`clear`] is ending the job already.
    pub fn adopt(folder: &Path) -> io::Result<Self> {
        let lock = OpenOptions::new().write(true).open(folder.join("lock"))?;
        lock.try_lock()?;
        Ok(Self {
            folder: folder.to_owned(),
            _lock: lock,
        })
    }

    /// Kills everything the job started but this process. The job itself
    /// stays for [`clear`] to remove.
    ///
    /// # Errors
    ///
    /// When some of it is left after a few seconds or refuses the signal, or
    /// this process is not of the job.
    pub fn end_others(&self) -> io::Result<()> {
        let coalition = Record::read(&self.folder)?.coalition;
        let jobs = self.folder.parent().unwrap_or(&self.folder);
        Sweep::of(coalition, true)?.all(jobs, Instant::now() + ENDING)
    }

    /// Leaves what the job started to run on, also when [`clear`] removes it.
    ///
    /// # Errors
    ///
    /// When its record cannot be removed.
    pub fn leave(&self) -> io::Result<()> {
        fs::remove_file(self.folder.join("record"))
    }
}

/// The processes in `coalition`, or all there are, but the kernel's own.
///
/// # Errors
///
/// When macOS does not say, or answers oddly.
pub fn processes(coalition: Option<u64>) -> io::Result<Vec<Process>> {
    let mut found = Vec::new();
    for pid in sys::pids()? {
        found.extend(look(pid)?.filter(|p| coalition.is_none_or(|id| p.coalition == id)));
    }
    Ok(found)
}

/// Where a user's jobs keep their folders. Only a job in the same place as
/// the one that is ended is known to be of something that one started.
///
/// # Errors
///
/// When macOS names no folder for this user.
pub fn jobs() -> io::Result<PathBuf> {
    Ok(sys::user_folder()?.join("mensor"))
}

/// An end of what is in a coalition.
struct Sweep {
    coalition: u64,
    /// This process.
    me: Process,
}

impl Sweep {
    /// `inside` says that this process is in the coalition itself, which is
    /// then its job's, and is spared.
    fn of(coalition: u64, inside: bool) -> io::Result<Self> {
        let me = i32::try_from(std::process::id()).map_err(io::Error::other)?;
        match look(me)? {
            Some(me) if coalition != 0 && (me.coalition == coalition) == inside => {
                Ok(Self { coalition, me })
            }
            _ => Err(odd("a coalition that is not a job's own is never killed")),
        }
    }

    /// Kills what is in the process group `group`.
    fn group(&self, group: i32, deadline: Instant) -> io::Result<()> {
        until_none(deadline, || {
            let mut found = processes(Some(self.coalition))?;
            found.retain(|process| process.group == group);
            Ok(Seen {
                found,
                ..Seen::default()
            })
        })
    }

    /// Kills everything, and what is in the jobs under `jobs` that it
    /// started, and those started. Their owners, and what those run to clean
    /// up, are given half the time to end by themselves.
    ///
    /// Its own coalition comes first, for which it needs nothing but the
    /// kernel: what fails in finding the other jobs is told once all that was
    /// found is gone.
    fn all(&self, jobs: &Path, deadline: Instant) -> io::Result<()> {
        let now = Instant::now();
        let spared = now + deadline.saturating_duration_since(now) / 2;
        let mut nested: Vec<Nested> = Vec::new();
        let swept = until_none(deadline, || {
            let all = processes(None)?;
            let mut failed = None;
            // One found by the last look, which killed what it could.
            for job in nested.iter_mut().filter(|job| job.is_its.is_none()) {
                match is_its(&job.folder, &job.service, &job.record, &all, deadline) {
                    Ok(is_its) => job.is_its = Some(is_its),
                    Err(error) => failed = Some(error),
                }
            }
            if let Err(error) = self.grow(&mut nested, jobs) {
                failed = Some(error);
            }
            let unsure = nested.iter().any(|job| job.is_its.is_none());
            let is_spared = |process: &Process| {
                let mut owners = nested.iter().map(|job| job.record.owner);
                owners.any(|(pid, version)| {
                    (process.pid, process.version()) == (pid, version) || process.parent == pid
                })
            };
            let ended = |id| {
                let its = |job: &Nested| job.is_its == Some(true) && job.record.coalition == id;
                id == self.coalition || nested.iter().any(its)
            };
            let mut found = all;
            found.retain(|p| p.pid != self.me.pid && ended(p.coalition));
            let before = found.len();
            if Instant::now() < spared {
                found.retain(|process| !is_spared(process));
            }
            Ok(Seen {
                waits: unsure || found.len() < before,
                found,
                failed,
            })
        });
        // Those whose owner was killed are nobody's now, and empty.
        if is_over(&swept) {
            for Nested { folder, label, .. } in &nested {
                if let Ok(Some(_lock)) = abandoned(folder) {
                    let _ = end(folder, label);
                }
            }
        }
        swept
    }

    /// Adds to `nested` the jobs under `jobs` that were started from here, or
    /// from one of those. They stay in it when their folders go.
    fn grow(&self, nested: &mut Vec<Nested>, jobs: &Path) -> io::Result<()> {
        let boot = boot()?;
        for entry in fs::read_dir(jobs)? {
            let folder = entry?.path();
            let Some(label) = job_label(&folder) else {
                continue;
            };
            if nested.iter().any(|job| job.folder == folder) {
                continue;
            }
            let record = match Record::read(&folder) {
                Ok(record) => record,
                // A job's record is whole and its user's from the start, so
                // these have none yet or any more, or are no jobs.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::NotADirectory
                            | io::ErrorKind::PermissionDenied
                            | io::ErrorKind::InvalidData
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let from =
                |job: &Nested| job.is_its == Some(true) && job.record.coalition == record.inside;
            if record.boot == boot
                && (record.inside == self.coalition || nested.iter().any(from))
                // This process is in no job that one it ends has started.
                && ![0, self.coalition, self.me.coalition].contains(&record.coalition)
            {
                let (service, label) = (service(&folder, label)?, label.to_owned());
                nested.push(Nested {
                    folder,
                    label,
                    service,
                    record,
                    is_its: None,
                });
            }
        }
        Ok(())
    }
}

/// A job that was started from the one that is ended.
struct Nested {
    folder: PathBuf,
    label: String,
    service: String,
    record: Record,
    /// What [`is_its`] says of its record, once it was asked.
    is_its: Option<bool>,
}

/// What one look for what is to end gives.
#[derive(Default)]
struct Seen {
    found: Vec<Process>,
    /// Whether something else is to end by itself, or to be looked at.
    waits: bool,
    /// Why there may be more.
    failed: Option<io::Error>,
}

/// Kills what `find` finds, and looks again when that failed or is to wait,
/// until two looks in a row find nothing: a process that forked during the
/// first may have left a child the list did not have. What may not be killed
/// is told once nothing else is left.
fn until_none(deadline: Instant, mut find: impl FnMut() -> io::Result<Seen>) -> io::Result<()> {
    let mut empty = 0;
    loop {
        let seen = find().unwrap_or_else(|error| Seen {
            failed: Some(error),
            ..Seen::default()
        });
        let (mut left, mut refused, mut why) = (Vec::new(), Vec::new(), None);
        for process in seen.found {
            match process.kill() {
                Ok(_) => left.push(process),
                Err(error) => {
                    if error.kind() == io::ErrorKind::PermissionDenied {
                        refused.push(process);
                    } else {
                        left.push(process);
                    }
                    why = Some(format!("process {} cannot be killed: {error}", process.pid));
                }
            }
        }
        if left.is_empty() && !seen.waits && seen.failed.is_none() {
            empty += 1;
            if empty < 2 {
                continue;
            }
            let Some(why) = why else {
                return Ok(());
            };
            let kind = io::ErrorKind::PermissionDenied;
            return Err(io::Error::new(
                kind,
                Unended {
                    left: refused,
                    is_over: true,
                    why,
                },
            ));
        }
        empty = 0;
        if Instant::now() > deadline {
            let kind = (seen.failed.as_ref()).map_or(io::ErrorKind::TimedOut, io::Error::kind);
            let why = (seen.failed.map(|error| error.to_string()))
                .or(why)
                .or_else(|| Some(format!("process {} is still there", left.first()?.pid)))
                .unwrap_or_else(|| "a job's owner is still there".to_owned());
            left.extend(refused);
            return Err(io::Error::new(
                kind,
                Unended {
                    left,
                    is_over: false,
                    why,
                },
            ));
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
    Ok(pid_in(&told.said))
}

/// The pid in what launchd says of a job.
fn pid_in(said: &str) -> Option<i32> {
    // One tab in, and no such line once it has ended.
    let pid = |line: &str| line.strip_prefix("\tpid = ")?.parse().ok();
    said.lines().find_map(pid)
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

/// The label of the job whose folder is `folder`, if a job of this crate's
/// can have that.
fn job_label(folder: &Path) -> Option<&str> {
    let label = folder.file_name()?.to_str()?;
    let (_, random) = label.rsplit_once('.')?;
    (random.len() == 32 && random.bytes().all(|b| b.is_ascii_hexdigit())).then_some(label)
}

fn is_label(name: &str, prefix: &str) -> bool {
    let named = name.rsplit_once('.').is_some_and(|(its, _)| its == prefix);
    named && job_label(Path::new(name)).is_some()
}

fn plist(label: &str, program: &[String]) -> String {
    let mut arguments = String::new();
    for argument in program {
        let _ = write!(arguments, "<string>{}</string>", escaped(argument));
    }
    // Without `Interactive`, launchd slows a job's work as a service's. The
    // job's process group is not launchd's to end: its owner ends more.
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\
         <key>Label</key><string>{}</string>\
         <key>ProgramArguments</key><array>{arguments}</array>\
         <key>RunAtLoad</key><true/>\
         <key>AbandonProcessGroup</key><true/>\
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
