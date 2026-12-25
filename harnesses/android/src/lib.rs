//! android-harness: the screen of an Android device, behind the harness contract (`harness-kit`'s `HARNESS.md`). It
//! runs on the device itself, as root or the shell user, and works the screen through the tools in `/system/bin`.
//!
//! `look` lists what is in front and its elements; `screenshot` gives a JPEG (a PNG without the fast reader); `tap`, `swipe`, `type`, `key` and
//! `launch` act and then look; `wait` watches until a text shows, goes, or the screen changes. Each action is a bounded
//! loop: act, observe, judge, stopping when another app comes in front or the policy refuses what is there. `steps`
//! runs a list of these commands, each as its own request, until one does not end done. `net` lists and shows
//! Chrome's traffic, recorded raw while Chrome is in front (`src/net.rs`). The
//! element table and the last observation live in the daemon, so ids from one look are tapped in the next request.
//! Coordinates are screen units: the pixels of a screenshot of the whole screen. A deny list of packages is the
//! startup policy, fixed by the caller's configuration when the daemon starts, and the guard enforces it on every
//! read and act.

#![forbid(unsafe_code)]

pub mod deflate;
pub mod device;
#[cfg(test)]
mod fake;
pub mod guard;
pub mod image;
pub mod net;
pub mod page;
pub mod reader;
pub mod run;
mod screen;
pub mod tree;
pub mod units;
pub mod window;

use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::{Duration, Instant};

use harness_kit::bounded::Outcome;
use harness_kit::reply::MEDIA_MAX;
use harness_kit::{
    ACTION_MAX_MS, Args, Bounds, Env, Field, Harness, Kind, Known, Media, Reason, Reply, Sessions,
    Spec, Trace, Verdict, bounded,
};
use serde::Serialize;
use serde_json::Value;

use crate::device::{Act, Android, Incomplete, Key, UNSETTLED};
use crate::guard::{Policy, Problem};
use crate::image::Frame;
use crate::run::{Run, System};
use crate::units::{MAX_EDGE, Rect, Units};
use crate::window::Window;

/// Most packages in the deny list, and the longest name.
const LIST_MAX: usize = 64;
const PACKAGE_MAX: usize = 255;
/// Longest address `launch` opens.
const URL_MAX: usize = 2048;
/// The longest path the policy's `light` may be.
const PATH_MAX: usize = 255;
/// Most elements one look lists, and about the most bytes of them.
const MAX_ELEMENTS: usize = 300;
const MAX_BYTES: usize = 16 * 1024;
/// How long an action waits for the screen to settle before it looks, by default and at most, in ms, when the fast
/// reader cannot wait for the screen to answer: a fixed pause.
const SETTLE_MS: u64 = 400;
const LAUNCH_SETTLE_MS: u64 = 1500;
const SETTLE_MAX_MS: u64 = 3000;
/// The most an action waits for the screen to answer it, through the fast reader, in ms; and a launch, for its app.
const ANSWER_MAX_MS: u64 = 1500;
const LAUNCH_ANSWER_MAX_MS: u64 = 3000;
/// The pause between the steps of one action, such as a tap and the text typed after it.
const BETWEEN: Duration = Duration::from_millis(300);
/// The most a step waits for the screen to answer the one before it, through the fast reader.
const BETWEEN_MAX: Duration = Duration::from_secs(1);
/// The longest one action may take.
const ACTION_MS: u64 = 60_000;
/// How long a wait lasts, by default and at most, in ms.
const WAIT_MS: u64 = 5000;
const WAIT_MAX_MS: u64 = 15_000;
/// The least pause between two views of a wait. Android tells nothing of a change to block on, so a wait views the
/// screen again and again until its deadline.
const SAMPLE: Duration = Duration::from_millis(250);
/// How long a wait with no text to wait for watches a screen that does not change before it calls it settled. Actions
/// already wait for their screen to answer, so such a wait mostly meets a settled one; a page still loading keeps
/// sending accessibility events, and is not quiet.
const STILL_MS: u64 = 1000;
/// What a wait with no target says when it ends on a settled screen.
const SETTLED: &str = "nothing changed; the screen is settled";
/// How long a page in Chrome that has loaded must stay the same before a wait for a text it does not show ends:
/// the page has said what it will, and only a scroll or a tap brings more.
const PAGE_STILL: Duration = Duration::from_millis(800);
const PAGE_STILL_SAYS: &str = "the page has loaded and stopped changing";
/// The most characters of the element tapped that a reply repeats.
const TAPPED_MAX: usize = 80;
/// The longest text typed, and the longest text waited for.
const TEXT_MAX: usize = 500;
const FIND_MAX: usize = 200;
const SWIPE_MS: u64 = 300;
const SWIPE_MAX_MS: u64 = 5000;
/// The most bytes `steps` keeps of what its looks and `net`s showed.
const STEPS_VIEWS_MAX: usize = 1 << 20;
/// Most steps one `steps` runs, and the longest it may take: a step that would start later is not run.
const STEPS_MAX: usize = 12;
/// `net`'s requests listed, and characters of a body shown, by default and at most.
const NET_LIST: u64 = 30;
const NET_LIST_MAX: u64 = 200;
const NET_BODY: u64 = 32 * 1024;
const NET_BODY_MAX: u64 = 1 << 20;
const STEPS_MS: u64 = 120_000;

/// Stable properties shared by focused fields and control containers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    package: String,
    class: String,
    id: String,
    bounds: Option<Rect>,
}

impl From<&tree::Node> for Identity {
    fn from(node: &tree::Node) -> Self {
        Self {
            package: node.package.clone(),
            class: node.class.clone(),
            id: node.id.clone(),
            bounds: Some(node.bounds),
        }
    }
}

/// An input method can move a field without changing focus. Only a
/// unique resource id lets us identify the field independently of bounds.
fn field_identity(field: &tree::Node, nodes: &[tree::Node]) -> Identity {
    let mut identity = Identity::from(field);
    if !field.id.is_empty()
        && nodes
            .iter()
            .filter(|n| !n.page && n.package == field.package && n.id == field.id)
            .count()
            == 1
    {
        identity.bounds = None;
    }
    identity
}

struct Focus {
    window: Window,
    field: Option<Identity>,
    unique_hint: Option<String>,
}

impl Focus {
    fn same_target(&self, after: &Self) -> bool {
        if !same_focus(&self.window, &after.window) {
            return false;
        }
        if self.field == after.field {
            return true;
        }
        // A unique hint can be reused by another field. Allow a small
        // vertical shift only while at least half the field still overlaps.
        let (Some(before), Some(now)) = (&self.field, &after.field) else {
            return false;
        };
        let (Some(a), Some(b)) = (before.bounds, now.bounds) else {
            return false;
        };
        self.unique_hint.is_some()
            && self.unique_hint == after.unique_hint
            && before.package == now.package
            && before.class == now.class
            && (a.x, a.width, a.height) == (b.x, b.width, b.height)
            && a.y.abs_diff(b.y) <= a.height / 2
    }
}

fn unique_hint(field: &tree::Node, nodes: &[tree::Node]) -> Option<String> {
    if !field.id.is_empty() || field.hint.trim().is_empty() {
        return None;
    }
    let mut matches = nodes.iter().filter(|n| !n.page && n.hint == field.hint);
    matches.next()?;
    matches.next().is_none().then(|| field.hint.clone())
}

#[derive(Default)]
enum Submission {
    #[default]
    None,
    // In a batch the next command is an Enter key.
    Capture,
    Pending(Box<Focus>),
}

/// Tree indices change when unrelated controls are inserted. Keep the
/// immediate container's identity instead of its position in a dump.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    node: tree::Node,
    label: String,
    container: Option<Identity>,
}

impl Target {
    fn new(control: &tree::Shown<'_>, nodes: &[tree::Node]) -> Self {
        let mut node = control.node.clone();
        let container = node
            .parent
            .take()
            .and_then(|index| nodes.get(index))
            .map(Identity::from);
        Self {
            node,
            label: control.label.clone(),
            container,
        }
    }
}

/// What one look listed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Table {
    /// One line per element: `e12 button "Install" @279,939 click`.
    lines: Vec<String>,
    /// Where element `e<i+1>` is centred, in pixels.
    centres: Vec<(u32, u32)>,
    /// The original, unshortened control and its displayed (possibly borrowed) label.
    targets: Vec<Target>,
    incomplete: Option<&'static str>,
    all: bool,
    left_out: usize,
    hash: u64,
    /// Window, task, geometry and visible overlays when the controls were read.
    window: Box<Window>,
    /// Whether the elements hold a web page's own, and whether Chrome showed its progress bar.
    page: bool,
    loading: bool,
}

impl Table {
    fn read(
        nodes: &[tree::Node],
        window: &Window,
        all: bool,
        incomplete: Option<&'static str>,
    ) -> Table {
        let units = Units::new(window.size);
        let shown = tree::shown(nodes, all, window.size);
        let written = tree::write(&shown, units, MAX_ELEMENTS, MAX_BYTES);
        let mut hasher = DefaultHasher::new();
        written.lines.hash(&mut hasher);
        let listed = &shown[..written.centres.len().min(shown.len())];
        Table {
            lines: written.lines.lines().map(str::to_owned).collect(),
            centres: written.centres,
            targets: listed.iter().map(|s| Target::new(s, nodes)).collect(),
            incomplete,
            all,
            left_out: written.left_out,
            hash: hasher.finish(),
            window: Box::new(window.clone()),
            page: nodes.iter().any(|n| n.page),
            loading: nodes.iter().any(|n| {
                n.id == "com.android.chrome:id/toolbar_progress_bar" && n.bounds.height > 0
            }),
        }
    }

    /// Index of the element in the original observation.
    fn index(&self, id: &str) -> Result<usize, String> {
        let index = id
            .strip_prefix('e')
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{id} is not an element id, such as e12"))?;
        self.targets
            .get(index - 1)
            .map(|_| index - 1)
            .ok_or_else(|| format!("the last look listed no element {id}; look again"))
    }

