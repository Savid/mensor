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
//! - A record is a claim. What launchd and the kernel show to be the job's is
//!   killed at every look, whatever else fails. The rest is named and left.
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
        let its = Known {
            is_its: Some(true),
            ..Known::new(&self.folder, self.record.clone())
        };
        sweep(its, false, deadline)?;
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
        // An id is not used twice in one boot, and means nothing in
        // another, where none of the job's processes can be left.
        Ok(record) if record.boot == boot()? => {
            sweep(Known::new(folder, record), false, Instant::now() + ENDING)?;
        }
        Ok(_) => {}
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

/// What still runs in spite of an end that failed with `error`: what could
/// not be killed, or is in a job that is not shown to be of the one ended.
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
    fn read(folder: &Path) -> io::Result<Self> {
        let mut text = String::new();
        let file = open(&folder.join("record"), OpenOptions::new().read(true))?;
        file.take(RECORD_MAX).read_to_string(&mut text)?;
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
        let its = Known {
            is_its: Some(true),
            ..Known::new(&self.folder, Record::read(&self.folder)?)
        };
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
    /// Whether what runs in the coalition its record names is shown to be the
    /// job's, once something did.
    is_its: Option<bool>,
    /// How many jobs it is inside of, up to the one that is asked for.
    depth: u32,
}

impl Known {
    fn new(folder: &Path, record: Record) -> Self {
        Self {
            folder: folder.to_owned(),
            record,
            is_its: None,
            depth: 0,
        }
    }

    /// Whether its record's coalition is its own, which has some of `all`
    /// processes.
    ///
    /// launchd has to have the job, from this folder. While its first process
    /// runs, launchd says which that is, and the kernel its coalition. Later
    /// launchd says no more, but then nothing in the coalition can be older
    /// than the owner, as Terminal and what it started would be. Whoever
    /// forges the owner too could as well kill those processes itself.
    fn is_its(&self, all: &[Process], deadline: Instant) -> io::Result<bool> {
        let service = service(&self.folder)?;
        let said = run(LAUNCHCTL, &["print".as_ref(), service.as_ref()], deadline)?.said;
        let file = said.lines().find_map(|line| line.strip_prefix("\tpath = "));
        let has_it = file.is_some_and(|file| {
            let file = Path::new(file).canonicalize();
            let own = self.folder.join(FILE).canonicalize();
            matches!((file, own), (Ok(file), Ok(own)) if file == own)
        });
        let id = self.record.coalition;
        Ok(has_it
            && match pid_in(&said).map_or(Ok(None), look)? {
                Some(first) => first.coalition == id,
                // Each fork and exec takes the next version there is.
                None => (all.iter().filter(|process| process.coalition == id))
                    .all(|process| process.version() > self.record.owner.1),
            })
    }
}

/// The job whose coalition is `id`. A planted record that names it too hides
/// it from no look.
fn known_by(known: &[Known], id: u64) -> Option<&Known> {
    let its = known.iter().filter(|job| job.record.coalition == id);
    its.max_by_key(|job| match job.is_its {
        Some(true) => 2,
        None => 1,
        Some(false) => 0,
    })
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
        let mut seen = Seen::default();
        // Those the last look found, which killed what it could before
        // launchd was waited for.
        for job in &mut known {
            let runs = all.iter().any(|p| p.coalition == job.record.coalition);
            if runs && job.is_its.is_none() {
                match job.is_its(&all, deadline) {
                    Ok(is_its) => job.is_its = Some(is_its),
                    Err(error) => seen.failed = Some(error),
                }
            }
        }
        if let Err(error) = grow(&mut known, &all, me.coalition) {
            seen.failed = Some(error);
        }
        let is_spared = |process: &Process| {
            known.iter().any(|Known { record, depth, .. }| {
                let (pid, version) = record.owner;
                *depth > 0
                    && began.elapsed() < time / 2u32.saturating_pow(*depth)
                    && ((process.pid, process.version()) == (pid, version) || process.parent == pid)
            })
        };
        for process in all {
            match known_by(&known, process.coalition).map(|job| job.is_its) {
                None => {}
                Some(Some(false)) => seen.unproven.push(process),
                Some(Some(true)) if !is_spared(&process) => seen.found.push(process),
                Some(_) => seen.waits = true,
            }
        }
        Ok(seen)
    })
}

/// Adds to `known` the jobs beside the first that were started from one of
/// it, among `all` processes. They stay in it when their folders go. This
/// process's own coalition, `mine`, is of none of them.
fn grow(known: &mut Vec<Known>, all: &[Process], mine: u64) -> io::Result<()> {
    let until = Instant::now() + READING;
    let (boot, jobs) = (boot()?, known[0].folder.parent().map(Path::to_owned));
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
            Ok(record) => others.push(Known::new(&folder, record)),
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
    others.retain(|job| job.record.boot == boot && !never.contains(&job.record.coalition));
    // A job started from one that is found now may have been read before it.
    let mut at = 0;
    while at < others.len() {
        let id = others[at].record.inside;
        let from = known_by(known, id).and_then(|from| {
            let is_its = match from.is_its {
                Some(true) => None,
                // With nothing left there, whoever started this has gone.
                _ if !all.iter().any(|process| process.coalition == id) => None,
                // Nor is this shown to be of the job then.
                Some(false) => Some(false),
                None => return None,
            };
            Some((is_its, from.depth + 1))
        });
        if let Some((is_its, depth)) = from {
            let job = others.swap_remove(at);
            known.push(Known {
                is_its,
                depth,
                ..job
            });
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
    /// What is not shown to be the job's, and so is not killed.
    unproven: Vec<Process>,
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
        let mut seen = find().unwrap_or_else(|error| Seen {
            failed: Some(error),
            ..Seen::default()
        });
        let mut why = (seen.unproven.first())
            .map(|p| format!("process {} is not shown to be of the job", p.pid));
        let mut left = Vec::new();
        for process in seen.found {
            if let Err(error) = process.kill() {
                why = Some(format!("process {} cannot be killed: {error}", process.pid));
                if error.kind() == io::ErrorKind::PermissionDenied {
                    seen.unproven.push(process);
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
        left.append(&mut seen.unproven);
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
