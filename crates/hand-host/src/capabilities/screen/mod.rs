//! The `screen` capability: sees and works a phone's screen.
//!
//! Three layers, kept apart:
//!
//! - A [`Device`] is the mechanism: it reads what is in front, the
//!   elements and the pixels, and taps, swipes, types and presses keys.
//!   [`Android`] is the phone the hand runs on, through `/system/bin`. A
//!   phone app that serves the screen to the hand would be one more.
//! - A [`Guard`] is the policy, a [`Device`] around another. With an allow
//!   list, it reads and works the screen only while nothing but those apps
//!   (and the system's bars, the keyboard and the home app's taskbar) is on
//!   it. Without one, it refuses only while a denied app is on it, and
//!   reading while what is in front can show those apps' messages: the
//!   notification shade or lock screen, the recent apps, the home app's
//!   menus, Settings' notification history and conversations, or pop-up
//!   notifications and Do Not Disturb turned back from how they were. It
//!   fails closed: windows it cannot read are refused.
//! - [`Screen`] is what the model is offered, one operation at a time.
//!   Every action answers with the view it led to, as a look does, so the
//!   model sees the effect of what it did without asking.
//!
//! Everything the model is told or tells in coordinates is in screen
//! units: the pixels of a screenshot of the whole screen, whose longer edge
//! is at most [`MAX_EDGE`].

mod android;
mod image;
mod tree;
mod window;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, Media, OperationDecl, Reply};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep};

pub use android::{Android, Run, System};
pub use image::Frame;
pub use tree::{Flags, Node};
pub use window::{Surface, Window};

use crate::BoxFuture;

/// The longest edge of a screenshot of the whole screen, and so of the
/// screen in screen units. The Messages API shrinks larger images in a
/// message, and refuses them in a tool result.
pub const MAX_EDGE: u32 = 1568;

/// The packages a [`Guard`] denies unless told otherwise: apps that hold
/// someone's messages, and the forks of them that are common. Each also
/// denies the packages under it, as `org.telegram.messenger.web`.
pub const DEFAULT_DENY: &[&str] = &[
    "org.telegram.messenger",
    "com.discord",
    "org.thoughtcrime.securesms",
    "org.thunderdog.challegram",
    "im.molly.app",
    "org.telegram.plus",
    "tw.nekomimi.nekogram",
    "com.exteragram.messenger",
    "app.nicegram",
    "com.aliucord",
];

/// Why the screen could not be read or worked.
#[derive(Debug, thiserror::Error)]
pub enum ScreenError {
    /// A [`Guard`] would not let it be.
    #[error("{0}")]
    Refused(String),
    /// The device could not do it.
    #[error("{0}")]
    Failed(String),
}

/// A screen that can be read and worked.
pub trait Device: Send + Sync {
    /// What is in front.
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>>;

    /// The elements on the screen. With `all`, those that only lay out the
    /// others too.
    fn tree(&self, all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>>;

    /// The screen's pixels.
    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>>;

    /// Does one thing on the screen. Coordinates are in screen pixels.
    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>>;

    /// A system setting, such as `global` `zen_mode`; `None` when it is not
    /// set, or the device has no settings.
    fn setting<'a>(
        &'a self,
        _namespace: &'a str,
        _key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ScreenError>> {
        Box::pin(async { Ok(None) })
    }

    /// The packages of the home app, the launcher.
    fn home(&self) -> BoxFuture<'_, Result<Vec<String>, ScreenError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// The fragments shown in `activity`, `package/.Activity`, in `task`,
    /// by class name, such as `ConversationListSettings`.
    fn fragments<'a>(
        &'a self,
        _activity: &'a str,
        _task: Option<u32>,
    ) -> BoxFuture<'a, Result<Vec<String>, ScreenError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// One thing done on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// A tap at a point.
    Tap {
        /// Across, in pixels.
        x: u32,
        /// Down, in pixels.
        y: u32,
    },
    /// A swipe from one point to another, over `ms` milliseconds.
    Swipe {
        /// Where it starts.
        from: (u32, u32),
        /// Where it ends.
        to: (u32, u32),
        /// How long it takes.
        ms: u32,
    },
    /// Text typed into whatever has focus: printable ASCII, never `%s`.
    Text(String),
    /// A key pressed.
    Key(Key),
    /// An app's launcher activity started.
    Launch(String),
}

/// A key the screen can be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// The power button.
    Power,
    /// Wakes the screen, and does nothing if it is on.
    Wake,
    /// Volume up.
    VolumeUp,
    /// Volume down.
    VolumeDown,
}

impl Key {
    const NAMES: &[&str] = &[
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

    /// Android's name for the key.
    pub fn code(self) -> &'static str {
        match self {
            Self::Back => "KEYCODE_BACK",
            Self::Home => "KEYCODE_HOME",
            Self::Recents => "KEYCODE_APP_SWITCH",
            Self::Enter => "KEYCODE_ENTER",
            Self::Delete => "KEYCODE_DEL",
            Self::Tab => "KEYCODE_TAB",
            Self::Power => "KEYCODE_POWER",
            Self::Wake => "KEYCODE_WAKEUP",
            Self::VolumeUp => "KEYCODE_VOLUME_UP",
            Self::VolumeDown => "KEYCODE_VOLUME_DOWN",
        }
    }

