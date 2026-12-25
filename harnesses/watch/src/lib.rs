//! watch-harness: several commands at once, behind the harness contract (`harness-kit`'s `HARNESS.md`).
//!
//! `add` starts a command as a source: a service, a log follower, or a probe run again and again. What the sources
//! print goes into one timeline, between calls too. `wait` stops at the first line that matches, when a source ends,
//! or once neither has happened for a while; `read` looks back.

#![forbid(unsafe_code)]

mod digest;
mod lines;
mod process;
mod timeline;
mod wait;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_kit::reply::clip;
use harness_kit::{Args, Field, Harness, Reason, Reply, Sessions, Spec};
use regex_lite::{Regex, RegexBuilder};
use serde::Serialize;

use crate::process::Exit;
use crate::timeline::{Entry, Mode, Run, Source, State, Timeline, clock, unkillable};

/// Most sources at once, the longest name, and the most arguments of a command and the longest.
const SOURCES_MAX: usize = 16;
const NAME_MAX: usize = 32;
const ARGV_MAX: usize = 64;
const ARG_MAX: usize = 4096;
/// Most patterns of a wait, the longest, and the most memory each may compile to.
const PATTERNS_MAX: usize = 16;
const PATTERN_MAX: usize = 400;
const PATTERN_SIZE: usize = 16 * 1024;
/// How long a wait lasts if not told, and at most: with what it may take to catch up, less than any action may.
const TIMEOUT_MS: u64 = 60_000;
const WAIT_MAX_MS: u64 = 590_000;
/// How often a probe may run.
const EVERY_MIN_MS: u64 = 100;
const EVERY_MAX_MS: u64 = 600_000;
/// Most entries a read shows, and if not told; the most bytes of each, unless it shows only one; and of all.
const READ_MAX: u64 = 500;
const READ_DEFAULT: u64 = 40;
const READ_LINE: usize = 1000;
/// How long a read may match lines.
const READ_TIME: Duration = Duration::from_secs(2);
/// Most bytes shown of what a probe said last.
const ANSWER_MAX: usize = 160;
/// The highest line number JSON holds exactly.
const LINE_LAST: u64 = 1 << 53;
const READ_VIEW: usize = 16 * 1024;
/// Most commands a policy allows.
const ALLOW_MAX: usize = 64;

/// The harness: its sources and their timeline, and the commands the policy allows, if it names any.
pub struct Watch {
    timeline: Arc<Timeline>,
    allow: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Added<'a> {
    source: &'a str,
    pid: i32,
}

#[derive(Serialize)]
struct Found {
    /// How many entries fit what was asked, and how many are shown.
    matching: usize,
    shown: usize,
    /// Where the rest begins, if there is more after these.
    next: Option<u64>,
}

#[derive(Serialize)]
struct SourceFacts<'a> {
    name: &'a str,
    running: bool,
    runs: u64,
    /// How its last run that ended did.
    exit: Option<String>,
}

/// Compiles a caller's pattern, within a bound: a line is matched in time linear in the pattern's size.
fn pattern(text: &str) -> Result<Regex, String> {
    RegexBuilder::new(text)
        .size_limit(PATTERN_SIZE)
        .build()
        .map_err(|e| format!("{text:?} is not a pattern: {e}"))
}

/// `ms`, a time of the timeline or how long something took, in seconds.
fn when(ms: u64) -> String {
    format!("{}.{:02}s", ms / 1000, ms % 1000 / 10)
}

/// Whether the policy's `rule` allows `argv`: its words are the command's, and a last word `*` is any more of them.
fn allows(rule: &str, argv: &[String]) -> bool {
    let mut words: Vec<&str> = rule.split_whitespace().collect();
    let more = words.last() == Some(&"*");
    if more {
        words.pop();
    }
    let begins = argv.iter().zip(&words).all(|(arg, word)| arg == word);
    begins && argv.len() >= words.len() && (more || argv.len() == words.len())
}

/// Where a source is, and what it printed since the last wait told.
fn status(source: &Source, now: u64) -> String {
    let ago = |at: u64| when(now.saturating_sub(at));
    let mut text = match (source.run, source.exit) {
        (Run::On(_, since), None) if source.probed() => {
            return format!("in its first run for {}", ago(since));
        }
        (_, Some((exit, at))) if source.probed() => return probe(source, exit, at, now),
        (Run::Over | Run::Left(_), Some((exit, at))) => return format!("{exit} at {}", when(at)),
        (Run::Between, Some((exit, at))) => format!("{exit} {} ago, to start again", ago(at)),
        _ => "running".to_owned(),
    };
    if source.restarts() > 0 {
        let _ = write!(text, ", restarted {} times", source.restarts());
    }
    let _ = match (source.fresh(), source.last) {
        (0, None) => write!(text, ", has printed nothing"),
        (0, Some(at)) => write!(text, ", nothing new for {}", ago(at)),
        (n, at) => write!(text, ", {n} new, last {} ago", ago(at.unwrap_or(now))),
    };
    if source.lost > 0 {
        let _ = write!(text, ", {} of them lost", source.lost);
    }
    text
}

