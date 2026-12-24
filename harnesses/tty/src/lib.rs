//! tty-harness: any program in a pseudo-terminal, behind the harness contract (`harness-kit`'s `HARNESS.md`).
//!
//! `start` runs a program; `look` shows its screen; `send` types keys; `run` types one command line into an integrated
//! bash or zsh and waits for its exit status; `wait` waits for text, quiet or a change; `stop` ends the program's
//! process group and the session. Guards stop an action at a prompt whose text contains one; the prompt is left open.

#![deny(unsafe_code)]

pub mod grid;
pub mod guard;
pub mod keys;
pub mod pty;
pub mod shell;
pub mod vt;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_kit::{
    ACTION_MAX_MS, Args, Bounds, Env, Field, Harness, Known, Outcome, Reason, Reply, Sessions,
    Spec, Trace, Verdict, bounded,
};
use serde::Serialize;

use crate::grid::{COLS_MAX, COLS_MIN, Pos, ROWS_MAX, ROWS_MIN};
use crate::guard::Guards;
use crate::pty::{Got, Pty};
use crate::shell::{Mark, Shell};
use crate::vt::Vt;

/// Most arguments a program may be started with, and the longest one.
const ARGV_MAX: usize = 64;
const ARG_MAX: usize = 4096;
/// Longest `send` keys and `run` line, in bytes as written.
const KEYS_MAX: usize = 4096;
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
/// After output arrives, how much longer the same observation gathers more.
const BURST: Duration = Duration::from_millis(15);
/// The default screen.
const ROWS_DEFAULT: u64 = 30;
const COLS_DEFAULT: u64 = 100;
/// How the detail begins when a program did not read all the keys.
const CUT: &str = "the program took";
/// Bytes read from the terminal at a time.
const READ_CHUNK: usize = 16 * 1024;

/// The program in the terminal, and what the harness knows of it.
struct Program {
    pty: Pty,
    argv: Vec<String>,
    vt: Vt,
    shell: Option<Shell>,
    /// Whether an integrated shell waits at its prompt for a command line, and what was typed there since.
    at_prompt: bool,
    typed: Typed,
    /// Whether the last keys went to a running command and ended no line. Those it did not read are at the next prompt,
    /// where the cursor is then past `input`, the column the prompt ended at.
    ahead: bool,
    input: u16,
    last_exit: Known<i32>,
    cwd: Known<String>,
    title: Known<String>,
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
    buf: Vec<u8>,
    /// The screen the last reply showed the caller.
    shown: String,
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
        /// `None` until the command ends, then the exit status its mark gave, if any.
        #[expect(
            clippy::option_option,
            reason = "whether the command has ended, and then whether its status is known"
        )]
        ended: Option<Option<i32>>,
    },
    /// Stop as a `wait` was asked to.
    Wait(Target<'a>),
    /// Watch output; the plan decides.
    Watch,
}

/// What ends a `wait`, whichever is first; with none, a screen that is not the one last shown to the caller.
#[derive(Clone, Copy, Debug)]
struct Target<'a> {
    text: Option<&'a str>,
    gone: Option<&'a str>,
    quiet: Option<Duration>,
}

impl Target<'_> {
    /// Whether nothing is named, so any change ends it.
    fn any(&self) -> bool {
        self.text.is_none() && self.gone.is_none() && self.quiet.is_none()
    }

    /// Which text `screen` has, or does not, as was waited for.
    fn met(&self, screen: &str) -> Option<String> {
        if let Some(text) = self.text.filter(|t| screen.contains(t)) {
            return Some(format!("{text:?} is on the screen"));
        }
        let gone = self.gone.filter(|g| !screen.contains(g))?;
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
    /// The program has ended, with this status.
    ended: Option<i32>,
    marks: Vec<Mark>,
    /// The line the cursor is on, where a program waits for an answer.
    prompt: String,
    /// It holds a guard's text, and output rests there.
    guarded: bool,
    screen: String,
    /// An integrated shell is at its prompt, with nothing on the screen its caller has not seen.
    resting: bool,
}

