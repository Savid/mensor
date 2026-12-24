//! `wait`: passes the entries no wait has passed yet, in order, until one is what it looks for, something became of a
//! source, or time is up, and tells what it passed.
//!
//! It passes only the lines of the sources it looks at. The others' stay unread, so that waiting for one source to be
//! ready and then for another works in whichever order they are.

use std::fmt::Write as _;
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use harness_kit::{Args, Reason, Reply, reply::clip};
use regex_lite::Regex;
use serde::Serialize;

use crate::digest::{self, Id, KINDS_MAX, Newness, Told};
use crate::timeline::{Entry, Mode, News, Run, Shown, Source, State, Timeline, What};
use crate::{TIMEOUT_MS, WAIT_MAX_MS, pattern, status, when};

/// Most new kinds of line told of what came before a match, and most lines shown of what came after it.
const KINDS: usize = 16;
const AFTER: usize = 12;
/// How many of a source's last lines are told with its end.
const LEADING: usize = 5;
/// What comes this long after a match is told with it: a trace, say. It is waited for until the source is quiet.
const FOLLOWING_MS: u64 = 400;
const QUIET_MS: u64 = 100;
/// Most entries looked at for what follows a match.
const FOLLOWING_MAX: usize = 2000;
/// Most bytes shown of the line that matched.
const MATCHED: usize = 2000;
/// How long entries are passed before the sources' threads get their turn.
const TURN: Duration = Duration::from_millis(5);
/// How long past its time a wait may go on with what was printed within it, and how long it may look at what it
/// passes over, and for where an earlier match was.
const CATCH_UP_MS: u64 = 3000;
const LOOK_BACK: Duration = Duration::from_millis(300);

/// What a wait looks for: a line of `source`, or of any, that `regex` matches.
struct Pattern {
    source: Option<String>,
    regex: Regex,
    given: String,
}

impl Pattern {
    /// Reads `NAME=REGEX`, where `NAME` is a source's or `*`.
    fn read(given: &str, state: &mut State) -> Result<Pattern, String> {
        let source = match given.split_once('=') {
            Some(("*", _)) => None,
            Some((name, _)) if state.find(name).is_some() => Some(name.to_owned()),
            _ => {
                let names: Vec<&str> = state.sources.iter().map(|s| s.name.as_str()).collect();
                return Err(format!(
                    "a pattern is NAME=REGEX, and {given:?} begins with no source's name; the sources are {}, and * is any",
                    names.join(", ")
                ));
            }
        };
        let regex = pattern(given.split_once('=').map_or("", |(_, regex)| regex))?;
        Ok(Pattern {
            source,
            regex,
            given: given.to_owned(),
        })
    }

    fn of(&self, source: &str) -> bool {
        self.source.as_deref().is_none_or(|s| s == source)
    }

