//! The timeline: what every source printed and what became of it, numbered in the order it came, and the thread that
//! follows each source.
//!
//! Each source keeps its own newest lines, up to `KEPT_MAX` bytes, so one that floods pushes out only its own.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use harness_kit::reply::clip;
use harness_kit::session::kill_session;
use rustix::process::{Pid, Signal, kill_process_group};

use crate::digest::Digest;
use crate::lines::Splitter;
use crate::process::{Exit, Running};

/// Most bytes of entries each source keeps, with what each entry costs besides its text.
const KEPT_MAX: usize = 4 * 1024 * 1024;
const ENTRY_COST: usize = 64;
/// Most entries kept for a wait to stop at: past them, a probe that comes and goes is told by what it kept.
const STOPS_MAX: usize = 16;
/// How long after it exits a source that restarts starts again.
const RESTART_AFTER: Duration = Duration::from_secs(1);
/// How long commands asked to end are given, and then those killed.
const END_GRACE: Duration = Duration::from_secs(2);
const KILL_GRACE: Duration = Duration::from_secs(1);
/// Most lines compared of one run of a probe.
const PROBE_LINES: usize = 1000;
/// Most bytes shown of a line that has not ended.
const UNENDED_MAX: usize = 200;

/// How a source's command is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Once: its exit is an event a wait stops at.
    Once,
    /// Again whenever it exits.
    Restart,
    /// Again and again, each start this long after the last: what a run prints that the one before did not.
    Probe(Duration),
}

/// What an entry of the timeline is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum What {
    /// A line the source printed.
    Line,
    /// What became of the source, in the harness's words.
    Note,
    /// A note a wait stops at.
    Stop,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    /// Its place in the timeline, from 1.
    pub(crate) n: u64,
    /// Milliseconds since the session began.
    pub(crate) at: u64,
    pub(crate) what: What,
    pub(crate) text: String,
}

/// Where a source's command is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Run {
    /// This process runs, since this time.
    On(Pid, u64),
    /// It exited and will be started again.
    Between,
    /// It is not run again.
    Over,
}

/// What a source had come to when a wait last told of it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Told {
    pub(crate) runs: u64,
    pub(crate) lines: u64,
}

pub(crate) struct Source {
    pub(crate) name: String,
    pub(crate) argv: Vec<String>,
    pub(crate) mode: Mode,
    pub(crate) run: Run,
    /// How many runs began, and lines came, in all, and when the last wait told.
    pub(crate) runs: u64,
    pub(crate) lines: u64,
    pub(crate) told: Told,
    /// How the last run that ended did, and when.
    pub(crate) exit: Option<(Exit, u64)>,
    /// The caller asked for its end, so it is not started again.
    ending: bool,
    pub(crate) entries: VecDeque<Entry>,
    bytes: usize,
    /// The last entry a wait has passed: the next one begins after it.
    pub(crate) seen: u64,
    /// The entries no wait has stopped at yet, of those it stops at.
    pub(crate) stops: VecDeque<Entry>,
    /// How many lines went before a wait came to them, since the last wait.
    pub(crate) lost: u64,
    /// How many lines went at all.
    pub(crate) gone: u64,
    /// When it last printed.
    pub(crate) last: Option<u64>,
    /// The line it began and has not ended, and when it was last added to.
    pub(crate) unended: Option<(String, u64)>,
}

impl Source {
    /// Its entries past `n`.
    pub(crate) fn after(&self, n: u64) -> impl Iterator<Item = &Entry> {
        self.entries
            .range(self.entries.partition_point(|e| e.n <= n)..)
    }

    /// The number of its newest entry, or of the last one passed.
    pub(crate) fn newest(&self) -> u64 {
        self.entries.back().map_or(self.seen, |e| e.n)
    }

    pub(crate) fn probed(&self) -> bool {
        matches!(self.mode, Mode::Probe(_))
    }

