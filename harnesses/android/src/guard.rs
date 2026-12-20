//! The startup policy's deny list, enforced mechanically on every read and every act: while a denied app, or one
//! under it, is on the screen, the screen is not read or worked, but back, home and wake always go through, so the
//! caller can leave. While a deny list is set, windows that cannot be read are refused. Without one, everything goes
//! through.

use crate::device::{Act, Android, Incomplete};
use crate::run::Run;
use crate::tree::Node;
use crate::window::Window;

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

/// The packages refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// The packages, each trimmed.
    pub deny: Vec<String>,
}

impl Policy {
    /// From the list as given, each entry trimmed.
    pub fn new(deny: &[&str]) -> Policy {
        Policy {
            deny: deny
                .iter()
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect(),
        }
    }

    /// Whether it passes every package.
    pub fn open(&self) -> bool {
        self.deny.is_empty()
    }

    /// The first of `packages` that is denied: named, or under one that is.
    fn denied<'a>(&self, packages: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        packages
            .into_iter()
            .find(|package| self.deny.iter().any(|denied| under(package, denied)))
    }

    /// Why `package` may not be launched, if it may not.
    pub fn launch_refused(&self, package: &str) -> Option<String> {
        self.denied([package])
            .map(|package| format!("{package} is denied"))
    }

    /// Why `window` may not be read or worked, if it may not.
    fn may_act(&self, window: &Window) -> Result<(), Problem> {
        if self.open() {
            return Ok(());
        }
        if let Some(why) = &window.unreadable {
            return refused(format!("{why}: press back or home"));
        }
        if let Some(package) = self.denied(window.packages()) {
            return refused(format!(
                "{package} is on the screen, and it is denied: press back or home to leave it"
            ));
        }
        Ok(())
    }
}

/// Whether `package` is `name`, or under it: `name.` followed by more.
fn under(package: &str, name: &str) -> bool {
    package == name
        || package
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn refused<T>(why: impl Into<String>) -> Result<T, Problem> {
    Err(Problem::Refused(why.into()))
}

/// Holds reads and acts to the policy.
#[derive(Debug, Default)]
pub struct Guard;

impl Guard {
    /// Why `window` may not be worked, if it may not.
    pub fn may_act(&self, policy: &Policy, window: &Window) -> Result<(), Problem> {
        policy.may_act(window)
    }

    /// The elements on the screen, read only when what is in front, `before` (read just now), may be, and given only
    /// when no denied app came on the screen while they were read.
    pub fn tree<R: Run>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        all: bool,
        before: &Window,
    ) -> Result<Vec<Node>, Problem> {
        policy.may_act(before)?;
        let mut nodes = device.tree(all)?;
        // Match Chrome's address bar before suppressing unclassified
        // editable values in uiautomator output.
        device.add_page(&mut nodes, before);
        if device.settled.is_none() && crate::tree::redact_fallback(&mut nodes) {
            device.incomplete.get_or_insert(Incomplete::Redacted);
        }
        if policy.open() {
            return Ok(nodes);
        }
        if let Some(package) = policy.denied(nodes.iter().map(|node| node.package.as_str())) {
            return refused(format!(
                "{package} came on the screen, and it is denied: press back or home to leave it"
            ));
        }
        policy.may_act(&device.window()?)?;
        Ok(nodes)
    }

    /// The screen's pixels, taken by `take` from the device and what is in front, when the policy lets them be; and
    /// what is in front after.
    pub fn capture<R: Run, T>(
        &mut self,
        device: &mut Android<R>,
        policy: &Policy,
        take: impl FnOnce(&mut Android<R>, &Window) -> Result<T, String>,
    ) -> Result<(T, Window), Problem> {
        let before = device.window()?;
        policy.may_act(&before)?;
        let taken = take(device, &before)?;
        if policy.open() {
            return Ok((taken, before));
        }
        let after = device.window()?;
        policy.may_act(&after)?;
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
            Act::Launch { package, .. } | Act::Open { package, .. } => {
                if let Some(why) = policy.launch_refused(package) {
                    return refused(why);
                }
            }
            _ => {
                let window = match seen {
                    Some(window) => window.clone(),
                    None => device.window()?,
                };
                policy.may_act(&window)?;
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
        let policy = Policy::new(&[" org.example.chat ", ""]);
        assert_eq!(policy.deny, ["org.example.chat"]);
        assert_eq!(
            policy.denied(["org.example.chat.web"]),
            Some("org.example.chat.web")
        );
        assert_eq!(policy.denied(["org.example.chatx"]), None);
        assert_eq!(policy.denied(["org.example"]), None);
        assert!(Policy::new(&[]).open());
    }
}
