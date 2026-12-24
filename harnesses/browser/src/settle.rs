//! Waiting for what an action started: an answer a dialog may hold up, a page to load, a move within a page.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::cdp::{Event, Events};
use crate::methods::{FrameEvent, FrameNavigated};
use crate::watch::Tab;

/// How long after an action a navigation it started is looked for.
const SETTLE: Duration = Duration::from_millis(400);

/// Events of one action, with those read while waiting for an answer kept for later.
pub(crate) struct Watch {
    pub(crate) events: Events,
    pub(crate) kept: VecDeque<Event>,
}

impl Watch {
    pub(crate) fn next_event(&mut self, until: Instant) -> Option<Event> {
        self.kept
            .pop_front()
            .or_else(|| self.events.next_event(until))
    }
}

/// How a request that a dialog may hold up ended.
pub(crate) enum Asked<T> {
    Answer(T),
    /// The page opened a dialog, which holds up the page until it is answered.
    Dialog,
    /// Time ran out.
    Late,
}

/// How a navigation an action may have started ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    Done,
    Loading,
    Dialog,
}

/// Whether `event` is of the main frame of `tab`.
pub(crate) fn main_frame(event: &Event, tab: &Tab) -> bool {
    event.session.as_deref() == Some(tab.session.as_str())
        && serde_json::from_value::<FrameEvent>(event.params.clone())
            .is_ok_and(|frame| frame.frame_id == tab.target)
}

pub(crate) fn dialog_opened(event: &Event, tab: &Tab) -> bool {
    event.method == "Page.javascriptDialogOpening"
        && event.session.as_deref() == Some(tab.session.as_str())
}

/// Waits until the page in `tab` has loaded, or moved within its document, or `until`. With `loader`, only the
/// document of that loader counts, or one it sent the tab on to: an error page of an earlier navigation may finish
/// loading first.
pub(crate) fn loaded(
    watch: &mut Watch,
    tab: &Tab,
    loader: Option<&str>,
    until: Instant,
) -> Settled {
    let mut ours = loader.is_none();
    while let Some(event) = watch.next_event(until) {
        if dialog_opened(&event, tab) {
            return Settled::Dialog;
        }
        ours = ours || shown(&event, tab).is_some_and(|l| Some(l.as_str()) == loader);
        let done = match event.method.as_str() {
            "Page.loadEventFired" => event.session.as_deref() == Some(tab.session.as_str()),
            // A move within the document loads nothing, and a frame that stops loading is as loaded as it gets.
            "Page.navigatedWithinDocument" | "Page.frameStoppedLoading" => main_frame(&event, tab),
            _ => false,
        };
        if done && ours {
            return Settled::Done;
        }
    }
    Settled::Loading
}

/// The loader of the new document `event` says `tab` shows, if it does.
fn shown(event: &Event, tab: &Tab) -> Option<String> {
    if event.method != "Page.frameNavigated"
        || event.session.as_deref() != Some(tab.session.as_str())
    {
        return None;
    }
    let navigated = serde_json::from_value::<FrameNavigated>(event.params.clone()).ok()?;
    (navigated.frame.id == tab.target).then_some(navigated.frame.loader_id)
}

/// Whether `event` says the main frame of `tab` shows a new document, or a new place in its document.
pub(crate) fn main_shows(event: &Event, tab: &Tab) -> bool {
    event.method == "Page.navigatedWithinDocument" && main_frame(event, tab)
        || shown(event, tab).is_some()
}

/// Waits until [`main_shows`], or `until`.
pub(crate) fn navigated(watch: &mut Watch, tab: &Tab, until: Instant) -> Settled {
    while let Some(event) = watch.next_event(until) {
        if dialog_opened(&event, tab) {
            return Settled::Dialog;
        }
        if main_shows(&event, tab) {
            return Settled::Done;
        }
    }
    Settled::Loading
}

/// After an action: if it started loading a new page in `tab`, waits for it to load, until `until`.
pub(crate) fn settle(watch: &mut Watch, tab: &Tab, until: Instant) -> Settled {
    let look = (Instant::now() + SETTLE).min(until);
    while let Some(event) = watch.next_event(look) {
        if dialog_opened(&event, tab) {
            return Settled::Dialog;
        }
        match event.method.as_str() {
            "Page.navigatedWithinDocument" if main_frame(&event, tab) => return Settled::Done,
            "Page.frameRequestedNavigation" | "Page.frameStartedLoading"
                if main_frame(&event, tab) =>
            {
                return loaded(watch, tab, None, until);
            }
            _ => {}
        }
    }
    Settled::Done
}
