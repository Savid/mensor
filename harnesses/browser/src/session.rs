//! One running browser and what the harness does with it: each command as a bounded action that says why it
//! stopped.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_kit::reply::MEDIA_BYTES;
use harness_kit::{Media, Reason, Trace};
use serde_json::Value;

use crate::blank::Secrets;
use crate::cdp::{self, Client, Got, Method};
use crate::downloads::Downloads;
use crate::keys;
use crate::launch::{self, Owned};
use crate::lines;
use crate::methods::{
    ActivateTarget, BrowserClose, CallArgument, CallFunctionOn, CaptureScreenshot, Clip,
    CloseTarget, CreateIsolatedWorld, CreateTarget, DispatchKeyEvent, DispatchMouseEvent, Evaluate,
    Evaluated, Focus, GetFrameTree, GetLayoutMetrics, GetNavigationHistory, GetNodeForLocation,
    GetTargetInfo, HandleJavaScriptDialog, InsertText, Navigate, NavigateToHistoryEntry,
    ReleaseObjectGroup, ResolveNode, SetAutoAttach, SetDownloadBehavior, SetFileInputFiles,
    TerminateExecution,
};
use crate::outcome::{Fail, Outcome, Scroll, TabFact, refused};
use crate::page::{Place, Seen, Show, TEXT, named};
use crate::secret;
use crate::settle::{
    Asked, REST, SCROLLED, SETTLE, Settled, Watch, dialog_opened, loaded, navigated, settle, shown,
};
use crate::snapshot::{self, Ref, quoted};
use crate::watch::{self, Shared, Tab};
use crate::{MAX_FIELD, field};

/// The longest edge of a screenshot, in pixels: larger ones are scaled down.
pub(crate) const MAX_EDGE: u32 = 1568;

/// How long a new tab may take to be set up.
const TAB_READY: Duration = Duration::from_secs(10);

/// How long reading a page may still take once an action has used up its time.
pub(crate) const READ_LATE: Duration = Duration::from_secs(2);

/// The longest `wait` goes without looking at the page.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// The lines of a view that are not of the page: its tab and title, and its address.
const HEADER: usize = 2;

/// The most bytes of an `eval` result kept.
const MAX_EVAL: usize = 16 * 1024;

/// Selects the option it is run on, or in a select of several, turns it on or off, as a person's choice does: "" for
/// anything but an option of a select, and "disabled" for whatever takes no click.
const CHOOSE: &str = "function () {
    const select = this.tagName === 'OPTION' && this.closest('select');
    if (!select) return this.matches?.(':disabled') ? 'disabled' : '';
    if (select.matches(':disabled') || this.matches(':disabled')) return 'disabled';
    if (this.selected && !select.multiple) return 'chosen';
    this.selected = !this.selected;
    for (const kind of ['input', 'change']) select.dispatchEvent(new Event(kind, {bubbles: true}));
    return 'chosen';
}";

/// Gives the input it is run on the value `text`, for a kind no typed key would write whole, such as a date; a value it
/// does not take changes nothing, and is answered with one it does: "" for what is typed into.
const FILL: &str = "function (text) {
    if (this.tagName === 'SELECT') return 'select';
    if (!['INPUT', 'TEXTAREA'].includes(this.tagName)) return '';
    if (this.type === 'file') return 'file';
    if (['checkbox', 'radio', 'button', 'submit', 'reset', 'image'].includes(this.type)) return 'untyped';
    if (this.matches(':disabled') || this.readOnly) return 'fixed';
    if (this.type === 'number' && !Number.isFinite(Number(text))) return 'form a number, such as 12.5';
    const form = {date: '2026-05-12', time: '14:30', month: '2026-05', week: '2026-W20', color: '#3366cc',
        'datetime-local': '2026-05-12T14:30', range: `a number from ${this.min || 0} to ${this.max || 100}`}[this.type];
    if (this.tagName !== 'INPUT' || !form) return '';
    const {set} = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    const before = this.value;
    set.call(this, text);
    const took = this.type === 'range' ? text.trim() !== '' && Number(this.value) === Number(text)
        : this.type === 'color' ? this.value === text.toLowerCase() : !text || this.value;
    if (!took) { set.call(this, before); return 'form ' + form; }
    for (const kind of ['input', 'change']) this.dispatchEvent(new Event(kind, {bubbles: true}));
    return 'filled';
}";

/// Whether what is typed goes into the element it is run on: "" when it does, "untyped" when that takes no text, and else
/// what has the focus instead. What is in a closed shadow root is not told, so an element that may have one is trusted.
const TAKES: &str = "function () {
    const inner = on => { while (on?.shadowRoot?.activeElement) on = on.shadowRoot.activeElement; return on; };
    const on = this.getRootNode().activeElement;
    if (on && this.contains(on)) {
        const to = inner(on);
        const takes = to.matches('input, textarea') || to.isContentEditable || to.editContext || to.localName.includes('-');
        return takes ? '' : 'untyped';
    }
    const other = inner(this.ownerDocument.activeElement);
    return other ? `<${other.localName}${other.id && ` id=\"${other.id}\"`}>` : 'nothing';
}";

/// "" when the element it is run on, or what in it has the focus, holds `text`, but for its spaces, and else what it holds.
/// A leading "+" of `text` says that something else may stand before it.
const HOLDS: &str = "function (text) {
    let on = this.getRootNode().activeElement;
    if (!on || !this.contains(on)) on = this;
    while (on.shadowRoot?.activeElement) on = on.shadowRoot.activeElement;
    const plain = text => text.replace(/\\s+/g, '');
    const [held, typed] = [on.value ?? on.innerText ?? '', plain(text.slice(1))];
    const all = on.value !== undefined && text[0] !== '+';
    if (all ? plain(held) === typed : plain(held).includes(typed)) return '';
    return on.type === 'password' ? 'something else' : `\"${held}\"`;
}";

/// What the element it is run on takes: "one" file, "many", a "folder", "disabled" for none now, or "" for none ever.
const FILES: &str = "function () {
    if (this.type !== 'file') return '';
    return this.matches(':disabled') ? 'disabled' : this.webkitdirectory ? 'folder' : this.multiple ? 'many' : 'one';
}";

/// Run on what a click lands on: "" when that is a part of `target` or of its label, and else what it is. `target` is
/// "" when it is in a document of another origin.
pub(crate) const HIT: &str = "function (target) {
    const hit = this instanceof Node ? this : this.element; // the element whose ::before or ::after it is
    if (target) {
        if (hit.closest?.('label')?.control === target) return '';
        // Of a shadow root the browser made, only the host is told.
        for (let root = target.getRootNode(); root.host; root = root.host.getRootNode()) if (root.host === hit) return '';
        for (let up = hit; up; up = up.assignedSlot || up.parentNode || up.host) if (up === target) return '';
    }
    const text = (target && hit.contains(target) ? '' : hit.innerText || '').trim().split('\\n')[0];
    return `<${hit.localName}${hit.id && ` id=\"${hit.id}\"`}${hit.classList?.length ? ` class=\"${hit.classList}\"` : ''}>`
        + (text && ` \"${text}\"`);
}";

/// Has the element it is run on note the next move of the pointer over it. `:hover` would not do: it may be left from an
/// earlier move.
const EXPECT: &str = "function () {
    const [on, moved] = [this instanceof Node ? this : this.element, Symbol.for('browser-harness')];
    on[moved] = '';
    on.addEventListener('pointermove', () => { on[moved] = 'over'; }, {capture: true, once: true});
}";

/// Whether the pointer has moved over the element since [`EXPECT`]: "over" when it has.
const OVER: &str = "function () { return (this instanceof Node ? this : this.element)[Symbol.for('browser-harness')]; }";

/// Done once the page has drawn twice, and so shows what was done before it.
pub(crate) const DRAWN: &str =
    "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(true))))";

