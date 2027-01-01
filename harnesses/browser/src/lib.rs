//! browser-harness: a real Chromium, driven over CDP, behind the harness contract (`harness-kit`'s `HARNESS.md`).
//!
//! The caller reads a page as its accessibility tree, one line an element, each element it can act on marked with a
//! ref, and acts on refs: `click r15`, `type --ref r3 pear`. A screenshot is there for when the layout matters.
//!
//! The daemon owns the browser: started on the first command, in a process group of its own with CDP on a pipe, so
//! it opens no port, and started again if it dies.

#![forbid(unsafe_code)]

mod blank;
mod cdp;
mod downloads;
mod keys;
mod launch;
mod lines;
mod methods;
mod outcome;
mod page;
mod secret;
mod session;
mod settle;
mod snapshot;
mod watch;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_kit::{Args, Field, Harness, Reason, Reply, Sessions, Spec, Trace};

use crate::blank::Secrets;
use crate::outcome::{Fail, Outcome, refused};
use crate::session::{Session, Settings};

/// The most characters of a title, URL or other line about the page that the page itself chooses.
pub(crate) const MAX_FIELD: usize = 200;

/// Default and longest time bounds, in milliseconds.
const LOAD_MS: u64 = 20_000;
const WAIT_MS: u64 = 5_000;
const FILL_MS: u64 = 10_000;
const TIMEOUT_MAX_MS: u64 = 120_000;
const SCROLL_PX: u64 = 600;

/// The policy that lets a secret be filled in.
const SECRETS: &str = "secrets";

const REF: &str = "A ref from the last snapshot, such as r15.";

/// `text` on one line and at most `max` characters, for what a page chooses: its title, its URL.
pub(crate) fn field(text: &str, max: usize) -> String {
    snapshot::cut(&snapshot::clean(text), max)
}

/// The browser the daemon serves, and the startup policy it holds to.
pub struct Browser {
    dir: PathBuf,
    /// How the browser starts, or why it cannot.
    settings: Result<Settings, String>,
    secrets: Arc<Secrets>,
    session: Option<Session>,
    started: Instant,
}

fn timeout(about: &'static str) -> Field {
    Field::int("timeout_ms", about, 1, TIMEOUT_MAX_MS)
}

/// A command that may load pages: it takes a time bound.
fn loads(spec: Spec) -> Spec {
    spec.field(timeout(
        "How long to wait for a page it loads, in ms (20000 unless set).",
    ))
}

/// The commands that open and read pages.
fn pages() -> Vec<Spec> {
    vec![
            loads(
                Spec::new(
                    "open",
                    "Open a URL in the current tab, or a new one, wait for it to load, and show its snapshot.",
                )
                .field(Field::line("url", "The page's URL.", 1, 4096).required())
                .field(Field::flag("new_tab", "Open it in a new tab."))
                .operand("url"),
            ),
            Spec::new("tabs", "The open tabs, and which is current. Starts no browser."),
            Spec::new("tab", "Make a tab current, by its id from tabs, and show its snapshot.")
                .field(Field::line("id", "A tab id, such as t2.", 2, 12).required())
                .operand("id"),
            Spec::new("close", "Close a tab, the current one unless id is given, and list the tabs left. After the current one, none is \
                 current until tab makes one.")
                .field(Field::line("id", "A tab id, such as t2.", 2, 12))
                .operand("id"),
            Spec::new(
                "snapshot",
                "The current page as text: its accessibility tree, one line an element, each element you can act on \
                 marked with a ref such as [r15]. A long page is cut: ask again with from for the rest, or find a text \
                 in it. What a frame shows is under its Iframe line. What acts on a page shows only what changed, once \
                 it has been shown.",
            )
            .field(Field::int("from", "The first line to show.", 0, 1_000_000)),
            Spec::new(
                "find",
                "The lines of the whole page's snapshot that hold a text, in capitals or not, each under the elements \
                 it is in, with its ref and the number of its line for snapshot's from. A line may be found by its \
                 role too: button.",
            )
            .field(Field::line("text", "The text, on one line of the snapshot.", 1, 200).required())
            .operand("text"),
    ]
}

