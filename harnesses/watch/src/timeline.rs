//! The timeline: what every source printed and what became of it, numbered in the order it came, and the thread that
//! follows each source.
//!
//! Each source keeps its own newest lines, up to `KEPT_MAX` bytes, so one that floods pushes out only its own.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::Pid;

use crate::digest::Digest;
use crate::lines::Splitter;
use crate::process::{Exit, GRACE, Out, Running, kill};

/// Most bytes of entries each source keeps, with what each entry costs besides its text.
const KEPT_MAX: usize = 4 * 1024 * 1024;
const ENTRY_COST: usize = 96;
/// How long after it exits a source that restarts starts again.
const RESTART_AFTER: Duration = Duration::from_secs(1);
/// How long commands killed are given to be gone.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// How long one run of a probe may take, unless it is run less often than that.
const PROBE_LIMIT: Duration = Duration::from_secs(10);
/// Most lines, and bytes of them, compared of one run of a probe.
const PROBE_LINES: usize = 1000;
const PROBE_BYTES: usize = 256 * 1024;
/// Most bytes shown of what a probe answered last.
const ANSWER_MAX: usize = 160;
/// How long a wait that has much to pass lets a source's thread have its turn, at most.
const TURN: Duration = Duration::from_millis(2);

/// How a source's command is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Once: its exit is news.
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
    /// How a run of it ended.
    Exit,
    /// What else became of it.
    Note,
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

/// What became of a source that no wait has told yet: that it ended, or that a probe began to fail or to succeed.
#[derive(Clone, Debug)]
pub(crate) struct News {
    /// The entry that was the first of it, and the newest.
    pub(crate) n: u64,
    pub(crate) last: Entry,
    /// How many changes there were, and whether one was for the worse.
    pub(crate) count: u64,
    pub(crate) failed: bool,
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
    /// The output of the run that is on.
    pub(crate) out: Option<Arc<Out>>,
    /// How many runs began, and lines came, in all, and when the last wait told.
    pub(crate) runs: u64,
    pub(crate) lines: u64,
    pub(crate) told: Told,
    /// How the last run that ended did, and when.
    pub(crate) exit: Option<(Exit, u64)>,
    /// Since when a probe has succeeded, or failed, without a break.
    pub(crate) since: u64,
    /// What a probe's last run printed, cut, and how many of its lines were not compared.
    pub(crate) answer: String,
    pub(crate) uncompared: usize,
    pub(crate) news: Option<News>,
    /// The caller asked for its end, so it is not started again.
    ending: bool,
    pub(crate) entries: VecDeque<Entry>,
    bytes: usize,
    /// The last entry a wait has passed: the next one begins after it.
    pub(crate) seen: u64,
    /// The kinds of line waits have passed.
    pub(crate) kinds: Digest,
    /// How many lines went before a wait came to them, since the last wait.
    pub(crate) lost: u64,
    /// How many lines went at all.
    pub(crate) gone: u64,
    /// When it last printed.
    pub(crate) last: Option<u64>,
}

impl Source {
    /// Its entries past `n`.
    pub(crate) fn after(&self, n: u64) -> impl Iterator<Item = &Entry> {
        self.entries
            .range(self.entries.partition_point(|e| e.n <= n)..)
    }

    /// The number of its newest entry, or of the last one passed.
    pub(crate) fn newest(&self) -> u64 {
        self.entries
            .back()
            .map_or(self.seen, |e| e.n.max(self.seen))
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

/// The lines a wait showed of what came after the one it stopped at, without passing them.
#[derive(Default)]
pub(crate) struct Shown {
    /// The pattern it stopped at, as given: they are no news to it.
    pub(crate) given: String,
    pub(crate) lines: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) sources: Vec<Source>,
    /// The number of the newest entry of any source.
    pub(crate) newest: u64,
    pub(crate) shown: Shown,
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
    clock: SystemTime,
    state: Mutex<State>,
    changed: Condvar,
    /// How many of the sources' threads want the state.
    wanting: AtomicUsize,
}

impl Timeline {
    pub(crate) fn new() -> Timeline {
        Timeline {
            began: Instant::now(),
            clock: SystemTime::now(),
            state: Mutex::default(),
            changed: Condvar::new(),
            wanting: AtomicUsize::new(0),
        }
    }