/// Done once the page has nothing left to do: at once if it is behind another tab, where it draws nothing.
const IDLE: &str = "new Promise(r => document.hidden ? r(true)
    : requestAnimationFrame(() => requestIdleCallback(() => r(true))))";

/// How often an element that moves is gone after before it is clicked where it was last.
const MOVES: usize = 5;

/// The longest a page is given to have nothing left to do: one that animates always has.
const DRAW: Duration = Duration::from_millis(700);

/// How long an element in a frame is waited for, to be drawn or to have the pointer come to it, before it is refused.
pub(crate) const REACH: Duration = Duration::from_secs(2);

/// What the elements the harness's scripts are given go by in the browser.
pub(crate) const OURS: &str = "harness";

/// How the browser is started: the startup policy, read.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) bin: PathBuf,
    /// The profile directory that outlives the browser, or `None` for a new one each time it starts.
    pub(crate) profile: Option<PathBuf>,
    /// Where downloads go.
    pub(crate) downloads: PathBuf,
    /// Its caller puts in secrets that its mind must never see.
    pub(crate) guarded: bool,
}

pub(crate) struct Session {
    pub(crate) client: Client,
    pub(crate) shared: Arc<Shared>,
    pub(crate) current: Option<String>,
    pub(crate) owned: Option<Owned>,
    /// Where the browser's own files are, removed when it stops.
    pub(crate) runtime: PathBuf,
    /// Where downloads are while they come, removed too.
    pub(crate) partial: PathBuf,
    pub(crate) started: Instant,
    /// The last page seen, for facts when the page cannot be read: url, title, when.
    pub(crate) last: Option<(String, String, u64)>,
    /// When the command being answered stops waiting.
    pub(crate) until: Instant,
    /// The page this command read last, and the one the last reply showed.
    pub(crate) read: Option<Seen>,
    pub(crate) shown: Option<Seen>,
    /// The one before that.
    pub(crate) before: Option<Seen>,
    /// The field a secret may go into next, and where one still is.
    pub(crate) asked: Option<secret::Asked>,
    pub(crate) filled: Option<secret::Filled>,
    pub(crate) secrets: Arc<Secrets>,
    pub(crate) guarded: bool,
}

/// Fails with why, if what [`FILL`] says of `target` is that it does not take `text`.
fn fillable(filled: &str, target: Ref, text: &str) -> Result<(), Fail> {
    if let Some(form) = filled.strip_prefix("form ") {
        let (text, form) = (field(text, 40), field(form, 100));
        return Err(refused(format!(
            "{text:?} is not a value {target} takes: write it as {form}"
        )));
    }
    match filled {
        "select" => Err(refused(format!(
            "{target} is a select: click one of its options instead"
        ))),
        "fixed" => Err(refused(format!("{target} cannot be changed"))),
        "file" => Err(refused(format!("{target} takes no text, but a file"))),
        "untyped" => Err(untyped(target)),
        _ => Ok(()),
    }
}

/// Where in the view of the tab the middle of what is at `places` is.
fn middle(places: &[Place]) -> (f64, f64) {
    places.last().map(Place::middle).unwrap_or_default()
}

fn untyped(target: Ref) -> Fail {
    refused(format!("{target} takes no text: click it instead"))
}

impl Drop for Session {
    fn drop(&mut self) {
        self.client.close("the session ended");
        self.owned.take();
        let _ = std::fs::remove_dir_all(&self.runtime);
        let _ = std::fs::remove_dir_all(&self.partial);
    }
}

impl Session {
    /// Starts a browser as `settings` say, its own files in `runtime`, which says nothing of `secrets`.
    pub(crate) fn start(
        settings: &Settings,
        runtime: &Path,
        started: Instant,
        secrets: &Arc<Secrets>,
    ) -> Result<Session, String> {
        launch::fresh_dir(runtime)?;
        let profile = match &settings.profile {
            Some(profile) => {
                std::fs::create_dir_all(profile)
                    .map_err(|e| format!("{} cannot be used: {e}", profile.display()))?;
                profile.clone()
            }
            None => runtime.join("profile"),
        };
        let dir = std::path::absolute(&settings.downloads).map_err(|e| e.to_string())?;
        let kept = Downloads::new(&dir, runtime)?;
        let shared = Arc::new(Shared::default());
        // Every event is followed from the first, so no target attaches unseen.
        let (client, requests) = Client::new(watch::hook(Arc::clone(&shared)), Arc::clone(secrets));
        let owned = launch::launch(
            &launch::Launch {
                bin: &settings.bin,
                profile: &profile,
            },
            &client,
            requests,
        )?;
        let mut session = Session {
            client,
            shared,
            current: None,
            owned: Some(owned),
            runtime: runtime.to_path_buf(),
            partial: kept.partial().to_path_buf(),
            started,
            last: None,
            until: started,
            read: None,
            shown: None,
            before: None,
            asked: None,
            filled: None,
            secrets: Arc::clone(secrets),
            guarded: settings.guarded,
        };
        session.client.send(
            None,
            &SetAutoAttach {
                auto_attach: true,
                wait_for_debugger_on_start: true,
                flatten: true,
            },
        )?;
        let partial = session.partial.display().to_string();
        session.shared.change(|state| state.downloads = kept);
        // Each is saved under its id, to be moved by name once it is done.
        let behaviour = SetDownloadBehavior {
            behavior: "allowAndName",
            download_path: Some(&partial),
            events_enabled: true,
        };
        session.client.send(None, &behaviour)?;
        // The tab the browser starts with.
        let until = Instant::now() + TAB_READY;
        session.current = session.shared.wait_for(until, |state| {
            state
                .tabs
                .iter()
                .find(|tab| tab.ready)
                .map(|tab| tab.target.clone())
        });
        Ok(session)
    }

    /// The page as the reply now shows it.
    pub(crate) fn show(&mut self, page: Seen) {
        if self.shown.as_ref() != Some(&page) {
            self.before = self.shown.replace(page);
        }
    }

    /// Why the browser is gone, if it is.
    pub(crate) fn gone(&self) -> Option<String> {
        self.client.gone()
    }

    /// Closes the browser: asks it to, then kills what is left.
    pub(crate) fn close(mut self) {
        let _ = self
            .client
            .send_within(None, &BrowserClose {}, Duration::from_secs(2));
        if let Some(owned) = self.owned.as_mut() {
            owned.wait_exit(Duration::from_secs(3));
        }
    }

