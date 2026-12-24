//! What the harness keeps up to date between requests, on the CDP reader thread as each event arrives: the tabs,
//! every new target attached so what it starts is seen too, dialogs and downloads. An action that sees an event
//! knows the state already holds it. The reader wakes only for the browser's events, and never waits for the
//! browser: what needs answers runs in a thread of its own.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use serde::Deserialize;

use crate::cdp::{ANSWER, Client, Event, Got, Hook, lock};
use crate::downloads::Downloads;
use crate::methods::{
    self, AttachedToTarget, DetachedFromTarget, DialogOpening, DownloadProgress, DownloadWillBegin,
    Enable, EnableNetwork, FileChooserOpened, FrameEvent, FrameNavigated, RunIfWaitingForDebugger,
    SetAutoAttach, SetInterceptFileChooserDialog,
};
use crate::snapshot::Ref;

/// The most notes kept between two views.
const KEPT: usize = 20;

/// One tab the harness is attached to.
#[derive(Clone, Debug)]
pub(crate) struct Tab {
    /// What the caller calls it: `t1`, `t2`, ...
    pub(crate) short: String,
    pub(crate) target: String,
    pub(crate) session: String,
    /// Set up and running.
    pub(crate) ready: bool,
    /// The loader of the document the tab shows: refs are of that document.
    pub(crate) loader: String,
    /// Its main frame is loading.
    pub(crate) loading: bool,
    pub(crate) refs: HashSet<Ref>,
    /// The elements that show frames of other processes, by the number of each.
    pub(crate) frames: HashMap<u32, Ref>,
    /// A JavaScript dialog the page opened and no one has answered: its kind and message.
    pub(crate) dialog: Option<(String, String)>,
    /// What a prompt's box holds to begin with.
    pub(crate) prompt: String,
}

/// A frame in a process of its own, as one of another site is: a target the harness is attached to, as a tab is.
#[derive(Clone, Debug)]
pub(crate) struct Frame {
    /// What refs in it begin with: another for each document, so that none names an element of the next.
    pub(crate) number: u32,
    pub(crate) id: String,
    pub(crate) session: String,
    loader: String,
}

/// A file input a page has opened, as a click on it or on its button does.
#[derive(Clone, Debug)]
pub(crate) struct Asks {
    pub(crate) session: String,
    pub(crate) node: i64,
    /// The caller knows.
    pub(crate) told: bool,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) frames: Vec<Frame>,
    next: u32,
    next_frame: u32,
    /// The file input a page last asked for a file with.
    pub(crate) asks: Option<Asks>,
    /// What happened on its own since the caller last read a page, such as a download.
    pub(crate) notes: Vec<String>,
    pub(crate) downloads: Downloads,
}

impl State {
    pub(crate) fn tab(&self, target: &str) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.target == target)
    }

    pub(crate) fn tab_mut(&mut self, target: &str) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.target == target)
    }

    /// The id of the frame whose document `session` shows: a tab's own, or that of a frame in a process of its own.
    pub(crate) fn shown_by(&self, session: &str) -> Option<String> {
        let tab = self.tabs.iter().find(|tab| tab.session == session);
        let frame = || self.frames.iter().find(|frame| frame.session == session);
        tab.map(|tab| tab.target.clone())
            .or_else(|| frame().map(|frame| frame.id.clone()))
    }

    fn by_session(&mut self, session: Option<&str>) -> Option<&mut Tab> {
        self.tabs
            .iter_mut()
            .find(|tab| Some(tab.session.as_str()) == session)
    }

    /// `session` shows a new document in `frame`: the refs of the old one name nothing in it.
    fn moved(&mut self, session: Option<&str>, shown: methods::Frame) {
        if let Some(tab) = self.by_session(session)
            && tab.target == shown.id
            && tab.loader != shown.loader_id
        {
            tab.loader.clone_from(&shown.loader_id);
            tab.refs.clear();
        }
        let next = self.next_frame + 1;
        let mut frames = self.frames.iter_mut();
        if let Some(frame) =
            frames.find(|frame| Some(frame.session.as_str()) == session && frame.id == shown.id)
            && frame.loader != shown.loader_id
        {
            frame.loader = shown.loader_id;
            frame.number = next;
            self.next_frame = next;
        }
    }

    pub(crate) fn note(&mut self, note: String) {
        match self.notes.len() {
            0..KEPT => self.notes.push(note),
            KEPT => self.notes.push("more than this happened".to_owned()),
            _ => {}
        }
    }
}

