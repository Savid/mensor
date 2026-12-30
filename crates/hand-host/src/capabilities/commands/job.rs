//! A command on macOS: run by a launchd job the hand has for itself, so that
//! whatever it starts, detached or not, can be found and ended with the hand.
//!
//! The job is the hand's whole session, not each command: launchd takes a
//! tenth of a second or more to start one and as long to remove it, and a
//! command's leftovers live as long as the hand anyway. It starts with the
//! hand's first command. Its program, `keeper.sh`, starts every command, and
//! ends all they left running when it sees that the hand is gone, however
//! that came to be.
//!
//! launchd starts the job, so it has none of the hand's environment, and
//! what is in a job's file or arguments any process of the user can read.
//! The hand's environment, less what is hidden, goes to each command through
//! a pipe in the job's folder, which only the user can enter, and is never
//! written to disk. So do its umask and soft limits. A variable whose name
//! bash cannot export is left out.
//!
//! What a command left running is this user's as well, and can read and
//! answer in these pipes: a command's result is as good as those before it.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use coalition::Job;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::stat::Mode;
use nix::unistd::{geteuid, mkfifo};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::{UnixStream, unix::pipe};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;

/// What this kind of job is labelled with.
const LABEL: &str = "mensor.commands";

/// How long the job may take to start a command.
const START: Duration = Duration::from_secs(20);

/// Prints what gives another bash this one's umask and soft limits.
const SETTINGS: &str = r#"echo "umask $(umask)"
for limit in c d f l n s t u v; do echo "ulimit -S -$limit $(ulimit -S -$limit)"; done"#;

/// Variables bash keeps for itself and refuses to have set, and those that
/// follow from the directory.
const KEPT: [&str; 8] = [
    "BASHOPTS",
    "BASH_VERSINFO",
    "EUID",
    "OLDPWD",
    "PPID",
    "PWD",
    "SHELLOPTS",
    "UID",
];

/// The jobs that run a hand's commands, which every copy of a
/// [`Commands`](super::Commands) shares, ended with all they started when
/// the last copy is dropped. New commands go to the last job. Another is
/// before it only if its program was killed or did not answer, or if it
/// could not be ended, and is kept for what its commands left running.
///
/// Whoever starts or ends one keeps this locked until that is done, even if
/// its caller is gone by then.
#[derive(Debug, Default)]
pub(super) struct Started(Arc<Mutex<Vec<Arc<Session>>>>);

impl Started {
    /// Starts `command` with bash in `directory`, in a process group of its
    /// own, without the variables `hidden`.
    pub(super) async fn start(
        &self,
        command: &str,
        directory: &Path,
        hidden: &[String],
    ) -> io::Result<Running> {
        if !directory.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not a directory", directory.display()),
            ));
        }
        let session = self.session().await?;
        let variables = std::env::vars_os();
        let script = script(command, directory, hidden, variables, &session.settings)?;
        // On a task of its own: if this call is dropped, the command is
        // still seen to start, and so is killed.
        let started = tokio::spawn(session.run(script)).await;
        started.map_err(io::Error::other).flatten()
    }

    /// The job for the next command, started if there is none.
    async fn session(&self) -> io::Result<Arc<Session>> {
        let mut sessions = Arc::clone(&self.0).lock_owned().await;
        if let Some(session) = sessions.last().filter(|last| last.answers()) {
            return Ok(Arc::clone(session));
        }
        let started = spawn_blocking(move || {
            let session = Arc::new(Session::start()?);
            sessions.push(Arc::clone(&session));
            Ok(session)
        });
        started.await.map_err(io::Error::other).flatten()
    }

    /// Ends every job, and keeps those that could not be, to be tried and
    /// told of again. What of a command's own end is still under way finds
    /// nothing left.
    pub(super) async fn end(&self) -> io::Result<()> {
        let mut sessions = Arc::clone(&self.0).lock_owned().await;
        let ended = spawn_blocking(move || {
            let mut failed = Ok(());
            sessions.retain(|session| {
                let ended = session.job().end();
                let left = ended.is_err();
                failed = std::mem::replace(&mut failed, Ok(())).and(ended);
                left
            });
            failed
        });
        ended.await.map_err(io::Error::other).flatten()
    }
}

