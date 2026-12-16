//! Fake devices for the tests: a script of canned answers, and a phone that moves between screens as it is worked.

use std::fmt::Write as _;

use crate::run::Run;

/// Answers each program by the first prefix of its command line that matches, and keeps what was run.
#[derive(Default)]
pub(crate) struct Script {
    answers: Vec<(&'static str, Result<Vec<u8>, String>)>,
    pub ran: Vec<String>,
    buf: Vec<u8>,
}

impl Script {
    pub(crate) fn answer(mut self, prefix: &'static str, out: &str) -> Script {
        self.answers.push((prefix, Ok(out.as_bytes().to_vec())));
        self
    }

    pub(crate) fn fail(mut self, prefix: &'static str, why: &str) -> Script {
        self.answers.push((prefix, Err(why.to_owned())));
        self
    }
}

impl Run for Script {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<&[u8], String> {
        let line = format!("{program} {}", args.join(" "))
            .trim_end()
            .to_owned();
        let answer = self
            .answers
            .iter()
            .find(|(prefix, _)| line.starts_with(prefix))
            .map(|(_, answer)| answer.clone());
        self.ran.push(line);
        match answer {
            Some(Ok(out)) => {
                self.buf = out;
                Ok(&self.buf)
            }
            Some(Err(why)) => Err(why),
            None => {
                self.buf.clear();
                Ok(&self.buf)
            }
        }
    }
}

/// One screen the fake phone can show.
#[derive(Clone, Debug)]
pub(crate) struct Screen {
    /// What `dumpsys window -a` says.
    pub window: String,
    /// What `uiautomator dump` says, or how it fails.
    pub xml: Result<String, String>,
    /// What `dumpsys activity top` says.
    pub top: String,
}

/// A window the window manager lists: its owner, its title, and whether it is visible.
pub(crate) type Listed<'a> = (&'a str, &'a str, bool);

/// `dumpsys window -a` as the parser reads it, cut down: the keyguard, the size, the focus and the app in front, and
/// the windows, numbered from 0.
pub(crate) fn dumpsys(
    focus: &str,
    activity: Option<(&str, u32)>,
    windows: &[Listed<'_>],
    locked: bool,
) -> String {
    let hash = |title: &str| {
        windows
            .iter()
            .position(|(_, t, _)| *t == title)
            .map_or_else(|| "ff".to_owned(), |at| format!("a{at}"))
    };
    let mut out = format!(
        "WINDOW MANAGER POLICY STATE (dumpsys window policy)\n    isKeyguardShowing={locked}\n\
         WINDOW MANAGER DISPLAY CONTENTS (dumpsys window displays)\n  Display: mDisplayId=0\n    \
         init=1440x3040 560dpi cur=1440x3040 app=1440x3040\n  mCurrentFocus=Window{{{} u0 {focus}}}\n",
        hash(focus)
    );
    match activity {
        Some((activity, task)) => {
            let _ = writeln!(
                out,
                "  mFocusedApp=ActivityRecord{{b2 u0 {activity} t{task}}}"
            );
        }
        None => out.push_str("  mFocusedApp=null\n"),
    }
    out.push_str("WINDOW MANAGER WINDOWS (dumpsys window windows)\n");
    for (at, (package, title, visible)) in windows.iter().enumerate() {
        let _ = writeln!(
            out,
            "  Window #{at} Window{{a{at} u0 {title}}}:\n    mDisplayId=0\n    \
             mOwnerUid=10{at:03} showForAllUsers=false package={package} appop=NONE\n    isVisible={visible}"
        );
    }
    out.push_str("---------------------------------------------------------------------\nWINDOW MANAGER TRACE\n");
    out
}

/// A phone in memory: it shows one of its screens, and moves to another when a command it knows is run.
pub(crate) struct Phone {
    pub screens: Vec<(&'static str, Screen)>,
    pub now: &'static str,
    /// A command line's prefix, the screen it applies on (`*` for any), and the screen it moves to.
    pub moves: Vec<(&'static str, &'static str, &'static str)>,
    /// Moved to by the next read of the elements, or the next capture: what changes while they run.
    pub after_tree: Option<&'static str>,
    pub after_capture: Option<&'static str>,
    pub settings: Vec<(&'static str, &'static str)>,
    pub home: &'static str,
    pub capture: Vec<u8>,
    /// The keyguard: whether the screen is awake, the lock screen shows, and it is secure. Wake and
    /// dismiss-keyguard change it as a phone does; a secure lock screen is never dismissed.
    pub lock: (bool, bool, bool),
    /// The screen a dismissed lock screen leaves behind, shown from the second window read after the dismissal:
    /// the lock screen's window keeps focus a moment after the keyguard says it is gone.
    pub unlocks_to: Option<(&'static str, u8)>,
    pub ran: Vec<String>,
    buf: Vec<u8>,
}

impl Phone {
    pub(crate) fn new(screens: Vec<(&'static str, Screen)>, now: &'static str) -> Phone {
        Phone {
            screens,
            now,
            moves: Vec::new(),
            after_tree: None,
            after_capture: None,
            settings: vec![("heads_up_notifications_enabled", "0"), ("zen_mode", "2")],
            home: "priority=0 preferredOrder=0 match=0x108000\ncom.android.launcher3/.uioverrides.QuickstepLauncher\n",
            capture: Vec::new(),
            lock: (true, false, false),
            unlocks_to: None,
            ran: Vec::new(),
            buf: Vec::new(),
        }
    }

    fn screen(&self) -> Screen {
        self.screens
            .iter()
            .find(|(name, _)| *name == self.now)
            .map_or_else(
                || panic!("no screen {}", self.now),
                |(_, screen)| screen.clone(),
            )
    }

    fn out(&mut self, text: &str) -> &[u8] {
        self.buf = text.as_bytes().to_vec();
        &self.buf
    }

    /// The commands run that act on the screen.
    pub(crate) fn acts(&self) -> Vec<&str> {
        self.ran
            .iter()
            .filter(|line| line.starts_with("cmd input") || line.starts_with("cmd activity"))
            .map(String::as_str)
            .collect()
    }
}

impl Run for Phone {
    fn run(&mut self, program: &str, args: &[&str]) -> Result<&[u8], String> {
        let line = format!("{program} {}", args.join(" "))
            .trim_end()
            .to_owned();
        self.ran.push(line.clone());
        let screen = self.screen();
        if line == "dumpsys window -a" {
            if let Some((next, reads)) = self.unlocks_to
                && !self.lock.1
            {
                if reads == 0 {
                    self.now = next;
                    self.unlocks_to = None;
                    let screen = self.screen();
                    return Ok(self.out(&screen.window));
                }
                self.unlocks_to = Some((next, reads - 1));
            }
            return Ok(self.out(&screen.window));
        }
        if line == "dumpsys window policy" {
            let (awake, showing, secure) = self.lock;
            let state = if awake {
                "INTERACTIVE_STATE_AWAKE"
            } else {
                "INTERACTIVE_STATE_SLEEP"
            };
            return Ok(self.out(&format!(
                "WINDOW MANAGER POLICY STATE (dumpsys window policy)\n    KeyguardServiceDelegate\n      \
                 showing={showing}\n      occluded=false\n      secure={secure}\n      \
                 interactiveState={state}\n      KeyguardStateMonitor\n        mSimSecure=false\n    \
                 Looper state:\n"
            )));
        }
        if line == "cmd input keyevent KEYCODE_WAKEUP" {
            self.lock.0 = true;
            return Ok(self.out(""));
        }
        if line == "cmd window dismiss-keyguard" {
            if self.lock.0 && !self.lock.2 {
                self.lock.1 = false;
            }
            return Ok(self.out(""));
        }
        if line == "dumpsys activity top" {
            return Ok(self.out(&screen.top));
        }
        if line.starts_with("uiautomator dump") {
            if let Some(next) = self.after_tree.take() {
                self.now = next;
            } else if let Some((_, _, to)) = self
                .moves
                .iter()
                .find(|(prefix, from, _)| line.starts_with(prefix) && *from == self.now)
            {
                self.now = to;
            }
            return match screen.xml {
                Ok(xml) => Ok(self.out(&xml)),
                Err(why) => Err(why),
            };
        }
        if line == "screencap" {
            if let Some(next) = self.after_capture.take() {
                self.now = next;
            }
            self.buf = self.capture.clone();
            return Ok(&self.buf);
        }
        if let Some(key) = line.strip_prefix("cmd settings get global ") {
            let value = self
                .settings
                .iter()
                .find(|(k, _)| *k == key)
                .map_or("null", |(_, v)| v);
            return Ok(self.out(&format!("{value}\n")));
        }
        if line.contains("android.intent.category.HOME") {
            let home = self.home;
            return Ok(self.out(home));
        }
        if line.starts_with("cmd package resolve-activity") {
            let package = line.rsplit(' ').next().unwrap_or_default().to_owned();
            return Ok(self.out(&format!("priority=0\n{package}/.Main\n")));
        }
        if let Some((_, _, to)) = self.moves.iter().find(|(prefix, from, _)| {
            line.starts_with(prefix) && (*from == "*" || *from == self.now)
        }) {
            self.now = to;
        }
        Ok(self.out(""))
    }
}
