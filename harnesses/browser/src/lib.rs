//! browser-harness: a real Chromium, driven over CDP, behind the harness contract (`harness-kit`'s `HARNESS.md`).
//!
//! The caller reads a page as its accessibility tree, one line an element, each element it can act on marked with a
//! ref, and acts on refs: `click r15`, `type --ref r3 pear`. A screenshot is there for when the layout matters.
//!
//! The daemon owns the browser: started on the first command, in a process group of its own with CDP on a pipe, so
//! it opens no port, and started again if it dies. Every request the browser makes, in any tab, frame or worker, of
//! any kind, is held until its host is checked against the startup policy's allow list and the private networks,
//! and refused if it may not go; each new tab, frame and worker is set up to be checked before it runs.

#![forbid(unsafe_code)]

mod allow;
mod cdp;
mod downloads;
mod keys;
mod launch;
mod methods;
mod outcome;
mod page;
mod session;
mod settle;
mod snapshot;
#[cfg(test)]
mod testdir;
mod watch;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_kit::{Args, Field, Harness, Narrow, Reason, Reply, Sessions, Spec, Trace};

use crate::allow::Allow;
use crate::outcome::{Fail, Outcome};
use crate::session::{Session, Settings};

/// The most characters of a title, URL or other line about the page that the page itself chooses.
pub(crate) const MAX_FIELD: usize = 200;

/// The most bytes downloads take unless the policy says otherwise.
const DOWNLOAD_MAX: u64 = 200 * 1024 * 1024;

/// Default and longest time bounds, in milliseconds.
const LOAD_MS: u64 = 20_000;
const WAIT_MS: u64 = 5_000;
const TIMEOUT_MAX_MS: u64 = 120_000;
const SCROLL_PX: u64 = 600;

/// Most hosts an allow list holds, and the longest.
const HOSTS_MAX: usize = 64;
const HOST_MAX: usize = 255;

const REF: &str = "A ref from the last snapshot, such as r15.";