/// The state, and a condition every change to it is announced on.
#[derive(Default)]
pub(crate) struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Changes the state and wakes whoever waits on it.
    pub(crate) fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let out = change(&mut self.state());
        self.changed.notify_all();
        out
    }

    /// Waits until `done` holds of the state, or `until`. Gives what `done` gave last.
    pub(crate) fn wait_for<T>(
        &self,
        until: Instant,
        mut done: impl FnMut(&State) -> Option<T>,
    ) -> Option<T> {
        let mut state = self.state();
        loop {
            if let Some(out) = done(&state) {
                return Some(out);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
    }

    /// Wakes every waiter, so it can see that the browser is gone.
    pub(crate) fn wake(&self) {
        self.changed.notify_all();
    }
}

/// The hook that keeps `shared` up to date.
pub(crate) fn hook(shared: Arc<Shared>) -> Arc<Hook> {
    Arc::new(move |client: &Client, event: Option<&Event>| match event {
        Some(event) => take(client, &shared, event),
        // The browser is gone: whoever waits on the state sees it.
        None => shared.wake(),
    })
}

fn take(client: &Client, shared: &Arc<Shared>, event: &Event) {
    let session = event.session.as_deref();
    let params = &event.params;
    match event.method.as_str() {
        "Target.attachedToTarget" => {
            if let Ok(attached) = AttachedToTarget::deserialize(params) {
                attach(client, shared, attached);
            }
        }
        "Target.detachedFromTarget" => {
            if let Ok(detached) = DetachedFromTarget::deserialize(params) {
                shared.change(|state| {
                    state.tabs.retain(|tab| tab.session != detached.session_id);
                    state
                        .frames
                        .retain(|frame| frame.session != detached.session_id);
                });
            }
        }
        "Page.frameNavigated" => {
            if let Ok(navigated) = FrameNavigated::deserialize(params) {
                shared.change(|state| state.moved(session, navigated.frame));
            }
        }
        // The first load of a tab a page opens is told only as a navigation.
        "Page.frameStartedLoading" | "Page.frameStoppedLoading" | "Page.frameStartedNavigating"
            if params["navigationType"] != "sameDocument" =>
        {
            if let Ok(frame) = FrameEvent::deserialize(params) {
                shared.change(|state| {
                    if let Some(tab) = state.by_session(session)
                        && tab.target == frame.frame_id
                    {
                        tab.loading = event.method != "Page.frameStoppedLoading";
                    }
                });
            }
        }
        "Page.javascriptDialogOpening" => {
            if let Ok(dialog) = DialogOpening::deserialize(params) {
                shared.change(|state| {
                    if let Some(tab) = state.by_session(session) {
                        tab.dialog =
                            Some((dialog.kind, crate::field(&dialog.message, crate::MAX_FIELD)));
                        tab.prompt = dialog.default_prompt;
                    }
                });
            }
        }
        "Page.fileChooserOpened" => {
            if let Ok(FileChooserOpened {
                backend_node_id: Some(node),
            }) = FileChooserOpened::deserialize(params)
                && let Some(session) = session
            {
                let session = session.to_owned();
                shared.change(|state| {
                    state.asks = Some(Asks {
                        session,
                        node,
                        told: false,
                    });
                });
            }
        }
        "Page.javascriptDialogClosed" => {
            shared.change(|state| {
                if let Some(tab) = state.by_session(session) {
                    tab.dialog = None;
                }
            });
        }
        "Browser.downloadWillBegin" => {
            if let Ok(begun) = DownloadWillBegin::deserialize(params) {
                shared.change(|state| {
                    state
                        .downloads
                        .begin(&begun.guid, &begun.suggested_filename);
                });
            }
        }
        "Browser.downloadProgress" => {
            if let Ok(progress) = DownloadProgress::deserialize(params) {
                shared.change(|state| {
                    if let Some(note) = state.downloads.progress(&progress.guid, &progress.state) {
                        state.note(note);
                    }
                });
            }
        }
        _ => {}
    }
}

/// The kinds of target that load anything: each has what it starts attached too.
const LOADS: [&str; 5] = [
    "page",
    "iframe",
    "worker",
    "shared_worker",
    "service_worker",
];

/// Takes a new target: a tab is listed; anything that loads has what it starts attached too, before it runs. The
/// setup waits for the browser's answers, so it runs in a thread of its own.
fn attach(client: &Client, shared: &Arc<Shared>, attached: AttachedToTarget) {
    let kind = attached.target_info.kind.clone();
    let page = kind == "page";
    if page {
        shared.change(|state| {
            state.next += 1;
            let short = format!("t{}", state.next);
            state.tabs.push(Tab {
                short,
                target: attached.target_info.target_id.clone(),
                session: attached.session_id.clone(),
                ready: false,
                loader: String::new(),
                loading: false,
                refs: HashSet::new(),
                frames: HashMap::new(),
                dialog: None,
                prompt: String::new(),
            });
        });
    }
    if kind == "iframe" {
        shared.change(|state| {
            state.next_frame += 1;
            state.frames.push(Frame {
                number: state.next_frame,
                id: attached.target_info.target_id.clone(),
                session: attached.session_id.clone(),
                loader: String::new(),
            });
        });
    }
    let client = client.clone();
    let shared = Arc::clone(shared);
    let setup = move || {
        let session = Some(attached.session_id.as_str());
        let answers = client.subscribe();
        // A target held back answers nothing until it runs, so all is asked, in order, before any answer is waited for.
        if LOADS.contains(&kind.as_str()) {
            // Frames of other sites and workers are targets of their own: they wait, as this one did, until they
            // are set up.
            let nested = SetAutoAttach {
                auto_attach: true,
                wait_for_debugger_on_start: true,
                flatten: true,
            };
            client.post(session, &nested);
        }
        if kind == "iframe" {
            // It tells of each new document in it.
            client.post(session, &Enable {});
        }
        let enabled = if page {
            client.send_into(session, &Enable {}, &answers).ok()
        } else {
            None
        };
        if page {
            // Of the requests its scripts start, an action waits for the first few moments.
            client.post(session, &EnableNetwork {});
        }
        if page || kind == "iframe" {
            client.post(session, &SetInterceptFileChooserDialog { enabled: true });
        }
        if attached.waiting_for_debugger {
            client.post(session, &RunIfWaitingForDebugger {});
        }
        if let Some(enabled) = enabled {
            let until = Instant::now() + ANSWER;
            while let Some(got) = answers.next(until) {
                if matches!(got, Got::Answer(id, _) if id == enabled) {
                    break;
                }
            }
        }
        shared.change(|state| {
            if let Some(tab) = state
                .tabs
                .iter_mut()
                .find(|tab| tab.session == attached.session_id)
            {
                tab.ready = true;
            }
        });
    };
    let _ = std::thread::Builder::new()
        .name("browser-attach".to_owned())
        .spawn(setup);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_change_wakes_a_waiter() {
        let shared = Arc::new(Shared::default());
        let changing = Arc::clone(&shared);
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            changing.change(|state| state.note("x".to_owned()));
        });
        let got = shared.wait_for(Instant::now() + Duration::from_secs(10), |state| {
            state.notes.first().cloned()
        });
        assert_eq!(got.as_deref(), Some("x"));
        assert!(started.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
        assert_eq!(shared.wait_for(Instant::now(), |_| None::<()>), None);
    }
}