/// What a run of a probe printed, on one line.
fn said(lines: &[String]) -> String {
    lines.join(" | ")
}

/// What no wait has told yet of what became of the sources `names`.
fn untold(state: &State, names: &[String]) -> String {
    let mut text = String::new();
    for source in state.sources.iter().filter(|s| names.contains(&s.name)) {
        if let Some(news) = &source.news {
            let _ = write!(text, "; {}", wait::became(&source.name, news));
        }
    }
    text
}

/// Which sources had to be killed, in words.
fn killed(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    let (grace, names) = (process::GRACE.as_secs(), names.join(", "));
    format!("; not ended {grace} s after a SIGTERM, and so killed: {names}")
}

/// What the sources `names` left that cannot be killed.
fn stuck(state: &State, names: &[String]) -> String {
    let mut text = String::new();
    let sources = state.sources.iter().filter(|s| names.contains(&s.name));
    for source in sources.filter(|s| !s.stuck.is_empty()) {
        let pids = unkillable(&source.stuck);
        let _ = write!(text, "; what {} started runs on, {pids}", source.name);
    }
    text
}

/// How a probe does, whose last run ended so at `at`, and what it said.
fn probe(source: &Source, exit: Exit, at: u64, now: u64) -> String {
    let ago = |at: u64| when(now.saturating_sub(at));
    let since = ago(source.since);
    let mut text = if exit.ok() {
        format!("succeeds for {since}, last {} ago", ago(at))
    } else {
        format!("fails for {since}: {exit} {} ago", ago(at))
    };
    if let (Run::On(_, since), Mode::Probe(every)) = (source.run, source.mode)
        && u128::from(now.saturating_sub(since)) > every.as_millis()
    {
        let _ = write!(text, ", and runs again for {}", ago(since));
    }
    let said = said(&source.answer.lines);
    let kept = clip(&said, ANSWER_MAX);
    if !kept.is_empty() {
        let more = if kept.len() < said.len() { "…" } else { "" };
        let _ = write!(text, ": {kept}{more}");
    }
    text
}

fn time_field(name: &'static str, about: &'static str, min: u64) -> Field {
    Field::int(name, about, min, WAIT_MAX_MS)
}