    /// How often a source that restarts has, since the last wait told.
    pub(crate) fn restarts(&self) -> u64 {
        match self.mode {
            Mode::Restart => self.runs - self.told.runs,
            Mode::Once | Mode::Probe(_) => 0,
        }
    }

    /// Marks it told of: what a wait says of it is since the last one.
    pub(crate) fn tell(&mut self) {
        self.lost = 0;
        self.told = Told {
            runs: self.runs,
            lines: self.lines,
        };
    }

    fn push(&mut self, entry: Entry) {
        if entry.what == What::Line {
            self.lines += 1;
            self.last = Some(entry.at);
        }
        if entry.what == What::Stop && self.stops.len() < STOPS_MAX {
            self.stops.push_back(entry.clone());
        }
        self.bytes += entry.text.len() + ENTRY_COST;
        self.entries.push_back(entry);
        while self.bytes > KEPT_MAX
            && let Some(old) = self.entries.pop_front()
        {
            self.bytes -= old.text.len() + ENTRY_COST;
            self.gone += 1;
            self.lost += u64::from(old.n > self.seen);
        }
    }
}

/// What a wait told of the lines after the one it stopped at, without passing them.
#[derive(Default)]
pub(crate) struct Ahead {
    /// The last of them.
    pub(crate) upto: u64,
    /// The pattern it stopped at, as given: those that match it were told to.
    pub(crate) given: String,
    /// The sources they are of.
    pub(crate) of: Vec<String>,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) sources: Vec<Source>,
    /// The number of the newest entry of any source.
    pub(crate) newest: u64,
    /// The kinds of line waits have passed or told.
    pub(crate) kinds: Digest,
    pub(crate) ahead: Ahead,
}

impl State {
    pub(crate) fn find(&mut self, name: &str) -> Option<&mut Source> {
        self.sources.iter_mut().find(|s| s.name == name)
    }

    fn push(&mut self, name: &str, at: u64, entries: impl IntoIterator<Item = (What, String)>) {
        let mut n = self.newest;
        if let Some(source) = self.find(name) {
            for (what, text) in entries {
                n += 1;
                source.push(Entry { n, at, what, text });
            }
        }
        self.newest = n;
    }
}

/// The timeline, as the daemon and the sources' threads share it.
pub(crate) struct Timeline {
    began: Instant,
    state: Mutex<State>,
    changed: Condvar,
}

