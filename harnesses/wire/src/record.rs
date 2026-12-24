//! What passed and what is to break: the exchanges, the rules, and the state of each open connection.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use harness_kit::reply::clip;

use crate::frames::Message;
use crate::hide::Hidden;
use crate::net::{Latch, lock};
use crate::relay::Conn;

/// The most exchanges kept. Past it the oldest that has ended goes.
const EXCHANGES_MAX: usize = 1000;
/// The most requests of one connection that wait for their answers and are still followed.
const PENDING_MAX: usize = 100;
/// The most bytes of an exchange's line kept.
const LINE_MAX: usize = 2000;
/// The most bytes of one body kept, from its start, and of one WebSocket's messages, from its end.
pub(crate) const BODY_MAX: usize = 256 * 1024;
/// The most bytes of all heads, bodies and messages kept. Past it the oldest exchanges lose theirs.
const KEPT_MAX: usize = 64 * 1024 * 1024;

/// What a rule does to an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Resets both sides.
    Reset,
    /// Closes both sides as an orderly end.
    Close,
    /// Lets the server answer, and resets with none of it passed on.
    Lose,
    /// Answers in the server's place.
    Status,
    /// Lets nothing pass, either way.
    Hold,
    /// Leaves it be, so that no rule after this one takes it.
    Pass,
}

/// What a rule does, and when.
#[derive(Clone, Debug)]
pub(crate) struct Act {
    pub(crate) kind: Kind,
    /// Once this much of the answer's body has passed; when the request comes, if none.
    pub(crate) after: Option<u64>,
    /// How long a hold lasts; until it is cleared or the client leaves, if none.
    pub(crate) ms: Option<u64>,
    /// The answer given in the server's place: its status, its head but for the empty line that ends it, and its body.
    pub(crate) status: Option<u16>,
    pub(crate) answer: (String, String),
}

/// A rule, and how often it was used.
#[derive(Clone, Debug)]
pub(crate) struct Rule {
    pub(crate) id: u64,
    /// The port of the relay it was set on.
    pub(crate) port: u16,
    pub(crate) act: Act,
    /// What an exchange's method and target hold.
    pub(crate) matches: Option<String>,
    /// How many exchanges it takes, and how many it has.
    pub(crate) times: u64,
    pub(crate) taken: u64,
}

impl Rule {
    pub(crate) fn live(&self) -> bool {
        self.taken < self.times
    }
}

/// One direction of an exchange.
#[derive(Debug, Default)]
pub(crate) struct Side {
    /// The head as shown, its credentials hidden.
    pub(crate) head: String,
    /// The body's `content-encoding`.
    pub(crate) coding: String,
    /// The body's first bytes, without the framing of its chunks.
    pub(crate) body: Vec<u8>,
    /// All its bytes.
    pub(crate) size: u64,
    /// Whether they were not read as HTTP, and may hold a head.
    pub(crate) loose: bool,
    /// Whether what was kept is kept no longer.
    pub(crate) dropped: bool,
}

impl Side {
    /// Adds the next bytes of the body.
    pub(crate) fn add(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        if !self.dropped {
            let room = (BODY_MAX - self.body.len()).min(bytes.len());
            self.body.extend_from_slice(&bytes[..room]);
        }
    }

    /// Counts bytes of which the messages are kept instead.
    pub(crate) fn count(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
    }

    /// Whether all of its body is kept.
    pub(crate) fn whole(&self) -> bool {
        self.size == self.body.len() as u64
    }

    fn drop(&mut self) {
        self.dropped = true;
        self.body = Vec::new();
        self.head = String::new();
    }
}

/// A WebSocket's messages.
#[derive(Debug, Default)]
pub(crate) struct Talk {
    /// The latest: when each came, whether the client sent it, and it.
    pub(crate) messages: VecDeque<(Instant, bool, Message)>,
    /// How many each side sent, those no longer kept included: the client's, then the server's.
    pub(crate) sent: u64,
    pub(crate) got: u64,
    kept: usize,
    /// The first close: whether the client sent it, and its code and reason.
    pub(crate) close: Option<(bool, String)>,
}

impl Talk {
    pub(crate) fn add(&mut self, client: bool, message: Message) {
        let count = if client {
            &mut self.sent
        } else {
            &mut self.got
        };
        *count += 1;
        if message.kind == "close" && self.close.is_none() {
            self.close = Some((client, close(&message)));
        }
        self.kept += weight(&message);
        self.messages.push_back((Instant::now(), client, message));
        while self.kept > BODY_MAX
            && let Some((_, _, old)) = self.messages.pop_front()
        {
            self.kept -= weight(&old);
        }
    }
}

fn weight(message: &Message) -> usize {
    64 + message.start.as_ref().map_or(0, Vec::len)
}

/// A close message's code and reason.
pub(crate) fn close(message: &Message) -> String {
    match message.start.as_deref() {
        Some([high, low, reason @ ..]) => {
            let code = u16::from_be_bytes([*high, *low]);
            let reason = String::from_utf8_lossy(reason);
            if reason.is_empty() {
                code.to_string()
            } else {
                format!("{code} {reason:?}")
            }
        }
        _ => "no code".to_owned(),
    }
}