/// The commands that act on a page, and wait on one.
fn actions() -> Vec<Spec> {
    vec![
            loads(
                Spec::new(
                    "click",
                    "Click an element, wait for any page it opens, and show what changed. Clicking an option selects it \
                     in its select, or in one that takes several, turns it on or off.",
                )
                    .field(Field::line("ref", REF, 2, 24).required())
                    .operand("ref"),
            ),
            loads(
                Spec::new(
                    "type",
                    "Type text into an element, replacing what it holds unless append, and press Enter after if \
                     submit; show what changed. A date or time input takes its value whole, as 2026-05-12 or 14:30.",
                )
                .field(Field::text("text", "The text.", 0, 16_384).required())
                .field(Field::line("ref", REF, 2, 24).required())
                .field(Field::flag("append", "Keep what the element holds and add to it."))
                .field(Field::flag("submit", "Press Enter after typing."))
                .operand("text"),
            ),
            loads(
                Spec::new(
                    "upload",
                    "Give files to a file input, or, with no ref, to the page that asked for one when something on it was \
                     clicked; show what changed.",
                )
                .field(Field::line("ref", REF, 2, 24))
                .field(Field::texts("paths", "The files, each as its whole path.", 20, (1, 4096)).required())
                .operand("paths"),
            ),
            loads(
                Spec::new(
                    "key",
                    "Press a key in the page: Enter, Tab, Escape, Backspace, Delete, ArrowUp, ArrowDown, ArrowLeft, \
                     ArrowRight, PageUp, PageDown, Home, End, Space, or one character. Show what changed.",
                )
                .field(Field::line("key", "The key.", 1, 16).required())
                .field(Field::texts("modifiers", "Held while it is pressed: alt, ctrl, meta, shift.", 4, (3, 7)))
                .operand("key"),
            ),
            Spec::new(
                "scroll",
                "Scroll the page, or the element with ref, and show what changed: that is of the whole page, wherever it \
                 is scrolled, so scroll for a screenshot, or for a page that loads more as it goes.",
            )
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
            loads(Spec::new("back", "Go back a page in the current tab, and show it.")),
            loads(Spec::new("forward", "Go forward a page in the current tab, and show it.")),
            Spec::new(
                "wait",
                "Wait until text is in, and gone is not in, all of the page's text and title, in capitals or not; with \
                 neither, until the page is not as last shown: at once if it is not already. Show what changed, and \
                 where the text is.",
            )
            .field(Field::line("text", "Text to wait for.", 1, 200))
            .field(Field::line("gone", "Text to wait to be gone.", 1, 200))
            .field(timeout("How long to wait, in ms (5000 unless set).")),
            loads(
                Spec::new(
                    "dialog",
                    "Answer the JavaScript dialog the current page opened: dismiss it, or accept it, with text for a \
                     prompt. Show what changed.",
                )
                .field(Field::flag("accept", "Accept it (OK), not dismiss it (Cancel)."))
                .field(Field::line("text", "What to answer a prompt with.", 0, 2000)),
            ),
            Spec::new(
                "eval",
                "Run JavaScript in the current page and show its value as JSON. What it declares with let or const is \
                 gone after; what it sets on window stays. A script still running when time runs out is stopped, but \
                 not what it left to a timer or a promise.",
            )
            .field(Field::text("js", "The script: an expression, or a promise to wait for.", 1, 65_536).required())
            .field(timeout("How long it may run, in ms (20000 unless set)."))
            .operand("js"),
    ]
}

/// The commands for a caller that puts in a secret its mind must never see.
fn secrets() -> Vec<Spec> {
    vec![
        Spec::new(
            "field",
            "Give the focus to a field a secret may go into, and tell what the browser itself knows of it, whatever the \
             page says: the page's site, whether it is secure, whether the field is a password's, visible or covered, \
             and where its form sends it. With a picture of the page, the field's box in it, and the mark fill takes.",
        )
        .field(Field::line("ref", REF, 2, 24).required())
        .operand("ref")
        .unoffered(),
        Spec::new(
            "fill",
            "Put a secret into the field last asked about and press Enter, if all that was told of it is still so. It \
             is taken out of the field again, and blanked in every reply from then on.",
        )
        .field(Field::int("mark", "The field's mark.", 1, secret::MAX_MARK).required())
        .field(Field::line("site", "The site it is for, as field told it.", 1, 2000).required())
        .field(Field::line("secret", "The secret.", 8, 1024).required())
        .field(timeout(
            "How long the page may take to be done with it, in ms (10000 unless set).",
        ))
        .unoffered(),
    ]
}

