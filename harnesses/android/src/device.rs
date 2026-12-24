//! The Android the harness runs on, worked through the tools in `/system/bin`: what is in front, the elements, the
//! pixels, a few settings, and taps, swipes, text, keys and launches. Coordinates here are pixels.

use crate::guard::Problem;
use crate::image::{self, Frame};
use crate::reader::{Failed, Inject, Reader, Shot};
use crate::run::Run;
use crate::tree::{self, Node};
use crate::window::{self, Window};

/// One thing done on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// A tap at a point.
    Tap {
        /// Pixels from the left.
        x: u32,
        /// Pixels from the top.
        y: u32,
    },
    /// From one point to another over `ms` milliseconds.
    Swipe {
        /// Where it starts, in pixels.
        from: (u32, u32),
        /// Where it ends, in pixels.
        to: (u32, u32),
        /// How long it takes.
        ms: u32,
    },
    /// Text typed into whatever has focus: printable ASCII.
    Text(String),
    /// A key pressed.
    Key(Key),
    /// An app's launcher activity started; `fresh`, with its task cleared first.
    Launch {
        /// The app's package name.
        package: String,
        /// Whether its task is cleared first.
        fresh: bool,
    },
    /// An http or https address opened by the package's own activity for it.
    Open {
        /// The package whose activity opens it.
        package: String,
        /// The address.
        url: String,
    },
}

/// A key the screen can be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// Back.
    Back,
    /// Home.
    Home,
    /// The recent apps.
    Recents,
    /// Enter.
    Enter,
    /// Delete the character before the cursor.
    Delete,
    /// Tab.
    Tab,
    /// The power button: turns the screen on or off.
    Power,
    /// Wakes the screen, and does nothing if it is on.
    Wake,
    /// Volume up.
    VolumeUp,
    /// Volume down.
    VolumeDown,
}

impl Key {
    /// Each key's name, in the order of `ALL`.
    pub const NAMES: [&'static str; 10] = [
        "back",
        "home",
        "recents",
        "enter",
        "delete",
        "tab",
        "power",
        "wake",
        "volume_up",
        "volume_down",
    ];
    const ALL: [Key; 10] = [
        Key::Back,
        Key::Home,
        Key::Recents,
        Key::Enter,
        Key::Delete,
        Key::Tab,
        Key::Power,
        Key::Wake,
        Key::VolumeUp,
        Key::VolumeDown,
    ];

    /// The key called `name`, if there is one.
    pub fn named(name: &str) -> Option<Key> {
        Key::NAMES
            .iter()
            .position(|n| *n == name)
            .map(|at| Key::ALL[at])
    }

    /// The key's name, as `NAMES` gives it.
    pub fn name(self) -> &'static str {
        Key::ALL
            .iter()
            .position(|k| *k == self)
            .map_or("?", |at| Key::NAMES[at])
    }

    /// Android's name for the key.
    pub fn code(self) -> &'static str {
        match self {
            Key::Back => "KEYCODE_BACK",
            Key::Home => "KEYCODE_HOME",
            Key::Recents => "KEYCODE_APP_SWITCH",
            Key::Enter => "KEYCODE_ENTER",
            Key::Delete => "KEYCODE_DEL",
            Key::Tab => "KEYCODE_TAB",
            Key::Power => "KEYCODE_POWER",
            Key::Wake => "KEYCODE_WAKEUP",
            Key::VolumeUp => "KEYCODE_VOLUME_UP",
            Key::VolumeDown => "KEYCODE_VOLUME_DOWN",
        }
    }

    /// Whether the key only leaves what is in front, or wakes the screen: it goes through whatever is there.
    pub fn leaves(self) -> bool {
        matches!(self, Key::Back | Key::Home | Key::Wake)
    }
}

