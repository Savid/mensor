//! The watch socket: a Unix socket the policy names, through which whoever wrote the policy reads the deployment's minds
//! while the daemon's request loop is busy. It forwards a `GET` of a mind's status, history or events to the host with
//! the daemon's token, and nothing else; the token is never sent back.
//!
//! The kit's own socket serves one request at a time, and a `mind_wait` holds it for minutes, so this one is served
//! apart: a thread blocked in `accept`, and a thread per watcher, at most `WATCHERS`, each with one fixed buffer, its
//! request read within one deadline, and every later read and write within its own.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::fs::Mode;
use rustix::process::umask;

/// The longest path a Unix socket takes, as the hands' sockets are held to.
const PATH_MAX: usize = 100;
/// How many watchers are served at once.
const WATCHERS: usize = 8;
/// The most bytes of a watcher's request head, and the buffer each watcher is served through.
const HEAD_MAX: usize = 8 * 1024;
const BUFFER: usize = 16 * 1024;
/// How long a watcher has to send its whole request, and to read each part of the answer.
const ASKING: Duration = Duration::from_secs(5);
const READING: Duration = Duration::from_secs(30);
/// How long the accepting thread reads, and writes, a watcher it refuses.
const REFUSING: Duration = Duration::from_millis(200);
/// How long the host has to answer each read: its event streams say something every 15 s.
const HOST: Duration = Duration::from_mins(1);

/// Where the host is, its process, and the token it takes, while it runs.
type Upstream = Arc<Mutex<Option<(u16, u32, String)>>>;

/// A watch socket being served.
pub(crate) struct Watch {
    path: PathBuf,
    upstream: Upstream,
}

impl Watch {
    /// Serves the watch socket at `path`, mode 0600, on threads of its own. A socket a daemon that ended left there is
    /// replaced; anything else there is not.
    pub(crate) fn serve(path: PathBuf) -> Result<Watch, String> {
        if path.as_os_str().len() > PATH_MAX {
            return Err(format!(
                "the watch socket {} is a path of more than {PATH_MAX} bytes",
                path.display()
            ));
        }
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.file_type().is_socket() && UnixStream::connect(&path).is_err() => {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
            }
            Ok(_) => return Err(format!("{} is there already", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot look at {}: {e}", path.display())),
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
        }
        // Made 0600 from the start: the daemon runs no other thread yet, so the mask changes nothing else.
        let before = umask(Mode::from_raw_mode(0o177));
        let listener = UnixListener::bind(&path);
        umask(before);
        let listener = listener.map_err(|e| format!("cannot serve {}: {e}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot make {} private: {e}", path.display()))?;
        let watch = Watch {
            path,
            upstream: Upstream::default(),
        };
        let served = Arc::clone(&watch.upstream);
        std::thread::Builder::new()
            .spawn(move || accept(&listener, &served))
            .map_err(|e| format!("cannot serve {}: {e}", watch.path.display()))?;
        Ok(watch)
    }

    /// Forwards from now on to the host on `port`, process `pid`, with its `token`; or to none.
    pub(crate) fn host(&self, host: Option<(u16, u32, String)>) {
        *self.upstream.lock().unwrap_or_else(PoisonError::into_inner) = host;
    }

    /// Stops serving: nothing is forwarded, and the socket is removed, so no watcher reaches it again.
    pub(crate) fn stop(&self) {
        self.host(None);
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serves each watcher that connects on a thread of its own, while fewer than `WATCHERS` are.
fn accept(listener: &UnixListener, upstream: &Upstream) {
    let serving = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        if serving.fetch_add(1, Ordering::AcqRel) >= WATCHERS {
            serving.fetch_sub(1, Ordering::AcqRel);
            refuse(&mut stream, "too many watchers at once");
            continue;
        }
        let (upstream, served) = (Arc::clone(upstream), Arc::clone(&serving));
        let Ok(mut refused) = stream.try_clone() else {
            serving.fetch_sub(1, Ordering::AcqRel);
            continue;
        };
        let started = std::thread::Builder::new().spawn(move || {
            watcher(stream, &upstream);
            served.fetch_sub(1, Ordering::AcqRel);
        });
        if started.is_err() {
            serving.fetch_sub(1, Ordering::AcqRel);
            refuse(&mut refused, "no thread for another watcher");
        }
    }
}

/// Answers a watcher 503 on the accepting thread, once what it sent within `REFUSING` is read: a socket closed with a
/// request unread is reset, and its answer lost.
fn refuse(stream: &mut UnixStream, why: &str) {
    let mut head = [0u8; 1024];
    let until = Instant::now() + REFUSING;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut head) {
            Ok(read) if read > 0 && !head[..read].ends_with(b"\r\n\r\n") => {}
            _ => break,
        }
    }
    let _ = stream.set_write_timeout(Some(REFUSING));
    answer(stream, 503, why);
}