impl Watch {
    fn add(&self, input: &Args) -> Reply {
        let name = input.text("name").unwrap_or_default();
        let argv: Vec<String> = input.texts("argv").into_iter().map(str::to_owned).collect();
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Reply::refused("a name is made of ASCII letters, digits, '.', '_' and '-'");
        }
        let mode = match (input.flag("restart"), input.int("every_ms")) {
            (false, None) => Mode::Once,
            (true, None) => Mode::Restart,
            (false, Some(ms)) => Mode::Probe(Duration::from_millis(ms)),
            (true, Some(_)) => {
                return Reply::refused(
                    "a probe runs again by itself: give restart or every_ms, not both",
                );
            }
        };
        if let Some(allow) = &self.allow
            && !allow.iter().any(|rule| allows(rule, &argv))
        {
            return Reply::refused(format!(
                "the policy does not allow this command; it allows: {}",
                allow.join(", ")
            ));
        }
        if argv.iter().any(|arg| arg.contains('\0')) {
            return Reply::refused("an argument holds a NUL, which none can");
        }
        if let Some(why) = argv.first().and_then(|program| process::unknown(program)) {
            return Reply::error(format!("{why}; nothing was started or ended"));
        }
        let names = [name.to_owned()];
        let (known, count, mut before) = {
            let mut state = self.timeline.lock();
            let untold = untold(&state, &names);
            (state.find(name).map(|s| s.run), state.sources.len(), untold)
        };
        if known.is_none() && count >= SOURCES_MAX {
            return Reply::refused(format!("there are {SOURCES_MAX} sources already; drop one"));
        }
        if known.is_some_and(|run| run != Run::Over) {
            let (how, left) = self.end(&names);
            if !left.is_empty() {
                return Reply::error(format!(
                    "the {name} that runs did not end when killed; nothing was started{before}"
                ));
            }
            if !matches!(known, Some(Run::Left(_))) {
                before.push_str("; the one that ran was ended");
            }
            before.push_str(&how);
        }
        before.push_str(&stuck(&self.timeline.lock(), &names));
        let (pid, unread) = match self.timeline.add(name, &argv, mode) {
            Ok((pid, unread)) => (pid.as_raw_nonzero().get(), unread),
            Err(why) => return Reply::error(why + &before),
        };
        if let Some(unread) = unread.filter(|n| *n > 0) {
            let _ = write!(
                before,
                "; {unread} lines of the one before are unread, and only read shows them"
            );
        }
        let dir =
            std::env::current_dir().map_or_else(|_| "?".to_owned(), |d| d.display().to_string());
        Reply::new(
            Reason::Done,
            format!("{name} runs as pid {pid} in {dir}{before}"),
        )
        .facts(&Added { source: name, pid })
    }

    fn read(&self, args: &Args) -> Reply {
        let state = self.timeline.lock();
        let names = args.texts("source");
        let unknown = |name: &&&str| state.sources.iter().all(|s| s.name != **name);
        if let Some(name) = names.iter().find(unknown) {
            return Reply::refused(format!("there is no source {name:?}"));
        }
        let compiled = |field: &str| args.text(field).map(pattern).transpose();
        let (regex, ignore) = match (compiled("match"), compiled("ignore")) {
            (Ok(regex), Ok(ignore)) => (regex, ignore),
            (Err(why), _) | (_, Err(why)) => return Reply::refused(why),
        };
        let from = args.int("from");
        let limit = args.int("limit").unwrap_or(READ_DEFAULT);
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let sources = || {
            let all = state.sources.iter();
            all.filter(|s| names.is_empty() || names.contains(&s.name.as_str()))
        };
        let mut found: Vec<(&str, &Entry)> = sources()
            .flat_map(|s| s.after(from.unwrap_or(1) - 1).map(|e| (s.name.as_str(), e)))
            .collect();
        found.sort_unstable_by_key(|(_, e)| e.n);
        // From a number on, the first; otherwise the newest.
        if from.is_none() {
            found.reverse();
        }
        let until = Instant::now() + READ_TIME;
        let mut stopped = None;
        found.retain(|(_, e)| {
            if stopped.is_some() || Instant::now() >= until {
                stopped.get_or_insert(e.n);
                return false;
            }
            regex.as_ref().is_none_or(|r| r.is_match(&e.text))
                && !ignore.as_ref().is_some_and(|r| r.is_match(&e.text))
        });
        let all = found.len();
        let most = if limit == 1 { usize::MAX } else { READ_LINE };
        let mut rows: Vec<String> = Vec::new();
        let mut room = READ_VIEW;
        for (name, e) in found.iter().take(limit) {
            let mut row = String::new();
            let kept = clip(&e.text, most);
            wait::put(&mut row, "", name, e, kept);
            if kept.len() < e.text.len() {
                let more = e.text.len() - kept.len();
                let _ = writeln!(
                    row,
                    "  … {more} more bytes: read it from {} with limit 1",
                    e.n
                );
            }
            if row.len() > room && !rows.is_empty() {
                break;
            }
            room = room.saturating_sub(row.len());
            rows.push(row);
        }
        let count = rows.len();
        let next = (from.is_some())
            .then(|| found.get(count).map(|(_, e)| e.n))
            .flatten();
        let mut detail = match (from, next) {
            (None, _) if count < all => format!("the newest {count} of {all}"),
            (_, Some(n)) => format!("{count} of {all}; the next is #{n}"),
            _ => format!("all {all}"),
        };
        if let Some(n) = stopped {
            let _ = write!(detail, "; it took too long, and stopped at #{n}");
        }
        for s in sources().filter(|s| s.gone > 0) {
            let since = when(s.entries.front().map_or(0, |e| e.at));
            let _ = write!(
                detail,
                "; {} lines of {} before {since} are no longer kept",
                s.gone, s.name
            );
        }
        if from.is_none() {
            rows.reverse();
        }
        // `wait` takes NAME=REGEX, and here the name would be looked for in the line.
        if let Some((name, _)) = args.text("match").and_then(|m| m.split_once('='))
            && all == 0
            && state.sources.iter().any(|s| s.name == name)
        {
            let _ = write!(
                detail,
                "; match is only a REGEX here: name {name} with source"
            );
        }
        let facts = Found {
            matching: all,
            shown: count,
            next,
        };
        Reply::new(Reason::Done, detail)
            .view(rows.concat())
            .facts(&facts)
    }

    fn sources(&self) -> Reply {
        let now = self.timeline.now();
        let state = self.timeline.lock();
        let mut view = format!("at {}, {}:", when(now), clock());
        for s in &state.sources {
            let _ = write!(view, "\n  {}: {}: ", s.name, status(s, now));
            let command = s.argv.join(" ").replace(char::is_control, " ");
            digest::cut(&mut view, &command);
        }
        let facts: Vec<SourceFacts<'_>> = (state.sources.iter())
            .map(|s| SourceFacts {
                name: &s.name,
                running: s.run != Run::Over,
                runs: s.runs,
                exit: s.exit.map(|(exit, _)| exit.to_string()),
            })
            .collect();
        let count = facts.len();
        Reply::new(Reason::Done, format!("{count} sources"))
            .view(view)
            .facts(&serde_json::json!({"now": now, "sources": facts}))
    }

    fn drop(&self, args: &Args) -> Reply {
        let names: Vec<String> = args.texts("names").into_iter().map(str::to_owned).collect();
        if let Some(name) = names
            .iter()
            .find(|name| self.timeline.lock().find(name).is_none())
        {
            return Reply::refused(format!("there is no source {name:?}; nothing was dropped"));
        }
        let untold = untold(&self.timeline.lock(), &names);
        let (how, left) = self.end(&names);
        let stuck = stuck(&self.timeline.lock(), &names);
        for name in names.iter().filter(|name| !left.contains(name)) {
            self.timeline.forget(name);
        }
        if !left.is_empty() {
            return Reply::error(format!(
                "{} did not end when killed{untold}",
                left.join(", ")
            ));
        }
        let detail = format!("dropped {}{untold}{how}{stuck}", names.join(", "));
        if stuck.is_empty() {
            Reply::new(Reason::Done, detail)
        } else {
            Reply::error(detail)
        }
    }

    /// Ends sources: which of them had to be killed, in words, and the names of those that did not end even so.
    fn end(&self, names: &[String]) -> (String, Vec<String>) {
        let late = self.timeline.ask(names);
        let left = if late.is_empty() {
            Vec::new()
        } else {
            self.timeline.kill(&late)
        };
        (killed(&late), left)
    }
}