    /// Why a text it does not show may be on the screen all the same, if it may.
    fn unseen(&self) -> Option<&'static str> {
        if self.left_out > 0 {
            return Some("the listing is incomplete, some elements left out");
        }
        self.incomplete
    }

    fn shows(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.targets.iter().any(|Target { node, label, .. }| {
            [label, &node.text, &node.description, &node.hint]
                .iter()
                .any(|s| s.to_lowercase().contains(&text))
        })
    }

    /// The element showing `text` (case ignored), and where it is: one whose label, text, description or hint is
    /// the whole of it, else one that holds it; of several, the one that can be acted on. None, or several still,
    /// is refused: which to tap is the caller's to say.
    fn find(&self, text: &str) -> Result<usize, String> {
        let lower = text.to_lowercase();
        let named = |i: usize| {
            let Target { node, label, .. } = &self.targets[i];
            [label, &node.text, &node.description, &node.hint].into_iter()
        };
        let matching = |hit: &dyn Fn(&str) -> bool| -> Vec<usize> {
            (0..self.targets.len())
                .filter(|&i| named(i).any(|name| hit(&name.to_lowercase())))
                .collect()
        };
        let mut hits = matching(&|name| name == lower);
        if hits.is_empty() {
            hits = matching(&|name| name.contains(&lower));
        }
        if hits.len() > 1 {
            let acting: Vec<usize> = hits
                .iter()
                .copied()
                .filter(|&i| tree::actionable(&self.targets[i].node))
                .collect();
            if acting.len() == 1 {
                hits = acting;
            }
        }
        match hits.as_slice() {
            [i] => Ok(*i),
            [] => {
                let part = self
                    .unseen()
                    .map(|why| format!(" (not all of the screen was read: {why})"))
                    .unwrap_or_default();
                Err(format!(
                    "no element listed shows {text:?}{part}: scroll, or wait for it"
                ))
            }
            many => {
                let ids: Vec<String> = many.iter().map(|i| format!("e{}", i + 1)).collect();
                Err(format!(
                    "{} elements show {text:?} ({}): tap one by element",
                    many.len(),
                    ids.join(", ")
                ))
            }
        }
    }
}

/// A keyboard may appear between a tap and typing, but the input target must stay put.
fn same_focus(before: &Window, after: &Window) -> bool {
    before.focus == after.focus
        && before.focus_package == after.focus_package
        && before.activity == after.activity
        && before.task == after.task
        && before.size == after.size
        && before.locked == after.locked
        && before.unreadable == after.unreadable
}

/// What a view saw, to tell whether the next one changed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Signature {
    /// The window in focus, the app in front and the visible packages.
    front: String,
    /// A hash of the elements, as last listed.
    elements: Option<u64>,
}

impl Signature {
    fn of(obs: &Obs, carried: Option<u64>) -> Signature {
        let w = &obs.window;
        Signature {
            front: format!("{:?}|{:?}|{}", w.focus, w.activity, w.visible.join(",")),
            elements: match &obs.look {
                Look::Read(table) => Some(table.hash),
                _ => carried,
            },
        }
    }

    /// Whether `self` differs from `before`: in what is in front, or in the elements when both listed them.
    fn changed_from(&self, before: &Signature) -> bool {
        self.front != before.front
            || matches!((self.elements, before.elements), (Some(now), Some(then)) if now != then)
    }
}

/// What came of reading the elements in one observation.
#[derive(Clone, Debug)]
enum Look {
    /// Not asked for.
    Skipped,
    Read(Table),
    Refused(String),
    Failed(String),
}

/// One observation: what is in front, and the elements when they were read.
#[derive(Clone, Debug)]
struct Obs {
    window: Window,
    look: Look,
    took: Duration,
}

/// The app in front, as `package/.Activity`, or the package alone.
fn foreground(window: &Window) -> Option<String> {
    window
        .activity
        .clone()
        .or_else(|| window.package().map(str::to_owned))
}

/// One step of an action.
#[derive(Clone, Debug)]
enum Step {
    Do(Act),
    /// A tap on an element of the last look.
    Element(String),
    /// A tap on the element of the last look that shows this text.
    Showing(String),
    /// A tap at a point in screen units.
    At(u32, u32),
    /// A swipe between points in screen units.
    Swipe((u32, u32), (u32, u32), u32),
    /// Nothing: the next observation is all.
    Idle,
}

/// Which app coming in front an action expects, rather than stopping at.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Expect {
    Same,
    Package(String),
    Any,
}

/// How the loop judges a change.
#[derive(Clone, Debug)]
enum Mode {
    /// An action: stops when an app it does not expect comes in front.
    Act(Expect),
    /// A wait: with no target, stops when the screen differs from the baseline, or when it has stayed the same and
    /// quiet for [`STILL_MS`].
    Wait {
        target: bool,
        baseline: Option<Signature>,
        /// When the wait began.
        since: Instant,
        /// Whether the screen went quiet, as the fast reader last said; `None` when it was not asked.
        quiet: Option<bool>,
        /// It waits for a text to go, which a page that has loaded and stopped changing may still do.
        gone: bool,
        /// For a wait for a text: since when a page in Chrome has loaded and listed the same elements, with their hash.
        still: Option<(u64, Instant)>,
    },
}

/// How an action waits after acting, before it looks.
#[derive(Clone, Copy, Debug)]
enum Settle {
    /// The caller's own pause.
    Fixed(Duration),
    /// Until the screen answers, at most `max`; `pause` when the fast reader cannot tell.
    Answer { pause: Duration, max: Duration },
}

impl Settle {
    const NONE: Settle = Settle::Fixed(Duration::ZERO);
}

/// The device as the bounded loop drives it.
struct Session<'a, R: Run> {
    device: &'a mut Android<R>,
    policy: &'a Policy,
    /// The elements the caller last saw, for a step that taps one.
    table: Option<&'a Table>,
    mode: Mode,
    look: bool,
    all: bool,
    settle: Settle,
    steps: usize,
    done: usize,
    acted: bool,
    /// The element tapped, as listed but for its id and place.
    tapped: Option<String>,
    /// The bounded kit carries String errors. Preserve a typed stop reason alongside it.
    stopped: Option<Reason>,
    submission: Submission,
    last: Option<Obs>,
    /// The elements' hash as last listed before this action, carried into views that do not list them.
    carried: Option<u64>,
}

impl<R: Run> Session<'_, R> {
    fn units(&self) -> Result<Units, String> {
        self.last
            .as_ref()
            .map(|obs| Units::new(obs.window.size))
            .ok_or_else(|| "the screen's size is not known".to_owned())
    }

    fn describe(act: &Act, units: Units) -> String {
        let at = |p: (u32, u32)| {
            let (x, y) = units.from_native(p);
            format!("{x},{y}")
        };
        match act {
            Act::Tap { x, y } => format!("tap {}", at((*x, *y))),
            Act::Swipe { from, to, ms } => format!("swipe {} to {} in {ms} ms", at(*from), at(*to)),
            Act::Text(text) => format!("type {} characters", text.len()),
            Act::Key(key) => format!("key {}", key.name()),
            Act::Launch { package, .. } => format!("launch {package}"),
            Act::Open { package, .. } => format!("open an address in {package}"),
        }
    }
}

