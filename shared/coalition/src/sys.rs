//! The calls into macOS, and all of this crate's `unsafe`.
//!
//! Which coalition a process is in, and signalling a process by its pid and
//! the pid's version at once, are Apple's private calls: std, nix and rustix
//! offer neither. The numbers and layouts are XNU's
//! `bsd/sys/proc_info_private.h`; Chromium relies on the same ones in
//! `components/power_metrics/resource_coalition_internal_types_mac.h`. An
//! answer of another size is an error, never a guess, and the signalling
//! call is looked up as it is needed, so a macOS without it gives an error
//! and not a program that cannot load.

use std::ffi::{CStr, OsString, c_char, c_int, c_void};
use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

const PROC_PIDTASKINFO: c_int = 4;
const PROC_PIDT_SHORTBSDINFO: c_int = 13;
const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;
const PROC_PIDCOALITIONINFO: c_int = 20;

/// A process as it was when looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Process {
    pub(crate) pid: i32,
    /// Changes when the pid is taken by another process, and at an exec.
    version: u32,
    pub(crate) coalition: u64,
    pub(crate) parent: i32,
    pub(crate) group: i32,
}

impl Process {
    /// Its process ID.
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// What tells it from any other process that has had its pid or will.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// What marks it, whatever it becomes and starts: its job's coalition.
    pub fn coalition(&self) -> u64 {
        self.coalition
    }

    /// Its name, at most 15 bytes, or nothing once it has gone.
    pub fn name(&self) -> String {
        let Ok(told) = info::<64>(self.pid, PROC_PIDT_SHORTBSDINFO) else {
            return String::new();
        };
        let name = told[16..32].split(|byte| *byte == 0).next();
        String::from_utf8_lossy(name.unwrap_or_default()).into_owned()
    }

    /// Kills it, if its pid is still its own, and gives whether it was.
    ///
    /// # Errors
    ///
    /// When it refuses the signal, as another user's process does.
    pub fn kill(&self) -> io::Result<bool> {
        signal(self, libc::SIGKILL)
    }
}

/// Asks the kernel for the `N` bytes it holds of `pid` under `flavor`.
#[expect(unsafe_code, reason = "no safe API gives a process's coalition")]
fn info<const N: usize>(pid: i32, flavor: c_int) -> io::Result<[u8; N]> {
    let mut answer = [0u8; N];
    let size = c_int::try_from(N).map_err(io::Error::other)?;
    // SAFETY: the kernel writes at most `size` bytes, the length of
    // `answer`, which outlives the call, and any bytes are a valid `[u8; N]`.
    let got = unsafe { libc::proc_pidinfo(pid, flavor, 0, answer.as_mut_ptr().cast(), size) };
    if got <= 0 {
        return Err(io::Error::last_os_error());
    }
    if got != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("macOS answered {got} bytes where {size} were expected"),
        ));
    }
    Ok(answer)
}

fn number<const N: usize>(from: &[u8], at: usize) -> [u8; N] {
    let mut bytes = [0u8; N];
    bytes.copy_from_slice(&from[at..at + N]);
    bytes
}