impl Timeline {
    pub(crate) fn new() -> Timeline {
        Timeline {
            began: Instant::now(),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Milliseconds since the session began.
    pub(crate) fn now(&self) -> u64 {
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until something changes, or `until`.
    pub(crate) fn wait<'a>(
        &self,
        state: MutexGuard<'a, State>,
        until: Instant,
    ) -> MutexGuard<'a, State> {
        let left = until.saturating_duration_since(Instant::now());
        let waited = self.changed.wait_timeout(state, left);
        waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// Waits until `done`, or `until`: whether it came to be.
    fn wait_for(&self, until: Instant, mut done: impl FnMut(&mut State) -> bool) -> bool {
        let mut state = self.lock();
        while !done(&mut state) {
            if Instant::now() >= until {
                return false;
            }
            state = self.wait(state, until);
        }
        true
    }

    /// Starts `argv` as the source `name`, on a thread that follows it: its pid. A source of that name must have ended;
    /// its lines stay, and no wait goes back to them.
    pub(crate) fn add(
        self: &Arc<Self>,
        name: &str,
        argv: &[String],
        mode: Mode,
    ) -> Result<Pid, String> {
        let running = Running::start(argv)?;
        let pid = running.pid;
        let now = self.now();
        let mut state = self.lock();
        let again = state.find(name).is_some();
        if !again {
            let source = Source {
                name: name.to_owned(),
                argv: Vec::new(),
                mode,
                run: Run::Over,
                runs: 0,
                lines: 0,
                told: Told::default(),
                exit: None,
                ending: false,
                entries: VecDeque::new(),
                bytes: 0,
                seen: state.newest,
                stops: VecDeque::new(),
                lost: 0,
                gone: 0,
                last: None,
                unended: None,
            };
            state.sources.push(source);
        }
        if let Some(source) = state.find(name) {
            source.argv = argv.to_vec();
            source.mode = mode;
            source.run = Run::On(pid, now);
            source.runs += 1;
            source.exit = None;
            source.ending = false;
        }
        if again {
            state.push(name, now, [(What::Note, "added again".to_owned())]);
            if let Some(source) = state.find(name) {
                source.seen = source.newest();
                source.stops.clear();
            }
            state.kinds.forget(name);
        }
        if let Some(source) = state.find(name) {
            source.tell();
        }
        drop(state);
        let follower = Follower {
            timeline: Arc::clone(self),
            name: name.to_owned(),
            argv: argv.to_vec(),
            mode,
        };
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || follower.follow(running))
            .map_err(|e| {
                self.forget(name);
                format!("cannot follow {name}: {e}")
            })?;
        Ok(pid)
    }

    /// Ends the sources `names`: SIGTERM to each one's process group, and SIGKILL to what is left of its session after a
    /// grace. The names of those still there.
    pub(crate) fn end(&self, names: &[String]) -> Vec<String> {
        let signal = |how: &dyn Fn(Pid)| {
            let mut state = self.lock();
            for source in state.sources.iter_mut().filter(|s| names.contains(&s.name)) {
                source.ending = true;
                // It is not reaped while it is `On`, so the pid is still its own.
                if let Run::On(pid, _) = source.run {
                    how(pid);
                }
            }
            drop(state);
            self.changed.notify_all();
        };
        let mut left = Vec::new();
        let mut over = |state: &mut State| {
            left = (state.sources.iter())
                .filter(|s| names.contains(&s.name) && s.run != Run::Over)
                .map(|s| s.name.clone())
                .collect();
            left.is_empty()
        };
        signal(&|pid| {
            let _ = kill_process_group(pid, Signal::TERM);
        });
        if !self.wait_for(Instant::now() + END_GRACE, &mut over) {
            signal(&kill_session);
            self.wait_for(Instant::now() + KILL_GRACE, &mut over);
        }
        left
    }

    /// Forgets the source `name` and its lines.
    pub(crate) fn forget(&self, name: &str) {
        let mut state = self.lock();
        state.sources.retain(|s| s.name != name);
        state.kinds.forget(name);
    }
}

/// What a run of a probe printed, and how it ended.
struct Answer {
    lines: Vec<String>,
    exit: Exit,
}

/// The thread that follows one source, and starts its command again as its mode says.
struct Follower {
    timeline: Arc<Timeline>,
    name: String,
    argv: Vec<String>,
    mode: Mode,
}

impl Follower {
    fn follow(self, mut running: Running) {
        let mut before = None;
        loop {
            let began = Instant::now();
            let lines = self.read(&mut running);
            let exit = self.reap(running);
            let (entries, again) = match self.mode {
                Mode::Once => (vec![(What::Stop, exit.to_string())], None),
                Mode::Restart => (
                    vec![(What::Note, exit.to_string())],
                    Some(Instant::now() + RESTART_AFTER),
                ),
                Mode::Probe(every) => {
                    let answer = Answer { lines, exit };
                    let entries = compare(before.as_ref(), &answer);
                    before = Some(answer);
                    (entries, Some(began + every))
                }
            };
            let run = again.map_or(Run::Over, |_| Run::Between);
            self.record(run, Some(exit), entries);
            let Some(again) = again else { return };
            let ending = |state: &mut State| state.find(&self.name).is_none_or(|s| s.ending);
            if self.timeline.wait_for(again, ending) {
                return self.record(Run::Over, None, Vec::new());
            }
            running = match Running::start(&self.argv) {
                Ok(running) => running,
                Err(why) => return self.record(Run::Over, None, vec![(What::Stop, why)]),
            };
            let on = Run::On(running.pid, self.timeline.now());
            let note =
                (self.mode == Mode::Restart).then(|| (What::Note, "started again".to_owned()));
            self.record(on, None, note.into_iter().collect());
        }
    }