/// One request and its answer, or one connection of bytes that are no HTTP/1.1.
#[derive(Debug)]
pub(crate) struct Exchange {
    pub(crate) id: u64,
    pub(crate) link: u64,
    /// What it is: `:PORT METHOD TARGET`, its credentials hidden.
    pub(crate) line: String,
    pub(crate) method: String,
    pub(crate) at: SystemTime,
    pub(crate) began: Instant,
    pub(crate) request: Side,
    pub(crate) answer: Side,
    pub(crate) status: Option<u16>,
    /// Whether the client asked to change protocol.
    pub(crate) upgrade: bool,
    /// How long until the answer's first byte.
    pub(crate) first: Option<Duration>,
    /// How it will have ended once all of the answer has passed.
    pub(crate) whole: &'static str,
    pub(crate) talk: Option<Talk>,
    /// The rule that took it, and what it does.
    pub(crate) rule: Option<(u64, Act)>,
    /// How much of the answer passes before the rule acts, while it has not.
    pub(crate) due: Option<u64>,
    /// Whether it is held until told otherwise.
    pub(crate) held: bool,
    /// How long it took, and how it ended.
    pub(crate) ended: Option<(Duration, String)>,
    /// Whether it has ended or been held since it was last shown.
    pub(crate) news: bool,
    /// How many of its messages have been shown; none if it never was itself.
    pub(crate) seen: Option<u64>,
    pub(crate) hidden: Hidden,
}

impl Exchange {
    /// Its `request` or its `response`.
    pub(crate) fn side(&self, name: &str) -> &Side {
        if name == "request" {
            &self.request
        } else {
            &self.answer
        }
    }

    /// Whether its rule keeps the answer from the client.
    pub(crate) fn lost(&self) -> bool {
        matches!(&self.rule, Some((_, act)) if act.kind == Kind::Lose)
    }

    /// How many more bytes of the answer may pass before its rule acts.
    pub(crate) fn room(&self) -> u64 {
        self.due
            .map_or(u64::MAX, |due| due.saturating_sub(self.answer.size))
    }

    fn weight(&self) -> usize {
        let side = |side: &Side| side.body.len() + side.head.len();
        side(&self.request)
            + side(&self.answer)
            + self.line.len()
            + self.hidden.weight()
            + self.talk.as_ref().map_or(0, |talk| talk.kept)
    }
}

/// A hold on a connection.
#[derive(Clone, Debug)]
pub(crate) struct Hold {
    pub(crate) exchange: u64,
    pub(crate) rule: u64,
    pub(crate) latch: Arc<Latch>,
    pub(crate) since: Instant,
    pub(crate) until: Option<Instant>,
}

/// What is known of an open connection.
#[derive(Debug, Default)]
pub(crate) struct Link {
    pub(crate) conn: Weak<Conn>,
    /// The exchanges whose answers are to come, in order.
    pub(crate) pending: VecDeque<u64>,
    /// The exchange the connection has become, once it is no longer HTTP/1.1.
    pub(crate) raw: Option<u64>,
    pub(crate) hold: Option<Hold>,
    /// Whether a rule closed it: what still comes is dropped.
    pub(crate) closing: bool,
    /// Whether the client has closed its side.
    pub(crate) client_closed: bool,
    pub(crate) server: Server,
}

/// What a connection's server has done with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Server {
    #[default]
    Open,
    /// It closed its side.
    Closed,
    /// It took no more: it reset the connection.
    Gone,
}

/// All a session remembers.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub(crate) exchanges: VecDeque<Exchange>,
    pub(crate) rules: Vec<Rule>,
    pub(crate) links: HashMap<u64, Link>,
    exchange_ids: u64,
    rule_ids: u64,
    link_ids: u64,
}

impl State {
    pub(crate) fn exchange(&mut self, id: u64) -> Option<&mut Exchange> {
        // The oldest go, so the rest stay in order.
        let at = self.exchanges.binary_search_by_key(&id, |x| x.id).ok()?;
        self.exchanges.get_mut(at)
    }

    pub(crate) fn link(&mut self, id: u64) -> &mut Link {
        self.links.entry(id).or_default()
    }

    pub(crate) fn new_link(&mut self) -> u64 {
        self.link_ids += 1;
        self.links.insert(self.link_ids, Link::default());
        self.link_ids
    }

    /// Records the start of an exchange on the connection `on`.
    pub(crate) fn open(&mut self, on: u64, line: &str, hidden: Hidden) -> &mut Exchange {
        self.exchange_ids += 1;
        if self.exchanges.len() >= EXCHANGES_MAX
            && let Some(at) = self.exchanges.iter().position(|x| x.ended.is_some())
        {
            self.exchanges.remove(at);
        }
        self.exchanges.push_back(Exchange {
            id: self.exchange_ids,
            link: on,
            line: clip(line, LINE_MAX).to_owned(),
            method: String::new(),
            at: SystemTime::now(),
            began: Instant::now(),
            request: Side::default(),
            answer: Side::default(),
            status: None,
            upgrade: false,
            first: None,
            whole: "complete",
            talk: None,
            rule: None,
            due: None,
            held: false,
            ended: None,
            news: false,
            seen: None,
            hidden,
        });
        let last = self.exchanges.len() - 1;
        &mut self.exchanges[last]
    }

