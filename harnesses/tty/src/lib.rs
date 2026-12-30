//! tty-harness: any program in a pseudo-terminal, behind the harness contract (`harness-kit`'s `HARNESS.md`).
//!
//! `start` runs a program; `look` shows its screen; `send` types keys; `run` gives a shell or a REPL a line and waits until
//! it ends, in an integrated bash or zsh for its exit status; `wait` waits for text, quiet, an end or a change; `stop`
//! ends the program's session, background jobs included. Guards stop an action at a prompt whose text contains one; the prompt is left open.

#![deny(unsafe_code)]

pub mod grid;
pub mod guard;
pub mod keys;
pub mod pty;
pub mod shell;
pub mod vt;

use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{PipeReader, PipeWriter};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use harness_kit::{
    ACTION_MAX_MS, Args, Bounds, Env, Field, Harness, Known, Outcome, Reason, Reply, Sessions,
    Spec, Trace, Verdict, bounded, caller,
};
use serde::Serialize;

use crate::grid::{COLS_MAX, COLS_MIN, Pos, ROWS_MAX, ROWS_MIN};
use crate::guard::Guards;
use crate::pty::{Got, Input, Pty, Waits};
use crate::shell::{Mark, Shell};
use crate::vt::Vt;

/// Most arguments a program may be started with, and the longest one.
const ARGV_MAX: usize = 64;
const ARG_MAX: usize = 4096;
/// Longest `send` keys or paste, and `run` line, in characters as written: a request holds 64 KiB.
const KEYS_MAX: usize = 32 * 1024;
/// Most guard texts one request takes, and the longest.
const GUARDS_MAX: usize = 16;
const GUARD_MAX: usize = 80;
/// Longest text `wait` looks for.
const TEXT_MAX: usize = 200;
/// Default and longest quiet a `send` waits for after each line it types.
const SEND_QUIET_MS: u64 = 200;
const QUIET_MAX_MS: u64 = 60_000;
/// Default time bounds, in milliseconds.
const START_TIMEOUT_MS: u64 = 10_000;
const SEND_TIMEOUT_MS: u64 = 10_000;
const RUN_TIMEOUT_MS: u64 = 30_000;
const WAIT_TIMEOUT_MS: u64 = 10_000;
/// How long a program that is not an integrated shell must be quiet after it starts to count as ready.
const START_QUIET: Duration = Duration::from_millis(300);
/// How long output rests before the program is first looked at, to see whether it waits for input. It is looked at
/// again after twice as long each time, as nothing tells when a program starts to wait.
const REST: Duration = Duration::from_millis(200);
const REST_MAX: Duration = Duration::from_secs(2);
/// After output arrives, how much longer the same observation gathers more.
const BURST: Duration = Duration::from_millis(15);
/// Longest a REPL is given to show what was pasted.
const PASTE_SHOWN: Duration = Duration::from_secs(1);
/// Longest the last output of a program that has ended is read for.
const LAST_OUTPUT: Duration = Duration::from_millis(500);
/// The default screen.
const ROWS_DEFAULT: u64 = 30;
const COLS_DEFAULT: u64 = 100;
/// How the detail begins when a program did not read all the keys.
const CUT: &str = "the program took";
/// The detail of an action that waited, when whoever asked no longer does.
const OVER: &str = "the wait was cut short, as its caller has gone or a stop waits";
/// What a detail ends with when it cannot say whether the program works or waits.
const UNSEEN: &str = "; whether it works or waits for more cannot be seen here";
/// Bytes read from the terminal at a time.
const READ_CHUNK: usize = 16 * 1024;

/// The program in the terminal, and what the harness knows of it.
struct Program {
    pty: Pty,
    vt: Vt,
    shell: Option<Shell>,
    /// What the integrated shell's marks end in.
    key: String,
    phase: Phase,
    /// What was typed at the prompt since it came.
    typed: Typed,
    /// Whether the last keys went to a running command. Those it did not read are at the next prompt, where the shell runs
    /// a line of them at once, and otherwise the cursor is past `input`, the column the prompt ended at.
    ahead: bool,
    input: u16,
    /// How many commands an old bash has counted.
    count: Option<u64>,
    last_exit: Known<i32>,
    cwd: Known<String>,
    title: Known<String>,
}

/// Reads the program's output while no request does: a program whose output no one reads stops once the terminal is full.
struct Reader {
    /// Closing it asks for the program back.
    stop: PipeWriter,
    thread: JoinHandle<Option<Program>>,
}

impl Reader {
    fn end(self) -> Option<Program> {
        drop(self.stop);
        self.thread.join().ok().flatten()
    }
}

impl Program {
    /// Keeps the screen up to date, and answers what the program asks its terminal, until `stop` closes.
    fn read_until(mut self, stop: &PipeReader) -> Program {
        let mut buf = vec![0; READ_CHUNK];
        while self.pty.output_before(stop) {
            let Ok(Got::Bytes(n)) = self.pty.read(&mut buf, Instant::now()) else {
                break;
            };
            // A failure here is the next request's to tell.
            let _ = self.take(buf.get(..n).unwrap_or_default());
        }
        self
    }

    /// Draws what the program wrote, and answers what it asked its terminal.
    fn take(&mut self, output: &[u8]) -> Result<(), String> {
        self.vt.feed(output);
        let answers = self.vt.take_answers();
        if !answers.is_empty() {
            // One that the program does not read is at the next prompt, as keys typed ahead are.
            self.ahead |= self.phase != Phase::Prompt;
            // A program that takes no answer does not wait for one.
            self.pty.write(&answers, Instant::now())?;
        }
        Ok(())
    }

    /// The line the cursor is on, with the rows it wrapped from.
    fn prompt(&self) -> String {
        let mut lines = self.vt.lines().into_iter();
        lines
            .find(|l| l.cursor)
            .map_or_else(String::new, |l| l.text)
    }

    /// The last command's status, in words.
    fn exit(&self) -> String {
        match self.last_exit {
            Known::Seen { value, .. } | Known::Remembered { value, .. } => format!("exit {value}"),
            Known::Unknown => "ended; its exit status is unknown".to_owned(),
        }
    }

