//! `wait`: passes the entries no wait has passed yet, in order, until one matches, a source ends, or time is up, and
//! tells what it passed.
//!
//! It passes only those of the sources its patterns are for, or of all with no pattern. The others' stay unread, so
//! that waiting for one source to be ready and then for another works in whichever order they are.

use std::fmt::Write as _;
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use harness_kit::{Args, Reason, Reply, reply::clip};
use regex_lite::Regex;
use serde::Serialize;

use crate::digest::{Digest, Told};
use crate::timeline::{Ahead, Entry, Run, Source, State, Timeline, What};
use crate::{TIMEOUT_MS, pattern, status, when};

/// Most new kinds of line told of what came before a match, and most lines shown of what came after it.
const KINDS: usize = 12;
const AFTER: usize = 12;
/// What follows a match is waited for until its source is quiet this long, and this long at most: a trace, say.
const QUIET: Duration = Duration::from_millis(100);
const FOLLOWING: Duration = Duration::from_millis(400);
/// Most entries counted of what follows.
const FOLLOWING_MAX: u64 = 10_000;
/// Most bytes shown of a line, and of the one that matched.
const LINE: usize = 240;
const MATCHED: usize = 2000;
/// How many entries are passed before the sources' threads get their turn.
const BATCH: usize = 512;
/// How long past its time a wait may go on with what was printed within it.
const CATCH_UP: Duration = Duration::from_secs(3);

/// What a wait stops at: a line of `source`, or of any, that `regex` matches.
struct Pattern {
    source: Option<String>,
    regex: Regex,
    given: String,
}