/// A missing native node can obscure focus as well as visible text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Incomplete {
    /// The reader stopped before visiting every native control.
    Tree,
    /// The visible page could only be read in part.
    Page,
    /// Chrome could not supply the page.
    Unavailable,
    /// A shell dump contained editable values without input types.
    Redacted,
}

impl Incomplete {
    pub(crate) fn detail(self) -> &'static str {
        match self {
            Self::Tree => "accessibility tree truncated",
            Self::Page => "Chrome page scan incomplete",
            Self::Unavailable => "Chrome page unavailable",
            Self::Redacted => "editable text redacted",
        }
    }
}

/// The device, its tools run by `R`.
pub struct Android<R> {
    /// What runs the device's tools.
    pub run: R,
    /// The fast reader of the elements, when there is one; `uiautomator dump` otherwise, or when it fails.
    pub reader: Option<Box<dyn Reader>>,
    /// Reads in a row the reader failed; at [`READER_TRIES`] it is given up for [`READER_RETRY`].
    reader_failed: u32,
    /// When the fast reader was last given up: it is tried again [`READER_RETRY`] later, since what made it fail
    /// (another `UiAutomation` connected for a while, say) may have passed.
    reader_given_up: Option<std::time::Instant>,
    /// Whether the screen had stopped changing at the last read of the elements: `None` when uiautomator read
    /// them, which reads only a screen that has stopped.
    pub settled: Option<bool>,
    /// Why the most recent element read cannot establish absence.
    pub incomplete: Option<Incomplete>,
    /// The last act went through the fast reader (or was marked in it), so it can wait for the screen to answer.
    acted_fast: bool,
    /// Chrome's pages, read through its `DevTools` socket, when they are read.
    pub pages: Option<crate::page::Pages>,
}

/// How many reads in a row the fast reader may fail before only uiautomator reads.
const READER_TRIES: u32 = 3;
/// How long after it is given up the fast reader is tried again.
const READER_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

impl<R> Android<R> {
    /// The device, without the fast reader.
    pub fn new(run: R) -> Android<R> {
        Android {
            run,
            reader: None,
            reader_failed: 0,
            reader_given_up: None,
            settled: None,
            incomplete: None,
            acted_fast: false,
            pages: None,
        }
    }

    /// The device, its elements read first by `reader`.
    pub fn with_reader(run: R, reader: Box<dyn Reader>) -> Android<R> {
        Android {
            reader: Some(reader),
            ..Android::new(run)
        }
    }

    /// Whether the fast reader may be asked: it has not failed too often, or was given up long enough ago.
    fn reader_usable(&mut self) -> bool {
        if self.reader_failed < READER_TRIES {
            return true;
        }
        let given_up = *self
            .reader_given_up
            .get_or_insert_with(std::time::Instant::now);
        if given_up.elapsed() >= READER_RETRY {
            // One more read is let through; failing it gives the reader up again.
            self.reader_failed = READER_TRIES - 1;
            self.reader_given_up = None;
            return true;
        }
        false
    }

    /// The fast reader, unless it has failed too often to be asked.
    fn fast(&mut self) -> Option<&mut Box<dyn Reader>> {
        if self.reader_usable() {
            self.reader.as_mut()
        } else {
            None
        }
    }

    /// Waits, through the fast reader, for the screen to answer the last act: a first accessibility event, then a
    /// quiet spell, with `package` in front when given, at most `max_ms`. `None` when it cannot (the act was not
    /// its own, or it is not there): the caller waits its own way.
    pub fn settle(&mut self, max_ms: u64, package: Option<&str>) -> Option<bool> {
        if !std::mem::take(&mut self.acted_fast) {
            return None;
        }
        match self.fast()?.settle(max_ms, package) {
            Ok(settled) => Some(settled),
            Err(why) => {
                eprintln!("the fast reader could not wait for the screen: {why}");
                None
            }
        }
    }

