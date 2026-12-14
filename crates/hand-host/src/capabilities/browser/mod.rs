//! The `browser` capability: a real Chromium, driven over CDP, the protocol
//! Chrome's developer tools speak.
//!
//! The model reads a page as its accessibility tree ([`snapshot`]), one line
//! an element, each element it can act on marked with a ref, and acts on
//! refs: `click r15`, `type r3 "pear"`. A screenshot is there for when the
//! layout matters, as an image the result carries.
//!
//! The browser is started on the first call, in a process group of its own
//! with CDP on a pipe, so it opens no port; or reached over a WebSocket when
//! one is given. It lives until its hand ends, and is started again if it
//! dies. With an allow list, every document the browser loads, in any tab,
//! redirects and navigations a page starts included, is held until its host
//! is checked, and refused if it is not on the list.

mod allow;
mod cdp;
mod keys;
mod launch;
mod methods;
mod snapshot;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mensor_hand::{CallFuture, Capability};
use mensor_protocol::{CapabilityDecl, MAX_MEDIA_BYTES, Media, OperationDecl, Reply};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;

pub use allow::Allow;
use cdp::{Client, Event};
use methods::{
    ActivateTarget, AttachedToTarget, CaptureScreenshot, Clip, CloseTarget, ContinueRequest,
    CreateTarget, DetachedFromTarget, DispatchKeyEvent, DispatchMouseEvent, Enable, Evaluate,
    FailRequest, FetchEnable, Focus, FrameEvent, FrameNavigated, GetContentQuads, GetFullAxTree,
    GetLayoutMetrics, GetNavigationHistory, GetTargetInfo, InsertText, Navigate,
    NavigateToHistoryEntry, RequestPattern, RequestPaused, RunIfWaitingForDebugger,
    ScrollIntoViewIfNeeded, SetAutoAttach, SetDownloadBehavior,
};
use snapshot::Limits;

/// The longest edge of a screenshot, in pixels: larger ones are scaled
/// down. Claude's limit for an image it reads at full size.
const MAX_EDGE: u32 = 1568;

/// How long a page may take to load before the call returns anyway.
const LOAD: Duration = Duration::from_secs(20);

/// How long after an action a navigation it started is looked for.
const SETTLE: Duration = Duration::from_millis(400);

/// The most a `wait` waits.
const MAX_WAIT: Duration = Duration::from_secs(15);

/// The most bytes of an `eval` result kept.
const MAX_EVAL: usize = 16 * 1024;

/// How the browser is reached, and what it may do.
#[derive(Clone, Debug, Default)]
pub struct BrowserSettings {
    /// The browser to start, or `None` to look for Chromium on `PATH`.
    pub bin: Option<PathBuf>,
    /// A running browser's `webSocketDebuggerUrl` to attach to, in place of
    /// starting one.
    pub connect: Option<String>,
    /// A profile directory that outlives the browser, or `None` for a new
    /// one each time it starts.
    pub profile: Option<PathBuf>,
    /// The hosts it may load pages from.
    pub allow: Allow,
    /// Where downloads go, or `None` to refuse them.
    pub downloads: Option<PathBuf>,
    /// Whether the model may run JavaScript in a page with `eval`.
    pub eval: bool,
    /// More arguments for a browser this hand starts.
    pub args: Vec<String>,
    /// Environment variables a browser this hand starts does not get.
    pub hidden: Vec<String>,
}

/// The `browser` capability. Its copies share one browser.
#[derive(Clone)]
pub struct Browser {
    settings: Arc<BrowserSettings>,
    session: Arc<tokio::sync::Mutex<Option<Session>>>,
    limits: Limits,
}