    /// Whether the key is let through whatever is on the screen: it leaves
    /// an app, or only wakes the screen.
    fn leaves(self) -> bool {
        matches!(self, Self::Back | Self::Home | Self::Wake)
    }
}

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    /// Its left edge.
    pub x: u32,
    /// Its top edge.
    pub y: u32,
    /// Its width.
    pub width: u32,
    /// Its height.
    pub height: u32,
}

impl Rect {
    /// The rectangle at `x`, `y` this wide and high.
    pub fn of(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn centre(self) -> (u32, u32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    /// The part of it inside a `width` by `height` screen.
    fn within(self, width: u32, height: u32) -> Self {
        let x = self.x.min(width.saturating_sub(1));
        let y = self.y.min(height.saturating_sub(1));
        Self {
            x,
            y,
            width: self.width.min(width - x),
            height: self.height.min(height - y),
        }
    }
}

/// Screen units for a screen of a size: pixels shrunk so the longer edge is
/// at most [`MAX_EDGE`], in whole numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Units {
    native: (u32, u32),
}

impl Units {
    /// The units of a screen `size` pixels.
    pub fn new(size: (u32, u32)) -> Self {
        Self { native: size }
    }

    fn long(self) -> u64 {
        u64::from(self.native.0.max(self.native.1))
    }

    fn scaled(value: u32, by: u64, of: u64) -> u32 {
        u32::try_from((u64::from(value) * by + of / 2) / of).unwrap_or(u32::MAX)
    }

    /// The screen's size in units.
    pub fn size(self) -> (u32, u32) {
        self.from_native(self.native)
    }

    /// A point in pixels, in units.
    pub fn from_native(self, (x, y): (u32, u32)) -> (u32, u32) {
        let long = self.long();
        if long <= u64::from(MAX_EDGE) {
            return (x, y);
        }
        (
            Self::scaled(x, MAX_EDGE.into(), long),
            Self::scaled(y, MAX_EDGE.into(), long),
        )
    }

    /// A point in units, in pixels, kept on the screen.
    pub fn to_native(self, point: (u32, u32)) -> (u32, u32) {
        let (x, y) = self.to_edge(point);
        (
            x.min(self.native.0.saturating_sub(1)),
            y.min(self.native.1.saturating_sub(1)),
        )
    }

    /// An edge in units, such as a region's right or bottom, in pixels: it
    /// may lie past the last pixel, as far as the screen's edge.
    pub fn to_edge(self, (x, y): (u32, u32)) -> (u32, u32) {
        let long = self.long();
        let (x, y) = if long <= u64::from(MAX_EDGE) {
            (x, y)
        } else {
            (
                Self::scaled(x, long, MAX_EDGE.into()),
                Self::scaled(y, long, MAX_EDGE.into()),
            )
        };
        (x.min(self.native.0), y.min(self.native.1))
    }
}

/// What a [`Guard`] lets through.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Apps never read or worked, and the packages under each.
    pub deny: Vec<String>,
    /// When set, the only apps read or worked: anything else on the screen
    /// is refused, as a denied app is.
    pub allow: Option<Vec<String>>,
}

impl Policy {
    /// A policy that denies `packages`, trimmed, and allows the rest.
    pub fn deny(packages: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        Self {
            deny: names(packages),
            allow: None,
        }
    }

    /// The same, allowing only `packages`, trimmed; an empty list leaves
    /// the policy as it was.
    #[must_use]
    pub fn allow(mut self, packages: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let allow = names(packages);
        if !allow.is_empty() {
            self.allow = Some(allow);
        }
        self
    }

    fn open(&self) -> bool {
        self.deny.is_empty() && self.allow.is_none()
    }

    /// The first of `packages` that is denied: named, or under one that is.
    fn denied<'a>(&self, packages: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        packages
            .into_iter()
            .find(|package| self.deny.iter().any(|denied| under(package, denied)))
    }

    /// Whether `package` may be on the screen while it is read or worked.
    fn allows(&self, package: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|allow| allow.iter().any(|allowed| allowed == package))
    }
}

