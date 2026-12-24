//! wire-harness: the wire between two programs, behind the harness contract (`harness-kit`'s `HARNESS.md`). A relay
//! stands in front of a server, records each exchange that passes, and breaks the ones a rule takes. With no rule, what
//! passes is what was sent.

#![forbid(unsafe_code)]

mod frames;
mod hide;
mod http;
mod inflate;
mod net;
mod record;
mod relay;
mod view;

use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_kit::spec::Kind;
use harness_kit::{ACTION_MAX_MS, Args, Field, Harness, Reason, Reply, Sessions, Spec};
use rustls::ClientConfig;
use serde_json::json;

use crate::record::{Act, Exchange, Kind as Does, Rule, Shared, State};
use crate::relay::{Relay, Server};

/// Where relays listen unless the policy says.
const LISTEN: &str = "127.0.0.1";
/// The most relays, and rules on each.
const RELAYS_MAX: usize = 16;
const RULES_MAX: usize = 32;
/// How long `show` waits unless told, in ms.
const WAIT_MS: u64 = 30_000;
/// The most exchanges shown at once.
const SHOWN_MAX: usize = 50;
/// About the most bytes shown at once: past it an exchange is its line alone.
const VIEW_MAX: usize = 12_000;
/// About the most bytes of bodies shown at once, of each direction.
const BODIES: usize = 2500;
/// The most of a rule's counts, bytes and ids.
const MANY: u64 = 1_000_000_000;
/// How long what has passed is given to arrive before a reset made at once.
const ARRIVE: Duration = Duration::from_secs(1);

/// The harness: its relays, and what they share.
pub struct Wire {
    shared: Arc<Shared>,
    relays: Vec<Arc<Relay>>,
    /// The policy: the address relays listen on, and the servers they may stand in front of, any if none are named.
    listen: String,
    to: Vec<String>,
    tls: Option<Arc<ClientConfig>>,
}

impl Harness for Wire {
    const NAME: &'static str = "wire-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "The wire between two programs: a relay in front of a server that records each \
exchange, HTTP, streams and WebSockets, and breaks the ones you choose, to see what a service really sent and what its \
client does when the network fails.";
    const STOPS: &'static str =
        "End every relay and the connections through them. The record is gone.";

    fn commands() -> Vec<Spec> {
        vec![
            Spec::new(
                "relay",
                "Stand in front of a server, pass on and record what goes each way, and break what the rules say. Point the \
                 client at the relay. Call it again to change its rules. Shows what is new, as show does.",
            )
            .field(
                Field::line("to", "http://HOST:PORT, https://HOST, or tcp://HOST:PORT if not HTTP.", 1, 300)
                    .required(),
            )
            .field(Field::int("listen", "Port to listen on; a free one if not given.", 1, 65_535))
            .field(Field {
                name: "rules",
                about: "In place of the relay's rules; what those held goes on. Each new exchange (a request and its \
                        response) is taken by the first rule that matches and has times left, so a list is a script: \
                        reset one, pass one, answer two with 529.",
                kind: Kind::Objects { min: 0, max: RULES_MAX, fields: rule_spec().fields },
                required: false,
            })
            .operand("to"),
            Spec::new(
                "show",
                "Show each exchange not shown yet, with heads (credentials hidden), bodies and times, and what is new in \
                 those still open.",
            )
            .field(Field::int(
                "wait",
                "Wait first until this many more have ended or are held.",
                1,
                200,
            ))
            .field(Field::int("timeout_ms", "Longest wait; 30000 if not given.", 0, ACTION_MAX_MS))
            .field(Field::int("exchange", "Only this one, shown before or not.", 1, MANY))
            .field(Field::choice("part", "More of this body of it.", &["request", "response"]))
            .field(Field::int("from", "Byte of the part, or WebSocket message, to start at.", 0, MANY))
            .operand("exchange"),
        ]
    }

    fn policy_spec() -> Spec {
        Spec::new("policy", "Where relays may listen, and connect.")
            .field(Field::line(
                "listen",
                "The IP address every relay listens on, such as 0.0.0.0 for other machines to reach; 127.0.0.1 if not \
                 given.",
                1,
                64,
            ))
            .field(Field::texts(
                "to",
                "The servers a relay may stand in front of, each HOST, for any port, or HOST:PORT, as `to` names them; \
                 any if not given.",
                64,
                (1, 300),
            ))
    }

