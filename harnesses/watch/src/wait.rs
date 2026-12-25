//! `wait`: passes the entries no wait has passed yet, in order, until one is what it looks for, something became of a
//! source, or time is up, and tells what it passed.
//!
//! It passes only the lines of the sources it looks at. The others' stay unread, so that waiting for one source to be
//! ready and then for another works in whichever order they are.

use std::fmt::Write as _;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use harness_kit::{Args, Reason, Reply, caller};
use regex_lite::Regex;
use serde::Serialize;

use crate::digest::{self, Id, Told};
use crate::process::Exit;
use crate::timeline::{
    Entry, Mode, News, Run, SHOWN_MAX, Source, State, Timeline, What, clock, over,
};
use crate::{ANSWER_MAX, TIMEOUT_MS, WAIT_MAX_MS, pattern, status, when};

/// Up to this many entries that a wait passed are told as they are. Of more, this many kinds are, at most, and of those
/// it passed over because it is to begin from now.
const VERBATIM: usize = 24;
const KINDS: usize = 16;
const KINDS_OVER: usize = 8;
/// Most lines shown of what came after a match, and of one kind from its own source.
const AFTER: usize = 12;
const ALIKE: usize = 3;
/// How many of a source's last lines are told with its end.
const LEADING: usize = 8;
/// What comes this long after a match is told with it: a trace, say. It is waited for until the source is quiet.
const FOLLOWING_MS: u64 = 400;
const QUIET_MS: u64 = 100;
/// Most entries looked at for what follows a match.
const FOLLOWING_MAX: usize = 2000;
/// Most bytes shown of the line that matched.
const MATCHED: usize = 2000;
/// How long entries are passed before the sources' threads get their turn.
const TURN: Duration = Duration::from_millis(5);
/// How long past its time a wait may go on with what was printed within it, and how long it may match what it passes
/// over, what follows a match, and what came before.
const CATCH_UP_MS: u64 = 3000;
const LOOK_BACK: Duration = Duration::from_millis(300);
/// How long half a stretch must be at the least for the sources that printed nothing in it to be told.
const SILENT_MS: u64 = 200;

/// What a wait looks for: a line that `regex` matches, of the source `name`, or of `each` whose name begins so.
struct Pattern {
    name: String,
    each: bool,
    /// Only what a run says that began no earlier than this matches.
    since: u64,
    regex: Regex,
    given: String,
}

impl Pattern {
    /// Reads `NAME=REGEX`, where `NAME` is a source's, or the beginning of some and a `*`.
    fn read(given: &str, state: &State) -> Result<Pattern, String> {
        let (name, regex) = given.split_once('=').unwrap_or_default();
        let begins = name.strip_suffix('*');
        let read = Pattern {
            name: begins.unwrap_or(name).to_owned(),
            each: begins.is_some(),
            since: 0,
            regex: pattern(regex)?,
            given: given.to_owned(),
        };
        if state.sources.iter().any(|s| read.of(&s.name)) {
            return Ok(read);
        }
        let names: Vec<&str> = state.sources.iter().map(|s| s.name.as_str()).collect();
        Err(format!(
            "a pattern is NAME=REGEX, and {given:?} begins with no source's name; the sources are {}, and * is any",
            names.join(", ")
        ))
    }

    fn of(&self, source: &str) -> bool {
        source == self.name || self.each && source.starts_with(&self.name)
    }

    fn matches(&self, source: &str, entry: &Entry) -> bool {
        entry.run >= self.since && self.fits(source, entry)
    }

    /// Whether it matches the entry, whenever that was.
    fn fits(&self, source: &str, entry: &Entry) -> bool {
        entry.what != What::Note && self.of(source) && self.regex.is_match(&entry.text)
    }
}

/// What a wait is for.
struct Wanted {
    patterns: Vec<Pattern>,
    /// What these match is never what it looks for.
    ignore: Vec<Pattern>,
    /// It looks for a line of a kind never seen, too.
    new: bool,
    /// How long nothing may happen for it to succeed, in milliseconds.
    steady: Option<u64>,
    /// It only takes what is unread: news stops it no more than time does.
    catching_up: bool,
    /// When it began, and until when it lasts, on the timeline.
    began: u64,
    until: u64,
}

impl Wanted {
    fn read(args: &Args, state: &State, began: u64) -> Result<Wanted, String> {
        let patterns = |field: &str| -> Result<Vec<Pattern>, String> {
            let given = args.texts(field).into_iter();
            given.map(|g| Pattern::read(g, state)).collect()
        };
        let (mut patterns, ignore) = (patterns("match")?, patterns("ignore")?);
        // One that names a probe is for what the probe says now.
        for pattern in patterns.iter_mut().filter(|p| !p.each) {
            let mut sources = state.sources.iter();
            if sources.any(|s| s.name == pattern.name && s.probed()) {
                pattern.since = began;
            }
        }
        let (steady, new) = (args.int("steady_ms"), args.flag("new"));
        let time = args.int("timeout_ms");
        if let (Some(steady), Some(time)) = (steady, time)
            && steady > time
        {
            return Err("steady_ms is more than timeout_ms, so it could not succeed".to_owned());
        }
        let time = time.unwrap_or(TIMEOUT_MS + steady.unwrap_or(0));
        Ok(Wanted {
            catching_up: time == 0 && patterns.is_empty() && !new,
            patterns,
            ignore,
            new,
            steady,
            began,
            // Each time is rounded down to a millisecond, so a stretch as long as the wait ends one later.
            until: began + time.min(WAIT_MAX_MS) + u64::from(steady.is_some()),
        })
    }

