//! The two sockets of a relayed connection. Each is read and written by a thread of its own that blocks until there is
//! something to do, or until the connection is cut.

use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};

/// How long connecting to a server may take, its TLS handshake included.
const CONNECT: Duration = Duration::from_secs(30);
const DRAIN_LOOK: Duration = Duration::from_millis(2);

/// Why a read or write did not go on.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The connection was cut from this side.
    Cut,
    /// The other end is gone, or reset it.
    Failed(std::io::Error),
}

impl From<std::io::Error> for Stop {
    fn from(error: std::io::Error) -> Stop {
        Stop::Failed(error)
    }
}

/// Locks `mutex`, whatever a thread that panicked left in it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Something many threads wait on, with their sockets, until it is let go.
#[derive(Debug)]
pub(crate) struct Latch {
    hold: Mutex<Option<PipeWriter>>,
    watched: PipeReader,
}

impl Latch {
    pub(crate) fn new() -> std::io::Result<Latch> {
        let (watched, hold) = std::io::pipe()?;
        Ok(Latch {
            hold: Mutex::new(Some(hold)),
            watched,
        })
    }

    /// Lets go every thread that waits on it, now or later.
    pub(crate) fn release(&self) {
        lock(&self.hold).take();
    }

    /// Whether it was let go.
    pub(crate) fn released(&self) -> bool {
        lock(&self.hold).is_none()
    }

    /// What `poll` watches to see it let go.
    fn watch(&self) -> PollFd<'_> {
        PollFd::new(&self.watched, PollFlags::IN)
    }
}

