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
//!
//! # What an end keeps to
//!
//! - A job's files may be any program's of the user. They are opened by
//!   `open` alone, which never waits and takes plain files only. What is no
//!   record is no job, and no reason to stop looking.
//! - A record of this boot is believed, also once launchd has forgotten the
//!   job: only its user can write there, whose programs could as well kill
//!   what a changed one names. One of another boot names nobody and goes.
//!   What is the job's is killed at every look, whatever else fails.
//! - "Nothing is left" is said by `until_none` alone, after two looks in a row
//!   that failed at nothing and found nothing in the job, nor in any that was
//!   started from it. That a coalition is empty settles nothing before then.
//! - Only then do the job's folder and its place in launchd go, so what could
//!   not be ended is found, and told, by the next end too.
#![cfg(target_os = "macos")]

mod sys;

pub use sys::{Process, boot, look, set_environment};

use std::collections::HashSet;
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
/// How often one look lists the processes, at most.
const LISTS: usize = 8;
/// How long one look reads records, at most, before it kills what it found.
const READING: Duration = Duration::from_millis(500);
/// The most of a record that is read, in bytes: a real one is shorter.
const RECORD_MAX: u64 = 512;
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
    record: Record,
    keeper: Process,
    /// Whether nothing of it is left, once an end was tried.
    ended: Mutex<Option<bool>>,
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
            let _ = discard(&folder);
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

        let service = service(folder)?;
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
        let record = Record {
            boot: boot()?,
            coalition: keeper.coalition,
            owner: (own.pid, own.version()),
            inside: own.coalition,
        };
        // Written under another name first, so that it is whole or absent.
        let part = folder.join("record.part");
        let mut file = private(&part)?;
        writeln!(file, "{record}")?;
        file.sync_all()?;
        fs::rename(&part, folder.join("record"))?;
        Ok(Self {
            folder: folder.to_owned(),
            record,
            keeper,
            ended: Mutex::new(None),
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
        until_none(Instant::now() + GROUP, || {
            let mut found = processes(Some(self.coalition()))?;
            found.retain(|process| process.group == group);
            Ok(Seen {
                found,
                ..Seen::default()
            })
        })
    }

    /// Kills everything the job started and removes the job. Called again,
    /// it tries again, and tells what is left still.
    ///
    /// # Errors
    ///
    /// When some of it is left after a few seconds or refuses the signal, as
    /// root's does, or it cannot be told: the job is kept then, for [`clear`]
    /// to try again. [`left`] gives what is left.
    pub fn end(&self) -> io::Result<()> {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        if *ended.get_or_insert(false) {
            return Ok(());
        }
        let deadline = Instant::now() + ENDING;
        sweep(
            Known::new(&self.folder, self.record.clone()),
            false,
            deadline,
        )?;
        remove(&self.folder, deadline)?;
        *ended = Some(true);
        Ok(())
    }

    /// Removes the job, and leaves what it started to run on.
    ///
    /// # Errors
    ///
    /// When launchd does not remove it within a few seconds.
    pub fn leave(&self) -> io::Result<()> {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        *ended = Some(false);
        // Nobody's to end from here on, whatever becomes of this process.
        fs::remove_file(self.folder.join("record"))?;
        remove(&self.folder, Instant::now() + ENDING)?;
        *ended = Some(true);
        Ok(())
    }
}