    // Each daemon has relays and a record of its own.
    fn sessions(_: &Args) -> Sessions {
        Sessions::Independent
    }

    fn open(_: &Path, policy: &Args) -> Result<Wire, String> {
        Ok(Wire {
            shared: Arc::default(),
            relays: Vec::new(),
            listen: policy.text("listen").unwrap_or(LISTEN).to_owned(),
            // An IPv6 address as a URL has it, in brackets, or without.
            to: policy
                .texts("to")
                .into_iter()
                .map(|to| to.to_ascii_lowercase().replace(['[', ']'], ""))
                .collect(),
            tls: None,
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let done = match command {
            "relay" => self.relay(args),
            "show" => self.show(args),
            other => Err(format!("no command {other:?}")),
        };
        done.unwrap_or_else(Reply::refused)
    }

    fn stop(&mut self) -> Reply {
        // The sockets close with the process.
        Reply::new(Reason::Done, "the relays have ended")
    }
}

impl Wire {
    fn relay(&mut self, args: &Args) -> Result<Reply, String> {
        let to = args.text("to").unwrap_or_default();
        let (mut server, tls) = server(to)?;
        let rules = rules(args)?;
        let listen = args.int("listen").and_then(|port| u16::try_from(port).ok());
        let stands = |relay: &&Arc<Relay>| listen.is_none_or(|port| port == relay.port);
        let mut same = (self.relays.iter()).filter(|relay| relay.server.is(&server, tls));
        if let Some(relay) = same.find(stands).cloned() {
            return self.set(&relay, rules);
        }
        let (host, port) = (server.host.as_str(), server.port);
        let named = format!("{host}:{port}");
        if !self.to.is_empty() && !self.to.iter().any(|to| to == host || *to == named) {
            return Err(format!(
                "the policy lets relays stand in front of {}, not {named}",
                self.to.join(", ")
            ));
        }
        let address: IpAddr = (self.listen.parse())
            .map_err(|_| format!("the policy's listen, {:?}, is no IP address", self.listen))?;
        if let Some(relay) = self.relays.iter().find(|relay| Some(relay.port) == listen) {
            return Err(format!(
                "port {} already relays to {}",
                relay.port, relay.server.url
            ));
        }
        if Some(port) == listen && matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Err(
                "a relay cannot stand in front of itself: listen on another port than the server's"
                    .to_owned(),
            );
        }
        if self.relays.len() >= RELAYS_MAX {
            return Err(format!("a session has at most {RELAYS_MAX} relays"));
        }
        if tls {
            if self.tls.is_none() {
                self.tls = Some(net::tls()?);
            }
            server.tls.clone_from(&self.tls);
        }
        // Checked before anything listens, so that a refusal does nothing.
        self.breakable(None, rules.as_deref())?;
        match relay::listen(address, listen.unwrap_or(0), server, &self.shared) {
            Ok(relay) => {
                self.relays.push(Arc::clone(&relay));
                self.set(&relay, rules)
            }
            Err(error) => Ok(Reply::error(format!(
                "cannot listen on {address} port {}: {error}",
                listen.unwrap_or(0)
            ))),
        }
    }

    /// Whether each exchange `rules` name is open on the relay at `port`; none is on one yet to be.
    fn breakable(&self, port: Option<u16>, rules: Option<&[Asked]>) -> Result<(), String> {
        let mut state = self.shared.state();
        for id in rules.into_iter().flatten().filter_map(|rule| rule.exchange) {
            let x = known(&mut state, id)?;
            if x.ended.is_some() {
                return Err(format!("exchange {id} has ended: {}", view::line(x)));
            }
            let link = x.link;
            let conn = state.links.get(&link).and_then(|link| link.conn.upgrade());
            if conn.map(|conn| conn.port()) != port {
                return Err(format!("exchange {id} is not this relay's"));
            }
        }
        Ok(())
    }

    /// Gives `relay` the rules asked for, if any were, in place of those it had, and shows what is new.
    fn set(&self, relay: &Relay, rules: Option<Vec<Asked>>) -> Result<Reply, String> {
        self.breakable(Some(relay.port), rules.as_deref())?;
        if let Some(rules) = rules {
            let mut state = self.shared.state();
            let held = state.drop_rules(relay.port);
            let mut now = Vec::new();
            for asked in rules {
                let mut rule = Rule {
                    id: 0,
                    port: relay.port,
                    act: asked.act,
                    matches: asked.matches,
                    times: asked.times,
                    // One for an open exchange has taken it.
                    taken: if asked.exchange.is_some() {
                        asked.times
                    } else {
                        0
                    },
                };
                rule.id = state.add_rule(rule.clone());
                let Some(x) = asked.exchange.and_then(|id| state.exchange(id)) else {
                    continue;
                };
                let more = rule.act.after.unwrap_or(0);
                let due = x.answer.size + more;
                rule.act.after = Some(due);
                x.rule = Some((rule.id, rule.act));
                x.due = (more > 0).then_some(due);
                let (id, link) = (x.id, x.link);
                if more == 0 {
                    let conn = state.links.get(&link).and_then(|link| link.conn.upgrade());
                    now.extend(conn.map(|conn| (conn, id)));
                }
            }
            drop(state);
            for (conn, id) in now {
                // Severed, the connection ends its threads by itself.
                let _ = conn.act(id, Some(ARRIVE));
            }
            for latch in held {
                latch.release();
            }
            self.shared.tell();
        }
        let at = self.address(relay);
        let facts = json!({"port": relay.port, "url": at});
        let view = self.news(&mut self.shared.state());
        Ok(Reply::new(Reason::Done, "").view(view).facts(&facts))
    }

    /// Where a client finds `relay`.
    fn address(&self, relay: &Relay) -> String {
        let scheme = if relay.server.http { "http://" } else { "" };
        if self.listen.contains(':') {
            format!("{scheme}[{}]:{}", self.listen, relay.port)
        } else {
            format!("{scheme}{}:{}", self.listen, relay.port)
        }
    }

    fn show(&self, args: &Args) -> Result<Reply, String> {
        let (part, from) = (args.text("part"), args.int("from"));
        let Some(id) = args.int("exchange") else {
            if part.is_some() || from.is_some() {
                return Err("part and from go with exchange".to_owned());
            }
            return Ok(self.wait(args));
        };
        if args.has("wait") {
            return Err("wait goes without exchange".to_owned());
        }
        let mut state = self.shared.state();
        let x = known(&mut state, id)?;
        let start = usize::try_from(from.unwrap_or(0)).unwrap_or(usize::MAX);
        let view = match (part, &x.talk, from) {
            (None, Some(talk), Some(from)) => view::messages(x, talk, Some(from)),
            (None, None, Some(_)) => {
                return Err("from goes with part: whether request or response".to_owned());
            }
            (Some(_), Some(_), _) => {
                return Err(
                    "a WebSocket has messages, not a body: from is the first to show".to_owned(),
                );
            }
            (Some(part), None, _) => view::alone(x, part, start),
            (None, _, None) => view::whole(x, &[], view::PART_ALONE / 2),
        };
        Ok(Reply::new(Reason::Done, "").view(view))
    }

    /// Waits for as many exchanges as asked, and shows what is new.
    fn wait(&self, args: &Args) -> Reply {
        let count = usize::try_from(args.int("wait").unwrap_or(0)).unwrap_or(usize::MAX);
        let ms = args.int("timeout_ms").unwrap_or(WAIT_MS);
        let deadline = Instant::now() + Duration::from_millis(ms);
        let news = |state: &State| state.exchanges.iter().filter(|x| x.news).count();
        let came =
            (self.shared).until(Some(deadline), |state| (news(state) >= count).then_some(()));
        let mut state = self.shared.state();
        let reply = if came.is_some() {
            Reply::new(Reason::Done, "")
        } else {
            let detail = format!("{} of {count} ended or held within {ms} ms", news(&state));
            Reply::new(Reason::Bound, detail)
        };
        reply.view(self.news(&mut state))
    }

    /// The relays, their rules with uses left, and every exchange that is open or has news, which is news no more.
    fn news(&self, state: &mut State) -> String {
        let mut out = String::new();
        for relay in &self.relays {
            let _ = writeln!(out, "relay {} to {}", self.address(relay), relay.server.url);
            // What a spent one did is on the lines of the exchanges it took.
            for rule in state
                .rules
                .iter()
                .filter(|r| r.port == relay.port && r.live())
            {
                let _ = writeln!(out, "{}", view::rule(rule));
            }
        }
        if self.relays.is_empty() {
            out.push_str("no relay: start one with relay\n");
        }
        if state.links.len() >= relay::CONNECTIONS_MAX {
            let open = state.links.len();
            let _ = writeln!(
                out,
                "{open} connections are open, the most there may be: more wait"
            );
        }
        let fresh = |x: &&Exchange| x.news || x.seen.is_none() || x.ended.is_none();
        let found: Vec<&Exchange> = state.exchanges.iter().filter(fresh).collect();
        if found.is_empty() {
            let _ = match state.exchanges.back() {
                Some(last) => writeln!(out, "nothing new since #{}", last.id),
                None => writeln!(out, "no exchange yet"),
            };
        }
        let cut = found.len().saturating_sub(SHOWN_MAX);
        if cut > 0 {
            let _ = writeln!(
                out,
                "[#{} and {} more are left out: show --exchange N]",
                found[0].id,
                cut - 1
            );
        }
        let mut whole: Vec<&Exchange> = Vec::new();
        // The more there are, the less of each body.
        let most = (BODIES / found.len().max(1)).clamp(view::PART / 5, view::PART);
        for x in &found[cut..] {
            let text = match x.seen {
                _ if out.len() > VIEW_MAX => view::line(x),
                Some(seen) => view::since(x, seen),
                None => {
                    let text = view::whole(x, &whole, most);
                    whole.push(x);
                    text
                }
            };
            let _ = writeln!(out, "{text}");
        }
        for x in &mut state.exchanges {
            x.news = false;
            x.seen = Some(x.talk.as_ref().map_or(0, |talk| talk.sent + talk.got));
        }
        out
    }
}

/// A rule as a request asks for it.
struct Asked {
    act: Act,
    matches: Option<String>,
    times: u64,
    exchange: Option<u64>,
}

/// A rule's fields.
fn rule_spec() -> Spec {
    Spec::new("rule", "A rule.")
        .field(
            Field::choice(
                "do",
                "reset or close (orderly) the connection, or hold it silent: before the server gets the request, or after \
                 `after` bytes. lose: the server gets the request, its response is dropped, the client gets a reset. status: \
                 answer in the server's place. pass: leave alone.",
                &["reset", "close", "hold", "lose", "status", "pass"],
            )
            .required(),
        )
        .field(Field::line("match", "Plain text that \"METHOD PATH?QUERY\" holds; any if not given.", 1, 500))
        .field(Field::int("times", "How many exchanges it takes; 1 if not given.", 1, MANY))
        .field(Field::int("after", "Bytes of the response's body let through first.", 0, MANY))
        .field(Field::int("ms", "How long to hold; until the rules change if not given.", 1, ACTION_MAX_MS))
        .field(Field::int("status", "Such as 529.", 200, 599))
        .field(Field::texts("headers", "For status, each \"name: value\"; its length and connection are set for you.", 16, (3, 1000)))
        .field(Field::text("body", "For status.", 1, 16_384))
        .field(Field::int("exchange", "Break this open one, now or after `after` more bytes.", 1, MANY))
}

/// The rules a request gives, if it gives any.
fn rules(args: &Args) -> Result<Option<Vec<Asked>>, String> {
    if !args.has("rules") {
        return Ok(None);
    }
    let asked = args
        .objects("rules")
        .into_iter()
        .enumerate()
        .map(|(i, rule)| {
            let asked = rule_spec().check(rule).and_then(|args| asked(&args));
            asked.map_err(|why| format!("rules[{i}]: {why}"))
        });
    asked.collect::<Result<_, _>>().map(Some)
}

fn asked(args: &Args) -> Result<Asked, String> {
    let act = act(args)?;
    if args.has("exchange") {
        if args.has("match") || args.has("times") {
            return Err("a rule for one open exchange takes no match or times".to_owned());
        }
        if matches!(act.kind, Does::Lose | Does::Status | Does::Pass) {
            return Err("an open exchange can be reset, closed or held".to_owned());
        }
    }
    Ok(Asked {
        act,
        matches: args.text("match").map(str::to_owned),
        times: args.int("times").unwrap_or(1),
        exchange: args.int("exchange"),
    })
}

/// The exchange `id`, or why there is none.
fn known(state: &mut State, id: u64) -> Result<&mut Exchange, String> {
    let kept = match (state.exchanges.front(), state.exchanges.back()) {
        (Some(first), Some(last)) => format!("those kept are {} to {}", first.id, last.id),
        _ => "none has come".to_owned(),
    };
    state
        .exchange(id)
        .ok_or_else(|| format!("there is no exchange {id}: {kept}"))
}

/// What the rule a request asks for does.
fn act(args: &Args) -> Result<Act, String> {
    let kind = match args.text("do") {
        Some("reset") => Does::Reset,
        Some("close") => Does::Close,
        Some("lose") => Does::Lose,
        Some("status") => Does::Status,
        Some("pass") => Does::Pass,
        _ => Does::Hold,
    };
    let answers = kind == Does::Status;
    for (field, fits, with) in [
        (
            "after",
            matches!(kind, Does::Reset | Does::Close | Does::Hold),
            "reset, close or hold",
        ),
        ("ms", kind == Does::Hold, "hold"),
        ("status", answers, "status"),
        ("headers", answers, "status"),
        ("body", answers, "status"),
    ] {
        if args.has(field) && !fits {
            return Err(format!("{field} goes with do {with}"));
        }
    }
    let status = args
        .int("status")
        .and_then(|status| u16::try_from(status).ok());
    let mut head = String::new();
    let body = args.text("body").unwrap_or_default();
    if answers {
        let status = status.ok_or("do status needs status, such as 503")?;
        head = format!("HTTP/1.1 {status} Injected\r\n");
        for header in args.texts("headers") {
            let name = header.split(':').next().unwrap_or_default();
            let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
            if name.len() == header.len() || name.is_empty() || !name.bytes().all(token) {
                return Err(format!("headers takes \"name: value\", not {header:?}"));
            }
            if ["content-length", "transfer-encoding", "connection"]
                .contains(&name.to_ascii_lowercase().as_str())
            {
                return Err(format!(
                    "{name} is set by what the body and the connection are"
                ));
            }
            head.push_str(header);
            head.push_str("\r\n");
        }
        if matches!(status, 204 | 304) {
            if !body.is_empty() {
                return Err(format!("an answer of {status} has no body"));
            }
        } else {
            let _ = write!(head, "content-length: {}\r\n", body.len());
        }
    }
    Ok(Act {
        kind,
        after: args.int("after"),
        ms: args.int("ms"),
        status,
        answer: (head, body.to_owned()),
    })
}

/// The server a URL names, and whether it is spoken to with TLS.
fn server(url: &str) -> Result<(Server, bool), String> {
    let takes = "to takes http://HOST:PORT, https://HOST or tcp://HOST:PORT";
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("{takes}, not {url:?}"))?;
    let (http, tls, default) = match scheme.to_ascii_lowercase().as_str() {
        "http" => (true, false, Some(80)),
        "https" => (true, true, Some(443)),
        "tcp" => (false, false, None),
        _ => return Err(format!("{takes}, not {scheme}://")),
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains(['/', '?', '#']) {
        return Err(format!(
            "{takes}, with no path: the client's own passes as it is, so give the client the relay's address with it"
        ));
    }
    if authority.contains('@') {
        return Err(format!(
            "{takes}, with no user or password: the client's request carries its own"
        ));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => {
            let port = port.parse().ok().filter(|port| *port > 0);
            (
                host,
                Some(port.ok_or_else(|| format!("{authority:?} has no port that is one"))?),
            )
        }
        _ => (authority, default),
    };
    let port = port.ok_or_else(|| format!("{takes}: {url:?} has no port"))?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(format!("{takes}, not {url:?}"));
    }
    let server = Server {
        url: format!("{}://{authority}", scheme.to_ascii_lowercase()),
        host,
        port,
        http,
        tls: None,
    };
    Ok((server, tls))
}
