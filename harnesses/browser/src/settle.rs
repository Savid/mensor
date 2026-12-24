//! Waiting for what an action started: an answer a dialog may hold up, a page to load, a move within a page.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::cdp::{Client, Event, Events};
use crate::methods::{DisableNetwork, EnableNetwork, FrameEvent, FrameNavigated, RequestEvent};
use crate::watch::Tab;

/// How long after an action what it started is looked for: a navigation, or a request of a script's.
pub(crate) const SETTLE: Duration = Duration::from_millis(400);

/// The same after a scroll, which starts what it does with the next frame.
pub(crate) const SCROLLED: Duration = Duration::from_millis(100);

/// How long after the last such request another may follow it.
const NEXT: Duration = Duration::from_millis(100);

/// The longest an action waits for such requests: some never end.
const FETCH: Duration = Duration::from_millis(1500);

/// How long a page whose document has been read may still take to load the rest: one image may never come.
pub(crate) const REST: Duration = Duration::from_secs(5);

/// Events of one action, with those read while waiting for an answer kept for later.
pub(crate) struct Watch {
    pub(crate) events: Events,
    pub(crate) kept: VecDeque<Event>,
    /// The requests a script started since, by their ids, that have not ended.
    fetching: HashSet<String>,
    /// The session whose requests are told while this lasts: all the time, they would wake the reader for nothing.
    requests: Option<(Client, String)>,
    /// The page has something new to show: a request was answered, or it moved within its document.
    pub(crate) news: bool,
}

impl Watch {
    /// Watches all but requests.
    pub(crate) fn new(client: &Client) -> Watch {
        Watch {
            events: client.subscribe(),
            requests: None,
            kept: VecDeque::new(),
            fetching: HashSet::new(),
            news: false,
        }
    }

    /// Watches the requests of the page in `tab` too.
    pub(crate) fn with_requests(client: &Client, tab: &Tab) -> Watch {
        let requests = EnableNetwork {
            max_total_buffer_size: 0,
        };
        client.post(Some(&tab.session), &requests);
        let mut watch = Watch::new(client);
        watch.requests = Some((client.clone(), tab.session.clone()));
        watch
    }

    /// The next event but for those of requests, of which only what a script in `tab` starts and how it ends are told.
    pub(crate) fn next_event(&mut self, tab: &Tab, until: Instant) -> Option<Event> {
        loop {
            let kept = self.kept.pop_front();
            let event = kept.or_else(|| self.events.next_event(until))?;
            if !event.method.starts_with("Network.") {
                return Some(event);
            }
            let Ok(request) = RequestEvent::deserialize(&event.params) else {
                continue;
            };
            let ours = match event.method.as_str() {
                "Network.requestWillBeSent" => {
                    event.session.as_deref() == Some(tab.session.as_str())
                        && ["Fetch", "XHR", "Script"].contains(&request.kind.as_str())
                        && self.fetching.insert(request.request_id)
                }
                "Network.loadingFinished" | "Network.loadingFailed" => {
                    self.fetching.remove(&request.request_id)
                }
                _ => false,
            };
            if ours {
                return Some(event);
            }
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some((client, session)) = &self.requests {
            client.post(Some(session), &DisableNetwork {});
        }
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
    /// The page is there, and a request its script started has not ended.
    Fetching,
    /// No new document came: a move within the one there, or a download.
    Stayed,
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

/// Waits until a new page in `tab` has loaded, or `until`. With `loader`, only the document of that loader counts, or one
/// it sent the tab on to: an error page of an earlier navigation may finish loading first. Once the document has been read, the rest of it has [`REST`].
pub(crate) fn loaded(
    watch: &mut Watch,
    tab: &Tab,
    loader: Option<&str>,
    until: Instant,
) -> Settled {
    let mut ours = false;
    let mut until = until;
    while let Some(event) = watch.next_event(tab, until) {
        if dialog_opened(&event, tab) {
            return Settled::Dialog;
        }
        let shows = shown(&event, tab);
        if shows.is_some() {
            // What the last document asked for is nothing to this one.
            watch.fetching.clear();
        }
        ours = ours || shows.is_some_and(|l| loader.is_none_or(|loader| l == loader));
        let page = event.session.as_deref() == Some(tab.session.as_str());
        match event.method.as_str() {
            "Page.domContentEventFired" if ours && page => {
                until = until.min(Instant::now() + REST);
            }
            "Page.loadEventFired" if ours && page => {
                return fetched(watch, tab, Instant::now(), until);
            }
            // A frame that stops loading is as loaded as it gets.
            "Page.frameStoppedLoading" if main_frame(&event, tab) => {
                if ours {
                    return fetched(watch, tab, Instant::now(), until);
                }
                if loader.is_none() {
                    return Settled::Stayed;
                }
            }
            "Page.navigatedWithinDocument"
                if loader.is_none() && !ours && main_frame(&event, tab) =>
            {
                watch.news = true;
                return Settled::Stayed;
            }
            _ => {}
        }
    }
    Settled::Loading
}

/// The loader of the new document `event` says `tab` shows, if it does.
pub(crate) fn shown(event: &Event, tab: &Tab) -> Option<String> {
    if event.method != "Page.frameNavigated"
        || event.session.as_deref() != Some(tab.session.as_str())
    {
        return None;
    }
    let navigated = serde_json::from_value::<FrameNavigated>(event.params.clone()).ok()?;
    (navigated.frame.id == tab.target).then_some(navigated.frame.loader_id)
}

/// Whether `event` says the main frame of `tab` shows a new document, or a new place in its document.
fn main_shows(event: &Event, tab: &Tab) -> bool {
    event.method == "Page.navigatedWithinDocument" && main_frame(event, tab)
        || shown(event, tab).is_some()
}

/// Waits until [`main_shows`], or `until`.
pub(crate) fn navigated(watch: &mut Watch, tab: &Tab, until: Instant) -> Settled {
    while let Some(event) = watch.next_event(tab, until) {
        if dialog_opened(&event, tab) {
            return Settled::Dialog;
        }
        if main_shows(&event, tab) {
            return Settled::Done;
        }
    }
    Settled::Loading
}

/// After an action: if it started loading a new page in `tab`, waits for it to load, and if a script of its asked for
/// something, for that, until `until`. What it starts is looked for as long as `look`.
pub(crate) fn settle(watch: &mut Watch, tab: &Tab, look: Duration, until: Instant) -> Settled {
    fetched(watch, tab, Instant::now() + look, until)
}

/// Waits until `look`, and then for [`FETCH`] at most until no request of a script's is left, or for a new page that loads meanwhile, until `until`.
fn fetched(watch: &mut Watch, tab: &Tab, look: Instant, until: Instant) -> Settled {
    let last = until.min(Instant::now() + FETCH);
    let mut look = look.min(last);
    loop {
        let next = if watch.fetching.is_empty() {
            look
        } else {
            last
        };
        let Some(event) = watch.next_event(tab, next) else {
            break;
        };
        match event.method.as_str() {
            _ if dialog_opened(&event, tab) => return Settled::Dialog,
            "Page.frameRequestedNavigation" | "Page.frameStartedLoading"
                if main_frame(&event, tab) =>
            {
                match loaded(watch, tab, None, until) {
                    Settled::Stayed => {}
                    settled => return settled,
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                watch.news = true;
                look = look.max(Instant::now() + NEXT).min(last);
            }
            "Page.navigatedWithinDocument" => watch.news = true,
            _ => {}
        }
    }
    if watch.fetching.is_empty() {
        Settled::Done
    } else {
        Settled::Fetching
    }
}