    /// Milliseconds since the session began.
    pub(crate) fn now(&self) -> u64 {
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The time of day, in UTC, at `at` of the timeline.
    pub(crate) fn clock(&self, at: u64) -> String {
        let since = self.clock.duration_since(UNIX_EPOCH).unwrap_or_default();
        let s = (since + Duration::from_millis(at)).as_secs() % 86_400;
        format!("{:02}:{:02}:{:02} UTC", s / 3600, s / 60 % 60, s % 60)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state, for a source's thread: a wait that holds it gives way.
    fn enter(&self) -> MutexGuard<'_, State> {
        self.wanting.fetch_add(1, Ordering::SeqCst);
        let state = self.lock();
        self.wanting.fetch_sub(1, Ordering::SeqCst);
        state
    }

    /// Lets the sources' threads that want the state have it.
    pub(crate) fn give_way<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if self.wanting.load(Ordering::SeqCst) == 0 {
            return state;
        }
        self.wait_for_change(state, TURN)
    }

    fn wait_for_change<'a>(
        &self,
        state: MutexGuard<'a, State>,
        most: Duration,
    ) -> MutexGuard<'a, State> {
        let waited = self.changed.wait_timeout(state, most);
        waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// Waits until something changes, or `until`, in milliseconds since the session began.
    pub(crate) fn wait<'a>(
        &self,
        state: MutexGuard<'a, State>,
        until: u64,
    ) -> MutexGuard<'a, State> {
        let left = until.saturating_sub(self.now());
        self.wait_for_change(state, Duration::from_millis(left))
    }

    /// Waits until all that the sources have printed by now is in the timeline, or `until`.
    pub(crate) fn settle<'a>(
        &self,
        mut state: MutexGuard<'a, State>,
        until: u64,
    ) -> MutexGuard<'a, State> {
        let on = state
            .sources
            .iter()
            .filter(|s| matches!(s.run, Run::On(..)));
        let outs: Vec<(Arc<Out>, u64)> = on
            .filter_map(|s| s.out.clone())
            .map(|out| (Arc::clone(&out), out.soon()))
            .collect();
        while outs
            .iter()
            .any(|(out, soon)| !out.taken() && out.reads() < *soon)
            && self.now() < until
        {
            state = self.wait_for_change(state, TURN);
        }
        state
    }

    /// Waits until `done`, or `until`: whether it came to be.
    fn wait_for(&self, until: Instant, mut done: impl FnMut(&mut State) -> bool) -> bool {
        let mut state = self.lock();
        while !done(&mut state) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self.wait_for_change(state, left);
        }
        true
    }

    /// Starts `argv` as the source `name`, on a thread that follows it: its pid, and how many unread lines were passed
    /// over. A source of that name must have ended; its lines stay, and no wait goes back to them.
    pub(crate) fn add(
        self: &Arc<Self>,
        name: &str,
        argv: &[String],
        mode: Mode,
    ) -> Result<(Pid, usize), String> {
        let running = Running::start(argv)?;
        let pid = running.pid;
        let now = self.now();
        let mut state = self.lock();
        let newest = state.newest;
        let old = state.sources.iter().position(|s| s.name == name);
        let mut source = Source {
            name: name.to_owned(),
            argv: argv.to_vec(),
            mode,
            run: Run::On(pid, now),
            out: Some(Arc::clone(&running.out)),
            runs: 1,
            lines: 0,
            told: Told { runs: 1, lines: 0 },
            exit: None,
            since: now,
            answer: String::new(),
            uncompared: 0,
            news: None,
            ending: false,
            entries: VecDeque::new(),
            bytes: 0,
            seen: newest,
            kinds: Digest::default(),
            lost: 0,
            gone: 0,
            last: None,
        };
        let mut unread = 0;
        if let Some((at, old)) = old.map(|at| (at, state.sources.remove(at))) {
            unread = old.after(old.seen).filter(|e| e.what == What::Line).count();
            (source.entries, source.bytes) = (old.entries, old.bytes);
            (source.kinds, source.gone) = (old.kinds, old.gone);
            state.sources.insert(at, source);
            state.push(name, now, [(What::Note, "added again".to_owned())]);
            let newest = state.newest;
            if let Some(source) = state.find(name) {
                source.seen = newest;
            }
        } else {
            state.sources.push(source);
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
        Ok((pid, unread))
    }

    /// Ends the sources `names`: SIGTERM to each one's process group, and SIGKILL to what is left of its session after a
    /// grace. The names of those still there.
    pub(crate) fn end(&self, names: &[String]) -> Vec<String> {
        let signal = |how: &dyn Fn(&Out, Pid)| {
            let mut state = self.lock();
            for source in state.sources.iter_mut().filter(|s| names.contains(&s.name)) {
                source.ending = true;
                // It is not reaped while it is `On`, so the pid is still its own.
                if let (Run::On(pid, _), Some(out)) = (source.run, &source.out) {
                    how(out, pid);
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
        signal(&|out, _| out.terminate());
        if !self.wait_for(Instant::now() + GRACE, &mut over) {
            signal(&|_, pid| kill(pid));
            self.wait_for(Instant::now() + KILL_GRACE, &mut over);
        }
        left
    }

    /// Forgets the source `name` and its lines.
    pub(crate) fn forget(&self, name: &str) {
        self.lock().sources.retain(|s| s.name != name);
    }
}

/// What a run of a probe printed, each line with how often, and how it ended.
#[derive(Default)]
struct Answer {
    lines: Vec<String>,
    bytes: usize,
    /// How many lines are not among them, being too many.
    more: usize,
    exit: Option<Exit>,
}

impl Answer {
    fn add(&mut self, lines: Vec<String>) {
        for line in lines {
            if self.lines.len() < PROBE_LINES && self.bytes + line.len() <= PROBE_BYTES {
                self.bytes += line.len();
                self.lines.push(line);
            } else {
                self.more += 1;
            }
        }
    }

    /// Its first lines as one, cut.
    fn brief(&self) -> String {
        let mut text = String::new();
        for line in &self.lines {
            if text.len() > ANSWER_MAX {
                break;
            }
            if !text.is_empty() {
                text.push_str(" | ");
            }
            text.push_str(line);
        }
        let kept = harness_kit::reply::clip(&text, ANSWER_MAX).len();
        if kept < text.len() {
            text.truncate(kept);
            text.push('…');
        }
        text
    }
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
            let mut answer = self.read(&mut running);
            let exit = self.reap(running);
            answer.exit = Some(exit);
            let again = match self.mode {
                Mode::Once => {
                    let end = vec![(What::Exit, exit.to_string())];
                    return self.ended(Run::Over, Some(exit), end, Some(!exit.ok()));
                }
                Mode::Restart => {
                    let end = vec![(What::Exit, exit.to_string())];
                    self.ended(Run::Between, Some(exit), end, None);
                    Instant::now() + RESTART_AFTER
                }
                Mode::Probe(every) => {
                    self.probed(before.as_ref(), &answer, exit);
                    before = Some(answer);
                    began + every
                }
            };
            let ending = |state: &mut State| state.find(&self.name).is_none_or(|s| s.ending);
            if self.timeline.wait_for(again, ending) {
                return self.ended(Run::Over, None, Vec::new(), None);
            }
            running = match Running::start(&self.argv) {
                Ok(running) => running,
                Err(why) => {
                    return self.ended(Run::Over, None, vec![(What::Exit, why)], Some(true));
                }
            };
            self.started(&running);
        }
    }

    /// Reads a run to its end. Its lines go into the timeline as they come, but a probe's, which are returned: only
    /// what differs from the run before is for the timeline.
    fn read(&self, running: &mut Running) -> Answer {
        let limit = match self.mode {
            Mode::Probe(every) => Some(every.max(PROBE_LIMIT)),
            Mode::Once | Mode::Restart => None,
        };
        let mut splitter = Splitter::default();
        let mut answer = Answer::default();
        let mut keep = |lines: Vec<String>| {
            if limit.is_some() {
                answer.add(lines);
            } else if !lines.is_empty() {
                let now = self.timeline.now();
                let mut state = self.timeline.enter();
                state.push(&self.name, now, lines.into_iter().map(|l| (What::Line, l)));
                self.timeline.changed.notify_all();
            }
        };
        running.follow(limit, &mut |bytes| {
            let mut lines = Vec::new();
            match bytes {
                Some(bytes) => splitter.feed(bytes, &mut lines),
                None => splitter.end(&mut lines),
            }
            keep(lines);
        });
        let mut last = Vec::new();
        splitter.end(&mut last);
        keep(last);
        answer
    }

    /// Reaps a run that has ended. Its pid leaves the state first, so nobody signals it once it may be another's.
    fn reap(&self, mut running: Running) -> Exit {
        if let Some(source) = self.timeline.enter().find(&self.name) {
            source.run = Run::Between;
            source.out = None;
        }
        running.reap()
    }

    /// Records a run that began.
    fn started(&self, running: &Running) {
        let now = self.timeline.now();
        let mut state = self.timeline.enter();
        if let Some(source) = state.find(&self.name) {
            source.run = Run::On(running.pid, now);
            source.out = Some(Arc::clone(&running.out));
            source.runs += 1;
            // Asked to end while it started.
            if source.ending {
                kill(running.pid);
            }
        }
        if self.mode == Mode::Restart {
            state.push(&self.name, now, [(What::Note, "started again".to_owned())]);
        }
        self.timeline.changed.notify_all();
    }

    /// Records where the source is now, how its last run ended if it just did, and what there is to say of it, which is
    /// news if `news` says whether it is for the worse.
    fn ended(
        &self,
        run: Run,
        exit: Option<Exit>,
        entries: Vec<(What, String)>,
        news: Option<bool>,
    ) {
        let now = self.timeline.now();
        let mut state = self.timeline.enter();
        state.push(&self.name, now, entries);
        if let Some(source) = state.find(&self.name) {
            source.run = run;
            source.exit = exit.map(|e| (e, now)).or(source.exit);
            if let Some(failed) = news
                && let Some(last) = source.entries.back().cloned()
            {
                let old = source.news.take();
                source.news = Some(News {
                    n: old.as_ref().map_or(last.n, |old| old.n),
                    count: old.as_ref().map_or(0, |old| old.count) + 1,
                    failed: failed || old.is_some_and(|old| old.failed),
                    last,
                });
            }
        }
        self.timeline.changed.notify_all();
    }

    /// Records a probe's run: what it says that the one before did not.
    fn probed(&self, before: Option<&Answer>, answer: &Answer, exit: Exit) {
        let mut entries = compare(before, answer);
        let was = before.and_then(|b| b.exit);
        if was != Some(exit) {
            entries.push((What::Exit, exit.to_string()));
        }
        let turned = was.is_none_or(|was| was.ok() != exit.ok());
        // How the first run ends is what it is, not a change.
        let news = (turned && was.is_some()).then_some(!exit.ok());
        if let Some(source) = self.timeline.enter().find(&self.name) {
            source.answer = answer.brief();
            source.uncompared = answer.more;
            if turned {
                source.since = self.timeline.now();
            }
        }
        self.ended(Run::Between, Some(exit), entries, news);
    }
}

/// What a probe's run printed that the run before did not, and what it no longer does, each as often as it differs.
fn compare(before: Option<&Answer>, now: &Answer) -> Vec<(What, String)> {
    let none = Vec::new();
    let had = before.map_or(&none, |b| &b.lines);
    let count = |lines: &Vec<String>| {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for line in lines {
            *counts.entry(line.clone()).or_default() += 1;
        }
        counts
    };
    let differ = |lines: &Vec<String>, from: &Vec<String>| {
        let mut from = count(from);
        let mut differ = Vec::new();
        for line in lines {
            match from.get_mut(line) {
                Some(left) if *left > 0 => *left -= 1,
                _ => differ.push(line.clone()),
            }
        }
        differ
    };
    let gone = differ(had, &now.lines).into_iter();
    let new = differ(&now.lines, had).into_iter();
    gone.map(|line| (What::Note, format!("no longer: {line}")))
        .chain(new.map(|line| (What::Line, line)))
        .collect()
}
