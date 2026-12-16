//! What the harness keeps up to date between requests, on the CDP reader thread as each event arrives: the tabs,
//! every new target set up to be checked before it runs, every request held until its host is checked, dialogs and
//! downloads. An action that sees an event knows the state already holds it.
//!
//! The reader thread is the one exception to "no idle wakeups": the browser asks about each request a page makes,
//! whether or not a request of the caller is running, and a request no one answers never goes. It wakes only for
//! the browser's events, and never waits for the browser: what needs answers runs in a thread of its own.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use crate::allow::{self, Allow, Verdict};
use serde::Deserialize;

use crate::cdp::{Client, Event, Hook, lock};
use crate::downloads::{Downloads, Step};
use crate::methods::{
    AttachedToTarget, CancelDownload, CloseTarget, ContinueRequest, DetachedFromTarget,
    DialogOpening, DownloadProgress, DownloadWillBegin, Enable, FailRequest, FetchEnable,
    FrameNavigated, RequestPattern, RequestPaused, RunIfWaitingForDebugger, SetAutoAttach,
};

/// The most refused documents, notes and hosts kept between two views.
const KEPT: usize = 20;
const HOSTS_KEPT: usize = 5;

/// One tab the harness is attached to.
#[derive(Clone, Debug)]
pub(crate) struct Tab {
    /// What the caller calls it: `t1`, `t2`, ...
    pub(crate) short: String,
    pub(crate) target: String,
    pub(crate) session: String,
    /// Set up to be checked and running.
    pub(crate) ready: bool,
    /// The loader of the document the tab shows: refs are of that document.
    pub(crate) loader: String,
    pub(crate) refs: HashSet<i64>,
    /// A JavaScript dialog the page opened and no one has answered: its kind and message.
    pub(crate) dialog: Option<(String, String)>,
}

/// What was refused, or happened on its own, since the caller last read a page.
#[derive(Debug, Default)]
pub(crate) struct Blocked {
    /// Documents: pages and frames, each with why.
    pub(crate) documents: Vec<String>,
    /// Every other request: how many, and some of their hosts.
    pub(crate) others: usize,
    pub(crate) hosts: BTreeSet<String>,
    /// Anything else the caller should know, such as a download cancelled.
    pub(crate) notes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) tabs: Vec<Tab>,
    next: u32,
    pub(crate) blocked: Blocked,
    pub(crate) downloads: Downloads,
    /// The allow list of the running request, which narrows the session's while it runs.
    pub(crate) narrow: Option<Allow>,
}