impl Harness for Watch {
    const NAME: &'static str = "watch-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "Several commands at once, such as services, log followers and probes: what they print \
in one timeline, and waits for the first line that matters.";
    const STOPS: &'static str = "End every source, and forget what they printed.";

    fn commands() -> Vec<Spec> {
        vec![
            Spec::new(
                "add",
                "Start a command as a source and return at once: a service, a log follower, a build, or with every_ms a probe. Its output and errors go into the timeline from then on, between calls too. Give each log a source of its own, so that its lines carry its name: tail -F of several files does not say which. Adding a name again ends the one that runs and starts this in its place. It runs without a shell or a terminal, where the session's first command was run: give sh -c 'cd app && exec …' for more, and python -u or stdbuf -oL to a program that holds its output back when it writes to a pipe.",
            )
            .field(Field::line("name", "What to call the source: ASCII letters, digits, '.', '_' and '-'.", 1, NAME_MAX).required())
            .field(Field::argv("argv", "The command and its arguments.", ARGV_MAX, (0, ARG_MAX)).required())
            .field(Field::flag("restart", "Start it again 1 s after it exits, as a log follower that loses its connection needs. Its exit then stops no wait; the gap is told. If it begins again at its start, lines come twice: give it the option that begins at the end."))
            .field(Field::int("every_ms", "Make it a probe: a short command run again this often, such as curl -fsS URL. Only what a run prints that the run before did not is kept. It fails when it does not exit 0, or runs longer than 10 s and than this, or cannot start; a wait stops when it begins to fail, or to succeed.", EVERY_MIN_MS, EVERY_MAX_MS))
            .operand("argv"),
            Spec::new(
                "wait",
                "Wait until a line matches, a source ends, or a probe begins to fail or to succeed, whichever is first; with steady_ms, until all has been well for that long. It looks first at every line no wait has passed yet, so nothing printed between calls is missed. The reply shows the lines it passed, or of more than 24 each kind by its newest line with a count, the one that ended it and what followed; what became of every source, and what it did not see. With only timeout_ms 0 it takes all that is unread and stops at nothing: what happened since the last wait.",
            )
            .field(Field::texts("match", "NAME=REGEX: a line of the source NAME that REGEX matches, such as api=listening. A * ends a NAME that stands for every source beginning so: web-*=ready, *=(?i)error|panic. The first line any of them matches ends the wait. How a run ended matches too, such as build=exited 0. A probe that is named matches only by what its next run says, changed or not: queue=^0$. There is no look-around: give ignore too. The lines of a source none of them names stay unread, and it ends the wait only by failing.", PATTERNS_MAX, (3, PATTERN_MAX)))
            .field(Field::texts("ignore", "NAME=REGEX, as in match: what one of these matches does not end the wait, whatever else it is: a line, which is then only counted, or an end. With only *=exited 0 the wait lasts until every source has ended, or one fails.", PATTERNS_MAX, (3, PATTERN_MAX)))
            .field(Field::flag("new", "Stop at a line unlike any before it, too: of a kind, numbers and ids aside, that no reply has told of its source yet. It looks at every source, whatever match names. For trouble you cannot name; trouble that has been told is not new again, so match it. Let the source print its usual lines first, as tail -n 1000 -F does, and pass over them with from_now."))
            .field(time_field("steady_ms", "Succeed once all has been well for this long: no match, no end, every probe succeeding and printing nothing that matches, nothing restarting. The time begins again when a source restarts, and only once every probe succeeds: after you restart a service, 1 with from_now and ignore health=exited waits until its probe health succeeds. A source that has failed ends the wait at once: add it again, drop it, or ignore it.", 1))
            .field(time_field("timeout_ms", "Give up after this long (default 60000, and steady_ms more).", 0))
            .field(Field::flag("from_now", "Begin with what is printed from now on, passing over the unread lines before, which are only told. Before a change you wait for the effect of, or after it to leave out what was before; what the change did already is then among what is told. A source that ended still ends the wait.")),
            Spec::new(
                "read",
                "Look back at the lines themselves: the newest, or the first ones from a number on, 1 being the first of all. At most 16 KB are shown. To see what surrounds line 2164, read from 2150. For what no wait has told yet, a wait with only timeout_ms 0 is shorter. Each source keeps its newest 4 MiB. A read changes nothing: a wait still looks at every line no wait has passed.",
            )
            .field(Field::texts("source", "Only these sources'.", SOURCES_MAX, (1, NAME_MAX)))
            .field(Field::line("match", "Only lines this regular expression matches.", 1, PATTERN_MAX))
            .field(Field::line("ignore", "Leave out the lines this one matches.", 1, PATTERN_MAX))
            .field(Field::int("from", "Begin at this line number and go forward.", 1, LINE_LAST))
            .field(Field::int("limit", "Most lines (default 40). With 1, the line is shown whole.", 1, READ_MAX)),
            Spec::new("sources", "Every source: its command, whether it runs, how it last exited, and when it last printed."),
            Spec::new("drop", "End sources, with everything they started, and forget their lines.")
                .field(Field::texts("names", "The sources to drop.", SOURCES_MAX, (1, NAME_MAX)).required())
                .operand("names"),
        ]
    }

