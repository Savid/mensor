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
    ACTION_MAX_MS, Args, Bounds, Env, Field, Harness, Known, Reason, Reply, Sessions, Spec, Trace,
    Verdict, bounded,
};
use serde::Serialize;

use crate::grid::{COLS_MAX, COLS_MIN, ROWS_MAX, ROWS_MIN};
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
/// Bytes read from the terminal at a time.
const READ_CHUNK: usize = 16 * 1024;

/// The program in the terminal, and what the harness knows of it.
struct Program {
    pty: Pty,
    argv: Vec<String>,
    vt: Vt,
    shell: Option<Shell>,
    /// Whether an integrated shell waits at its prompt for a command line.
    at_prompt: bool,
    last_exit: Known<i32>,
    cwd: Known<String>,
    title: Known<String>,
}

/// The harness: its session directory, and the program it runs, if any.
pub struct Tty {
    dir: PathBuf,
    started: Instant,
    program: Option<Program>,
    buf: Vec<u8>,
}

/// How an action waits, and what stops it besides its plan, a guard, its bounds and the program's end.
#[derive(Clone, Copy, Debug)]
enum Mode {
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
    /// Stop at any output.
    Change,
    /// Watch output; the plan decides.
    Watch,
}

/// One step of an action.
enum Step {
    Keys(Vec<u8>),
    Idle,
}

/// What one observation saw.
#[derive(Debug, Default)]
struct Obs {
    /// Output arrived.
    output: bool,
    /// The observation waited a whole quiet period and nothing came.
    quiet: bool,
    /// The program has ended, with this status.
    ended: Option<i32>,
    marks: Vec<Mark>,
    /// The row the cursor is on, where a program waits for an answer.
    cursor_row: String,
    screen: String,
}

/// The program as the bounded loop drives it.
struct Session<'a> {
    p: &'a mut Program,
    buf: &'a mut Vec<u8>,
    mode: Mode,
    guards: Guards<'a>,
    started: Instant,
}