    /// Whether the lines of the source `name` are looked at.
    fn reads(&self, name: &str) -> bool {
        self.new || self.patterns.is_empty() || self.patterns.iter().any(|p| p.of(name))
    }

    fn ignores(&self, source: &str, entry: &Entry) -> bool {
        self.ignore.iter().any(|p| p.matches(source, entry))
    }

    /// The first of the patterns that match, but for those `but` leaves out.
    fn matched(&self, source: &str, entry: &Entry, but: impl Fn(&str) -> bool) -> Option<usize> {
        let mut patterns = self.patterns.iter();
        patterns
            .position(|p| p.matches(source, entry) && !but(&p.given))
            .filter(|_| !self.ignores(source, entry))
    }

    fn matches(&self, source: &str, entry: &Entry) -> bool {
        self.matched(source, entry, |_| false).is_some()
    }

    /// Whether `news` is ignored: every way it failed, if it did.
    fn passes(&self, source: &Source, news: &News) -> bool {
        let ignores = |e: &Entry| self.ignores(&source.name, e);
        if news.failed.is_empty() {
            ignores(&news.last)
        } else {
            news.failed.iter().all(ignores)
        }
    }

    /// Takes what became of the source since a wait last told, without the failures that are ignored. What a probe says
    /// of it, if a reply shows all of that, is not new to a later wait.
    fn take_news(&self, source: &mut Source) -> Option<News> {
        let mut news = source.take_news()?;
        news.failed.retain(|e| !self.ignores(&source.name, e));
        let answer = Arc::clone(&source.answer);
        if crate::said(&answer.lines).len() <= ANSWER_MAX {
            for line in &answer.lines {
                source.kinds.show(news.last.n, news.last.at, line);
            }
        }
        Some(news)
    }

    /// Whether the wait stops at `news`: that a source failed, or what else became of one it looks at. That a probe came
    /// to succeed ends no steady stretch.
    fn minds(&self, source: &Source, news: &News) -> bool {
        let good = self.reads(&source.name) && (self.steady.is_none() || !source.probed());
        !self.catching_up && (!news.failed.is_empty() || good) && !self.passes(source, news)
    }

    /// Whether how the source's last run ended is ignored.
    fn excuses(&self, source: &Source) -> bool {
        let exit = |(exit, at): (Exit, u64)| said(0, at, What::Exit(None), exit.to_string());
        source
            .exit
            .is_some_and(|e| self.ignores(&source.name, &exit(e)))
    }