impl<R: Run> Session<'_, R> {
    fn stop(&mut self, reason: Reason, detail: impl Into<String>) -> String {
        self.stopped = Some(reason);
        detail.into()
    }

    fn read_look(&mut self, window: &Window) -> Look {
        match self.policy.tree(self.device, self.all, window) {
            Ok(nodes) => Look::Read(Table::read(
                &nodes,
                window,
                self.all,
                self.device.incomplete.map(Incomplete::detail),
            )),
            Err(Problem::Refused(why)) => Look::Refused(why),
            Err(Problem::Failed(why)) => Look::Failed(why),
        }
    }

    /// An IME or the application can move focus without changing the window.
    /// A field's text and hint may change as a result of typing.
    fn focus(&mut self) -> Result<Focus, String> {
        let Some(window) = self.last.as_ref().map(|obs| &obs.window) else {
            return Err(self.stale());
        };
        let nodes = match self.policy.tree(self.device, false, window) {
            Ok(nodes) => nodes,
            Err(Problem::Refused(why)) => return Err(self.stop(Reason::Refused, why)),
            Err(Problem::Failed(why)) => {
                return Err(self.stop(Reason::Changed, format!("Cannot verify focus: {why}")));
            }
        };
        let mut focused = nodes.iter().filter(|n| !n.page && n.flags.focused);
        let node = focused.next();
        let field = node.map(|n| field_identity(n, &nodes));
        let unique_hint = node.and_then(|n| unique_hint(n, &nodes));
        let now = match self.device.window() {
            Ok(now) => now,
            Err(why) => {
                return Err(self.stop(Reason::Changed, format!("Cannot verify focus: {why}")));
            }
        };
        if let Err(Problem::Refused(why)) = self.policy.may_act(&now) {
            return Err(self.stop(Reason::Refused, why));
        }
        if self.device.incomplete == Some(Incomplete::Tree)
            || focused.next().is_some()
            || !same_focus(window, &now)
        {
            return Err(self.stop(
                Reason::Changed,
                "Input focus changed or is ambiguous. Remaining input withheld.",
            ));
        }
        Ok(Focus {
            window: now,
            field,
            unique_hint,
        })
    }

    fn check_submission(&mut self, act: &Act) -> Result<(), String> {
        match act {
            Act::Text(_)
                if self.done + 1 < self.steps || matches!(self.submission, Submission::Capture) =>
            {
                self.submission = Submission::Pending(Box::new(self.focus()?));
            }
            Act::Key(Key::Enter) => {
                if let Submission::Pending(before) = std::mem::take(&mut self.submission) {
                    let after = self.focus()?;
                    if !before.same_target(&after) {
                        return Err(self.stop(
                            Reason::Changed,
                            "Focus changed after typing. Return withheld.",
                        ));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The screen's units, when `point` is on it: a point past it is likely in pixels.
    fn on_screen(&mut self, (x, y): (u32, u32)) -> Result<Units, String> {
        let units = self.units()?;
        let (width, height) = units.size();
        if x > width || y > height {
            return Err(self.stop(
                Reason::Refused,
                format!("{x},{y} is off the screen, which is {width}x{height} in screen units"),
            ));
        }
        Ok(units)
    }

    fn stale(&mut self) -> String {
        self.stop(
            Reason::Changed,
            "The observed control changed. No input sent.",
        )
    }

    // Resolve eN in the old listing. A new eN can identify a different control. A text the old listing shows must
    // still resolve uniquely to the same target; one it does not show is looked for in the screen as it is now.
    fn listed(&mut self, step: &Step) -> Result<(u32, u32), String> {
        let index = match (step, self.table) {
            (Step::Element(id), Some(old)) => Some(
                old.index(id)
                    .map_err(|why| self.stop(Reason::Refused, why))?,
            ),
            (Step::Element(_), None) => {
                return Err(self.stop(
                    Reason::Refused,
                    "no elements are listed since the screen was last acted on: look first",
                ));
            }
            (Step::Showing(text), Some(old)) => old.find(text).ok(),
            (Step::Showing(_), None) => None,
            _ => return Err("expected a named control".into()),
        };
        let all = self.table.is_some_and(|old| old.all);
        let Some(window) = self.last.as_ref().map(|obs| &obs.window) else {
            return Err(self.stale());
        };
        let old = index.and(self.table);
        if old.is_some_and(|old| window != old.window.as_ref()) {
            return Err(self.stale());
        }
        let nodes = match self.policy.tree(self.device, all, window) {
            Ok(nodes) => nodes,
            Err(Problem::Refused(why)) => return Err(self.stop(Reason::Refused, why)),
            Err(Problem::Failed(why)) => {
                return Err(self.stop(Reason::Refused, format!("Cannot verify target: {why}")));
            }
        };
        let fresh = Table::read(
            &nodes,
            window,
            all,
            self.device.incomplete.map(Incomplete::detail),
        );
        let found = match step {
            Step::Showing(text) => Some(fresh.find(text)),
            _ => None,
        };
        let at = if let (Some(index), Some(old)) = (index, old) {
            let target = &old.targets[index];
            let mut hits = (0..fresh.targets.len()).filter(|&i| fresh.targets[i] == *target);
            match (hits.next(), hits.next(), found) {
                (Some(at), None, None) => at,
                (Some(at), None, Some(Ok(named))) if at == named => at,
                _ => return Err(self.stale()),
            }
        } else {
            match found {
                Some(Ok(at)) => at,
                Some(Err(why)) => {
                    // The ids it may name are those of the listing the caller has only when the two are the same.
                    let same = self.table.is_some_and(|old| old.hash == fresh.hash);
                    let reason = if same {
                        Reason::Refused
                    } else {
                        Reason::Changed
                    };
                    return Err(self.stop(reason, why));
                }
                None => return Err(self.stale()),
            }
        };
        if fresh.targets[at].node.flags.disabled {
            return Err(self.stop(Reason::Refused, "The control is disabled"));
        }
        if &self.device.window()? != window {
            return Err(self.stale());
        }
        let line = &fresh.lines[at];
        let line = line.split_once(' ').map_or("", |(_, line)| line);
        let line = line.rsplit_once(" @").map_or(line, |(line, _)| line);
        self.tapped = Some(match line.char_indices().nth(TAPPED_MAX) {
            Some((cut, _)) => format!("{}…", &line[..cut]),
            None => line.to_owned(),
        });
        Ok(fresh.centres[at])
    }
}

impl<R: Run> Env for Session<'_, R> {
    type Obs = Obs;
    type Action = Step;

    fn observe(&mut self, trace: &mut Trace, until: Instant) -> Result<Obs, String> {
        let last_step = self.done == self.steps;
        if self.acted {
            self.acted = false;
            let left = until.saturating_duration_since(Instant::now());
            let (pause, answer) = match (last_step, self.settle) {
                (true, Settle::Fixed(pause)) => (pause, None),
                (true, Settle::Answer { pause, max }) => (pause, Some(max)),
                (false, Settle::Fixed(_)) => (BETWEEN, None),
                (false, Settle::Answer { .. }) => (BETWEEN, Some(BETWEEN_MAX)),
            };
            // A launch waits for its app to be in front too.
            let package = match (&self.mode, last_step) {
                (Mode::Act(Expect::Package(package)), true) => Some(package.as_str()),
                _ => None,
            };
            let started = Instant::now();
            let answered = answer.and_then(|max| {
                let ms = u64::try_from(max.min(left).as_millis()).unwrap_or(u64::MAX);
                self.device.settle(ms, package)
            });
            match answered {
                Some(settled) => trace.push(
                    "settle",
                    &format!(
                        "{} in {} ms",
                        if settled {
                            "answered"
                        } else {
                            "still changing"
                        },
                        started.elapsed().as_millis()
                    ),
                ),
                None => std::thread::sleep(pause.min(left)),
            }
        } else if let (Mode::Wait { target, .. }, Some(last)) = (&self.mode, &self.last) {
            let left = until.saturating_duration_since(Instant::now());
            // Another view would end past the deadline if it took as long as the last: the wait ends with that one.
            if left < last.took {
                std::thread::sleep(left);
                trace.push("view", "no time is left for another view");
                return Ok(last.clone());
            }
            let spare = left.saturating_sub(last.took);
            // With no text to wait for, the fast reader waits for the screen to go quiet, rather than a fixed pause.
            let quiet = if *target {
                None
            } else {
                let started = Instant::now();
                let max = u64::try_from(spare.as_millis()).unwrap_or(u64::MAX);
                let quiet = self.device.quiet(STILL_MS, max);
                if let Some(quiet) = quiet {
                    let ms = started.elapsed().as_millis();
                    let said = if quiet {
                        format!("quiet in {ms} ms")
                    } else {
                        format!("still changing after {ms} ms")
                    };
                    trace.push("quiet", &said);
                }
                quiet
            };
            match quiet {
                Some(_) => {}
                None => std::thread::sleep(SAMPLE.min(spare)),
            }
            if let Mode::Wait { quiet: was, .. } = &mut self.mode {
                *was = quiet;
            }
        }
        let started = Instant::now();
        let window = self.device.window()?;
        let look = if self.look && last_step {
            self.read_look(&window)
        } else {
            Look::Skipped
        };
        let obs = Obs {
            window,
            look,
            took: started.elapsed(),
        };
        let ms = obs.took.as_millis();
        match &obs.look {
            // A wait's views that show what the one before did are not told.
            Look::Read(table) if !matches!(&self.last, Some(Obs { look: Look::Read(last), .. }) if last.hash == table.hash) =>
            {
                trace.push(
                    "look",
                    &format!("{} elements in {ms} ms", table.lines.len()),
                );
            }
            Look::Refused(why) => trace.push("refused", why),
            Look::Failed(why) => trace.push("look failed", why),
            Look::Read(_) | Look::Skipped => {}
        }
        if let Mode::Wait { baseline, .. } = &mut self.mode
            && baseline.is_none()
        {
            *baseline = Some(Signature::of(&obs, self.carried));
        }
        self.last = Some(obs.clone());
        Ok(obs)
    }

    fn act(&mut self, step: Step, trace: &mut Trace) -> Result<(), String> {
        let act = match step {
            Step::Idle => return Ok(()),
            Step::Do(act) => act,
            Step::Element(_) | Step::Showing(_) => {
                let (x, y) = self.listed(&step)?;
                Act::Tap { x, y }
            }
            Step::At(x, y) => {
                let (x, y) = self.on_screen((x, y))?.to_native((x, y));
                Act::Tap { x, y }
            }
            Step::Swipe(from, to, ms) => {
                self.on_screen(from)?;
                let units = self.on_screen(to)?;
                Act::Swipe {
                    from: units.to_native(from),
                    to: units.to_native(to),
                    ms,
                }
            }
        };
        self.check_submission(&act)?;
        // What is in front was read by the view just before this step, with nothing done since.
        let seen = self.last.as_ref().map(|obs| &obs.window);
        match self.policy.act(self.device, &act, seen) {
            Ok(()) => {}
            Err(Problem::Refused(why)) => return Err(self.stop(Reason::Refused, why)),
            Err(Problem::Failed(why)) => return Err(why),
        }
        self.done += 1;
        self.acted = true;
        let units = self.units()?;
        trace.push("act", &Self::describe(&act, units));
        Ok(())
    }

    fn judge(&mut self, before: &Obs, after: &Obs, trace: &mut Trace) -> Verdict {
        if let Look::Refused(why) = &after.look {
            return Verdict::Stop(Reason::Guard, why.clone());
        }
        let (was, now) = (foreground(&before.window), foreground(&after.window));
        if was != now {
            trace.push("front", now.as_deref().unwrap_or("nothing"));
        }
        // A text not on a page that has loaded and stays the same will not come by waiting.
        if let Mode::Wait {
            target: true,
            gone: false,
            still,
            ..
        } = &mut self.mode
        {
            match &after.look {
                Look::Read(table)
                    if page::readable(&after.window) && table.page && !table.loading =>
                {
                    match still {
                        Some((hash, at)) if *hash == table.hash => {
                            if at.elapsed() >= PAGE_STILL {
                                return Verdict::Stop(Reason::Bound, PAGE_STILL_SAYS.to_owned());
                            }
                        }
                        _ => *still = Some((table.hash, Instant::now())),
                    }
                }
                _ => *still = None,
            }
        }
        // What came in front may not be worked: the steps left are not taken.
        if let Err(Problem::Refused(why)) = self.policy.may_act(&after.window) {
            let why = match self.steps - self.done {
                0 => why,
                _ => format!("after {} of {} steps ran: {why}", self.done, self.steps),
            };
            return Verdict::Stop(Reason::Guard, why);
        }
        match &self.mode {
            Mode::Act(expect) => {
                if after.window.shade() && !before.window.shade() {
                    return Verdict::Stop(
                        Reason::Changed,
                        "the notification shade or lock screen came in front".to_owned(),
                    );
                }
                let (was, now) = (before.window.package(), after.window.package());
                if let Expect::Package(package) = expect
                    && now != Some(package.as_str())
                    && was == now
                {
                    return Verdict::Stop(
                        Reason::Bound,
                        format!("Launch submitted. {package} was not observed in front."),
                    );
                }
                if self.done < self.steps && !same_focus(&before.window, &after.window) {
                    return Verdict::Stop(
                        Reason::Changed,
                        format!(
                            "Focus changed after {} of {} steps ran. Remaining input withheld.",
                            self.done, self.steps
                        ),
                    );
                }
                let expected = match expect {
                    Expect::Same => false,
                    Expect::Any => true,
                    Expect::Package(package) => now == Some(package.as_str()),
                };
                if was != now && !expected {
                    return Verdict::Stop(
                        Reason::Changed,
                        format!(
                            "{} is in front now, not {}",
                            now.unwrap_or("nothing"),
                            was.unwrap_or("nothing")
                        ),
                    );
                }
                Verdict::Same
            }
            Mode::Wait {
                target: false,
                baseline: Some(baseline),
                ..
            } if Signature::of(after, self.carried).changed_from(baseline) => {
                Verdict::Stop(Reason::Changed, "the screen changed".to_owned())
            }
            // The same screen, quiet as the fast reader tells, or unchanged for a while as the views tell without it.
            Mode::Wait {
                target: false,
                since,
                quiet,
                ..
            } if *quiet == Some(true)
                || (quiet.is_none() && since.elapsed() >= Duration::from_millis(STILL_MS)) =>
            {
                Verdict::Stop(Reason::Done, SETTLED.to_owned())
            }
            Mode::Wait { .. } => Verdict::Same,
        }
    }
}

/// How one action runs.
struct Setup {
    mode: Mode,
    look: bool,
    all: bool,
    settle: Settle,
    /// How many steps it takes; a wait takes as many as fit in its time.
    steps: Option<usize>,
    deadline: Instant,
    /// Whether the action is a read, whose elements failing to be read is its failure.
    reads: bool,
}

/// What a reply's facts hold.
#[derive(Serialize)]
struct Facts<'a> {
    /// The app in front, as `package/.Activity`.
    foreground: &'a Known<String>,
    /// The window in focus, when it is not an app's: `NotificationShade`, say.
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<&'a str>,
    locked: bool,
    /// The screen's size in screen units.
    screen: Option<(u32, u32)>,
    /// Whether this view differs from the one before.
    changed: bool,
    /// How many elements have ids that can be used, listed now or by an earlier request.
    elements: Known<usize>,
    #[serde(skip_serializing_if = "is_zero")]
    left_out: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    look_failed: Option<&'a str>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The screen of the device, and what the harness knows of it.
pub struct Phone<R: Run = System> {
    device: Android<R>,
    /// The policy's deny list.
    pub policy: Policy,
    started: Instant,
    foreground: Known<String>,
    /// What was in front at the last view.
    window: Option<Window>,
    elements: Known<Table>,
    last: Option<Signature>,
    frame: Frame,
    /// The policy's `wake`: wake the screen and take a lock screen that is not secure away before a command.
    pub wake: bool,
    /// The policy's `dark`: keep the physical panel off before a command, unless the `light` file is there.
    pub dark: bool,
    /// The policy's `light`: a file whose presence keeps the panel lit despite `dark`.
    pub light: Option<std::path::PathBuf>,
    /// The panel was lit for the light file, and has not been turned off since.
    lit: bool,
    screen: Option<screen::Screen>,
    submission: Submission,
    reader_dir: std::path::PathBuf,
    /// Chrome's traffic, recorded while Chrome is in front, for `net`.
    pub net: Option<net::Net>,
}

/// What a step of `steps` may be: the commands that read or work the screen, and `net`.
const STEP_COMMANDS: [&str; 9] = [
    "look",
    "screenshot",
    "tap",
    "swipe",
    "type",
    "key",
    "launch",
    "wait",
    "net",
];
/// How long waking and unlocking may take before the command is given up.
const WAKE_MS: u64 = 2500;
const WAKE_POLL_MS: u64 = 150;
const SECURE: &str = "the device is locked with a PIN, pattern or password; unlock it by hand";

/// Why the screen was not woken: a secure lock screen, refused untouched, or a tool that failed.
enum Unwoken {
    Secure,
    Failed(String),
}

impl<R: Run> Phone<R> {
    /// The screen of a device whose tools `run` runs.
    pub fn with(run: R) -> Phone<R> {
        Phone {
            device: Android::new(run),
            policy: Policy::default(),
            started: Instant::now(),
            foreground: Known::Unknown,
            window: None,
            elements: Known::Unknown,
            last: None,
            frame: Frame::default(),
            wake: false,
            dark: false,
            light: None,
            lit: false,
            screen: None,
            submission: Submission::None,
            reader_dir: std::path::PathBuf::new(),
            net: None,
        }
    }

    fn at(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// What was seen by an earlier request is remembered by this one.
    fn age(&mut self) {
        self.foreground = std::mem::take(&mut self.foreground).aged();
        self.elements = std::mem::take(&mut self.elements).aged();
    }

    /// Runs one command. `Harness::handle` for the device the harness runs on.
    pub fn command(&mut self, command: &str, args: &Args) -> Reply {
        self.submission = Submission::None;
        if command == "steps" {
            let reply = self.steps(args);
            self.submission = Submission::None;
            return reply;
        }
        self.single(command, args)
    }

    fn single(&mut self, command: &str, args: &Args) -> Reply {
        if args.text("element").is_some()
            && self.elements.value().is_none()
            && self
                .screen
                .as_ref()
                .is_some_and(screen::Screen::release_after_request)
        {
            return Reply::refused(
                "With screen_idle_ms=0, element ids expire after every request. Tap by text, or set a positive idle time.",
            );
        }
        // Reads only what the recorder kept: nothing on the screen is read or worked.
        if command == "net" {
            return self.net(args);
        }
        self.age();
        let policy = self.policy.clone();
        // A launch the policy refuses is refused before the screen is woken for it: nothing is pressed.
        if command == "launch"
            && let Some(why) = args.text("package").and_then(|p| policy.launch_refused(p))
        {
            return Reply::refused(why);
        }
        let mut woken = Trace::new();
        let woke = if self.wake {
            match self.wake_up(&mut woken) {
                Ok(woke) => woke,
                Err(Unwoken::Secure) => return Reply::refused(SECURE).trace(woken),
                Err(Unwoken::Failed(why)) => return Reply::error(why).trace(woken),
            }
        } else {
            false
        };
        if self.dark {
            self.keep_dark(woke, &mut woken);
        }
        let mut reply = self.run_command(command, &policy, args);
        if woke {
            reply
                .facts
                .insert("woke".to_owned(), serde_json::Value::Bool(true));
        }
        if !woken.events().is_empty() {
            let mut events = woken.events().to_vec();
            events.append(&mut reply.trace);
            reply.trace = events;
        }
        reply
    }

    /// With the policy's `dark`: before a command that reads or works the screen, the physical panel is turned
    /// off, which a wake or a press of the power button had lit; the screen still draws, so the command works as
    /// on a lit one. A panel the owner lit by hand stays lit until then. While the `light` file is there the panel
    /// is lit instead, once. The command goes on whatever the panel does.
    fn keep_dark(&mut self, woke: bool, trace: &mut Trace) {
        if self.light.as_deref().is_some_and(std::path::Path::exists) {
            if !self.lit {
                match self.device.panel(true) {
                    Ok(()) => {
                        self.lit = true;
                        trace.push("panel", "the light file is there: the panel is lit");
                    }
                    Err(why) => trace.push("panel failed", &why),
                }
            }
            return;
        }
        self.lit = false;
        match self.device.panel(false) {
            Ok(()) if woke => trace.push("panel", "the panel is off; the screen still draws"),
            Ok(()) => {}
            Err(why) => trace.push("panel failed", &why),
        }
    }

    /// With the policy's `dark`, as the daemon starts: the panel is turned off once, unless the `light` file is
    /// there, so a boot (which lights it) does not leave it lit until the first command. The daemon starts whatever
    /// the panel does; a failure is said, not returned.
    pub fn start_dark(&mut self) -> Option<String> {
        if !self.dark || self.light.as_deref().is_some_and(std::path::Path::exists) {
            return None;
        }
        self.device.panel(false).err()
    }

    /// With the policy's `wake`: a screen that is off, dozing or behind a lock screen that is not secure is woken
    /// and the lock screen taken away, within `WAKE_MS`. A secure lock screen is refused before anything is
    /// pressed: its credential is the owner's to give. `Ok(true)` when it woke the screen.
    fn wake_up(&mut self, trace: &mut Trace) -> Result<bool, Unwoken> {
        let lock = self.device.lock().map_err(Unwoken::Failed)?;
        if lock.awake && !lock.showing {
            return Ok(false);
        }
        if lock.secure {
            return Err(Unwoken::Secure);
        }
        if !lock.awake {
            self.device.wake().map_err(Unwoken::Failed)?;
            trace.push("wake", "the screen was off: pressed wake");
        }
        let deadline = Instant::now() + Duration::from_millis(WAKE_MS);
        let mut dismissed = false;
        loop {
            let now = self.device.lock().map_err(Unwoken::Failed)?;
            if now.secure && now.showing {
                return Err(Unwoken::Secure);
            }
            if now.awake && !now.showing {
                // The keyguard says it is gone a moment before its window gives up focus: wait that out too, or
                // the command meets the lock screen's window on its way out.
                if self.shade_focused().map_err(Unwoken::Failed)? && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(WAKE_POLL_MS));
                    continue;
                }
                trace.push("woke", "the screen is on and unlocked");
                return Ok(true);
            }
            if now.awake && now.showing && !dismissed {
                self.device.dismiss_keyguard().map_err(Unwoken::Failed)?;
                trace.push("unlock", "the lock screen is not secure: dismissed it");
                dismissed = true;
            }
            if Instant::now() >= deadline {
                return Err(Unwoken::Failed(format!(
                    "woke the screen, but it is still {} after {WAKE_MS} ms",
                    if now.awake { "locked" } else { "off" }
                )));
            }
            // The keyguard has nothing to block on: it is read again, a bounded number of times.
            std::thread::sleep(Duration::from_millis(WAKE_POLL_MS));
        }
    }

    /// Whether the notification shade, which the lock screen is drawn in, still has focus.
    fn shade_focused(&mut self) -> Result<bool, String> {
        Ok(self.device.window()?.focus.as_deref() == Some("NotificationShade"))
    }

    fn run_command(&mut self, command: &str, policy: &Policy, args: &Args) -> Reply {
        match command {
            "look" => self.look(policy, args),
            "screenshot" => self.screenshot(policy, args),
            "tap" => self.tap(policy, args),
            "swipe" => self.swipe(policy, args),
            "type" => self.type_text(policy, args),
            "key" => self.key(policy, args),
            "launch" => self.launch(policy, args),
            "wait" => self.wait(policy, args),
            other => Reply::refused(format!("no command {other:?}")),
        }
    }

    /// Tells the recorder what was last seen: Chrome in front and readable keeps it on.
    fn saw(&self) {
        if let (Some(net), Some(window)) = (&self.net, &self.window) {
            net.saw(page::readable(window) && self.policy.may_act(window).is_ok());
        }
    }

    /// `net`: the requests the recorder kept, or one of them in full.
    fn net(&mut self, args: &Args) -> Reply {
        if let Some(why) = self.policy.launch_refused(page::CHROME) {
            return Reply::refused(format!("Chrome's traffic is not read: {why}"));
        }
        let Some(net) = self.net.as_ref() else {
            return Reply::refused("Chrome's traffic is not recorded here");
        };
        let (state, under_way) = (net.state(), net.under_way());
        let now = net::now();
        let mut store = net.store();
        if let Some(id) = args.int("id") {
            let record = match store.get(id) {
                Ok(record) => record,
                Err(why) => return Reply::refused(why),
            };
            let from = usize::try_from(args.int("from").unwrap_or(0)).unwrap_or(usize::MAX);
            let most = usize::try_from(args.int("bytes").unwrap_or(NET_BODY)).unwrap_or(usize::MAX);
            let (view, truncated) = net::show(&record, from, most, now);
            let facts = serde_json::json!({"id": id, "truncated": truncated, "recording": state});
            return Reply::new(Reason::Done, format!("n{id} in full"))
                .view(view)
                .facts(&facts);
        }
        let kept = match store.list() {
            Ok(kept) => kept,
            Err(why) => return Reply::error(format!("the recorded traffic cannot be read: {why}")),
        };
        let has = args.text("url_has").map(str::to_lowercase);
        let since = args.int("since_ms");
        let matching: Vec<&net::Summary> = kept
            .iter()
            .filter(|s| {
                has.as_ref()
                    .is_none_or(|h| s.url.to_lowercase().contains(h))
            })
            .filter(|s| since.is_none_or(|ms| now.saturating_sub(s.at) <= ms))
            .collect();
        let limit = usize::try_from(args.int("limit").unwrap_or(NET_LIST)).unwrap_or(usize::MAX);
        let shown = &matching[matching.len().saturating_sub(limit)..];
        let view: Vec<String> = shown.iter().map(|s| net::line(s, now)).collect();
        let facts = serde_json::json!({"listed": shown.len(), "matching": matching.len(), "kept": kept.len(),
            "under_way": under_way, "recording": state});
        let more = match under_way {
            0 => String::new(),
            n => format!("; {n} not ended yet"),
        };
        Reply::new(
            Reason::Done,
            format!("{} of {} requests kept{more}", shown.len(), kept.len()),
        )
        .view(view.join("\n"))
        .facts(&facts)
    }

    fn plan_steps(args: &Args) -> Result<Vec<(String, Args)>, String> {
        let specs = screen_commands();
        let mut planned = Vec::new();
        let mut inputs = args.objects("steps");
        // The view of an act that is not the last is not told, and a tap by text reads the screen itself: its look is
        // skipped, not the wait for the screen or the guard. Typing keeps its own, which tells whether a field had focus.
        let last = inputs.len().saturating_sub(1);
        for step in &mut inputs[..last] {
            let cmd = step.get("cmd").and_then(Value::as_str).unwrap_or_default();
            if ["tap", "swipe", "key", "launch"].contains(&cmd) {
                step.insert("no_look".into(), Value::Bool(true));
            }
        }
        for (i, mut input) in inputs.into_iter().enumerate() {
            let name = input
                .remove("cmd")
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let Some(spec) = specs.iter().find(|s| s.name == name) else {
                return Err(format!("step {}: no command {name:?}", i + 1));
            };
            // The caller has seen no listing but the one before the run.
            if i > 0 && input.contains_key("element") {
                return Err(format!(
                    "step {}: an element id works only in the first step: tap by text",
                    i + 1
                ));
            }
            match spec.check(input) {
                Ok(step) => planned.push((name, step)),
                Err(why) => return Err(format!("step {}: {why}", i + 1)),
            }
        }
        if planned
            .iter()
            .filter(|(name, _)| name == "screenshot")
            .count()
            > MEDIA_MAX
        {
            return Err(format!("a reply carries at most {MEDIA_MAX} screenshots"));
        }
        Ok(planned)
    }

    /// Runs `steps`' commands in turn, each as its own request, its fields checked by its command's spec, until one
    /// does not end done. Every step is checked before the first runs.
    fn steps(&mut self, args: &Args) -> Reply {
        let planned = match Self::plan_steps(args) {
            Ok(planned) => planned,
            Err(why) => return Reply::refused(why),
        };
        let total = planned.len();
        let deadline = Instant::now() + Duration::from_millis(STEPS_MS);
        let mut trace = Trace::new();
        let mut media = Vec::new();
        let mut last: Option<Reply> = None;
        let mut views = String::new();
        let before = self.last.clone();
        let mut ran = 0;
        for (i, (name, step)) in planned.iter().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            let started = Instant::now();
            if name == "type"
                && !step.flag("submit")
                && planned
                    .get(i + 1)
                    .is_some_and(|(cmd, next)| cmd == "key" && next.text("key") == Some("enter"))
            {
                self.submission = Submission::Capture;
            }
            let mut reply = self.single(name, step);
            ran += 1;
            trace.push(
                &format!("{ran} {name}"),
                &format!(
                    "{}: {} in {} ms",
                    reply.reason().name(),
                    reply.stopped.detail,
                    started.elapsed().as_millis()
                ),
            );
            media.append(&mut reply.media);
            let done = reply.reason() == Reason::Done;
            // What was asked for only to be read is kept; the last step's view follows.
            if done && i + 1 < total && matches!(name.as_str(), "look" | "net") {
                let view = if views.len() + reply.view.len() > STEPS_VIEWS_MAX {
                    "left out: too much for one reply"
                } else {
                    reply.view.trim_end()
                };
                let _ = writeln!(views, "--- step {ran}, {name}\n{view}\n---");
            }
            last = Some(reply);
            if !done {
                break;
            }
        }
        let Some(last) = last else {
            return Reply::error("no step ran");
        };
        let (reason, detail) = match last.reason() {
            Reason::Done if ran == total => (Reason::Done, format!("ran {total} steps")),
            Reason::Done => (
                Reason::Bound,
                format!("ran {ran} of {total} steps in {STEPS_MS} ms; the rest did not run"),
            ),
            // The steps before it did something: a refusal then stops the run, as the guard does.
            Reason::Refused if ran > 1 => (
                Reason::Guard,
                format!(
                    "after {} of {total} steps ran: step {ran} was refused: {}",
                    ran - 1,
                    last.stopped.detail
                ),
            ),
            reason => (
                reason,
                format!("step {ran} of {total}: {}", last.stopped.detail),
            ),
        };
        let mut reply = if reason == Reason::Refused {
            Reply::refused(detail)
        } else {
            Reply::new(reason, detail)
        };
        reply.view = views + &last.view;
        reply.facts = last.facts;
        if let (Some(changed), Some(now)) = (reply.facts.get_mut("changed"), &self.last) {
            *changed = Value::Bool(before.is_none_or(|before| now.changed_from(&before)));
        }
        reply.facts.insert(
            "steps".to_owned(),
            serde_json::json!({"ran": ran, "of": total}),
        );
        reply.trace(trace).media(media)
    }

    /// Whether the action looks after acting, and how it waits first: the caller's `settle_ms`, or until the screen
    /// answers within `answer_ms`, `settle_ms` when that cannot be told.
    fn then(args: &Args, settle_ms: u64, answer_ms: u64) -> (bool, Settle) {
        let settle = match args.int("settle_ms") {
            Some(ms) => Settle::Fixed(Duration::from_millis(ms.min(SETTLE_MAX_MS))),
            None => Settle::Answer {
                pause: Duration::from_millis(settle_ms),
                max: Duration::from_millis(answer_ms),
            },
        };
        (!args.flag("no_look"), settle)
    }

    fn action(
        &mut self,
        policy: &Policy,
        args: &Args,
        steps: Vec<Step>,
        expect: Expect,
        settle_ms: u64,
        done: &str,
    ) -> Reply {
        let answer_ms = if matches!(expect, Expect::Package(_)) {
            LAUNCH_ANSWER_MAX_MS
        } else {
            ANSWER_MAX_MS
        };
        let (look, settle) = Phone::<R>::then(args, settle_ms, answer_ms);
        let setup = Setup {
            mode: Mode::Act(expect),
            look,
            all: false,
            settle,
            steps: Some(steps.len()),
            deadline: Instant::now() + Duration::from_millis(ACTION_MS),
            reads: false,
        };
        let mut steps = steps.into_iter();
        self.run(policy, setup, done, move |_| steps.next())
    }

    /// Runs one action through the kit's bounded loop, and answers with where it ended.
    fn run(
        &mut self,
        policy: &Policy,
        setup: Setup,
        done: &str,
        plan: impl FnMut(&Obs) -> Option<Step>,
    ) -> Reply {
        // Whether the screen had settled is said of this command's reads only.
        self.device.settled = None;
        let mut trace = Trace::new();
        let carried = self.last.as_ref().and_then(|s| s.elements);
        let mode = match setup.mode {
            Mode::Wait {
                target,
                gone,
                since,
                ..
            } => Mode::Wait {
                target,
                gone,
                baseline: self.last.clone(),
                since,
                quiet: None,
                still: None,
            },
            mode @ Mode::Act(_) => mode,
        };
        let capture = matches!(self.submission, Submission::Capture);
        let mut session = Session {
            device: &mut self.device,
            policy,
            table: self.elements.value(),
            mode,
            look: setup.look,
            all: setup.all,
            settle: setup.settle,
            steps: setup.steps.unwrap_or(0),
            done: 0,
            acted: false,
            tapped: None,
            stopped: None,
            submission: std::mem::take(&mut self.submission),
            last: None,
            carried,
        };
        let bounds = Bounds {
            steps: setup
                .steps
                .map_or(u32::MAX, |n| u32::try_from(n).unwrap_or(u32::MAX)),
            deadline: setup
                .deadline
                .min(Instant::now() + Duration::from_millis(ACTION_MAX_MS)),
        };
        let mut outcome = bounded::run(&mut session, &mut trace, bounds, plan);
        let (ran, total) = (session.done, session.steps);
        let done = match &session.tapped {
            Some(tapped) => format!("{done} {tapped}"),
            None => done.to_owned(),
        };
        if capture && outcome.reason == Reason::Done {
            self.submission = session.submission;
        }
        if let Some(reason) = session.stopped {
            outcome.reason = reason;
        }
        if session.stopped == Some(Reason::Changed) && ran == 0 {
            self.elements = Known::Unknown;
            let mut fresh = self.look(policy, &Args::default());
            if fresh.reason() == Reason::Done {
                fresh.stopped.reason = Reason::Changed;
                fresh.code = Reason::Changed.code();
                fresh.stopped.detail = outcome.detail;
                fresh.facts.insert("input_sent".into(), Value::Bool(false));
            }
            return fresh;
        }
        let unsettled = matches!(
            outcome.last.as_ref().map(|o| &o.look),
            Some(Look::Failed(why)) if why == UNSETTLED
        );
        let mut reply = self.finish(outcome, trace, &done, ran, total, setup.reads);
        if unsettled {
            self.show_unsettled(policy, &mut reply);
        } else if self.device.settled == Some(false) {
            // The fast reader read a screen that was still changing: the elements are what was there then.
            reply
                .facts
                .insert("settled".to_owned(), serde_json::Value::Bool(false));
            reply.view.push_str(
                "the screen was still changing when it was read: look again if it matters\n",
            );
        }
        reply
    }

    /// A screen too busy for uiautomator is still shown: a screenshot goes with the reply, taken under the same
    /// guard, so the caller sees what the elements would have said. `settled` says the elements were not read.
    fn show_unsettled(&mut self, policy: &Policy, reply: &mut Reply) {
        reply
            .facts
            .insert("settled".to_owned(), serde_json::Value::Bool(false));
        let shot = self.screenshot(policy, &Args::default());
        match shot.media.into_iter().next() {
            Some(media) if shot.code == 0 => {
                let _ = writeln!(
                    reply.view,
                    "a screenshot {}x{} is attached instead",
                    media.width, media.height
                );
                reply.trace.extend(shot.trace);
                reply.media.push(media);
            }
            _ => {
                let _ = writeln!(reply.view, "no screenshot either: {}", shot.stopped.detail);
            }
        }
    }

    fn finish(
        &mut self,
        outcome: Outcome<Obs>,
        trace: Trace,
        done: &str,
        ran: usize,
        total: usize,
        reads: bool,
    ) -> Reply {
        let mut reason = outcome.reason;
        let mut detail = match (reason, outcome.detail.is_empty()) {
            (Reason::Done, true) => done.to_owned(),
            _ => outcome.detail,
        };
        let mut refused = reason == Reason::Refused && ran == 0;
        if ran > 0 && matches!(reason, Reason::Refused | Reason::Error) {
            // What was done is said here too: a caller may see no more of an error.
            detail = format!("after {ran} of {total} steps ran: {detail}");
            if reason == Reason::Refused {
                reason = Reason::Guard;
            }
        }
        if reason == Reason::Error && !reads {
            self.elements = Known::Unknown;
        }
        let mut changed = false;
        let mut look_failed = None;
        if let Some(obs) = &outcome.last {
            let at = self.at();
            self.foreground = match foreground(&obs.window) {
                Some(value) => Known::Seen { value, at },
                None => Known::Unknown,
            };
            match &obs.look {
                Look::Read(table) => {
                    self.elements = Known::Seen {
                        value: table.clone(),
                        at,
                    };
                }
                Look::Refused(why) => {
                    self.elements = Known::Unknown;
                    if reason == Reason::Done {
                        (reason, detail, refused) = match ran {
                            0 => (Reason::Refused, why.clone(), true),
                            _ => (Reason::Guard, why.clone(), false),
                        };
                    }
                }
                Look::Failed(why) => {
                    if ran > 0 {
                        self.elements = Known::Unknown;
                    }
                    if reads && reason == Reason::Done {
                        (reason, detail) = if why == UNSETTLED {
                            (
                                Reason::Bound,
                                "the screen kept changing, so its elements were not read: a screenshot is \
                                 attached; look again later, or act by x and y"
                                    .to_owned(),
                            )
                        } else {
                            (Reason::Error, why.clone())
                        };
                    }
                    look_failed = Some(why.clone());
                }
                Look::Skipped => {
                    if ran > 0 {
                        self.elements = Known::Unknown;
                    }
                }
            }
            let carried = self.last.as_ref().and_then(|s| s.elements);
            let signature = Signature::of(obs, carried);
            changed = self
                .last
                .as_ref()
                .is_none_or(|before| signature.changed_from(before));
            self.last = Some(signature);
            self.window = Some(obs.window.clone());
            self.saw();
        } else if ran > 0 {
            self.elements = Known::Unknown;
        }
        let listed = matches!(outcome.last.as_ref().map(|o| &o.look), Some(Look::Read(_)));
        let view = self.view(listed, look_failed.as_deref());
        let facts = self.facts(changed, look_failed.as_deref());
        let reply = if refused {
            Reply::refused(detail)
        } else {
            Reply::new(reason, detail)
        };
        reply.view(view).facts(&facts).trace(trace)
    }

    /// The title of the window in focus, when it is not an app's activity and the policy lets it be read.
    fn titled(&self) -> Option<&str> {
        let window = self.window.as_ref()?;
        let title = window.focus.as_deref().filter(|t| !t.contains('/'))?;
        self.policy.may_act(window).is_ok().then_some(title)
    }

    fn facts<'a>(&'a self, changed: bool, look_failed: Option<&'a str>) -> Facts<'a> {
        let window = self.window.as_ref();
        let elements = match &self.elements {
            Known::Seen { value, at } => Known::Seen {
                value: value.lines.len(),
                at: *at,
            },
            Known::Remembered { value, at } => Known::Remembered {
                value: value.lines.len(),
                at: *at,
            },
            Known::Unknown => Known::Unknown,
        };
        Facts {
            foreground: &self.foreground,
            window: self.titled(),
            locked: window.is_some_and(|w| w.locked),
            screen: window.map(|w| Units::new(w.size).size()),
            changed,
            elements,
            left_out: self.elements.value().map_or(0, |t| t.left_out),
            incomplete: self.elements.value().and_then(|t| t.incomplete),
            look_failed,
        }
    }

    /// What is in front, and the elements when this request listed them.
    fn view(&self, listed: bool, look_failed: Option<&str>) -> String {
        let mut view = String::new();
        if let Some(window) = &self.window {
            view.push_str(foreground(window).as_deref().unwrap_or("nothing in front"));
            if let Some(focus) = self.titled() {
                let _ = write!(view, ", window {focus}");
            }
            if window.locked {
                view.push_str(", locked");
            }
            if window.surfaces.iter().any(|s| s.title == "InputMethod") {
                view.push_str(", keyboard up");
            }
            let (w, h) = Units::new(window.size).size();
            let _ = writeln!(view, ", screen {w}x{h}");
        }
        if let (true, Some(table)) = (listed, self.elements.value()) {
            for line in &table.lines {
                view.push_str(line);
                view.push('\n');
            }
            if table.left_out > 0 {
                let _ = writeln!(view, "({} more elements left out)", table.left_out);
            }
            if let Some(why) = table.incomplete {
                let _ = writeln!(view, "(not all of the screen is listed: {why})");
            }
        }
        if let Some(why) = look_failed {
            let _ = writeln!(view, "elements not read: {why}");
        }
        view
    }

    fn look(&mut self, policy: &Policy, args: &Args) -> Reply {
        let setup = Setup {
            mode: Mode::Act(Expect::Same),
            look: true,
            all: args.flag("all"),
            settle: Settle::NONE,
            steps: Some(0),
            deadline: Instant::now() + Duration::from_millis(ACTION_MS),
            reads: true,
        };
        self.run(policy, setup, "looked", |_| None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "capture, shrink and report one screenshot: one sequence"
    )]
    fn screenshot(&mut self, policy: &Policy, args: &Args) -> Reply {
        #[derive(Serialize)]
        struct Shot<'a> {
            foreground: &'a Known<String>,
            screen: (u32, u32),
            image: (u32, u32),
            #[serde(skip_serializing_if = "Option::is_none")]
            region: Option<[u32; 4]>,
        }
        // Started first, so its event's ms is how long the capture and the image took.
        let mut trace = Trace::new();
        let region = ["x", "y", "width", "height"].map(|f| args.int(f));
        let region = match region {
            [None, None, None, None] => None,
            [Some(x), Some(y), Some(w), Some(h)] => {
                Some([x, y, w, h].map(|n| u32::try_from(n).unwrap_or(MAX_EDGE)))
            }
            _ => return Reply::refused("a region needs all of x, y, width and height"),
        };
        // The region in pixels, and the screenshot's size in screen units: the pixels of the whole screen shrunk to
        // a longer edge of at most MAX_EDGE.
        let crop_of = |size: (u32, u32)| {
            let units = Units::new(size);
            let crop = match region {
                None => Rect::of(0, 0, size.0, size.1),
                Some([x, y, width, height]) => {
                    let (left, top) = units.to_native((x, y));
                    let (right, bottom) =
                        units.to_edge((x.saturating_add(width), y.saturating_add(height)));
                    Rect::of(
                        left,
                        top,
                        right.saturating_sub(left).max(1),
                        bottom.saturating_sub(top).max(1),
                    )
                    .within(size.0, size.1)
                }
            };
            let (width, height) =
                Units::new((crop.width, crop.height)).from_native((crop.width, crop.height));
            (units, crop, width, height)
        };
        let frame = &mut self.frame;
        // A JPEG from the fast reader (a fifth of a second); else `screencap`'s frame, shrunk here into a PNG.
        let taken = policy.capture(&mut self.device, |device, window| {
            let (units, crop, width, height) = crop_of(window.size);
            let cut = region.map(|_| [crop.x, crop.y, crop.width, crop.height]);
            if let Some(shot) = device.shot(width, height, cut) {
                return Ok((units, Some(shot)));
            }
            device.capture(frame)?;
            Ok((Units::new((frame.width, frame.height)), None))
        });
        let ((units, shot), window) = match taken {
            Ok(taken) => taken,
            Err(Problem::Refused(why)) => return Reply::refused(why),
            Err(Problem::Failed(why)) => return Reply::error(why),
        };
        let (media, kind, bytes) = if let Some(shot) = shot {
            (
                Media {
                    media_type: "image/jpeg".to_owned(),
                    width: shot.width,
                    height: shot.height,
                    data: image::base64(&shot.jpeg),
                },
                "JPEG",
                shot.jpeg.len(),
            )
        } else {
            let frame = &self.frame;
            let (_, crop, width, height) = crop_of((frame.width, frame.height));
            let shrunk = image::shrink(frame, crop, width, height);
            let png = image::png(&shrunk);
            (
                Media {
                    media_type: "image/png".to_owned(),
                    width: shrunk.width,
                    height: shrunk.height,
                    data: image::base64(&png),
                },
                "PNG",
                png.len(),
            )
        };
        if let Some(problem) = media.problem() {
            return Reply::error(format!("{problem}: take a region of the screen instead"));
        }
        let at = self.at();
        self.foreground =
            foreground(&window).map_or(Known::Unknown, |value| Known::Seen { value, at });
        self.window = Some(window);
        self.saw();
        let (sw, sh) = units.size();
        trace.push(
            "screenshot",
            &format!("{}x{} {kind}, {bytes} bytes", media.width, media.height),
        );
        let mut view = self.view(false, None);
        let _ = write!(view, "screenshot {}x{}", media.width, media.height);
        if let Some([x, y, w, h]) = region {
            let _ = write!(view, " of the region {x},{y} {w}x{h}");
        }
        view.push('\n');
        let facts = Shot {
            foreground: &self.foreground,
            screen: (sw, sh),
            image: (media.width, media.height),
            region,
        };
        Reply::new(Reason::Done, "took a screenshot")
            .view(view)
            .facts(&facts)
            .trace(trace)
            .media(vec![media])
    }

    fn tap(&mut self, policy: &Policy, args: &Args) -> Reply {
        let step = match (
            args.text("element"),
            args.text("text"),
            args.int("x"),
            args.int("y"),
        ) {
            (Some(id), None, None, None) => Step::Element(id.to_owned()),
            (None, Some(text), None, None) => Step::Showing(text.to_owned()),
            (None, None, Some(x), Some(y)) => Step::At(clamp(x), clamp(y)),
            _ => return Reply::refused("give one of element, text, or both x and y"),
        };
        let done = match &step {
            Step::At(x, y) => format!("tapped {x},{y}"),
            _ => "tapped".to_owned(),
        };
        self.action(policy, args, vec![step], Expect::Same, SETTLE_MS, &done)
    }

    fn swipe(&mut self, policy: &Policy, args: &Args) -> Reply {
        let [Some(fx), Some(fy), Some(tx), Some(ty)] =
            ["from_x", "from_y", "to_x", "to_y"].map(|f| args.int(f))
        else {
            return Reply::refused("a swipe needs from_x, from_y, to_x and to_y");
        };
        let ms = u32::try_from(args.int("ms").unwrap_or(SWIPE_MS)).unwrap_or(1);
        let step = Step::Swipe((clamp(fx), clamp(fy)), (clamp(tx), clamp(ty)), ms);
        self.action(policy, args, vec![step], Expect::Same, SETTLE_MS, "swiped")
    }

    fn type_text(&mut self, policy: &Policy, args: &Args) -> Reply {
        let text = args.text("text").unwrap_or_default();
        if let Err(why) = typeable(text) {
            return Reply::refused(why);
        }
        let mut steps = Vec::new();
        if let Some(id) = args.text("element") {
            steps.push(Step::Element(id.to_owned()));
        }
        steps.push(Step::Do(Act::Text(text.to_owned())));
        if args.flag("submit") {
            steps.push(Step::Do(Act::Key(Key::Enter)));
        }
        let after = if args.text("element").is_some() {
            " after tapping"
        } else {
            ""
        };
        let done = format!("typed {} characters{after}", text.len());
        let mut reply = self.action(policy, args, steps, Expect::Same, SETTLE_MS, &done);
        // Enter may close the field; typing alone leaves it focused, when there was one.
        if reply.reason() == Reason::Done
            && !args.flag("submit")
            && let Known::Seen { value: table, .. } = &self.elements
            && table.unseen().is_none()
            && !table.targets.iter().any(|t| t.node.flags.focused)
        {
            reply
                .stopped
                .detail
                .push_str(", but no element listed has focus: it may have gone nowhere");
        }
        reply
    }

    fn key(&mut self, policy: &Policy, args: &Args) -> Reply {
        let Some(key) = args.text("key").and_then(Key::named) else {
            return Reply::refused(format!("key takes one of {}", Key::NAMES.join(", ")));
        };
        let expect = if key.leaves() {
            Expect::Any
        } else {
            Expect::Same
        };
        let done = format!("pressed {}", key.name());
        self.action(
            policy,
            args,
            vec![Step::Do(Act::Key(key))],
            expect,
            SETTLE_MS,
            &done,
        )
    }

    fn launch(&mut self, policy: &Policy, args: &Args) -> Reply {
        let package = args.text("package").unwrap_or_default();
        if !valid_package(package) {
            return Reply::refused(format!("{package:?} is not a package name"));
        }
        let fresh = args.flag("fresh");
        let (done, act) = match args.text("url") {
            Some(_) if fresh => return Reply::refused("fresh or url, not both"),
            Some(url) if !valid_url(url) => {
                return Reply::refused(format!("{url:?} is not an http or https address"));
            }
            Some(url) => (
                format!("submitted the URL to {package}"),
                Act::Open {
                    package: package.to_owned(),
                    url: url.to_owned(),
                },
            ),
            None => (
                format!(
                    "launched {package}{}",
                    if fresh { " at its start" } else { "" }
                ),
                Act::Launch {
                    package: package.to_owned(),
                    fresh,
                },
            ),
        };
        // Chrome about to open: its new tab is recorded from its start.
        if package == page::CHROME
            && let Some(net) = &self.net
        {
            net.expect();
        }
        let step = Step::Do(act);
        let expect = Expect::Package(package.to_owned());
        self.action(policy, args, vec![step], expect, LAUNCH_SETTLE_MS, &done)
    }

    fn wait(&mut self, policy: &Policy, args: &Args) -> Reply {
        let look = !args.flag("no_look");
        let text = args.text("text").map(str::to_owned);
        let gone = args.text("gone").map(str::to_owned);
        if text.is_some() && gone.is_some() {
            return Reply::refused("wait for text or for gone, not both");
        }
        if !look && (text.is_some() || gone.is_some()) {
            return Reply::refused("waiting for a text needs the elements: drop no_look");
        }
        let ms = args.int("timeout_ms").unwrap_or(WAIT_MS);
        let target = text.is_some() || gone.is_some();
        let done = match (&text, &gone) {
            (Some(t), _) => format!("{t:?} is on the screen"),
            (_, Some(g)) => format!("{g:?} is gone from the screen"),
            _ => String::new(),
        };
        let setup = Setup {
            mode: Mode::Wait {
                target,
                gone: gone.is_some(),
                baseline: None,
                since: Instant::now(),
                quiet: None,
                still: None,
            },
            look,
            all: false,
            settle: Settle::NONE,
            steps: None,
            deadline: Instant::now() + Duration::from_millis(ms),
            reads: true,
        };
        let mut reply = self.run(policy, setup, &done, move |obs| {
            let table = match &obs.look {
                Look::Refused(_) => return None,
                Look::Read(table) => Some(table),
                _ => None,
            };
            let met = match (&text, &gone) {
                (Some(t), _) => table.is_some_and(|table| table.shows(t)),
                (_, Some(g)) => table.is_some_and(|table| {
                    table.left_out == 0
                        && !table.loading
                        && !table.shows(g)
                        && table.incomplete.is_none()
                }),
                _ => false,
            };
            (!met).then_some(Step::Idle)
        });
        if reply.reason() == Reason::Bound {
            // Why the view cannot say that a text is not there, if it cannot.
            let unseen = match self.elements.value() {
                _ if reply.facts.contains_key("look_failed") => Some("no elements were read"),
                None => Some("no elements were read"),
                Some(table) => table.unseen(),
            };
            reply.stopped.detail = match (args.text("text"), args.text("gone")) {
                (Some(t), _) if reply.stopped.detail == PAGE_STILL_SAYS => {
                    format!(
                        "{t:?} was not seen, and {PAGE_STILL_SAYS}: scroll, or look for it elsewhere"
                    )
                }
                (Some(t), _) => format!("{t:?} did not show in {ms} ms"),
                (_, Some(g)) if self.elements.value().is_some_and(|table| table.shows(g)) => {
                    format!("{g:?} was still on the screen at the last observation")
                }
                (_, Some(g)) => {
                    let why = unseen.unwrap_or("the page was still loading");
                    format!("Could not confirm that {g:?} is gone: {why}.")
                }
                // The fast reader heard the screen the whole time, but what is in front and the elements stayed the same.
                _ if reply
                    .trace
                    .iter()
                    .rev()
                    .find(|e| e.event == "quiet")
                    .is_some_and(|e| e.text.starts_with("still changing")) =>
                {
                    format!(
                        "nothing changed in {ms} ms, but the screen kept moving: still loading or animating"
                    )
                }
                _ => format!("nothing changed in {ms} ms"),
            };
            if let (Some(_), Some(why)) = (args.text("text"), unseen) {
                let _ = write!(
                    reply.stopped.detail,
                    " (not all of the screen was read: {why})"
                );
            }
        }
        reply
    }
}