fn names(packages: impl IntoIterator<Item = impl AsRef<str>>) -> Vec<String> {
    packages
        .into_iter()
        .map(|p| p.as_ref().trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Whether `package` is `name`, or under it.
fn under(package: &str, name: &str) -> bool {
    package == name
        || package
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Windows that are on the screen around any app: the system's own, the
/// status and navigation bars, the wallpaper, the keyboard, and the home
/// app's taskbar. The shade is not one, nor is any app's activity.
fn around(surface: &window::Surface, home: &[String]) -> bool {
    if surface.title.contains('/') {
        return false;
    }
    match surface.package.as_str() {
        "android" => true,
        "com.android.systemui" => surface.title != window::SHADE,
        package => {
            surface.title == "InputMethod"
                || (surface.title == "Taskbar" && home.iter().any(|home| home == package))
        }
    }
}

/// Element ids of the home app's that mean it shows the recent apps, a
/// menu of an app's shortcuts, or an app's notifications.
const HOME_MARKS: &[&str] = &[
    ":id/overview_panel",
    ":id/task_thumbnail",
    ":id/snapshot",
    ":id/popup_container",
    ":id/deep_shortcuts_container",
    ":id/notification_container",
    ":id/notification_view",
];

/// Pages of Settings that show other apps' notifications or conversations:
/// in the activity's name, or a fragment's.
const SETTINGS_PAGES: &[&str] = &[
    "NotificationHistory",
    "ConversationListSettings",
    "NotificationStation",
];

/// Settings that keep messages off the screen, and the value each holds
/// while it does: pop-up notifications off, and Do Not Disturb on.
const QUIET: &[(&str, &str, Quiet)] = &[
    ("global", "heads_up_notifications_enabled", Quiet::Is("0")),
    ("global", "zen_mode", Quiet::IsNot("0")),
];

#[derive(Clone, Copy, Debug)]
enum Quiet {
    Is(&'static str),
    IsNot(&'static str),
}

impl Quiet {
    fn holds(self, value: Option<&str>) -> bool {
        match self {
            Self::Is(want) => value == Some(want),
            Self::IsNot(not) => value.is_some_and(|value| value != not),
        }
    }
}

/// A [`Device`] that keeps some apps off what it reads and works. It will
/// not read the screen, or work it, while an app it denies, or one it does
/// not allow, is on it; and will not read it while what is in front can
/// show such apps' messages: the notification shade or lock screen, the
/// recent apps, the home app's menus, Settings' notification history, or
/// pop-up notifications turned back on. While the shade or lock screen has
/// focus, it lets only leaving through. Back, home and wake always go
/// through, so whoever drives it can leave. With nothing denied and no
/// allow list, it lets everything through.
pub struct Guard<D> {
    device: D,
    policy: Policy,
    /// The home app's packages, once asked.
    home: tokio::sync::OnceCell<Vec<String>>,
    /// Which of [`QUIET`] held when first checked: those must go on holding.
    quiet: tokio::sync::OnceCell<Vec<bool>>,
}

impl<D: Device> Guard<D> {
    /// `device`, kept to `policy`.
    pub fn new(device: D, policy: Policy) -> Self {
        Self {
            device,
            policy,
            home: tokio::sync::OnceCell::new(),
            quiet: tokio::sync::OnceCell::new(),
        }
    }

    fn refused(why: impl Into<String>) -> ScreenError {
        ScreenError::Refused(why.into())
    }

    /// Why `window` may not be worked, if it may not.
    async fn may_act(&self, window: &Window) -> Result<(), ScreenError> {
        if let Some(why) = &window.unreadable {
            return Err(Self::refused(format!("{why}: press back or home")));
        }
        if let Some(package) = self.policy.denied(window.packages()) {
            return Err(Self::refused(format!(
                "{package} is on the screen, and this hand may not read or work it: press back or home to leave it"
            )));
        }
        if self.policy.allow.is_some() {
            let home = self.home().await?;
            let front = window
                .package()
                .into_iter()
                .chain(window.focus_package.as_deref());
            let shown = window
                .surfaces
                .iter()
                .filter(|surface| !around(surface, home))
                .map(|surface| surface.package.as_str());
            if let Some(package) = front
                .chain(shown)
                .find(|package| !self.policy.allows(package))
            {
                return Err(Self::refused(format!(
                    "{package} is on the screen, and this hand reads and works only {}: press back or home, or launch one of them",
                    self.policy.allow.as_deref().unwrap_or_default().join(", ")
                )));
            }
        }
        Ok(())
    }

    /// Why `window` may not be read, if it may not.
    async fn may_see(&self, window: &Window) -> Result<(), ScreenError> {
        if window.shade() && window.unreadable.is_none() {
            return Err(Self::refused(
                "the notification shade or lock screen is in front, and it can show messages from apps this \
                 hand may not read: press back or home, or unlock the phone, first",
            ));
        }
        self.may_act(window).await?;
        let titles = [window.focus.as_deref(), window.activity.as_deref()];
        if titles
            .iter()
            .flatten()
            .any(|title| title.contains("RecentsActivity"))
        {
            return Err(Self::refused(
                "the recent apps are on the screen, and they can show apps this hand may not read: press home",
            ));
        }
        if let Some(page) = titles
            .iter()
            .flatten()
            .find_map(|title| SETTINGS_PAGES.iter().find(|page| title.contains(**page)))
        {
            return Err(Self::refused(format!(
                "Settings is showing {page}, which shows other apps' messages: press back"
            )));
        }
        if window.package() == Some("com.android.settings")
            && let Some(activity) = window.activity.as_deref()
        {
            let fragments = self.device.fragments(activity, window.task).await?;
            if let Some(page) = fragments
                .iter()
                .find_map(|fragment| SETTINGS_PAGES.iter().find(|page| fragment.contains(**page)))
            {
                return Err(Self::refused(format!(
                    "Settings is showing {page}, which shows other apps' messages: press back"
                )));
            }
        }
        self.still_quiet().await
    }

    /// Whether the settings that keep messages off the screen hold as they
    /// did when first checked.
    async fn still_quiet(&self) -> Result<(), ScreenError> {
        let mut now = Vec::with_capacity(QUIET.len());
        for (namespace, key, quiet) in QUIET {
            let value = self.device.setting(namespace, key).await?;
            now.push(quiet.holds(value.as_deref()));
        }
        let first = self.quiet.get_or_init(|| async { now.clone() }).await;
        for ((held, holds), (namespace, key, quiet)) in first.iter().zip(&now).zip(QUIET) {
            if *held && !holds {
                let want = match quiet {
                    Quiet::Is(value) => format!("back to {value}"),
                    Quiet::IsNot(value) => format!("to anything but {value}"),
                };
                return Err(Self::refused(format!(
                    "{namespace} setting {key} has changed since this hand started, so messages can show on the \
                     screen: the screen is not read until it is set {want}"
                )));
            }
        }
        Ok(())
    }

    async fn home(&self) -> Result<&[String], ScreenError> {
        self.home
            .get_or_try_init(|| self.device.home())
            .await
            .map(Vec::as_slice)
    }

    /// Why the elements read may not be shown, if they may not.
    fn may_show(&self, nodes: &[Node]) -> Result<(), ScreenError> {
        if let Some(package) = self
            .policy
            .denied(nodes.iter().map(|node| node.package.as_str()))
        {
            return Err(Self::refused(format!(
                "{package} came on the screen, and this hand may not read it: press back or home to leave it"
            )));
        }
        if self.policy.allow.is_some()
            && let Some(node) = nodes.iter().find(|node| {
                !node.package.is_empty()
                    && !self.policy.allows(&node.package)
                    && !matches!(node.package.as_str(), "android" | "com.android.systemui")
            })
        {
            return Err(Self::refused(format!(
                "{} came on the screen, and this hand reads only {}",
                node.package,
                self.policy.allow.as_deref().unwrap_or_default().join(", ")
            )));
        }
        if nodes
            .iter()
            .any(|node| HOME_MARKS.iter().any(|mark| node.id.ends_with(mark)))
        {
            return Err(Self::refused(
                "the home app is showing the recent apps, or a menu or notifications of an app, which can show \
                 apps this hand may not read: press back or home",
            ));
        }
        Ok(())
    }
}

impl<D: Device> Device for Guard<D> {
    fn window(&self) -> BoxFuture<'_, Result<Window, ScreenError>> {
        self.device.window()
    }

    fn tree(&self, all: bool) -> BoxFuture<'_, Result<Vec<Node>, ScreenError>> {
        Box::pin(async move {
            if self.policy.open() {
                return self.device.tree(all).await;
            }
            self.may_see(&self.device.window().await?).await?;
            let nodes = self.device.tree(all).await?;
            // The screen may have changed in the seconds the dump took: the
            // elements say whose they are, and what is in front now must be
            // as allowed as what was before.
            self.may_show(&nodes)?;
            self.may_see(&self.device.window().await?).await?;
            Ok(nodes)
        })
    }

    fn capture(&self) -> BoxFuture<'_, Result<Frame, ScreenError>> {
        Box::pin(async move {
            if self.policy.open() {
                return self.device.capture().await;
            }
            let before = self.device.window().await?;
            self.may_see(&before).await?;
            // The home app can show other apps' content that no element
            // names: widgets, menus, the recent apps. Its elements can be
            // read and checked; its pixels cannot.
            let home = self.home().await?;
            if let Some(package) = before
                .package()
                .filter(|package| home.iter().any(|home| home == package))
                .filter(|package| {
                    !self
                        .policy
                        .allow
                        .as_ref()
                        .is_some_and(|allow| allow.iter().any(|a| a == package))
                })
            {
                return Err(Self::refused(format!(
                    "{package}, the home screen, is in front, and its widgets and menus can show apps this hand \
                     may not read: use look there, or open an app first"
                )));
            }
            let frame = self.device.capture().await?;
            // Nothing tells whose pixels they are: what is in front after
            // the capture must be as allowed as what was before it.
            let after = self.device.window().await?;
            if after.package() != before.package() || after.focus != before.focus {
                return Err(Self::refused(
                    "what is in front changed while the screenshot was taken: take it again",
                ));
            }
            self.may_see(&after).await?;
            Ok(frame)
        })
    }

    fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), ScreenError>> {
        Box::pin(async move {
            if self.policy.open() {
                return self.device.act(act).await;
            }
            match act {
                Act::Key(key) if key.leaves() => {}
                Act::Launch(package) => {
                    if self.policy.denied([package.as_str()]).is_some() {
                        return Err(Self::refused(format!("this hand may not open {package}")));
                    }
                    if !self.policy.allows(package) {
                        return Err(Self::refused(format!(
                            "this hand opens only {}",
                            self.policy.allow.as_deref().unwrap_or_default().join(", ")
                        )));
                    }
                }
                act => {
                    let window = self.device.window().await?;
                    if window.shade() {
                        // Only closing it: a swipe up, as on the lock screen.
                        let up = matches!(act, Act::Swipe { from, to, .. } if to.1 < from.1);
                        if !up {
                            return Err(Self::refused(
                                "the notification shade or lock screen is in front: only back, home, wake and a \
                                 swipe up go through",
                            ));
                        }
                    } else {
                        self.may_act(&window).await?;
                    }
                }
            }
            self.device.act(act).await
        })
    }

    fn setting<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ScreenError>> {
        self.device.setting(namespace, key)
    }

    fn home(&self) -> BoxFuture<'_, Result<Vec<String>, ScreenError>> {
        self.device.home()
    }

    fn fragments<'a>(
        &'a self,
        activity: &'a str,
        task: Option<u32>,
    ) -> BoxFuture<'a, Result<Vec<String>, ScreenError>> {
        self.device.fragments(activity, task)
    }
}

