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

use harness_kit::{ACTION_MAX_MS, Args, Field, Harness, Reason, Reply, Sessions, Spec};
use rustls::ClientConfig;
use serde_json::json;

use crate::record::{Act, Exchange, Kind, Rule, Shared, State};
use crate::relay::{Relay, Server};

/// Where relays listen unless the policy says.
const LISTEN: &str = "127.0.0.1";
/// The most relays and rules.
const RELAYS_MAX: usize = 16;
const RULES_MAX: usize = 64;
/// How long `wait` waits unless told, in ms.
const WAIT_MS: u64 = 30_000;
/// How many exchanges `list` and `wait` show unless told, and at most.
const LAST: u64 = 30;
const LAST_MAX: u64 = 200;
/// About the most bytes a run of exchanges is shown in.
const RUN_MAX: usize = 16_000;
/// The most of a rule's counts, bytes and ids.
const MANY: u64 = 1_000_000_000;
/// How long what has passed is given to arrive before a reset made at once.
const ARRIVE: Duration = Duration::from_secs(1);

const MATCH: &str = "Plain text, not a pattern, that an exchange's line holds, such as \"POST /v1/chat\"; every one if \
not given. The line is \":PORT METHOD PATH?QUERY\".";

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
        let matches = || Field::line("match", MATCH, 1, 500);
        vec![
            Spec::new(
                "relay",
                "Stand in front of a server: listen on a port, pass every connection on, and record what goes each way. \
                 Then point the client at the relay.",
            )
            .field(
                Field::line(
                    "to",
                    "The server: http://HOST:PORT, https://HOST, or tcp://HOST:PORT for what is not HTTP.",
                    1,
                    300,
                )
                .required(),
            )
            .field(Field::int("listen", "The port to listen on; a free one if not given.", 1, 65_535))
            .operand("to"),
            Spec::new(
                "rule",
                "Break the next exchanges that match, or one that is open. reset: a connection reset. close: an orderly \
                 close in its place. Both come before the server gets the request, or once `after` bytes of the \
                 response's body have passed. lose: the server gets the request and answers, and the client gets a reset \
                 and none of it. status: answer in the server's place, which never gets the request. hold: nothing passes, \
                 for `ms` (a delay), or until `clear` or the client leaves. The first rule set that matches takes an \
                 exchange.",
            )
            .field(
                Field::choice("do", "What to do.", &["reset", "close", "lose", "status", "hold"]).required(),
            )
            .field(matches())
            .field(Field::int("times", "How many exchanges to take; 1 if not given.", 1, MANY))
            .field(Field::int("skip", "How many matching exchanges to let by first.", 1, MANY))
            .field(Field::int(
                "after",
                "For reset, close and hold: act once this many bytes of the response's body have passed, exactly.",
                0,
                MANY,
            ))
            .field(Field::int("ms", "For hold: how long.", 1, ACTION_MAX_MS))
            .field(Field::int("status", "For status: the status, such as 529.", 200, 599))
            .field(Field::texts(
                "header",
                "For status: a header, such as \"retry-after: 1\".",
                16,
                (3, 1000),
            ))
            .field(Field::text("body", "For status: the body.", 1, 16_384))
            .field(Field::int(
                "exchange",
                "Break this open exchange, such as a WebSocket, now, or once `after` more bytes have passed; for reset, \
                 close and hold.",
                1,
                MANY,
            )),
            Spec::new(
                "clear",
                "Remove a rule, or every rule. What it holds goes on as if it had only been slow.",
            )
            .field(Field::int("rule", "The rule's number.", 1, MANY))
            .operand("rule"),
            Spec::new(
                "wait",
                "Wait until `count` matching exchanges have ended, or are held by a rule, and show them. Each is \
                 returned by one wait only, those that ended before it was called too.",
            )
            .field(matches())
            .field(Field::int("count", "How many; 1 if not given.", 1, LAST_MAX))
            .field(Field::int("timeout_ms", "How long to wait, in ms; 30000 if not given.", 0, ACTION_MAX_MS)),
            Spec::new("list", "Show the relays, the rules not yet used up and the latest exchanges, one a line.")
                .field(matches())
                .field(Field::int("last", "How many exchanges; 30 if not given.", 1, LAST_MAX)),
            Spec::new(
                "show",
                "Show an exchange: its heads, credentials hidden, and the start of its bodies, unpacked, or a \
                 WebSocket's latest messages. With `to`, those after it too, each as what differs from the one before, \
                 as a client's tries do.",
            )
            .field(Field::int("exchange", "The exchange's number.", 1, MANY).required())
            .field(Field::int("to", "The last of several.", 1, MANY))
            .field(Field::choice("part", "Only this side; of one exchange, more of its body.", &["request", "response"]))
            .field(Field::int(
                "from",
                "The byte of the part, or the number of the WebSocket message, to start at.",
                0,
                MANY,
            ))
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
            to: policy
                .texts("to")
                .into_iter()
                .map(str::to_ascii_lowercase)
                .collect(),
            tls: None,
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let done = match command {
            "relay" => self.relay(args),
            "rule" => self.rule(args),
            "clear" => self.clear(args),
            "wait" => Ok(self.wait(args)),
            "list" => Ok(self.list(args)),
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
        let listen = args.int("listen").and_then(|port| u16::try_from(port).ok());
        if let Some(relay) = self.relays.iter().find(|relay| Some(relay.port) == listen) {
            if relay.server.url == server.url {
                return Ok(self.stands(relay, "already "));
            }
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
        match relay::listen(address, listen.unwrap_or(0), server, &self.shared) {
            Ok(relay) => {
                let reply = self.stands(&relay, "");
                self.relays.push(relay);
                Ok(reply)
            }
            Err(error) => Ok(Reply::error(format!(
                "cannot listen on {address} port {}: {error}",
                listen.unwrap_or(0)
            ))),
        }
    }

    /// Says where `relay` stands.
    fn stands(&self, relay: &Relay, already: &str) -> Reply {
        let host = if self.listen.contains(':') {
            format!("[{}]", self.listen)
        } else {
            self.listen.clone()
        };
        let scheme = if relay.server.http { "http://" } else { "" };
        let at = format!("{scheme}{host}:{}", relay.port);
        Reply::new(Reason::Done, "")
            .view(format!(
                "{already}relaying {at} to {}: point the client at {at}",
                relay.server.url
            ))
            .facts(&json!({"port": relay.port, "url": at}))
    }

    fn rule(&self, args: &Args) -> Result<Reply, String> {
        let act = act(args)?;
        let mut state = self.shared.state();
        // Those used up have had their say, in the exchanges they took.
        if state.rules.len() >= RULES_MAX {
            state.rules.retain(Rule::live);
        }
        if state.rules.len() >= RULES_MAX {
            return Err(format!("{RULES_MAX} rules are waiting already: clear some"));
        }
        let mut rule = Rule {
            id: 0,
            act,
            matches: args.text("match").map(str::to_owned),
            exchange: args.int("exchange"),
            skip: args.int("skip").unwrap_or(0),
            skipped: 0,
            times: args.int("times").unwrap_or(1),
            taken: 0,
        };
        let Some(id) = rule.exchange else {
            rule.id = state.add_rule(rule.clone());
            let view = view::rule(&rule);
            return Ok(Reply::new(Reason::Done, "")
                .view(view)
                .facts(&json!({"rule": rule.id})));
        };
        if ["match", "times", "skip"]
            .iter()
            .any(|field| args.has(field))
        {
            return Err("a rule for one open exchange takes no match, times or skip".to_owned());
        }
        if matches!(rule.act.kind, Kind::Lose | Kind::Status) {
            return Err(
                "an open exchange can be reset, closed or held; lose and status take ones to come"
                    .to_owned(),
            );
        }
        let x = known(&mut state, id)?;
        if x.ended.is_some() {
            return Err(format!("exchange {id} has ended: {}", view::line(x)));
        }
        let link = x.link;
        let more = rule.act.after.unwrap_or(0);
        let due = x.answer.size + more;
        rule.act.after = (more > 0).then_some(due);
        rule.taken = 1;
        rule.id = state.add_rule(rule.clone());
        rule.act.after = Some(due);
        let conn = state.links.get(&link).and_then(|link| link.conn.upgrade());
        if let Some(x) = state.exchange(id) {
            x.rule = Some((rule.id, rule.act.clone()));
            x.due = (more > 0).then_some(due);
        }
        drop(state);
        if more == 0
            && let Some(conn) = conn
        {
            // Severed, the connection ends its threads by itself.
            let _ = conn.act(id, ARRIVE);
        }
        let mut state = self.shared.state();
        let mut text = if more > 0 {
            view::rule(&rule)
        } else {
            format!("rule {}", rule.id)
        };
        if let Some(x) = state.exchange(id) {
            // Shown here, so that a wait returns its end and not this.
            x.news = false;
            text = format!("{text}: {}", view::line(x));
        }
        Ok(Reply::new(Reason::Done, "")
            .view(text)
            .facts(&json!({"rule": rule.id})))
    }

    fn clear(&self, args: &Args) -> Result<Reply, String> {
        let id = args.int("rule");
        let mut state = self.shared.state();
        if let Some(id) = id
            && !state.rules.iter().any(|rule| rule.id == id)
        {
            return Err(format!("there is no rule {id}"));
        }
        let (rules, released) = state.clear(id);
        drop(state);
        self.shared.tell();
        let released = if released > 0 {
            format!(", {released} held let go")
        } else {
            String::new()
        };
        Ok(Reply::new(Reason::Done, "").view(format!("rules removed: {rules}{released}")))
    }

    fn wait(&self, args: &Args) -> Reply {
        let count = usize::try_from(args.int("count").unwrap_or(1)).unwrap_or(usize::MAX);
        let ms = args.int("timeout_ms").unwrap_or(WAIT_MS);
        let deadline = Instant::now() + Duration::from_millis(ms);
        let matches = args.text("match");
        let news = |x: &Exchange| x.news && fits(x, matches);
        let came = self.shared.until(Some(deadline), |state| {
            let came = state.exchanges.iter().filter(|x| news(x)).count();
            (came >= count).then_some(came)
        });
        let mut state = self.shared.state();
        if came.is_some() {
            let mut lines = Vec::new();
            let mut ids = Vec::new();
            for x in state
                .exchanges
                .iter_mut()
                .filter(|x| news(x))
                .take(count.max(200))
            {
                x.news = false;
                ids.push(x.id);
                lines.push(view::line(x));
            }
            return Reply::new(Reason::Done, "")
                .view(lines.join("\n"))
                .facts(&json!({"exchanges": ids}));
        }
        let shown = |x: &&Exchange| fits(x, matches) && (x.news || x.ended.is_none());
        let lines: Vec<_> = state
            .exchanges
            .iter()
            .filter(shown)
            .map(view::line)
            .collect();
        let came = state.exchanges.iter().filter(|x| news(x)).count();
        Reply::new(
            Reason::Bound,
            format!("{came} of {count} came within {ms} ms"),
        )
        .view(lines[lines.len().saturating_sub(200)..].join("\n"))
    }

    fn list(&self, args: &Args) -> Reply {
        let last = usize::try_from(args.int("last").unwrap_or(LAST)).unwrap_or(usize::MAX);
        let matches = args.text("match");
        let state = self.shared.state();
        let mut lines = Vec::new();
        for relay in &self.relays {
            lines.push(format!("relay :{} to {}", relay.port, relay.server.url));
        }
        if self.relays.is_empty() {
            lines.push("no relay: start one with `relay`".to_owned());
        }
        if state.links.len() >= relay::CONNECTIONS_MAX {
            lines.push(format!(
                "{} connections are open, the most there may be: more wait",
                state.links.len()
            ));
        }
        // What a spent one did is on the lines of the exchanges it took.
        lines.extend(state.rules.iter().filter(|r| r.live()).map(view::rule));
        let found: Vec<_> = state
            .exchanges
            .iter()
            .filter(|x| fits(x, matches))
            .collect();
        let from = found.len().saturating_sub(last);
        if from > 0 {
            lines.push(format!("[{from} earlier exchanges]"));
        }
        lines.extend(found[from..].iter().map(|x| view::line(x)));
        if found.is_empty() {
            lines.push("no exchange yet".to_owned());
        }
        Reply::new(Reason::Done, "").view(lines.join("\n"))
    }

    fn show(&self, args: &Args) -> Result<Reply, String> {
        let (part, from) = (args.text("part"), args.int("from"));
        let first = args.int("exchange").unwrap_or_default();
        let mut state = self.shared.state();
        known(&mut state, first)?;
        let to = args.int("to").unwrap_or(first);
        if to != first {
            if from.is_some() || to < first {
                return Err(
                    "to is the last of a run of exchanges, and goes without from".to_owned(),
                );
            }
            let mut out = String::new();
            let mut before = None;
            for x in state
                .exchanges
                .iter()
                .filter(|x| (first..=to).contains(&x.id))
            {
                if out.len() > RUN_MAX {
                    let _ = write!(out, "[the rest: show --exchange {} --to {to}]", x.id);
                    break;
                }
                out.push_str(&view::whole(x, part, before));
                out.push('\n');
                before = Some(x);
            }
            return Ok(Reply::new(Reason::Done, "").view(out.trim_end()));
        }
        let x = known(&mut state, first)?;
        let start = usize::try_from(from.unwrap_or(0)).unwrap_or(usize::MAX);
        let view = match (part, &x.talk, from) {
            (None, Some(talk), Some(from)) => view::messages(x, talk, Some(from)),
            (None, None, Some(_)) => {
                return Err("from goes with part: whether request or response".to_owned());
            }
            (Some(part), _, _) => view::alone(x, part, start),
            (None, _, None) => view::whole(x, None, None),
        };
        Ok(Reply::new(Reason::Done, "").view(view))
    }
}

/// Whether the line of `x` holds what is looked for.
fn fits(x: &Exchange, matches: Option<&str>) -> bool {
    matches.is_none_or(|text| x.line.contains(text))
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
        Some("reset") => Kind::Reset,
        Some("close") => Kind::Close,
        Some("lose") => Kind::Lose,
        Some("status") => Kind::Status,
        _ => Kind::Hold,
    };
    let answers = kind == Kind::Status;
    for (field, fits, with) in [
        (
            "after",
            matches!(kind, Kind::Reset | Kind::Close | Kind::Hold),
            "reset, close or hold",
        ),
        ("ms", kind == Kind::Hold, "hold"),
        ("status", answers, "status"),
        ("header", answers, "status"),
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
        for header in args.texts("header") {
            let name = header.split(':').next().unwrap_or_default();
            let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
            if name.len() == header.len() || name.is_empty() || !name.bytes().all(token) {
                return Err(format!("header takes \"name: value\", not {header:?}"));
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