/// Answers one watcher: its request checked, then forwarded and the host's answer passed back as it comes.
fn watcher(mut stream: UnixStream, upstream: &Upstream) {
    if stream.set_write_timeout(Some(READING)).is_err() {
        return;
    }
    let mut buffer = [0u8; BUFFER];
    let target = match asked(&mut stream, &mut buffer) {
        Ok(target) => target,
        Err((code, why)) => return answer(&mut stream, code, why),
    };
    let Some((port, pid, token)) = upstream
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    else {
        return answer(&mut stream, 503, "no host runs: mind_make starts one");
    };
    // The host is the daemon's child, not reaped while it is upstream, so its pid is its own until then; once it has
    // exited, its port may be anyone's.
    if !alive(pid) {
        return answer(&mut stream, 502, "the host has exited");
    }
    let host = SocketAddr::from(([127, 0, 0, 1], port));
    let mut host = match TcpStream::connect_timeout(&host, ASKING) {
        Ok(host)
            if host.set_read_timeout(Some(HOST)).is_ok()
                && host.set_write_timeout(Some(ASKING)).is_ok() =>
        {
            host
        }
        _ => return answer(&mut stream, 502, "the host was not reached"),
    };
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    if host.write_all(request.as_bytes()).is_err() {
        return answer(&mut stream, 502, "the host was not reached");
    }
    loop {
        match host.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                if stream.write_all(&buffer[..read]).is_err() {
                    return;
                }
            }
        }
    }
}

/// The target of a watcher's request, if it may be forwarded: a `GET` of `/v1/minds`, or of a mind's status, history
/// or events, from an `after` index if one is named. Else the status and why not.
fn asked(stream: &mut UnixStream, buffer: &mut [u8]) -> Result<String, (u16, &'static str)> {
    let most = HEAD_MAX.min(buffer.len());
    let until = Instant::now() + ASKING;
    let mut read = 0;
    let end = loop {
        if let Some(at) = buffer[..read].windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if read == most {
            return Err((431, "the request's head is too long"));
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return Err((408, "the request did not come in time"));
        }
        match stream.read(&mut buffer[read..most]) {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err((408, "the request did not come in time"));
            }
            Ok(0) | Err(_) => return Err((400, "the request ended before its head did")),
            Ok(more) => read += more,
        }
    };
    let head = std::str::from_utf8(&buffer[..end]).map_err(|_| (400, "the request is not text"))?;
    let mut line = head.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (
        line.next().unwrap_or_default(),
        line.next().unwrap_or_default(),
    );
    if method != "GET" {
        return Err((405, "only GET is watched"));
    }
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(p, q)| (p, Some(q)));
    let after = query.is_none_or(|q| {
        q.strip_prefix("after=")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    let allowed = match path
        .strip_prefix("/v1/minds")
        .map(|rest| rest.split('/').collect::<Vec<_>>())
    {
        Some(parts) => match parts.as_slice() {
            [""] => query.is_none(),
            ["", mind] => query.is_none() && minds_client::named(mind).is_ok(),
            ["", mind, "history" | "events"] => after && minds_client::named(mind).is_ok(),
            _ => false,
        },
        None => false,
    };
    if allowed {
        Ok(target.to_owned())
    } else {
        Err((403, "only a mind's status, history and events are watched"))
    }
}

/// Whether process `pid` runs and has not exited, by its state in `/proc/<pid>/stat`.
pub(crate) fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|at| stat[at + 1..].split_whitespace().next());
    !matches!(state, None | Some("Z" | "X"))
}

/// A short answer of the watch socket's own.
fn answer(stream: &mut UnixStream, code: u16, why: &str) {
    let body = serde_json::json!({"detail": why}).to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {code} {why}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
