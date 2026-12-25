//! The timeline: what every source printed and what became of it, numbered in the order it came, and the thread that
//! follows each source.
//!
//! Each source keeps its own newest lines, up to `KEPT_MAX` bytes, so one that floods pushes out only its own.

use std::collections::{HashMap, VecDeque};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_kit::caller;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::process::Pid;

use crate::digest::Digest;
use crate::lines::Splitter;
use crate::process::{Exit, GRACE, Out, Printed, Running, kill};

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
/// Most entries remembered as shown.
pub(crate) const SHOWN_MAX: usize = 200;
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
    /// How a run of it ended, with its exit status.
    Exit(Option<i32>),
    /// What else became of it.
    Note,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    /// Its place in the timeline, from 1.
    pub(crate) n: u64,
    /// Milliseconds since the session began.
    pub(crate) at: u64,
    /// When the run of a probe it is of began; or as `at`.
    pub(crate) run: u64,
    pub(crate) what: What,
    pub(crate) text: String,
}

/// What a wait changes of the timeline, as it was before: the entries shown, and of each source what was passed.
pub(crate) struct Before {
    shown: VecDeque<(u64, String)>,
    sources: Vec<Passed>,
}

struct Passed {
    seen: u64,
    kinds: Digest,
    lost: u64,
    gone: u64,
    /// How many of its entries had been passed.
    entries: usize,
}

/// Where a source's command is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Run {
    /// This process runs, since this time.
    On(Pid, u64),
    /// This process has exited, and what it left running is being ended.
    Left(Pid),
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
    /// Those that were for the worse, the newest of each kind, in order.
    pub(crate) failed: Vec<Entry>,
    /// How many changes there were.
    pub(crate) count: u64,
}

impl News {
    /// What became of a source as `last` tells, which was for the worse if `failed`.
    fn of(last: Entry, failed: bool) -> News {
        News {
            n: last.n,
            failed: failed.then(|| last.clone()).into_iter().collect(),
            last,
            count: 1,
        }
    }

    /// This, and then `later`.
    fn and(mut self, later: News) -> News {
        for failed in later.failed {
            self.failed.retain(|f| f.text != failed.text);
            self.failed.push(failed);
        }
        self.last = later.last;
        self.count += later.count;
        self
    }
}