    /// The source it looks at that has failed and is not run again, so that no stretch is steady.
    fn down<'a>(&self, state: &'a State) -> Option<&'a Source> {
        self.steady?;
        let failed = |s: &Source| s.mode == Mode::Once && s.exit.is_some_and(|(e, _)| !e.ok());
        (state.sources.iter()).find(|s| self.reads(&s.name) && failed(s) && !self.excuses(s))
    }

    /// When a stretch of `steady` ms is long enough, as things are, or why there is none. It begins once every probe
    /// succeeds and prints nothing that matches, and again when a source starts again, as one last did at `up`.
    fn due(&self, state: &State, up: u64, steady: u64, now: u64) -> Result<u64, String> {
        let mut start = self.began.max(up);
        // Since when every probe has been well, which none may say of a run that began before the stretch could.
        let mut well = 0;
        for source in state.sources.iter().filter(|s| self.reads(&s.name)) {
            let name = &source.name;
            match (source.mode, source.run, source.exit) {
                (Mode::Restart, Run::On(_, since), _)
                    if source.runs > 1 && !self.excuses(source) =>
                {
                    start = start.max(since);
                }
                (Mode::Restart, Run::Left(_) | Run::Between, Some((exit, at)))
                    if !self.excuses(source) =>
                {
                    let at = when(at);
                    return Err(format!("{name} {exit} at {at} and starts again"));
                }
                (Mode::Once | Mode::Restart, ..) => {}
                (Mode::Probe(_), _, None) => {
                    return Err(format!("{name} has not ended its first run"));
                }
                (Mode::Probe(_), _, Some((exit, _))) if !exit.ok() => {
                    return Err(format!(
                        "{name} has failed since {}: it {exit}",
                        when(source.since)
                    ));
                }
                (Mode::Probe(_), _, Some((_, at))) => {
                    let mut lines = source.answer.lines.iter();
                    let run = source.answer.began;
                    let line =
                        |l: &&String| self.matches(name, &said(run, at, What::Line, (*l).clone()));
                    if let Some(line) = lines.find(line) {
                        let mut text = String::new();
                        digest::cut(&mut text, line);
                        return Err(format!("{name} still prints {text:?}"));
                    }
                    well = well.max(source.since);
                }
            }
        }
        for source in state.sources.iter().filter(|s| self.reads(&s.name)) {
            let (name, Mode::Probe(every)) = (&source.name, source.mode) else {
                continue;
            };
            // It must have succeeded within the stretch, and not hang at its end.
            if source.answer.began < start || source.exit.is_some_and(|(_, at)| at < well) {
                let start = when(start.max(well));
                return Err(format!("{name} has not run again since {start}"));
            }
            if let Run::On(_, since) = source.run
                && u128::from(now.saturating_sub(since)) > every.as_millis()
            {
                return Err(format!(
                    "{name} has run since {}, and has not ended",
                    when(since)
                ));
            }
        }
        Ok(start.max(well) + steady + 1)
    }

    /// What the wait stops at, of what the probes its patterns name say now: what they print and how they end, changed
    /// or not, in a run that began since the wait did.
    fn answered(&self, state: &State) -> Option<Hit> {
        if self.steady.is_some() {
            return None;
        }
        for (i, pattern) in self.patterns.iter().enumerate() {
            let named = |s: &&Source| s.probed() && !pattern.each && pattern.name == s.name;
            let Some(source) = state.sources.iter().find(named) else {
                continue;
            };
            let Some((exit, at)) = source.exit.filter(|_| source.answer.began >= self.began) else {
                continue;
            };
            let lines = source.answer.lines.iter().map(|l| (What::Line, l.clone()));
            let says = lines.chain([(What::Exit(exit.status()), exit.to_string())]);
            let mut says = says.map(|(what, text)| said(source.answer.began, at, what, text));
            let name = &source.name;
            if let Some(mut entry) =
                says.find(|e| pattern.matches(name, e) && !self.ignores(name, e))
            {
                // It is the line it was when it was printed first.
                let mut entries = source.entries.iter().rev();
                let first = entries.find(|e| e.what == entry.what && e.text == entry.text);
                entry.n = first.map_or(0, |e| e.n);
                let source = name.clone();
                let why = Why::Pattern(i);
                return Some(Hit { source, entry, why });
            }
        }
        None
    }
}

/// What a run that began at `run` said at `at`, as an entry without a number.
fn said(run: u64, at: u64, what: What, text: String) -> Entry {
    let n = 0;
    Entry {
        n,
        at,
        run,
        what,
        text,
    }
}

/// What a wait passed.
#[derive(Default)]
struct Passed {
    /// The first entries to tell, by number and the place of their source: one more than are told as they are.
    entries: Vec<(u64, usize)>,
    /// How many lines were ignored, which are only counted.
    ignored: u64,
    /// When a source last started again after an end that is not ignored.
    up: u64,
}

/// What a wait stopped at.
struct Hit {
    source: String,
    entry: Entry,
    why: Why,
}

enum Why {
    Pattern(usize),
    New,
    News(News),
}

#[derive(Serialize)]
struct Facts<'a> {
    /// Milliseconds since the session began.
    now: u64,
    /// The entry the wait stopped at, its source, the pattern it matched and the exit status it tells.
    line: Option<u64>,
    source: Option<&'a str>,
    pattern: Option<&'a str>,
    exit: Option<i32>,
    unread: usize,
}

/// Passes entries up to number `upto`, for a turn at most: the hit, if there is one, and whether that was all of them.
fn pass(state: &mut State, wanted: &Wanted, passed: &mut Passed, upto: u64) -> (Option<Hit>, bool) {
    let turn = Instant::now() + TURN;
    let State { sources, shown, .. } = state;
    // Whether each source's lines are read, and the place of its next.
    let mut next: Vec<(bool, usize)> = (sources.iter())
        .map(|s| {
            (
                wanted.reads(&s.name),
                s.entries.partition_point(|e| e.n <= s.seen),
            )
        })
        .collect();
    loop {
        let mut first: Option<(u64, bool, usize)> = None;
        for (i, (source, (read, at))) in sources.iter().zip(&next).enumerate() {
            let line = (source.entries.get(*at).filter(|_| *read)).map(|e| (e.n, false, i));
            let news = source.news.as_ref().filter(|n| wanted.minds(source, n));
            first = first
                .into_iter()
                .chain(line)
                .chain(news.map(|n| (n.n, true, i)))
                .min();
        }
        let Some((n, is_news, i)) = first.filter(|(n, ..)| *n <= upto) else {
            return (None, true);
        };
        let (Some(source), Some((_, at))) = (sources.get_mut(i), next.get_mut(i)) else {
            return (None, true);
        };
        let hit = |source: &Source, entry: Entry, why| {
            let source = source.name.clone();
            (Some(Hit { source, entry, why }), false)
        };
        if is_news {
            if let Some(news) = wanted.take_news(source) {
                return hit(source, news.last.clone(), Why::News(news));
            }
            continue;
        }
        let Some(entry) = source.entries.get(*at).cloned() else {
            return (None, true);
        };
        if entry.what == What::Note && source.mode == Mode::Restart {
            let mut ends = source.entries.range(..*at).rev();
            let end = ends.find(|e| matches!(e.what, What::Exit(_)));
            if end.is_some_and(|e| !wanted.ignores(&source.name, e)) {
                passed.up = entry.at;
            }
        }
        *at += 1;
        source.seen = n;
        if entry.what == What::Line && wanted.ignores(&source.name, &entry) {
            passed.ignored += 1;
            if Instant::now() >= turn {
                return (None, false);
            }
            continue;
        }
        // Shown already by a wait that stopped before it: counted then, and no news to the pattern of that wait.
        let told: Vec<&str> = (shown.iter().filter(|(shown, _)| *shown == n))
            .map(|(_, given)| given.as_str())
            .collect();
        if let Some(pattern) = wanted.matched(&source.name, &entry, |given| told.contains(&given)) {
            if source.news.as_ref().is_some_and(|news| news.last.n == n) {
                source.take_news();
            }
            return hit(source, entry, Why::Pattern(pattern));
        }
        let new = told.is_empty() && source.kinds.add(n, entry.at, &kind(&entry));
        if new && wanted.new && entry.what == What::Line {
            return hit(source, entry, Why::New);
        }
        if told.is_empty() && passed.entries.len() <= VERBATIM {
            passed.entries.push((n, i));
        }
        if Instant::now() >= turn {
            return (None, false);
        }
    }
}