fn clamp(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Why `text` cannot be typed, if it cannot: the virtual keyboard has keys for printable ASCII only.
fn typeable(text: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().count() > TEXT_MAX {
        return Err(format!("text is 1 to {TEXT_MAX} characters"));
    }
    if let Some(c) = text.chars().find(|c| !(' '..='~').contains(c)) {
        return Err(format!(
            "{c:?} cannot be typed: only printable ASCII can, without newlines (use key enter)"
        ));
    }
    Ok(())
}

fn valid_package(package: &str) -> bool {
    !package.is_empty()
        && package.len() <= PACKAGE_MAX
        && package.contains('.')
        && package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

/// An address `launch` may open: http or https, printable ASCII without spaces or quotes.
fn valid_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= URL_MAX
        && url
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '\\' | '`'))
}

/// The fields every action takes, after its own.
fn then(spec: Spec) -> Spec {
    spec.field(Field::flag(
        "no_look",
        "Answer with what is in front only, without listing the elements (saves a tenth to a third of a second).",
    ))
    .field(Field::int(
        "settle_ms",
        "A fixed wait before looking, in ms, in place of waiting for the screen to answer.",
        0,
        SETTLE_MAX_MS,
    ))
}

fn unit(name: &'static str, about: &'static str) -> Field {
    Field::int(name, about, 0, u64::from(MAX_EDGE))
}