/// The program as the bounded loop drives it.
struct Session<'a> {
    p: &'a mut Program,
    buf: &'a mut Vec<u8>,
    mode: Mode<'a>,
    guards: Guards<'a>,
    shown: &'a str,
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
        let screen = self.p.vt.grid().text();
        target.met(&screen).is_some() || target.any() && screen != self.shown
    }

    /// The line the cursor is on, with the rows it wrapped from.
    fn prompt(&self) -> String {
        let vt = &self.p.vt;
        let y = vt.cursor().y;
        let first = (0..y).rev().take_while(|y| vt.wrapped(*y)).last();
        let mut line = String::new();
        let mut row = String::new();
        for y in first.unwrap_or(y)..=y {
            vt.grid().row_text(y, &mut row);
            line.push_str(&row);
        }
        line.trim_end().to_owned()
    }

    /// Whether the line the cursor is on holds a guard's text.
    fn named(&self) -> bool {
        self.guards.find(&self.prompt()).is_some()
    }

    /// Whether output rests at a line that holds a guard's text, for a burst: one that is only passing by is no prompt.
    fn guarded(
        &mut self,
        obs: &mut Obs,
        trace: &mut Trace,
        until: Instant,
    ) -> Result<bool, String> {
        let until = until.max(Instant::now() + 4 * BURST);
        while self.named() {
            if Instant::now() >= until {
                return Ok(true);
            }
            match self.p.pty.read(self.buf, Instant::now() + BURST)? {
                Got::Bytes(n) => {
                    obs.quiet = false;
                    if let Some(bytes) = self.buf.get(..n) {
                        self.p.vt.feed(bytes);
                    }
                    self.absorb(obs, trace)?;
                }
                Got::Nothing => return Ok(true),
                Got::Closed | Got::Exited => return Ok(false),
            }
        }
        Ok(false)
    }

    fn at(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Takes what the terminal emulator gathered: answers to the program's queries, marks, and scrolled rows.
    fn absorb(&mut self, obs: &mut Obs, trace: &mut Trace) -> Result<(), String> {
        let answers = self.p.vt.take_answers();
        if !answers.is_empty() {
            // A program that takes no answer does not wait for one.
            self.p.pty.write(&answers, Instant::now())?;
        }
        let at = self.at();
        let oscs: Vec<(String, Pos)> = self.p.vt.take_oscs().collect();
        for (mark, pos) in oscs
            .iter()
            .filter_map(|(o, pos)| Some((shell::mark(o)?, pos)))
        {
            match &mark {
                Mark::PromptStart => {}
                Mark::PromptEnd => {
                    self.p.at_prompt = true;
                    self.p.typed = Typed::Nothing;
                    self.p.input = pos.x;
                }
                Mark::CommandStart => {
                    self.p.at_prompt = false;
                    trace.push("command", "started");
                }
                Mark::CommandEnd(code) => {
                    if let Some(code) = code {
                        self.p.last_exit = Known::Seen { value: *code, at };
                    }
                    let text = code.map_or_else(|| "ended".to_owned(), |c| format!("exit {c}"));
                    trace.push("exit", &text);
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
        let (rows, dropped) = self.p.vt.take_scrolled();
        trace.dropped(dropped);
        for row in rows {
            trace.push("output", &row);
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
        loop {
            match self.p.pty.read(self.buf, wait_until)? {
                Got::Bytes(n) => {
                    if let Some(bytes) = self.buf.get(..n) {
                        self.p.vt.feed(bytes);
                    }
                    self.absorb(obs, trace)?;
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
                Got::Nothing => {
                    obs.quiet = quiet.is_some() && Instant::now() < until;
                    return Ok(());
                }
                Got::Closed | Got::Exited => return Ok(()),
            }
        }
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
            let stop = Instant::now() + BURST;
            while Instant::now() < stop
                && let Got::Bytes(n) = self.p.pty.read(self.buf, Instant::now())?
            {
                if let Some(bytes) = self.buf.get(..n) {
                    self.p.vt.feed(bytes);
                }
            }
            self.absorb(&mut obs, trace)?;
        }
        obs.guarded = self.guarded(&mut obs, trace, until)?;
        obs.ended = self.p.pty.status();
        obs.prompt = self.prompt();
        obs.screen = self.p.vt.grid().text();
        obs.resting = self.p.at_prompt && obs.screen == self.shown;
        Ok(obs)
    }

    fn act(&mut self, step: Step, trace: &mut Trace) -> Result<(), String> {
        match step {
            Step::Keys(keys) => {
                let line = keys.ends_with(b"\r") || keys.ends_with(b"\n");
                let running = !self.p.at_prompt || self.p.typed == Typed::Line;
                self.p.ahead = running && !line;
                self.p.typed = if line || self.p.typed == Typed::Line {
                    Typed::Line
                } else {
                    Typed::Keys
                };
                if let Mode::Command { .. } = self.mode {
                    self.p.at_prompt = false;
                }
                let sent = self.p.pty.write(&keys, self.deadline)?;
                trace.push("sent", &keys::escape(&keys[..sent]));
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
        if let Some(met) = target.and_then(|t| t.met(&after.screen)) {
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
                (Mode::Command { ended }, Mark::CommandEnd(code)) => *ended = Some(*code),
                (Mode::Command { ended: Some(code) }, Mark::PromptEnd) => {
                    let detail = code.map_or_else(|| "ended".to_owned(), |c| format!("exit {c}"));
                    return Verdict::Stop(Reason::Done, detail);
                }
                _ => {}
            }
        }
        if after.guarded
            && let Some(guard) = self.guards.find(&after.prompt)
        {
            trace.push("prompt", &after.prompt);
            return Verdict::Stop(
                Reason::Guard,
                format!("stopped at a prompt that contains {guard:?}; it is left open"),
            );
        }
        if target.is_some_and(|t| t.any()) && after.screen != self.shown {
            return Verdict::Stop(Reason::Changed, "the screen changed".to_owned());
        }
        Verdict::Same
    }
}

#[derive(Serialize)]
struct Size {
    rows: u16,
    cols: u16,
}

#[derive(Serialize)]
struct Cursor {
    row: u16,
    col: u16,
}

#[derive(Serialize)]
struct Facts<'a> {
    running: bool,
    program: &'a [String],
    pid: Option<u32>,
    /// The program's exit status once it has ended.
    exit_status: Option<i32>,
    /// Whether the terminal is the program's controlling terminal.
    ctty: bool,
    size: Size,
    cursor: Cursor,
    /// The integrated shell, if the program is one.
    shell: Option<Shell>,
    at_prompt: bool,
    /// The last command's exit status, from the shell's marks.
    last_exit: &'a Known<i32>,
    cwd: &'a Known<String>,
    title: &'a Known<String>,
}

#[derive(Serialize)]
struct NoProgram {
    running: bool,
    program: [&'static str; 0],
}

impl Tty {
    fn reply(&mut self, reason: Reason, detail: impl Into<String>) -> Reply {
        let trace = std::mem::take(&mut self.trace);
        let Some(p) = self.program.as_mut() else {
            let none = NoProgram {
                running: false,
                program: [],
            };
            return Reply::new(reason, detail).facts(&none).trace(trace);
        };
        let status = p.pty.status();
        let grid = p.vt.grid();
        let facts = Facts {
            running: status.is_none(),
            program: &p.argv,
            pid: status.is_none().then(|| p.pty.pid()),
            exit_status: status,
            ctty: p.pty.ctty,
            size: Size {
                rows: grid.rows(),
                cols: grid.cols(),
            },
            cursor: Cursor {
                row: p.vt.cursor().y,
                col: p.vt.cursor().x,
            },
            shell: p.shell,
            at_prompt: p.at_prompt && status.is_none(),
            last_exit: &p.last_exit,
            cwd: &p.cwd,
            title: &p.title,
        };
        Reply::new(reason, detail)
            .view(grid.text())
            .facts(&facts)
            .trace(trace)
    }

    /// Ages what earlier actions saw, so each fact's source says whether this action saw it.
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
        ended.then(|| self.reply(Reason::Refused, "the program has ended; start another"))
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
        self.reply(outcome.reason, detail)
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
            None => (None, argv.clone(), Vec::new()),
        };
        if let Some(shell) = shell
            && let Err(why) = shell::write_file(&self.dir, shell, clean)
        {
            return Reply::error(why);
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
            argv,
            vt: Vt::new(rows, cols),
            shell,
            at_prompt: false,
            typed: Typed::Nothing,
            ahead: false,
            input: 0,
            last_exit: Known::Unknown,
            cwd: Known::Unknown,
            title: Known::Unknown,
        });
        let timeout = input.int("timeout_ms").unwrap_or(START_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        match shell {
            // A fast shell may have printed its prompt before the very first observation.
            Some(_) => self.act(
                Mode::Watch,
                Guards::default(),
                deadline,
                "ready at its prompt",
                |obs| {
                    (obs.ended.is_some() || !obs.marks.contains(&Mark::PromptEnd))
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
        }
    }

    fn look(&mut self) -> Reply {
        if self.program.is_none() {
            return self.reply(Reason::Done, "no program; start one");
        }
        self.act(Mode::Watch, Guards::default(), Instant::now(), "", |_| None)
    }

    fn send(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let keys = match keys::unescape(args.text("keys").unwrap_or_default()) {
            Ok(keys) if !keys.is_empty() => keys,
            Ok(_) => return Reply::refused("send needs at least one key"),
            Err(why) => return Reply::refused(why),
        };
        let quiet = Duration::from_millis(args.int("quiet_ms").unwrap_or(SEND_QUIET_MS));
        let timeout = args.int("timeout_ms").unwrap_or(SEND_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let guard_texts = args.texts("guard");
        // A prompt a guard names that is already open is not typed into.
        let open = self.catch_up(Guards::new(guard_texts.clone()));
        if let Some(obs) = open.filter(|obs| obs.guarded)
            && let Some(guard) = Guards::new(guard_texts.clone()).find(&obs.prompt)
        {
            self.trace.push("prompt", &obs.prompt);
            return self.reply(
                Reason::Guard,
                format!("a prompt that contains {guard:?} is open; nothing was sent"),
            );
        }
        // Keys go a line at a time, each up to and including its Enter, so a prompt one line opens is seen before
        // the next line could answer it.
        let mut lines: Vec<Vec<u8>> = keys
            .split_inclusive(|&b| b == b'\r' || b == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        lines.reverse();
        let sent = match String::from_utf8_lossy(&keys).chars().count() {
            1 => "sent 1 key".to_owned(),
            n => format!("sent {n} keys"),
        };
        self.act(
            Mode::Quiet(quiet),
            Guards::new(guard_texts),
            deadline,
            &sent,
            move |obs| match lines.pop() {
                Some(line) => Some(Step::Keys(line)),
                // Output that has not gone quiet is waited on, to the deadline.
                None => (!obs.quiet).then_some(Step::Idle),
            },
        )
    }

    fn run(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let line = args.text("line").unwrap_or_default();
        if line.contains('\t') {
            return Reply::refused("a tab at a prompt completes a word; use send");
        }
        self.catch_up(Guards::default());
        let ready = self.program.as_ref().map(|p| {
            // Output of a background job moves the cursor too, as does a prompt that is drawn again.
            let typed = p.typed != Typed::Nothing || p.ahead && p.vt.cursor().x != p.input;
            (p.shell.is_some(), p.at_prompt, typed)
        });
        match ready {
            Some((false, ..)) => {
                return Reply::refused("run needs an integrated bash or zsh; use send");
            }
            Some((true, false, _)) => {
                return Reply::refused("the shell is not at its prompt; wait, or send keys");
            }
            Some((true, true, true)) => {
                return Reply::refused(
                    "keys are typed at the prompt already; send \\r to run them, or \\x03 to drop them",
                );
            }
            _ => {}
        }
        let mut line = line.as_bytes().to_vec();
        line.push(b'\r');
        let timeout = args.int("timeout_ms").unwrap_or(RUN_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let mut keys = Some(line);
        let mut reply = self.act(
            Mode::Command { ended: None },
            Guards::new(args.texts("guard")),
            deadline,
            "",
            move |_| Some(keys.take().map_or(Step::Idle, Step::Keys)),
        );
        if reply.reason() == Reason::Bound && !reply.stopped.detail.starts_with(CUT) {
            reply.stopped.detail = format!("the command still runs after {timeout} ms");
        }
        reply
    }

    fn wait(&mut self, args: &Args) -> Reply {
        let timeout = args.int("timeout_ms").unwrap_or(WAIT_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let target = Target {
            text: args.text("text"),
            gone: args.text("gone"),
            quiet: args.int("quiet_ms").map(Duration::from_millis),
        };
        let any = target.any();
        self.act(
            Mode::Wait(target),
            Guards::new(args.texts("guard")),
            deadline,
            if any {
                "the shell is at its prompt"
            } else {
                "quiet"
            },
            move |obs| (!(obs.quiet || any && obs.resting)).then_some(Step::Idle),
        )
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
                Field::texts("argv", "The program and its arguments.", ARGV_MAX, (1, ARG_MAX))
                    .required(),
            )
            .field(Field::int("rows", "Rows of the terminal (default 30).", u64::from(ROWS_MIN), u64::from(ROWS_MAX)))
            .field(Field::int("cols", "Columns of the terminal (default 100).", u64::from(COLS_MIN), u64::from(COLS_MAX)))
            .field(Field::line("cwd", "The directory to start in.", 1, ARG_MAX))
            .field(Field::flag("plain", "Do not integrate a bash or zsh."))
            .field(Field::flag("clean", "Start integrated non-login bash or zsh without the user's startup file or saved history. Accepts only -i and bash --noprofile. Incompatible with plain."))
            .field(timeout_field("Longest to wait for the program to be ready, in ms (default 10000)."))
            .operand("argv"),
            Spec::new("look", "Show the screen and what is known of the program, taking what it wrote since the last action; waits for nothing."),
            Spec::new(
                "send",
                "Type keys, a line at a time: after each Enter, wait until output is quiet, and stop at a guarded prompt before typing more. Escapes: \\e Escape, \\r Enter, \\n, \\t, \\\\ and \\xHH (\\x03 is Ctrl-C).",
            )
            .field(Field::text("keys", "The keys, in escape syntax.", 1, KEYS_MAX).required())
            .field(guard_field())
            .field(Field::int("quiet_ms", "How long output must be quiet after each line (default 200).", 10, QUIET_MAX_MS))
            .field(timeout_field("Longest the keys may take to send and the output to go quiet, in ms (default 10000)."))
            .operand("keys"),
            Spec::new(
                "run",
                "Type one command line into an integrated bash or zsh at its prompt and wait until it ends; the reply's detail and facts.last_exit hold its exit status. Stops at a guarded prompt, or at timeout_ms with the command still running.",
            )
            .field(Field::line("line", "The command line.", 1, KEYS_MAX).required())
            .field(guard_field())
            .field(timeout_field("Longest the command may run before the action stops, in ms; it keeps running (default 30000)."))
            .operand("line"),
            Spec::new(
                "wait",
                "Wait until text is on the screen, or gone is not, or output is quiet for quiet_ms, whichever is first. With none of them, wait until the screen is not the one last shown: at once if it is not already, or if an integrated shell is at its prompt, so wait for a background job by its text. Stops at a guarded prompt or when the program ends.",
            )
            .field(Field::line("text", "Text to wait for.", 1, TEXT_MAX))
            .field(Field::line("gone", "Text to wait to leave the screen.", 1, TEXT_MAX))
            .field(Field::int("quiet_ms", "How long output must be quiet.", 10, QUIET_MAX_MS))
            .field(guard_field())
            .field(timeout_field("Longest to wait, in ms (default 10000).")),
        ]
    }

    // Each daemon starts its own shell on its own pseudo-terminal: two sessions never touch each other.
    fn sessions(_: &Args) -> Sessions {
        Sessions::Independent
    }

    fn open(dir: &Path, _: &Args) -> Result<Tty, String> {
        Ok(Tty {
            dir: dir.to_path_buf(),
            started: Instant::now(),
            program: None,
            buf: vec![0; READ_CHUNK],
            shown: String::new(),
            trace: Trace::new(),
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        self.age();
        // What a refusal took in and did not tell is still to be told.
        if self.trace.events().is_empty() {
            self.trace = Trace::new();
        }
        let reply = match command {
            "start" => self.start(args),
            "look" => self.look(),
            "send" => self.send(args),
            "run" => self.run(args),
            "wait" => self.wait(args),
            other => Reply::refused(format!("no command {other:?}")),
        };
        // A reply with facts shows the screen; a refusal without them does not.
        if !reply.facts.is_empty() {
            self.shown.clone_from(&reply.view);
        }
        reply
    }

    fn stop(&mut self) -> Reply {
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