/// Runs `work`, which may block, off the thread this is called on. A
/// runtime that is shutting down drops it instead: a [`Job`] in it is ended
/// then too.
fn aside(work: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    if let Ok(runtime) = Handle::try_current() {
        return Some(runtime.spawn_blocking(work));
    }
    work();
    None
}

#[derive(Debug)]
struct Session {
    /// There until this is dropped.
    job: Option<Job>,
    /// Both ends of `commands`: the job's program reads on until the hand
    /// closes them, and a write fails when it is gone rather than signal.
    commands: (File, File),
    /// The hand's umask and soft limits, as bash sets them.
    settings: Vec<u8>,
    next: AtomicU64,
    /// Whether it once did not start a command in time.
    stuck: AtomicBool,
}

impl Session {
    fn start() -> io::Result<Self> {
        let jobs = jobs()?;
        match coalition::clear(&jobs, LABEL) {
            Ok(0) => {}
            Ok(jobs) => tracing::info!(jobs, "ended what an earlier hand's commands left running"),
            Err(error) => {
                tracing::warn!(%error, "what an earlier hand's commands left running may still be");
            }
        }
        let settings = std::process::Command::new("/bin/bash")
            .args(["-c", SETTINGS])
            .env_clear()
            .output()?
            .stdout;
        let mut commands = None;
        let job = Job::start(&jobs, LABEL, |folder| {
            let pipe = folder.join("commands");
            fifo(&pipe)?;
            commands = Some((end(&pipe, false)?, end(&pipe, true)?));
            let folder = folder
                .to_str()
                .ok_or_else(|| io::Error::other("the home directory's path is not UTF-8"))?;
            Ok(vec![
                "/bin/bash".into(),
                "-c".into(),
                include_str!("keeper.sh").into(),
                "mensor".into(),
                folder.into(),
                coalition::END.into(),
            ])
        })?;
        Ok(Self {
            job: Some(job),
            commands: commands.ok_or_else(|| io::Error::other("the job has no pipe"))?,
            settings,
            next: AtomicU64::new(0),
            stuck: AtomicBool::new(false),
        })
    }

    fn answers(&self) -> bool {
        !self.stuck.load(Ordering::Relaxed) && self.job().is_running()
    }

    fn job(&self) -> &Job {
        self.job
            .as_ref()
            .expect("a session has its job until dropped")
    }

    /// Has the job run `script`, and waits until it has begun.
    async fn run(self: Arc<Self>, script: Vec<u8>) -> io::Result<Running> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let pipes = Pipes::make(self.job().folder(), number)?;
        let [status, out, err] = [0, 1, 2].map(|pipe| end(&pipes.0[pipe], false));
        let (status, out, err) = (status?, out?, err?);
        // A pipe nobody has open to write reads as ended, so the hand holds
        // each open until the command does. It holds the script's to read,
        // too, or what is written there could be lost.
        let held = [
            end(&pipes.0[0], true)?,
            end(&pipes.0[1], true)?,
            end(&pipes.0[2], true)?,
            end(&pipes.0[3], false)?,
        ];
        let mut input = pipe::OpenOptions::new().open_sender(&pipes.0[3])?;
        let (status, out, err) = (stream(status)?, stream(out)?, stream(err)?);
        (&self.commands.1).write_all(format!("{number}\n").as_bytes())?;