/// The commands a step may be: all but `steps`, which runs them.
fn screen_commands() -> Vec<Spec> {
    vec![
        Spec::new(
            "look",
            "What is on the screen: the app in front and its elements, one a line, as `e12 button \"Install\" @x,y click`, centred at x,y in screen units. Ids stay until the screen is next acted on. Takes about a tenth of a second.",
        )
        .field(Field::flag("all", "List the elements that only lay out others too.")),
        Spec::new(
            "screenshot",
            "A JPEG of the screen, one pixel a screen unit, or of a region of it in more detail (a PNG when the fast reader is not running). look is text, and cheaper.",
        )
        .field(unit("x", "The region's left edge, in screen units."))
        .field(unit("y", "The region's top edge, in screen units."))
        .field(Field::int("width", "The region's width, in screen units.", 1, u64::from(MAX_EDGE)))
        .field(Field::int("height", "The region's height, in screen units.", 1, u64::from(MAX_EDGE))),
        then(
            Spec::new(
                "tap",
                "Tap an element, by its id in the last look or the text it shows, or a point; then look. Stops changed when another app comes in front.",
            )
            .field(Field::line("element", "An element id from the last look, such as e12.", 2, 8))
            .field(Field::line("text", "Instead of an id: the element that shows this text (case ignored), whole, else within it; of several, the one that can be tapped. None, or several still, is refused, and one that is not as the last look listed it is not tapped.", 1, FIND_MAX))
            .field(unit("x", "Across, in screen units."))
            .field(unit("y", "Down, in screen units."))
            .operand("element"),
        ),
        then(
            Spec::new(
                "swipe",
                "Swipe between two points in screen units, to scroll or drag; then look. From a point to itself with ms 800, it holds what is there.",
            )
            .field(unit("from_x", "Where it starts, across.").required())
            .field(unit("from_y", "Where it starts, down.").required())
            .field(unit("to_x", "Where it ends, across.").required())
            .field(unit("to_y", "Where it ends, down.").required())
            .field(Field::int("ms", "How long the swipe takes (default 300).", 1, SWIPE_MAX_MS)),
        ),
        then(
            Spec::new(
                "type",
                "Type printable ASCII into the focused field, or into an element tapped first; then look. Each step checks what is in front before it runs.",
            )
            .field(Field::line("text", "The text: printable ASCII.", 1, TEXT_MAX).required())
            .field(Field::line("element", "An element id to tap first.", 2, 8))
            .field(Field::flag("submit", "Press enter after."))
            .operand("text"),
        ),
        then(
            Spec::new(
                "key",
                "Press a key; then look. back, home and wake go through whatever is on the screen.",
            )
            .field(Field::choice("key", "The key.", &Key::NAMES).required())
            .operand("key"),
        ),
        then(
            Spec::new(
                "launch",
                "Open an app by its package name, as the launcher does; then look. Stops changed when another app comes in front.",
            )
            .field(Field::line("package", "The package, such as com.android.settings.", 3, PACKAGE_MAX).required())
            .field(Field::flag("fresh", "Open it at its start screen: its task is cleared first, so it does not reopen on the page it was left on. Its data stays."))
            .field(Field::line("url", "Instead: open this http or https address in the app, as a link from another app would (a browser opens it in a tab).", 8, URL_MAX))
            .operand("package"),
        ),
        Spec::new(
            "wait",
            "Wait until an element shows a text, or none does; at most timeout_ms. Actions already wait for their screen to answer: a wait with neither text nor gone returns once the screen is quiet, as changed when it differs from the last view, or as settled after about a second with no change. Wait for a text you expect instead of waiting blind.",
        )
        .field(Field::line("text", "Wait until an element shows this text (case ignored).", 1, FIND_MAX))
        .field(Field::line("gone", "Wait until no element shows this text.", 1, FIND_MAX))
        .field(Field::flag("no_look", "Watch only what is in front, not the elements: faster, and only for a change."))
        .field(Field::int("timeout_ms", "Longest to wait (default 5000).", 1, WAIT_MAX_MS)),
        Spec::new(
            "net",
            "Chrome's network traffic, raw: every request and response of the tab in front, recorded while Chrome is in front, with their headers, cookies, post data and bodies. Without id: the latest requests, oldest first, one a line, as `n17 GET 200 fetch 42 B 3 s ago <address>`. With id: that request and its response in full. A tab is recorded from when it comes in front. Frames of other sites and workers are not, and a tab opened by launch may lack its page's own request.",
        )
        .field(Field::int("id", "A request to show in full: 17 for n17.", 1, 1 << 53))
        .field(Field::line("url_has", "List only requests whose address contains this (case ignored).", 1, FIND_MAX))
        .field(Field::int("since_ms", "List only requests made in the last this many ms.", 1, 86_400_000))
        .field(Field::int("limit", "List at most this many, the latest (default 30).", 1, NET_LIST_MAX))
        .field(Field::int("from", "With id: the body from this character on (default 0).", 0, net::BODY_MAX as u64))
        .field(Field::int("bytes", "With id: at most this many characters of the body (default 32768).", 1, NET_BODY_MAX))
        .operand("id"),
    ]
}

