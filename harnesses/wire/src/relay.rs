//! A relay: it passes each connection on to its server byte for byte, reads along to tell the exchanges apart, and
//! breaks those a rule takes.
//!
//! Each connection has two threads, one for each direction. Each reads what has come, records it, and writes the same
//! bytes on. Nothing is written from what was understood, but the `Host` an `https://` server needs.

use std::io::ErrorKind;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use rustls::ClientConfig;

use crate::frames::Frames;
use crate::hide::Hidden;
use crate::http::{Head, Messages, Step, with_host};
use crate::net::{End, Held, Latch, Stop};
use crate::record::{self, Act, Hold, Kind, Shared, State, Talk};

/// The most bytes read at once, in each direction of each connection.
const BUFFER: usize = 64 * 1024;
/// The most connections open at once. Past it more wait to be accepted.
pub(crate) const CONNECTIONS_MAX: usize = 500;
/// The open files those take, two sockets and two pipes each, and room for the rest.
const FILES: u64 = 6 * CONNECTIONS_MAX as u64 + 100;
/// How an exchange ends whose server reset the connection.
const RESET: &str = "the server reset the connection";
const STACK: usize = 512 * 1024;
/// How long what was passed on is given to arrive before a reset.
const ARRIVE: Duration = Duration::from_secs(10);

/// Where a relay passes its connections.
#[derive(Clone, Debug)]
pub(crate) struct Server {
    /// As it was given.
    pub(crate) url: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Whether what passes is taken to be HTTP/1.1 while it looks it.
    pub(crate) http: bool,
    /// The TLS it is spoken to with.
    pub(crate) tls: Option<Arc<ClientConfig>>,
}

impl Server {
    /// The `Host` its requests are given: an `https://` server is most often one of many at its address, told apart by
    /// that.
    fn name(&self) -> Option<String> {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let name = if self.port == 443 {
            host
        } else {
            format!("{host}:{}", self.port)
        };
        (self.tls.is_some() && self.http).then_some(name)
    }
}

/// A relay as its callers see it.
#[derive(Debug)]
pub(crate) struct Relay {
    pub(crate) port: u16,
    pub(crate) server: Server,
}

/// Starts a relay on `address` and `port`, 0 for one the system chooses.
pub(crate) fn listen(
    address: IpAddr,
    port: u16,
    server: Server,
    shared: &Arc<Shared>,
) -> std::io::Result<Arc<Relay>> {
    // As many files as the connections take, if the system lets it.
    let limit = getrlimit(Resource::Nofile);
    if limit.current.is_some_and(|now| now < FILES) {
        let wanted = limit.maximum.map_or(FILES, |most| most.min(FILES));
        let _ = setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(wanted),
                maximum: limit.maximum,
            },
        );
    }
    let listener = TcpListener::bind((address, port))?;
    let relay = Arc::new(Relay {
        port: listener.local_addr()?.port(),
        server,
    });
    let (taken, shared) = (Arc::clone(&relay), Arc::clone(shared));
    std::thread::Builder::new().spawn(move || accept(&listener, &taken, &shared))?;
    Ok(relay)
}