/// Ends the job, if nobody has tried to, and removes its folder if it ended.
impl Drop for Job {
    fn drop(&mut self) {
        let ended = |job: &mut Self| {
            let ended = job.ended.get_mut();
            *ended.unwrap_or_else(PoisonError::into_inner)
        };
        if ended(self).is_none() {
            let _ = self.end();
        }
        if ended(self) == Some(true) {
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
                Ok(Some(lock)) => left.push((label.to_owned(), lock)),
                Err(error) => {
                    failed.get_or_insert((label.to_owned(), error));
                }
            }
        }
    }
    let mut cleared = 0;
    for (label, _lock) in left {
        match end(&jobs.join(&label)) {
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
            Ok(Some(_lock)) => return end(&folder).map(|()| true),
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
    let lock = open_lock(folder)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Kills what the job whose folder is `folder` and whose owner is gone
/// started, and then removes the job and its folder.
fn end(folder: &Path) -> io::Result<()> {
    match Record::read(folder) {
        Ok(Some(record)) => sweep(Known::new(folder, record), false, Instant::now() + ENDING)?,
        Ok(None) => {}
        // Its owner died before it told the job to do anything, or left what
        // it started.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    discard(folder)
}

/// Removes the job whose folder is `folder`, which runs nothing, and that.
fn discard(folder: &Path) -> io::Result<()> {
    let deadline = Instant::now() + ENDING;
    remove(folder, deadline)?;
    forget(folder, deadline)
}

/// Removes the folder of a job that has ended, and its lock with it.
fn forget(folder: &Path, deadline: Instant) -> io::Result<()> {
    let _still = lock_jobs(folder.parent().unwrap_or(folder), deadline)?;
    fs::remove_dir_all(folder)
}

/// What still runs in spite of an end that failed with `error`.
pub fn left(error: &io::Error) -> &[Process] {
    let unended = error.get_ref().and_then(|e| e.downcast_ref::<Unended>());
    unended.map_or(&[], |unended| &unended.left)
}

/// Why an end failed.
#[derive(Debug)]
struct Unended {
    left: Vec<Process>,
    why: String,
}

impl std::fmt::Display for Unended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Unended {}

/// What a job's folder says of it.
#[derive(Clone, Debug)]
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
    /// The record in `folder`, or `None` if it is of another boot, whatever
    /// else it says: an id is not used twice in one boot, and means nothing
    /// in another, where none of the job's processes can be left.
    fn read(folder: &Path) -> io::Result<Option<Self>> {
        let mut text = String::new();
        let file = open(&folder.join("record"), OpenOptions::new().read(true))?;
        file.take(RECORD_MAX).read_to_string(&mut text)?;
        let is_boot = |word: &str| {
            word.len() == 36 && (word.bytes()).all(|b| b.is_ascii_hexdigit() || b == b'-')
        };
        let of = text.split_whitespace().next();
        if let Some(of) = of.filter(|word| is_boot(word))
            && of != boot()?
        {
            return Ok(None);
        }
        let mut words = text.split_whitespace();
        let mut parsed = || {
            Some(Self {
                boot: words.next()?.to_owned(),
                coalition: words.next()?.parse().ok()?,
                owner: (words.next()?.parse().ok()?, words.next()?.parse().ok()?),
                inside: words.next()?.parse().ok()?,
            })
        };
        let record = parsed().ok_or_else(|| odd("the job's record cannot be read"))?;
        Ok(Some(record))
    }
}

impl std::fmt::Display for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (pid, version) = self.owner;
        let (boot, coalition, inside) = (&self.boot, self.coalition, self.inside);
        write!(f, "{boot} {coalition} {pid} {version} {inside}")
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
        let lock = open(&folder.join("lock"), OpenOptions::new().write(true))?;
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
        let record = Record::read(&self.folder)?;
        let record = record.ok_or_else(|| odd("the job's record is of another boot"))?;
        let its = Known::new(&self.folder, record);
        sweep(its, true, Instant::now() + ENDING)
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
    let (mut listed, mut found) = (HashSet::new(), Vec::new());
    // One that forks and exits may be gone by the time it is looked at. Its
    // child is then in the next list, which is short.
    for _ in 0..LISTS {
        let before = listed.len();
        for pid in sys::pids()? {
            if listed.insert(pid) {
                found.extend(look(pid)?.filter(|p| coalition.is_none_or(|id| p.coalition == id)));
            }
        }
        if listed.len() == before {
            break;
        }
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

/// A job to end: the one that is asked for, or one started from it.
struct Known {
    folder: PathBuf,
    record: Record,
    /// How many jobs it is inside of, up to the one that is asked for.
    depth: u32,
}

impl Known {
    fn new(folder: &Path, record: Record) -> Self {
        Self {
            folder: folder.to_owned(),
            record,
            depth: 0,
        }
    }
}

/// Kills everything in the job `first`, and in the jobs beside it that were
/// started from there, or from one of those. `inside` says that this process
/// is in `first` itself, and is spared.
///
/// The owners of the others, and what those run to clean up, are given half
/// the time to end by themselves, and half of that for each job further in:
/// so each is done waiting for its own before it is waited for no more.
fn sweep(first: Known, inside: bool, deadline: Instant) -> io::Result<()> {
    let me = i32::try_from(std::process::id()).map_err(io::Error::other)?;
    let me = look(me)?.ok_or_else(|| odd("this process is in no coalition"))?;
    let id = first.record.coalition;
    if id == 0 || (me.coalition == id) != inside {
        return Err(odd("a coalition that is not a job's own is never killed"));
    }
    let began = Instant::now();
    let time = deadline.saturating_duration_since(began);
    let mut known = vec![first];
    until_none(deadline, || {
        let mut all = processes(None)?;
        all.retain(|process| process.pid != me.pid);
        let mut seen = Seen {
            failed: grow(&mut known, me.coalition).err(),
            ..Seen::default()
        };
        let is_spared = |process: &Process| {
            known.iter().any(|Known { record, depth, .. }| {
                let (pid, version) = record.owner;
                *depth > 0
                    && began.elapsed() < time / 2u32.saturating_pow(*depth)
                    && ((process.pid, process.version()) == (pid, version) || process.parent == pid)
            })
        };
        for process in all {
            if !(known.iter()).any(|job| job.record.coalition == process.coalition) {
                continue;
            }
            if is_spared(&process) {
                seen.waits = true;
            } else {
                seen.found.push(process);
            }
        }
        Ok(seen)
    })
}

/// Adds to `known` the jobs beside the first that were started from one of
/// it. They stay in it when their folders go. This process's own coalition,
/// `mine`, is of none of them.
fn grow(known: &mut Vec<Known>, mine: u64) -> io::Result<()> {
    let until = Instant::now() + READING;
    let jobs = known[0].folder.parent().map(Path::to_owned);
    let (mut others, mut failed) = (Vec::new(), Ok(()));
    for entry in fs::read_dir(jobs.unwrap_or_default())? {
        if Instant::now() > until {
            return Err(late("the jobs' folder holds too much"));
        }
        let folder = entry?.path();
        if job_label(&folder).is_none() || known.iter().any(|job| job.folder == folder) {
            continue;
        }
        match Record::read(&folder) {
            Ok(Some(record)) => others.push(Known::new(&folder, record)),
            Ok(None) => {}
            // A job's record is whole and its user's from the start, so
            // these have none yet or any more, or are no jobs.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::InvalidData
                ) => {}
            Err(error) => failed = Err(error),
        }
    }
    let never = [0, mine, known[0].record.coalition];
    others.retain(|job| !never.contains(&job.record.coalition));
    // A job started from one that is found now may have been read before it.
    let mut at = 0;
    while at < others.len() {
        let id = others[at].record.inside;
        let from = known.iter().find(|job| job.record.coalition == id);
        if let Some(depth) = from.map(|from| from.depth + 1) {
            let job = others.swap_remove(at);
            known.push(Known { depth, ..job });
            at = 0;
        } else {
            at += 1;
        }
    }
    failed
}

/// What one look for what is to end gives.
#[derive(Default)]
struct Seen {
    found: Vec<Process>,
    /// Whether something else is to end by itself.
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
        let mut why = None;
        let (mut left, mut refused) = (Vec::new(), Vec::new());
        for process in seen.found {
            if let Err(error) = process.kill() {
                why = Some(format!("process {} cannot be killed: {error}", process.pid));
                if error.kind() == io::ErrorKind::PermissionDenied {
                    refused.push(process);
                    continue;
                }
            }
            left.push(process);
        }
        let none = left.is_empty() && !seen.waits && seen.failed.is_none();
        empty = if none { empty + 1 } else { 0 };
        if empty < 2 && (none || Instant::now() < deadline) {
            sleep(Duration::from_millis(1));
            continue;
        }
        let kind = match &seen.failed {
            Some(error) => error.kind(),
            None if none => io::ErrorKind::PermissionDenied,
            None => io::ErrorKind::TimedOut,
        };
        let still = || Some(format!("process {} is still there", left.first()?.pid));
        let why = (seen.failed.map(|error| error.to_string()))
            .or(why)
            .or_else(still);
        let why = match why {
            None if empty == 2 => return Ok(()),
            why => why.unwrap_or_else(|| "a job's owner is still there".to_owned()),
        };
        left.append(&mut refused);
        return Err(io::Error::new(kind, Unended { left, why }));
    }
}

const LAUNCHCTL: &str = "/bin/launchctl";

/// What launchd calls the job whose folder is, or was, `folder`: a job of its
/// user's login at the screen.
fn service(folder: &Path) -> io::Result<String> {
    let label = job_label(folder).ok_or_else(|| odd("this is no job's folder"))?;
    let jobs = folder.parent().unwrap_or(folder);
    Ok(format!("gui/{}/{label}", fs::metadata(jobs)?.uid()))
}

/// The process launchd runs as the job `service`. launchd names the same pid
/// before and after it is looked at, and starts a job once, so the pid was
/// the job's throughout.
fn keeper(service: &str, deadline: Instant) -> io::Result<Process> {
    loop {
        if let Some(pid) = pid_of(service, deadline)?
            && let Some(process) = with_child(pid)?
            && pid_of(service, deadline)? == Some(pid)
        {
            return Ok(process);
        }
        if Instant::now() > deadline {
            return Err(late("launchd did not run the job"));
        }
        sleep(Duration::from_millis(5));
    }
}

/// The process `pid`, once it has a child. A job's is launchd's own helper at
/// first, which becomes this program by an exec and changes its version so:
/// known by the one before, it could not be signalled, nor seen to run. Only
/// this program starts a child, and it execs nothing more.
fn with_child(pid: i32) -> io::Result<Option<Process>> {
    let Some(process) = look(pid)? else {
        return Ok(None);
    };
    let job = processes(Some(process.coalition))?;
    let has_child = job.iter().any(|other| other.parent == pid);
    Ok((has_child && look(pid)? == Some(process)).then_some(process))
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

/// Removes the job whose folder is `folder` from launchd, if it is there.
fn remove(folder: &Path, deadline: Instant) -> io::Result<()> {
    let service = service(folder)?;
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
    let lock = open_lock(jobs)?;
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

/// Opens a file that any program of the user may have put there: a plain one,
/// or it fails, and never waits.
fn open(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let odd = || odd(&format!("{} is no plain file", path.display()));
    // A socket cannot be opened at all, and a device may act on it.
    if fs::symlink_metadata(path).is_ok_and(|told| !told.is_file()) {
        return Err(odd());
    }
    let file = (options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)).open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(odd())
    }
}

/// Opens the lock in `folder`, which is made if need be.
fn open_lock(folder: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true).mode(0o600);
    open(&folder.join("lock"), &mut options)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_known_by_what_it_is_once_it_runs_its_program() {
        // As launchd's helper does, which becomes the program a while later.
        let helper = "select undef, undef, undef, 0.5; exec '/bin/sh', '-c', 'sleep 5 & wait'";
        let helper = Command::new("/usr/bin/perl").args(["-e", helper]).spawn();
        let mut helper = helper.unwrap();
        let pid = i32::try_from(helper.id()).unwrap();
        let deadline = Instant::now() + STARTING;
        let found = loop {
            if let Some(process) = with_child(pid).unwrap() {
                break process;
            }
            assert!(Instant::now() < deadline, "its child was never seen");
            sleep(Duration::from_millis(5));
        };
        // Longer than the helper takes.
        sleep(Duration::from_secs(1));
        assert_eq!(look(pid).unwrap(), Some(found));
        assert!(found.kill().unwrap());
        helper.wait().unwrap();
    }
}