/// Whether `url` is a page's on the web. The browser reads no other scheme in one that begins so, and one it would clean
/// first, of a space or a tab, is none.
fn on_the_web(url: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        let begins = url.get(..scheme.len());
        begins.is_some_and(|begins| begins.eq_ignore_ascii_case(scheme))
    })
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
        let settings = browser_bin().map(|bin| Settings {
            bin,
            profile: policy.text("profile").map(PathBuf::from),
            downloads: policy
                .text("downloads")
                .map_or_else(|| dir.join("downloads"), PathBuf::from),
            guarded: policy.flag(SECRETS),
        });
        Ok(Browser {
            dir: dir.to_path_buf(),
            settings,
            secrets: Arc::default(),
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
            let session = Session::start(settings, &runtime, self.started, &self.secrets)
                .map_err(|why| format!("the browser could not start: {why}"))?;
            trace.push("started", &settings.bin.display().to_string());
            self.session = Some(session);
        }
        self.session.as_mut().ok_or_else(|| "no browser".to_owned())
    }

    fn act(&mut self, command: &str, args: &Args, trace: &mut Trace) -> Result<Outcome, Fail> {
        if command == "tabs" && self.session.as_ref().is_none_or(|s| s.gone().is_some()) {
            return Ok(Outcome {
                view: "no browser is running: open starts one\n".to_owned(),
                ..Outcome::default()
            });
        }
        let url = args.text("url").unwrap_or_default();
        let guarded = self
            .settings
            .as_ref()
            .is_ok_and(|settings| settings.guarded);
        if guarded && command == "open" && !on_the_web(url) {
            return Err(refused(
                "with the policy secrets, only an address that begins with http:// or https:// is opened",
            ));
        }
        let default_ms = match command {
            "wait" => WAIT_MS,
            "fill" => FILL_MS,
            _ => LOAD_MS,
        };
        let until =
            Instant::now() + Duration::from_millis(args.int("timeout_ms").unwrap_or(default_ms));
        let session = self.session(trace)?;
        session.until = until;
        // Neither shows anything of a page, and closing one that does not answer is all that is left to do.
        if !["tabs", "close"].contains(&command) {
            session.empty()?;
        }
        let text = |name: &str| args.text(name);
        match command {
            "open" => session.open(url, args.flag("new_tab"), trace),
            "tabs" => Ok(session.tabs(trace)),
            "tab" => session.switch(text("id").unwrap_or_default(), trace),
            "close" => session.close_tab(text("id"), trace),
            "snapshot" => {
                let from = usize::try_from(args.int("from").unwrap_or(0)).unwrap_or(usize::MAX);
                session.snapshot(from, trace)
            }
            "find" => session.find(text("text").unwrap_or_default(), trace),
            "click" => session.click(text("ref").unwrap_or_default(), trace),
            "type" => session.type_in(
                text("ref").unwrap_or_default(),
                text("text").unwrap_or_default(),
                args.flag("append"),
                args.flag("submit"),
                trace,
            ),
            "upload" => session.upload(text("ref"), &args.texts("paths"), trace),
            "key" => session.key(
                text("key").unwrap_or_default(),
                &args.texts("modifiers"),
                trace,
            ),
            "scroll" => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a scroll is at most 100000 pixels"
                )]
                let px = args.int("px").unwrap_or(SCROLL_PX) as f64;
                session.scroll(if args.flag("up") { -px } else { px }, text("ref"), trace)
            }
            "screenshot" => session.screenshot(args.flag("full"), text("ref"), trace),
            "back" => session.history(-1, trace),
            "forward" => session.history(1, trace),
            "wait" => session.wait(text("text"), text("gone"), trace),
            "dialog" => session.dialog(args.flag("accept"), text("text"), trace),
            "field" => session.field(text("ref").unwrap_or_default(), trace),
            "fill" => session.fill(
                args.int("mark").unwrap_or_default(),
                text("site").unwrap_or_default(),
                text("secret").unwrap_or_default(),
                trace,
            ),
            "eval" => session.eval(text("js").unwrap_or_default(), trace),
            other => Err(Fail(
                Reason::Refused,
                format!("there is no command {other}"),
            )),
        }
    }
}

impl Harness for Browser {
    const NAME: &'static str = "browser-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "A headless Chromium the daemon owns: pages read as accessibility trees with refs to \
                                 act on, screenshots, tabs and history.";
    const STOPS: &'static str =
        "Close the browser, with every tab. The next command starts another.";
    // The temporary profile.
    const SCRATCH: &'static [&'static str] = &["browser"];

    fn commands() -> Vec<Spec> {
        [pages(), actions(), secrets()].concat()
    }

    fn policy_spec() -> Spec {
        Spec::new(
            "policy",
            "Where the browser keeps what outlives it, and whether it is given secrets.",
        )
        .field(Field::line(
            "downloads",
            "A directory downloads are saved to. Without it, downloads in the session directory.",
            1,
            4096,
        ))
        .field(Field::line(
            "profile",
            "A profile directory kept between browsers: cookies and logins. Without it, each browser starts with a \
             new profile in the session directory.",
            1,
            4096,
        ))
        .field(Field::flag(
            SECRETS,
            "The caller puts in secrets that whoever chooses the commands must never see. field and fill are there only \
             with this; eval is not, and open takes only http:// and https://, so that no script is run but the page's; \
             nor is upload, so that no file is read.",
        ))
    }

    fn withholds(policy: &Args, command: &str) -> bool {
        match command {
            "field" | "fill" => !policy.flag(SECRETS),
            // The browser opens a file by its path, later, and the page may show what is in it.
            "eval" | "upload" => policy.flag(SECRETS),
            _ => false,
        }
    }

    /// Each session's browser has its own temporary profile, unless the policy names one: two browsers on one
    /// persistent profile collide.
    fn sessions(policy: &Args) -> Result<Sessions, String> {
        Ok(if policy.has("profile") {
            Sessions::Shared
        } else {
            Sessions::Independent
        })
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
        if let Some(session) = self.session.as_mut()
            && let Some(read) = session.read.take()
            && result.is_ok()
        {
            session.show(read);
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