        let mut status = BufReader::new(status).lines();
        let late = || io::Error::new(io::ErrorKind::TimedOut, "the job did not start the command");
        let Ok(group) = timeout(START, begun(&mut status)).await else {
            // Without its script, what may yet start does nothing.
            self.stuck.store(true, Ordering::Relaxed);
            return Err(late());
        };
        let running = Running {
            group: group?,
            session: self,
            status,
            output: Some((out, err)),
            armed: true,
        };
        // The command runs once its script is whole. Dropped before, it is
        // killed.
        let sent = timeout(START, input.write_all(&script)).await;
        sent.map_err(|_| late())??;
        drop((held, input));
        Ok(running)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            aside(move || {
                if let Err(error) = job.end() {
                    tracing::warn!(%error, "what the hand's commands left running may still be");
                }
            });
        }
    }
}

/// A command's pipes, `st`, `out`, `err` and `in`, whose names go once both
/// sides have them open.
struct Pipes([PathBuf; 4]);

impl Pipes {
    fn make(folder: &Path, number: u64) -> io::Result<Self> {
        let pipes =
            Self(["st", "out", "err", "in"].map(|end| folder.join(format!("{number}.{end}"))));
        for path in &pipes.0 {
            fifo(path)?;
        }
        Ok(pipes)
    }
}