/// Looks at the process `pid`, or gives `None` if there is none that runs.
/// The version is read first: a signal sent to it reaches nobody unless
/// everything read after it was the same process's.
///
/// # Errors
///
/// When macOS does not say, or answers oddly.
pub fn look(pid: i32) -> io::Result<Option<Process>> {
    let look = || {
        let version = u32::from_ne_bytes(number(&info::<56>(pid, PROC_PIDUNIQIDENTIFIERINFO)?, 32));
        let coalition = u64::from_ne_bytes(number(&info::<40>(pid, PROC_PIDCOALITIONINFO)?, 0));
        let short = info::<64>(pid, PROC_PIDT_SHORTBSDINFO)?;
        Ok(Process {
            pid,
            version,
            coalition,
            parent: i32::from_ne_bytes(number(&short, 4)),
            group: i32::from_ne_bytes(number(&short, 8)),
        })
    };
    match look() {
        Ok(process) => Ok(Some(process)),
        Err(error) if gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn gone(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
}

/// Names this boot, and no other. A coalition, and a pid's version, mean
/// nothing in another.
///
/// # Errors
///
/// When macOS does not say.
#[expect(unsafe_code, reason = "no safe API names the boot")]
pub fn boot() -> io::Result<String> {
    // A UUID as text, and a null.
    let mut name = [0u8; 37];
    let mut size = name.len();
    // SAFETY: the name is a C string, and at most `size` bytes, the length
    // of `name`, are written to it. Both outlive the call.
    let failed = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            name.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if failed != 0 {
        return Err(io::Error::last_os_error());
    }
    let boot = String::from_utf8_lossy(&name[..36]);
    if size != name.len() || boot.contains('\0') {
        return Err(io::Error::other("macOS does not name its boot"));
    }
    Ok(boot.into_owned())
}

/// Every pid there is, but the kernel's own.
#[expect(unsafe_code, reason = "no safe API lists the processes")]
pub(crate) fn pids() -> io::Result<Vec<i32>> {
    let mut pids = vec![0i32; 4096];
    loop {
        let size = c_int::try_from(size_of_val(pids.as_slice())).map_err(io::Error::other)?;
        // SAFETY: the kernel writes at most `size` bytes, the length of
        // `pids`, which outlives the call, and any bytes are valid `i32`s.
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        let Ok(got @ 1..) = usize::try_from(got) else {
            return Err(io::Error::last_os_error());
        };
        // A full list may have been cut short.
        if got < pids.len() {
            pids.truncate(got);
            pids.retain(|pid| *pid > 0);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// Gives this process the environment `variables`, and no other. Nobody else
/// can read them, unlike those a process starts with.
///
/// # Errors
///
/// When this process has more than one thread, as another may read the
/// environment meanwhile.
#[expect(unsafe_code, reason = "no safe API changes the environment")]
pub fn set_environment(variables: Vec<(OsString, OsString)>) -> io::Result<()> {
    let own = i32::try_from(std::process::id()).map_err(io::Error::other)?;
    if i32::from_ne_bytes(number(&info::<96>(own, PROC_PIDTASKINFO)?, 84)) != 1 {
        return Err(io::Error::other(
            "the environment is set only before a process has threads",
        ));
    }
    let old: Vec<_> = std::env::vars_os().map(|(name, _)| name).collect();
    // SAFETY: this process has one thread, so nothing else reads or writes
    // the environment.
    unsafe {
        for name in old {
            std::env::remove_var(name);
        }
        for (name, value) in variables {
            std::env::set_var(name, value);
        }
    }
    Ok(())
}

/// The folder macOS keeps for this user, which nobody else can enter,
/// whatever the environment says.
#[expect(unsafe_code, reason = "no safe API gives the user's folder")]
pub(crate) fn user_folder() -> io::Result<PathBuf> {
    let mut path = vec![0u8; 1024];
    // SAFETY: at most `path.len()` bytes are written to `path`, which
    // outlives the call.
    let size = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_DIR,
            path.as_mut_ptr().cast(),
            path.len(),
        )
    };
    if size < 2 || size > path.len() {
        return Err(io::Error::other("macOS names no folder for this user"));
    }
    path.truncate(size - 1);
    Ok(PathBuf::from(OsString::from_vec(path)))
}

/// `proc_signal_with_audittoken(audit_token_t *, int)`: 0, or an errno.
type SignalToken = unsafe extern "C" fn(*mut [u32; 8], c_int) -> c_int;

#[expect(unsafe_code, reason = "a call that may be missing is found by name")]
fn signal_token() -> io::Result<SignalToken> {
    // SAFETY: the name is a C string, and dlsym only looks it up.
    let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"proc_signal_with_audittoken".as_ptr()) };
    if found.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this needs macOS 14.2 or later",
        ));
    }
    // SAFETY: it is a function of this type in the SDK's libproc.h.
    Ok(unsafe { std::mem::transmute::<*mut c_void, SignalToken>(found) })
}

/// Sends `signal` to `process`, if its pid is still its own:
/// the kernel compares the version as it finds the process. Gives whether
/// it was there.
#[expect(unsafe_code, reason = "no safe API signals a pid and its version")]
pub(crate) fn signal(process: &Process, signal: c_int) -> io::Result<bool> {
    let call = signal_token()?;
    // An audit token's sixth word is the pid and its eighth the version.
    let mut token = [0u32; 8];
    token[5] = process.pid.cast_unsigned();
    token[7] = process.version;
    // SAFETY: `token` is the 32 bytes of an audit_token_t, and outlives the
    // call, which only reads it.
    match unsafe { call(&raw mut token, signal) } {
        0 => Ok(true),
        failed => {
            let error = if failed == -1 {
                io::Error::last_os_error()
            } else {
                io::Error::from_raw_os_error(failed)
            };
            if gone(&error) { Ok(false) } else { Err(error) }
        }
    }
}