/// A step's fields: `cmd`, and every field of the screen commands. A field several commands share takes what any of them takes; each step is checked by its own
/// command's spec when it runs.
fn step_fields(commands: &[Spec]) -> Vec<Field> {
    let mut fields = vec![
        Field::choice(
            "cmd",
            "The command: look, screenshot, tap, swipe, type, key, launch, wait or net.",
            &STEP_COMMANDS,
        )
        .required(),
    ];
    for field in commands.iter().flat_map(|c| &c.fields) {
        let Some(merged) = fields.iter_mut().find(|f| f.name == field.name) else {
            let mut field = field.clone();
            field.required = false;
            fields.push(field);
            continue;
        };
        if let (
            Kind::Text { min, max, .. },
            Kind::Text {
                min: other_min,
                max: other_max,
                ..
            },
        ) = (&mut merged.kind, &field.kind)
        {
            *min = (*min).min(*other_min);
            *max = (*max).max(*other_max);
        }
        merged.about = match field.name {
            "text" => {
                "tap: the element showing this text; type: the text to type; wait: the text to wait for."
            }
            "x" | "y" => {
                "tap: the point, in screen units; screenshot: the region's left or top edge."
            }
            "no_look" => "Answer without listing the elements.",
            _ => merged.about,
        };
    }
    fields
}

