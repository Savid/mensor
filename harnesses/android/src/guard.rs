//! The policy that applies to a request, the startup policy as the request narrows it, enforced mechanically on every
//! read and every act.
//!
//! With an allow list, the screen is read and worked only while nothing but those apps (and the system's bars, the
//! keyboard and the home app's taskbar) is on it. A deny list refuses while a denied app, or one under it, is on it.
//! With either, the screen is not read while what is in front can show other apps' content: the notification shade
//! or lock screen, the recent apps, the home app's menus, Settings' notification history and conversation pages, or
//! once pop-up notifications or Do Not Disturb have been turned back from how they were when first checked. While the
//! shade or lock screen has focus only back, home, wake and a swipe up go through; back, home and wake always do, so
//! the caller can leave. Windows that cannot be read are refused. With neither list, everything goes through.

use crate::device::{Act, Android, Key};
use crate::run::Run;
use crate::tree::Node;
use crate::window::{self, Surface, Window};

/// Why the screen was not read or worked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The policy would not let it be: nothing was done.
    Refused(String),
    /// The device could not do it.
    Failed(String),
}

impl From<String> for Problem {
    fn from(why: String) -> Problem {
        Problem::Failed(why)
    }
}

/// The packages a request passes: denied, and when set, the only ones allowed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Packages refused.
    pub deny: Vec<String>,
    /// When set, the only packages passed.
    pub allow: Option<Vec<String>>,
}

impl Policy {
    /// From the lists as given, each entry trimmed. An allow list given but left empty allows nothing.
    pub fn new(deny: &[&str], allow: Option<&[&str]>) -> Policy {
        let names = |list: &[&str]| -> Vec<String> {
            list.iter()
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect()
        };
        Policy {
            deny: names(deny),
            allow: allow.map(names),
        }
    }

    /// Whether it passes every package: nothing denied, and no allow list.
    pub fn open(&self) -> bool {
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

    /// Why `package` may not be launched under this policy, if it may not.
    pub fn launch_refused(&self, package: &str) -> Option<String> {
        if self.open() {
            return None;
        }
        if self.denied([package]).is_some() {
            return Some(format!("{package} is denied"));
        }
        if !self.allows(package) {
            return Some(format!(
                "{package} is not allowed: only {} are",
                self.allowed()
            ));
        }
        None
    }

    fn allowed(&self) -> String {
        self.allow.as_deref().unwrap_or_default().join(", ")
    }
}

/// Whether `package` is `name`, or under it: `name.` followed by more.
fn under(package: &str, name: &str) -> bool {
    package == name
        || package
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Windows that are on the screen around any app: the system's own, the status and navigation bars, the wallpaper,
/// the keyboard, and the home app's taskbar. The shade is not one, nor is any app's activity.
fn around(surface: &Surface, home: &[String]) -> bool {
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

/// Element ids of the home app's that mean it shows the recent apps, a menu of an app's shortcuts, or an app's
/// notifications.
const HOME_MARKS: &[&str] = &[
    ":id/overview_panel",
    ":id/task_thumbnail",
    ":id/snapshot",
    ":id/popup_container",
    ":id/deep_shortcuts_container",
    ":id/notification_container",
    ":id/notification_view",
];

/// Pages of Settings that show other apps' notifications or conversations: in the activity's name, or a fragment's.
const SETTINGS_PAGES: &[&str] = &[
    "NotificationHistory",
    "ConversationListSettings",
    "NotificationStation",
];

/// Settings that keep other apps' content off the screen, and the value each holds while it does: pop-up
/// notifications off, and Do Not Disturb on.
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
            Quiet::Is(want) => value == Some(want),
            Quiet::IsNot(not) => value.is_some_and(|value| value != not),
        }
    }
}

/// What the guard remembers for the daemon's life: the home app, and which quiet settings held when first checked.
#[derive(Debug, Default)]
pub struct Guard {
    home: Option<Vec<String>>,
    quiet: Option<Vec<bool>>,
}

fn refused<T>(why: impl Into<String>) -> Result<T, Problem> {
    Err(Problem::Refused(why.into()))
}

impl Guard {
    /// The home app's packages, asked once.
    pub fn home<R: Run>(&mut self, device: &mut Android<R>) -> Result<Vec<String>, Problem> {
        if let Some(home) = &self.home {
            return Ok(home.clone());
        }
        let home = device.home()?;
        self.home = Some(home.clone());
        Ok(home)
    }