fn accept(listener: &TcpListener, relay: &Arc<Relay>, shared: &Arc<Shared>) {
    loop {
        shared.until(None, |state| {
            (state.links.len() < CONNECTIONS_MAX).then_some(())
        });
        let started = listener.accept().and_then(|(client, _)| {
            let link = shared.state().new_link();
            let (relay, all) = (Arc::clone(relay), Arc::clone(shared));
            let run = std::thread::Builder::new().stack_size(STACK);
            let run = run.spawn(move || {
                connection(client, link, &relay, &all);
                all.state().links.remove(&link);
                all.tell();
            });
            run.inspect_err(|_| drop(shared.state().links.remove(&link)))
        });
        if started.is_err() {
            // Out of files or threads: others will free some.
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// One connection, from its client's to its end.
fn connection(client: TcpStream, link: u64, relay: &Arc<Relay>, shared: &Arc<Shared>) {
    let Ok(client) = End::client(client) else {
        return;
    };
    let server = &relay.server;
    let (server, cut) = match End::server(&server.host, server.port, server.tls.as_ref())
        .and_then(|server| Ok((server, Latch::new()?)))
    {
        Ok(both) => both,
        Err(error) => {
            let mut state = shared.state();
            let x = state.open(
                link,
                format!(":{} connection", relay.port),
                Hidden::default(),
            );
            let id = x.id;
            state.end(id, format!("cannot connect to {}: {error}", server.url));
            drop(state);
            client.reset_on_close();
            return shared.tell();
        }
    };
    let conn = Arc::new(Conn {
        link,
        client,
        server,
        cut,
        relay: Arc::clone(relay),
        shared: Arc::clone(shared),
    });
    shared.state().link(link).conn = Arc::downgrade(&conn);
    if !relay.server.http && conn.raw("TCP", &[], true).is_err() {
        return conn.over();
    }
    std::thread::scope(|scope| {
        let up = std::thread::Builder::new().stack_size(STACK);
        if up.spawn_scoped(scope, || conn.up()).is_ok() {
            conn.down();
        }
    });
    conn.over();
}

/// Where the request direction is.
struct Up {
    messages: Messages,
    /// Whether the head under way is kept until it is whole, for a rule to see before the server does, and what of it
    /// has come.
    whole: bool,
    head: Vec<u8>,
    /// The exchange under way.
    exchange: Option<u64>,
    /// The rule that answers it in the server's place, and whether the connection closes after.
    answers: Option<(u64, Act, bool)>,
    /// Whether the connection is no longer HTTP/1.1, and its WebSocket frames if it has some.
    raw: bool,
    frames: Option<Frames>,
}

/// Where the answer direction is.
struct Down {
    messages: Messages,
    /// When the answer under way began.
    began: Instant,
    /// Whether it is one before the answer proper, as 100 is.
    interim: bool,
    frames: Option<Frames>,
}

/// What the next bytes of the answer direction come to.
#[derive(Default)]
struct Read {
    /// How many there are, and whether they pass.
    used: usize,
    pass: bool,
    /// An exchange they end.
    ends: Option<u64>,
    /// An exchange whose rule acts after them.
    acts: Option<u64>,
}

/// One relayed connection.
#[derive(Debug)]
pub(crate) struct Conn {
    link: u64,
    client: End,
    server: End,
    cut: Latch,
    relay: Arc<Relay>,
    shared: Arc<Shared>,
}

impl Conn {
    /// Passes on what the client sends.
    fn up(&self) {
        let mut up = Up {
            messages: Messages::new(true),
            whole: false,
            head: Vec::new(),
            exchange: None,
            answers: None,
            raw: false,
            frames: None,
        };
        let mut buffer = vec![0; BUFFER];
        loop {
            match self.client.read(&mut buffer, &self.cut) {
                Ok(0) => return self.client_closed(&up.head),
                Ok(read) => {
                    if self.requests(&mut up, &buffer[..read]).is_err() {
                        return;
                    }
                }
                Err(Stop::Cut) => return,
                Err(Stop::Failed(_)) => return self.client_gone("the client reset the connection"),
            }
        }
    }

    /// Records and passes on the bytes of requests.
    fn requests(&self, up: &mut Up, bytes: &[u8]) -> Result<(), Stop> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        loop {
            let rest = &bytes[at..];
            if up.messages.idle() && !up.raw && !rest.is_empty() {
                self.begin(up);
            }
            if up.raw {
                self.sent(up, rest);
                out.extend_from_slice(rest);
                break;
            }
            let (used, step) = up.messages.step(rest, u64::MAX);
            let piece = &rest[..used];
            at += used;
            let sends = up.answers.is_none();
            match step {
                Step::More if used == 0 => break,
                Step::More if up.whole => up.head.extend_from_slice(piece),
                Step::More => out.extend_from_slice(piece),
                Step::Head(head) => {
                    if !up.whole {
                        out.extend_from_slice(piece);
                    }
                    self.request(up, &head, &mut out)?;
                }
                Step::Body => {
                    self.sent(up, piece);
                    out.extend_from_slice(if sends { piece } else { &[] });
                }
                Step::Frame => out.extend_from_slice(if sends { piece } else { &[] }),
                Step::End => self.answered(up)?,
                // In a body: the rest belongs to its exchange, whatever it is.
                Step::Lost(begun) if begun.is_empty() => {
                    out.extend_from_slice(if sends { piece } else { &[] });
                    up.raw = true;
                    self.answered(up)?;
                }
                Step::Lost(begun) => {
                    let what = if begun.starts_with(b"PRI * HTTP/2") {
                        "HTTP/2"
                    } else {
                        "not HTTP/1.1"
                    };
                    if !up.whole {
                        out.extend_from_slice(piece);
                    }
                    self.pass(&mut out)?;
                    up.exchange = Some(self.raw(what, &begun, up.whole)?);
                    up.raw = true;
                    up.head.clear();
                    out.extend_from_slice(if up.whole { &begun } else { &[] });
                }
            }
        }
        self.pass(&mut out)
    }

    /// Readies `up` for what comes next: a request, or what the connection has changed to.
    fn begin(&self, up: &mut Up) {
        let mut state = self.shared.state();
        let raw = state.link(self.link).raw;
        // What follows a request to change protocol, before its answer, is not known to be HTTP/1.1 either.
        let last = up.exchange.and_then(|id| state.exchange(id));
        let changing = last.is_some_and(|x| x.upgrade && x.status.is_none());
        if raw.is_none() && !changing {
            up.whole = self.relay.server.tls.is_some() || state.armed(self.relay.port);
            return;
        }
        up.raw = true;
        up.exchange = raw.or(up.exchange);
        let x = up.exchange.and_then(|id| state.exchange(id));
        up.frames = x
            .filter(|x| x.talk.is_some())
            .map(|x| Frames::new(deflates(&x.answer.head)));
    }

    /// Records bytes of the client's.
    fn sent(&self, up: &mut Up, bytes: &[u8]) {
        let mut state = self.shared.state();
        let Some(x) = up.exchange.and_then(|id| state.exchange(id)) else {
            return;
        };
        x.request.add(bytes);
        if let (Some(frames), Some(talk)) = (&mut up.frames, &mut x.talk) {
            for message in frames.read(bytes) {
                talk.add(true, message);
            }
        }
    }

    /// Records a request, and has the rule that takes it, if one does, act on it. What goes on to the server joins
    /// `out`.
    fn request(&self, up: &mut Up, head: &Head, out: &mut Vec<u8>) -> Result<(), Stop> {
        up.messages.body(head.request_body());
        up.head.clear();
        let mut hidden = Hidden::default();
        let target = hidden.query(&head.target);
        let line = format!(":{} {} {target}", self.relay.port, head.method);
        let shown = hidden.head(&head.raw);
        let mut state = self.shared.state();
        let rule = if up.whole {
            state.pick(self.relay.port, &line, true)
        } else {
            None
        };
        let x = state.open(self.link, line, hidden);
        let id = x.id;
        x.method.clone_from(&head.method);
        x.request.head = shown;
        x.request.coding = head.value("content-encoding");
        x.upgrade = head.method == "CONNECT" || !head.value("upgrade").is_empty();
        x.due = rule.as_ref().and_then(|(_, act)| act.after);
        x.rule.clone_from(&rule);
        up.exchange = Some(id);
        state.link(self.link).pending.push_back(id);
        drop(state);
        self.shared.tell();
        if !up.whole {
            return Ok(());
        }
        if let Some((rule, act)) = rule
            && act.after.is_none()
            && act.kind != Kind::Lose
        {
            self.pass(out)?;
            if act.kind == Kind::Status {
                let waits = head.has("expect", "100-continue");
                let kept = !head.old || head.has("connection", "keep-alive");
                let close = waits || !kept || head.has("connection", "close");
                up.answers = Some((rule, act, close));
                // A client that waits to be asked for the body is told now, and not asked.
                return if waits { self.answered(up) } else { Ok(()) };
            }
            self.act(id, ARRIVE)?;
            self.gate()?;
        }
        match self.relay.server.name() {
            Some(host) => out.extend(with_host(&head.raw, &host)),
            None => out.extend_from_slice(&head.raw),
        }
        Ok(())
    }

    /// Records that the connection is no longer, or never was, HTTP/1.1, with `begun` what the client sent so far, and
    /// has a rule act on it if `whole` says none of that was passed on.
    fn raw(&self, what: &str, begun: &[u8], whole: bool) -> Result<u64, Stop> {
        let line = format!(":{} {what}", self.relay.port);
        let mut state = self.shared.state();
        let rule = if whole {
            state.pick(self.relay.port, &line, false)
        } else {
            None
        };
        let x = state.open(self.link, line, Hidden::default());
        let id = x.id;
        x.request.add(begun);
        x.due = rule.as_ref().and_then(|(_, act)| act.after);
        x.rule.clone_from(&rule);
        state.link(self.link).raw = Some(id);
        drop(state);
        self.shared.tell();
        if rule.is_some_and(|(_, act)| act.after.is_none()) {
            self.act(id, ARRIVE)?;
            self.gate()?;
        }
        Ok(id)
    }

    /// Sends `out` on to the server.
    fn pass(&self, out: &mut Vec<u8>) -> Result<(), Stop> {
        if out.is_empty() {
            return Ok(());
        }
        self.gate()?;
        if self.shared.state().link(self.link).closing {
            out.clear();
            return Ok(());
        }
        let sent = self.server.write(out, &self.cut);
        out.clear();
        if let Err(Stop::Failed(_)) = &sent {
            // What it sent before it went is still to be read, and the other thread will.
            self.shared.state().link(self.link).server = record::Server::Gone;
        }
        sent
    }

    /// Gives the client the answer of the rule that took the request that just ended, if one did, once those before it
    /// have theirs.
    fn answered(&self, up: &mut Up) -> Result<(), Stop> {
        let (Some((rule, act, close)), Some(id)) = (up.answers.take(), up.exchange) else {
            return Ok(());
        };
        self.shared.until(None, |state| {
            let next = state.link(self.link).pending.front() == Some(&id);
            let over = state.exchange(id).is_none_or(|x| x.ended.is_some());
            (next || over || self.cut.released()).then_some(())
        });
        let mut state = self.shared.state();
        if state.link(self.link).pending.front() != Some(&id) {
            return Err(Stop::Cut);
        }
        let (head, body) = &act.answer;
        let mut answer = head.clone();
        if close {
            answer.push_str("connection: close\r\n");
        }
        answer.push_str("\r\n");
        if let Some(x) = state.exchange(id) {
            x.answer.head = x.hidden.head(answer.as_bytes());
            x.status = act.status;
            x.first = Some(x.began.elapsed());
            if x.method != "HEAD" {
                x.answer.add(body.as_bytes());
                answer.push_str(body);
            }
        }
        drop(state);
        let written = self.client.write(answer.as_bytes(), &self.cut);
        if let Err(Stop::Failed(_)) = &written {
            self.client_gone("the client left");
        }
        written?;
        let mut state = self.shared.state();
        state.end(
            id,
            format!("answered by rule {rule}: the server never got it"),
        );
        state.link(self.link).pending.pop_front();
        drop(state);
        self.shared.tell();
        if close {
            self.close();
        }
        Ok(())
    }

    /// Passes back what the server sends.
    fn down(&self) {
        let mut down = Down {
            messages: Messages::new(false),
            began: Instant::now(),
            interim: false,
            frames: None,
        };
        let mut buffer = vec![0; BUFFER];
        loop {
            match self.server.read(&mut buffer, &self.cut) {
                Ok(0) => return self.server_closed(&down),
                Ok(read) => {
                    if self.answers(&mut down, &buffer[..read]).is_err() {
                        return;
                    }
                }
                Err(Stop::Cut) => return,
                Err(Stop::Failed(error)) if error.kind() == ErrorKind::ConnectionReset => {
                    return self.server_gone(RESET);
                }
                Err(Stop::Failed(error)) => {
                    return self
                        .server_gone(&format!("the connection to the server failed: {error}"));
                }
            }
        }
    }

    /// Records and passes back the bytes of answers.
    fn answers(&self, down: &mut Down, bytes: &[u8]) -> Result<(), Stop> {
        let mut at = 0;
        loop {
            self.gate()?;
            let mut state = self.shared.state();
            if state.link(self.link).closing {
                return Err(Stop::Cut);
            }
            let read = self.read(&mut state, down, &bytes[at..]);
            drop(state);
            let piece = &bytes[at..at + read.used];
            at += read.used;
            if read.pass && !piece.is_empty() {
                let written = self.client.write(piece, &self.cut);
                if let Err(Stop::Failed(_)) = &written {
                    self.client_gone("the client left");
                }
                written?;
            }
            if let Some(id) = read.ends {
                self.complete(id)?;
            }
            if let Some(id) = read.acts {
                self.act(id, ARRIVE)?;
            }
            if read.used == 0 && read.ends.is_none() && read.acts.is_none() {
                return Ok(());
            }
        }
    }

    /// Reads and records the front of `bytes`: up to an answer's end, or to where a rule acts.
    fn read(&self, state: &mut State, down: &mut Down, bytes: &[u8]) -> Read {
        let mut read = Read {
            pass: true,
            ..Read::default()
        };
        loop {
            let rest = &bytes[read.used..];
            let link = state.link(self.link);
            let (next, raw) = (link.pending.front().copied(), link.raw);
            let Some(id) = next else {
                if !rest.is_empty() {
                    let id = raw.unwrap_or_else(|| self.unasked(state));
                    read_raw(state, id, down, rest, &mut read);
                }
                return read;
            };
            if down.messages.idle() && !rest.is_empty() {
                down.began = Instant::now();
            }
            let Some(x) = state.exchange(id) else {
                read.used = bytes.len();
                return read;
            };
            let (used, step) = down.messages.step(rest, x.room());
            read.pass = !x.lost();
            read.used += used;
            match step {
                Step::More if used == 0 => return read,
                Step::More | Step::Frame => {}
                Step::Head(head) => {
                    down.messages.body(head.answer_body(&x.method));
                    down.interim = head.status < 200 && head.status != 101;
                    if down.interim {
                        continue;
                    }
                    x.status = Some(head.status);
                    x.first = Some(down.began.saturating_duration_since(x.began));
                    x.answer.head = x.hidden.head(&head.raw);
                    x.answer.coding = head.value("content-encoding");
                    let changed = head.status == 101
                        || x.method == "CONNECT" && (200..300).contains(&head.status);
                    if changed && head.value("upgrade") == "websocket" {
                        x.talk = Some(Talk::default());
                        down.frames = Some(Frames::new(deflates(&x.answer.head)));
                    }
                    let acts = x.room() == 0;
                    if changed {
                        self.change(state, down, id);
                    }
                    if acts {
                        read.acts = Some(id);
                        return read;
                    }
                }
                Step::Body => {
                    x.answer.add(&rest[..used]);
                    if x.room() == 0 {
                        read.acts = Some(id);
                        return read;
                    }
                }
                Step::End if down.interim => down.interim = false,
                Step::End => {
                    read.ends = Some(id);
                    return read;
                }
                Step::Lost(begun) => {
                    x.answer.add(if begun.is_empty() {
                        &rest[..used]
                    } else {
                        &begun
                    });
                    self.change(state, down, id);
                }
            }
        }
    }

    /// Makes the connection the exchange `id` for good: HTTP/1.1 ended with its answer.
    fn change(&self, state: &mut State, down: &mut Down, id: u64) {
        let link = state.link(self.link);
        link.raw = Some(id);
        link.pending.pop_front();
        down.messages = Messages::new(false);
    }

    /// Records bytes the server sent with no request to answer.
    fn unasked(&self, state: &mut State) -> u64 {
        let line = format!(":{} sent by the server unasked", self.relay.port);
        let id = state.open(self.link, line, Hidden::default()).id;
        state.link(self.link).raw = Some(id);
        id
    }

    /// Records that the answer of `id` has all been passed back, or kept back by a rule, which then resets.
    fn complete(&self, id: u64) -> Result<(), Stop> {
        let mut state = self.shared.state();
        if state.exchange(id).is_some_and(|x| x.lost()) {
            drop(state);
            return self.act(id, ARRIVE);
        }
        state.end(id, "complete");
        state.link(self.link).pending.pop_front();
        drop(state);
        self.shared.tell();
        Ok(())
    }

    /// Has the rule that took the exchange `id` act on it now. What was passed back is given `most` to arrive before a
    /// reset.
    pub(crate) fn act(&self, id: u64, most: Duration) -> Result<(), Stop> {
        let mut state = self.shared.state();
        let Some(x) = state.exchange(id) else {
            return Ok(());
        };
        x.due = None;
        let Some((rule, act)) = x.rule.clone() else {
            return Ok(());
        };
        let place = match act.after {
            Some(_) => format!("after {} B", x.answer.size),
            None => "before the server got it".to_owned(),
        };
        match act.kind {
            Kind::Hold => {
                let latch = Arc::new(Latch::new()?);
                x.held = act.ms.is_none();
                x.news |= x.held;
                let until = act.ms.map(|ms| Instant::now() + Duration::from_millis(ms));
                state.link(self.link).hold = Some(Hold {
                    exchange: id,
                    rule,
                    latch,
                    since: Instant::now(),
                    until,
                });
            }
            Kind::Close => {
                state.end(id, format!("closed by rule {rule} {place}"));
                drop(state);
                self.close();
                return Ok(());
            }
            Kind::Reset | Kind::Lose | Kind::Status | Kind::Pass => {
                let how = match act.kind {
                    Kind::Lose => format!("reset by rule {rule}, the answer kept from the client"),
                    _ => format!("reset by rule {rule} {place}"),
                };
                drop(state);
                self.client.arrive(most, &self.cut);
                self.shared.state().end(id, how);
                self.client.reset_on_close();
                self.server.reset_on_close();
                self.sever();
                return Err(Stop::Cut);
            }
        }
        drop(state);
        self.shared.tell();
        Ok(())
    }

    /// Waits while a rule holds the connection.
    fn gate(&self) -> Result<(), Stop> {
        loop {
            let Some(hold) = self.shared.state().link(self.link).hold.clone() else {
                return Ok(());
            };
            match self.client.hold(&hold.latch, hold.until, &self.cut) {
                Held::Cut => return Err(Stop::Cut),
                Held::Left => {
                    self.left(&hold);
                    return Err(Stop::Cut);
                }
                Held::Released | Held::Late => {
                    let mut state = self.shared.state();
                    let now = &mut state.link(self.link).hold;
                    if now
                        .as_ref()
                        .is_some_and(|now| Arc::ptr_eq(&now.latch, &hold.latch))
                    {
                        *now = None;
                    }
                    if let Some(x) = state.exchange(hold.exchange) {
                        x.held = false;
                    }
                    drop(state);
                    self.shared.tell();
                }
            }
        }
    }

    /// Ends the connection's threads.
    fn sever(&self) {
        self.cut.release();
        self.shared.tell();
    }

    /// Closes both sides, once all that was written has gone out. What still comes is dropped.
    fn close(&self) {
        self.shared.state().link(self.link).closing = true;
        self.client.finish(&self.cut);
        self.server.finish(&self.cut);
        self.shared.tell();
    }

    /// Records that every exchange still open ended so.
    fn end_all(&self, how: &str) {
        let mut state = self.shared.state();
        for id in state.open_on(self.link) {
            let passed = state.exchange(id).map_or(0, |x| x.answer.size);
            let after = if passed > 0 {
                format!("{how} after {passed} B")
            } else {
                how.trim_end_matches(',').to_owned()
            };
            state.end(id, after);
        }
    }

    /// The client left while it was held.
    fn left(&self, hold: &Hold) {
        let (rule, ms) = (hold.rule, hold.since.elapsed().as_millis());
        self.end_all(&format!("the client left, held {ms} ms by rule {rule},"));
        self.sever();
    }

    /// The client reset the connection, or took no more.
    fn client_gone(&self, how: &str) {
        self.end_all(how);
        self.server.reset_on_close();
        self.sever();
    }

    /// The client closed its side, `head` the part of a request it had sent that was not passed on.
    fn client_closed(&self, head: &[u8]) {
        let hold = self.shared.state().link(self.link).hold.clone();
        if let Some(hold) = hold
            && hold.until.is_none()
            && !hold.latch.released()
        {
            return self.left(&hold);
        }
        if self.pass(&mut head.to_vec()).is_err() || self.gate().is_err() {
            return;
        }
        let mut state = self.shared.state();
        let link = state.link(self.link);
        link.client_closed = true;
        let (closing, over, raw) = (link.closing, link.server != record::Server::Open, link.raw);
        if let Some(id) = raw.filter(|_| over) {
            closed(&mut state, id, "the server first");
        }
        drop(state);
        if closing {
            return self.sever();
        }
        self.server.finish(&self.cut);
        self.shared.tell();
    }

    /// The server closed its side.
    fn server_closed(&self, down: &Down) {
        if self.gate().is_err() {
            return;
        }
        // An answer a rule gives in the server's place needs no server.
        self.shared.until(None, |state| {
            let next = state.link(self.link).pending.front().copied();
            let next = next.and_then(|id| state.exchange(id)?.rule.clone());
            let own = next.is_some_and(|(_, act)| act.kind == Kind::Status);
            (!own || self.cut.released()).then_some(())
        });
        let mut state = self.shared.state();
        let link = state.link(self.link);
        if link.closing {
            return;
        }
        if link.server == record::Server::Gone {
            drop(state);
            return self.server_gone(RESET);
        }
        link.server = record::Server::Closed;
        let (raw, left, next) = (link.raw, link.client_closed, link.pending.front().copied());
        if let Some(id) = next.filter(|_| down.messages.to_close()) {
            drop(state);
            if self.complete(id).is_err() {
                return;
            }
            state = self.shared.state();
        }
        for id in std::mem::take(&mut state.link(self.link).pending) {
            let answered = state.exchange(id).is_some_and(|x| x.status.is_some());
            state.end(
                id,
                match (left, answered) {
                    (true, _) => "the client left",
                    (false, true) => "the server closed before its answer's end",
                    (false, false) => "the server closed without answering",
                },
            );
        }
        if let Some(id) = raw.filter(|_| left) {
            closed(&mut state, id, "the client first");
        }
        drop(state);
        self.shared.tell();
        self.client.finish(&self.cut);
        // A server that is gone answers what the client still sends with a reset, which is the client's to see.
        let reset = self.server.gone(&self.cut);
        if reset || self.shared.state().link(self.link).server == record::Server::Gone {
            self.server_gone(RESET);
        }
    }

    /// The server is gone, `how` says how, which the client is to see as a reset once it has all that came before.
    fn server_gone(&self, how: &str) {
        if self.gate().is_err() {
            return;
        }
        self.client.arrive(ARRIVE, &self.cut);
        self.end_all(how);
        self.client.reset_on_close();
        self.sever();
    }

    /// Both sides are done.
    fn over(&self) {
        let mut state = self.shared.state();
        for id in state.open_on(self.link) {
            closed(&mut state, id, "before it was answered");
        }
        drop(state);
        self.shared.tell();
    }
}

/// Records that the connection of `id` closed, and by whom: a WebSocket's close says so itself.
fn closed(state: &mut State, id: u64, how: &str) {
    let close = state
        .exchange(id)
        .and_then(|x| x.talk.as_ref()?.close.clone());
    state.end(
        id,
        match close {
            Some((true, why)) => format!("closed by the client: {why}"),
            Some((false, why)) => format!("closed by the server: {why}"),
            None => format!("closed, {how}"),
        },
    );
}

/// Reads bytes of a connection that is no longer, or never was, HTTP/1.1.
fn read_raw(state: &mut State, id: u64, down: &mut Down, bytes: &[u8], read: &mut Read) {
    let Some(x) = state.exchange(id) else {
        read.used += bytes.len();
        return;
    };
    let used = usize::try_from(x.room())
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    x.first.get_or_insert_with(|| x.began.elapsed());
    x.answer.add(&bytes[..used]);
    if let (Some(frames), Some(talk)) = (&mut down.frames, &mut x.talk) {
        for message in frames.read(&bytes[..used]) {
            talk.add(false, message);
        }
    }
    read.used += used;
    read.acts = (x.room() == 0).then_some(id);
}

/// Whether an answer's head agrees to compress a WebSocket's messages.
fn deflates(head: &str) -> bool {
    let mut lines = head.lines().map(str::to_ascii_lowercase);
    lines.any(|l| l.starts_with("sec-websocket-extensions:") && l.contains("permessage-deflate"))
}