/// Waits for `fds`, until `deadline` at most: which have something, none once it has passed.
fn waits<const N: usize>(
    mut fds: [PollFd<'_>; N],
    deadline: Option<Instant>,
) -> std::io::Result<[PollFlags; N]> {
    loop {
        let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        let left = left.and_then(|left| Timespec::try_from(left).ok());
        match poll(&mut fds, left.as_ref()) {
            Ok(_) => return Ok(fds.each_ref().map(PollFd::revents)),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// How a hold ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Held {
    Released,
    Late,
    /// The client closed its side.
    Left,
    Cut,
}

/// One end of a relayed connection.
#[derive(Debug)]
pub(crate) struct End {
    tcp: TcpStream,
    tls: Option<Tls>,
}

#[derive(Debug)]
struct Tls {
    session: Mutex<ClientConnection>,
    /// Held while what the session encrypted goes out, so that records leave in the order they were made.
    out: Mutex<()>,
}

impl End {
    /// The client's end, just accepted.
    pub(crate) fn client(tcp: TcpStream) -> std::io::Result<End> {
        tcp.set_nodelay(true)?;
        tcp.set_nonblocking(true)?;
        Ok(End { tcp, tls: None })
    }

    /// Connects to the server at `host` and `port`, with TLS if given its configuration.
    pub(crate) fn server(
        host: &str,
        port: u16,
        tls: Option<&Arc<ClientConfig>>,
    ) -> std::io::Result<End> {
        let deadline = Instant::now() + CONNECT;
        let mut last = std::io::Error::new(ErrorKind::NotFound, "its name has no address");
        let mut tcp = None;
        for address in (host, port).to_socket_addrs()? {
            let left = deadline.saturating_duration_since(Instant::now());
            match TcpStream::connect_timeout(&address, left.max(Duration::from_millis(1))) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last = error,
            }
        }
        let mut tcp = tcp.ok_or(last)?;
        tcp.set_nodelay(true)?;
        let tls = match tls {
            None => None,
            Some(config) => {
                let name = ServerName::try_from(host.to_owned()).map_err(std::io::Error::other)?;
                let mut session = ClientConnection::new(Arc::clone(config), name)
                    .map_err(std::io::Error::other)?;
                let left = deadline.saturating_duration_since(Instant::now());
                tcp.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
                while session.is_handshaking() {
                    session.complete_io(&mut tcp)?;
                }
                session.set_buffer_limit(None);
                Some(Tls {
                    session: Mutex::new(session),
                    out: Mutex::new(()),
                })
            }
        };
        tcp.set_nonblocking(true)?;
        Ok(End { tcp, tls })
    }

    /// Reads what has come, waiting for it; 0 once the other end has closed its side.
    pub(crate) fn read(&self, buffer: &mut [u8], cut: &Latch) -> Result<usize, Stop> {
        let Some(tls) = &self.tls else {
            return self.receive(buffer, cut);
        };
        let mut sealed = [0u8; 16 * 1024];
        loop {
            {
                let mut session = lock(&tls.session);
                match session.reader().read(buffer) {
                    Ok(read) => return Ok(read),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    // A server that closed without TLS's own goodbye, as many do.
                    Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(0),
                    Err(error) => return Err(error.into()),
                }
            }
            let read = self.receive(&mut sealed, cut)?;
            let mut rest = &sealed[..read];
            let mut session = lock(&tls.session);
            loop {
                session.read_tls(&mut rest)?;
                session
                    .process_new_packets()
                    .map_err(std::io::Error::other)?;
                if rest.is_empty() {
                    break;
                }
            }
            let answers = session.wants_write();
            drop(session);
            // Whoever writes meanwhile sends the session's answer with its own.
            if answers && let Ok(_out) = tls.out.try_lock() {
                self.flush(tls, cut)?;
            }
        }
    }

    fn receive(&self, buffer: &mut [u8], cut: &Latch) -> Result<usize, Stop> {
        loop {
            let ready = waits([PollFd::new(&self.tcp, PollFlags::IN), cut.watch()], None)?;
            if !ready[1].is_empty() {
                return Err(Stop::Cut);
            }
            match (&self.tcp).read(buffer) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                read => return Ok(read?),
            }
        }
    }

    /// Writes all of `bytes`, waiting for room.
    pub(crate) fn write(&self, bytes: &[u8], cut: &Latch) -> Result<(), Stop> {
        let Some(tls) = &self.tls else {
            return self.send(bytes, cut);
        };
        let _out = lock(&tls.out);
        lock(&tls.session).writer().write_all(bytes)?;
        self.flush(tls, cut)
    }

    /// Sends what the session has encrypted. Its caller holds `out`.
    fn flush(&self, tls: &Tls, cut: &Latch) -> Result<(), Stop> {
        let mut sealed = Vec::new();
        {
            let mut session = lock(&tls.session);
            while session.wants_write() {
                session.write_tls(&mut sealed)?;
            }
        }
        self.send(&sealed, cut)
    }

    fn send(&self, mut bytes: &[u8], cut: &Latch) -> Result<(), Stop> {
        while !bytes.is_empty() {
            match (&self.tcp).write(bytes) {
                Ok(sent) => bytes = &bytes[sent..],
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let fds = [PollFd::new(&self.tcp, PollFlags::OUT), cut.watch()];
                    if !waits(fds, None)?[1].is_empty() {
                        return Err(Stop::Cut);
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Closes this side: the other end reads to the end of what was written, and may still write.
    pub(crate) fn finish(&self, cut: &Latch) {
        if let Some(tls) = &self.tls {
            let _out = lock(&tls.out);
            lock(&tls.session).send_close_notify();
            let _ = self.flush(tls, cut);
        }
        let _ = self.tcp.shutdown(Shutdown::Write);
    }

    /// Has the socket's close, once nothing uses it, be a reset, which drops what has not arrived.
    pub(crate) fn reset_on_close(&self) {
        let _ = rustix::net::sockopt::set_socket_linger(&self.tcp, Some(Duration::ZERO));
    }

    /// Waits, for `most`, until all that was written has arrived at the other end, so that a reset takes none of it
    /// back.
    pub(crate) fn arrive(&self, most: Duration, cut: &Latch) {
        let deadline = Instant::now() + most;
        while !cut.released() && Instant::now() < deadline && self.unsent() {
            std::thread::sleep(DRAIN_LOOK);
        }
    }

    /// Whether the kernel holds bytes the other end has not acknowledged, as `/proc/net/tcp` has it: nothing tells of
    /// their arrival, and the call that asks needs `unsafe`.
    fn unsent(&self) -> bool {
        let (Ok(here), Ok(there)) = (self.tcp.local_addr(), self.tcp.peer_addr()) else {
            return false;
        };
        let table = if here.is_ipv4() {
            "/proc/net/tcp"
        } else {
            "/proc/net/tcp6"
        };
        let Ok(table) = std::fs::read_to_string(table) else {
            return false;
        };
        let (here, there) = (kernel(here), kernel(there));
        table.lines().any(|line| {
            let mut fields = line.split_whitespace().skip(1);
            fields.next() == Some(&here)
                && fields.next() == Some(&there)
                // Its state, then what it has to send and to read.
                && fields.nth(1).is_some_and(|queues| !queues.starts_with("00000000:"))
        })
    }

    /// Waits, once the other end has closed its side, until it is gone: whether it went with a reset.
    pub(crate) fn gone(&self, cut: &Latch) -> bool {
        let fds = [PollFd::new(&self.tcp, PollFlags::empty()), cut.watch()];
        waits(fds, None).is_ok_and(|ready| ready[0].contains(PollFlags::ERR))
    }

    /// Waits until `latch` is let go, `until` passes or the connection is cut; with no `until`, the client's leaving
    /// ends it too.
    pub(crate) fn hold(&self, latch: &Latch, until: Option<Instant>, cut: &Latch) -> Held {
        // Without a flag asked for, a socket still tells of an error or a full hang-up.
        let client = PollFd::new(&self.tcp, PollFlags::RDHUP);
        let ready = if until.is_some() {
            waits([cut.watch(), latch.watch()], until)
                .map(|[cut, latch]| [cut, latch, PollFlags::empty()])
        } else {
            waits([cut.watch(), latch.watch(), client], None)
        };
        match ready {
            Ok([cut, _, _]) if !cut.is_empty() => Held::Cut,
            Ok([_, latch, _]) if !latch.is_empty() => Held::Released,
            Ok([_, _, client]) if !client.is_empty() => Held::Left,
            Ok(_) => Held::Late,
            Err(_) => Held::Cut,
        }
    }
}

/// An address as `/proc/net/tcp` writes it: each 32 bits in the machine's order, and the port, in hex.
fn kernel(address: SocketAddr) -> String {
    let octets = match address {
        SocketAddr::V4(v4) => v4.ip().octets().to_vec(),
        SocketAddr::V6(v6) => v6.ip().octets().to_vec(),
    };
    let words = octets.chunks_exact(4).map(|word| {
        let word = <[u8; 4]>::try_from(word).unwrap_or_default();
        format!("{:08X}", u32::from_ne_bytes(word))
    });
    format!("{}:{:04X}", words.collect::<String>(), address.port())
}

/// The TLS a relay speaks to an `https://` server: the system's certificates, or those `SSL_CERT_FILE` names, and
/// HTTP/1.1, as its clients do.
pub(crate) fn tls() -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    let found = rustls_native_certs::load_native_certs();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        let why = found.errors.first().map(|e| format!(": {e}"));
        return Err(format!(
            "no certificates to check an https:// server by were found{}; SSL_CERT_FILE may name some",
            why.unwrap_or_default()
        ));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS cannot be set up: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}