/// What a source had come to when a wait last told of it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Mark {
    runs: u64,
    lines: u64,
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
    lines: u64,
    marked: Mark,
    /// How the last run that ended did, and when.
    pub(crate) exit: Option<(Exit, u64)>,
    /// What a probe's last run printed, and how many lines of its runs were not compared since the last wait told.
    pub(crate) answer: Arc<Answer>,
    pub(crate) uncompared: u64,
    /// Since when a probe has succeeded, or failed, without a break.
    pub(crate) since: u64,
    pub(crate) news: Option<News>,
    /// The news the present wait has taken to tell.
    taken: Option<News>,
    /// The caller asked for its end, so it is not started again.
    ending: bool,
    pub(crate) entries: VecDeque<Entry>,
    bytes: usize,
    /// The last entry before those of its present command.
    pub(crate) before: u64,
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
    /// The processes its last run left that could not be killed.
    pub(crate) stuck: Vec<Pid>,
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
            Mode::Restart => self.runs - self.marked.runs,
            Mode::Once | Mode::Probe(_) => 0,
        }
    }

    /// How many lines it printed since the last wait told.
    pub(crate) fn fresh(&self) -> u64 {
        self.lines - self.marked.lines
    }

    /// Takes its news, for a wait to tell.
    pub(crate) fn take_news(&mut self) -> Option<News> {
        let news = self.news.take()?;
        self.taken = both(self.taken.take(), Some(news.clone()));
        Some(news)
    }

    /// Makes what a wait changed of it as it was before. What came since is unread too.
    fn restore(&mut self, before: Passed) {
        self.seen = before.seen;
        self.kinds = before.kinds;
        // Of the entries that went meanwhile, those passed before went first.
        let went = self.gone - before.gone;
        self.lost = before.lost + went.saturating_sub(before.entries as u64);
        self.news = both(self.taken.take(), self.news.take());
    }

    /// Marks it told of: what a wait says of it is since the last one.
    pub(crate) fn mark(&mut self) {
        (self.lost, self.uncompared) = (0, 0);
        self.marked = Mark {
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

#[derive(Default)]
pub(crate) struct State {
    pub(crate) sources: Vec<Source>,
    /// The number of the newest entry of any source.
    pub(crate) newest: u64,
    /// The entries waits showed of what came after a match, without passing them, and the pattern that matched: they are
    /// no news to it. The newest `SHOWN_MAX`.
    pub(crate) shown: VecDeque<(u64, String)>,
}

impl State {
    pub(crate) fn find(&mut self, name: &str) -> Option<&mut Source> {
        self.sources.iter_mut().find(|s| s.name == name)
    }

    /// What a wait is about to change.
    pub(crate) fn before(&self) -> Before {
        let sources = self.sources.iter().map(|s| Passed {
            seen: s.seen,
            kinds: s.kinds.clone(),
            lost: s.lost,
            gone: s.gone,
            entries: s.entries.partition_point(|e| e.n <= s.seen),
        });
        Before {
            shown: self.shown.clone(),
            sources: sources.collect(),
        }
    }

    /// Undoes what a wait changed, as nobody took its reply. No source came or went in it.
    pub(crate) fn restore(&mut self, before: Before) {
        self.shown = before.shown;
        for (source, before) in self.sources.iter_mut().zip(before.sources) {
            source.restore(before);
        }
    }

    /// Settles that a wait told the news it took.
    pub(crate) fn told(&mut self) {
        for source in &mut self.sources {
            source.taken = None;
        }
    }

    /// Adds entries of `name` that came at `at`, of the run of a probe that began at `run`, if they are of one.
    fn push(
        &mut self,
        name: &str,
        at: u64,
        run: Option<u64>,
        entries: impl IntoIterator<Item = (What, String)>,
    ) {
        let run = run.unwrap_or(at);
        let mut n = self.newest;
        if let Some(source) = self.find(name) {
            for (what, text) in entries {
                n += 1;
                source.push(Entry {
                    n,
                    at,
                    run,
                    what,
                    text,
                });
            }
        }
        self.newest = n;
    }
}

/// News, and then later news.
fn both(news: Option<News>, later: Option<News>) -> Option<News> {
    match (news, later) {
        (Some(news), Some(later)) => Some(news.and(later)),
        (news, later) => news.or(later),
    }
}

/// The time of day, in UTC.
pub(crate) fn clock() -> String {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let s = since.unwrap_or_default().as_secs() % 86_400;
    format!("{:02}:{:02}:{:02} UTC", s / 3600, s / 60 % 60, s % 60)
}

/// Whether a wait's caller has gone, or a `stop` waits, so that it ends.
pub(crate) fn over() -> bool {
    caller::wait(Duration::ZERO)
}

/// The timeline, as the daemon and the sources' threads share it.
pub(crate) struct Timeline {
    began: Instant,
    state: Mutex<State>,
    changed: Condvar,
    /// How many of the sources' threads want the state.
    wanting: AtomicUsize,
}

impl Timeline {
    pub(crate) fn new() -> Timeline {
        Timeline {
            began: Instant::now(),
            state: Mutex::default(),
            changed: Condvar::new(),
            wanting: AtomicUsize::new(0),
        }
    }

    /// Milliseconds since the session began.
    pub(crate) fn now(&self) -> u64 {
        u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX)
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

    /// Runs `wait`, waking it once its caller has gone or a `stop` waits.
    pub(crate) fn attended<T>(&self, wait: impl FnOnce() -> T) -> std::io::Result<T> {
        let Some(caller) = caller::fd() else {
            return Ok(wait());
        };
        // Its other end closes once the wait has ended.
        let (ended, waiting) = std::io::pipe()?;
        std::thread::scope(|scope| {
            let attend = || {
                let mut fds = [&caller as &dyn AsFd, &ended]
                    .map(|fd| PollFd::from_borrowed_fd(fd.as_fd(), PollFlags::IN));
                while matches!(poll(&mut fds, None), Err(Errno::INTR)) {}
                // With the state, so that it does not come between a wait's look and its sleep.
                let state = self.lock();
                self.changed.notify_all();
                drop(state);
            };
            std::thread::Builder::new().spawn_scoped(scope, attend)?;
            let done = wait();
            drop(waiting);
            Ok(done)
        })
    }

    /// Waits until all that the sources have printed by now is in the timeline, and that they exited, or `until`. What
    /// a probe prints counts once its run has ended.
    pub(crate) fn settle<'a>(
        &self,
        mut state: MutexGuard<'a, State>,
        until: u64,
    ) -> MutexGuard<'a, State> {
        let sources = state.sources.iter().filter(|s| !s.probed());
        let outs: Vec<(Arc<Out>, u64)> = sources
            .filter_map(|s| s.out.clone())
            .map(|out| (Arc::clone(&out), out.soon()))
            .collect();
        let pending = |state: &State, (out, soon): &(Arc<Out>, u64)| {
            let of = |s: &&Source| s.out.as_ref().is_some_and(|o| Arc::ptr_eq(o, out));
            let source = state.sources.iter().find(of);
            source.is_some_and(|s| {
                let exits = matches!(s.run, Run::On(..)) && out.exited();
                exits || !out.taken() && out.passed() < *soon
            })
        };
        while outs.iter().any(|out| pending(&state, out)) && self.now() < until && !over() {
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

    /// Starts `argv` as the source `name`, on a thread that follows it: its pid, and how many lines of the source of that
    /// name there was are unread. It must have ended; its lines stay, and no wait goes back to them.
    pub(crate) fn add(
        self: &Arc<Self>,
        name: &str,
        argv: &[String],
        mode: Mode,
    ) -> Result<(Pid, Option<u64>), String> {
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
            marked: Mark { runs: 1, lines: 0 },
            exit: None,
            answer: Arc::default(),
            uncompared: 0,
            since: now,
            news: None,
            taken: None,
            ending: false,
            entries: VecDeque::new(),
            bytes: 0,
            before: newest,
            seen: newest,
            kinds: Digest::default(),
            lost: 0,
            gone: 0,
            last: None,
            stuck: Vec::new(),
        };
        let mut unread = None;
        if let Some((at, mut old)) = old.map(|at| (at, state.sources.remove(at))) {
            let lines = old.after(old.seen).filter(|e| e.what == What::Line).count();
            unread = Some(old.lost + lines as u64);
            source.entries = std::mem::take(&mut old.entries);
            source.kinds = std::mem::take(&mut old.kinds);
            (source.bytes, source.gone) = (old.bytes, old.gone);
            state.sources.insert(at, source);
            state.push(name, now, None, [(What::Note, "added again".to_owned())]);
            let newest = state.newest;
            if let Some(source) = state.find(name) {
                (source.before, source.seen) = (newest, newest);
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

    /// Asks the sources `names` to end, with a SIGTERM to each one's process group, and waits a grace: the names of those
    /// that have not.
    pub(crate) fn ask(&self, names: &[String]) -> Vec<String> {
        self.signal(names, GRACE, |out, _| out.terminate())
    }

    /// Kills the sources `names`, with everything in their sessions: the names of those still there.
    pub(crate) fn kill(&self, names: &[String]) -> Vec<String> {
        self.signal(names, KILL_GRACE, |_, pid| kill(pid))
    }

    /// Ends the sources `names` as `how` does, and waits for `grace` at most: the names of those still there.
    fn signal(&self, names: &[String], grace: Duration, how: impl Fn(&Out, Pid)) -> Vec<String> {
        let mut state = self.lock();
        for source in state.sources.iter_mut().filter(|s| names.contains(&s.name)) {
            source.ending = true;
            // It is not reaped while it is `On` or `Left`, so the pid is still its own.
            if let (Run::On(pid, _) | Run::Left(pid), Some(out)) = (source.run, &source.out) {
                how(out, pid);
            }
        }
        drop(state);
        self.changed.notify_all();
        let on = |state: &State| -> Vec<String> {
            let on = state.sources.iter().filter(|s| s.run != Run::Over);
            on.map(|s| s.name.clone())
                .filter(|name| names.contains(name))
                .collect()
        };
        self.wait_for(Instant::now() + grace, |state| on(state).is_empty());
        on(&self.lock())
    }

    /// Forgets the source `name` and its lines.
    pub(crate) fn forget(&self, name: &str) {
        self.lock().sources.retain(|s| s.name != name);
    }
}

/// What a run of a probe printed, and when it began.
#[derive(Default)]
pub(crate) struct Answer {
    pub(crate) lines: Vec<String>,
    bytes: usize,
    /// How many lines are not among them, being too many.
    more: u64,
    pub(crate) began: u64,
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
}

/// Which processes could not be killed.
pub(crate) fn unkillable(pids: &[Pid]) -> String {
    let pids: Vec<String> = pids.iter().map(ToString::to_string).collect();
    format!("as it cannot be killed: pid {}", pids.join(", "))
}

/// The thread that follows one source, and starts its command again as its mode says.
struct Follower {
    timeline: Arc<Timeline>,
    name: String,
    argv: Vec<String>,
    mode: Mode,
}

impl Follower {
    fn follow(self, first: Running) {
        let mut next = Ok(first);
        let mut before: Option<(Arc<Answer>, Exit)> = None;
        loop {
            let began = Instant::now();
            let again = before.as_ref().is_some_and(|b| b.1 == Exit::Unstarted);
            let (answer, exit) = match &mut next {
                Ok(running) => self.run(running),
                Err(why) => self.unstarted(std::mem::take(why), again),
            };
            if let Mode::Probe(_) = self.mode {
                let now = (Arc::new(answer), exit);
                self.probed(before.as_ref(), &now);
                before = Some(now);
            }
            self.rest(if self.mode == Mode::Once {
                Run::Over
            } else {
                Run::Between
            });
            // Its pid has left the state, so nobody signals it once it may be another's.
            if let Ok(running) = &mut next {
                running.reap();
            }
            let again = match self.mode {
                Mode::Once => return,
                Mode::Restart => Instant::now() + RESTART_AFTER,
                Mode::Probe(every) => began + every,
            };
            let ending = |state: &mut State| state.find(&self.name).is_none_or(|s| s.ending);
            if self.timeline.wait_for(again, ending) {
                return self.rest(Run::Over);
            }
            next = Running::start(&self.argv);
            if let Ok(running) = &next {
                self.started(running);
            }
        }
    }

    /// Follows a run to its end. Its lines go into the timeline as they come, and its exit as soon as it exits; but a
    /// probe's are returned, as only what differs from the run before is for the timeline.
    fn run(&self, running: &mut Running) -> (Answer, Exit) {
        let limit = match self.mode {
            Mode::Probe(every) => Some(every.max(PROBE_LIMIT)),
            Mode::Once | Mode::Restart => None,
        };
        let mut splitter = Splitter::default();
        let mut answer = Answer {
            began: self.timeline.now(),
            ..Answer::default()
        };
        let mut ended = Exit::Unstarted;
        let pid = running.pid;
        let stuck = running.follow(limit, &mut |printed| {
            let mut lines = Vec::new();
            match printed {
                Printed::Bytes(bytes) => splitter.feed(bytes, &mut lines),
                Printed::Unended | Printed::Exited(_) => splitter.end(&mut lines),
            }
            if limit.is_some() {
                answer.add(lines);
            } else if !lines.is_empty() {
                let lines = lines.into_iter().map(|line| (What::Line, line));
                self.record(|_| {}, None, lines);
            }
            if let Printed::Exited(exit) = printed {
                ended = exit;
                if limit.is_none() {
                    self.exited(
                        Run::Left(pid),
                        exit,
                        Vec::new(),
                        self.mode == Mode::Once,
                        None,
                        |_| {},
                    );
                }
            }
            splitter.since
        });
        if !stuck.is_empty() {
            let left = (What::Note, format!("left running, {}", unkillable(&stuck)));
            self.record(|source| source.stuck = stuck, None, [left]);
        }
        (answer, ended)
    }

    /// Records entries, of the run of a probe that began at `run` if they are of one, and what `change` does to the
    /// source after them.
    fn record(
        &self,
        change: impl FnOnce(&mut Source),
        run: Option<u64>,
        entries: impl IntoIterator<Item = (What, String)>,
    ) {
        let now = self.timeline.now();
        let mut state = self.timeline.enter();
        state.push(&self.name, now, run, entries);
        if let Some(source) = state.find(&self.name) {
            change(source);
        }
        self.timeline.changed.notify_all();
    }

    /// Records that no process of the source runs.
    fn rest(&self, run: Run) {
        let change = |source: &mut Source| {
            source.run = run;
            source.out = None;
        };
        self.record(change, None, None);
    }

    /// Records a run that could not start, and why, unless that is so `again`: it counts as one that failed.
    fn unstarted(&self, why: String, again: bool) -> (Answer, Exit) {
        let exit = Exit::Unstarted;
        if !again {
            self.record(|_| {}, None, [(What::Note, why)]);
        }
        if self.mode == Mode::Restart {
            self.exited(Run::Between, exit, Vec::new(), false, None, |_| {});
        }
        let began = self.timeline.now();
        let answer = Answer {
            began,
            ..Answer::default()
        };
        (answer, exit)
    }

    /// Records a run that began.
    fn started(&self, running: &Running) {
        let now = self.timeline.now();
        let change = |source: &mut Source| {
            source.run = Run::On(running.pid, now);
            source.out = Some(Arc::clone(&running.out));
            source.runs += 1;
            // Asked to end while it started.
            if source.ending {
                kill(running.pid);
            }
        };
        let note = (self.mode == Mode::Restart).then(|| (What::Note, "started again".to_owned()));
        self.record(change, None, note);
    }

    /// Records how a run ended, after `entries`, whether that is news, when it `began` if it is a probe's, and what
    /// `besides` does to the source.
    fn exited(
        &self,
        run: Run,
        exit: Exit,
        mut entries: Vec<(What, String)>,
        news: bool,
        began: Option<u64>,
        besides: impl FnOnce(&mut Source),
    ) {
        let now = self.timeline.now();
        entries.push((What::Exit(exit.status()), exit.to_string()));
        let change = |source: &mut Source| {
            besides(source);
            source.run = run;
            source.exit = Some((exit, now));
            let Some(last) = source.entries.back().filter(|_| news).cloned() else {
                return;
            };
            source.news = both(source.news.take(), Some(News::of(last, !exit.ok())));
        };
        self.record(change, began, entries);
    }

    /// Records a probe's run: what it says that the one before did not.
    fn probed(&self, before: Option<&(Arc<Answer>, Exit)>, (answer, exit): &(Arc<Answer>, Exit)) {
        let entries = compare(before.map(|(b, _)| &**b), answer);
        let was = before.map(|(_, exit)| exit);
        let turned = was.is_none_or(|was| was.ok() != exit.ok());
        let now = self.timeline.now();
        let change = |source: &mut Source| {
            source.answer = Arc::clone(answer);
            source.uncompared += answer.more;
            source.run = Run::Between;
            if turned {
                source.since = now;
            }
            source.exit = Some((*exit, now));
        };
        if was == Some(exit) {
            return self.record(change, Some(answer.began), entries);
        }
        // How the first run ends is what it is, not a change.
        self.exited(
            Run::Between,
            *exit,
            entries,
            turned && was.is_some(),
            Some(answer.began),
            change,
        );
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
    let mut gone = differ(had, &now.lines);
    // Of a single line, such as a number, the new one says it.
    if had.len() == 1 && now.lines.len() == 1 {
        gone.clear();
    }
    let new = differ(&now.lines, had).into_iter();
    gone.into_iter()
        .map(|line| (What::Note, format!("no longer: {line}")))
        .chain(new.map(|line| (What::Line, line)))
        .collect()
}