/// The `screen` capability: looks at the screen, takes screenshots, and
/// taps, swipes, types, presses keys and launches apps, each answered with
/// the view it led to.
pub struct Screen {
    device: Arc<dyn Device>,
    seen: Mutex<Seen>,
    /// Held through each operation: one at a time, so no two interleave
    /// their checks and actions.
    one: tokio::sync::Mutex<()>,
    /// The most elements one view lists.
    pub max_elements: usize,
    /// About the most bytes of elements one view lists.
    pub max_bytes: usize,
}

/// What the last view showed.
#[derive(Default)]
struct Seen {
    /// Where element `e<i+1>` of the last look is, in pixels. Emptied by
    /// every action, and by a view that could not list them.
    centres: Vec<(u32, u32)>,
    /// The screen's size in pixels, last seen.
    size: Option<(u32, u32)>,
    /// What the last view saw, to tell whether the next one changed.
    signature: Option<Signature>,
}

/// What a view saw, to compare with another.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Signature {
    /// The window in focus, the app in front and the visible packages.
    front: String,
    /// A hash of the elements, when the view listed them.
    elements: Option<u64>,
}

impl Signature {
    /// Whether `self` differs from `before`: in what is in front, and in
    /// the elements when both listed them.
    fn changed_from(&self, before: &Self) -> bool {
        self.front != before.front
            || matches!((self.elements, before.elements), (Some(now), Some(then)) if now != then)
    }
}