/// Passes over the lines no wait has passed, telling how many there were and which kinds of them no wait has told, and
/// how any probe turned meanwhile. They are no news from then on. The end of a source is not passed over.
fn pass_over(state: &mut State, wanted: &Wanted) -> View {
    let until = Instant::now() + LOOK_BACK;
    let (mut lines, mut matching, mut lost, mut all) = (0, 0, 0, true);
    let mut turns = String::new();
    for source in state.sources.iter_mut().filter(|s| s.probed()) {
        if let Some(news) = wanted.take_news(source) {
            let _ = writeln!(turns, "  {}, before this wait", became(&source.name, &news));
        }
    }
    let sources = state.sources.iter_mut();
    for source in sources.filter(|s| wanted.reads(&s.name)) {
        let at = source.entries.partition_point(|e| e.n <= source.seen);
        for e in source.entries.range(at..) {
            lines += u64::from(e.what == What::Line);
            source.kinds.add(e.n, e.at, &kind(e));
            all = all && Instant::now() < until;
            let fits = |p: &Pattern| p.fits(&source.name, e);
            let fits = all && wanted.patterns.iter().any(fits) && !wanted.ignores(&source.name, e);
            matching += u64::from(fits);
        }
        source.kinds.learn();
        source.seen = source.newest();
        lost += std::mem::take(&mut source.lost);
    }
    let digests = state.sources.iter_mut();
    let digests = digests.map(|s| (s.name.as_str(), &mut s.kinds));
    let mut told = digest::tell(digests, KINDS_OVER, false);
    told.known = (0, 0);
    let mut kinds = View::default();
    kinds.told(&told, None);
    let mut text = String::new();
    if lines + lost > 0 {
        let _ = write!(text, "  {} unread lines passed over", lines + lost);
        if lost > 0 {
            let _ = write!(text, ", {lost} of them lost before that");
        }
        if !wanted.patterns.is_empty() {
            let least = if all { "" } else { "at least " };
            let _ = write!(text, ", {least}{matching} of them matching");
        }
        text.push('\n');
    }
    for line in kinds.text.lines() {
        let _ = writeln!(text, "  {line}");
    }
    kinds.text = text + &turns;
    kinds
}

/// Why nothing can come any more, if so: every source it looks at has ended.
fn no_more(state: &mut State, wanted: &Wanted) -> Option<String> {
    let mut sources = state.sources.iter_mut().filter(|s| wanted.reads(&s.name));
    let mut ends = Vec::new();
    if sources.any(|s| s.run != Run::Over) {
        return None;
    }
    for source in state.sources.iter_mut().filter(|s| wanted.reads(&s.name)) {
        ends.push(format!("{} {}", source.name, ended(source)));
        source.take_news();
    }
    Some(format!("nothing left to wait for: {}", ends.join(", ")))
}

fn ended(source: &Source) -> String {
    let exit = source
        .exit
        .map(|(exit, at)| format!("{exit} at {}", when(at)));
    exit.unwrap_or_default()
}

/// Where a line that a wait looked for in vain was before it, if one has been passed since its source was added.
fn earlier(state: &State, wanted: &Wanted) -> String {
    let until = Instant::now() + LOOK_BACK;
    let mut newest: Option<(&str, &Entry)> = None;
    for source in state.sources.iter().filter(|s| wanted.reads(&s.name)) {
        let since = newest.map_or(0, |(_, e)| e.n).max(source.before);
        let back = source.entries.iter().rev();
        let found = back
            .take_while(|e| e.n > since && Instant::now() < until)
            .find(|e| wanted.patterns.iter().any(|p| p.fits(&source.name, e)));
        newest = found.map(|e| (source.name.as_str(), e)).or(newest);
    }
    newest.map_or_else(String::new, |(source, e)| {
        format!(
            "; the last match was {source}'s #{} at {}, passed before",
            e.n,
            when(e.at)
        )
    })
}