impl Pattern {
    /// Reads `NAME=REGEX`, where `NAME` is a source's or `*`.
    fn read(given: &str, state: &mut State) -> Result<Pattern, String> {
        let known = |state: &State| {
            let names: Vec<&str> = state.sources.iter().map(|s| s.name.as_str()).collect();
            names.join(", ")
        };
        let source = match given.split_once('=') {
            Some(("*", _)) => None,
            Some((name, _)) if state.find(name).is_some() => Some(name.to_owned()),
            _ => {
                return Err(format!(
                    "a pattern is NAME=REGEX, and {given:?} begins with no source's name; the sources are {}, and * is any",
                    known(state)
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

    fn matches(&self, source: &str, entry: &Entry) -> bool {
        entry.what == What::Line
            && self.source.as_deref().is_none_or(|s| s == source)
            && self.regex.is_match(&entry.text)
    }
}

/// The entry a wait stopped at, and the pattern it matched, if it did.
struct Hit {
    source: String,
    entry: Entry,
    pattern: Option<usize>,
}

#[derive(Serialize)]
struct Facts<'a> {
    /// Milliseconds since the session began.
    now: u64,
    /// The entry the wait stopped at.
    line: Option<u64>,
    source: Option<&'a str>,
    pattern: Option<&'a str>,
    unread: usize,
}

/// What a wait looks for.
struct Sought {
    patterns: Vec<Pattern>,
    /// Lines these match are never what it looks for.
    ignore: Vec<Pattern>,
    /// It looks for a line of a kind never seen, too.
    new: bool,
}

impl Sought {
    /// Whether the lines of the source `name` are looked at.
    fn reads(&self, name: &str) -> bool {
        let of = |p: &Pattern| p.source.as_deref().is_none_or(|s| s == name);
        self.patterns.is_empty() || self.patterns.iter().any(of)
    }

    fn ignores(&self, source: &str, entry: &Entry) -> bool {
        self.ignore.iter().any(|p| p.matches(source, entry))
    }

    /// The first of the patterns that match, but for one given as `but`.
    fn matched(&self, source: &str, entry: &Entry, but: Option<&str>) -> Option<usize> {
        let mut patterns = self.patterns.iter();
        patterns
            .position(|p| but != Some(p.given.as_str()) && p.matches(source, entry))
            .filter(|_| !self.ignores(source, entry))
    }

    fn matches(&self, source: &str, entry: &Entry) -> bool {
        self.matched(source, entry, None).is_some()
    }
}

/// Passes up to `BATCH` entries up to number `upto`, counting their kinds: the hit, if there is one, and whether that
/// was all of them.
fn pass(state: &mut State, sought: &Sought, upto: u64) -> (Option<Hit>, bool) {
    let State {
        sources,
        kinds,
        ahead,
        ..
    } = state;
    // Each source, whether its lines are read, and the place of its next.
    let mut next: Vec<(&mut Source, bool, usize)> = (sources.iter_mut())
        .map(|s| {
            let at = s.entries.partition_point(|e| e.n <= s.seen);
            let read = sought.reads(&s.name);
            (s, read, at)
        })
        .collect();
    for _ in 0..BATCH {
        let first = (next.iter_mut())
            .filter_map(|(source, read, at)| {
                let stop = source.stops.front().map(|e| e.n);
                let line = source.entries.get(*at).filter(|_| *read).map(|e| e.n);
                let n = stop.into_iter().chain(line).min()?;
                (n <= upto).then_some((n, source, at))
            })
            .min_by_key(|(n, ..)| *n);
        let Some((n, source, at)) = first else {
            return (None, true);
        };
        let stop = source.stops.pop_front_if(|e| e.n == n);
        let stopped = stop.is_some();
        let entry = match (stop, source.entries.get(*at)) {
            (Some(entry), _) => {
                // What led up to a source's end is told with it, read or not.
                for e in source.after(source.seen).take_while(|e| e.n < n) {
                    kinds.add(&source.name, e.n, e.at, &shown(e));
                }
                entry
            }
            (None, Some(entry)) => entry.clone(),
            (None, None) => return (None, true),
        };
        source.seen = source.seen.max(n);
        *at = source.entries.partition_point(|e| e.n <= source.seen);
        // Told already by the last wait that stopped: counted then, and no news to its pattern.
        let told = n <= ahead.upto && ahead.of.contains(&source.name);
        let but = told.then_some(ahead.given.as_str());
        let pattern = sought.matched(&source.name, &entry, but);
        let counted = |kinds: &mut Digest| kinds.add(&source.name, n, entry.at, &shown(&entry));
        let hit = pattern.is_some() || stopped || {
            let first = !told && counted(kinds);
            sought.new && first && entry.what == What::Line && !sought.ignores(&source.name, &entry)
        };
        if hit {
            let source = source.name.clone();
            return (
                Some(Hit {
                    source,
                    entry,
                    pattern,
                }),
                false,
            );
        }
    }
    (None, false)
}

/// Waits for what follows the hit, and counts it, of every source that is read: how many of those lines its
/// pattern matches too.
///
/// They are not passed: the next wait still finds what another pattern is for among them.
fn following<'a>(
    timeline: &'a Timeline,
    mut state: MutexGuard<'a, State>,
    sought: &Sought,
    hit: &Hit,
) -> (usize, MutexGuard<'a, State>) {
    let until = Instant::now() + FOLLOWING;
    while let Some(source) = state.find(&hit.source) {
        let since = (timeline.now()).saturating_sub(source.last.unwrap_or_default());
        let quiet = QUIET.saturating_sub(Duration::from_millis(since));
        if quiet.is_zero() || source.run == Run::Over || Instant::now() >= until {
            break;
        }
        state = timeline.wait(state, until.min(Instant::now() + quiet));
    }
    let upto = state.newest.min(hit.entry.n + FOLLOWING_MAX);
    let State {
        sources,
        kinds,
        ahead,
        ..
    } = &mut *state;
    let mut matching = 0;
    let pattern = hit.pattern.and_then(|i| sought.patterns.get(i));
    *ahead = Ahead {
        upto,
        given: pattern.map(|p| p.given.clone()).unwrap_or_default(),
        of: Vec::new(),
    };
    for source in sources.iter_mut().filter(|s| sought.reads(&s.name)) {
        for e in source.after(source.seen).take_while(|e| e.n <= upto) {
            matching += usize::from(
                pattern.is_some() && sought.matched(&source.name, e, None) == hit.pattern,
            );
            kinds.add(&source.name, e.n, e.at, &shown(e));
        }
        if source.name == hit.source {
            source.stops.retain(|e| e.n > upto);
        }
        ahead.of.push(source.name.clone());
    }
    (matching, state)
}

/// Passes over the lines no wait has passed, saying how many there were. Their kinds are no longer new. The end of a
/// source is not passed over.
fn pass_over(state: &mut State, sought: &Sought) -> String {
    let State { sources, kinds, .. } = state;
    let (mut lines, mut matching) = (0, 0);
    for source in (sources.iter_mut()).filter(|s| sought.reads(&s.name)) {
        for e in source.after(source.seen) {
            lines += 1;
            matching += usize::from(sought.matches(&source.name, e));
            kinds.add(&source.name, e.n, e.at, &shown(e));
        }
        source.seen = source.newest();
        source.lost = 0;
    }
    kinds.tell(usize::MAX);
    match lines {
        0 => String::new(),
        _ => format!("  {lines} unread lines passed over, {matching} of them matching\n"),
    }
}

/// Why no line a pattern names can come any more, if so: every source it could be of has ended.
fn over(state: &State, sought: &Sought) -> Option<String> {
    let sources: Vec<&Source> = (state.sources.iter())
        .filter(|s| sought.reads(&s.name))
        .collect();
    if sources.iter().any(|s| s.run != Run::Over) {
        return None;
    }
    let ends: Vec<String> = sources
        .iter()
        .map(|s| format!("{} {}", s.name, ended(s)))
        .collect();
    Some(format!("nothing left to wait for: {}", ends.join(", ")))
}

/// Where a line that a wait looked for in vain was before it, if an earlier one passed it.
fn earlier(state: &State, sought: &Sought) -> String {
    let newest = (state.sources.iter())
        .filter_map(|s| {
            let matched = |e: &&Entry| sought.matches(&s.name, e);
            Some((s, s.entries.iter().rev().find(matched)?))
        })
        .max_by_key(|(_, e)| e.n);
    newest.map_or_else(String::new, |(s, e)| {
        format!(
            "; the last match was {}'s #{} at {}, which was passed before",
            s.name,
            e.n,
            when(e.at)
        )
    })
}

fn ended(source: &Source) -> String {
    source.exit.map_or_else(
        || "ended".to_owned(),
        |(exit, at)| format!("{exit} at {}", when(at)),
    )
}

/// What a wait is for.
struct Wanted {
    sought: Sought,
    steady: bool,
    /// How long it lasts, in milliseconds, and until when.
    time: u64,
    deadline: Instant,
    /// When it began, on the timeline.
    began: u64,
}

pub(crate) fn wait(timeline: &Timeline, args: &Args) -> Reply {
    let mut state = timeline.lock();
    if state.sources.is_empty() {
        return Reply::refused("there is no source to wait for; add one");
    }
    let mut read = |field: &str| -> Result<Vec<Pattern>, String> {
        let given = args.texts(field).into_iter();
        given.map(|g| Pattern::read(g, &mut state)).collect()
    };
    let (patterns, ignore) = match (read("match"), read("ignore")) {
        (Ok(patterns), Ok(ignore)) => (patterns, ignore),
        (Err(why), _) | (_, Err(why)) => return Reply::refused(why),
    };
    let (steady, timeout) = (args.int("steady_ms"), args.int("timeout_ms"));
    let time = match (steady, timeout) {
        (Some(steady), Some(timeout)) => steady.min(timeout),
        (one, other) => one.or(other).unwrap_or(TIMEOUT_MS),
    };
    let wanted = Wanted {
        sought: Sought {
            patterns,
            ignore,
            new: args.flag("new"),
        },
        steady: steady.is_some(),
        time,
        deadline: Instant::now() + Duration::from_millis(time),
        began: timeline.now(),
    };
    let sought = &wanted.sought;
    let mut view = String::new();
    if args.flag("from_now") {
        view = pass_over(&mut state, sought);
    }
    let (reason, detail, hit);
    (reason, detail, hit, state) = look(timeline, state, &wanted, steady == Some(time));
    let mut passed = state.kinds.tell(KINDS);
    let mut after = None;
    if let Some(hit) = &hit {
        // It is shown itself: only other kinds are told of what follows.
        let e = &hit.entry;
        passed.new.retain(|(_, kind)| kind.n != e.n);
        state.kinds.add(&hit.source, e.n, e.at, &shown(e));
        state.kinds.tell(1);
        if hit.entry.what == What::Line {
            let matching;
            (matching, state) = following(timeline, state, sought, hit);
            after = Some((matching, state.kinds.tell(AFTER)));
        }
    }
    let now = timeline.now();
    tell(&mut view, &passed, hit.as_ref(), after.as_ref());
    let missed = match reason {
        Reason::Ended => String::new(),
        _ => missed(&state, &wanted, hit.as_ref()),
    };
    let _ = write!(view, "sources at {}:", when(now));
    for source in &mut state.sources {
        let _ = write!(view, "\n  {}: {}", source.name, status(source, now));
        if sought.reads(&source.name) || hit.as_ref().is_some_and(|h| h.source == source.name) {
            source.tell();
        }
    }
    let facts = Facts {
        now,
        line: hit.as_ref().map(|h| h.entry.n),
        source: hit.as_ref().map(|h| h.source.as_str()),
        pattern: (hit.as_ref().and_then(|h| sought.patterns.get(h.pattern?)))
            .map(|p| p.given.as_str()),
        unread: state.sources.iter().map(|s| s.after(s.seen).count()).sum(),
    };
    Reply::new(reason, detail + &missed)
        .view(view)
        .facts(&facts)
}

/// Passes entries until one is what the wait stops at, none can come any more, or its time is up, when it succeeds if
/// `succeeds`: why it stopped, and the entry it stopped at.
fn look<'a>(
    timeline: &'a Timeline,
    mut state: MutexGuard<'a, State>,
    wanted: &Wanted,
    succeeds: bool,
) -> (Reason, String, Option<Hit>, MutexGuard<'a, State>) {
    let Wanted {
        sought,
        time,
        deadline,
        ..
    } = wanted;
    // Once time is up, the newest entry there was then: the wait goes on up to it, so that it never calls quiet what
    // it did not look at.
    let mut last = None;
    loop {
        if last.is_none() && Instant::now() >= *deadline {
            last = Some(state.newest);
        }
        let (hit, all) = pass(&mut state, sought, last.unwrap_or(u64::MAX));
        if let Some(hit) = hit {
            let (reason, detail) = stopped_at(&hit, wanted);
            return (reason, detail, Some(hit), state);
        }
        if !all {
            if Instant::now() >= *deadline + CATCH_UP {
                let detail = format!("{time} ms passed, with lines printed in them still unread");
                return (Reason::Bound, detail, None, state);
            }
            drop(state);
            state = timeline.lock();
        } else if let Some(why) = over(&state, sought) {
            return (Reason::Ended, why, None, state);
        } else if last.is_some() {
            let what = match (sought.patterns.is_empty(), sought.new) {
                (true, false) => "",
                (false, false) => "nothing matched and ",
                (true, true) => "nothing new came and ",
                (false, true) => "nothing matched, nothing new came and ",
            };
            let detail = format!("{what}no source ended for {time} ms");
            if succeeds {
                return (Reason::Done, detail, None, state);
            }
            let detail = detail + &earlier(&state, sought);
            return (Reason::Bound, detail, None, state);
        } else {
            state = timeline.wait(state, *deadline);
        }
    }
}

/// How a wait that stopped at `hit` answers. A match is what it was for, unless it was for a steady stretch; a source's
/// end never is.
fn stopped_at(hit: &Hit, wanted: &Wanted) -> (Reason, String) {
    let at = hit.entry.at;
    let early = if at <= wanted.began {
        ", before this wait"
    } else {
        ""
    };
    match hit.pattern.and_then(|i| wanted.sought.patterns.get(i)) {
        Some(pattern) => (
            if wanted.steady {
                Reason::Changed
            } else {
                Reason::Done
            },
            format!(
                "{} matched {:?} at {}{early}",
                hit.source,
                pattern.regex.as_str(),
                when(at)
            ),
        ),
        None if hit.entry.what == What::Line => (
            Reason::Changed,
            format!(
                "{} printed a new kind of line at {}{early}",
                hit.source,
                when(at)
            ),
        ),
        None => (
            Reason::Changed,
            format!("{} {} at {}{early}", hit.source, hit.entry.text, when(at)),
        ),
    }
}

/// An entry's text, as a view shows it: what the harness says of a source is set apart from what it printed.
pub(crate) fn shown(entry: &Entry) -> String {
    match entry.what {
        What::Line => entry.text.clone(),
        What::Note | What::Stop => format!("-- {}", entry.text),
    }
}

/// Writes one entry as a line of the view, `mark`ed, at most `most` bytes of its text.
pub(crate) fn put(
    view: &mut String,
    mark: &str,
    n: u64,
    at: u64,
    source: &str,
    text: &str,
    most: usize,
) {
    let kept = clip(text, most);
    let _ = write!(view, "{mark}#{n} {} {source}: {kept}", when(at));
    if kept.len() < text.len() {
        let _ = write!(view, "… ({} more bytes)", text.len() - kept.len());
    }
    view.push('\n');
}

/// Tells what was passed, the hit, and what came after it, with how many of those lines match: each kind in the place
/// of its newest line.
fn tell(view: &mut String, passed: &Told, hit: Option<&Hit>, after: Option<&(usize, Told)>) {
    let kinds = |view: &mut String, told: &Told| {
        let (lines, known) = told.known;
        if lines > 0 {
            let _ = writeln!(view, "  {lines} lines of {known} known kinds");
        }
        let mut new: Vec<_> = told.new.iter().collect();
        new.sort_unstable_by_key(|(_, k)| k.n);
        for (source, k) in new {
            let mark = if k.count > 1 {
                format!("  {}x ", k.count)
            } else {
                "  ".to_owned()
            };
            put(view, &mark, k.n, k.at, source, &k.text, LINE);
        }
        let (lines, more) = told.more;
        if lines > 0 {
            let _ = writeln!(view, "  {lines} lines of {more} other new kinds, not shown");
        }
    };
    kinds(view, passed);
    let Some(hit) = hit else { return };
    let e = &hit.entry;
    put(view, "> ", e.n, e.at, &hit.source, &shown(e), MATCHED);
    let Some((matching, after)) = after else {
        return;
    };
    kinds(view, after);
    if *matching > 0 {
        let _ = writeln!(view, "  {matching} of the lines after it match too");
    }
}

/// What the wait did not see, for its detail: lines that went before it came to them, the gaps of a source that
/// restarted, sources that had ended, and, after a steady stretch, those that printed nothing in it.
fn missed(state: &State, wanted: &Wanted, hit: Option<&Hit>) -> String {
    let (mut unseen, mut silent) = (Vec::new(), Vec::new());
    for source in (state.sources.iter()).filter(|s| wanted.sought.reads(&s.name)) {
        let name = &source.name;
        if source.lost > 0 {
            unseen.push(format!(
                "{} lines of {name}, printed faster than they were read",
                source.lost
            ));
        }
        if source.restarts() > 0 {
            unseen.push(format!(
                "what {name} did while it restarted, {} times",
                source.restarts()
            ));
        }
        if source.run == Run::Over && hit.is_none_or(|h| h.source != *name) {
            unseen.push(format!("{name}, which {}", ended(source)));
        } else if hit.is_none()
            && !source.probed()
            && source.last.is_none_or(|at| at < wanted.began)
        {
            silent.push(name.as_str());
        }
    }
    let mut text = String::new();
    if !unseen.is_empty() {
        let _ = write!(text, "; not seen: {}", unseen.join("; "));
    }
    if wanted.steady && !silent.is_empty() {
        let _ = write!(text, "; printed nothing: {}", silent.join(", "));
    }
    text
}