    fn matches(&self, source: &str, entry: &Entry) -> bool {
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
    fn read(args: &Args, state: &mut State, began: u64) -> Result<Wanted, String> {
        let mut patterns = |field: &str| -> Result<Vec<Pattern>, String> {
            let given = args.texts(field).into_iter();
            given.map(|g| Pattern::read(g, state)).collect()
        };
        let (patterns, ignore) = (patterns("match")?, patterns("ignore")?);
        let (steady, new) = (args.int("steady_ms"), args.flag("new"));
        let time = (args.int("timeout_ms")).unwrap_or(TIMEOUT_MS + steady.unwrap_or(0));
        Ok(Wanted {
            catching_up: time == 0 && patterns.is_empty() && !new && steady.is_none(),
            patterns,
            ignore,
            new,
            steady,
            began,
            until: began + time.min(WAIT_MAX_MS),
        })
    }

    /// Whether the lines of the source `name` are looked at.
    fn reads(&self, name: &str) -> bool {
        self.new || self.patterns.is_empty() || self.patterns.iter().any(|p| p.of(name))
    }

    fn ignores(&self, source: &str, entry: &Entry) -> bool {
        self.ignore.iter().any(|p| p.matches(source, entry))
    }

    /// The first of the patterns that match, but for the one given as `but`.
    fn matched(&self, source: &str, entry: &Entry, but: Option<&str>) -> Option<usize> {
        let mut patterns = self.patterns.iter();
        patterns
            .position(|p| but != Some(p.given.as_str()) && p.matches(source, entry))
            .filter(|_| !self.ignores(source, entry))
    }

    /// Whether how the source's last run ended is ignored.
    fn excuses(&self, source: &Source) -> bool {
        source.exit.is_some_and(|(exit, at)| {
            let entry = Entry {
                n: 0,
                at,
                what: What::Exit,
                text: exit.to_string(),
            };
            self.ignores(&source.name, &entry)
        })
    }

    /// Whether the wait stops at `news`: not where a probe came to succeed, if it waits for a steady stretch.
    fn minds(&self, source: &Source, news: &News) -> bool {
        !self.catching_up
            && (news.failed || self.steady.is_none() || !source.probed())
            && !self.ignores(&source.name, &news.last)
    }

    /// The sources it looks at whose state is not ignored.
    fn watched<'a>(&'a self, state: &'a State) -> impl Iterator<Item = &'a Source> {
        let sources = state.sources.iter();
        sources.filter(|s| self.reads(&s.name) && !self.excuses(s))
    }

    /// When the steady stretch is long enough, as things are: none, if a source it looks at is not up. It begins once
    /// every probe succeeds, and again when a source starts again. A millisecond is added, as each is rounded down.
    fn due(&self, state: &State) -> Option<u64> {
        let steady = self.steady?;
        let mut start = self.began;
        for source in self.watched(state) {
            let since = match (source.mode, source.run, source.exit) {
                (Mode::Restart, Run::On(_, since), _) if source.runs > 1 => since,
                (Mode::Once, ..) | (Mode::Restart, Run::On(..), _) => continue,
                (Mode::Probe(_), _, Some((exit, _))) if exit.ok() => source.since,
                _ => return None,
            };
            start = start.max(since);
        }
        // A probe must have succeeded within the stretch too, not only before it.
        let probed = |s: &Source| !s.probed() || s.exit.is_some_and(|(_, at)| at >= start);
        self.watched(state)
            .all(probed)
            .then_some(start + steady + 1)
    }

    /// The source it looks at that has failed and is not run again, so that no stretch is steady.
    fn down<'a>(&'a self, state: &'a State) -> Option<&'a Source> {
        let failed = |s: &&Source| s.run == Run::Over && s.exit.is_none_or(|(exit, _)| !exit.ok());
        self.steady.and_then(|_| self.watched(state).find(failed))
    }

    /// Why the stretch was not steady, once time is up.
    fn unsteady(&self, state: &State, now: u64) -> String {
        let mut why = Vec::new();
        for source in self.watched(state) {
            let name = &source.name;
            match (source.mode, source.exit) {
                (Mode::Probe(_), None) => why.push(format!("{name} has not ended its first run")),
                (Mode::Probe(_), Some((exit, _))) if !exit.ok() => {
                    why.push(format!(
                        "{name} has failed since {}: it {exit}",
                        when(source.since)
                    ));
                }
                (Mode::Restart, Some((exit, at)))
                    if source.restarts() > 0 || source.run == Run::Between =>
                {
                    why.push(format!(
                        "{name} {exit} at {} and was started again",
                        when(at)
                    ));
                }
                _ => {}
            }
        }
        if why.is_empty() {
            why.push("the stretch began too late".to_owned());
        }
        let time = now.saturating_sub(self.began);
        format!("not steady after {time} ms: {}", why.join("; "))
    }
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
fn pass(state: &mut State, wanted: &Wanted, upto: u64) -> (Option<Hit>, bool) {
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
            let news =
                (source.news.as_ref().filter(|n| wanted.minds(source, n))).map(|n| (n.n, true, i));
            first = first.into_iter().chain(line).chain(news).min();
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
            if let Some(news) = source.news.take() {
                return hit(source, news.last.clone(), Why::News(news));
            }
            continue;
        }
        let Some(entry) = source.entries.get(*at).cloned() else {
            return (None, true);
        };
        *at += 1;
        source.seen = n;
        // Shown already by the last wait that stopped: counted then, and no news to its pattern.
        let told = shown.lines.contains(&n);
        let but = told.then_some(shown.given.as_str());
        if let Some(pattern) = wanted.matched(&source.name, &entry, but) {
            if source.news.as_ref().is_some_and(|news| news.last.n == n) {
                source.news = None;
            }
            return hit(source, entry, Why::Pattern(pattern));
        }
        let newness = if told {
            Newness::Known
        } else {
            source.kinds.add(n, entry.at, &display(&entry))
        };
        let new = wanted.new && newness == Newness::New && entry.what == What::Line;
        if new && !wanted.ignores(&source.name, &entry) {
            return hit(source, entry, Why::New);
        }
        if Instant::now() >= turn {
            return (None, false);
        }
    }
}