/// Why a wait stopped, and at what.
struct Stopped {
    reason: Reason,
    detail: String,
    hit: Option<Hit>,
}

/// Passes entries until one is what the wait stops at, none can come any more, or its time is up.
fn look<'a>(
    timeline: &'a Timeline,
    mut state: MutexGuard<'a, State>,
    wanted: &Wanted,
    passed: &mut Passed,
) -> (Stopped, MutexGuard<'a, State>) {
    let stop = |reason, detail: String| Stopped {
        reason,
        detail,
        hit: None,
    };
    // Once time is up, the newest entry there was then: the wait goes on up to it, so that it never calls quiet what
    // it did not look at.
    let mut last = None;
    loop {
        let (mut hit, all) = pass(&mut state, wanted, passed, last.unwrap_or(u64::MAX));
        if all && hit.is_none() {
            hit = wanted.answered(&state);
        }
        if let Some(hit) = hit {
            let (reason, detail) = stopped_at(&hit, wanted);
            let hit = Some(hit);
            return (
                Stopped {
                    reason,
                    detail,
                    hit,
                },
                state,
            );
        }
        if over() {
            let detail =
                "the wait was cut short, as its caller has gone or a stop waits".to_owned();
            return (stop(Reason::Bound, detail), state);
        }
        let now = timeline.now();
        if !all {
            if now >= wanted.until + CATCH_UP_MS {
                let detail = "time is up, with lines printed in it still unread".to_owned();
                return (stop(Reason::Bound, detail), state);
            }
            state = timeline.give_way(state);
            continue;
        }
        if let Some(source) = wanted.down(&state) {
            let (name, ended) = (&source.name, ended(source));
            let detail = format!("not steady: {name} {ended}; add it again, drop it, or ignore it");
            return (stop(Reason::Changed, detail), state);
        }
        if !wanted.catching_up
            && let Some(why) = no_more(&mut state, wanted)
        {
            return (stop(Reason::Ended, why), state);
        }
        let due = wanted
            .steady
            .map(|steady| (steady, wanted.due(&state, passed.up, steady, now)));
        if last.is_some() {
            if let Some((steady, Ok(due))) = &due
                && now >= *due
            {
                let detail = format!("{} for {steady} ms", nothing(wanted));
                return (stop(Reason::Done, detail), state);
            }
            if wanted.catching_up {
                let detail = "every unread line is passed".to_owned();
                return (stop(Reason::Done, detail), state);
            }
            if now >= wanted.until {
                let time = wanted.until - wanted.began;
                let detail = match due {
                    None => format!("{} for {time} ms", nothing(wanted)),
                    Some((_, Err(why))) => format!("not steady after {time} ms: {why}"),
                    Some((steady, Ok(due))) => {
                        let since = when(due.saturating_sub(steady + 1));
                        format!("not steady after {time} ms: all has been well only since {since}")
                    }
                };
                return (stop(Reason::Bound, detail), state);
            }
            last = None;
        }
        let until = match due {
            Some((_, Ok(due))) => due.min(wanted.until),
            _ => wanted.until,
        };
        if now >= until {
            state = timeline.settle(state, wanted.until + CATCH_UP_MS);
            last = Some(state.newest);
        } else {
            state = timeline.wait(state, until);
        }
    }
}

fn nothing(wanted: &Wanted) -> &'static str {
    match (wanted.patterns.is_empty(), wanted.new) {
        (true, false) => "no source ended",
        (false, false) => "nothing matched and no source ended",
        (true, true) => "nothing new came and no source ended",
        (false, true) => "nothing matched, nothing new came and no source ended",
    }
}

/// How a wait that stopped at `hit` answers. A match is what it was for, unless it was for a steady stretch; news never
/// is.
fn stopped_at(hit: &Hit, wanted: &Wanted) -> (Reason, String) {
    let at = hit.entry.at;
    let early = if at <= wanted.began {
        ", before this wait"
    } else {
        ""
    };
    let detail = match &hit.why {
        Why::Pattern(i) => {
            let regex = wanted.patterns.get(*i).map_or("", |p| p.regex.as_str());
            format!("{} matched {regex:?} at {}{early}", hit.source, when(at))
        }
        Why::New => format!(
            "{} printed a new kind of line at {}{early}",
            hit.source,
            when(at)
        ),
        Why::News(news) => format!("{}{early}", became(&hit.source, news)),
    };
    let found = matches!(hit.why, Why::Pattern(_)) && wanted.steady.is_none();
    (if found { Reason::Done } else { Reason::Changed }, detail)
}