    /// Whether keys are at an integrated shell's prompt: the cursor is not where the prompt ended, or there is text after
    /// it. A background job that writes moves the cursor too, to a row of its own.
    fn typed_at_prompt(&self) -> bool {
        let mut row = String::new();
        self.vt.grid().row_text(self.vt.cursor().y, &mut row);
        let moved = self.vt.cursor().x != self.input;
        let keys = moved || row.chars().skip(self.input.into()).any(|c| c != ' ');
        match self.typed {
            Typed::Line => true,
            Typed::Keys => keys,
            Typed::Nothing => self.ahead && moved && !self.prompt().is_empty(),
        }
    }

    /// Whether an integrated shell is at its prompt, and no line was ended there that it has yet to run.
    fn prompted(&self) -> bool {
        self.phase == Phase::Prompt && self.typed != Typed::Line
    }

    /// Whether a REPL, or any other program that is not an integrated shell, is at a prompt whose end it marks. A question
    /// has no such mark, and is not for `run` to answer: models that sent lines one after another confirmed one so.
    fn at_marked_prompt(&self) -> bool {
        // The rest of a command that an integrated shell asks for may look like its prompt.
        let other = self.shell.is_none() || !self.pty.foreground();
        let takes = matches!(self.waiting(), Waits::For(Input::Keys | Input::Line));
        other && takes && self.vt.at_marked_prompt()
    }

    /// What the program is seen to wait for. A prompt that it marks shows that where the system does not.
    fn waiting(&self) -> Waits {
        match self.pty.waiting() {
            Waits::Unknown if self.vt.marked() && self.vt.at_marked_prompt() => {
                self.pty.takes().map_or(Waits::Unknown, Waits::For)
            }
            seen => seen,
        }
    }
}

/// What an integrated shell does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// It runs a command, or starts.
    Running,
    /// The command ended, and the prompt is still to come.
    Prompting,
    /// It waits at its prompt for a command line.
    Prompt,
}

/// What was typed since the last prompt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Typed {
    Nothing,
    Keys,
    /// A line was ended, so its command runs, though the shell may not have said so yet.
    Line,
}

/// The harness: its session directory, and the program it runs, if any.
pub struct Tty {
    dir: PathBuf,
    started: Instant,
    program: Option<Program>,
    /// Who has the program between requests.
    reader: Option<Reader>,
    buf: Vec<u8>,
    /// The screen as it was at the last reply that told what is on it.
    shown: String,
    /// The line the cursor was on then.
    asked: String,
    /// What happened since the request being answered began.
    trace: Trace,
}

/// How an action waits, and what stops it besides its plan, a guard, its bounds and the program's end.
#[derive(Clone, Copy, Debug)]
enum Mode<'a> {
    /// Gather output until none has come for this long.
    Quiet(Duration),
    /// Stop when the command line just typed has ended and the prompt is back.
    Command {
        /// Whether the shell ran it: it runs no empty line, comment, or failed history expansion.
        started: bool,
    },
    /// Stop as a `wait` was asked to.
    Wait(Target<'a>),
    /// Watch output; the plan decides.
    Watch,
}

/// What ends a `wait`, whichever is first; with none, a screen that is not the one last shown to the caller.
#[derive(Clone, Copy, Debug, Default)]
struct Target<'a> {
    text: Option<&'a str>,
    gone: Option<&'a str>,
    quiet: Option<Duration>,
    /// The program waits for input, or an integrated shell is at its prompt.
    ready: bool,
    /// Ready is a REPL at its prompt again, after a `run` gave it a line.
    repl: bool,
}

impl Target<'_> {
    /// Whether nothing is named, so any change ends it.
    fn any(&self) -> bool {
        self.text.is_none() && self.gone.is_none() && self.quiet.is_none() && !self.ready
    }

    /// Which text came, or is gone, as was waited for. One that a reply showed already does not come again by being there.
    fn met(&self, vt: &Vt) -> Option<String> {
        let lines = vt.lines();
        if let Some(text) = self.text {
            if lines.iter().any(|l| l.new && l.text.contains(text)) {
                return Some(format!("{text:?} is on the screen"));
            }
            if vt.scrolled_has(text) {
                return Some(format!("{text:?} came and scrolled off the screen"));
            }
        }
        let gone = self
            .gone
            .filter(|gone| !lines.iter().any(|l| l.text.contains(gone)))?;
        Some(format!("{gone:?} is not on the screen"))
    }
}

/// One step of an action.
enum Step {
    Keys(Vec<u8>),
    Idle,
}

/// What one observation saw.
#[derive(Debug, Default)]
struct Obs {
    /// The observation waited a whole quiet period and nothing came.
    quiet: bool,
    /// The program wrote something.
    wrote: bool,
    /// The program has ended, with this status.
    ended: Option<i32>,
    marks: Vec<Mark>,
    /// The line the cursor is on, when it holds a guard's text and output rests there.
    open: Option<String>,
    /// What the program was seen to wait for, when the action heeds that.
    waiting: Option<Input>,
    /// With a guard given, whether the program is seen to wait for the next line.
    asks: bool,
}

/// The program as the bounded loop drives it.
struct Session<'a> {
    p: &'a mut Program,
    buf: &'a mut Vec<u8>,
    mode: Mode<'a>,
    guards: Guards<'a>,
    shown: &'a str,
    /// The line the cursor was on then.
    asked: &'a str,
    started: Instant,
    deadline: Instant,
    /// How many bytes of this action's keys went, and whether the program took no more in time.
    sent: usize,
    cut: bool,
}