    /// Keeps what is kept within its bound.
    pub(crate) fn trim(&mut self) {
        let mut kept: usize = self.exchanges.iter().map(Exchange::weight).sum();
        for old in &mut self.exchanges {
            if kept <= KEPT_MAX {
                break;
            }
            kept -= old.weight();
            old.request.drop();
            old.answer.drop();
            if let Some(talk) = &mut old.talk {
                talk.messages.clear();
                talk.kept = 0;
            }
            // What may still come may repeat them.
            if old.ended.is_some() {
                old.hidden = Hidden::default();
            }
            kept += old.weight();
        }
    }

    /// Whether another request on the connection `on` is too many to follow: so many wait for their answers there, or
    /// everywhere.
    pub(crate) fn crowded(&mut self, on: u64) -> bool {
        let all = self.exchanges.len() >= EXCHANGES_MAX;
        self.link(on).pending.len() >= PENDING_MAX
            || all && self.exchanges.iter().all(|x| x.ended.is_none())
    }

    /// The rule that takes an exchange on the relay at `port` that is `text`: the first set there that has uses
    /// left. One that answers in the server's place, or loses an answer, takes only HTTP/1.1, which `http` says it is.
    pub(crate) fn pick(&mut self, port: u16, text: &str, http: bool) -> Option<(u64, Act)> {
        let rule = self.rules.iter_mut().find(|rule| {
            let fits = http || !matches!(rule.act.kind, Kind::Status | Kind::Lose);
            let matches = rule.matches.as_ref().is_none_or(|m| text.contains(m));
            rule.port == port && fits && matches && rule.live()
        })?;
        rule.taken += 1;
        (rule.act.kind != Kind::Pass).then(|| (rule.id, rule.act.clone()))
    }

    /// Whether a rule may yet take an exchange on the relay at `port`.
    pub(crate) fn armed(&self, port: u16) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.port == port && rule.live())
    }

    pub(crate) fn add_rule(&mut self, mut rule: Rule) -> u64 {
        self.rule_ids += 1;
        rule.id = self.rule_ids;
        self.rules.push(rule);
        self.rule_ids
    }

    /// Removes the rules of the relay at `port`, and calls off what they were yet to break. What they hold is held until
    /// the latches given are released, so that a new rule may take a hold over with nothing passing between.
    pub(crate) fn drop_rules(&mut self, port: u16) -> Vec<Arc<Latch>> {
        let of = self.rules.iter().filter(|rule| rule.port == port);
        let gone: Vec<u64> = of.map(|rule| rule.id).collect();
        self.rules.retain(|rule| rule.port != port);
        for x in &mut self.exchanges {
            if x.rule.as_ref().is_some_and(|(rule, _)| gone.contains(rule)) {
                x.due = None;
                x.held = false;
                if x.lost() && x.status.is_none() {
                    x.rule = None;
                }
            }
        }
        let holds = self.links.values().filter_map(|link| link.hold.as_ref());
        holds
            .filter(|hold| gone.contains(&hold.rule))
            .map(|hold| Arc::clone(&hold.latch))
            .collect()
    }

    /// Records how the exchange `id` ended, unless it has.
    pub(crate) fn end(&mut self, id: u64, how: impl Into<String>) {
        if let Some(x) = self.exchange(id)
            && x.ended.is_none()
        {
            let mut how = how.into();
            if let (Some(due), Some((rule, _))) = (x.due, &x.rule) {
                let _ = write!(how, "; rule {rule} did not act, as {due} B never passed");
                x.rule = None;
            }
            x.ended = Some((x.began.elapsed(), how));
            x.held = false;
            x.due = None;
            x.news = true;
            let on = x.link;
            if let Some(link) = self.links.get_mut(&on) {
                link.pending.retain(|&other| other != id);
            }
        }
    }

    /// Every exchange of `link` that has not ended.
    pub(crate) fn open_on(&self, link: u64) -> Vec<u64> {
        let open = self
            .exchanges
            .iter()
            .filter(|x| x.link == link && x.ended.is_none());
        open.map(|x| x.id).collect()
    }
}

/// The state, and word of its changes.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Wakes whoever waits on a change.
    pub(crate) fn tell(&self) {
        self.changed.notify_all();
    }

    /// Waits until `done` gives something, or `deadline` passes.
    pub(crate) fn until<T>(
        &self,
        deadline: Option<Instant>,
        mut done: impl FnMut(&mut State) -> Option<T>,
    ) -> Option<T> {
        let mut state = self.state();
        loop {
            if let Some(found) = done(&mut state) {
                return Some(found);
            }
            state = match deadline {
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(at) => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    let waited = self.changed.wait_timeout(state, left);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }
}