/// One view of the screen.
struct View {
    output: Map<String, Value>,
    signature: Signature,
    /// The labels of the elements listed, to wait for.
    labels: Vec<String>,
}

/// The longest one wait may last.
const MAX_WAIT: Duration = Duration::from_secs(15);
/// The longest settle an action may ask for.
const MAX_SETTLE: Duration = Duration::from_secs(3);

impl Screen {
    /// The screen of `device`.
    pub fn new(device: impl Device + 'static) -> Self {
        Self {
            device: Arc::new(device),
            seen: Mutex::default(),
            one: tokio::sync::Mutex::new(()),
            max_elements: 300,
            max_bytes: 16 * 1024,
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is on the screen now: what is in front and, with `look`, the
    /// elements, numbered afresh. `changed` says whether it differs from
    /// the view before.
    async fn view(&self, look: bool, all: bool) -> Result<View, ScreenError> {
        let window = self.device.window().await?;
        let units = Units::new(window.size);
        let mut output = Map::new();
        output.insert(
            "foreground".into(),
            json!(window.activity.as_deref().or(window.package())),
        );
        if let Some(focus) = window.focus.as_deref().filter(|focus| !focus.contains('/')) {
            output.insert("window".into(), json!(focus));
        }
        if window.locked {
            output.insert("locked".into(), json!(true));
        }
        output.insert("screen".into(), json!(units.size()));
        let mut front = format!("{:?}|{:?}", window.focus, window.activity);
        for package in &window.visible {
            front.push('|');
            front.push_str(package);
        }
        let mut signature = Signature {
            front,
            elements: None,
        };
        let mut labels = Vec::new();
        let mut centres = Vec::new();
        if look {
            match self.device.tree(all).await {
                Ok(nodes) => {
                    let shown = tree::shown(&nodes, all, window.size);
                    let written = tree::write(&shown, units, self.max_elements, self.max_bytes);
                    let mut hasher = DefaultHasher::new();
                    written.lines.hash(&mut hasher);
                    signature.elements = Some(hasher.finish());
                    labels = shown
                        .iter()
                        .take(written.centres.len())
                        .flat_map(|shown| {
                            [
                                shown.label.clone(),
                                shown.node.text.clone(),
                                shown.node.description.clone(),
                            ]
                        })
                        .filter(|label| !label.is_empty())
                        .collect();
                    output.insert("elements".into(), json!(written.lines));
                    if written.left_out > 0 {
                        output.insert("leftOut".into(), json!(written.left_out));
                    }
                    centres = written.centres;
                }
                Err(ScreenError::Refused(why)) => {
                    output.insert("refused".into(), json!(why));
                }
                Err(failed) => return Err(failed),
            }
        }
        let mut seen = self.seen();
        if !look {
            // Not looked at: the elements are as last seen, so the next look
            // is told whether they changed since.
            signature.elements = seen.signature.as_ref().and_then(|before| before.elements);
        }
        let changed = seen
            .signature
            .as_ref()
            .is_none_or(|before| signature.changed_from(before));
        output.insert("changed".into(), json!(changed));
        seen.centres = centres;
        seen.size = Some(window.size);
        seen.signature = Some(signature.clone());
        Ok(View {
            output,
            signature,
            labels,
        })
    }

    /// The units of the screen as last seen, or seen now.
    async fn units(&self) -> Result<Units, ScreenError> {
        let known = self.seen().size;
        Ok(Units::new(match known {
            Some(size) => size,
            None => self.device.window().await?.size,
        }))
    }

    /// Where element `id` of the last look is, in pixels.
    fn element(&self, id: &str) -> Result<(u32, u32), ScreenError> {
        let index = id
            .strip_prefix('e')
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                ScreenError::Failed(format!("{id} is not an element id, such as e12"))
            })?;
        let seen = self.seen();
        seen.centres.get(index - 1).copied().ok_or_else(|| {
            ScreenError::Failed(format!(
                "there is no element {id}: element ids last until the next action; look again"
            ))
        })
    }