/// Passes over the lines no wait has passed, saying how many there were. Their kinds are no news from then on, and
/// neither is how a probe came to be as it is. The end of a source is not passed over.
fn pass_over(state: &mut State, wanted: &Wanted) -> String {
    let until = Instant::now() + LOOK_BACK;
    let (mut lines, mut matching, mut lost, mut all) = (0, 0, 0, true);
    let sources = state.sources.iter_mut();
    for source in sources.filter(|s| wanted.reads(&s.name)) {
        let at = source.entries.partition_point(|e| e.n <= source.seen);
        let Source {
            entries,
            kinds,
            name,
            ..
        } = source;
        for e in entries.range(at..) {
            lines += u64::from(e.what == What::Line);
            if Instant::now() < until {
                matching += u64::from(wanted.matched(name, e, None).is_some());
                kinds.add(e.n, e.at, &display(e));
            } else {
                all = false;
            }
        }
        kinds.learn();
        source.seen = source.newest();
        lost += std::mem::take(&mut source.lost);
        if source.probed() {
            source.news = None;
        }
    }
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
    text
}

/// Why nothing can come any more, if so: every source it looks at has ended.
fn over(state: &State, wanted: &Wanted) -> Option<String> {
    let mut ends = Vec::new();
    for source in state.sources.iter().filter(|s| wanted.reads(&s.name)) {
        if source.run != Run::Over {
            return None;
        }
        ends.push(format!("{} {}", source.name, ended(source)));
    }
    Some(format!("nothing left to wait for: {}", ends.join(", ")))
}

fn ended(source: &Source) -> String {
    source.exit.map_or_else(
        || "ended".to_owned(),
        |(exit, at)| format!("{exit} at {}", when(at)),
    )
}