    /// Waits, through the fast reader, until no accessibility event has come for `quiet_ms`, at most `max_ms`:
    /// whether the screen went quiet. `None` when it cannot: the caller views the screen again and again instead.
    pub fn quiet(&mut self, quiet_ms: u64, max_ms: u64) -> Option<bool> {
        match self.fast()?.quiet(quiet_ms, max_ms) {
            Ok(quiet) => Some(quiet),
            Err(why) => {
                eprintln!("the fast reader could not wait for the screen to go quiet: {why}");
                None
            }
        }
    }

    /// The screen, or `region` of it in pixels, as a `width` x `height` JPEG, through the fast reader. `None` when
    /// it cannot: the caller captures the screen its own way.
    pub fn shot(&mut self, width: u32, height: u32, region: Option<[u32; 4]>) -> Option<Shot> {
        match self.fast()?.shot(width, height, region) {
            Ok(shot) => Some(shot),
            Err(why) => {
                eprintln!("the fast reader took no screenshot: {why}");
                None
            }
        }
    }
}

/// The lock screen and the screen's power, as the keyguard tells them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lock {
    /// The lock screen shows (it may be behind a dream or the screen being off).
    pub showing: bool,
    /// It asks for a PIN, pattern, password or the SIM's PIN to be taken away.
    pub secure: bool,
    /// The screen is on and takes input: not asleep, dozing or dreaming.
    pub awake: bool,
}

impl Lock {
    /// Reads the `KeyguardServiceDelegate` part of `dumpsys window policy`. Without it, or without any of the
    /// three, nothing can be told, and that is an error: no key is pressed on a guess.
    pub fn parse(text: &str) -> Result<Lock, String> {
        let mut lines = text
            .lines()
            .skip_while(|l| l.trim() != "KeyguardServiceDelegate");
        let Some(head) = lines.next() else {
            return Err(
                "the lock screen's state cannot be read: dumpsys window policy has no keyguard"
                    .to_owned(),
            );
        };
        let indent = head.len() - head.trim_start().len();
        let (mut showing, mut secure, mut sim, mut interactive) = (None, None, false, None);
        for line in lines {
            if line.trim().is_empty() || line.len() - line.trim_start().len() <= indent {
                break;
            }
            match line.trim().split_once('=') {
                Some(("showing", v)) => showing = Some(v == "true"),
                Some(("secure", v)) => secure = Some(v == "true"),
                Some(("mSimSecure", v)) => sim |= v == "true",
                Some(("interactiveState", v)) => interactive = Some(v == "INTERACTIVE_STATE_AWAKE"),
                _ => {}
            }
        }
        match (showing, secure, interactive) {
            (Some(showing), Some(secure), Some(awake)) => Ok(Lock {
                showing,
                secure: secure || sim,
                awake,
            }),
            _ => Err("the lock screen's state cannot be read: the keyguard does not say showing, secure and \
                      interactiveState"
                .to_owned()),
        }
    }
}

/// Why the elements were not read when uiautomator could not wait the screen out: it waits up to 10 s for the
/// screen to stop changing, and some screens (Settings' About phone while it loads, say) keep changing longer.
pub const UNSETTLED: &str = "the screen's elements cannot be read now: something on it kept changing for 10 s, \
     and uiautomator reads only a screen that has stopped. A screenshot still works.";

const MAIN: [&str; 4] = [
    "-a",
    "android.intent.action.MAIN",
    "-c",
    "android.intent.category.LAUNCHER",
];

impl<R: Run> Android<R> {
    fn text(&mut self, program: &str, args: &[&str]) -> Result<String, String> {
        let out = self.run.run(program, args)?;
        Ok(String::from_utf8_lossy(out).into_owned())
    }

    /// What `dumpsys` writes for a service: from the fast reader, in-process (about half the time, and no process
    /// started), or from `dumpsys` itself.
    fn dumpsys(&mut self, args: &[&str]) -> Result<String, String> {
        if let [name, rest @ ..] = args
            && let Some(reader) = self.fast()
        {
            match reader.dump_service(name, rest) {
                Ok(text) => return Ok(text),
                Err(why) => eprintln!("the fast reader dumped nothing, dumpsys does: {why}"),
            }
        }
        self.text("dumpsys", args)
    }