    async fn point(&self, at: &At) -> Result<(u32, u32), ScreenError> {
        match (&at.element, at.x, at.y) {
            (Some(id), None, None) => self.element(id),
            (None, Some(x), Some(y)) => Ok(self.units().await?.to_native((x, y))),
            _ => Err(ScreenError::Failed(
                "give either element, or both x and y".into(),
            )),
        }
    }

    /// Does `acts` in turn, then waits `settle` and answers with the view.
    async fn act(&self, acts: &[Act], settle: Duration, look: bool) -> Result<Value, ScreenError> {
        self.seen().centres.clear();
        for (index, act) in acts.iter().enumerate() {
            if index > 0 {
                sleep(Duration::from_millis(300)).await;
            }
            if let Err(error) = self.device.act(act).await {
                // What was done is done: say so, or it may be done twice.
                return Err(match (index, error) {
                    (0, error) => error,
                    (done, ScreenError::Refused(why)) => ScreenError::Refused(format!(
                        "after {done} of {} steps ran: {why}",
                        acts.len()
                    )),
                    (done, ScreenError::Failed(why)) => ScreenError::Failed(format!(
                        "after {done} of {} steps ran: {why}",
                        acts.len()
                    )),
                });
            }
        }
        sleep(settle.min(MAX_SETTLE)).await;
        // The action is done whatever the view after it: a view that fails
        // is said in the answer, never as the action's failure, or the
        // action may be done again.
        let failed = match self.view(look, false).await {
            Ok(view) => return Ok(Value::Object(view.output)),
            Err(error) => error.to_string(),
        };
        if look && let Ok(view) = self.view(false, false).await {
            let mut output = view.output;
            output.insert("lookFailed".into(), json!(failed));
            return Ok(Value::Object(output));
        }
        Ok(json!({"done": true, "viewFailed": failed}))
    }

    async fn look(&self, input: Look) -> Result<Value, ScreenError> {
        Ok(Value::Object(self.view(true, input.all).await?.output))
    }

    async fn screenshot(&self, input: Shot) -> Result<Reply, ScreenError> {
        let frame = self.device.capture().await?;
        let units = Units::new((frame.width, frame.height));
        self.seen().size = Some((frame.width, frame.height));
        let (crop, region) = match input.region {
            None => (Rect::of(0, 0, frame.width, frame.height), None),
            Some([x, y, width, height]) => {
                if width == 0 || height == 0 {
                    return Err(ScreenError::Failed(
                        "a region needs a width and a height".into(),
                    ));
                }
                let (left, top) = units.to_native((x, y));
                let (right, bottom) =
                    units.to_edge((x.saturating_add(width), y.saturating_add(height)));
                let crop = Rect::of(
                    left,
                    top,
                    right.saturating_sub(left).max(1),
                    bottom.saturating_sub(top).max(1),
                );
                (
                    crop.within(frame.width, frame.height),
                    Some([x, y, width, height]),
                )
            }
        };
        let fit = Units::new((crop.width, crop.height));
        let (width, height) = fit.from_native((crop.width, crop.height));
        // Millions of pixels: off the runtime, which the hand's connection
        // shares.
        let media = tokio::task::spawn_blocking(move || {
            let shrunk = image::shrink(&frame, crop, width, height);
            let png = image::png(&shrunk);
            Media {
                media_type: "image/png".into(),
                width: shrunk.width,
                height: shrunk.height,
                data: base64::engine::general_purpose::STANDARD.encode(png),
            }
        })
        .await
        .map_err(|error| ScreenError::Failed(format!("encoding the screenshot failed: {error}")))?;
        if let Some(problem) = media.problem() {
            return Err(ScreenError::Failed(problem));
        }
        let mut output = json!({"screen": units.size(), "image": [media.width, media.height]});
        if let Some(region) = region {
            output["region"] = json!(region);
        }
        Ok(Reply::shown(output, vec![media]))
    }