impl State {
    pub(crate) fn tab(&self, target: &str) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.target == target)
    }

    pub(crate) fn tab_mut(&mut self, target: &str) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.target == target)
    }

    fn by_session(&mut self, session: Option<&str>) -> Option<&mut Tab> {
        self.tabs
            .iter_mut()
            .find(|tab| Some(tab.session.as_str()) == session)
    }

    pub(crate) fn note(&mut self, note: String) {
        if self.blocked.notes.len() < KEPT {
            self.blocked.notes.push(note);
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

/// The hook that keeps `shared` up to date and holds requests to `allow`.
pub(crate) fn hook(shared: Arc<Shared>, allow: Allow) -> Arc<Hook> {
    Arc::new(move |client: &Client, event: Option<&Event>| match event {
        Some(event) => take(client, &shared, &allow, event),
        // The browser is gone: whoever waits on the state sees it.
        None => shared.wake(),
    })
}

fn take(client: &Client, shared: &Arc<Shared>, allow: &Allow, event: &Event) {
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
                shared.change(|state| state.tabs.retain(|tab| tab.session != detached.session_id));
            }
        }
        "Page.frameNavigated" => {
            if let Ok(navigated) = FrameNavigated::deserialize(params) {
                // A new document in a tab: the refs of the old one name nothing in it.
                shared.change(|state| {
                    if let Some(tab) = state.by_session(session)
                        && tab.target == navigated.frame.id
                        && tab.loader != navigated.frame.loader_id
                    {
                        tab.loader = navigated.frame.loader_id;
                        tab.refs.clear();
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
                    }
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
        "Fetch.requestPaused" => {
            if let Ok(paused) = RequestPaused::deserialize(params) {
                pass(client, shared, allow, session, &paused);
            }
        }
        "Browser.downloadWillBegin" => {
            if let Ok(begun) = DownloadWillBegin::deserialize(params) {
                let step = shared.change(|state| {
                    state
                        .downloads
                        .begin(&begun.guid, &begun.suggested_filename)
                });
                download(client, shared, &begun.guid, step);
            }
        }
        "Browser.downloadProgress" => {
            if let Ok(progress) = DownloadProgress::deserialize(params) {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a byte count, clamped at 0, well under 2^53"
                )]
                let received = progress.received_bytes.max(0.0) as u64;
                let step = shared.change(|state| {
                    state
                        .downloads
                        .progress(&progress.guid, received, &progress.state)
                });
                download(client, shared, &progress.guid, step);
            }
        }
        _ => {}
    }
}

/// Does what [`Downloads`] says for download `guid`.
fn download(client: &Client, shared: &Shared, guid: &str, step: Step) {
    match step {
        Step::Go => {}
        Step::Note(note) => {
            shared.change(|state| state.note(crate::field(&note, crate::MAX_FIELD)));
        }
        Step::Cancel(note) => {
            shared.change(|state| state.note(crate::field(&note, crate::MAX_FIELD)));
            client.post(None, &CancelDownload { guid });
        }
    }
}

/// The kinds of target that load anything: each is checked before it runs.
const LOADS: [&str; 5] = [
    "page",
    "iframe",
    "worker",
    "shared_worker",
    "service_worker",
];

/// Takes a new target: a tab is listed; anything that loads is set up to be checked, and to have what it starts
/// set up too, before it runs. The setup waits for the browser's answers, so it runs in a thread of its own.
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
                refs: HashSet::new(),
                dialog: None,
            });
        });
    }
    let client = client.clone();
    let shared = Arc::clone(shared);
    let setup = move || {
        let session = Some(attached.session_id.as_str());
        let loads = LOADS.contains(&kind.as_str());
        if loads {
            // Frames of other sites and workers are targets of their own: they wait, as this one did, until they
            // are set up.
            let nested = SetAutoAttach {
                auto_attach: true,
                wait_for_debugger_on_start: true,
                flatten: true,
            };
            let fetch = FetchEnable {
                patterns: [RequestPattern {
                    url_pattern: "*",
                    resource_type: None,
                    request_stage: "Request",
                }],
            };
            if client.send(session, &nested).is_err() || client.send(session, &fetch).is_err() {
                refuse(&client, &attached);
                return;
            }
        }
        if page {
            let _ = client.send(session, &Enable {});
        }
        if attached.waiting_for_debugger {
            let _ = client.send(session, &RunIfWaitingForDebugger {});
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
    // A target whose setup cannot start is never set up, so never runs: it waits for the debugger.
    let _ = std::thread::Builder::new()
        .name("browser-attach".to_owned())
        .spawn(setup);
}

/// Never runs a target the harness could not set up to be checked: a tab is closed, and anything else is left
/// waiting, so it never runs.
fn refuse(client: &Client, attached: &AttachedToTarget) {
    if attached.target_info.kind == "page" {
        client.post(
            None,
            &CloseTarget {
                target_id: &attached.target_info.target_id,
            },
        );
    }
}

/// What the browser may do with a request for `url`: the session's allow list, narrowed by the running request's.
pub(crate) fn verdict(allow: &Allow, narrow: Option<&Allow>, url: &str) -> Verdict {
    match allow.verdict(url) {
        Verdict::Pass => narrow.map_or(Verdict::Pass, |narrow| narrow.verdict(url)),
        Verdict::NotAllowed => Verdict::NotAllowed,
    }
}

/// Lets a held request go on if it may, and fails it otherwise. It answers without waiting for the browser.
fn pass(
    client: &Client,
    shared: &Shared,
    allow: &Allow,
    session: Option<&str>,
    paused: &RequestPaused,
) {
    let url = &paused.request.url;
    let verdict = shared.change(|state| {
        let verdict = verdict(allow, state.narrow.as_ref(), url);
        if verdict != Verdict::Pass {
            let blocked = &mut state.blocked;
            if paused.resource_type == "Document" {
                if blocked.documents.len() < KEPT {
                    blocked.documents.push(url.clone());
                }
            } else {
                blocked.others += 1;
                if blocked.hosts.len() < HOSTS_KEPT
                    && let Some(host) = allow::host(url)
                {
                    blocked.hosts.insert(host);
                }
            }
        }
        verdict
    });
    let id = paused.request_id.as_str();
    if verdict == Verdict::Pass {
        client.post(session, &ContinueRequest { request_id: id });
    } else {
        client.post(
            session,
            &FailRequest {
                request_id: id,
                error_reason: "BlockedByClient",
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn allow(patterns: &[&str]) -> Allow {
        Allow::new(&patterns.iter().map(|&p| p.to_owned()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn a_request_narrows_the_allow_list_and_never_widens_it() {
        let session = allow(&["example.org", "*.example.com"]);
        let narrow = allow(&["example.org", "evil.test"]);
        assert_eq!(
            verdict(&session, None, "https://a.example.com/"),
            Verdict::Pass
        );
        assert_eq!(
            verdict(&session, Some(&narrow), "https://example.org/"),
            Verdict::Pass
        );
        assert_eq!(
            verdict(&session, Some(&narrow), "https://a.example.com/"),
            Verdict::NotAllowed
        );
        assert_eq!(
            verdict(&session, Some(&narrow), "https://evil.test/"),
            Verdict::NotAllowed
        );
        // Any host, narrowed to one.
        let open = Allow::default();
        assert_eq!(
            verdict(&open, Some(&allow(&["example.org"])), "https://other.org/"),
            Verdict::NotAllowed
        );
        assert_eq!(
            verdict(&open, Some(&allow(&["10.0.0.1"])), "http://10.0.0.1/"),
            Verdict::Pass
        );
    }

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
            state.blocked.notes.first().cloned()
        });
        assert_eq!(got.as_deref(), Some("x"));
        assert!(started.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
        assert_eq!(shared.wait_for(Instant::now(), |_| None::<()>), None);
    }
}