    /// Why `window` may not be worked, if it may not.
    pub fn may_act<R: Run>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        window: &Window,
    ) -> Result<(), Problem> {
        if policy.open() {
            return Ok(());
        }
        if let Some(why) = &window.unreadable {
            return refused(format!("{why}: press back or home"));
        }
        if let Some(package) = policy.denied(window.packages()) {
            return refused(format!(
                "{package} is on the screen, and it is denied: press back or home to leave it"
            ));
        }
        if policy.allow.is_some() {
            let home = self.home(device)?;
            let front = window
                .package()
                .into_iter()
                .chain(window.focus_package.as_deref());
            let shown = window
                .surfaces
                .iter()
                .filter(|surface| !around(surface, &home))
                .map(|surface| surface.package.as_str());
            if let Some(package) = front.chain(shown).find(|package| !policy.allows(package)) {
                return refused(format!(
                    "{package} is on the screen, and only {} are allowed: press back or home, or launch one of them",
                    policy.allowed()
                ));
            }
        }
        Ok(())
    }

    /// Why `window` may not be read, if it may not.
    pub fn may_see<R: Run>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        window: &Window,
    ) -> Result<(), Problem> {
        if policy.open() {
            return Ok(());
        }
        if window.shade() && window.unreadable.is_none() {
            return refused(
                "the notification shade or lock screen is in front, and it can show other apps' content: press \
                 back or home, or unlock the device, first",
            );
        }
        self.may_act(device, policy, window)?;
        let titles = [window.focus.as_deref(), window.activity.as_deref()];
        if titles
            .iter()
            .flatten()
            .any(|title| title.contains("RecentsActivity"))
        {
            return refused(
                "the recent apps are on the screen, and they can show other apps: press home",
            );
        }
        let page = |name: &str| SETTINGS_PAGES.iter().find(|page| name.contains(**page));
        if let Some(page) = titles.iter().flatten().find_map(|title| page(title)) {
            return refused(format!(
                "Settings is showing {page}, which shows other apps' content: press back"
            ));
        }
        if window.package() == Some("com.android.settings")
            && let Some(activity) = window.activity.as_deref()
        {
            let fragments = device.fragments(activity, window.task)?;
            if let Some(page) = fragments.iter().find_map(|fragment| page(fragment)) {
                return refused(format!(
                    "Settings is showing {page}, which shows other apps' content: press back"
                ));
            }
        }
        self.still_quiet(device)
    }

    /// Whether the settings that keep other apps' content off the screen hold as they did when first checked.
    fn still_quiet<R: Run>(&mut self, device: &mut Android<R>) -> Result<(), Problem> {
        let mut now = Vec::with_capacity(QUIET.len());
        for (namespace, key, quiet) in QUIET {
            let value = device.setting(namespace, key)?;
            now.push(quiet.holds(value.as_deref()));
        }
        let first = self.quiet.get_or_insert_with(|| now.clone());
        for ((held, holds), (namespace, key, quiet)) in first.iter().zip(&now).zip(QUIET) {
            if *held && !holds {
                let want = match quiet {
                    Quiet::Is(value) => format!("back to {value}"),
                    Quiet::IsNot(value) => format!("to anything but {value}"),
                };
                return refused(format!(
                    "{namespace} setting {key} has changed since this session first checked it, so other apps' \
                     content can show on the screen: the screen is not read until it is set {want}"
                ));
            }
        }
        Ok(())
    }

    /// Why the elements read may not be shown, if they may not.
    fn may_show(policy: &Policy, nodes: &[Node]) -> Result<(), Problem> {
        if policy.open() {
            return Ok(());
        }
        if let Some(package) = policy.denied(nodes.iter().map(|node| node.package.as_str())) {
            return refused(format!(
                "{package} came on the screen, and it is denied: press back or home to leave it"
            ));
        }
        if policy.allow.is_some()
            && let Some(node) = nodes.iter().find(|node| {
                !node.package.is_empty()
                    && !policy.allows(&node.package)
                    && !matches!(node.package.as_str(), "android" | "com.android.systemui")
            })
        {
            return refused(format!(
                "{} came on the screen, and only {} are allowed",
                node.package,
                policy.allowed()
            ));
        }
        if nodes
            .iter()
            .any(|node| HOME_MARKS.iter().any(|mark| node.id.ends_with(mark)))
        {
            return refused(
                "the home app is showing the recent apps, or a menu or notifications of an app, which can show \
                 other apps: press back or home",
            );
        }
        Ok(())
    }

    /// The elements on the screen, if the policy lets them be read. The screen may change in the seconds the dump
    /// takes: the elements say whose they are, and what is in front after must be as allowed as what was before.
    /// The elements, read only when what is in front, `before` (read just now), may be seen, and given only when it
    /// still may after.
    pub fn tree<R: Run>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        all: bool,
        before: &Window,
    ) -> Result<Vec<Node>, Problem> {
        if policy.open() {
            let mut nodes = device.tree(all)?;
            device.add_page(&mut nodes, before);
            return Ok(nodes);
        }
        self.may_see(device, policy, before)?;
        let mut nodes = device.tree(all)?;
        device.add_page(&mut nodes, before);
        Guard::may_show(policy, &nodes)?;
        let after = device.window()?;
        self.may_see(device, policy, &after)?;
        Ok(nodes)
    }

    /// The screen's pixels into `frame`, if the policy lets them be read. Nothing says whose pixels they are, so the
    /// home screen, whose widgets and menus can show other apps, is not captured unless the home app is allowed, and
    /// what is in front must be the same after the capture as before it.
    /// The screen's pixels, taken by `take` from the device and what is in front, when the policy lets them be; and
    /// what is in front after.
    pub fn capture<R: Run, T>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        take: impl FnOnce(&mut Android<R>, &Window) -> Result<T, String>,
    ) -> Result<(T, Window), Problem> {
        let before = device.window()?;
        if policy.open() {
            let taken = take(device, &before)?;
            return Ok((taken, before));
        }
        self.may_see(device, policy, &before)?;
        let home = self.home(device)?;
        if let Some(package) = before
            .package()
            .filter(|package| home.iter().any(|home| home == package))
            .filter(|package| {
                !policy
                    .allow
                    .as_ref()
                    .is_some_and(|allow| allow.iter().any(|a| a == package))
            })
        {
            return refused(format!(
                "{package}, the home screen, is in front, and its widgets and menus can show other apps: use look \
                 there, or open an app first"
            ));
        }
        let taken = take(device, &before)?;
        let after = device.window()?;
        if after.package() != before.package() || after.focus != before.focus {
            return refused(
                "what is in front changed while the screenshot was taken: take it again",
            );
        }
        self.may_see(device, policy, &after)?;
        Ok((taken, after))
    }

    /// Does `act` when the policy lets it be done on what is in front: `seen` when the caller read that just now,
    /// with nothing done since, else read here.
    pub fn act<R: Run>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        act: &Act,
        seen: Option<&Window>,
    ) -> Result<(), Problem> {
        if policy.open() {
            return Ok(device.act(act)?);
        }
        match act {
            Act::Key(key) if key.leaves() => {}
            Act::Key(Key::Recents) => {
                return refused(
                    "the recent apps show other apps, so recents is not pressed while a deny or allow list is set",
                );
            }
            Act::Launch { package, .. } | Act::Open { package, .. } => {
                if let Some(why) = policy.launch_refused(package) {
                    return refused(why);
                }
            }
            act => {
                let window = match seen {
                    Some(window) => window.clone(),
                    None => device.window()?,
                };
                if window.shade() {
                    // Only closing it: a swipe up, as on the lock screen.
                    let up = matches!(act, Act::Swipe { from, to, .. } if to.1 < from.1);
                    if !up {
                        return refused(
                            "the notification shade or lock screen is in front: only back, home, wake and a swipe \
                             up go through",
                        );
                    }
                } else {
                    self.may_act(device, policy, &window)?;
                }
            }
        }
        Ok(device.act(act)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_trimmed_and_denies_the_packages_under_each() {
        let policy = Policy::new(&[" org.example.chat ", ""], None);
        assert_eq!(policy.deny, ["org.example.chat"]);
        assert_eq!(policy.allow, None);
        assert_eq!(
            policy.denied(["org.example.chat.web"]),
            Some("org.example.chat.web")
        );
        assert_eq!(policy.denied(["org.example.chatx"]), None);
        assert_eq!(policy.denied(["org.example"]), None);
        assert!(Policy::new(&[], None).open());
        let blank = Policy::new(&[], Some(&[" "]));
        assert!(!blank.open() && !blank.allows("com.android.settings"));
        let allow = Policy::new(&[], Some(&["com.android.settings"]));
        assert!(allow.allows("com.android.settings"));
        assert!(!allow.allows("com.android.settings.intelligence"));
    }

    #[test]
    fn the_bars_the_keyboard_and_the_taskbar_are_around_any_app() {
        let home = vec!["com.android.launcher3".to_owned()];
        let s = |package: &str, title: &str| Surface {
            package: package.into(),
            title: title.into(),
        };
        assert!(around(&s("com.android.systemui", "StatusBar"), &home));
        assert!(!around(&s("com.android.systemui", window::SHADE), &home));
        assert!(around(&s("android", "ShellDropTarget"), &home));
        assert!(around(
            &s("com.google.android.inputmethod.latin", "InputMethod"),
            &home
        ));
        assert!(around(&s("com.android.launcher3", "Taskbar"), &home));
        assert!(!around(&s("org.example", "Taskbar"), &home));
        assert!(!around(
            &s("com.android.launcher3", "com.android.launcher3/.Launcher"),
            &home
        ));
    }
}