impl Harness for Phone {
    const NAME: &'static str = "android-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "The screen of the Android device it runs on: look, screenshot, tap, swipe, type, keys, launch and wait, and steps of them in one request; and net, Chrome's traffic recorded while it is in front. Coordinates are screen units, the pixels of a full screenshot (longer edge at most 1568).";
    const STOPS: &'static str =
        "End this session with the phone. Its screen and apps are left as they are.";

    fn commands() -> Vec<Spec> {
        let mut commands = screen_commands();
        let steps = Spec::new(
            "steps",
            "Run up to 12 of the other commands in turn, each as its own request would run (the policy, the guard, the wait for the screen), and stop at the first that does not end done: an app that left, a text that did not show, a refusal. Answers with a trace line per step run, what each look and net showed, the last step's view, and any screenshot taken. For a sequence you can foresee: tap by text, since an element id works only in the first step.",
        )
        .field(
            Field::objects(
                "steps",
                "The steps in order, each a command's fields and its name as cmd: {\"cmd\": \"launch\", \"package\": \"com.android.settings\"}, {\"cmd\": \"tap\", \"text\": \"Battery\"}.",
                STEPS_MAX,
                step_fields(&commands),
            )
            .required(),
        );
        commands.push(steps);
        commands
    }

    fn policy_spec() -> Spec {
        Spec::new(
            "policy",
            "The packages the screen may not be read and worked with, and how the screen is kept.",
        )
        .field(Field::texts(
            "deny",
            "Packages never read or worked, nor any under them (a.b denies a.b.c): an action is refused while one is on the screen.",
            LIST_MAX,
            (1, PACKAGE_MAX),
        ))
        .field(Field::flag("no_browser", "Disable browser page inspection and network recording for this session."))
        .field(Field::text("screen_lock", "Absolute path of an advisory file lock for this display. A busy screen refuses the entire request.", 2, PATH_MAX))
        .field(Field::int("screen_idle_ms", "With screen_lock, keep ownership between requests for this long after each reply (default 0).", 0, 300_000))
        .field(Field::flag(
            "dark",
            "Keep the physical panel off: before each command that reads or works the screen the panel's power is turned off, while the display stays on for everything else, so reads, screenshots and acts work on a dark panel. A press of the power button lights it until the next command. Not a command field.",
        ))
        .field(Field::text(
            "light",
            "With dark: an absolute path to a file whose presence keeps the panel lit, for when the owner wants to see the screen; remove it and the panel goes dark at the next command. Not a command field.",
            2,
            PATH_MAX,
        ))
        .field(Field::flag(
            "wake",
            "Before each command that reads or works the screen, wake a screen that is off or dozing and take away a lock screen that is not secure. A PIN, pattern or password is never got past: the command is refused. Not a command field: a request cannot turn it on.",
        ))
    }