    /// What is in front, from `dumpsys window -a` (about 100 ms).
    pub fn window(&mut self) -> Result<Window, String> {
        let text = self.dumpsys(&["window", "-a"])?;
        window::parse(&text)
    }

    /// Whether the screen is awake and the lock screen shows, and whether that lock screen is secure, from the
    /// keyguard's part of `dumpsys window policy` (about 100 ms).
    pub fn lock(&mut self) -> Result<Lock, String> {
        let text = self.dumpsys(&["window", "policy"])?;
        Lock::parse(&text)
    }

    /// Presses wake: turns the screen on, and shows the lock screen if there is one.
    pub fn wake(&mut self) -> Result<(), String> {
        self.text("cmd", &["input", "keyevent", "KEYCODE_WAKEUP"])
            .map(drop)
    }

    /// Lights the physical panel or turns it off, through the helper: nothing else can while the display stays on.
    pub fn panel(&mut self, on: bool) -> Result<(), String> {
        match self.reader.as_mut() {
            Some(reader) => reader.panel(on).map_err(|why| why.to_string()),
            None => Err("the panel's power needs the helper, and there is none".to_owned()),
        }
    }

    /// Asks the window manager to take a lock screen that is not secure away. A secure one asks for its
    /// credential instead, so it is never asked to.
    pub fn dismiss_keyguard(&mut self) -> Result<(), String> {
        self.text("cmd", &["window", "dismiss-keyguard"]).map(drop)
    }

    /// The elements on the screen: from the fast reader when there is one (tens of milliseconds), else from
    /// `uiautomator dump` (about 2.5 s). With `all`, those that only lay out the others too.
    pub fn tree(&mut self, all: bool) -> Result<Vec<Node>, String> {
        self.incomplete = None;
        if self.reader_usable()
            && let Some(reader) = self.reader.as_mut()
        {
            match reader.dump(all).and_then(|dump| {
                self.incomplete = dump
                    .xml
                    .contains("<truncated/>")
                    .then_some(Incomplete::Tree);
                tree::parse(&dump.xml).map(|nodes| (nodes, dump.settled))
            }) {
                Ok((nodes, settled)) => {
                    self.reader_failed = 0;
                    self.settled = Some(settled);
                    return Ok(nodes);
                }
                Err(why) => {
                    // The reader's UiAutomation is let go, and waited for, before uiautomator connects its own.
                    reader.close();
                    self.reader_failed += 1;
                    eprintln!(
                        "the fast reader failed ({}/{READER_TRIES}), uiautomator reads instead: {why}",
                        self.reader_failed
                    );
                }
            }
        }
        self.incomplete = None;
        self.settled = None;
        let args: &[&str] = if all {
            &["dump", "/dev/stdout"]
        } else {
            &["dump", "--compressed", "/dev/stdout"]
        };
        // Two uiautomators cannot run at once: a new one kills the one before (SIGKILL). Another reader of the
        // screen (adb, a second harness) can cost a dump that way, so a killed dump is asked for once more.
        let text = match self.text("uiautomator", args) {
            Err(said) if said.contains("SIGKILL") => self.text("uiautomator", args),
            other => other,
        }
        .map_err(|said| {
            if said.contains("could not get idle state") {
                UNSETTLED.to_owned()
            } else {
                said
            }
        })?;
        self.incomplete = text.contains("<truncated/>").then_some(Incomplete::Tree);
        tree::parse(&text)
    }