impl Session<'_> {
    fn at(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Takes what the terminal emulator gathered: answers to the program's queries, marks, and scrolled rows.
    fn absorb(&mut self, obs: &mut Obs, trace: &mut Trace) -> Result<(), String> {
        let answers = self.p.vt.take_answers();
        if !answers.is_empty() {
            self.p.pty.write(&answers)?;
        }
        let at = self.at();
        let oscs: Vec<String> = self.p.vt.take_oscs().collect();
        for mark in oscs.iter().filter_map(|o| shell::mark(o)) {
            match &mark {
                Mark::PromptStart => {}
                Mark::PromptEnd => self.p.at_prompt = true,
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

    /// Reads output until `until`, or, after some arrives, until a burst or a quiet period is over.
    fn gather(&mut self, obs: &mut Obs, trace: &mut Trace, until: Instant) -> Result<(), String> {
        let quiet = match self.mode {
            Mode::Quiet(q) => Some(q),
            _ => None,
        };
        let mut wait_until = match quiet {
            Some(q) => (Instant::now() + q).min(until),
            None => until,
        };
        loop {
            match self.p.pty.read(self.buf, wait_until)? {
                Got::Bytes(n) => {
                    obs.output = true;
                    if let Some(bytes) = self.buf.get(..n) {
                        self.p.vt.feed(bytes);
                    }
                    self.absorb(obs, trace)?;
                    if Instant::now() >= until {
                        return Ok(());
                    }
                    wait_until = (Instant::now() + quiet.unwrap_or(BURST)).min(until);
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
        if until > Instant::now() {
            self.gather(&mut obs, trace, until)?;
        } else {
            // What is there now, without waiting, for at most a burst: a program that never stops writing would
            // otherwise keep this from ever returning.
            let stop = Instant::now() + BURST;
            while Instant::now() < stop
                && let Got::Bytes(n) = self.p.pty.read(self.buf, Instant::now())?
            {
                obs.output = true;
                if let Some(bytes) = self.buf.get(..n) {
                    self.p.vt.feed(bytes);
                }
            }
            self.absorb(&mut obs, trace)?;
        }
        obs.ended = self.p.pty.status();
        let mut row = String::new();
        self.p.vt.grid().row_text(self.p.vt.cursor().y, &mut row);
        row.trim_end().clone_into(&mut obs.cursor_row);
        obs.screen = self.p.vt.grid().text();
        Ok(obs)
    }

    fn act(&mut self, step: Step, trace: &mut Trace) -> Result<(), String> {
        match step {
            Step::Keys(keys) => {
                trace.push("sent", &keys::escape(&keys));
                if let Mode::Command { .. } = self.mode {
                    self.p.at_prompt = false;
                }
                self.p.pty.write(&keys)
            }
            Step::Idle => Ok(()),
        }
    }

    fn judge(&mut self, _: &Obs, after: &Obs, trace: &mut Trace) -> Verdict {
        if let Some(status) = after.ended {
            trace.push("ended", &format!("status {status}"));
            return Verdict::Stop(
                Reason::Ended,
                format!("the program ended with status {status}"),
            );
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
        if let Some(guard) = self.guards.find(&after.cursor_row) {
            trace.push("prompt", &after.cursor_row);
            return Verdict::Stop(
                Reason::Guard,
                format!("stopped at a prompt that contains {guard:?}; it is left open"),
            );
        }
        if matches!(self.mode, Mode::Change) && after.output {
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
    fn reply(&mut self, reason: Reason, detail: impl Into<String>, trace: Trace) -> Reply {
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
        ended.then(|| {
            let trace = Trace::new();
            self.reply(
                Reason::Refused,
                "the program has ended; start another",
                trace,
            )
        })
    }

    /// Runs one action through the kit's bounded loop and answers with where it ended. `done` is the detail of an
    /// action that reached its target without saying more.
    fn act(
        &mut self,
        mode: Mode,
        guards: Guards<'_>,
        deadline: Instant,
        steps: u32,
        done: &str,
        plan: impl FnMut(&Obs) -> Option<Step>,
    ) -> Reply {
        let mut trace = Trace::new();
        let Some(program) = self.program.as_mut() else {
            return Reply::refused("no program; start one");
        };
        let mut session = Session {
            p: program,
            buf: &mut self.buf,
            mode,
            guards,
            started: self.started,
        };
        let bounds = Bounds {
            steps,
            deadline: deadline.min(Instant::now() + Duration::from_millis(ACTION_MAX_MS)),
        };
        let outcome = bounded::run(&mut session, &mut trace, bounds, plan);
        let detail = match (outcome.reason, outcome.detail.is_empty()) {
            (Reason::Done, true) => done.to_owned(),
            _ => outcome.detail,
        };
        self.reply(outcome.reason, detail, trace)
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
        let (shell, spawn_argv, env) = match integrated {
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
                u32::MAX,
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
                u32::MAX,
                "started; output went quiet",
                |obs| (!obs.quiet).then_some(Step::Idle),
            ),
        }
    }

    fn look(&mut self) -> Reply {
        if self.program.is_none() {
            return self.reply(Reason::Done, "no program; start one", Trace::new());
        }
        // Takes what the program wrote since the last action, without waiting.
        self.act(
            Mode::Watch,
            Guards::default(),
            Instant::now(),
            0,
            "",
            |_| None,
        )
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
        let before = self.look();
        let row = before
            .facts
            .get("cursor")
            .and_then(|c| c.get("row"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if let Some(p) = self.program.as_ref() {
            let mut text = String::new();
            p.vt.grid()
                .row_text(u16::try_from(row).unwrap_or(0), &mut text);
            if let Some(guard) = Guards::new(guard_texts.clone()).find(&text) {
                let mut trace = Trace::new();
                trace.push("prompt", text.trim_end());
                return self.reply(
                    Reason::Guard,
                    format!("a prompt that contains {guard:?} is open; nothing was sent"),
                    trace,
                );
            }
        }
        // Keys go a line at a time, each up to and including its Enter, so a prompt one line opens is seen before
        // the next line could answer it.
        let mut lines: Vec<Vec<u8>> = keys
            .split_inclusive(|&b| b == b'\r' || b == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        let total = lines.len();
        lines.reverse();
        let sent = match String::from_utf8_lossy(&keys).chars().count() {
            1 => "sent 1 key".to_owned(),
            n => format!("sent {n} keys"),
        };
        self.act(
            Mode::Quiet(quiet),
            Guards::new(guard_texts),
            deadline,
            u32::try_from(total).unwrap_or(u32::MAX),
            &sent,
            move |_| lines.pop().map(Step::Keys),
        )
    }

    fn run(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let _ = self.look();
        let ready = self
            .program
            .as_ref()
            .map(|p| (p.shell.is_some(), p.at_prompt));
        match ready {
            Some((false, _)) => {
                return Reply::refused("run needs an integrated bash or zsh; use send");
            }
            Some((true, false)) => {
                return Reply::refused("the shell is not at its prompt; wait, or send keys");
            }
            _ => {}
        }
        let mut line = args.text("line").unwrap_or_default().as_bytes().to_vec();
        line.push(b'\r');
        let timeout = args.int("timeout_ms").unwrap_or(RUN_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let mut keys = Some(line);
        let mut reply = self.act(
            Mode::Command { ended: None },
            Guards::new(args.texts("guard")),
            deadline,
            u32::MAX,
            "",
            move |_| Some(keys.take().map_or(Step::Idle, Step::Keys)),
        );
        if reply.reason() == Reason::Bound {
            reply.stopped.detail = format!("the command still runs after {timeout} ms");
        }
        reply
    }

    fn wait(&mut self, args: &Args) -> Reply {
        if let Some(reply) = self.not_running() {
            return reply;
        }
        let timeout = args.int("timeout_ms").unwrap_or(WAIT_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        let text = args.text("text").map(str::to_owned);
        let gone = args.text("gone").map(str::to_owned);
        let quiet = args.int("quiet_ms").map(Duration::from_millis);
        let mode = match (&text, &gone, quiet) {
            (None, None, None) => Mode::Change,
            (_, _, Some(quiet)) => Mode::Quiet(quiet),
            _ => Mode::Watch,
        };
        let done = match (&text, &gone) {
            (Some(t), _) => format!("{t:?} is on the screen"),
            (_, Some(g)) => format!("{g:?} is gone from the screen"),
            _ => "quiet".to_owned(),
        };
        let mut first = true;
        self.act(
            mode,
            Guards::new(args.texts("guard")),
            deadline,
            u32::MAX,
            &done,
            move |obs| {
                let seen = text.as_deref().is_some_and(|t| obs.screen.contains(t));
                let left = gone.as_deref().is_some_and(|g| !obs.screen.contains(g));
                let quiet_now = !first && obs.quiet;
                first = false;
                (!(seen || left || quiet_now)).then_some(Step::Idle)
            },
        )
    }
}

fn guard_field() -> Field {
    Field::texts(
        "guard",
        "Texts of prompts not to answer: the action stops at a prompt whose text contains one (ASCII case ignored), and leaves it open.",
        GUARDS_MAX,
        (1, GUARD_MAX),
    )
}

fn timeout_field(default: u64) -> Field {
    let about: &'static str = match default {
        START_TIMEOUT_MS => "Longest to wait for the program to be ready, in ms (default 10000).",
        RUN_TIMEOUT_MS => {
            "Longest the command may run before the action stops; it keeps running (default 30000)."
        }
        _ => "Longest the action may take, in ms (default 10000).",
    };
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
            .field(timeout_field(START_TIMEOUT_MS))
            .operand("argv"),
            Spec::new("look", "Show the screen and what is known of the program, taking what it wrote since the last action; waits for nothing."),
            Spec::new(
                "send",
                "Type keys, a line at a time: after each Enter, wait until output is quiet, and stop at a guarded prompt before typing more. Escapes: \\e Escape, \\r Enter, \\n, \\t, \\\\ and \\xHH (\\x03 is Ctrl-C).",
            )
            .field(Field::text("keys", "The keys, in escape syntax.", 1, KEYS_MAX).required())
            .field(guard_field())
            .field(Field::int("quiet_ms", "How long output must be quiet after each line (default 200).", 10, QUIET_MAX_MS))
            .field(timeout_field(SEND_TIMEOUT_MS))
            .operand("keys"),
            Spec::new(
                "run",
                "Type one command line into an integrated bash or zsh at its prompt and wait until it ends; the reply's detail and facts.last_exit hold its exit status. Stops at a guarded prompt, or at timeout_ms with the command still running.",
            )
            .field(Field::line("line", "The command line.", 1, KEYS_MAX).required())
            .field(guard_field())
            .field(timeout_field(RUN_TIMEOUT_MS))
            .operand("line"),
            Spec::new(
                "wait",
                "Wait until text is on the screen, or gone from it, or output is quiet for quiet_ms; with none of them, until the screen changes. Stops at a guarded prompt or when the program ends.",
            )
            .field(Field::line("text", "Text to wait for.", 1, TEXT_MAX))
            .field(Field::line("gone", "Text to wait to leave the screen.", 1, TEXT_MAX))
            .field(Field::int("quiet_ms", "How long output must be quiet.", 10, QUIET_MAX_MS))
            .field(guard_field())
            .field(timeout_field(WAIT_TIMEOUT_MS)),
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
        })
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        self.age();
        match command {
            "start" => self.start(args),
            "look" => self.look(),
            "send" => self.send(args),
            "run" => self.run(args),
            "wait" => self.wait(args),
            other => Reply::refused(format!("no command {other:?}")),
        }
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