impl Drop for Pipes {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Reads until the command's process has been named and has its pipes open,
/// and gives its process group.
async fn begun(status: &mut Lines<BufReader<UnixStream>>) -> io::Result<i32> {
    let (mut group, mut open) = (None, false);
    loop {
        let line = status.next_line().await?;
        match line.as_deref() {
            Some("open") => open = true,
            Some(line) => group = line.strip_prefix("pid ").and_then(|pid| pid.parse().ok()),
            None => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
        if let (Some(group), true) = (group, open) {
            return Ok(group);
        }
    }
}

/// A command, killed with its process group if it is dropped before it
/// ends.
pub(super) struct Running {
    session: Arc<Session>,
    group: i32,
    status: Lines<BufReader<UnixStream>>,
    output: Option<(UnixStream, UnixStream)>,
    armed: bool,
}

impl Running {
    /// Its two output streams, once.
    pub(super) fn output(&mut self) -> (Option<UnixStream>, Option<UnixStream>) {
        self.output.take().unzip()
    }

    /// Waits for it to end, and gives its exit code, or `None` if it was
    /// killed with its group. A command that a signal ended alone has the
    /// code a shell gives it, 128 and the signal's number.
    pub(super) async fn wait(&mut self) -> io::Result<Option<i32>> {
        let exit = loop {
            let Some(line) = self.status.next_line().await? else {
                break None;
            };
            if let Some(Ok(code)) = line.strip_prefix("exit ").map(str::parse) {
                break Some(code);
            }
        };
        // Whatever ended the shell that tells its exit may have spared it.
        if exit.is_none()
            && let Some(killed) = self.end_group()
        {
            let _ = killed.await;
        }
        self.armed = false;
        Ok(exit)
    }

    /// Kills it and everything in its group.
    pub(super) fn kill(&self) {
        self.end_group();
    }

    fn end_group(&self) -> Option<JoinHandle<()>> {
        let (session, group) = (Arc::clone(&self.session), self.group);
        aside(move || {
            if let Err(error) = session.job().kill_group(group) {
                tracing::warn!(%error, "a command may still be running");
            }
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.armed {
            self.kill();
        }
    }
}

/// Where the hands of this user keep their jobs' folders. `sudo` keeps the
/// home of the user it is run by, so each user has one of its own there.
fn jobs() -> io::Result<PathBuf> {
    let home = std::env::home_dir().filter(|home| home.is_absolute());
    let home = home.ok_or_else(|| io::Error::other("the hand has no home directory"))?;
    Ok(home.join(format!(
        "Library/Application Support/mensor.commands.{}",
        geteuid()
    )))
}

fn fifo(path: &Path) -> io::Result<()> {
    Ok(mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR)?)
}

/// Opens one end of a pipe without waiting for the other.
fn end(path: &Path, write: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
}

/// What comes out of `pipe`, as a socket. macOS tells whoever waits on a
/// named pipe through kqueue, as Tokio does, of what is written but never
/// that its last writer is gone, which only a read that blocks sees. So a
/// thread reads it, until every process that holds the pipe has ended,
/// which is with the job at the latest.
fn stream(mut pipe: File) -> io::Result<UnixStream> {
    fcntl(&pipe, FcntlArg::F_SETFL(OFlag::empty()))?;
    let (ours, mut theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    std::thread::Builder::new()
        .name("command-output".into())
        .stack_size(64 * 1024)
        .spawn(move || io::copy(&mut pipe, &mut theirs))?;
    UnixStream::from_std(ours)
}

/// What the job runs for `command`: it leaves launchd's environment for
/// `variables`, less those `hidden`, takes `settings`, and enters
/// `directory`.
fn script(
    command: &str,
    directory: &Path,
    hidden: &[String],
    variables: impl Iterator<Item = (OsString, OsString)>,
    settings: &[u8],
) -> io::Result<Vec<u8>> {
    if command.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the command holds a zero byte",
        ));
    }
    let mut script = b"unset $(compgen -e)\n".to_vec();
    for (name, value) in variables {
        let Some(name) = name.to_str().filter(|name| is_exportable(name)) else {
            continue;
        };
        if hidden.iter().any(|hidden| hidden == name) {
            continue;
        }
        script.extend(format!("export {name}=").into_bytes());
        script.extend(quoted(&value.into_vec()));
        script.push(b'\n');
    }
    script.extend([b"{ ", settings, b"} 2>/dev/null\ncd "].concat());
    script.extend(quoted(directory.as_os_str().as_bytes()));
    // The shell that waits says on its own stderr what signal ended a
    // command, so that is kept from the command's.
    script.extend(b" && export PWD && { exec 6>&2 2>/dev/null; bash -c ");
    script.extend(quoted(command.as_bytes()));
    script.extend(b" 2>&6 4>&- 5<&- 6>&-; }\necho \"exit $?\" >&4\n");
    Ok(script)
}

fn is_exportable(name: &str) -> bool {
    !name.starts_with(|first: char| first.is_ascii_digit())
        && !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !KEPT.contains(&name)
}

/// `text` as one word of bash's, whatever is in it.
fn quoted(text: &[u8]) -> Vec<u8> {
    let mut word = vec![b'\''];
    for byte in text {
        match byte {
            b'\'' => word.extend(br"'\''"),
            byte => word.push(*byte),
        }
    }
    word.push(b'\'');
    word
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn a_command_has_the_hands_settings_and_variables_and_no_others() {
        let odd = "it's $HOME `x` \"\\\n\u{e9} end\n";
        let variables = [
            ("ODD", odd),
            ("SECRET", "hidden"),
            ("not-a-name", "x"),
            ("UID", "0"),
            ("PATH", "/usr/bin:/bin"),
        ];
        let hand = format!("umask 027; ulimit -S -n 200; {SETTINGS}");
        let settings = Command::new("/bin/bash").args(["-c", &hand]).output();
        let script = script(
            "printf %s \"$ODD\"; /usr/bin/env | grep -cE 'SECRET|not-a-name|LAUNCHD'; \
             umask; ulimit -S -n; exit 7",
            Path::new("/"),
            &["SECRET".into()],
            variables
                .map(|(name, value)| (name.into(), value.into()))
                .into_iter(),
            &settings.unwrap().stdout,
        )
        .unwrap();
        let ran = Command::new("/bin/bash")
            .args(["-c", "exec 4>&1; eval \"$0\""])
            .arg(OsString::from_vec(script))
            .env("LAUNCHD", "x")
            .output()
            .unwrap();
        let said = String::from_utf8(ran.stdout).unwrap();
        assert_eq!(
            said,
            format!("{odd}0\n0027\n200\nexit 7\n"),
            "{:?}",
            ran.stderr
        );
    }
}