impl Session<'_> {
    /// Whether there is something to tell already, so that waiting for more output would only delay it.
    fn told(&mut self) -> bool {
        if self.cut || self.p.pty.status().is_some() {
            return true;
        }
        let Mode::Wait(target) = self.mode else {
            return false;
        };
        target.met(&self.p.vt).is_some()
            || (target.any() && (self.changed() || self.p.phase == Phase::Prompt))
            || self.over(target)
    }

    /// Whether the screen is not the one last shown. While a shell is about to show its prompt it is not said to be.
    fn changed(&self) -> bool {
        self.p.phase != Phase::Prompting
            && (self.p.vt.has_news() || self.p.vt.grid().text() != self.shown)
    }

    /// Whether an integrated shell is back at its prompt, which ends a `wait` for it to be ready, and one for a text if a
    /// command ended meanwhile. What a background job writes is waited for at the prompt.
    fn over(&self, target: Target<'_>) -> bool {
        let ended = target.quiet.is_none()
            && !target.any()
            && matches!(self.p.last_exit, Known::Seen { .. });
        self.p.prompted() && (target.ready || ended)
    }

    /// Whether the action stops once the program waits for `input`. A `wait` for a text does for a question its caller has
    /// not seen, which leaves the cursor after it: one that reads lines may write a log, and one that takes keys may pass
    /// on what works elsewhere, as `ssh` does.
    fn heeds(&self, input: Input) -> bool {
        match self.mode {
            // Of the plans that watch, only the start of a shell waits, and its startup may ask something.
            Mode::Command { .. } | Mode::Watch => true,
            Mode::Wait(target) => {
                target.ready
                    || target.quiet.is_none()
                        && !target.any()
                        && input != Input::Keys
                        && self.p.vt.cursor().x > 0
                        && self.changed()
                        && self.p.prompt() != self.asked
            }
            Mode::Quiet(_) => false,
        }
    }

    /// Whether the line the cursor is on holds a guard's text.
    fn named(&self) -> bool {
        self.guards.find(&self.p.prompt()).is_some()
    }

    /// Whether output rests at a line that holds a guard's text, for a burst: one that is only passing by is no prompt.
    fn guarded(
        &mut self,
        obs: &mut Obs,
        trace: &mut Trace,
        until: Instant,
    ) -> Result<bool, String> {
        let until = until.max(Instant::now() + 4 * BURST);
        while self.named() && !self.abandoned() {
            if Instant::now() >= until {
                return Ok(true);
            }
            match self.p.pty.read(self.buf, Instant::now() + BURST)? {
                Got::Bytes(n) => {
                    obs.quiet = false;
                    self.p.take(self.buf.get(..n).unwrap_or_default())?;
                    self.absorb(obs, trace);
                }
                Got::Nothing => return Ok(true),
                Got::Closed | Got::Exited => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Whether the action only waits by now, and nobody waits for it any more.
    fn abandoned(&self) -> bool {
        let waits = match self.mode {
            Mode::Wait(_) => true,
            Mode::Command { .. } => self.sent > 0,
            _ => false,
        };
        waits && caller::wait(Duration::ZERO)
    }

    fn at(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Takes the marks the terminal emulator gathered.
    fn absorb(&mut self, obs: &mut Obs, trace: &mut Trace) {
        let at = self.at();
        let oscs: Vec<(String, Pos)> = self.p.vt.take_oscs().collect();
        for (mark, pos) in oscs
            .iter()
            .filter_map(|(o, pos)| Some((shell::mark(o, &self.p.key)?, pos)))
        {
            match &mark {
                Mark::PromptStart(pid, _) | Mark::PromptEnd(pid) if *pid != self.p.pty.pid() => {
                    continue;
                }
                Mark::PromptStart(_, status) => {
                    // One that is only drawn again tells no command's end.
                    if self.p.phase != Phase::Prompt {
                        self.p.last_exit =
                            status.map_or(Known::Unknown, |value| Known::Seen { value, at });
                        trace.push("exit", &self.p.exit());
                    }
                }
                Mark::PromptEnd(_) => {
                    // A prompt that is only drawn again, as after ^L, keeps the keys typed at it.
                    if self.p.phase != Phase::Prompt || self.p.typed == Typed::Line {
                        self.p.typed = Typed::Nothing;
                    }
                    self.p.phase = Phase::Prompt;
                    self.p.input = pos.x;
                }
                // A prompt that is drawn again says the same number.
                Mark::CommandStart(Some(count))
                    if self
                        .p
                        .count
                        .replace(*count)
                        .is_none_or(|last| last == *count) =>
                {
                    continue;
                }
                Mark::CommandStart(_) => {
                    self.p.phase = Phase::Running;
                    trace.push("command", "started");
                }
                Mark::CommandEnd => {
                    self.p.phase = Phase::Prompting;
                }
                Mark::Cwd(dir) => {
                    self.p.cwd = Known::Seen {
                        value: dir.clone(),
                        at,
                    }
                }
                Mark::Title(title) => {
                    self.p.title = Known::Seen {
                        value: title.clone(),
                        at,
                    };
                    trace.push("title", title);
                }
            }
            obs.marks.push(mark);
        }
    }

    /// Takes output for at most `longest`, or until none has come for `gap`.
    fn drain(&mut self, longest: Duration, gap: Duration) -> Result<(), String> {
        let stop = Instant::now() + longest;
        while Instant::now() < stop
            && let Got::Bytes(n) = self.p.pty.read(self.buf, Instant::now() + gap)?
        {
            self.p.take(self.buf.get(..n).unwrap_or_default())?;
        }
        Ok(())
    }

    /// Reads output until `until`, or, after some arrives, until its burst or a quiet period is over, or there is
    /// something to tell: a program that never stops writing holds up nothing.
    fn gather(&mut self, obs: &mut Obs, trace: &mut Trace, until: Instant) -> Result<(), String> {
        let quiet = match self.mode {
            Mode::Quiet(q) => Some(q),
            Mode::Wait(target) => target.quiet,
            _ => None,
        };
        let mut wait_until = match quiet {
            Some(q) => (Instant::now() + q).min(until),
            None => until,
        };
        let waits = matches!(self.mode, Mode::Wait(_));
        let mut burst = None;
        let mut rest = REST;
        while !self.abandoned() {
            let look = wait_until.min(Instant::now() + rest);
            match self.p.pty.read(self.buf, look)? {
                Got::Bytes(n) => {
                    obs.wrote = true;
                    self.p.take(self.buf.get(..n).unwrap_or_default())?;
                    self.absorb(obs, trace);
                    let now = Instant::now();
                    let over = *burst.get_or_insert(now + BURST);
                    if now >= until
                        || self.told()
                        || quiet.is_none() && now >= over
                        || waits && self.named()
                    {
                        return Ok(());
                    }
                    wait_until = quiet.map_or(over, |q| now + q).min(until);
                }
                Got::Nothing if Instant::now() < wait_until => {
                    obs.waiting = match self.p.waiting() {
                        Waits::For(input) if self.heeds(input) => Some(input),
                        _ => None,
                    };
                    // A line editor may draw its prompt again before it runs the line, so this counts once output rests.
                    obs.quiet = matches!(self.mode, Mode::Command { .. }) && self.p.prompted();
                    if obs.waiting.is_some() || obs.quiet {
                        return Ok(());
                    }
                    rest = (2 * rest).min(REST_MAX);
                }
                Got::Nothing => {
                    obs.quiet = quiet.is_some() && Instant::now() < until;
                    return Ok(());
                }
                // Nothing more comes from a terminal that is closed, though the program may run on.
                Got::Closed => {
                    obs.quiet = quiet.is_some();
                    return Ok(());
                }
                Got::Exited => return Ok(()),
            }
        }
        Ok(())
    }
}

impl Env for Session<'_> {
    type Obs = Obs;
    type Action = Step;

    fn observe(&mut self, trace: &mut Trace, until: Instant) -> Result<Obs, String> {
        let mut obs = Obs::default();
        let open = matches!(self.mode, Mode::Wait(_)) && self.named();
        if until > Instant::now() && !self.told() && !open {
            self.gather(&mut obs, trace, until)?;
        } else {
            // What is there now, without waiting, for at most a burst: a program that never stops writing would
            // otherwise keep this from ever returning.
            self.drain(BURST, Duration::ZERO)?;
            self.absorb(&mut obs, trace);
        }
        let guarded = self.guarded(&mut obs, trace, until)?;
        obs.ended = self.p.pty.status();
        if obs.ended.is_some() {
            // Its last output may still be on the way.
            self.drain(LAST_OUTPUT, 2 * BURST)?;
            self.absorb(&mut obs, trace);
        }
        obs.open = guarded.then(|| self.p.prompt());
        obs.asks = !self.guards.is_empty()
            && obs.quiet
            && (self.p.prompted() || matches!(self.p.waiting(), Waits::For(_)));
        Ok(obs)
    }

    fn act(&mut self, step: Step, trace: &mut Trace) -> Result<(), String> {
        match step {
            Step::Keys(keys) => {
                let keys = if self.p.vt.application_keys() {
                    keys::application(&keys)
                } else {
                    keys
                };
                let line = keys.ends_with(b"\r") || keys.ends_with(b"\n");
                let running = self.p.phase != Phase::Prompt || self.p.typed == Typed::Line;
                self.p.ahead = running;
                if line {
                    self.p.vt.leave_prompt();
                }
                self.p.typed = if line || self.p.typed == Typed::Line {
                    Typed::Line
                } else {
                    Typed::Keys
                };
                if let Mode::Command { .. } = self.mode {
                    self.p.phase = Phase::Running;
                }
                let sent = self.p.pty.write(&keys, self.deadline)?;
                // A line that is run is on the screen.
                if let Mode::Quiet(_) = self.mode {
                    trace.push("sent", &keys::escape(&keys[..sent]));
                }
                self.sent += sent;
                self.cut = sent < keys.len();
                Ok(())
            }
            Step::Idle => Ok(()),
        }
    }

    fn judge(&mut self, _: &Obs, after: &Obs, trace: &mut Trace) -> Verdict {
        let target = match self.mode {
            Mode::Wait(target) => Some(target),
            _ => None,
        };
        if let Some(met) = target.and_then(|t| t.met(&self.p.vt)) {
            return Verdict::Stop(Reason::Done, met);
        }
        if let Some(status) = after.ended {
            trace.push("ended", &format!("status {status}"));
            return Verdict::Stop(
                Reason::Ended,
                format!("the program ended with status {status}"),
            );
        }
        if self.cut {
            let detail = format!(
                "{CUT} the first {} bytes of the keys in time; the rest were not sent",
                self.sent
            );
            return Verdict::Stop(Reason::Bound, detail);
        }
        for mark in &after.marks {
            match (&mut self.mode, mark) {
                (Mode::Command { started }, Mark::CommandStart(_)) => *started = true,
                (Mode::Command { started: true }, Mark::PromptEnd(_)) => {
                    return Verdict::Stop(Reason::Done, self.p.exit());
                }
                _ => {}
            }
        }
        if let Some(target) = target.filter(|t| self.over(*t)) {
            let detail = match self.p.last_exit {
                Known::Unknown => "the shell is at its prompt".to_owned(),
                _ => self.p.exit(),
            };
            return if target.ready {
                Verdict::Stop(Reason::Done, detail)
            } else {
                Verdict::Stop(Reason::Changed, format!("the command ended: {detail}"))
            };
        }
        if let Some(prompt) = &after.open
            && let Some(guard) = self.guards.find(prompt)
        {
            trace.push("prompt", prompt);
            return Verdict::Stop(
                Reason::Guard,
                format!("stopped at a prompt that contains {guard:?}; it is left open"),
            );
        }
        if matches!(self.mode, Mode::Command { .. }) && after.quiet {
            let detail = "the shell ran no command and is at its prompt".to_owned();
            return Verdict::Stop(Reason::Changed, detail);
        }
        if let Some(input) = after.waiting {
            let prompt = self.p.at_marked_prompt();
            let reason = match target {
                Some(t) if t.ready && (!t.repl || prompt) => Reason::Done,
                _ => Reason::Changed,
            };
            let detail = if prompt {
                "the program is at its prompt"
            } else {
                waits_for(input)
            };
            return Verdict::Stop(reason, detail.to_owned());
        }
        if target.is_some_and(|t| t.any()) && self.changed() {
            return Verdict::Stop(Reason::Changed, "the screen changed".to_owned());
        }
        if target.is_some_and(|t| t.any()) && self.p.phase == Phase::Prompt {
            return Verdict::Stop(Reason::Done, "the shell is at its prompt".to_owned());
        }
        if self.abandoned() {
            return Verdict::Stop(Reason::Bound, OVER.to_owned());
        }
        Verdict::Same
    }
}

/// What a program that waits for `input` waits for, in words.
fn waits_for(input: Input) -> &'static str {
    match input {
        Input::Line => "the program waits for a line of input",
        Input::Hidden => "the program waits for a line it does not show, as for a password",
        Input::Keys => "the program takes keys",
    }
}

#[derive(Serialize)]
struct Cursor {
    row: u16,
    col: u16,
}

#[derive(Serialize)]
struct Facts<'a> {
    running: bool,
    /// The program's exit status once it has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_status: Option<i32>,
    cursor: Cursor,
    /// The integrated shell, if the program is one.
    shell: Option<Shell>,
    at_prompt: bool,
    /// What the program is seen to wait for.
    waiting: Waits,
    /// The last command's exit status, from the shell's marks.
    last_exit: &'a Known<i32>,
    cwd: &'a Known<String>,
    title: &'a Known<String>,
}