/// `text` on one line and at most `max` characters, for what a page chooses: its title, its URL.
pub(crate) fn field(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// The browser the daemon serves, and the startup policy it holds to.
pub struct Browser {
    dir: PathBuf,
    /// How the browser starts, or why it cannot.
    settings: Result<Settings, String>,
    private: bool,
    eval: bool,
    session: Option<Session>,
    started: Instant,
}

fn allow_field(about: &'static str) -> Field {
    Field::texts("allow", about, HOSTS_MAX, (1, HOST_MAX))
}

fn timeout(about: &'static str) -> Field {
    Field::int("timeout_ms", about, 1, TIMEOUT_MAX_MS)
}

/// A command that may load pages: it takes an allow list that narrows the policy's while it runs, and a time bound.
fn loads(spec: Spec, default_ms: u64) -> Spec {
    let about = if default_ms == LOAD_MS {
        "How long to wait for a page it loads, in ms (20000 unless set)."
    } else {
        "How long to wait, in ms (5000 unless set)."
    };
    spec.field(allow_field(
        "Hosts it may load from while it runs: only some of the policy's allow list, or, with none there, any.",
    ))
    .field(timeout(about))
}

/// The browser binary: `CHROMIUM_BIN`, or the first Chromium on `PATH`.
fn browser_bin() -> Result<PathBuf, String> {
    match std::env::var_os("CHROMIUM_BIN") {
        Some(bin) => Ok(PathBuf::from(bin)),
        None => launch::find_browser().ok_or_else(|| {
            "no Chromium was found: set CHROMIUM_BIN, or put chromium on PATH".to_owned()
        }),
    }
}

impl Browser {
    /// The browser for session directory `dir` under `policy`. The browser starts on the first command that needs
    /// it.
    pub fn with_policy(dir: &Path, policy: &Args) -> Result<Browser, String> {
        let private = policy.flag("private");
        let hosts: Vec<String> = policy
            .texts("allow")
            .into_iter()
            .map(str::to_owned)
            .collect();
        let allow = Allow::new(&hosts)?.private(private);
        let settings = browser_bin().map(|bin| Settings {
            bin,
            profile: policy.text("profile").map(PathBuf::from),
            allow,
            downloads: policy.text("downloads").map(PathBuf::from),
            download_max: policy.int("download_max").unwrap_or(DOWNLOAD_MAX),
        });
        Ok(Browser {
            dir: dir.to_path_buf(),
            settings,
            private,
            eval: policy.flag("eval"),
            session: None,
            started: Instant::now(),
        })
    }

    /// The running browser, started if there is none or it died.
    fn session(&mut self, trace: &mut Trace) -> Result<&mut Session, String> {
        if let Some(why) = self.session.as_ref().and_then(Session::gone) {
            trace.push("ended", &format!("{why}; a new browser starts"));
            self.session = None;
        }
        if self.session.is_none() {
            let settings = self.settings.as_ref().map_err(Clone::clone)?;
            let runtime = self.dir.join("browser");
            let session = Session::start(settings, &runtime, self.started)
                .map_err(|why| format!("the browser could not start: {why}"))?;
            trace.push("started", &settings.bin.display().to_string());
            self.session = Some(session);
        }
        self.session.as_mut().ok_or_else(|| "no browser".to_owned())
    }

    fn act(&mut self, command: &str, args: &Args, trace: &mut Trace) -> Result<Outcome, Fail> {
        if command == "eval" && !self.eval {
            return Err(Fail(
                Reason::Refused,
                "eval is off: the policy's eval turns it on".to_owned(),
            ));
        }
        if command == "tabs" && self.session.as_ref().is_none_or(|s| s.gone().is_some()) {
            return Ok(Outcome {
                view: "no browser is running: open starts one\n".to_owned(),
                ..Outcome::default()
            });
        }
        let narrow = if args.has("allow") {
            let hosts: Vec<String> = args.texts("allow").into_iter().map(str::to_owned).collect();
            Some(
                Allow::new(&hosts)
                    .map_err(|why| Fail(Reason::Refused, why))?
                    .private(self.private),
            )
        } else {
            None
        };
        let default_ms = if command == "wait" { WAIT_MS } else { LOAD_MS };
        let until =
            Instant::now() + Duration::from_millis(args.int("timeout_ms").unwrap_or(default_ms));
        let session = self.session(trace)?;
        session.narrow(narrow);
        let text = |name: &str| args.text(name);
        let result = match command {
            "open" => session.open(
                text("url").unwrap_or_default(),
                args.flag("new_tab"),
                until,
                trace,
            ),
            "tabs" => Ok(session.tabs(trace)),
            "tab" => session.switch(text("id").unwrap_or_default(), trace),
            "close" => session.close_tab(text("id"), trace),
            "snapshot" => {
                let from = usize::try_from(args.int("from").unwrap_or(0)).unwrap_or(usize::MAX);
                session.snapshot(from, trace)
            }
            "click" => session.click(text("ref").unwrap_or_default(), until, trace),
            "type" => session.type_in(
                text("ref").unwrap_or_default(),
                text("text").unwrap_or_default(),
                args.flag("append"),
                args.flag("submit"),
                until,
                trace,
            ),
            "key" => session.key(
                text("key").unwrap_or_default(),
                &args.texts("modifiers"),
                until,
                trace,
            ),
            "scroll" => {
                #[allow(clippy::cast_precision_loss)]
                let px = args.int("px").unwrap_or(SCROLL_PX) as f64;
                session.scroll(if args.flag("up") { -px } else { px }, text("ref"), trace)
            }
            "screenshot" => session.screenshot(args.flag("full"), text("ref"), trace),
            "back" => session.history(-1, until, trace),
            "forward" => session.history(1, until, trace),
            "wait" => session.wait(text("text"), text("gone"), until, trace),
            "dialog" => session.dialog(args.flag("accept"), text("text"), until, trace),
            "eval" => session.eval(text("js").unwrap_or_default(), until, trace),
            other => Err(Fail(
                Reason::Refused,
                format!("there is no command {other}"),
            )),
        };
        session.narrow(None);
        result
    }
}

impl Harness for Browser {
    const NAME: &'static str = "browser-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "A headless Chromium the daemon owns: pages read as accessibility trees with refs to \
                                 act on, screenshots, tabs and history, every request held to the policy's hosts.";

    fn commands() -> Vec<Spec> {
        vec![
            loads(
                Spec::new(
                    "open",
                    "Open a web page (http, https or about:blank) in the current tab, or a new one, wait for it to \
                     load, and show its snapshot.",
                )
                .field(Field::line("url", "The page's URL.", 1, 4096).required())
                .field(Field::flag("new_tab", "Open it in a new tab."))
                .operand("url"),
                LOAD_MS,
            ),
            Spec::new("tabs", "The open tabs, and which is current. Starts no browser."),
            Spec::new("tab", "Make a tab current, by its id from tabs, and show its snapshot.")
                .field(Field::line("id", "A tab id, such as t2.", 2, 12).required())
                .operand("id"),
            Spec::new("close", "Close a tab, the current one unless id is given, and list the tabs left.")
                .field(Field::line("id", "A tab id, such as t2.", 2, 12))
                .operand("id"),
            Spec::new(
                "snapshot",
                "The current page as text: its accessibility tree, one line an element, each element you can act on \
                 marked with a ref such as [r15]. A long page is cut: ask again with from for the rest.",
            )
            .field(Field::int("from", "The first line to show.", 0, 1_000_000)),
            loads(
                Spec::new("click", "Click an element, wait for any page it opens, and show the snapshot.")
                    .field(Field::line("ref", REF, 2, 24).required())
                    .operand("ref"),
                LOAD_MS,
            ),
            loads(
                Spec::new(
                    "type",
                    "Type text into an element, replacing what it holds unless append, and press Enter after if \
                     submit; show the snapshot.",
                )
                .field(Field::text("text", "The text.", 0, 16_384).required())
                .field(Field::line("ref", REF, 2, 24).required())
                .field(Field::flag("append", "Keep what the element holds and add to it."))
                .field(Field::flag("submit", "Press Enter after typing."))
                .operand("text"),
                LOAD_MS,
            ),
            loads(
                Spec::new(
                    "key",
                    "Press a key in the page: Enter, Tab, Escape, Backspace, Delete, ArrowUp, ArrowDown, ArrowLeft, \
                     ArrowRight, PageUp, PageDown, Home, End, Space, or one character. Show the snapshot.",
                )
                .field(Field::line("key", "The key.", 1, 16).required())
                .field(Field::texts("modifiers", "Held while it is pressed: alt, ctrl, meta, shift.", 4, (3, 7)))
                .operand("key"),
                LOAD_MS,
            ),
            Spec::new("scroll", "Scroll the page, or the element with ref, and show the snapshot.")
                .field(Field::int("px", "How far, in CSS pixels (600 unless set).", 1, 100_000))
                .field(Field::flag("up", "Scroll up, not down."))
                .field(Field::line("ref", REF, 2, 24)),
            Spec::new(
                "screenshot",
                "A PNG of what the current tab shows, of the whole page, or of one element, its long edge at most \
                 1568 px. A snapshot is cheaper: take one when the layout matters.",
            )
            .field(Field::flag("full", "The whole page, not only what is in view."))
            .field(Field::line("ref", REF, 2, 24)),
            loads(Spec::new("back", "Go back a page in the current tab, past pages refused, and show it."), LOAD_MS),
            loads(Spec::new("forward", "Go forward a page in the current tab, past pages refused, and show it."), LOAD_MS),
            Spec::new(
                "wait",
                "Wait until text appears in, or gone disappears from, the page's text and title; with neither, until \
                 the page changes. Show the snapshot.",
            )
            .field(Field::line("text", "Text to wait for.", 1, 200))
            .field(Field::line("gone", "Text to wait to be gone.", 1, 200))
            .field(timeout("How long to wait, in ms (5000 unless set).")),
            loads(
                Spec::new(
                    "dialog",
                    "Answer the JavaScript dialog the current page opened: dismiss it, or accept it, with text for a \
                     prompt. Show the snapshot.",
                )
                .field(Field::flag("accept", "Accept it (OK), not dismiss it (Cancel)."))
                .field(Field::line("text", "What to answer a prompt with.", 0, 2000)),
                LOAD_MS,
            ),
            loads(
                Spec::new(
                    "eval",
                    "Run JavaScript in the current page and show its value as JSON. Refused unless the policy's eval \
                     is on.",
                )
                .field(Field::text("js", "The script: an expression, or a promise to wait for.", 1, 65_536).required())
                .operand("js"),
                LOAD_MS,
            ),
        ]
    }

    fn policy_spec() -> Spec {
        Spec::new(
            "policy",
            "What the browser may reach and keep. Each request is checked against it; a command's allow narrows it.",
        )
        .field(
            allow_field(
                "Hosts the browser may load anything from: example.org, or *.example.org for it and every host under \
                 it. Without it, any public host.",
            )
            .narrows(Narrow::Within),
        )
        .field(Field::flag(
            "private",
            "Private hosts may be loaded too: loopback, private, link-local and shared addresses, localhost, \
             single-label names, .local, .lan, .internal, .home.arpa, .ts.net. Without it they are refused unless \
             allow names them.",
        ))
        .field(Field::line(
            "downloads",
            "A directory downloads are saved to. Without it, downloads are refused.",
            1,
            4096,
        ))
        .field(Field::int(
            "download_max",
            "The most bytes the downloads directory may hold, those there already included (200 MiB unless set).",
            1,
            1 << 40,
        ))
        .field(Field::flag("eval", "eval may run JavaScript in the page."))
        .field(Field::line(
            "profile",
            "A profile directory kept between browsers: cookies and logins. Without it, each browser starts with a \
             new profile in the session directory.",
            1,
            4096,
        ))
    }

    /// Each session's browser has its own temporary profile, unless the policy names one: two browsers on one
    /// persistent profile collide.
    fn sessions(policy: &Args) -> Sessions {
        if policy.has("profile") {
            Sessions::Shared
        } else {
            Sessions::Independent
        }
    }

    fn open(dir: &Path, policy: &Args) -> Result<Browser, String> {
        Browser::with_policy(dir, policy)
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let mut trace = Trace::new();
        let result = self.act(command, args, &mut trace);
        let gone = self.session.as_ref().and_then(Session::gone);
        if let Some(why) = &gone {
            trace.push("ended", why);
            self.session = None;
        }
        match result {
            Ok(out) => Reply::new(out.reason.unwrap_or(Reason::Done), out.detail)
                .view(out.view)
                .facts(&out.facts)
                .trace(trace)
                .media(out.media),
            Err(Fail(reason, why)) => {
                let why = match (&gone, reason) {
                    (Some(_), Reason::Error) => {
                        format!("{why} (the browser is gone; it starts again on the next call)")
                    }
                    _ => why,
                };
                Reply::new(reason, why).trace(trace)
            }
        }
    }

    fn stop(&mut self) -> Reply {
        match self.session.take() {
            Some(session) => {
                session.close();
                Reply::new(Reason::Done, "the browser was closed")
            }
            None => Reply::new(Reason::Done, "no browser was running"),
        }
    }
}