    async fn wait(&self, input: Wait) -> Result<Value, ScreenError> {
        let look = input.look.unwrap_or(true);
        if !look && (input.text.is_some() || input.gone.is_some()) {
            return Err(ScreenError::Failed("waiting for text needs look".into()));
        }
        let deadline =
            Instant::now() + Duration::from_millis(input.ms.unwrap_or(5000)).min(MAX_WAIT);
        let last = self.seen().signature.clone();
        let baseline = match last {
            Some(signature) => signature,
            None => self.view(look, false).await?.signature,
        };
        let found = |view: &View, text: &str| {
            let text = text.to_lowercase();
            view.labels
                .iter()
                .any(|label| label.to_lowercase().contains(&text))
        };
        loop {
            let started = Instant::now();
            let view = self.view(look, false).await?;
            let took = started.elapsed();
            let met = if view.output.contains_key("refused") {
                Some("refused")
            } else if let Some(text) = &input.text {
                found(&view, text).then_some("appeared")
            } else if let Some(gone) = &input.gone {
                (!found(&view, gone)).then_some("gone")
            } else {
                view.signature.changed_from(&baseline).then_some("changed")
            };
            // Another view would end past the deadline if it took as long as
            // this one: the wait ends with this one.
            let left = deadline.saturating_duration_since(Instant::now());
            if met.is_some() || left <= took {
                let mut output = view.output;
                output.insert("met".into(), json!(met.unwrap_or("timeout")));
                return Ok(Value::Object(output));
            }
            sleep(Duration::from_millis(250).min(left.checked_sub(took).unwrap())).await;
        }
    }

    async fn call_inner(&self, operation: &str, input: Value) -> Result<Reply, ScreenError> {
        let failed = |reply: Reply| match reply {
            Reply::Error(error) => ScreenError::Failed(error),
            _ => ScreenError::Failed(String::new()),
        };
        let output = match operation {
            "look" => {
                self.look(mensor_hand::input(operation, input).map_err(failed)?)
                    .await?
            }
            "screenshot" => {
                return self
                    .screenshot(mensor_hand::input(operation, input).map_err(failed)?)
                    .await;
            }
            "wait" => {
                self.wait(mensor_hand::input(operation, input).map_err(failed)?)
                    .await?
            }
            "tap" => {
                let tap: Tap = mensor_hand::input(operation, input).map_err(failed)?;
                let (x, y) = self.point(&tap.at).await?;
                self.act(&[Act::Tap { x, y }], tap.then.settle(400), tap.then.look())
                    .await?
            }
            "swipe" => {
                let swipe: Swipe = mensor_hand::input(operation, input).map_err(failed)?;
                let units = self.units().await?;
                let ms = swipe.ms.unwrap_or(300).clamp(1, 5000);
                let act = Act::Swipe {
                    from: units.to_native((swipe.from[0], swipe.from[1])),
                    to: units.to_native((swipe.to[0], swipe.to[1])),
                    ms,
                };
                self.act(&[act], swipe.then.settle(400), swipe.then.look())
                    .await?
            }
            "type" => {
                let typed: Type = mensor_hand::input(operation, input).map_err(failed)?;
                check_text(&typed.text)?;
                let mut acts = Vec::new();
                if let Some(id) = &typed.element {
                    let (x, y) = self.element(id)?;
                    acts.push(Act::Tap { x, y });
                }
                acts.push(Act::Text(typed.text));
                if typed.submit {
                    acts.push(Act::Key(Key::Enter));
                }
                self.act(&acts, typed.then.settle(400), typed.then.look())
                    .await?
            }
            "key" => {
                let key: Press = mensor_hand::input(operation, input).map_err(failed)?;
                self.act(&[Act::Key(key.key)], key.then.settle(400), key.then.look())
                    .await?
            }
            "launch" => {
                let launch: Launch = mensor_hand::input(operation, input).map_err(failed)?;
                if !valid_package(&launch.package) {
                    return Err(ScreenError::Failed(format!(
                        "{} is not a package name",
                        launch.package
                    )));
                }
                self.act(
                    &[Act::Launch(launch.package)],
                    launch.then.settle(1500),
                    launch.then.look(),
                )
                .await?
            }
            other => {
                return Err(ScreenError::Failed(format!(
                    "screen has no operation named {other}"
                )));
            }
        };
        Ok(Reply::Output(output))
    }
}

fn check_text(text: &str) -> Result<(), ScreenError> {
    if text.is_empty() || text.len() > 500 {
        return Err(ScreenError::Failed("text is 1 to 500 characters".into()));
    }
    if let Some(c) = text.chars().find(|c| !(' '..='~').contains(c)) {
        return Err(ScreenError::Failed(format!(
            "{c:?} cannot be typed: only printable ASCII can, without newlines (use key enter)"
        )));
    }
    if text.contains("%s") {
        return Err(ScreenError::Failed(
            "%s cannot be typed: Android reads it as a space".into(),
        ));
    }
    Ok(())
}