    pub(crate) fn at(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn tab(&self, target: &str) -> Option<Tab> {
        self.shared.state().tab(target).cloned()
    }

    /// The tab of `target` once the harness has set it up.
    fn ready(&self, target: &str) -> Result<Tab, String> {
        let until = Instant::now() + TAB_READY;
        let client = &self.client;
        self.shared
            .wait_for(until, |state| {
                if client.gone().is_some() {
                    return Some(None);
                }
                state
                    .tab(target)
                    .filter(|tab| tab.ready)
                    .map(|tab| Some(tab.clone()))
            })
            .flatten()
            .ok_or_else(|| {
                self.gone()
                    .unwrap_or_else(|| "a new tab was not ready in time".to_owned())
            })
    }

    /// The current tab, or a new one if there is none, brought to the front: a page behind another draws nothing, and
    /// answers no input.
    fn current(&mut self) -> Result<Tab, Fail> {
        if let Some(tab) = self.current.as_deref().and_then(|target| self.tab(target)) {
            let front = ActivateTarget {
                target_id: &tab.target,
            };
            self.answered(self.client.send_within(None, &front, self.left()))?;
            return Ok(tab);
        }
        if !self.shared.state().tabs.is_empty() {
            return Err(refused(
                "the current tab has closed: tabs lists the others, and tab makes one current",
            ));
        }
        Ok(self.new_tab()?)
    }

    /// The current tab, for an action on its page: refused while a dialog holds the page up.
    pub(crate) fn page(&mut self) -> Result<Tab, Fail> {
        let tab = self.current()?;
        match &tab.dialog {
            Some((kind, message)) => Err(refused(format!(
                "a {kind} dialog holds up the page: {}; answer it with dialog first",
                quoted(message, MAX_FIELD)
            ))),
            None => Ok(tab),
        }
    }

    /// How long this command has left.
    pub(crate) fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// A page that did not answer while there was time.
    pub(crate) fn late(&self) -> Fail {
        let state = self.shared.state();
        let held = state.tabs.iter().find(|tab| tab.dialog.is_some());
        let why = held.map_or(
            "it may be busy, or have crashed; close closes its tab".to_owned(),
            |held| {
                format!(
                    "the dialog in {0} may hold it up: tab {0}, then dialog",
                    held.short
                )
            },
        );
        Fail(
            Reason::Bound,
            format!("the page did not answer in time: {why}"),
        )
    }

    /// `answer`, whose absence once this command's time is up is no failure of the browser's: the page is busy.
    pub(crate) fn answered<T>(&self, answer: Result<T, String>) -> Result<T, Fail> {
        answer.map_err(|why| {
            if self.left().is_zero() && self.gone().is_none() {
                self.late()
            } else {
                Fail::from(why)
            }
        })
    }

    /// Asks the page in `tab`, in the time this command has left.
    pub(crate) fn send<M: Method>(&self, tab: &Tab, params: &M) -> Result<M::Response, Fail> {
        self.send_to(&tab.session, params)
    }

    /// [`Session::send`], to the session of a tab or of a frame.
    pub(crate) fn send_to<M: Method>(
        &self,
        session: &str,
        params: &M,
    ) -> Result<M::Response, Fail> {
        let answer = self.client.send_within(Some(session), params, self.left());
        self.answered(answer)
    }

    fn new_tab(&mut self) -> Result<Tab, String> {
        let target = self
            .client
            .send(None, &CreateTarget { url: "about:blank" })?
            .target_id;
        let tab = self.ready(&target)?;
        self.current = Some(target);
        Ok(tab)
    }

    pub(crate) fn watch(&self) -> Watch {
        Watch::new(&self.client)
    }

    /// [`Session::watch`], for an action on the page in `tab`: the requests its scripts start are told too.
    pub(crate) fn watch_action(&self, tab: &Tab) -> Watch {
        Watch::with_requests(&self.client, tab)
    }

    /// Sends a request to `tab` that a dialog the page opens may hold up, and waits until `until` for its answer.
    pub(crate) fn ask<M: Method>(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        params: &M,
        until: Instant,
    ) -> Result<Asked<M::Response>, String> {
        self.ask_in(watch, tab, &tab.session, params, until)
    }

    /// [`Session::ask`], of `session`, which is of a frame in `tab`: the tab is told of a dialog that frame opens.
    pub(crate) fn ask_in<M: Method>(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        session: &str,
        params: &M,
        until: Instant,
    ) -> Result<Asked<M::Response>, String> {
        let id = self
            .client
            .send_into(Some(session), params, &watch.events)?;
        loop {
            match watch.events.next(until) {
                Some(Got::Answer(got, answer)) if got == id => {
                    return cdp::decode::<M>(answer).map(Asked::Answer);
                }
                Some(Got::Event(event)) => {
                    let dialog = event.method == "Page.javascriptDialogOpening"
                        && event.session.as_deref() == Some(tab.session.as_str());
                    watch.kept.push_back(event);
                    if dialog {
                        return Ok(Asked::Dialog);
                    }
                }
                Some(_) => {}
                None => {
                    return match self.gone() {
                        Some(why) => Err(why),
                        None => Ok(Asked::Late),
                    };
                }
            }
        }
    }

    /// [`Session::ask`] for reading the page in `tab`, which may take a moment longer than an action: none once a dialog
    /// holds it up.
    pub(crate) fn read_in<M: Method>(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        params: &M,
    ) -> Result<Option<M::Response>, Fail> {
        match self.ask(watch, tab, params, Instant::now() + self.reading())? {
            Asked::Answer(answer) => Ok(Some(answer)),
            Asked::Dialog => Ok(None),
            Asked::Late => Err(self.late()),
        }
    }

    /// [`Session::ask`] for input to the page: none when a dialog holds it up. A page that has not answered in time is
    /// not read after: that would wait for it again.
    fn input<M: Method>(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        params: &M,
    ) -> Result<Option<M::Response>, Fail> {
        self.input_in(watch, tab, &tab.session, params)
    }

    /// [`Session::input`] to `session`, of a frame in `tab`.
    pub(crate) fn input_in<M: Method>(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        session: &str,
        params: &M,
    ) -> Result<Option<M::Response>, Fail> {
        match self.ask_in(watch, tab, session, params, self.until)? {
            Asked::Answer(answer) => Ok(Some(answer)),
            Asked::Dialog => Ok(None),
            Asked::Late => {
                let Fail(reason, why) = self.late();
                Err(Fail(
                    reason,
                    format!("{why}; what was sent may still take effect"),
                ))
            }
        }
    }

    /// Runs `function` on `target`, given `argument`: what it returns, or none when a dialog it opened holds up the page.
    pub(crate) fn on_node(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        function: &str,
        argument: CallArgument,
    ) -> Result<Option<String>, Fail> {
        let session = self.session_of(tab, target)?;
        let object = self.object(&session, target, self.left())?;
        // A document that came meanwhile may have another element of that number.
        self.session_of(tab, target)?;
        let call = CallFunctionOn {
            function_declaration: function,
            object_id: &object,
            arguments: [argument],
            return_by_value: true,
            user_gesture: true,
        };
        let done = self.input_in(watch, tab, &session, &call);
        let release = ReleaseObjectGroup { object_group: OURS };
        self.client.post(Some(&session), &release);
        let Some(done) = done? else {
            return Ok(None);
        };
        match (done.exception_details, done.result.value) {
            (None, Some(Value::String(said))) => Ok(Some(said)),
            (None, _) => Ok(Some(String::new())),
            (Some(thrown), _) => Err(Fail(Reason::Error, thrown.said())),
        }
    }

    /// The harness's own world in the document of `frame`, where its scripts run: a page that gives `Node` or
    /// `innerWidth` another meaning gives them none there.
    pub(crate) fn world(&self, session: &str, frame: &str, wait: Duration) -> Result<i64, String> {
        let world = CreateIsolatedWorld {
            frame_id: frame,
            world_name: "harness",
        };
        let world = self.client.send_within(Some(session), &world, wait)?;
        Ok(world.execution_context_id)
    }

    /// The frame whose document `session` shows.
    pub(crate) fn shown_by(&self, session: &str) -> Result<String, String> {
        let frame = self.shared.state().shown_by(session);
        frame.ok_or_else(|| "the page has closed".to_owned())
    }

    /// `expression`, to be run in the harness's own world of `session`.
    pub(crate) fn script<'a>(
        &self,
        session: &str,
        expression: &'a str,
        wait: Duration,
    ) -> Result<Evaluate<'a>, String> {
        Ok(Evaluate {
            expression,
            return_by_value: true,
            await_promise: true,
            user_gesture: false,
            context_id: Some(self.world(session, &self.shown_by(session)?, wait)?),
            object_group: None,
        })
    }

    /// `target` as a script in the harness's own world of its document is given it.
    pub(crate) fn object(
        &self,
        session: &str,
        target: Ref,
        wait: Duration,
    ) -> Result<String, Fail> {
        let until = Instant::now() + wait;
        let left = || until.saturating_duration_since(Instant::now());
        let page = self.shown_by(session)?;
        let in_world = |frame: &str| {
            let node = ResolveNode {
                backend_node_id: target.node,
                execution_context_id: self.world(session, frame, left())?,
                object_group: OURS,
            };
            let resolved = self.client.send_within(Some(session), &node, left())?;
            Ok(resolved.object.object_id)
        };
        if let Some(object) = self.answered(in_world(&page))? {
            return Ok(object);
        }
        // A world is given no node of another origin: that is in one of the other frames in the same process.
        let frames = self
            .client
            .send_within(Some(session), &GetFrameTree {}, left());
        let frames = self.answered(frames)?.frame_tree.inner();
        let mut found = frames.iter().filter_map(|frame| in_world(frame).ok()?);
        found
            .next()
            .ok_or_else(|| refused(format!("{target} is not on this page any more")))
    }

    /// What is under the pointer in the middle of the element at `places`, and what that is if it is no part of the
    /// element: its frames are looked through from the page in, as something may lie over any of them. Fails if no
    /// click reaches it.
    fn covered(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        places: &[Place],
    ) -> Result<(Ref, Option<String>), Fail> {
        let mut under = target;
        for place in places.iter().rev() {
            let (x, y) = place.middle();
            let view = self.send_to(&place.session, &GetLayoutMetrics {})?;
            let view = view.css_visual_viewport;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a page is far fewer pixels long than an i64 holds"
            )]
            let at = GetNodeForLocation {
                x: (x + view.page_x).floor() as i64,
                y: (y + view.page_y).floor() as i64,
                ignore_pointer_events_none: false,
            };
            let hit = match self.send_to(&place.session, &at) {
                Ok(located) => Ref {
                    node: located.backend_node_id,
                    ..place.target
                },
                Err(Fail(Reason::Error, _)) if self.gone().is_none() => {
                    return Err(refused(format!(
                        "{target} is outside what the page can show, where no click reaches it"
                    )));
                }
                Err(fail) => return Err(fail),
            };
            under = hit;
            if hit == place.target {
                continue;
            }
            let meant = self.object(&place.session, place.target, self.left())?;
            let said = match self.on_node(watch, tab, hit, HIT, CallArgument::ObjectId(&meant)) {
                // A script is given nothing of another origin's document.
                Err(Fail(Reason::Error, _)) => {
                    self.on_node(watch, tab, hit, HIT, CallArgument::Value(""))
                }
                said => said,
            }?;
            if let Some(said) = said.filter(|said| !said.is_empty()) {
                return Ok((hit, Some(said)));
            }
        }
        Ok((under, None))
    }

    /// Moves the pointer to `x` and `y`, where `under` is, for an action on `target`. Of a frame in a process of its own,
    /// the browser knows where it is only once it has drawn it there, and until then gives what is done there to the
    /// page, or to another place in the frame: so the pointer is moved until `under` says it is there. False if a dialog
    /// holds it up.
    fn point(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        under: Ref,
        (x, y): (f64, f64),
    ) -> Result<bool, Fail> {
        let until = self.until.min(Instant::now() + REACH);
        if under.frame != 0
            && self
                .on_node(watch, tab, under, EXPECT, CallArgument::Value(""))?
                .is_none()
        {
            return Ok(false);
        }
        loop {
            let moved = DispatchMouseEvent {
                kind: "mouseMoved",
                x,
                y,
                button: None,
                click_count: None,
                delta_x: None,
                delta_y: None,
            };
            if self.input(watch, tab, &moved)?.is_none() {
                return Ok(false);
            }
            if under.frame == 0 {
                return Ok(true);
            }
            let over = self.on_node(watch, tab, under, OVER, CallArgument::Value(""))?;
            match over.as_deref() {
                None => return Ok(false),
                Some("over") => return Ok(true),
                Some(_) if Instant::now() >= until => {
                    return Err(refused(format!(
                        "the pointer does not reach {target} in its frame: nothing was done"
                    )));
                }
                Some(_) => {}
            }
            if self.drawn(watch, tab)?.is_none() {
                return Ok(false);
            }
        }
    }

    /// Waits until the page in `tab` has drawn what was done to it: none when a dialog holds it up.
    pub(crate) fn drawn(&self, watch: &mut Watch, tab: &Tab) -> Result<Option<Evaluated>, Fail> {
        let drawn = self.answered(self.script(&tab.session, DRAWN, self.left()))?;
        self.input(watch, tab, &drawn)
    }

    /// [`settle`], and then until the page in `tab` has shown what is new: an app may take a while to draw it.
    pub(crate) fn settle(&self, watch: &mut Watch, tab: &Tab, look: Duration) -> Settled {
        let settled = settle(watch, tab, look, self.until);
        if watch.news && matches!(settled, Settled::Done | Settled::Fetching) {
            let until = self.until.min(Instant::now() + DRAW);
            let idle = self
                .script(&tab.session, IDLE, DRAW)
                .and_then(|idle| self.ask(watch, tab, &idle, until));
            if let Ok(Asked::Dialog) = idle {
                return Settled::Dialog;
            }
        }
        settled
    }

    // Commands.

    pub(crate) fn open(
        &mut self,
        url: &str,
        new_tab: bool,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        if new_tab
            || self
                .current
                .as_deref()
                .is_none_or(|t| self.tab(t).is_none())
        {
            self.new_tab()?;
        }
        let tab = self.page()?;
        let mut watch = self.watch_action(&tab);
        trace.push("navigate", &field(url, MAX_FIELD));
        let mut out = Outcome::default();
        let navigated = match self.ask(&mut watch, &tab, &Navigate { url }, self.until)? {
            Asked::Answer(navigated) => navigated,
            Asked::Dialog => return Ok(self.finish(out, &tab, Settled::Dialog, &[], trace)),
            Asked::Late => return Ok(self.finish(out, &tab, Settled::Loading, &[], trace)),
        };
        if let Some(error) = navigated.error_text {
            if error == "net::ERR_ABORTED" && self.downloads(&mut watch, &tab) {
                out.stop(
                    Reason::Done,
                    "it is a download, not a page: a note says when it is saved",
                );
                return Ok(self.finish(out, &tab, Settled::Done, &[], trace));
            }
            out.stop(
                Reason::Error,
                format!("{} could not be opened: {error}", field(url, MAX_FIELD)),
            );
            return Ok(self.finish(out, &tab, Settled::Done, &[], trace));
        }
        let settled = match navigated.loader_id.as_deref() {
            // A place in the page that is there: an app may show another view for it.
            None => self.settle(&mut watch, &tab, SETTLE),
            Some(loader) => loaded(&mut watch, &tab, Some(loader), self.until),
        };
        let mut out = self.finish(out, &tab, settled, &[], trace);
        if out.facts.view_failed.is_none() {
            out.facts.status = self.status(&tab);
        }
        Ok(out)
    }

    /// Whether a download began among the events of an action, or does in a moment.
    fn downloads(&self, watch: &mut Watch, tab: &Tab) -> bool {
        let until = self.until.min(Instant::now() + Duration::from_millis(500));
        while let Some(event) = watch.next_event(tab, until) {
            if event.method == "Browser.downloadWillBegin" {
                return true;
            }
        }
        false
    }

    pub(crate) fn snapshot(&mut self, from: usize, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.current()?;
        let mut out = Outcome::default();
        self.view(&mut out, &tab, Show::From(from), trace)?;
        Ok(out)
    }

    pub(crate) fn find(&mut self, text: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let mut out = Outcome::default();
        // The next action still tells what changed since the last page shown, of which this is only a part.
        let (said, _) = self.look(&mut out, &tab, trace)?;
        let (found, count) = lines::find(&said.page.lines, text);
        out.view.push_str(&found);
        out.facts.found = Some(count);
        if count == 0 {
            let said = said.page.said.to_lowercase();
            let why = if said.contains(&snapshot::clean(text).to_lowercase()) {
                format!("the page says {text:?}, but no line shows all of it: find a part of it")
            } else {
                format!("no line of the page says {text:?}")
            };
            out.stop(Reason::Done, why);
        }
        Ok(out)
    }

    pub(crate) fn click(&mut self, target: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let target = named(&tab, target)?;
        let before = self.page_tabs();
        let mut watch = self.watch_action(&tab);
        // The options of a select are drawn by the browser, not in the page, where a pointer could reach them.
        let chosen = self.on_node(&mut watch, &tab, target, CHOOSE, CallArgument::Value(""))?;
        match chosen.as_deref() {
            Some("") => {}
            Some("disabled") => return Err(refused(format!("{target} is disabled"))),
            chosen => {
                trace.push("select", &target.to_string());
                let settled = match chosen {
                    Some(_) => self.settle(&mut watch, &tab, SETTLE),
                    None => Settled::Dialog,
                };
                let opened = self.opened(&before);
                return Ok(self.finish(Outcome::default(), &tab, settled, &opened, trace));
            }
        }
        let mut places = self.place(&tab, target)?;
        let mut settled = Settled::Done;
        let (mut hit, mut other) = (target, None);
        for _ in 0..MOVES {
            let at = middle(&places);
            let (under, _) = self.covered(&mut watch, &tab, target, &places)?;
            if !self.point(&mut watch, &tab, target, under, at)?
                || self.drawn(&mut watch, &tab)?.is_none()
            {
                settled = Settled::Dialog;
                break;
            }
            // The page may have moved it, or put something else there, as it was scrolled to and the pointer came. What
            // takes the click is told, not judged: it may be a part of the control drawn over it.
            places = self.place(&tab, target)?;
            (hit, other) = self.covered(&mut watch, &tab, target, &places)?;
            if middle(&places) == at {
                break;
            }
        }
        if settled == Settled::Done {
            self.no_secret_clicked(&mut watch, &tab, hit)?;
        }
        let (x, y) = middle(&places);
        trace.push("click", &format!("{target} at {x:.0},{y:.0}"));
        for kind in ["mousePressed", "mouseReleased"] {
            if settled == Settled::Dialog {
                break;
            }
            let event = DispatchMouseEvent {
                kind,
                x,
                y,
                button: Some("left"),
                click_count: Some(1),
                delta_x: None,
                delta_y: None,
            };
            if self.input(&mut watch, &tab, &event)?.is_none() {
                settled = Settled::Dialog;
            }
        }
        if settled == Settled::Done {
            settled = self.settle(&mut watch, &tab, SETTLE);
        }
        let opened = self.opened(&before);
        let mut out = self.finish(Outcome::default(), &tab, settled, &opened, trace);
        if let Some(other) = other {
            let other = field(&other, 200);
            out.stop(
                Reason::Done,
                format!("the click landed on {other}, not on {target}"),
            );
        }
        Ok(out)
    }

    /// Presses `key` with `modifiers` in `tab`. False if a dialog held it up.
    pub(crate) fn press(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        key: &keys::Key,
        modifiers: u8,
        commands: &[&str],
    ) -> Result<bool, Fail> {
        // Text is typed only by a key alone or with shift; shift makes a letter a capital.
        let shift = modifiers == 8;
        let upper = key
            .text
            .as_deref()
            .filter(|text| shift && text.len() == 1 && text.chars().all(|c| c.is_ascii_lowercase()))
            .map(str::to_ascii_uppercase);
        let text = upper
            .as_deref()
            .or(key.text.as_deref())
            .filter(|_| modifiers & !8 == 0);
        let dom = upper.as_deref().unwrap_or(&key.dom);
        let down = DispatchKeyEvent {
            kind: if text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            },
            modifiers,
            key: dom,
            code: &key.code,
            text,
            windows_virtual_key_code: key.virtual_code,
            commands,
        };
        if self.input(watch, tab, &down)?.is_none() {
            return Ok(false);
        }
        let up = DispatchKeyEvent {
            kind: "keyUp",
            text: None,
            commands: &[],
            ..down
        };
        Ok(self.input(watch, tab, &up)?.is_some())
    }

    pub(crate) fn type_in(
        &mut self,
        target: &str,
        text: &str,
        append: bool,
        submit: bool,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let target = named(&tab, target)?;
        let mut watch = self.watch_action(&tab);
        let before = self.page_tabs();
        let filled = self.on_node(&mut watch, &tab, target, FILL, CallArgument::Value(text))?;
        if let Some(filled) = &filled {
            fillable(filled, target, text)?;
        }
        let _ = self.place(&tab, target);
        let focus = Focus {
            backend_node_id: target.node,
        };
        let session = self.session_of(&tab, target)?;
        let mut held = filled.is_none();
        if !held {
            let focused = self.input_in(&mut watch, &tab, &session, &focus);
            held = focused
                .map_err(|fail| match fail {
                    Fail(Reason::Error, why) if why.contains("not focusable") => untyped(target),
                    fail => fail,
                })?
                .is_none();
        }
        let named = |name: &str| keys::key(name).ok_or_else(|| format!("{name} is not a key"));
        let mut amiss = None;
        if filled.as_deref() == Some("") {
            // Text and keys go to whatever has the focus, which the page may move as it comes, or at the first key.
            held = held || !self.has_focus(&mut watch, &tab, target)?;
            if !held {
                self.no_secret_typed_into(&mut watch, &tab, target, append)?;
                let (key, command) = if append {
                    ("End", "moveToEndOfDocument")
                } else {
                    ("a", "selectAll")
                };
                held = !self.press(&mut watch, &tab, &named(key)?, 2, &[command])?
                    || !self.has_focus(&mut watch, &tab, target)?;
            }
            // It takes the place of what is selected. A Backspace would too, but in an empty field of tags it takes the
            // last.
            if !held {
                let insert = InsertText { text };
                held = self.input(&mut watch, &tab, &insert)?.is_none();
            }
            if !held && !text.is_empty() {
                let typed = format!("{}{text}", if append { "+" } else { "=" });
                let typed = CallArgument::Value(&typed);
                let holds = self.on_node(&mut watch, &tab, target, HOLDS, typed)?;
                held = holds.is_none();
                amiss = holds.filter(|holds| !holds.is_empty()).map(|holds| {
                    let holds = field(&holds, 110);
                    let why = "which is not as it was typed: key types one key at a time";
                    (Reason::Done, format!("{target} now holds {holds}, {why}"))
                });
            }
        }
        trace.push("type", &format!("{target}: {}", field(text, MAX_FIELD)));
        if !held && submit {
            match self.takes(&mut watch, &tab, target)?.as_deref() {
                None => held = true,
                Some("" | "untyped") => {
                    trace.push("key", "Enter");
                    held = !self.press(&mut watch, &tab, &named("Enter")?, 0, &[])?;
                }
                Some(other) => {
                    let other = field(other, 100);
                    let why = "the text was typed, but Enter not pressed: the focus is now on";
                    amiss = Some((Reason::Changed, format!("{why} {other}")));
                }
            }
        }
        let settled = if held {
            Settled::Dialog
        } else {
            self.settle(&mut watch, &tab, SETTLE)
        };
        let opened = self.opened(&before);
        let mut out = self.finish(Outcome::default(), &tab, settled, &opened, trace);
        if let Some((reason, why)) = amiss {
            out.stop(reason, why);
        }
        Ok(out)
    }

    pub(crate) fn upload(
        &mut self,
        target: Option<&str>,
        paths: &[&str],
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        // The daemon's directory is not the caller's.
        if let Some(path) = paths.iter().find(|path| !Path::new(path).is_absolute()) {
            return Err(refused(format!("{path} is not a whole path, from /")));
        }
        let readable = |path: &str| Path::new(path).is_file() && std::fs::File::open(path).is_ok();
        if let Some(path) = paths.iter().find(|path| !readable(path)) {
            return Err(refused(format!("{path} is not a file that can be read")));
        }
        let mut watch = self.watch_action(&tab);
        let before = self.page_tabs();
        let input = if let Some(target) = target {
            named(&tab, target)?
        } else {
            let asks = tab.asks.ok_or_else(|| {
                refused("the page has not asked for a file: click what does, or give the ref of a file input")
            })?;
            asks.input
        };
        let takes = self.on_node(&mut watch, &tab, input, FILES, CallArgument::Value(""))?;
        let not = match takes.as_deref().unwrap_or_default() {
            "" => {
                "is no file input: click it, and once the page asks for a file, upload without a ref"
            }
            "disabled" => "is disabled",
            "folder" => "takes a folder, which this cannot give it",
            "one" if paths.len() > 1 => "takes one file",
            _ => "",
        };
        if !not.is_empty() {
            return Err(refused(format!("{input} {not}")));
        }
        let files = SetFileInputFiles {
            files: paths,
            backend_node_id: input.node,
        };
        let session = self.session_of(&tab, input)?;
        self.shared
            .change(|state| state.tab_mut(&tab.target).map(|tab| tab.asks = None));
        trace.push("upload", &field(&paths.join(", "), MAX_FIELD));
        let settled = if self.input_in(&mut watch, &tab, &session, &files)?.is_none() {
            Settled::Dialog
        } else {
            self.settle(&mut watch, &tab, SETTLE)
        };
        let opened = self.opened(&before);
        Ok(self.finish(Outcome::default(), &tab, settled, &opened, trace))
    }

    /// Refused unless what is typed goes to `target`: false when a dialog holds up the page.
    fn has_focus(&self, watch: &mut Watch, tab: &Tab, target: Ref) -> Result<bool, Fail> {
        match self.takes(watch, tab, target)?.as_deref() {
            None => Ok(false),
            Some("") => Ok(true),
            Some("untyped") => Err(untyped(target)),
            Some(other) => Err(refused(format!(
                "the page moved the focus from {target} to {}: nothing was typed; key types to what has it",
                field(other, 100)
            ))),
        }
    }

    /// What [`TAKES`] says of `target`: none when a dialog holds up the page.
    pub(crate) fn takes(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
    ) -> Result<Option<String>, Fail> {
        self.on_node(watch, tab, target, TAKES, CallArgument::Value(""))
    }

    pub(crate) fn key(
        &mut self,
        name: &str,
        modifiers: &[&str],
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let key =
            keys::key(name).ok_or_else(|| refused(format!("{name} is not a key this knows")))?;
        let names: Vec<String> = modifiers.iter().map(|&m| m.to_owned()).collect();
        let bits = keys::modifiers(&names).map_err(refused)?;
        self.no_secret_edited(&tab, &key, bits)?;
        let before = self.page_tabs();
        let mut watch = self.watch_action(&tab);
        trace.push(
            "key",
            &field(&[modifiers.join("+"), name.to_owned()].join("+"), 60),
        );
        let settled = if self.press(&mut watch, &tab, &key, bits, &[])? {
            self.settle(&mut watch, &tab, SETTLE)
        } else {
            Settled::Dialog
        };
        let opened = self.opened(&before);
        Ok(self.finish(Outcome::default(), &tab, settled, &opened, trace))
    }

    pub(crate) fn scroll(
        &mut self,
        dy: f64,
        target: Option<&str>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        self.no_secret_scrolled(&tab)?;
        let mut watch = self.watch_action(&tab);
        let mut settled = Settled::Done;
        let (x, y) = if let Some(target) = target {
            let target = named(&tab, target)?;
            let places = self.place(&tab, target)?;
            let at = middle(&places);
            if target.frame != 0 {
                let (under, _) = self.covered(&mut watch, &tab, target, &places)?;
                if !self.point(&mut watch, &tab, target, under, at)? {
                    settled = Settled::Dialog;
                }
            }
            at
        } else {
            let view = self.send(&tab, &GetLayoutMetrics {})?.css_visual_viewport;
            (view.client_width / 2.0, view.client_height / 2.0)
        };
        let before = self.send(&tab, &GetLayoutMetrics {})?.css_visual_viewport;
        trace.push("scroll", &format!("{dy:.0}px at {x:.0},{y:.0}"));
        let wheel = DispatchMouseEvent {
            kind: "mouseWheel",
            x,
            y,
            button: None,
            click_count: None,
            delta_x: Some(0.0),
            delta_y: Some(dy),
        };
        if settled == Settled::Done && self.input(&mut watch, &tab, &wheel)?.is_none() {
            settled = Settled::Dialog;
        }
        if settled == Settled::Done {
            settled = match self.drawn(&mut watch, &tab)? {
                // What it brings into view may be asked for only now.
                Some(_) => self.settle(&mut watch, &tab, SCROLLED),
                None => Settled::Dialog,
            };
        }
        let mut out = self.finish(Outcome::default(), &tab, settled, &[], trace);
        if out.facts.dialog.is_none()
            && let Ok(metrics) =
                self.client
                    .send_within(Some(&tab.session), &GetLayoutMetrics {}, self.reading())
        {
            out.facts.scroll = Some(Scroll {
                y: metrics.css_visual_viewport.page_y,
                height: metrics.css_content_size.height,
            });
            let (y, height) = (
                metrics.css_visual_viewport.page_y,
                metrics.css_content_size.height,
            );
            let how = if (y - before.page_y).abs() < 1.0 {
                "the page itself did not scroll, though a part of it may have: its view"
            } else {
                "scrolled: the view now"
            };
            let place = format!("{how} starts {y:.0}px from the top of a {height:.0}px page\n");
            out.view.insert_str(0, &place);
        }
        Ok(out)
    }

    pub(crate) fn screenshot(
        &mut self,
        full: bool,
        target: Option<&str>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let (clip, what) = self.area(&tab, full, target)?;
        self.no_secret_shown(&tab)?;
        // An element may be taller than the view.
        let (media, scale) = self.picture(&tab, clip, full || target.is_some())?;
        // One the page showed meanwhile may be in it.
        self.no_secret_shown(&tab)?;
        let mut out = Outcome::default();
        self.header(&mut out, &tab, trace)?;
        let _ = writeln!(
            out.view,
            "screenshot of {what}, {}×{} px at {scale:.2} of CSS size",
            media.width, media.height
        );
        trace.push(
            "screenshot",
            &format!(
                "{what}: {}×{} {}",
                media.width, media.height, media.media_type
            ),
        );
        out.media.push(media);
        Ok(out)
    }

    /// A picture of what `clip` holds of the page in `tab`, and its scale.
    pub(crate) fn picture(
        &self,
        tab: &Tab,
        mut clip: Clip,
        beyond: bool,
    ) -> Result<(Media, f64), Fail> {
        let capture = |clip: Clip, format: &'static str, quality: Option<u8>| CaptureScreenshot {
            format,
            quality,
            clip,
            capture_beyond_viewport: beyond,
        };
        let mut png = String::new();
        let mut size = (0, 0);
        for _ in 0..3 {
            png = self.send(tab, &capture(clip, "png", None))?.data;
            size = keys::png_size(&png)
                .ok_or_else(|| "the browser's screenshot is not a PNG".to_owned())?;
            let long = size.0.max(size.1);
            if long <= MAX_EDGE {
                break;
            }
            clip.scale *= f64::from(MAX_EDGE) / f64::from(long) * 0.995;
        }
        if size.0.max(size.1) > MAX_EDGE {
            return Err(Fail(
                Reason::Error,
                "the screenshot could not be made small enough".to_owned(),
            ));
        }
        let mut media = Media {
            media_type: "image/png".to_owned(),
            width: size.0,
            height: size.1,
            data: png,
        };
        // A photo-like page may make a PNG too large: a JPEG of it is not.
        for quality in [85, 60] {
            if media.data.len() <= MEDIA_BYTES {
                break;
            }
            media.data = self.send(tab, &capture(clip, "jpeg", Some(quality)))?.data;
            "image/jpeg".clone_into(&mut media.media_type);
        }
        if media.data.len() > MEDIA_BYTES {
            return Err(Fail(
                Reason::Bound,
                "the screenshot is too large even as a JPEG: take one of the view or of an element"
                    .to_owned(),
            ));
        }
        Ok((media, clip.scale))
    }

    pub(crate) fn tabs(&mut self, trace: &mut Trace) -> Outcome {
        let tabs: Vec<Tab> = self.shared.state().tabs.clone();
        let mut out = Outcome::default();
        let mut listed = Vec::new();
        for tab in tabs {
            let info = GetTargetInfo {
                target_id: &tab.target,
            };
            let info = self.client.send_within(None, &info, self.left());
            let (title, url) = info.map_or((String::new(), String::new()), |info| {
                (info.target_info.title, info.target_info.url)
            });
            let current = self.current.as_deref() == Some(tab.target.as_str());
            let mark = if current { " (current)" } else { "" };
            let _ = writeln!(
                out.view,
                "{}{mark}: {} - {}",
                tab.short,
                quoted(&field(&title, MAX_FIELD), MAX_FIELD),
                field(&url, MAX_FIELD)
            );
            if let Some((kind, message)) = &tab.dialog {
                let _ = writeln!(
                    out.view,
                    "  its {kind} dialog holds it up: {}",
                    quoted(message, MAX_FIELD)
                );
            }
            listed.push(TabFact {
                id: tab.short.clone(),
                title: field(&title, MAX_FIELD),
                url: field(&url, MAX_FIELD),
                current,
            });
        }
        if listed.is_empty() {
            out.view.push_str("no tabs are open: open makes one\n");
        }
        out.facts.tab = self
            .current
            .as_deref()
            .and_then(|t| self.tab(t))
            .map(|tab| tab.short);
        out.facts.tabs = Some(listed);
        trace.push(
            "tabs",
            &format!("{}", out.facts.tabs.as_ref().map_or(0, Vec::len)),
        );
        out
    }

    fn by_short(&self, id: &str) -> Result<Tab, Fail> {
        self.shared
            .state()
            .tabs
            .iter()
            .find(|tab| tab.short == id.trim())
            .cloned()
            .ok_or_else(|| refused(format!("there is no tab {id}: tabs lists them")))
    }

    pub(crate) fn switch(&mut self, id: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.by_short(id)?;
        let front = ActivateTarget {
            target_id: &tab.target,
        };
        self.answered(self.client.send_within(None, &front, self.left()))?;
        self.current = Some(tab.target.clone());
        trace.push("tab", &tab.short);
        let mut watch = self.watch();
        let mut out = Outcome::default();
        // A tab a page has just opened shows nothing until its first document has loaded.
        if let Some(tab) = self.tab(&tab.target)
            && tab.loading
            && tab.loader.is_empty()
        {
            let settled = match navigated(&mut watch, &tab, self.until) {
                Settled::Done => self.complete(&mut watch, &tab, self.until)?,
                held => held,
            };
            if settled != Settled::Done {
                return Ok(self.finish(out, &tab, settled, &[], trace));
            }
        }
        self.view(&mut out, &tab, Show::From(0), trace)?;
        Ok(out)
    }

    pub(crate) fn close_tab(
        &mut self,
        id: Option<&str>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = match id {
            Some(id) => self.by_short(id)?,
            None => match self.current.as_deref().and_then(|t| self.tab(t)) {
                Some(tab) => tab,
                None => return Err(refused("no tab is current: tabs lists them")),
            },
        };
        let close = CloseTarget {
            target_id: &tab.target,
        };
        self.answered(self.client.send_within(None, &close, self.left()))?;
        if self.current.as_deref() == Some(tab.target.as_str()) {
            self.current = None;
        }
        // The detach may come a little after the answer.
        let client = &self.client;
        self.shared
            .wait_for(Instant::now() + Duration::from_secs(2), |state| {
                (state.tab(&tab.target).is_none() || client.gone().is_some()).then_some(())
            });
        trace.push("closed", &tab.short);
        let mut out = self.tabs(trace);
        out.view.insert_str(0, &format!("closed {}\n", tab.short));
        Ok(out)
    }

    pub(crate) fn history(&mut self, step: i64, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let history = self.send(&tab, &GetNavigationHistory {})?;
        let index = i64::try_from(history.current_index).unwrap_or(i64::MAX) + step;
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        let Some(entry) = history.entries.get(index) else {
            return Err(refused(if step < 0 {
                "there is no page to go back to"
            } else {
                "there is no page to go forward to"
            }));
        };
        let mut watch = self.watch_action(&tab);
        trace.push(
            if step < 0 { "back" } else { "forward" },
            &field(&entry.url, MAX_FIELD),
        );
        let settled = match self.ask(
            &mut watch,
            &tab,
            &NavigateToHistoryEntry { entry_id: entry.id },
            self.until,
        )? {
            Asked::Answer(_) => {
                // A page restored from the back-forward cache fires no load event: wait for the tab to show it,
                // then for it to be complete.
                match self.went(&mut watch, &tab, index)? {
                    Settled::Done => self.complete(&mut watch, &tab, self.until)?,
                    held => held,
                }
            }
            Asked::Dialog => Settled::Dialog,
            Asked::Late => Settled::Loading,
        };
        Ok(self.finish(Outcome::default(), &tab, settled, &[], trace))
    }

    /// Waits until `tab` is at `index` of its history: in its own document, or in that of one of its frames alone.
    fn went(&self, watch: &mut Watch, tab: &Tab, index: usize) -> Result<Settled, Fail> {
        while let Some(event) = watch.next_event(tab, self.until) {
            if dialog_opened(&event, tab) {
                return Ok(Settled::Dialog);
            }
            if shown(&event, tab).is_some() {
                return Ok(Settled::Done);
            }
            // A move within the page, or of a frame of its alone.
            let shows = ["Page.frameNavigated", "Page.navigatedWithinDocument"];
            if shows.contains(&event.method.as_str())
                && self.send(tab, &GetNavigationHistory {})?.current_index == index
            {
                return Ok(self.settle(watch, tab, SETTLE));
            }
        }
        Ok(Settled::Loading)
    }

    /// Waits until the document in `tab` is complete, or `until`.
    fn complete(&self, watch: &mut Watch, tab: &Tab, until: Instant) -> Result<Settled, String> {
        let ms = until.saturating_duration_since(Instant::now()).as_millis();
        let script = format!(
            "new Promise(r => {{ if (document.readyState === 'complete') return r(true); \
             addEventListener('load', () => r(true), {{once: true}}); setTimeout(() => r(false), {ms}); \
             const rest = () => setTimeout(() => r(false), {}); \
             document.readyState === 'loading' ? addEventListener('DOMContentLoaded', rest) : rest(); }})",
            REST.as_millis()
        );
        let script = self.script(&tab.session, &script, self.reading())?;
        Ok(
            match self.ask(watch, tab, &script, until + Duration::from_secs(1))? {
                Asked::Answer(done) if done.result.value == Some(Value::Bool(true)) => {
                    Settled::Done
                }
                Asked::Answer(_) | Asked::Late => Settled::Loading,
                Asked::Dialog => Settled::Dialog,
            },
        )
    }

    pub(crate) fn wait(
        &mut self,
        text: Option<&str>,
        gone: Option<&str>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.current()?;
        // Each look takes what happened by itself since the one before: all of it is told.
        let mut noted = Vec::new();
        let looked = self.look_until(&tab, text, gone, &mut noted, trace);
        if looked.is_err() {
            // The next reply tells them.
            let mut state = self.shared.state();
            noted.append(&mut state.notes);
            state.notes = noted;
            return looked;
        }
        let mut out = looked?;
        for note in noted.iter().rev() {
            out.view.insert_str(0, &format!("note: {note}\n"));
        }
        noted.append(&mut out.facts.notes);
        out.facts.notes = noted;
        Ok(out)
    }

    /// Looks at the page in `tab` until it is as `wait` was asked, or the command's time is up. What is noted before the
    /// last look goes to `noted`.
    fn look_until(
        &mut self,
        tab: &Tab,
        text: Option<&str>,
        gone: Option<&str>,
        noted: &mut Vec<String>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let started = Instant::now();
        // Without a target, any change from the page the last reply showed ends it.
        let mut first = self.shown.clone();
        first = first.filter(|first| first.target == tab.target);
        let mut again = false;
        let [text, gone] =
            [text, gone].map(|text| text.map(|t| (t, snapshot::clean(t).to_lowercase())));
        loop {
            let mut watch = self.watch();
            let mut out = Outcome::default();
            let tab = self.tab(&tab.target).unwrap_or_else(|| tab.clone());
            let said = self.view(&mut out, &tab, Show::Changes, trace)?;
            if out.facts.dialog.is_some() {
                out.stop(
                    Reason::Changed,
                    "a dialog holds up the page; answer it with dialog",
                );
                return Ok(out);
            }
            // The snapshot reads shadow roots and names, the page's own text every line as it is laid out.
            let laid = if text.is_some() || gone.is_some() {
                self.laid_out(&mut watch, &tab, &said.documents, TEXT)
            } else {
                None
            };
            let current = self.tab(&tab.target);
            if current.is_some_and(|tab| tab.dialog.is_some()) {
                // It opened after the page was read: the next look tells it.
                noted.append(&mut out.facts.notes);
                continue;
            }
            let laid = laid.map(|laid| laid.to_lowercase());
            let all = said.page.said.to_lowercase();
            let has = |t: &String| all.contains(t) || laid.as_ref().is_some_and(|l| l.contains(t));
            let met: Option<Vec<String>> = [
                text.as_ref()
                    .map(|(t, sought)| (has(sought), format!("{t:?} is on the page"))),
                // Text is not gone from a page that could not be read.
                gone.as_ref().map(|(g, sought)| {
                    let gone = said.page.whole && laid.is_some() && !has(sought);
                    (gone, format!("{g:?} is not on the page"))
                }),
            ]
            .into_iter()
            .flatten()
            .map(|(met, said)| met.then_some(said))
            .collect();
            match met {
                Some(met) if met.is_empty() => {
                    if !out.facts.notes.is_empty() {
                        out.stop(Reason::Changed, "something happened: see the notes");
                        return Ok(out);
                    }
                    let now = self.read.clone();
                    if first.is_some() && first != now {
                        out.stop(Reason::Changed, "the page changed");
                        return Ok(out);
                    }
                    first = now;
                }
                Some(_)
                    if !again
                        && text
                            .as_ref()
                            .is_some_and(|(_, sought)| !all.contains(sought)) =>
                {
                    // It may have come after the elements were read, so they are read once more.
                    again = true;
                    noted.append(&mut out.facts.notes);
                    continue;
                }
                Some(met) => {
                    // Where the text is, if what is shown has it not.
                    let mut met = met.join(", and ");
                    if let Some((_, sought)) = &text
                        && !out
                            .view
                            .lines()
                            .skip(HEADER)
                            .any(|line| line.to_lowercase().contains(sought))
                    {
                        let (found, count) = lines::find(&said.page.lines, sought);
                        out.view.push_str(&found);
                        if count == 0 {
                            met.push_str(", though no line shows all of it: find a part of it");
                        }
                    }
                    out.stop(Reason::Done, met);
                    return Ok(out);
                }
                None => {}
            }
            if Instant::now() >= self.until {
                trace.push(
                    "wait",
                    &format!("waited {} ms", started.elapsed().as_millis()),
                );
                out.stop(Reason::Bound, "the wait ended before the condition was met");
                return Ok(out);
            }
            noted.append(&mut out.facts.notes);
            // A dialog shows in the next view. No change tells of a value a script set or of a shadow root, nor of what
            // came while the page was read, so it is read again now and then whatever is told.
            let until = self.until.min(Instant::now() + LOOK_AGAIN);
            self.changes(&mut watch, &tab, until)?;
        }
    }

    /// Waits until the page in `tab` changes: its document mutates or it navigates; or `until`.
    pub(crate) fn changes(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        until: Instant,
    ) -> Result<Settled, String> {
        let ms = until.saturating_duration_since(Instant::now()).as_millis();
        // A burst of changes is taken as one: the page is read again 50 ms after the first.
        let script = format!(
            "new Promise(r => {{ const o = new MutationObserver(() => {{ o.disconnect(); clearTimeout(t); \
             setTimeout(() => r(true), 50); }}); const t = setTimeout(() => {{ o.disconnect(); r(false); }}, {ms}); \
             o.observe(document, {{subtree: true, childList: true, characterData: true, attributes: true}}); }})"
        );
        let asked = self
            .script(&tab.session, &script, LOOK_AGAIN)
            .and_then(|script| self.ask(watch, tab, &script, until));
        match asked {
            Ok(Asked::Answer(answer)) if answer.exception_details.is_none() => Ok(Settled::Done),
            Ok(Asked::Dialog) => Ok(Settled::Dialog),
            Ok(Asked::Late) => Ok(Settled::Loading),
            // The document went away under the observer: wait for the next one to show.
            Ok(Asked::Answer(_)) | Err(_) if self.gone().is_none() => {
                navigated(watch, tab, until);
                Ok(Settled::Done)
            }
            Ok(Asked::Answer(_)) | Err(_) => Err(self.gone().unwrap_or_default()),
        }
    }

    pub(crate) fn eval(&mut self, js: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        let tab = self.page()?;
        let mut watch = self.watch();
        trace.push("eval", &field(js, MAX_FIELD));
        // In a block, what it declares goes with it, and the next may declare it again.
        let block = format!("{{\n{js}\n}}");
        let script = Evaluate {
            expression: &block,
            return_by_value: true,
            await_promise: true,
            user_gesture: true,
            context_id: None,
            object_group: None,
        };
        let mut out = Outcome::default();
        let evaluated = match self.ask(&mut watch, &tab, &script, self.until)? {
            Asked::Answer(evaluated) => evaluated,
            Asked::Dialog => return Ok(self.finish(out, &tab, Settled::Dialog, &[], trace)),
            Asked::Late => {
                // Still running, it would hold the tab: every later request to it would wait behind it.
                self.client.post(Some(&tab.session), &TerminateExecution {});
                return Err(Fail(
                    Reason::Bound,
                    "the script had not ended in time: it was stopped, but what it left to a timer or a promise may \
                     go on"
                        .to_owned(),
                ));
            }
        };
        self.header(&mut out, &tab, trace)?;
        if let Some(exception) = evaluated.exception_details {
            let thrown = field(&exception.said(), 2000);
            out.stop(Reason::Error, format!("the script threw: {thrown}"));
            return Ok(out);
        }
        let result = evaluated.result;
        let mut text = match (result.value, result.description) {
            (Some(value), _) => value.to_string(),
            (None, Some(description)) => description,
            (None, None) => result.kind,
        };
        if text.len() > MAX_EVAL {
            let cut = text.floor_char_boundary(MAX_EVAL);
            text.truncate(cut);
            text.push_str("\n... the rest was left out");
        }
        out.view.push_str(&text);
        out.view.push('\n');
        Ok(out)
    }

    pub(crate) fn dialog(
        &mut self,
        accept: bool,
        text: Option<&str>,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let tab = self.current()?;
        let Some((kind, message)) = tab.dialog.clone() else {
            return Err(refused("no dialog is open in the current tab"));
        };
        let before = self.page_tabs();
        let mut watch = self.watch_action(&tab);
        let answer = HandleJavaScriptDialog {
            accept,
            // As the box it is typed in holds to begin with.
            prompt_text: text.or((kind == "prompt").then_some(tab.prompt.as_str())),
        };
        self.send(&tab, &answer)?;
        trace.push(
            "dialog",
            &format!(
                "{} {kind} \"{}\"",
                if accept { "accepted" } else { "dismissed" },
                field(&message, 200)
            ),
        );
        let client = &self.client;
        self.shared
            .wait_for(Instant::now() + Duration::from_secs(2), |state| {
                (state.tab(&tab.target).is_none_or(|t| t.dialog.is_none())
                    || client.gone().is_some())
                .then_some(())
            });
        let mut out = Outcome::default();
        self.emptied(&mut out);
        let settled = self.settle(&mut watch, &tab, SETTLE);
        let opened = self.opened(&before);
        Ok(self.finish(out, &tab, settled, &opened, trace))
    }
}