    fn policy_spec() -> Spec {
        Spec::new("policy", "Which commands may be sources.").field(Field::texts(
            "allow",
            "The only commands that may be sources, each as its words, such as \"tail -F /var/log/app.log\". A last word * allows any further arguments, options among them. Any command, if not given.",
            ALLOW_MAX,
            (1, ARG_MAX),
        ))
    }

    // Each daemon runs commands of its own.
    fn sessions(_: &Args) -> Result<Sessions, String> {
        Ok(Sessions::Independent)
    }

    fn open(_: &Path, policy: &Args) -> Result<Watch, String> {
        let allow: Vec<String> = policy
            .texts("allow")
            .into_iter()
            .map(str::to_owned)
            .collect();
        let last = |rule: &String| {
            rule.split_whitespace()
                .rev()
                .skip(1)
                .all(|word| word != "*")
        };
        if allow.iter().any(|rule| rule.trim().is_empty()) {
            return Err("the policy allows a command without words".to_owned());
        }
        if let Some(rule) = allow.iter().find(|rule| !last(rule)) {
            return Err(format!(
                "the policy's {rule:?} has a * that is not its last word"
            ));
        }
        Ok(Watch {
            timeline: Arc::new(Timeline::new()),
            allow: policy.has("allow").then_some(allow),
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        match command {
            "add" => self.add(args),
            "wait" => wait::wait(&self.timeline, args),
            "read" => self.read(args),
            "sources" => self.sources(),
            "drop" => self.drop(args),
            other => Reply::refused(format!("no command {other:?}")),
        }
    }

    fn stop(&mut self) -> Reply {
        let names: Vec<String> = (self.timeline.lock().sources.iter())
            .map(|s| s.name.clone())
            .collect();
        // The kit kills what is left once this is answered.
        let how = killed(&self.timeline.ask(&names));
        Reply::new(Reason::Done, format!("ended {} sources{how}", names.len()))
    }
}