fn valid_package(package: &str) -> bool {
    !package.is_empty()
        && package.len() <= 255
        && package.contains('.')
        && package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Look {
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shot {
    region: Option<[u32; 4]>,
}

/// What follows an action.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Then {
    look: Option<bool>,
    settle_ms: Option<u64>,
}

impl Then {
    fn look(&self) -> bool {
        self.look.unwrap_or(true)
    }

    fn settle(&self, default_ms: u64) -> Duration {
        Duration::from_millis(self.settle_ms.unwrap_or(default_ms))
    }
}

#[derive(Deserialize)]
struct At {
    element: Option<String>,
    x: Option<u32>,
    y: Option<u32>,
}

#[derive(Deserialize)]
struct Tap {
    #[serde(flatten)]
    at: At,
    #[serde(flatten)]
    then: Then,
}

#[derive(Deserialize)]
struct Swipe {
    from: [u32; 2],
    to: [u32; 2],
    ms: Option<u32>,
    #[serde(flatten)]
    then: Then,
}

#[derive(Deserialize)]
struct Type {
    text: String,
    element: Option<String>,
    #[serde(default)]
    submit: bool,
    #[serde(flatten)]
    then: Then,
}

#[derive(Deserialize)]
struct Press {
    key: Key,
    #[serde(flatten)]
    then: Then,
}

#[derive(Deserialize)]
struct Launch {
    package: String,
    #[serde(flatten)]
    then: Then,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    text: Option<String>,
    gone: Option<String>,
    ms: Option<u64>,
    look: Option<bool>,
}

/// The fields every action takes, besides its own.
fn then_properties() -> Map<String, Value> {
    let Value::Object(map) = json!({
        "look": {"type": "boolean", "description": "Answer with the elements on the screen after the action (default true). False answers with only what is in front, and saves about 2.5 s."},
        "settleMs": {"type": "integer", "description": "How long to wait after the action before looking, in ms (at most 3000)."},
    }) else {
        unreachable!("a literal object")
    };
    map
}

fn operation(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    then: bool,
) -> OperationDecl {
    let Value::Object(mut properties) = properties else {
        unreachable!("properties are an object")
    };
    if then {
        properties.extend(then_properties());
    }
    OperationDecl {
        name: name.into(),
        description: description.into(),
        input: json!({"type": "object", "properties": properties, "required": required}),
    }
}

const VIEW: &str = "Answers with the view after it: what is in front, whether it changed, and the elements as `look` gives them.";

impl Capability for Screen {
    fn declare(&self) -> CapabilityDecl {
        let point = json!({
            "element": {"type": "string", "description": "An element id from the last view, such as e12."},
            "x": {"type": "integer", "description": "Across, in screen units."},
            "y": {"type": "integer", "description": "Down, in screen units."},
        });
        CapabilityDecl {
            name: "screen".into(),
            operations: vec![
                operation(
                    "look",
                    "What is on the screen: the app in front, and its elements, one a line, as `e12 button \"Install\" \
                     @x,y click`, centred at x,y in screen units (the pixels of a full screenshot). Ids last until \
                     the next action. Takes about 2.5 s.",
                    json!({"all": {"type": "boolean", "description": "List layout elements too."}}),
                    &[],
                    false,
                ),
                operation(
                    "screenshot",
                    "A PNG of the screen, its longer edge at most 1568 pixels: one pixel a screen unit. Use `look` \
                     first: it is text, and cheaper.",
                    json!({"region": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4,
                        "description": "Only [x, y, width, height] of the screen, in screen units, shown in more detail."}}),
                    &[],
                    false,
                ),
                operation(
                    "tap",
                    &format!("Tap an element or a point. {VIEW}"),
                    point,
                    &[],
                    true,
                ),
                operation(
                    "swipe",
                    &format!("Swipe between two points in screen units, to scroll or drag. {VIEW}"),
                    json!({
                        "from": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                        "to": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                        "ms": {"type": "integer", "description": "How long the swipe takes (default 300, at most 5000)."},
                    }),
                    &["from", "to"],
                    true,
                ),
                operation(
                    "type",
                    &format!(
                        "Type printable ASCII text into the focused field, or into an element, tapped first. {VIEW}"
                    ),
                    json!({
                        "text": {"type": "string"},
                        "element": {"type": "string", "description": "An element id to tap first."},
                        "submit": {"type": "boolean", "description": "Press enter after."},
                    }),
                    &["text"],
                    true,
                ),
                operation(
                    "key",
                    &format!("Press a key. {VIEW}"),
                    json!({"key": {"type": "string", "enum": Key::NAMES}}),
                    &["key"],
                    true,
                ),
                operation(
                    "launch",
                    &format!(
                        "Open an app by its package name, such as com.android.settings. {VIEW}"
                    ),
                    json!({"package": {"type": "string"}}),
                    &["package"],
                    true,
                ),
                operation(
                    "wait",
                    "Wait until the screen changes, or until a text appears or is gone, for at most ms (default \
                     5000, at most 15000). Answers with the view, and `met`: changed, appeared, gone, refused or \
                     timeout.",
                    json!({
                        "text": {"type": "string", "description": "Wait until an element shows this text."},
                        "gone": {"type": "string", "description": "Wait until no element shows this text."},
                        "ms": {"type": "integer"},
                        "look": {"type": "boolean", "description": "Watch the elements (default). False watches only what is in front, and polls faster."},
                    }),
                    &[],
                    false,
                ),
            ],
        }
    }

    fn call(&self, operation: &str, input: Value) -> CallFuture<'_> {
        let operation = operation.to_owned();
        Box::pin(async move {
            let _one = self.one.lock().await;
            match self.call_inner(&operation, input).await {
                Ok(reply) => reply,
                Err(ScreenError::Refused(why)) => Reply::Error(format!("refused: {why}")),
                Err(ScreenError::Failed(why)) => Reply::Error(why),
            }
        })
    }
}

#[cfg(test)]
mod tests;