/// What became of `source`, in words.
pub(crate) fn became(source: &str, news: &News) -> String {
    let mut text = source.to_owned();
    if news.count > 1 {
        let _ = write!(text, " turned {} times", news.count);
        if let Some(failed) = news.failed.last().filter(|f| f.n != news.last.n) {
            let _ = write!(text, ", {} at {}", failed.text, when(failed.at));
        }
        text.push_str(" and last");
    }
    let _ = write!(text, " {} at {}", news.last.text, when(news.last.at));
    text
}

pub(crate) fn wait(timeline: &Timeline, args: &Args) -> Reply {
    let reply = timeline.attended(|| attended(timeline, args));
    reply.unwrap_or_else(|e| Reply::error(format!("cannot wait: {e}")))
}

fn attended(timeline: &Timeline, args: &Args) -> Reply {
    let mut state = timeline.lock();
    if state.sources.is_empty() {
        return Reply::refused("there is no source to wait for; add one");
    }
    let wanted = match Wanted::read(args, &state, timeline.now()) {
        Ok(wanted) => wanted,
        Err(why) => return Reply::refused(why),
    };
    let before = state.before();
    let mut view = if args.flag("from_now") {
        pass_over(&mut state, &wanted)
    } else {
        View::default()
    };
    let mut passed = Passed::default();
    let stopped;
    (stopped, state) = look(timeline, state, &wanted, &mut passed);
    let Stopped {
        mut reason,
        mut detail,
        hit,
    } = stopped;
    if let Some(hit) = hit.as_ref().filter(|h| !matches!(h.why, Why::News(_))) {
        state = follows(timeline, state, hit);
    }
    view.passed(&mut state, passed, hit.as_ref().map(|h| h.entry.n));
    if let Some(hit) = &hit {
        view.hit(&mut state, &wanted, hit);
    }
    // What else became of any source is told now, and stops no other wait.
    let mut news = Vec::new();
    for source in &mut state.sources {
        if source
            .news
            .as_ref()
            .is_some_and(|n| !wanted.passes(source, n))
            && let Some(last) = wanted.take_news(source)
        {
            let _ = write!(detail, "; {}", became(&source.name, &last));
            news.push(source.name.clone());
        }
    }
    if wanted.catching_up && !news.is_empty() {
        reason = Reason::Changed;
    }
    let now = timeline.now();
    let (gaps, unseen) = unseen(&state, &wanted);
    // A stretch is not steady when part of it was not looked at. It began again after each restart.
    if !unseen.is_empty() && reason == Reason::Done && hit.is_none() && wanted.steady.is_some() {
        reason = Reason::Bound;
    }
    if !(gaps.is_empty() && unseen.is_empty()) {
        let unseen = [gaps, unseen].concat().join("; ");
        let _ = write!(detail, "; not seen: {unseen}");
    }
    if hit.is_none() && wanted.steady.is_some() {
        detail.push_str(&silent(&state, &wanted, now));
    }
    if hit.is_none() && !wanted.patterns.is_empty() {
        detail.push_str(&earlier(&state, &wanted));
    }
    let _ = write!(view.text, "sources at {}, {}:", when(now), clock());
    let mut others = 0;
    for source in &state.sources {
        let read = wanted.reads(&source.name);
        let failed = !source.probed() && matches!(source.run, Run::On(..));
        let fine = failed || source.exit.is_none_or(|(e, _)| e.ok());
        if read || !fine || news.contains(&source.name) {
            let _ = write!(view.text, "\n  {}: {}", source.name, status(source, now));
        } else {
            others += 1;
        }
    }
    if others > 0 {
        let _ = write!(view.text, "\n  {others} not looked at, and none has failed");
    }
    let facts = Facts {
        now,
        line: hit.as_ref().map(|h| h.entry.n).filter(|n| *n > 0),
        source: hit.as_ref().map(|h| h.source.as_str()),
        pattern: hit.as_ref().and_then(|h| match h.why {
            Why::Pattern(i) => wanted.patterns.get(i).map(|p| p.given.as_str()),
            _ => None,
        }),
        exit: hit.as_ref().and_then(|h| match h.entry.what {
            What::Exit(status) => status,
            _ => None,
        }),
        unread: state.sources.iter().map(|s| s.after(s.seen).count()).sum(),
    };
    let reply = Reply::new(reason, detail).view(view.text).facts(&facts);
    // What nobody was told is told by the next wait.
    if caller::gone() {
        state.restore(before);
    } else {
        state.told();
        for source in state.sources.iter_mut().filter(|s| wanted.reads(&s.name)) {
            source.mark();
        }
    }
    reply
}

/// Waits for what follows the hit, until its source is quiet.
fn follows<'a>(
    timeline: &'a Timeline,
    mut state: MutexGuard<'a, State>,
    hit: &Hit,
) -> MutexGuard<'a, State> {
    let until = hit.entry.at + FOLLOWING_MS;
    while let Some(source) = state.find(&hit.source) {
        let quiet = source.last.unwrap_or_default().max(hit.entry.at) + QUIET_MS;
        if source.run == Run::Over || timeline.now() >= quiet.min(until) || over() {
            break;
        }
        state = timeline.wait(state, quiet.min(until));
    }
    state
}