    /// Adds the elements of the web page in front to `nodes`, when Chrome is in front of `window` and its page can be
    /// read; else leaves them as they are.
    pub fn add_page(&mut self, nodes: &mut Vec<Node>, window: &Window) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        match crate::page::elements(pages, nodes, window) {
            Ok((more, truncated)) => {
                if truncated {
                    self.incomplete.get_or_insert(Incomplete::Page);
                }
                nodes.extend(more);
            }
            Err(why) => {
                self.incomplete.get_or_insert(Incomplete::Unavailable);
                eprintln!("the page in Chrome was not read: {why}");
            }
        }
    }

    /// The screen's pixels, into `frame`.
    pub fn capture(&mut self, frame: &mut Frame) -> Result<(), String> {
        let raw = self.run.run("screencap", &[])?;
        image::decode(raw, frame)
    }

    /// Does `act`. `cmd input` rather than `input`, and `cmd activity start-activity` rather than `monkey`: those
    /// are shell scripts that need a shell to run them.
    pub fn act(&mut self, act: &Act) -> Result<(), Problem> {
        self.acted_fast = false;
        let inject = match act {
            Act::Tap { x, y } => Some(Inject::Tap(*x, *y)),
            Act::Swipe { from, to, ms } => Some(Inject::Swipe(*from, *to, *ms)),
            Act::Text(text) => Some(Inject::Text(text)),
            Act::Key(key) => Some(Inject::Key(key.code())),
            Act::Launch { .. } | Act::Open { .. } => None,
        };
        if let Some(what) = inject
            && let Some(reader) = self.fast()
        {
            match reader.inject(&what) {
                Ok(()) => {
                    self.acted_fast = true;
                    return Ok(());
                }
                Err(Failed::Said(why)) => return Err(Problem::Failed(why)),
                Err(Failed::Unconfirmed(why)) => {
                    return Err(Problem::Failed(format!("input may have been sent: {why}")));
                }
                Err(Failed::Lost(why)) => {
                    eprintln!("the fast reader injected nothing, cmd input does it: {why}");
                }
            }
        }
        if let Act::Launch { .. } | Act::Open { .. } = act
            && let Some(reader) = self.fast()
        {
            self.acted_fast = reader.mark().is_ok();
        }
        match act {
            Act::Tap { x, y } => self.input(&["tap", &x.to_string(), &y.to_string()])?,
            Act::Swipe { from, to, ms } => {
                let words = [from.0, from.1, to.0, to.1, *ms].map(|n| n.to_string());
                let mut args = vec!["swipe"];
                args.extend(words.iter().map(String::as_str));
                self.input(&args)?;
            }
            Act::Text(text) => {
                // `input text` reads `%s` as a space, which is how a space is given; a `%s` of the text's own is cut
                // in two.
                for part in text.replace("%s", "%\0s").split('\0') {
                    self.input(&["text", &part.replace(' ', "%s")])?;
                }
            }
            Act::Key(key) => self.input(&["keyevent", key.code()])?,
            Act::Launch { package, fresh } => self.launch(package, *fresh)?,
            Act::Open { package, url } => self.open(package, url)?,
        }
        Ok(())
    }

    fn input(&mut self, args: &[&str]) -> Result<(), String> {
        let mut all = vec!["input"];
        all.extend_from_slice(args);
        self.text("cmd", &all).map(drop)
    }

    /// Opens `url` in `package`: the activity of its own that views the address, in a new task as a link from
    /// another app would. What resolves must be the package's own, as for a launch.
    fn open(&mut self, package: &str, url: &str) -> Result<(), Problem> {
        let view = ["-a", "android.intent.action.VIEW", "-d", url];
        let mut resolve = vec!["package", "resolve-activity", "--brief"];
        resolve.extend(view);
        resolve.push(package);
        let said = self.text("cmd", &resolve)?;
        let Some(component) = said
            .lines()
            .map(str::trim)
            .rfind(|line| line.contains('/') && !line.contains(' '))
        else {
            return Err(Problem::Refused(format!(
                "{package} is not installed, or has nothing that opens {url}"
            )));
        };
        if component.split_once('/').map(|(p, _)| p) != Some(package) {
            return Err(Problem::Refused(format!(
                "{url} resolves to {component}, not to {package}"
            )));
        }
        let mut start = vec!["activity", "start-activity"];
        start.extend(view);
        start.extend(["-f", "0x10000000", "-n", component]);
        let said = self.text("cmd", &start)?;
        match said.lines().find(|line| line.starts_with("Error")) {
            Some(error) => Err(Problem::Failed(format!(
                "{package} did not open {url}: {error}"
            ))),
            None => Ok(()),
        }
    }

    /// Starts `package`'s launcher activity as the launcher does: its task comes to the front as it was left, or
    /// starts. `fresh` clears the task first, so the app opens at its start screen, not on the page it was left on.
    fn launch(&mut self, package: &str, fresh: bool) -> Result<(), Problem> {
        let mut resolve = vec!["package", "resolve-activity", "--brief"];
        resolve.extend(MAIN);
        resolve.push(package);
        let said = self.text("cmd", &resolve)?;
        let Some(component) = said
            .lines()
            .map(str::trim)
            .rfind(|line| line.contains('/') && !line.contains(' '))
        else {
            let mut query = vec!["package", "query-activities", "--components"];
            query.extend(MAIN);
            let said = self.text("cmd", &query)?;
            let mut apps: Vec<&str> = said
                .lines()
                .filter_map(|line| Some(line.trim().split_once('/')?.0))
                .collect();
            apps.sort_unstable();
            apps.dedup();
            return Err(Problem::Refused(format!(
                "{package} is not installed, or has no app to launch. Those that can be: {}",
                apps.join(", ")
            )));
        };
        // What resolves must be the package's own: a launch never starts another app.
        if component.split_once('/').map(|(p, _)| p) != Some(package) {
            return Err(Problem::Refused(format!(
                "{package} resolves to {component}, not to itself"
            )));
        }
        // NEW_TASK and RESET_TASK_IF_NEEDED, as a launcher sends them; fresh, NEW_TASK and CLEAR_TASK.
        let flags = if fresh { "0x10008000" } else { "0x10200000" };
        let mut start = vec!["activity", "start-activity"];
        start.extend(MAIN);
        start.extend(["-f", flags, "-n", component]);
        let said = self.text("cmd", &start)?;
        match said.lines().find(|line| line.starts_with("Error")) {
            Some(error) => Err(Problem::Failed(format!("{package} did not start: {error}"))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Script;

    #[test]
    fn a_missing_injection_acknowledgement_never_replays_input() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests");
        let path = log.to_str().unwrap();
        for answer in ["exit 0", "echo garbage", "echo ready"] {
            let script =
                format!(r#"echo ready; read -r request; echo "$request" > "$1"; {answer}"#);
            let reader =
                crate::reader::Helper::program("/bin/sh", &["-c", &script, "reader", path]);
            let mut phone = Android::with_reader(Script::default(), Box::new(reader));
            let why = format!("{:?}", phone.act(&Act::Key(Key::Enter)).unwrap_err());
            assert!(why.contains("input may have been sent"), "{why}");
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                "key KEYCODE_ENTER\n"
            );
            assert!(phone.run.ran.is_empty());
            std::fs::remove_file(&log).unwrap();
        }
    }

    #[test]
    fn a_reader_that_cannot_start_leaves_input_to_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let reader = crate::reader::Helper::program(dir.path().join("missing"), &[]);
        let mut phone = Android::with_reader(Script::default(), Box::new(reader));
        phone.act(&Act::Key(Key::Enter)).unwrap();
        assert_eq!(phone.run.ran, ["cmd input keyevent KEYCODE_ENTER"]);
    }

    #[test]
    fn each_act_runs_the_tool_that_does_it() {
        let mut phone = Android::new(Script::default().answer(
                "cmd package resolve-activity",
                "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=true\ncom.android.settings/.Settings\n",
            ));
        for act in [
            Act::Tap { x: 10, y: 20 },
            Act::Swipe {
                from: (1, 2),
                to: (3, 4),
                ms: 300,
            },
            Act::Text("hi 5%s x".into()),
            Act::Key(Key::Back),
            Act::Launch {
                package: "com.android.settings".into(),
                fresh: false,
            },
        ] {
            phone.act(&act).unwrap();
        }
        assert_eq!(
            phone.run.ran,
            [
                "cmd input tap 10 20",
                "cmd input swipe 1 2 3 4 300",
                "cmd input text hi%s5%",
                "cmd input text s%sx",
                "cmd input keyevent KEYCODE_BACK",
                "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER com.android.settings",
                "cmd activity start-activity -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000 -n com.android.settings/.Settings",
            ]
        );
    }

    #[test]
    fn a_launch_of_an_app_that_is_not_there_or_does_not_start_fails() {
        let mut missing = Android::new(
            Script::default()
                .answer("cmd package resolve-activity", "No activity found\n")
                .answer(
                    "cmd package query-activities",
                    "org.example.b/.Main\norg.example.a/.One\norg.example.a/.Two\n",
                ),
        );
        let error = format!(
            "{:?}",
            missing
                .act(&Act::Launch {
                    package: "org.example".into(),
                    fresh: false,
                })
                .unwrap_err()
        );
        assert!(
            error.starts_with("Refused") && error.contains("can be: org.example.a, org.example.b"),
            "{error}"
        );
        let mut broken = Android::new(
            Script::default()
                .answer("cmd package resolve-activity", "org.example/.Main\n")
                .answer(
                    "cmd activity start-activity",
                    "Starting: Intent { cmp=org.example/.Main }\nError type 3\n",
                ),
        );
        let error = format!(
            "{:?}",
            broken
                .act(&Act::Launch {
                    package: "org.example".into(),
                    fresh: false,
                })
                .unwrap_err()
        );
        assert!(error.contains("did not start"), "{error}");
        // Another package's activity is never started in its name.
        let mut other = Android::new(
            Script::default().answer("cmd package resolve-activity", "org.other/.Main\n"),
        );
        let error = format!(
            "{:?}",
            other
                .act(&Act::Launch {
                    package: "org.example".into(),
                    fresh: false,
                })
                .unwrap_err()
        );
        assert!(error.contains("not to itself"), "{error}");
        assert!(!other.run.ran.iter().any(|r| r.contains("start-activity")));
    }

    #[test]
    fn uiautomator_that_cannot_settle_says_a_screenshot_still_works() {
        let mut phone = Android::new(Script::default().fail(
            "uiautomator",
            "uiautomator failed: ERROR: could not get idle state.",
        ));
        let error = phone.tree(false).unwrap_err();
        assert!(error.contains("A screenshot still works"), "{error}");
    }

    #[test]
    fn a_dump_killed_by_another_uiautomator_is_asked_for_once_more() {
        let mut phone = Android::new(
            Script::default().fail("uiautomator", "uiautomator failed (signal: 9 (SIGKILL)): "),
        );
        let error = phone.tree(false).unwrap_err();
        assert!(error.contains("SIGKILL"), "{error}");
        let dumps = phone
            .run
            .ran
            .iter()
            .filter(|l| l.starts_with("uiautomator"))
            .count();
        assert_eq!(dumps, 2, "once more, and no more");
    }

    #[test]
    fn keys_have_names_and_codes() {
        for name in Key::NAMES {
            let key = Key::named(name).unwrap();
            assert_eq!(key.name(), name);
            assert!(key.code().starts_with("KEYCODE_"));
        }
        assert_eq!(Key::named("menu"), None);
        assert!(Key::Back.leaves() && Key::Home.leaves() && !Key::Recents.leaves());
    }
}