/// Where a line that a wait looked for in vain was before it, if an earlier one passed it.
fn earlier(state: &State, wanted: &Wanted) -> String {
    let until = Instant::now() + LOOK_BACK;
    let mut newest: Option<(&str, &Entry)> = None;
    for source in state.sources.iter().filter(|s| wanted.reads(&s.name)) {
        let mut back = source.entries.iter().rev();
        let found = back
            .by_ref()
            .take_while(|e| newest.is_none_or(|(_, n)| e.n > n.n) && Instant::now() < until)
            .find(|e| wanted.matched(&source.name, e, None).is_some());
        newest = found.map(|e| (source.name.as_str(), e)).or(newest);
    }
    newest.map_or_else(String::new, |(source, e)| {
        format!(
            "; the last match was {source}'s #{} at {}, which an earlier wait passed",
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
        let (hit, all) = pass(&mut state, wanted, last.unwrap_or(u64::MAX));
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
            let detail = format!(
                "not steady: {} {}; add it again, drop it, or ignore it",
                source.name,
                ended(source)
            );
            return (stop(Reason::Changed, detail), state);
        }
        if let Some(why) = over(&state, wanted).filter(|_| !wanted.catching_up) {
            return (stop(Reason::Ended, why), state);
        }
        let due = wanted.due(&state);
        if last.is_some() {
            if let Some(steady) = wanted.steady.filter(|_| due.is_some_and(|due| now >= due)) {
                let detail = format!("{} for {steady} ms", nothing(wanted));
                return (stop(Reason::Done, detail), state);
            }
            if wanted.catching_up {
                let detail = "every unread line is told".to_owned();
                return (stop(Reason::Done, detail), state);
            }
            if now >= wanted.until {
                let detail = if wanted.steady.is_some() {
                    wanted.unsteady(&state, now)
                } else {
                    let time = wanted.until - wanted.began;
                    format!("{} for {time} ms", nothing(wanted))
                };
                return (stop(Reason::Bound, detail), state);
            }
            last = None;
        }
        let until = due.map_or(wanted.until, |due| due.min(wanted.until));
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
        Why::News(news) => format!("{}{early}", told(&hit.source, news)),
    };
    let found = matches!(hit.why, Why::Pattern(_)) && wanted.steady.is_none();
    (if found { Reason::Done } else { Reason::Changed }, detail)
}

/// What became of `source`, in words.
fn told(source: &str, news: &News) -> String {
    let (exit, at) = (&news.last.text, when(news.last.at));
    match news.count {
        1 => format!("{source} {exit} at {at}"),
        n => format!("{source} turned {n} times and last {exit} at {at}"),
    }
}

pub(crate) fn wait(timeline: &Timeline, args: &Args) -> Reply {
    let mut state = timeline.lock();
    if state.sources.is_empty() {
        return Reply::refused("there is no source to wait for; add one");
    }
    let wanted = match Wanted::read(args, &mut state, timeline.now()) {
        Ok(wanted) => wanted,
        Err(why) => return Reply::refused(why),
    };
    let mut view = View::default();
    if args.flag("from_now") {
        view.text = pass_over(&mut state, &wanted);
    }
    let stopped;
    (stopped, state) = look(timeline, state, &wanted);
    let Stopped {
        mut reason,
        mut detail,
        hit,
    } = stopped;
    if let Some(hit) = hit.as_ref().filter(|h| !matches!(h.why, Why::News(_))) {
        state = follows(timeline, state, hit);
    }
    let sources = state.sources.iter_mut();
    let passed = digest::tell(sources.map(|s| (s.name.as_str(), &mut s.kinds)), KINDS);
    view.passed(&passed, hit.as_ref().map(|h| h.entry.n));
    if let Some(hit) = &hit {
        view.hit(&mut state, &wanted, hit);
    }
    // What else became of any source is told now, and stops no other wait.
    let mut news = Vec::new();
    for source in &mut state.sources {
        if let Some(last) = source
            .news
            .take_if(|n| !wanted.ignores(&source.name, &n.last))
        {
            news.push((source.name.clone(), told(&source.name, &last)));
        }
    }
    for (_, news) in &news {
        let _ = write!(detail, "; {news}");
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
    let _ = write!(
        view.text,
        "sources at {}, {}:",
        when(now),
        timeline.clock(now)
    );
    let mut others = 0;
    for source in &mut state.sources {
        let read = wanted.reads(&source.name);
        let fine = matches!(source.run, Run::On(..)) || source.exit.is_some_and(|(e, _)| e.ok());
        if read || !fine || news.iter().any(|(name, _)| *name == source.name) {
            let _ = write!(view.text, "\n  {}: {}", source.name, status(source, now));
        } else {
            others += 1;
        }
        if read {
            source.tell();
        }
    }
    if others > 0 {
        let _ = write!(view.text, "\n  {others} not looked at, and none has failed");
    }
    let exit = |hit: &Hit| {
        let source = state.sources.iter().find(|s| s.name == hit.source)?;
        source
            .exit
            .filter(|_| hit.entry.what == What::Exit)?
            .0
            .status()
    };
    let facts = Facts {
        now,
        line: hit.as_ref().map(|h| h.entry.n),
        source: hit.as_ref().map(|h| h.source.as_str()),
        pattern: hit.as_ref().and_then(|h| match h.why {
            Why::Pattern(i) => wanted.patterns.get(i).map(|p| p.given.as_str()),
            _ => None,
        }),
        exit: hit.as_ref().and_then(exit),
        unread: state.sources.iter().map(|s| s.after(s.seen).count()).sum(),
    };
    Reply::new(reason, detail).view(view.text).facts(&facts)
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
        if source.run == Run::Over || timeline.now() >= quiet.min(until) {
            break;
        }
        state = timeline.wait(state, quiet.min(until));
    }
    state
}

/// An entry's text, as a view shows it: what the harness says of a source is set apart from what it printed.
pub(crate) fn display(entry: &Entry) -> String {
    match entry.what {
        What::Line => entry.text.clone(),
        What::Exit | What::Note => format!("-- {}", entry.text),
    }
}

/// Writes one entry as a line of the view, `mark`ed.
pub(crate) fn put(view: &mut String, mark: &str, n: u64, at: u64, source: &str, text: &str) {
    let _ = writeln!(view, "{mark}#{n} {} {source}: {text}", when(at));
}

/// The view of a reply, and what kinds of line it shows of each source.
#[derive(Default)]
struct View {
    text: String,
    shows: Vec<(String, Id)>,
}

impl View {
    /// Whether a line is unlike any of its source the view shows, which it is to show then.
    fn fresh(&mut self, source: &Source, entry: &Entry) -> bool {
        let kind = (source.name.clone(), source.kinds.kind(&display(entry)).0);
        let fresh = !self.shows.contains(&kind);
        if fresh {
            self.shows.push(kind);
        }
        fresh
    }

    /// Tells the kinds of line that were passed, but for the one of entry `hit`, which is shown itself.
    fn passed(&mut self, passed: &Told, hit: Option<u64>) {
        let (lines, known) = passed.known;
        if lines > 0 {
            let _ = writeln!(self.text, "  {lines} lines of {known} known kinds");
        }
        for (source, k) in passed.new.iter().filter(|(_, k)| Some(k.first.0) != hit) {
            self.shows.push((source.clone(), k.id.clone()));
            let ((first, began), (last, at)) = (k.first, k.last);
            if k.count == 1 {
                put(&mut self.text, "  ", last, at, source, &k.text);
            } else {
                let (count, began, at) = (k.count, when(began), when(at));
                let text = &k.text;
                let _ = writeln!(
                    self.text,
                    "  {count}x #{first}-#{last} {began}-{at} {source}: {text}"
                );
            }
        }
        for (source, rest) in &passed.more {
            let kinds = match rest.kinds {
                0 => format!("past the {KINDS_MAX} kinds told apart"),
                n => format!("of {n} more new kinds"),
            };
            let (lines, first, last) = (rest.lines, rest.first, rest.last);
            let _ = writeln!(
                self.text,
                "  {lines} lines {kinds} not shown, of {source}, #{first}-#{last}"
            );
        }
    }

    /// Shows the hit, with what led to a source's end, and what came after a line.
    fn hit(&mut self, state: &mut State, wanted: &Wanted, hit: &Hit) {
        let e = &hit.entry;
        if e.what == What::Exit
            && let Some(source) = state.find(&hit.source)
        {
            let end = source.entries.partition_point(|led| led.n < e.n);
            let led = source.entries.range(end.saturating_sub(LEADING)..end);
            for led in led.filter(|led| led.what == What::Line) {
                if self.fresh(source, led) {
                    put(
                        &mut self.text,
                        "  ",
                        led.n,
                        led.at,
                        &hit.source,
                        &brief(led),
                    );
                }
            }
        }
        let text = display(e);
        put(
            &mut self.text,
            "> ",
            e.n,
            e.at,
            &hit.source,
            clip(&text, MATCHED),
        );
        if let Some(source) = state.find(&hit.source) {
            source.kinds.show(e.n, e.at, &text);
            self.fresh(source, e);
        }
        if !matches!(hit.why, Why::News(_)) {
            self.after(state, wanted, hit);
        }
    }

    /// Shows what came soon after the hit, one line of each kind the view does not show yet, and says how much of the rest matches
    /// too. It is not passed, so that another wait still finds it.
    fn after(&mut self, state: &mut State, wanted: &Wanted, hit: &Hit) {
        let given = match hit.why {
            Why::Pattern(i) => wanted.patterns.get(i),
            Why::New | Why::News(_) => None,
        };
        let until = hit.entry.at + FOLLOWING_MS;
        let mut after: Vec<(u64, usize)> = Vec::new();
        for (i, source) in state.sources.iter().enumerate() {
            if wanted.reads(&source.name) {
                let near = source
                    .after(source.seen.max(hit.entry.n))
                    .take(FOLLOWING_MAX);
                after.extend(near.take_while(|e| e.at <= until).map(|e| (e.n, i)));
            }
        }
        after.sort_unstable();
        let (mut lines, mut more) = (Vec::new(), 0);
        for (n, i) in after {
            let Some(source) = state.sources.get_mut(i) else {
                continue;
            };
            let Some(e) = source.after(n - 1).next().cloned() else {
                continue;
            };
            // Of its own source also what is known, as a trace may be, and of another only what is not.
            let told = source.name == hit.source || !source.kinds.kind(&display(&e)).1;
            if lines.len() < AFTER && told && self.fresh(source, &e) {
                put(&mut self.text, "  ", n, e.at, &source.name, &brief(&e));
                source.kinds.show(n, e.at, &display(&e));
                lines.push(n);
            } else if given.is_some_and(|p| p.matches(&source.name, &e))
                && !wanted.ignores(&source.name, &e)
            {
                more += 1;
            }
        }
        if more > 0 {
            let _ = writeln!(self.text, "  {more} unread lines after it match too");
        }
        state.shown = Shown {
            given: given.map(|p| p.given.clone()).unwrap_or_default(),
            lines,
        };
    }
}

/// An entry's text, cut.
fn brief(entry: &Entry) -> String {
    let mut text = String::new();
    digest::cut(&mut text, &display(entry));
    text
}

/// What the wait did not see: the gaps of a source that restarted; and lines that went before it came to them, or could
/// not be compared.
fn unseen(state: &State, wanted: &Wanted) -> (Vec<String>, Vec<String>) {
    let (mut gaps, mut unseen) = (Vec::new(), Vec::new());
    for source in state.sources.iter().filter(|s| wanted.reads(&s.name)) {
        let name = &source.name;
        if source.lost > 0 {
            unseen.push(format!(
                "{} lines of {name}, printed faster than they were read",
                source.lost
            ));
        }
        if source.restarts() > 0 {
            gaps.push(format!(
                "what {name} did while it restarted, {} times",
                source.restarts()
            ));
        }
        if source.uncompared > 0 {
            unseen.push(format!(
                "{} lines of each run of {name}, which prints too many to compare",
                source.uncompared
            ));
        }
        if wanted.new && source.kinds.full() {
            unseen.push(format!(
                "what is new from {name}, which has printed over {KINDS_MAX} kinds of line"
            ));
        }
    }
    (gaps, unseen)
}

/// The sources that printed nothing for at least half of a steady stretch that ends `now`, and for how long.
fn silent(state: &State, wanted: &Wanted, now: u64) -> String {
    let half = wanted.steady.unwrap_or(0) / 2;
    let since = |s: &Source| match s.run {
        Run::On(_, since) => now.saturating_sub(s.last.unwrap_or(0).max(since)),
        _ => 0,
    };
    let quiet: Vec<String> = (state.sources.iter())
        .filter(|s| wanted.reads(&s.name) && !s.probed() && since(s) >= half.max(1))
        .map(|s| format!("{} for {}", s.name, crate::seconds(since(s))))
        .collect();
    if quiet.is_empty() {
        String::new()
    } else {
        format!("; printed nothing: {}", quiet.join(", "))
    }
}