/// What tells an entry's kind: what the harness says of a source is of no kind with what it printed.
fn kind(entry: &Entry) -> String {
    match entry.what {
        What::Line => entry.text.clone(),
        What::Exit(_) | What::Note => format!("-- {}", entry.text),
    }
}

/// Writes one entry as a line of the view: `text` after the source's name and a colon, or without one if the harness
/// says it of the source, as no name holds a space.
pub(crate) fn put(view: &mut String, mark: &str, source: &str, entry: &Entry, text: &str) {
    let colon = if entry.what == What::Line { ":" } else { "" };
    let _ = writeln!(
        view,
        "{mark}#{} {} {source}{colon} {text}",
        entry.n,
        when(entry.at)
    );
}

/// An entry's text, cut, and whether it was.
fn brief(entry: &Entry) -> (String, bool) {
    let mut text = String::new();
    digest::cut(&mut text, &entry.text);
    let whole = text == entry.text;
    (text, !whole)
}

/// The text of an entry that matched, cut around what matched if it is long.
fn around(entry: &Entry, pattern: Option<&Pattern>) -> String {
    let text = entry.text.as_str();
    if text.len() <= MATCHED {
        return text.to_owned();
    }
    let found = pattern
        .and_then(|p| p.regex.find(text))
        .map_or(0, |m| m.start());
    let whole = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let from = whole(found.saturating_sub(MATCHED / 4).min(text.len() - MATCHED));
    let to = whole((from + MATCHED).min(text.len()));
    let mut cut = String::new();
    if from > 0 {
        let _ = write!(cut, "({from} bytes)… ");
    }
    cut.push_str(text.get(from..to).unwrap_or_default());
    if to < text.len() {
        let _ = write!(cut, " …({} bytes)", text.len() - to);
    }
    cut
}

/// The view of a reply, and what it shows: the entries, and the kinds of line of each source.
#[derive(Default)]
struct View {
    text: String,
    entries: Vec<u64>,
    kinds: Vec<(String, Id)>,
}

impl View {
    /// Shows an entry, and says whether whole.
    fn show(&mut self, source: &Source, entry: &Entry) -> bool {
        let (text, cut) = brief(entry);
        put(&mut self.text, "  ", &source.name, entry, &text);
        self.entries.push(entry.n);
        self.kinds
            .push((source.name.clone(), source.kinds.kind(&kind(entry)).0));
        !cut
    }

    /// How many lines of the kind of `entry` it shows.
    fn alike(&self, source: &Source, entry: &Entry) -> usize {
        let kind = source.kinds.kind(&kind(entry)).0;
        let same = |(name, id): &&(String, Id)| *name == source.name && *id == kind;
        self.kinds.iter().filter(same).count()
    }

    /// Tells what was passed, but for entry `hit`, which is shown itself: a few entries as they are, and many by kind.
    fn passed(&mut self, state: &mut State, passed: Passed, hit: Option<u64>) {
        if passed.ignored > 0 {
            let _ = writeln!(self.text, "  {} lines ignored", passed.ignored);
        }
        let few = passed.entries.len() <= VERBATIM;
        let sources = state.sources.iter_mut();
        let digests = sources.map(|s| (s.name.as_str(), &mut s.kinds));
        let told = digest::tell(digests, if few { usize::MAX } else { KINDS }, true);
        if !few {
            return self.told(&told, hit);
        }
        let but = |(n, _): &(u64, usize)| Some(*n) != hit;
        for (n, i) in passed.entries.into_iter().filter(but) {
            if let Some(source) = state.sources.get(i)
                && let Some(entry) = source.after(n - 1).next().filter(|e| e.n == n)
            {
                self.show(source, entry);
            }
        }
    }

    fn told(&mut self, told: &Told, hit: Option<u64>) {
        let (lines, known) = told.known;
        if lines > 0 {
            let _ = writeln!(self.text, "  {lines} lines of {known} known kinds");
        }
        for (source, k) in told.kinds.iter().filter(|(_, k)| Some(k.first.0) != hit) {
            self.kinds.push((source.clone(), k.id.clone()));
            let ((first, began), (last, at)) = (k.first, k.last);
            let (text, note) = match k.text.strip_prefix("-- ") {
                Some(note) => (note, ""),
                None => (k.text.as_str(), ":"),
            };
            let place = if k.count == 1 {
                self.entries.push(first);
                format!("#{first} {}", when(began))
            } else {
                format!("{}x #{first}-#{last} {}-{}", k.count, when(began), when(at))
            };
            let _ = writeln!(self.text, "  {place} {source}{note} {text}");
        }
        for (source, rest) in &told.more {
            let (lines, kinds, first, last) = (rest.lines, rest.kinds, rest.first, rest.last);
            let _ = writeln!(
                self.text,
                "  {lines} lines of {kinds} more new kinds not shown, of {source}, #{first}-#{last}"
            );
        }
    }