    /// Reads a run to its end. Its lines go into the timeline as they come, but a probe's, which are returned: only
    /// what differs from the run before is for the timeline.
    fn read(&self, running: &mut Running) -> Vec<String> {
        let probe = matches!(self.mode, Mode::Probe(_));
        let mut splitter = Splitter::default();
        let mut printed = Vec::new();
        let mut more = false;
        let mut keep = |mut lines: Vec<String>, unended: Option<String>| {
            if probe {
                more |= printed.len() + lines.len() > PROBE_LINES;
                lines.truncate(PROBE_LINES - printed.len());
                printed.append(&mut lines);
            }
            self.take(lines, unended);
        };
        running.follow(&mut |bytes| {
            let mut lines = Vec::new();
            splitter.feed(bytes, &mut lines);
            keep(lines, splitter.unended());
        });
        let mut last = Vec::new();
        splitter.finish(&mut last);
        keep(last, None);
        if more {
            printed.push(format!(
                "[more than {PROBE_LINES} lines; the rest are not compared]"
            ));
        }
        printed
    }

    /// Records what the source printed.
    fn take(&self, lines: Vec<String>, unended: Option<String>) {
        let now = self.timeline.now();
        let mut state = self.timeline.lock();
        if let Some(source) = state.find(&self.name) {
            source.unended = unended.map(|line| (clip(&line, UNENDED_MAX).to_owned(), now));
        }
        if !lines.is_empty() {
            state.push(&self.name, now, lines.into_iter().map(|l| (What::Line, l)));
            self.timeline.changed.notify_all();
        }
    }

    /// Reaps a run that has ended. Its pid leaves the state first, so nobody signals it once it may be another's.
    fn reap(&self, mut running: Running) -> Exit {
        if let Some(source) = self.timeline.lock().find(&self.name) {
            source.run = Run::Between;
        }
        running.reap()
    }

    /// Records where the source is now, how its last run ended if it just did, and what to say of it.
    fn record(&self, run: Run, exit: Option<Exit>, entries: Vec<(What, String)>) {
        let now = self.timeline.now();
        let mut state = self.timeline.lock();
        if let Some(source) = state.find(&self.name) {
            source.run = run;
            source.exit = exit.map(|e| (e, now)).or(source.exit);
            if let Run::On(pid, _) = run {
                source.runs += 1;
                // Asked to end while this run started.
                if source.ending {
                    kill_session(pid);
                }
            }
        }
        state.push(&self.name, now, entries);
        self.timeline.changed.notify_all();
    }
}

/// What a probe's run says that the run before did not: the lines that are no longer printed, those that are new, and
/// how it ended, when that is other. A wait stops where it begins to fail, or no longer does.
fn compare(before: Option<&Answer>, now: &Answer) -> Vec<(What, String)> {
    let set = |lines: &'_ [String]| lines.iter().cloned().collect::<HashSet<String>>();
    let had = before.map(|b| set(&b.lines)).unwrap_or_default();
    let has = set(&now.lines);
    let gone = before.into_iter().flat_map(|b| &b.lines);
    let mut entries: Vec<(What, String)> = gone
        .filter(|line| !has.contains(*line))
        .map(|line| (What::Note, format!("no longer: {line}")))
        .collect();
    let new = now.lines.iter().filter(|line| !had.contains(*line));
    entries.extend(new.map(|line| (What::Line, line.clone())));
    match before.map(|b| b.exit) {
        None if !now.exit.ok() => entries.push((What::Note, now.exit.to_string())),
        Some(exit) if exit != now.exit => {
            let what = if exit.ok() == now.exit.ok() {
                What::Note
            } else {
                What::Stop
            };
            entries.push((what, format!("{}; the run before {exit}", now.exit)));
        }
        _ => {}
    }
    entries
}