impl Browser {
    /// A browser as `settings` say, started on the first call.
    pub fn new(settings: BrowserSettings) -> Self {
        Self {
            settings: Arc::new(settings),
            session: Arc::default(),
            limits: Limits::default(),
        }
    }
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browser")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Open {
    url: String,
    #[serde(default)]
    new_tab: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Look {
    #[serde(default)]
    from: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Click {
    #[serde(rename = "ref")]
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Type {
    #[serde(rename = "ref")]
    target: String,
    text: String,
    #[serde(default = "yes")]
    clear: bool,
    #[serde(default)]
    submit: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Press {
    key: String,
    #[serde(default)]
    modifiers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scroll {
    dy: f64,
    #[serde(rename = "ref")]
    target: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shoot {
    #[serde(default)]
    full: bool,
    #[serde(rename = "ref")]
    target: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TabId {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaybeTab {
    id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    text: Option<String>,
    gone: Option<String>,
    ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Eval {
    js: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

fn operation(name: &str, description: &str, input: Value) -> OperationDecl {
    OperationDecl {
        name: name.into(),
        description: description.into(),
        input,
    }
}

const REF: &str = "A ref from the last snapshot, such as r15.";

/// The operations on tabs and history, and `wait`.
fn tab_operations() -> Vec<OperationDecl> {
    let nothing = json!({"type": "object", "properties": {}});
    vec![
        operation(
            "tabs",
            "The open tabs, and which is current.",
            nothing.clone(),
        ),
        operation(
            "tab",
            "Make a tab current, by its id from tabs, and return its snapshot.",
            json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
        ),
        operation(
            "close",
            "Close a tab, the current one unless id is given.",
            json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        ),
        operation(
            "back",
            "Go back a page in the current tab.",
            nothing.clone(),
        ),
        operation("forward", "Go forward a page in the current tab.", nothing),
        operation(
            "wait",
            "Wait until text appears in, or gone disappears from, the snapshot, for at most \
             ms (5000 unless set, 15000 at most), and return the snapshot.",
            json!({"type": "object", "properties": {
                "text": {"type": "string"},
                "gone": {"type": "string"},
                "ms": {"type": "integer"},
            }}),
        ),
    ]
}

impl Capability for Browser {
    fn declare(&self) -> CapabilityDecl {
        let mut operations = vec![
            operation(
                "open",
                "Open a web page (http, https or about:blank) in the current tab, or in a new \
                 one, and return its snapshot.",
                json!({"type": "object", "properties": {
                    "url": {"type": "string"},
                    "newTab": {"type": "boolean", "description": "Open it in a new tab."},
                }, "required": ["url"]}),
            ),
            operation(
                "snapshot",
                "The current page as text: its accessibility tree, one line an element, each \
                 element you can act on marked with a ref such as [r15]. A long page is cut: \
                 ask again with `from` for the rest.",
                json!({"type": "object", "properties": {
                    "from": {"type": "integer", "description": "The first line to show."},
                }}),
            ),
            operation(
                "click",
                "Click an element, wait for any page it opens, and return the new snapshot.",
                json!({"type": "object", "properties": {"ref": {"type": "string", "description": REF}},
                    "required": ["ref"]}),
            ),
            operation(
                "type",
                "Type text into an element, replacing what it holds unless clear is false, and \
                 press Enter after if submit is true. Returns the new snapshot.",
                json!({"type": "object", "properties": {
                    "ref": {"type": "string", "description": REF},
                    "text": {"type": "string"},
                    "clear": {"type": "boolean", "description": "Replace what it holds: true unless set."},
                    "submit": {"type": "boolean", "description": "Press Enter after typing."},
                }, "required": ["ref", "text"]}),
            ),
            operation(
                "key",
                "Press a key in the page: Enter, Tab, Escape, Backspace, Delete, ArrowUp, \
                 ArrowDown, ArrowLeft, ArrowRight, PageUp, PageDown, Home, End, Space, or one \
                 character. Returns the new snapshot.",
                json!({"type": "object", "properties": {
                    "key": {"type": "string"},
                    "modifiers": {"type": "array", "items": {"enum": ["alt", "ctrl", "meta", "shift"]}},
                }, "required": ["key"]}),
            ),
            operation(
                "scroll",
                "Scroll the page, or the element with ref, by dy CSS pixels: positive is down.",
                json!({"type": "object", "properties": {
                    "dy": {"type": "number"},
                    "ref": {"type": "string", "description": REF},
                }, "required": ["dy"]}),
            ),
            operation(
                "screenshot",
                "A PNG of what the current tab shows, of the whole page, or of one element. \
                 Take one only when the layout matters: a snapshot is cheaper.",
                json!({"type": "object", "properties": {
                    "full": {"type": "boolean", "description": "The whole page, not only what is in view."},
                    "ref": {"type": "string", "description": REF},
                }}),
            ),
        ];
        operations.extend(tab_operations());
        if self.settings.eval {
            operations.push(operation(
                "eval",
                "Run JavaScript in the current page and return its value as JSON.",
                json!({"type": "object", "properties": {"js": {"type": "string"}}, "required": ["js"]}),
            ));
        }
        CapabilityDecl {
            name: "browser".into(),
            operations,
        }
    }

    fn call(&self, operation: &str, input: Value) -> CallFuture<'_> {
        let operation = operation.to_owned();
        Box::pin(async move {
            let mut held = self.session.lock().await;
            if held
                .as_ref()
                .is_some_and(|session| session.client.gone().is_some())
            {
                *held = None;
            }
            if held.is_none() {
                match Session::start(&self.settings, self.limits).await {
                    Ok(session) => *held = Some(session),
                    Err(error) => {
                        return Reply::Error(format!("the browser could not start: {error}"));
                    }
                }
            }
            let session = held.as_mut().expect("a session was just started");
            let reply = session.run(&operation, input).await;
            if let Some(why) = session.client.gone() {
                *held = None;
                if let Reply::Error(error) = reply {
                    return Reply::Error(format!(
                        "{error} ({why}; it starts again on the next call)"
                    ));
                }
            }
            reply
        })
    }
}

fn read<T: for<'de> Deserialize<'de>>(operation: &str, input: Value) -> Result<T, String> {
    mensor_hand::input(operation, input).map_err(|reply| match reply {
        Reply::Error(error) => error,
        other => format!("{other:?}"),
    })
}

/// One tab the hand is attached to.
#[derive(Clone, Debug)]
struct Tab {
    /// What the model calls it: `t1`, `t2`, ...
    short: String,
    target: String,
    session: String,
    ready: bool,
    refs: HashSet<i64>,
}

/// What the event task keeps up to date.
#[derive(Default)]
struct Shared {
    tabs: Mutex<Vec<Tab>>,
    blocked: Mutex<Vec<String>>,
    next: AtomicU32,
}

impl Shared {
    fn tabs(&self) -> std::sync::MutexGuard<'_, Vec<Tab>> {
        self.tabs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tab(&self, target: &str) -> Option<Tab> {
        self.tabs().iter().find(|tab| tab.target == target).cloned()
    }

    fn take_blocked(&self) -> Vec<String> {
        std::mem::take(&mut *self.blocked.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct Session {
    client: Client,
    shared: Arc<Shared>,
    settings: Arc<BrowserSettings>,
    limits: Limits,
    current: Option<String>,
    _owned: Option<launch::Owned>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Session {
    async fn start(settings: &Arc<BrowserSettings>, limits: Limits) -> Result<Self, String> {
        let (client, requests, events) = Client::new();
        let mut tasks = Vec::new();
        let owned = if let Some(url) = &settings.connect {
            tasks.extend(cdp::over_websocket(&client, requests, url).await?);
            None
        } else {
            let bin = match &settings.bin {
                Some(bin) => bin.clone(),
                None => launch::find_browser()
                    .ok_or("no Chromium was found on PATH: give one with --browser-bin")?,
            };
            if let Some(profile) = &settings.profile {
                std::fs::create_dir_all(profile)
                    .map_err(|error| format!("{} cannot be used: {error}", profile.display()))?;
            }
            Some(launch::launch(
                &launch::Launch {
                    bin: &bin,
                    profile: settings.profile.as_deref(),
                    args: &settings.args,
                    hidden: &settings.hidden,
                },
                &client,
                requests,
            )?)
        };
        let shared = Arc::new(Shared::default());
        tasks.push(tokio::spawn(watch(
            client.clone(),
            Arc::clone(&shared),
            settings.allow.clone(),
            events,
        )));
        let mut session = Self {
            client,
            shared,
            settings: Arc::clone(settings),
            limits,
            current: None,
            _owned: owned,
            tasks,
        };
        session
            .client
            .send(
                None,
                &SetAutoAttach {
                    auto_attach: true,
                    wait_for_debugger_on_start: true,
                    flatten: true,
                },
            )
            .await?;
        let downloads = match &settings.downloads {
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .map_err(|error| format!("{} cannot be used: {error}", dir.display()))?;
                Some(
                    std::path::absolute(dir)
                        .map_err(|error| error.to_string())?
                        .display()
                        .to_string(),
                )
            }
            None => None,
        };
        let behaviour = SetDownloadBehavior {
            behavior: if downloads.is_some() { "allow" } else { "deny" },
            download_path: downloads.as_deref(),
        };
        if let Err(error) = session.client.send(None, &behaviour).await {
            tracing::warn!("the browser's downloads could not be set: {error}");
        }
        if settings.connect.is_none() {
            // The tab the browser starts with.
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                let first = session.shared.tabs().iter().find(|tab| tab.ready).cloned();
                if let Some(tab) = first {
                    session.current = Some(tab.target);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        Ok(session)
    }

    async fn run(&mut self, operation: &str, input: Value) -> Reply {
        let result = match operation {
            "open" => match read::<Open>(operation, input) {
                Ok(open) => self.open(open).await,
                Err(error) => Err(error),
            },
            "snapshot" => match read::<Look>(operation, input) {
                Ok(look) => self.look(look.from).await,
                Err(error) => Err(error),
            },
            "click" => match read::<Click>(operation, input) {
                Ok(click) => self.click(&click.target).await,
                Err(error) => Err(error),
            },
            "type" => match read::<Type>(operation, input) {
                Ok(typed) => self.type_in(typed).await,
                Err(error) => Err(error),
            },
            "key" => match read::<Press>(operation, input) {
                Ok(press) => self.key(press).await,
                Err(error) => Err(error),
            },
            "scroll" => match read::<Scroll>(operation, input) {
                Ok(scroll) => self.scroll(scroll).await,
                Err(error) => Err(error),
            },
            "screenshot" => {
                return match read::<Shoot>(operation, input) {
                    Ok(shoot) => match self.screenshot(shoot).await {
                        Ok((text, media)) => Reply::shown(Value::String(text), vec![media]),
                        Err(error) => Reply::Error(error),
                    },
                    Err(error) => Reply::Error(error),
                };
            }
            "tabs" => match read::<Nothing>(operation, input) {
                Ok(_) => self.tabs().await,
                Err(error) => Err(error),
            },
            "tab" => match read::<TabId>(operation, input) {
                Ok(tab) => self.switch(&tab.id).await,
                Err(error) => Err(error),
            },
            "close" => match read::<MaybeTab>(operation, input) {
                Ok(tab) => self.close(tab.id.as_deref()).await,
                Err(error) => Err(error),
            },
            "back" | "forward" => match read::<Nothing>(operation, input) {
                Ok(_) => self.history(if operation == "back" { -1 } else { 1 }).await,
                Err(error) => Err(error),
            },
            "wait" => match read::<Wait>(operation, input) {
                Ok(wait) => self.wait(wait).await,
                Err(error) => Err(error),
            },
            "eval" if self.settings.eval => match read::<Eval>(operation, input) {
                Ok(eval) => self.eval(&eval.js).await,
                Err(error) => Err(error),
            },
            other => Err(format!("browser has no operation named {other}")),
        };
        match result {
            Ok(text) => Reply::Output(Value::String(text)),
            Err(error) => Reply::Error(error),
        }
    }

    /// The current tab, or a new one if there is none.
    async fn current(&mut self) -> Result<Tab, String> {
        if let Some(tab) = self
            .current
            .as_deref()
            .and_then(|target| self.shared.tab(target))
        {
            return Ok(tab);
        }
        let target = self
            .client
            .send(None, &CreateTarget { url: "about:blank" })
            .await?
            .target_id;
        let tab = self.ready(&target).await?;
        self.current = Some(target);
        Ok(tab)
    }

    /// The tab of `target` once the hand has set it up.
    async fn ready(&self, target: &str) -> Result<Tab, String> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(tab) = self.shared.tab(target).filter(|tab| tab.ready) {
                return Ok(tab);
            }
            if Instant::now() > until {
                return Err("a new tab was not ready in time".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn open(&mut self, open: Open) -> Result<String, String> {
        if !allow::openable(&open.url) {
            return Err("only http, https and about:blank pages can be opened".into());
        }
        if !self.settings.allow.allows(&open.url) {
            return Err(refused(&open.url));
        }
        if open.new_tab {
            let target = self
                .client
                .send(None, &CreateTarget { url: "about:blank" })
                .await?
                .target_id;
            self.ready(&target).await?;
            self.current = Some(target);
        }
        let tab = self.current().await?;
        let mut events = self.client.subscribe();
        let navigated = self
            .client
            .send(Some(&tab.session), &Navigate { url: &open.url })
            .await?;
        if let Some(error) = navigated.error_text {
            if error.contains("ERR_BLOCKED_BY_CLIENT") {
                let blocked = self.shared.take_blocked();
                let url = blocked.last().map_or(open.url.as_str(), String::as_str);
                return Err(refused(url));
            }
            return Err(format!("{} could not be opened: {error}", open.url));
        }
        let loaded = navigated.loader_id.is_none() || loaded(&mut events, &tab.session, LOAD).await;
        let _ = navigated.frame_id;
        self.page(&tab, 0, true, !loaded, &[]).await
    }

    async fn look(&mut self, from: usize) -> Result<String, String> {
        let tab = self.current().await?;
        self.page(&tab, from, false, false, &[]).await
    }

    /// The page in `tab` as the model reads it: where it is, what happened,
    /// and the snapshot from line `from`.
    async fn page(
        &self,
        tab: &Tab,
        from: usize,
        status: bool,
        loading: bool,
        opened: &[String],
    ) -> Result<String, String> {
        let info = self
            .client
            .send(
                None,
                &GetTargetInfo {
                    target_id: &tab.target,
                },
            )
            .await?
            .target_info;
        let tree = self
            .client
            .send(Some(&tab.session), &GetFullAxTree {})
            .await?;
        let snapshot = snapshot::render(&tree.nodes, from, self.limits);
        if let Some(kept) = self
            .shared
            .tabs()
            .iter_mut()
            .find(|kept| kept.target == tab.target)
        {
            kept.refs = snapshot.refs;
        }
        let mut text = format!("tab {}: {}\nurl: {}\n", tab.short, info.title, info.url);
        if status && let Some(code) = self.status(tab).await {
            let _ = writeln!(text, "status: {code}");
        }
        if loading {
            text.push_str("note: the page was still loading\n");
        }
        for url in self.shared.take_blocked() {
            let _ = writeln!(text, "blocked by the allow list: {url}");
        }
        if !opened.is_empty() {
            let _ = writeln!(text, "opened: {}", opened.join(", "));
        }
        text.push_str("---\n");
        text.push_str(&snapshot.text);
        Ok(text)
    }

    /// The HTTP status of the page in `tab`, where the browser knows it.
    async fn status(&self, tab: &Tab) -> Option<u64> {
        let evaluated = self
            .client
            .send(
                Some(&tab.session),
                &Evaluate {
                    expression: "(() => { const e = performance.getEntriesByType('navigation')[0]; \
                                 return e && e.responseStatus ? e.responseStatus : null; })()",
                    return_by_value: true,
                    await_promise: false,
                    user_gesture: false,
                },
            )
            .await
            .ok()?;
        evaluated.result.value.as_ref().and_then(Value::as_u64)
    }

    /// The node a ref names, if the last snapshot of `tab` had it.
    fn node(tab: &Tab, target: &str) -> Result<i64, String> {
        let id = target
            .trim()
            .trim_start_matches(['[', 'r', 'R'])
            .trim_end_matches(']')
            .parse::<i64>()
            .map_err(|_| format!("{target} is not a ref such as r15"))?;
        if tab.refs.contains(&id) {
            Ok(id)
        } else {
            Err(format!(
                "r{id} is not on this page: take a snapshot for its refs"
            ))
        }
    }

    /// The middle of `node` in the viewport, once it has been scrolled into
    /// view.
    async fn point(&self, tab: &Tab, node: i64) -> Result<(f64, f64), String> {
        let _ = self
            .client
            .send(
                Some(&tab.session),
                &ScrollIntoViewIfNeeded {
                    backend_node_id: node,
                },
            )
            .await;
        let quads = self
            .client
            .send(
                Some(&tab.session),
                &GetContentQuads {
                    backend_node_id: node,
                },
            )
            .await?;
        let quad = quads
            .quads
            .iter()
            .find(|quad| quad.len() == 8)
            .ok_or_else(|| format!("r{node} takes no space on the page: it may be hidden"))?;
        let x = (quad[0] + quad[2] + quad[4] + quad[6]) / 4.0;
        let y = (quad[1] + quad[3] + quad[5] + quad[7]) / 4.0;
        Ok((x, y))
    }

    fn page_tabs(&self) -> HashSet<String> {
        self.shared
            .tabs()
            .iter()
            .map(|tab| tab.target.clone())
            .collect()
    }

    /// The tabs that are new since `before`, by their short names.
    fn opened(&self, before: &HashSet<String>) -> Vec<String> {
        self.shared
            .tabs()
            .iter()
            .filter(|tab| !before.contains(&tab.target))
            .map(|tab| tab.short.clone())
            .collect()
    }

    async fn click(&mut self, target: &str) -> Result<String, String> {
        let tab = self.current().await?;
        let node = Self::node(&tab, target)?;
        let (x, y) = self.point(&tab, node).await?;
        let before = self.page_tabs();
        let mut events = self.client.subscribe();
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let pressing = kind != "mouseMoved";
            self.client
                .send(
                    Some(&tab.session),
                    &DispatchMouseEvent {
                        kind,
                        x,
                        y,
                        button: pressing.then_some("left"),
                        click_count: pressing.then_some(1),
                        delta_x: None,
                        delta_y: None,
                    },
                )
                .await?;
        }
        let loading = !settled(&mut events, &tab).await;
        let opened = self.opened(&before);
        self.page(&tab, 0, false, loading, &opened).await
    }

    async fn press(
        &self,
        tab: &Tab,
        key: &keys::Key,
        modifiers: u8,
        commands: &[&str],
    ) -> Result<(), String> {
        // Text is typed only by a key alone or with shift.
        let text = key.text.as_deref().filter(|_| modifiers & !8 == 0);
        let down = DispatchKeyEvent {
            kind: if text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            },
            modifiers,
            key: &key.dom,
            code: &key.code,
            text,
            windows_virtual_key_code: key.virtual_code,
            commands,
        };
        self.client.send(Some(&tab.session), &down).await?;
        let up = DispatchKeyEvent {
            kind: "keyUp",
            text: None,
            commands: &[],
            ..down
        };
        self.client.send(Some(&tab.session), &up).await?;
        Ok(())
    }

    async fn type_in(&mut self, typed: Type) -> Result<String, String> {
        let tab = self.current().await?;
        let node = Self::node(&tab, &typed.target)?;
        let _ = self
            .client
            .send(
                Some(&tab.session),
                &ScrollIntoViewIfNeeded {
                    backend_node_id: node,
                },
            )
            .await;
        self.client
            .send(
                Some(&tab.session),
                &Focus {
                    backend_node_id: node,
                },
            )
            .await?;
        if typed.clear {
            let a = keys::key("a").expect("a is a key");
            self.press(&tab, &a, 2, &["selectAll"]).await?;
            let backspace = keys::key("Backspace").expect("Backspace is a key");
            self.press(&tab, &backspace, 0, &[]).await?;
        }
        if !typed.text.is_empty() {
            self.client
                .send(Some(&tab.session), &InsertText { text: &typed.text })
                .await?;
        }
        let before = self.page_tabs();
        let mut events = self.client.subscribe();
        if typed.submit {
            let enter = keys::key("Enter").expect("Enter is a key");
            self.press(&tab, &enter, 0, &[]).await?;
        }
        let loading = !settled(&mut events, &tab).await;
        let opened = self.opened(&before);
        self.page(&tab, 0, false, loading, &opened).await
    }

    async fn key(&mut self, press: Press) -> Result<String, String> {
        let tab = self.current().await?;
        let key = keys::key(&press.key)
            .ok_or_else(|| format!("{} is not a key this knows", press.key))?;
        let modifiers = keys::modifiers(&press.modifiers)?;
        let before = self.page_tabs();
        let mut events = self.client.subscribe();
        self.press(&tab, &key, modifiers, &[]).await?;
        let loading = !settled(&mut events, &tab).await;
        let opened = self.opened(&before);
        self.page(&tab, 0, false, loading, &opened).await
    }

    async fn scroll(&mut self, scroll: Scroll) -> Result<String, String> {
        let tab = self.current().await?;
        let (x, y) = if let Some(target) = &scroll.target {
            let node = Self::node(&tab, target)?;
            self.point(&tab, node).await?
        } else {
            let metrics = self
                .client
                .send(Some(&tab.session), &GetLayoutMetrics {})
                .await?;
            let view = metrics.css_visual_viewport;
            (view.client_width / 2.0, view.client_height / 2.0)
        };
        self.client
            .send(
                Some(&tab.session),
                &DispatchMouseEvent {
                    kind: "mouseWheel",
                    x,
                    y,
                    button: None,
                    click_count: None,
                    delta_x: Some(0.0),
                    delta_y: Some(scroll.dy),
                },
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let metrics = self
            .client
            .send(Some(&tab.session), &GetLayoutMetrics {})
            .await?;
        let view = metrics.css_visual_viewport;
        let mut text = self.page(&tab, 0, false, false, &[]).await?;
        text.insert_str(
            0,
            &format!(
                "scrolled: the view now starts {:.0}px from the top of a {:.0}px page\n",
                view.page_y, metrics.css_content_size.height
            ),
        );
        Ok(text)
    }

    /// What a screenshot covers, as a clip of the page, and its name.
    async fn area(&self, tab: &Tab, shoot: &Shoot) -> Result<(Clip, String), String> {
        let metrics = self
            .client
            .send(Some(&tab.session), &GetLayoutMetrics {})
            .await?;
        let view = &metrics.css_visual_viewport;
        let area = if let Some(target) = &shoot.target {
            let node = Self::node(tab, target)?;
            self.point(tab, node).await?;
            // Where it is now that it has been scrolled to.
            let metrics = self
                .client
                .send(Some(&tab.session), &GetLayoutMetrics {})
                .await?;
            let view = &metrics.css_visual_viewport;
            let quads = self
                .client
                .send(
                    Some(&tab.session),
                    &GetContentQuads {
                        backend_node_id: node,
                    },
                )
                .await?;
            let points: Vec<f64> = quads.quads.into_iter().flatten().collect();
            let xs = points.iter().step_by(2);
            let ys = points.iter().skip(1).step_by(2);
            let (left, right) = xs.fold((f64::MAX, f64::MIN), |(l, r), &x| (l.min(x), r.max(x)));
            let (top, bottom) = ys.fold((f64::MAX, f64::MIN), |(t, b), &y| (t.min(y), b.max(y)));
            if right <= left || bottom <= top {
                return Err(format!(
                    "r{node} takes no space on the page: it may be hidden"
                ));
            }
            let clip = Clip {
                x: left + view.page_x,
                y: top + view.page_y,
                width: right - left,
                height: bottom - top,
                scale: 1.0,
            };
            (clip, format!("r{node}"))
        } else if shoot.full {
            let size = &metrics.css_content_size;
            let clip = Clip {
                x: 0.0,
                y: 0.0,
                width: size.width.max(1.0),
                height: size.height.clamp(1.0, 16_384.0),
                scale: 1.0,
            };
            (clip, "the whole page".to_owned())
        } else {
            let clip = Clip {
                x: view.page_x,
                y: view.page_y,
                width: view.client_width.max(1.0),
                height: view.client_height.max(1.0),
                scale: 1.0,
            };
            (clip, "the view".to_owned())
        };
        Ok(area)
    }

    async fn screenshot(&mut self, shoot: Shoot) -> Result<(String, Media), String> {
        let tab = self.current().await?;
        let (mut clip, what) = self.area(&tab, &shoot).await?;

        let capture = |clip: Clip, format: &'static str, quality: Option<u8>| CaptureScreenshot {
            format,
            quality,
            clip,
            capture_beyond_viewport: shoot.full,
        };
        let mut png = String::new();
        let mut size = (0, 0);
        for _ in 0..3 {
            png = self
                .client
                .send(Some(&tab.session), &capture(clip, "png", None))
                .await?
                .data;
            size = keys::png_size(&png).ok_or("the browser's screenshot is not a PNG")?;
            let long = size.0.max(size.1);
            if long <= MAX_EDGE {
                break;
            }
            clip.scale *= f64::from(MAX_EDGE) / f64::from(long) * 0.995;
        }
        if size.0.max(size.1) > MAX_EDGE {
            return Err("the screenshot could not be made small enough".into());
        }
        let mut media = Media {
            media_type: "image/png".into(),
            width: size.0,
            height: size.1,
            data: png,
        };
        // A photo-like page may make a PNG too large: a JPEG of it is not.
        for quality in [85, 60] {
            if media.data.len() <= MAX_MEDIA_BYTES {
                break;
            }
            media.data = self
                .client
                .send(Some(&tab.session), &capture(clip, "jpeg", Some(quality)))
                .await?
                .data;
            media.media_type = "image/jpeg".into();
        }
        if media.data.len() > MAX_MEDIA_BYTES {
            return Err(
                "the screenshot is too large even as a JPEG: take one of the view or of an element"
                    .into(),
            );
        }
        let info = self
            .client
            .send(
                None,
                &GetTargetInfo {
                    target_id: &tab.target,
                },
            )
            .await?
            .target_info;
        let text = format!(
            "screenshot of {what} in tab {}, {}×{} px at {:.2} of CSS size\nurl: {}",
            tab.short, media.width, media.height, clip.scale, info.url
        );
        Ok((text, media))
    }

    async fn tabs(&mut self) -> Result<String, String> {
        let tabs = self.shared.tabs().clone();
        if tabs.is_empty() {
            return Ok("no tabs are open: open makes one".into());
        }
        let mut text = String::new();
        for tab in tabs {
            let info = self
                .client
                .send(
                    None,
                    &GetTargetInfo {
                        target_id: &tab.target,
                    },
                )
                .await;
            let (title, url) = info.map_or((String::new(), String::new()), |info| {
                (info.target_info.title, info.target_info.url)
            });
            let mark = if self.current.as_deref() == Some(tab.target.as_str()) {
                " (current)"
            } else {
                ""
            };
            let _ = writeln!(text, "{}{mark}: {title} - {url}", tab.short);
        }
        Ok(text)
    }

    fn by_short(&self, id: &str) -> Result<Tab, String> {
        self.shared
            .tabs()
            .iter()
            .find(|tab| tab.short == id.trim())
            .cloned()
            .ok_or_else(|| format!("there is no tab {id}: tabs lists them"))
    }

    async fn switch(&mut self, id: &str) -> Result<String, String> {
        let tab = self.by_short(id)?;
        self.client
            .send(
                None,
                &ActivateTarget {
                    target_id: &tab.target,
                },
            )
            .await?;
        self.current = Some(tab.target.clone());
        self.page(&tab, 0, false, false, &[]).await
    }

    async fn close(&mut self, id: Option<&str>) -> Result<String, String> {
        let tab = match id {
            Some(id) => self.by_short(id)?,
            None => self.current().await?,
        };
        self.client
            .send(
                None,
                &CloseTarget {
                    target_id: &tab.target,
                },
            )
            .await?;
        if self.current.as_deref() == Some(tab.target.as_str()) {
            self.current = None;
        }
        // The detach may arrive a little after the answer.
        let until = Instant::now() + Duration::from_secs(2);
        while self.shared.tab(&tab.target).is_some() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut text = format!("closed {}\n", tab.short);
        text.push_str(&self.tabs().await?);
        Ok(text)
    }

    async fn history(&mut self, step: i64) -> Result<String, String> {
        let tab = self.current().await?;
        let history = self
            .client
            .send(Some(&tab.session), &GetNavigationHistory {})
            .await?;
        // Pages the allow list refused stay in the history as error pages:
        // going back or forward passes over them.
        let mut index = i64::try_from(history.current_index).unwrap_or(i64::MAX);
        let entry = loop {
            index += step;
            let Some(entry) = usize::try_from(index)
                .ok()
                .and_then(|index| history.entries.get(index))
            else {
                return Err(if step < 0 {
                    "there is no page to go back to".into()
                } else {
                    "there is no page to go forward to".into()
                });
            };
            if self.settings.allow.allows(&entry.url) {
                break entry;
            }
        };
        let mut events = self.client.subscribe();
        self.client
            .send(
                Some(&tab.session),
                &NavigateToHistoryEntry { entry_id: entry.id },
            )
            .await?;
        // A page restored from the back-forward cache fires no load event:
        // wait for the tab to show it, then for it to be complete.
        let until = Instant::now() + LOAD;
        let shown = navigated(&mut events, &tab, until).await;
        let loaded = shown && self.complete(&tab, until).await;
        self.page(&tab, 0, false, !loaded, &[]).await
    }

    /// Waits until the document in `tab` is complete, or `until`.
    async fn complete(&self, tab: &Tab, until: Instant) -> bool {
        loop {
            let state = self
                .client
                .send(
                    Some(&tab.session),
                    &Evaluate {
                        expression: "document.readyState",
                        return_by_value: true,
                        await_promise: false,
                        user_gesture: false,
                    },
                )
                .await;
            if state.is_ok_and(|state| state.result.value == Some(Value::from("complete"))) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait(&mut self, wait: Wait) -> Result<String, String> {
        let tab = self.current().await?;
        let limit = Duration::from_millis(wait.ms.unwrap_or(5000)).min(MAX_WAIT);
        let until = Instant::now() + limit;
        loop {
            let text = self.page(&tab, 0, false, false, &[]).await?;
            let appeared = wait.text.as_ref().is_none_or(|t| text.contains(t.as_str()));
            let went = wait
                .gone
                .as_ref()
                .is_none_or(|g| !text.contains(g.as_str()));
            if appeared && went {
                return Ok(text);
            }
            if Instant::now() >= until {
                return Ok(format!(
                    "waited {} ms and it did not happen\n{text}",
                    limit.as_millis()
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn eval(&mut self, js: &str) -> Result<String, String> {
        let tab = self.current().await?;
        let evaluated = self
            .client
            .send(
                Some(&tab.session),
                &Evaluate {
                    expression: js,
                    return_by_value: true,
                    await_promise: true,
                    user_gesture: true,
                },
            )
            .await?;
        if let Some(exception) = evaluated.exception_details {
            let detail = exception
                .exception
                .and_then(|e| e.description)
                .unwrap_or_default();
            return Err(format!("{} {detail}", exception.text).trim().to_owned());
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
        Ok(text)
    }
}

fn refused(url: &str) -> String {
    let host = allow::host(url).unwrap_or_else(|| url.to_owned());
    format!("refused: {host} is not on this hand's allow list")
}

/// Waits until the page in `session` has loaded, or `limit` passes.
async fn loaded(events: &mut broadcast::Receiver<Event>, session: &str, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(until, events.recv()).await {
            Ok(Ok(event)) => {
                if event.method == "Page.loadEventFired"
                    && event.session.as_deref() == Some(session)
                {
                    return true;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return false,
        }
    }
}

/// Waits until the main frame of `tab` shows a new document, or `until`.
async fn navigated(events: &mut broadcast::Receiver<Event>, tab: &Tab, until: Instant) -> bool {
    loop {
        match tokio::time::timeout_at(until, events.recv()).await {
            Ok(Ok(event)) => {
                if event.method == "Page.frameNavigated"
                    && event.session.as_deref() == Some(tab.session.as_str())
                    && serde_json::from_value::<FrameNavigated>(event.params)
                        .is_ok_and(|navigated| navigated.frame.id == tab.target)
                {
                    return true;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return false,
        }
    }
}

/// After an action: if it started loading a new page in `tab`, waits for it
/// to load. False if it is still loading.
async fn settled(events: &mut broadcast::Receiver<Event>, tab: &Tab) -> bool {
    let until = Instant::now() + SETTLE;
    loop {
        match tokio::time::timeout_at(until, events.recv()).await {
            Ok(Ok(event)) => {
                let navigating = matches!(
                    event.method.as_str(),
                    "Page.frameRequestedNavigation" | "Page.frameStartedLoading"
                );
                if navigating
                    && event.session.as_deref() == Some(tab.session.as_str())
                    && serde_json::from_value::<FrameEvent>(event.params)
                        .is_ok_and(|frame| frame.frame_id == tab.target)
                {
                    return loaded(events, &tab.session, LOAD).await;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return true,
        }
    }
}

/// Keeps the tabs up to date, sets up each new one before it runs, and
/// holds every document request until the allow list has passed it.
async fn watch(
    client: Client,
    shared: Arc<Shared>,
    allow: Allow,
    mut events: mpsc::UnboundedReceiver<Event>,
) {
    while let Some(event) = events.recv().await {
        match event.method.as_str() {
            "Target.attachedToTarget" => {
                if let Ok(attached) = serde_json::from_value::<AttachedToTarget>(event.params) {
                    attach(&client, &shared, allow.limits(), attached);
                }
            }
            "Target.detachedFromTarget" => {
                if let Ok(detached) = serde_json::from_value::<DetachedFromTarget>(event.params) {
                    shared
                        .tabs()
                        .retain(|tab| tab.session != detached.session_id);
                }
            }
            "Fetch.requestPaused" => {
                if let Ok(paused) = serde_json::from_value::<RequestPaused>(event.params) {
                    pass(&client, &shared, &allow, event.session, paused);
                }
            }
            _ => {}
        }
    }
}

/// Takes a new target: a tab is listed, and set up before it runs.
fn attach(client: &Client, shared: &Arc<Shared>, limits: bool, attached: AttachedToTarget) {
    let page = attached.target_info.kind == "page";
    if page {
        let number = shared.next.fetch_add(1, Ordering::Relaxed) + 1;
        shared.tabs().push(Tab {
            short: format!("t{number}"),
            target: attached.target_info.target_id.clone(),
            session: attached.session_id.clone(),
            ready: false,
            refs: HashSet::new(),
        });
    }
    let client = client.clone();
    let shared = Arc::clone(shared);
    tokio::spawn(async move {
        let session = Some(attached.session_id.as_str());
        if page {
            if limits {
                let fetch = FetchEnable {
                    patterns: [RequestPattern {
                        url_pattern: "*",
                        resource_type: "Document",
                        request_stage: "Request",
                    }],
                };
                if let Err(error) = client.send(session, &fetch).await {
                    tracing::warn!("a tab's requests cannot be checked: {error}");
                    // Never run a page the allow list cannot see.
                    let _ = client
                        .send(
                            None,
                            &CloseTarget {
                                target_id: &attached.target_info.target_id,
                            },
                        )
                        .await;
                    return;
                }
            }
            let _ = client.send(session, &Enable {}).await;
        }
        if attached.waiting_for_debugger {
            let _ = client.send(session, &RunIfWaitingForDebugger {}).await;
        }
        if let Some(tab) = shared
            .tabs()
            .iter_mut()
            .find(|tab| tab.session == attached.session_id)
        {
            tab.ready = true;
        }
    });
}

/// Lets a held document request go on if the allow list passes it, and
/// fails it otherwise.
fn pass(
    client: &Client,
    shared: &Shared,
    allow: &Allow,
    session: Option<String>,
    paused: RequestPaused,
) {
    let passes = allow.allows(&paused.request.url);
    if !passes {
        let mut blocked = shared
            .blocked
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if blocked.len() < 20 {
            blocked.push(paused.request.url.clone());
        }
    }
    let client = client.clone();
    tokio::spawn(async move {
        let session = session.as_deref();
        let id = paused.request_id.as_str();
        let _ = if passes {
            client
                .send(session, &ContinueRequest { request_id: id })
                .await
        } else {
            client
                .send(
                    session,
                    &FailRequest {
                        request_id: id,
                        error_reason: "BlockedByClient",
                    },
                )
                .await
        };
    });
}