    /// Shows the hit, with what led to a source's end, and what came after a line.
    fn hit(&mut self, state: &mut State, wanted: &Wanted, hit: &Hit) {
        let e = &hit.entry;
        if matches!(e.what, What::Exit(_))
            && let Some(source) = state.find(&hit.source)
        {
            let end = source.entries.partition_point(|led| led.n < e.n);
            // Of the run that ended, not of one before it.
            let led = source
                .entries
                .range(..end)
                .rev()
                .take_while(|led| led.what == What::Line);
            let led: Vec<Entry> = led.take(LEADING).cloned().collect();
            for led in led.into_iter().rev() {
                // They are told, though a wait that looks at the source passes them yet.
                if !self.entries.contains(&led.n) && self.show(source, &led) {
                    source.kinds.show(led.n, led.at, &kind(&led));
                }
            }
        }
        let pattern = match hit.why {
            Why::Pattern(i) => wanted.patterns.get(i),
            Why::New | Why::News(_) => None,
        };
        put(&mut self.text, "> ", &hit.source, e, &around(e, pattern));
        if let Some(source) = state.find(&hit.source) {
            source.kinds.show(e.n, e.at, &kind(e));
            self.kinds
                .push((source.name.clone(), source.kinds.kind(&kind(e)).0));
        }
        if !matches!(hit.why, Why::News(_)) {
            self.after(state, wanted, hit, pattern);
        }
    }

    /// Shows what came soon after the hit: a few lines of each kind from its own source, as of a trace, and what is new
    /// from others. It says how much of the rest matches too. Nothing of it is passed, so that another wait finds it.
    fn after(&mut self, state: &mut State, wanted: &Wanted, hit: &Hit, given: Option<&Pattern>) {
        let until = hit.entry.at + FOLLOWING_MS;
        let mut after: Vec<(u64, usize)> = Vec::new();
        for (i, source) in state.sources.iter().enumerate() {
            if wanted.reads(&source.name) {
                let near = source.after(source.seen.max(hit.entry.n));
                let near = near.take_while(|e| e.at <= until).take(FOLLOWING_MAX);
                after.extend(near.map(|e| (e.n, i)));
            }
        }
        after.sort_unstable();
        let mut all = after.len() < FOLLOWING_MAX;
        let budget = Instant::now() + LOOK_BACK;
        let (mut shown, mut more) = (0, 0);
        for (n, i) in after {
            let Some(source) = state.sources.get_mut(i) else {
                continue;
            };
            let Some(e) = source.after(n - 1).next().cloned() else {
                continue;
            };
            let alike = self.alike(source, &e);
            let tell = if source.name == hit.source {
                alike <= ALIKE
            } else {
                alike == 0 && !source.kinds.kind(&kind(&e)).1
            };
            if shown < AFTER && tell {
                shown += 1;
                let whole = self.show(source, &e);
                source.kinds.show(n, e.at, &kind(&e));
                // One that is cut may have been cut where it matches.
                if whole {
                    let given = given.map(|p| p.given.clone()).unwrap_or_default();
                    state.shown.push_back((n, given));
                }
                continue;
            }
            all = all && Instant::now() < budget;
            let matches =
                |p: &Pattern| p.matches(&source.name, &e) && !wanted.ignores(&source.name, &e);
            more += usize::from(all && given.is_some_and(matches));
        }
        while state.shown.len() > SHOWN_MAX {
            state.shown.pop_front();
        }
        if more > 0 {
            let least = if all { "" } else { "at least " };
            let _ = writeln!(self.text, "  {least}{more} unread lines after it match too");
        }
    }
}

/// What the wait did not see: the gaps of a source that restarted; and lines that went before it came to them, or could
/// not be compared.
fn unseen(state: &State, wanted: &Wanted) -> (Vec<String>, Vec<String>) {
    let (mut gaps, mut unseen) = (Vec::new(), Vec::new());
    for source in state.sources.iter().filter(|s| wanted.reads(&s.name)) {
        let (name, lost, times) = (&source.name, source.lost, source.restarts());
        if lost > 0 {
            unseen.push(format!(
                "{lost} lines of {name}, printed faster than they were read"
            ));
        }
        if times > 0 {
            gaps.push(format!("what {name} did while it restarted, {times} times"));
        }
        if source.uncompared > 0 {
            let lines = source.uncompared;
            unseen.push(format!(
                "{lines} lines of {name}, whose runs print too many to compare"
            ));
        }
    }
    (gaps, unseen)
}

/// The sources that printed nothing for at least half of a steady stretch that ends `now`, and for how long.
fn silent(state: &State, wanted: &Wanted, now: u64) -> String {
    let half = wanted.steady.unwrap_or(0) / 2;
    if half < SILENT_MS {
        return String::new();
    }
    let since = |s: &Source| match s.run {
        Run::On(_, since) => now.saturating_sub(s.last.unwrap_or(0).max(since)),
        _ => 0,
    };
    let quiet: Vec<String> = (state.sources.iter())
        .filter(|s| wanted.reads(&s.name) && !s.probed() && since(s) >= half)
        .map(|s| format!("{} for {}", s.name, when(since(s))))
        .collect();
    if quiet.is_empty() {
        String::new()
    } else {
        format!("; printed nothing: {}", quiet.join(", "))
    }
}