/// The first argument that makes a program of this crate's a job's first
/// process, which runs the rest of its arguments.
pub(crate) const FIRST: &CStr = c"--coalition-job";

type Initializer = extern "C" fn(c_int, *const *const c_char);

/// Has macOS call [`first`] in every program that links this crate, before
/// its `main`: such a program needs no code of its own for its jobs, and one
/// that forgot it would start a second copy of itself.
#[used]
#[expect(unsafe_code, reason = "the linker is told where to put it")]
// SAFETY: the section holds pointers to functions of this type, which are
// called once each with the program's arguments.
#[unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")]
static INITIALIZER: Initializer = first;

/// Runs the program named after [`FIRST`], if that is this process's first
/// argument, and exits when it does. It stays, and is not replaced by the
/// program, as macOS holds a job's first process responsible for what the
/// job does: see [`Job`](crate::Job).
#[expect(unsafe_code, reason = "std promises nothing before main")]
extern "C" fn first(count: c_int, arguments: *const *const c_char) {
    if count < 3 {
        return;
    }
    // SAFETY: macOS gives `count` C strings and a null after them, which
    // live as long as the process. No other thread runs yet, so the child
    // may do anything, and it only calls what is safe after a fork.
    unsafe {
        if CStr::from_ptr(*arguments.add(1)) != FIRST {
            return;
        }
        let program = arguments.add(2);
        let child = libc::fork();
        if child == 0 {
            // launchd ends the first process's group with it, and the
            // program is to outlive it if it is killed.
            libc::setpgid(0, 0);
            libc::execv(*program, program);
        } else if child > 0 {
            while libc::waitpid(child, std::ptr::null_mut(), 0) == -1
                && *libc::__error() == libc::EINTR
            {}
        }
        libc::_exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    /// The process whose privacy access `pid` has.
    #[expect(unsafe_code, reason = "a private call is found by name")]
    fn responsible(pid: i32) -> i32 {
        let name = c"responsibility_get_pid_responsible_for_pid";
        // SAFETY: the name is a C string, and the function, which every
        // macOS this crate runs on has, takes a pid and gives one.
        unsafe {
            let found = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            assert!(!found.is_null(), "macOS no longer has it");
            std::mem::transmute::<*mut c_void, extern "C" fn(i32) -> i32>(found)(pid)
        }
    }

    #[test]
    fn this_program_answers_for_what_its_job_starts() {
        let jobs = tempfile::tempdir().unwrap();
        // A program that left its parent, group and session.
        let detached = "exit if fork; POSIX::setsid(); exit if fork; \
                        open F, '>', \"$ARGV[0]/part\"; print F $$; close F; \
                        rename \"$ARGV[0]/part\", \"$ARGV[0]/pid\"; sleep 20";
        let job = crate::Job::start(jobs.path(), "coalition-test", |folder| {
            let folder = folder.to_str().unwrap();
            let run = "/usr/bin/perl -MPOSIX -e \"$1\" \"$2\"; sleep 20";
            Ok(["/bin/bash", "-c", run, "bash", detached, folder]
                .map(Into::into)
                .into())
        })
        .unwrap();
        let mut waits = 0;
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(job.folder().join("pid")) {
                break pid.parse().unwrap();
            }
            waits += 1;
            assert!(waits < 1000, "the job never wrote its pid");
            std::thread::sleep(Duration::from_millis(20));
        };
        let first = responsible(pid);
        assert_ne!(first, pid);
        let named = Command::new("/bin/ps")
            .args(["-o", "comm=", "-p", &first.to_string()])
            .output()
            .unwrap();
        let named = String::from_utf8(named.stdout).unwrap();
        let own = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(Path::new(named.trim()), own);
        job.end().unwrap();
    }

    #[test]
    fn a_signal_for_a_pids_earlier_process_reaches_nobody() {
        let mut child = Command::new("/bin/sleep").arg("20").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let now = look(pid).unwrap().unwrap();
        let earlier = Process {
            version: now.version.wrapping_sub(1),
            ..now
        };
        assert!(!signal(&earlier, libc::SIGKILL).unwrap());
        assert!(child.try_wait().unwrap().is_none(), "the signal arrived");
        // It may have exec'd since it was first looked at, which is a new
        // version too.
        let now = look(pid).unwrap().unwrap();
        assert!(signal(&now, libc::SIGKILL).unwrap());
        assert!(!child.wait().unwrap().success());
    }
}