#[derive(Serialize)]
struct NoProgram {
    running: bool,
}

/// Whether `text` holds a character that a terminal takes as a key, not as text.
fn holds_keys(text: &str) -> bool {
    text.contains(|c: char| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
}

/// `text` as a terminal pastes it: its line ends as Enter.
fn as_typed(text: &str) -> String {
    text.replace("\r\n", "\r").replace('\n', "\r")
}

/// `text` as one paste, marked as such.
fn bracketed(text: &str) -> Vec<u8> {
    format!("\x1b[200~{}\x1b[201~", as_typed(text)).into_bytes()
}

/// Whether an action ran out of time.
fn ran_out(reply: &Reply) -> bool {
    let detail = &reply.stopped.detail;
    reply.reason() == Reason::Bound && !detail.starts_with(CUT) && detail != OVER
}

/// Says in a reply that is done that the program may not be, when it is not seen to wait.
fn tell_working(program: Option<&Program>, reply: &mut Reply) {
    if reply.reason() == Reason::Done
        && let Some(p) = program
        && !p.prompted()
    {
        reply.stopped.detail.push_str(match p.waiting() {
            Waits::For(_) => "",
            Waits::No => "; the program is not seen to wait for more, so it may still be working",
            Waits::Unknown => UNSEEN,
        });
    }
}

impl Tty {
    /// A reply with what the program wrote and no reply showed yet, or the whole screen when asked for.
    fn reply(&mut self, reason: Reason, detail: impl Into<String>, whole: bool) -> Reply {
        let Some(p) = self.program.as_mut() else {
            let none = NoProgram { running: false };
            let trace = std::mem::take(&mut self.trace);
            return Reply::new(reason, detail).facts(&none).trace(trace);
        };
        let status = p.pty.status();
        let at_prompt = status.is_none() && (p.prompted() || p.at_marked_prompt());
        let waiting = match status {
            None => p.waiting(),
            Some(_) => Waits::No,
        };
        // What nobody is told is told by the next reply. Asked last, as those looks take a while.
        if caller::gone() {
            return Reply::new(reason, detail);
        }
        let trace = std::mem::take(&mut self.trace);
        let view = p.vt.news(whole);
        self.shown = p.vt.grid().text();
        self.asked = p.prompt();
        let facts = Facts {
            running: status.is_none(),
            exit_status: status,
            cursor: Cursor {
                row: p.vt.cursor().y,
                col: p.vt.cursor().x,
            },
            shell: p.shell,
            at_prompt,
            waiting,
            last_exit: &p.last_exit,
            cwd: &p.cwd,
            title: &p.title,
        };
        let reply = Reply::new(reason, detail)
            .view(view)
            .facts(&facts)
            .trace(trace);
        self.age();
        reply
    }

    /// Takes the program back from whoever read its output since the last request.
    fn take_back(&mut self) {
        if let Some(reader) = self.reader.take() {
            self.program = reader.end();
        }
    }

    /// Ages what was told, so each fact's source says whether it is news.
    fn age(&mut self) {
        if let Some(p) = self.program.as_mut() {
            p.last_exit = std::mem::take(&mut p.last_exit).aged();
            p.cwd = std::mem::take(&mut p.cwd).aged();
            p.title = std::mem::take(&mut p.title).aged();
        }
    }

    /// Why an action needs a running program and there is none, if so.
    fn not_running(&mut self) -> Option<Reply> {
        let ended = match self.program.as_mut() {
            None => return Some(Reply::refused("no program; start one")),
            Some(p) => p.pty.status().is_some(),
        };
        // What it wrote last is the next reply's to show: a caller may pass on no more of a refusal than its detail.
        ended.then(|| {
            Reply::refused("the program has ended; look at its last output, or start another")
        })
    }

    /// A reply that types nothing, when a prompt that one of `guards` names is open already.
    fn open_prompt(&mut self, guards: Vec<&str>) -> Option<Reply> {
        let guards = Guards::new(guards);
        let prompt = self.catch_up(guards.clone())?.open?;
        let guard = guards.find(&prompt)?;
        self.trace.push("prompt", &prompt);
        let detail = format!("a prompt that contains {guard:?} is open; nothing was sent");
        Some(self.reply(Reason::Guard, detail, false))
    }

    /// Runs one action through the kit's bounded loop, until `plan` has no step left: where it ended, if there is a
    /// program.
    fn drive(
        &mut self,
        mode: Mode<'_>,
        guards: Guards<'_>,
        deadline: Instant,
        plan: impl FnMut(&Obs) -> Option<Step>,
    ) -> Option<Outcome<Obs>> {
        let program = self.program.as_mut()?;
        let bounds = Bounds {
            steps: u32::MAX,
            deadline: deadline.min(Instant::now() + Duration::from_millis(ACTION_MAX_MS)),
        };
        let mut session = Session {
            p: program,
            buf: &mut self.buf,
            mode,
            guards,
            shown: &self.shown,
            asked: &self.asked,
            started: self.started,
            deadline: bounds.deadline,
            sent: 0,
            cut: false,
        };
        Some(bounded::run(&mut session, &mut self.trace, bounds, plan))
    }

    /// Takes what the program wrote since the last action, without waiting but to see that a guard's prompt rests.
    fn catch_up(&mut self, guards: Guards<'_>) -> Option<Obs> {
        self.drive(Mode::Watch, guards, Instant::now(), |_| None)?
            .last
    }

    /// [`Tty::drive`], answered with where it ended. `done` is the detail of an action that reached its target without
    /// saying more.
    fn act(
        &mut self,
        mode: Mode<'_>,
        guards: Guards<'_>,
        deadline: Instant,
        done: &str,
        plan: impl FnMut(&Obs) -> Option<Step>,
    ) -> Reply {
        let Some(outcome) = self.drive(mode, guards, deadline, plan) else {
            return Reply::refused("no program; start one");
        };
        let detail = match (outcome.reason, outcome.detail.is_empty()) {
            (Reason::Done, true) => done.to_owned(),
            _ => outcome.detail,
        };
        self.reply(outcome.reason, detail, false)
    }

    fn start(&mut self, input: &Args) -> Reply {
        if let Some(p) = self.program.as_mut()
            && p.pty.status().is_none()
        {
            return Reply::refused("a program is running; stop the session first");
        }
        let argv: Vec<String> = input.texts("argv").into_iter().map(str::to_owned).collect();
        let rows = u16::try_from(input.int("rows").unwrap_or(ROWS_DEFAULT)).unwrap_or(ROWS_MAX);
        let cols = u16::try_from(input.int("cols").unwrap_or(COLS_DEFAULT)).unwrap_or(COLS_MAX);
        let clean = input.flag("clean");
        let integrated = if input.flag("plain") {
            None
        } else {
            shell::integrate(&argv, &self.dir, clean)
        };
        let (shell, spawn_argv, mut env) = match integrated {
            Some(i) => (Some(i.shell), i.argv, i.env),
            None if clean => {
                return Reply::refused(
                    "clean needs an integrated, non-login bash or zsh with only -i or bash --noprofile",
                );
            }
            None => (None, argv, Vec::new()),
        };
        // Random, as each state of the standard library's hasher is.
        let key = format!("{:016x}", RandomState::new().build_hasher().finish());
        if let Some(shell) = shell
            && let Err(why) = shell::write_file(&self.dir, shell, clean, &key)
        {
            return Reply::error(why);
        }
        if !input.flag("plain") {
            match shell::write_python(&self.dir) {
                Ok(path) => env.push((shell::PYTHON_STARTUP, path)),
                Err(why) => return Reply::error(why),
            }
            if !clean && let Ok(user) = std::env::var(shell::PYTHON_STARTUP) {
                env.push((shell::USER_PYTHON_STARTUP, user));
            }
        }
        // The session's folder takes the place of the user's, which the startup files there read.
        if shell == Some(Shell::Zsh)
            && !clean
            && let Ok(user) = std::env::var("ZDOTDIR")
        {
            env.push((shell::USER_ZDOTDIR, user));
        }
        let cwd = input.text("cwd").map(Path::new);
        let pty = match Pty::spawn(&spawn_argv, rows, cols, cwd, &env) {
            Ok(pty) => pty,
            Err(why) => return Reply::error(why),
        };
        self.program = Some(Program {
            pty,
            vt: Vt::new(rows, cols),
            shell,
            key,
            phase: Phase::Running,
            typed: Typed::Nothing,
            ahead: false,
            input: 0,
            count: None,
            last_exit: Known::Unknown,
            cwd: Known::Unknown,
            title: Known::Unknown,
        });
        let timeout = input.int("timeout_ms").unwrap_or(START_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let mut reply = match shell {
            // A fast shell may have printed its prompt before the very first observation.
            Some(_) => self.act(
                Mode::Watch,
                Guards::default(),
                deadline,
                "ready at its prompt",
                |obs| {
                    (obs.ended.is_some()
                        || !obs.marks.iter().any(|m| matches!(m, Mark::PromptEnd(_))))
                    .then_some(Step::Idle)
                },
            ),
            None => self.act(
                Mode::Quiet(START_QUIET),
                Guards::default(),
                deadline,
                "started; output went quiet",
                |obs| (!obs.quiet).then_some(Step::Idle),
            ),
        };
        // The first prompt gives a status, but no command has ended.
        self.age();
        if shell.is_some() && reply.reason() == Reason::Bound {
            reply.stopped.detail = format!(
                "the shell has marked no prompt after {timeout} ms, and run needs that; its startup files may still run"
            );
        }
        tell_working(self.program.as_ref(), &mut reply);
        reply
    }

    fn look(&mut self) -> Reply {
        if self.program.is_none() {
            return self.reply(Reason::Done, "no program; start one", true);
        }
        self.catch_up(Guards::default());
        self.reply(Reason::Done, "", true)
    }

    fn send(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let mut keys = match keys::unescape(args.text("keys").unwrap_or_default()) {
            Ok(keys) => keys,
            Err(why) => return Reply::refused(why),
        };
        let paste = args.text("paste").unwrap_or_default();
        if keys.is_empty() && paste.is_empty() {
            return Reply::refused("send needs keys, or text to paste");
        }
        if holds_keys(paste) {
            return Reply::refused("the text to paste holds a control character; send it as a key");
        }
        let quiet = Duration::from_millis(args.int("quiet_ms").unwrap_or(SEND_QUIET_MS));
        let timeout = args.int("timeout_ms").unwrap_or(SEND_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let guard_texts = args.texts("guard");
        if let Some(reply) = self.open_prompt(guard_texts.clone()) {
            return reply;
        }
        // Keys go a line at a time, each up to and including its Enter, so a prompt one line opens is seen before
        // the next line could answer it.
        // A program that tells a paste from typing gets it whole; to any other it is typed.
        let sent = match paste.chars().count() + String::from_utf8_lossy(&keys).chars().count() {
            1 => "sent 1 key".to_owned(),
            n => format!("sent {n} keys"),
        };
        // Without marks around it a paste may answer a question: with a guard it goes line by line, as keys do.
        let whole = if paste.is_empty() {
            None
        } else if self.takes_paste() {
            Some(bracketed(paste))
        } else if guard_texts.is_empty() {
            Some(as_typed(paste).into_bytes())
        } else {
            keys.splice(0..0, as_typed(paste).into_bytes());
            None
        };
        let mut lines: Vec<Vec<u8>> = whole
            .into_iter()
            .chain(
                keys.split_inclusive(|&b| b == b'\r' || b == b'\n')
                    .map(<[u8]>::to_vec),
            )
            .collect();
        let all = lines.len();
        let guarded = !guard_texts.is_empty();
        lines.reverse();
        let mut left = all;
        let mut reply = self.act(
            Mode::Quiet(quiet),
            Guards::new(guard_texts),
            deadline,
            &sent,
            |obs| match lines.last() {
                // The prompt a guard names may be slow to come: the next line waits until something asks for it.
                Some(_) if guarded && lines.len() < all && !obs.asks => Some(Step::Idle),
                // Out of time: what is left is not sent.
                Some(_) if Instant::now() >= deadline => Some(Step::Idle),
                Some(_) => {
                    left = lines.len() - 1;
                    lines.pop().map(Step::Keys)
                }
                // Output that has not gone quiet is waited on, to the deadline.
                None => (!obs.quiet).then_some(Step::Idle),
            },
        );
        if ran_out(&reply) {
            reply.stopped.detail = match left {
                0 => format!("{sent}; output has not gone quiet"),
                _ => format!(
                    "ran out of time: sent {} of {all} lines, and not the rest",
                    all - left
                ),
            };
        }
        tell_working(self.program.as_ref(), &mut reply);
        reply
    }

    /// Whether the program asked for what is pasted to be marked as such.
    fn takes_paste(&self) -> bool {
        self.program.as_ref().is_some_and(|p| p.vt.bracketed())
    }

    fn run(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let line = args.text("line").unwrap_or_default();
        if holds_keys(line) {
            return Reply::refused("the line holds a control character, which is a key; use send");
        }
        self.catch_up(Guards::default());
        // A shell's own prompt may hold a guard's text, as the name of a folder.
        if !self.program.as_ref().is_some_and(Program::prompted)
            && let Some(reply) = self.open_prompt(args.texts("guard"))
        {
            return reply;
        }
        if self.program.as_ref().is_some_and(|p| p.ahead) {
            let settled = Instant::now() + REST;
            self.drive(Mode::Quiet(2 * BURST), Guards::default(), settled, |obs| {
                (!obs.quiet).then_some(Step::Idle)
            });
        }
        let Some(p) = &self.program else {
            return Reply::refused("no program; start one");
        };
        let mode = if p.shell.is_some() && p.phase == Phase::Prompt {
            if p.typed_at_prompt() {
                return Reply::refused(
                    "keys are typed at the prompt already; send \\r to run them, or \\x03 to drop them",
                );
            }
            Mode::Command { started: false }
        } else if p.at_marked_prompt() {
            Mode::Wait(Target {
                ready: true,
                repl: true,
                ..Target::default()
            })
        } else {
            return Reply::refused(
                "nothing is at a prompt that run knows, bash's, zsh's, Python's or one that marks its end; use send, and wait with ready",
            );
        };
        // As a paste it is taken as it is: typed, the user's key bindings could rewrite it.
        let mut line = if self.takes_paste() {
            bracketed(line)
        } else if line.contains(['\n', '\t']) {
            return Reply::refused(
                "this program takes no paste, so a line end would run what is before it, and a tab complete a word; use send",
            );
        } else {
            line.as_bytes().to_vec()
        };
        let timeout = args.int("timeout_ms").unwrap_or(RUN_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        if let Mode::Wait(_) = mode
            && self.takes_paste()
        {
            // Python 3.14 takes an Enter that comes with a paste for a part of it: it goes once the paste shows.
            let (mut paste, mut drawn) = (Some(std::mem::take(&mut line)), false);
            let shown = deadline.min(Instant::now() + PASTE_SHOWN);
            self.drive(Mode::Quiet(2 * BURST), Guards::default(), shown, |obs| {
                if let Some(paste) = paste.take() {
                    Some(Step::Keys(paste))
                } else {
                    drawn |= obs.wrote;
                    (!obs.quiet || !drawn).then_some(Step::Idle)
                }
            });
        }
        line.push(b'\r');
        let mut keys = Some(line);
        let mut reply = self.act(mode, Guards::new(args.texts("guard")), deadline, "", |_| {
            Some(keys.take().map_or(Step::Idle, Step::Keys))
        });
        if ran_out(&reply) {
            reply.stopped.detail = match keys {
                Some(_) => "ran out of time; nothing was typed".to_owned(),
                None => format!("the command still runs after {timeout} ms"),
            };
        }
        reply
    }

    fn wait(&mut self, args: &Args) -> Reply {
        let timeout = args.int("timeout_ms").unwrap_or(WAIT_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        // A row of the screen has no blanks at its end, though the text may have been copied with one.
        let text = args.text("text").map(str::trim_end);
        let target = Target {
            text,
            gone: args.text("gone").map(str::trim_end),
            quiet: args.int("quiet_ms").map(Duration::from_millis),
            ready: args.flag("ready"),
            repl: false,
        };
        if target.text == Some("") || target.gone == Some("") {
            return Reply::refused("blanks are on every screen; wait for text");
        }
        // What came before the wait ends it, however short its time.
        self.catch_up(Guards::default());
        if let Some(met) = self.program.as_ref().and_then(|p| target.met(&p.vt)) {
            return self.reply(Reason::Done, met, false);
        }
        let mut reply = self.act(
            Mode::Wait(target),
            Guards::new(args.texts("guard")),
            deadline,
            "quiet",
            |obs| (!obs.quiet).then_some(Step::Idle),
        );
        if ran_out(&reply)
            && let Some(text) = text.filter(|text| self.shown.contains(text))
        {
            reply.stopped.detail = format!(
                "ran out of time: {text:?} did not come again after an earlier reply showed it"
            );
        } else if ran_out(&reply)
            && target.ready
            && let Some(Waits::Unknown) = self.program.as_ref().map(Program::waiting)
        {
            reply.stopped.detail.push_str(UNSEEN);
        }
        reply
    }
}

fn guard_field() -> Field {
    Field::texts(
        "guard",
        "Texts of prompts not to answer: the action stops when the line the cursor is on contains one (ASCII case ignored), and leaves it open. A question on another line, as a dialog has, is not seen: look before answering one.",
        GUARDS_MAX,
        (1, GUARD_MAX),
    )
}

fn timeout_field(about: &'static str) -> Field {
    Field::int("timeout_ms", about, 1, ACTION_MAX_MS)
}

impl Harness for Tty {
    const NAME: &'static str = "tty-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str =
        "Any program in a pseudo-terminal: a shell, a REPL, an installer, a full-screen program.";
    const STOPS: &'static str = "End the terminal: its program, and every process still running in it, background jobs \
included. The next command begins with no program.";

    fn commands() -> Vec<Spec> {
        vec![
            Spec::new(
                "start",
                "Start a program in a new terminal and wait until it is ready: an integrated bash or zsh at its prompt, anything else once its output goes quiet. bash and zsh are integrated unless plain, so run can report each command's exit status.",
            )
            .field(
                Field::argv("argv", "The program and its arguments.", ARGV_MAX, (1, ARG_MAX))
                    .required(),
            )
            .field(Field::int("rows", "Rows of the terminal (default 30).", u64::from(ROWS_MIN), u64::from(ROWS_MAX)))
            .field(Field::int("cols", "Columns of the terminal (default 100).", u64::from(COLS_MIN), u64::from(COLS_MAX)))
            .field(Field::line("cwd", "The directory to start in.", 1, ARG_MAX))
            .field(Field::flag("plain", "Integrate nothing: not bash, zsh, nor Python's prompt."))
            .field(Field::flag("clean", "Start integrated non-login bash or zsh without the user's startup file or saved history. Accepts only -i and bash --noprofile. Incompatible with plain."))
            .field(timeout_field("Longest to wait for the program to be ready, in ms (default 10000)."))
            .operand("argv"),
            Spec::new("look", "Show the whole screen and what is known of the program; waits for nothing. Rows that scrolled off before any reply showed them come first, and a line says where the screen, from whose first row facts.cursor counts, begins. The other commands show only what the program wrote since the last reply, rows that scrolled off included, or all of a full-screen program's screen."),
            Spec::new(
                "send",
                "Type keys, a line at a time: after each Enter, wait until output is quiet, and stop at a guarded prompt before typing more. With a guard, each line but the first waits until the program is seen to ask for it. Quiet is not finished: facts.waiting says whether the program waits for more, and wait with ready waits until it does. Escapes: \\e Escape, \\r Enter, \\n, \\t, \\\\ and \\xHH (\\x03 is Ctrl-C).",
            )
            .field(Field::text("paste", "Text to paste before the keys, as it is, without escapes: code of several lines, which typed line by line an editor or a REPL would indent again. Follow it with the keys \\r to enter it.", 1, KEYS_MAX))
            .field(Field::text("keys", "The keys, in escape syntax.", 1, KEYS_MAX))
            .field(guard_field())
            .field(Field::int("quiet_ms", "How long output must be quiet after each line (default 200).", 10, QUIET_MAX_MS))
            .field(timeout_field("Longest the keys may take to send and the output to go quiet, in ms (default 10000)."))
            .operand("keys"),
            Spec::new(
                "run",
                "Give bash, zsh or Python at its prompt, or another program that marks its prompt's end (OSC 133;B), a line and wait until it ends. Refused anywhere else, as at a question or in psql or gdb: use send there, and wait with ready. In an integrated bash or zsh the reply's detail and facts.last_exit hold its exit status. Stops when the command asks for something, at a guarded prompt, or at timeout_ms with the command still running; wait with ready then waits for its end. A program under sudo is not seen to ask, but for a password: give it a short timeout_ms and read the screen. One that takes keys, as ssh does, may be working.",
            )
            .field(Field::text("line", "The command line, or several lines, such as a loop or a here-document. In Python, end several lines with an empty one, or they wait for more at `...`.", 1, KEYS_MAX).required())
            .field(guard_field())
            .field(timeout_field("Longest the command may run before the action stops, in ms; it keeps running (default 30000)."))
            .operand("line"),
            Spec::new(
                "wait",
                "Wait for whichever comes first: text the program writes, text gone off the screen, output quiet for quiet_ms, or ready. With none, stop once the screen is not the one last shown, or at once at a shell's prompt: wait for a background job by its text. Stops too at a guarded prompt, when the program or the command ends, and when it asks for a line.",
            )
            .field(Field::line("text", "Text to wait for, in its exact case, in rows the program wrote or changed since the last reply.", 1, TEXT_MAX))
            .field(Field::line("gone", "Text to wait to leave the screen.", 1, TEXT_MAX))
            .field(Field::int("quiet_ms", "How long output must be quiet.", 10, QUIET_MAX_MS))
            .field(Field::flag("ready", "Until the command or statement that runs is over, or asks for something: an integrated shell is at its prompt, and the detail gives the exit status, or any other program waits for input."))
            .field(guard_field())
            .field(timeout_field("Longest to wait, in ms (default 10000).")),
        ]
    }

    // Each daemon starts its own shell on its own pseudo-terminal: two sessions never touch each other.
    fn sessions(_: &Args) -> Result<Sessions, String> {
        Ok(Sessions::Independent)
    }

    fn open(dir: &Path, _: &Args) -> Result<Tty, String> {
        Ok(Tty {
            dir: dir.to_path_buf(),
            started: Instant::now(),
            program: None,
            reader: None,
            buf: vec![0; READ_CHUNK],
            shown: String::new(),
            asked: String::new(),
            trace: Trace::new(),
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        self.take_back();
        // What a refusal took in and did not tell is still to be told.
        if self.trace.events().is_empty() {
            self.trace = Trace::new();
        }
        let blank = args.texts("guard").iter().any(|g| g.trim().is_empty());
        let reply = match command {
            _ if blank => Reply::refused("a guard needs text: blanks are at every prompt"),
            "start" => self.start(args),
            "look" => self.look(),
            "send" => self.send(args),
            "run" => self.run(args),
            "wait" => self.wait(args),
            other => Reply::refused(format!("no command {other:?}")),
        };
        // The thread is given the program once it runs. When none can be started, the output waits for the next request.
        let (give, given) = mpsc::channel::<Program>();
        if self.program.is_some()
            && let Ok((stopped, stop)) = std::io::pipe()
            && let Ok(thread) = std::thread::Builder::new()
                .spawn(move || Some(given.recv().ok()?.read_until(&stopped)))
        {
            if let Some(program) = self.program.take() {
                let _ = give.send(program);
            }
            self.reader = Some(Reader { stop, thread });
        }
        reply
    }

    fn stop(&mut self) -> Reply {
        self.take_back();
        match self.program.take() {
            Some(mut p) => {
                p.pty.end();
                let status = p.pty.status();
                let detail = match status {
                    Some(s) => format!("stopped; the program's status was {s}"),
                    None => "stopped".to_owned(),
                };
                Reply::new(Reason::Done, detail)
            }
            None => Reply::new(Reason::Done, "stopped; no program was running"),
        }
    }
}