    // A device has one screen, whatever the policy: two daemons on one phone tap, type and launch over each other.
    fn sessions(_: &Args) -> Result<Sessions, String> {
        Ok(Sessions::Shared)
    }

    fn open(dir: &Path, policy: &Args) -> Result<Phone, String> {
        if let Some(name) = policy
            .texts("deny")
            .into_iter()
            .find(|n| n.trim() != *n || n.is_empty())
        {
            return Err(format!(
                "the policy's deny has {name:?}; give package names without spaces"
            ));
        }
        // Off a device every command fails, saying which tool could not run.
        let mut phone = Phone::with(System::default());
        // The elements are read by the fast reader, its jar kept in the session's folder; uiautomator when it fails.
        phone.device.reader = Some(Box::new(reader::Helper::app_process(dir)));
        // A UI-only caller must never start a DevTools connection or network recorder.
        if !policy.flag("no_browser") {
            phone.device.pages = Some(page::Pages::new(Box::new(page::Chrome)));
            phone.net = Some(net::Net::start(&dir.join("net")));
        }
        phone.policy = Policy::new(&policy.texts("deny"));
        phone.wake = policy.flag("wake");
        phone.dark = policy.flag("dark");
        if let Some(light) = policy.text("light") {
            if !light.starts_with('/') {
                return Err(format!(
                    "the policy's light is {light:?}; give an absolute path"
                ));
            }
            phone.light = Some(light.into());
        }
        // With a shared display even darkening the panel must wait for ownership.
        if let Some(path) = policy.text("screen_lock") {
            let idle = Duration::from_millis(policy.int("screen_idle_ms").unwrap_or_default());
            dir.clone_into(&mut phone.reader_dir);
            phone.screen = Some(screen::Screen::new(Path::new(path), idle)?);
        } else if policy.int("screen_idle_ms").is_some() {
            return Err("screen_idle_ms requires screen_lock".into());
        } else if let Some(why) = phone.start_dark() {
            eprintln!("android-harness: the panel could not be turned off at start: {why}");
        }
        Ok(phone)
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let Some(screen) = self.screen.as_ref().filter(|_| command != "net") else {
            return self.command(command, args);
        };
        let (file, fresh) = match screen.acquire(&mut self.device.reader) {
            Ok(lease) => lease,
            Err(reply) => return *reply,
        };
        if self.device.reader.is_none() {
            self.device.reader = Some(Box::new(reader::Helper::app_process(&self.reader_dir)));
        }
        if fresh {
            self.elements = Known::Unknown;
            self.foreground = Known::Unknown;
            self.window = None;
            self.last = None;
            self.lit = false;
        }
        // The daemon catches panics and continues serving. Disconnect the
        // reader before unwinding releases the file to the next owner.
        let reply = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.command(command, args)
        })) {
            Ok(reply) => reply,
            Err(payload) => {
                drop(self.device.reader.take());
                let _ = file.unlock();
                std::panic::resume_unwind(payload);
            }
        };
        if let Some(screen) = &self.screen {
            screen.finish(file, self.device.reader.take(), reply.reason());
        }
        reply
    }

    fn stop(&mut self) -> Reply {
        if let Some(reader) = self.device.reader.as_mut() {
            reader.close();
        }
        if let Some(net) = &self.net {
            net.stop();
        }
        self.screen = None;
        Reply::new(Reason::Done, "stopped; the screen is left as it is")
    }
}

#[cfg(test)]
mod tests;
