//! A secret put into a password field for a caller whose mind must never see it. The caller asks for `field` first: what
//! the browser itself knows of the page and the field, and a picture, for whoever decides. Then `fill` puts the secret
//! in, only if all of that is still so, and presses Enter; and it is out of the field again before anything else is
//! done. What the browser then still says of it is blanked as it comes in, before any of it is cut or shown, and no
//! picture is made of a page that shows it.

use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant};

use harness_kit::{Reason, Trace};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::blank::BLANK;
use crate::keys::{self, Key};
use crate::methods::{
    Area, CallArgument, CallFunctionOn, Clip, DescribeObject, DisableSecurity, EnableSecurity,
    Evaluate, Focus, GetLayoutMetrics, GetNodeForLocation, ReleaseObjectGroup,
    VisibleSecurityState, VisualViewport,
};
use crate::outcome::{Fail, Outcome, refused};
use crate::page::named;
use crate::session::{HIT, LOOK_AGAIN, OURS, READ_LATE, Session};
use crate::settle::{Asked as Answered, SETTLE, Settled, Watch};
use crate::snapshot::Ref;
use crate::watch::Tab;
use crate::{MAX_FIELD, field};

/// The most a mark is: past it, a reader of JSON may round it.
pub(crate) const MAX_MARK: u64 = 1 << 53;

/// The most characters of a page's site, and of all those its form sends to: none is ever cut.
const MAX_SITES: usize = 2000;

/// How long the browser may take to say how a page is connected, or that a page has gone.
const TOLD: Duration = Duration::from_secs(2);

/// What of the field may be covered, across its width: past the last there is often a button that shows what it holds.
const ACROSS: [f64; 3] = [0.15, 0.4, 0.65];

/// What the page itself cannot lie about, as this runs in the harness's own world. A page may still give its form's
/// fields the names of a form's properties, so those are read past them.
const LOOK: &str = "function look(input) {
    const roots = [];
    let form = null;
    // The parts of a web component are in no form of the page's: it is the component that is.
    for (let at = input; at && !form; at = roots.at(-1).host) {
        const root = at.getRootNode();
        const names = at !== input && at.getAttribute('form');
        roots.push(root);
        form = at.form instanceof HTMLFormElement ? at.form : names ? root.getElementById(names) : at.closest('form');
    }
    const action = Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'action').get;
    const to = !(form instanceof HTMLFormElement) ? [] : [action.call(form), ...roots.flatMap(root =>
        [...root.querySelectorAll('[formaction]')].filter(e => e.form === form).map(e => e.formAction))];
    const sends = to.map(to => new URL(to, location.href)).filter(to => to.protocol !== 'javascript:')
        .map(to => to.origin === 'null' ? to.protocol : to.origin);
    let clear = 1;
    for (let up = input; up; up = up.assignedSlot || up.parentElement || up.getRootNode().host) clear *= getComputedStyle(up).opacity;
    const box = input.getBoundingClientRect();
    return {
        // Not its address's: a page in a sandbox is not of the site it came from.
        site: self.origin,
        url: location.href,
        password: input.localName === 'input' && input.type === 'password' && !input.matches(':disabled') && !input.readOnly,
        framed: window !== window.top || input.ownerDocument !== document,
        visible: input.isConnected && input.checkVisibility({visibilityProperty: true}) && clear > 0.5
            && box.width >= 24 && box.height >= 10,
        sends: [...new Set(sends)].sort(),
    };
}";

/// Whether the page still has the secret that was filled in: in its field, or in one it put in that one's place. With
/// `empty`, takes it out of all of them, as a person would.
const LEFT: &str = "function left(empty) {
    const key = Symbol.for('browser-harness');
    const {input, text} = globalThis[key] ?? {};
    const held = input?.value && (empty || input.isConnected) ? [input] : [];
    const roots = input ? [document] : [];
    for (const root of roots) for (const at of root.querySelectorAll('*')) {
        if (at.shadowRoot) roots.push(at.shadowRoot);
        if (at !== input && ['input', 'textarea'].includes(at.localName) && at.value === text) held.push(at);
    }
    if (empty) {
        delete globalThis[key];
        for (const at of held) at.value = '';
        for (const at of held) {
            at.dispatchEvent(new InputEvent('input', {bubbles: true, composed: true, inputType: 'deleteContentBackward'}));
            at.dispatchEvent(new Event('change', {bubbles: true}));
        }
    }
    return held.length > 0;
}";

/// Puts `text` in the input it is run on, in one step no script of the page's can come between, if all that [`LOOK`]
/// said is still so and the input is what is on top there: "" when it is not. It takes it out again when the page goes,
/// as one that is gone back to is shown as it was left.
const PUT: &str = "const {text, was} = JSON.parse(given);
    if (JSON.stringify(look(this)) !== was) return '';
    const box = this.getBoundingClientRect();
    const top = this.getRootNode().elementFromPoint(box.x + box.width * 0.4, box.y + box.height / 2);
    if (top !== this && top?.closest('label')?.control !== this) return '';
    globalThis[Symbol.for('browser-harness')] = {input: this, text};
    addEventListener('pagehide', () => left(true), {once: true});
    this.value = text;
    this.dispatchEvent(new InputEvent('input', {bubbles: true, composed: true, inputType: 'insertFromPaste'}));
    this.dispatchEvent(new Event('change', {bubbles: true}));
    return 'put';";

/// "same" when Enter still sends the input it is run on where it did, on the page it was on.
const SAME: &str = "const [now, was] = [look(this), JSON.parse(given)];
    return ['site', 'url', 'sends'].every(of => `${now[of]}` === `${was[of]}`) ? 'same' : '';";

/// What a document shows: its text, and what is in its inputs, which is in no text of it. A password is shown as dots.
const SHOWN: &str = "function () {
    const said = [this.body?.innerText];
    const roots = [this];
    for (const root of roots) for (const at of root.querySelectorAll('*')) {
        if (at.shadowRoot) roots.push(at.shadowRoot);
        const shown = ['input', 'textarea'].includes(at.localName) && !['password', 'hidden'].includes(at.type);
        if (shown) said.push(at.value || at.placeholder);
    }
    return said.join('\\n');
}";

/// All that the field holds, a password too, which a key would change in the document, or the element, it is run on: none
/// if that has no focus in a field. Given "line", only if Enter would put a new line in it; given "number", only if it is
/// one, which the wheel may count up or down; given "empty", what it holds once it was emptied, if it is an input. Gives
/// the element when that is a frame, or may keep what has the focus in a closed shadow root, but not given "itself".
const EDITED: &str = "function (given) {
    const root = this.nodeType === 11, focus = this.getRootNode().activeElement;
    let on = focus && this.contains(focus) ? focus : root ? this.host : this;
    while (on.shadowRoot?.activeElement) on = on.shadowRoot.activeElement;
    const field = ['input', 'textarea', 'select'].includes(on.localName);
    if (!field && !on.editContext) {
        const itself = given === 'itself' || on.shadowRoot || root && !focus;
        if (on.nodeType === 1 && !itself) return on;
        if (given === 'number' || !on.isContentEditable) return '';
        while (on.parentElement?.isContentEditable) on = on.parentElement;
        return on.innerText;
    }
    if (given === 'number' && on.type !== 'number' || given === 'line' && on.localName === 'input') return '';
    if (given === 'empty' && ['input', 'textarea'].includes(on.localName)) {
        on.value = '';
        on.dispatchEvent(new Event('input', {bubbles: true}));
    }
    return field ? on.value : on.editContext.text;
}";

/// What the element it is run on holds, if it is a number: a click where its arrows are counts it up or down.
const COUNTED: &str = "function () { return this.type === 'number' ? this.value : ''; }";

/// What [`LOOK`] says of an input.
#[derive(Deserialize)]
struct Looked {
    site: String,
    url: String,
    password: bool,
    framed: bool,
    visible: bool,
    sends: Vec<String>,
}

/// A field, and the page it is on, as the browser knows them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct FieldFact {
    /// The site of the page: scheme, host and port.
    site: String,
    /// The page's address, cut if it is long.
    url: String,
    /// The browser holds the page's connection for secure, its certificate for that site included.
    secure: bool,
    /// A password field, which takes one now.
    password: bool,
    /// It is drawn, large enough and clear enough to be seen.
    visible: bool,
    /// What is drawn over the field, if anything is.
    covered: Option<String>,
    /// Every site its form's address and buttons may send it to, of which a script of the page's may still choose another.
    sends: Vec<String>,
    /// Where it is in the picture: x, y, width and height.
    #[serde(rename = "box")]
    at: [i64; 4],
    /// What the picture shows of the page: its width and height, measured as the box is.
    view: [i64; 2],
}

/// A field that `field` was asked of last, for `fill` to hold the page to.
pub(crate) struct Asked {
    target: Ref,
    mark: u64,
    /// The tab, and its document then.
    tab: String,
    loader: String,
    /// What [`LOOK`] said, as it said it.
    look: String,
    fact: FieldFact,
}

/// Where a secret was filled in and has yet to be taken out.
pub(crate) struct Filled {
    tab: String,
    loader: String,
    /// The harness's own world in that document, which knows the field.
    world: i64,
}

impl Session {
    /// What the browser knows of the field `target`, for whoever decides whether a secret may go there, with a picture of
    /// the page as it is now. `fill` takes its `mark`.
    pub(crate) fn field(&mut self, target: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        self.asked = None;
        let tab = self.page()?;
        let target = named(&tab, target)?;
        let mut watch = self.watch();
        // As it will be when it is filled in: a page may show a field that has the focus in another way.
        if !self.focus(&mut watch, &tab, target)? {
            return Err(Fail(
                Reason::Changed,
                format!("the page opened a dialog as {target} was given the focus"),
            ));
        }
        let asked = self.read_field(&mut watch, &tab, target)?;
        self.no_secret_shown(&tab)?;
        let view = self.send(&tab, &GetLayoutMetrics {})?.css_visual_viewport;
        let clip = Clip {
            x: view.page_x,
            y: view.page_y,
            width: view.client_width.max(1.0),
            height: view.client_height.max(1.0),
            scale: 1.0,
        };
        let picture = self.picture(&tab, clip, false)?.0;
        self.no_secret_shown(&tab)?;
        if !self.still(&mut watch, &tab, &asked)? {
            return Err(Fail(
                Reason::Changed,
                format!("the page changed while {target} was looked at: ask again"),
            ));
        }
        trace.push("field", &format!("{target} on {}", asked.fact.site));
        let mut out = Outcome::default();
        self.header(&mut out, &tab, trace)?;
        out.facts.mark = Some(asked.mark);
        out.facts.field = Some(asked.fact.clone());
        out.media.push(picture);
        self.asked = Some(asked);
        Ok(out)
    }

    /// Puts `secret` into the field `mark` stands for, if that is on `site` and nothing the caller was told of it has
    /// changed, and presses Enter. However it ends, the secret is taken out again, or [`Session::filled`] says where it is.
    pub(crate) fn fill(
        &mut self,
        mark: u64,
        site: &str,
        secret: &str,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let changed = || {
            refused(
                "this is not the field, or not the site, last asked about, or the page is not as it was then: nothing \
                 was filled in; ask for the field again",
            )
        };
        if self.filled.is_some() {
            return Err(refused(
                "the last secret is still in a field of another tab, until the dialog there is answered: nothing was \
                 filled in",
            ));
        }
        let asked = self.asked.take();
        let asked = asked.filter(|asked| asked.mark == mark && asked.fact.site == site);
        let asked = asked.ok_or_else(changed)?;
        let target = asked.target;
        let tab = self.page()?;
        if (&tab.target, &tab.loader) != (&asked.tab, &asked.loader) {
            return Err(changed());
        }
        let before = self.page_tabs();
        let mut watch = self.watch_action(&tab);
        let same = self
            .focus(&mut watch, &tab, target)
            .and_then(|focused| Ok(focused && self.still(&mut watch, &tab, &asked)?));
        match same {
            Ok(true) => {}
            Ok(false) => return Err(changed()),
            // An element that has gone cannot be asked.
            Err(Fail(Reason::Error | Reason::Refused, _)) if self.gone().is_none() => {
                return Err(changed());
            }
            Err(fail) => return Err(fail),
        }
        let world = self.answered(self.script(&tab.session, "", self.left()))?;
        let Some(world) = world.context_id else {
            return Err(changed());
        };
        let given = json!({"text": secret, "was": asked.look}).to_string();
        let put = format!("function (given) {{ {LOOK}\n{LEFT}\n{PUT} }}");
        // From here on it may be somewhere, whatever comes of this.
        self.secrets.keep(secret);
        self.filled = Some(Filled {
            tab: asked.tab.clone(),
            loader: asked.loader.clone(),
            world,
        });
        trace.push("fill", &target.to_string());
        let mut out = Outcome::default();
        let mut pressed = false;
        let put = self.on_node(&mut watch, &tab, target, &put, CallArgument::Value(&given));
        let done = match put {
            Ok(Some(put)) if put == "put" => {
                self.enter(&mut watch, &tab, &asked, &mut out, &mut pressed, trace)
            }
            // What it was to be run on had gone.
            Ok(Some(_)) | Err(Fail(Reason::Refused, _)) => {
                self.filled = None;
                return Err(changed());
            }
            Ok(None) => Ok(Settled::Dialog),
            Err(fail) => Err(fail),
        };
        let done = match done {
            // The page went. What is asked of the field next then fails, or finds no such field any more. One that goes
            // while Enter is on its way cannot be told from one that Enter sent.
            Err(Fail(Reason::Error | Reason::Refused, _))
                if self.moved_on(&asked.tab, &asked.loader) =>
            {
                if !pressed {
                    out.stop(
                        Reason::Changed,
                        "it was filled in, but the page went elsewhere before Enter was sent: whether it sent the \
                         secret is not known",
                    );
                }
                Ok(self.settle(&mut watch, &tab, SETTLE))
            }
            done => done,
        };
        self.emptied(&mut out);
        let settled = done.map_err(|Fail(reason, why)| {
            let reason = match reason {
                Reason::Refused => Reason::Error,
                reason => reason,
            };
            let left = if out.detail.is_empty() {
                String::new()
            } else {
                format!("; {}", out.detail)
            };
            Fail(
                reason,
                format!("the secret was filled in, and may have been used, but {why}{left}"),
            )
        })?;
        let opened = self.opened(&before);
        let tab = self.tab(&tab.target).unwrap_or(tab);
        Ok(self.finish(out, &tab, settled, &opened, trace))
    }

    /// Presses Enter in the field of `asked`, which has just been filled in, and waits until the page is done with it.
    /// `pressed` is set once Enter is on its way, however this ends.
    fn enter(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        asked: &Asked,
        out: &mut Outcome,
        pressed: &mut bool,
        trace: &mut Trace,
    ) -> Result<Settled, Fail> {
        match self.takes(watch, tab, asked.target)?.as_deref() {
            None => return Ok(Settled::Dialog),
            Some("") => {}
            Some(_) => {
                out.stop(
                    Reason::Changed,
                    "it was filled in, but the page moved the focus away, so Enter was not pressed",
                );
                return Ok(Settled::Done);
            }
        }
        // What the page did as it was filled in may be to send it elsewhere.
        let same = format!("function (given) {{ {LOOK}\n{SAME} }}");
        let was = CallArgument::Value(&asked.look);
        match self
            .on_node(watch, tab, asked.target, &same, was)?
            .as_deref()
        {
            None => return Ok(Settled::Dialog),
            Some("same") => {}
            Some(_) => {
                out.stop(
                    Reason::Changed,
                    "it was filled in, but the page then changed its address or where its form sends it, so Enter was \
                     not pressed",
                );
                return Ok(Settled::Done);
            }
        }
        trace.push("key", "Enter");
        let enter = keys::key("Enter").ok_or_else(|| "Enter is not a key".to_owned())?;
        *pressed = true;
        if !self.press(watch, tab, &enter, 0, &[])? {
            return Ok(Settled::Dialog);
        }
        let settled = self.settle(watch, tab, SETTLE);
        loop {
            match self.left_in(false)? {
                None => return Ok(Settled::Dialog),
                Some(false) => return Ok(settled),
                Some(true) if self.left().is_zero() => {
                    out.stop(
                        Reason::Changed,
                        "the page kept it in the field, so it was taken out again",
                    );
                    return Ok(settled);
                }
                Some(true) => {
                    self.changes(watch, tab, self.until.min(Instant::now() + LOOK_AGAIN))?;
                }
            }
        }
    }

    /// Takes a secret that was filled in out of the page again, before anything else is done there. While a dialog holds up
    /// the page nothing else can be, so that waits: false then.
    pub(crate) fn empty(&mut self) -> Result<bool, Fail> {
        match self.left_in(true) {
            Ok(None) => Ok(false),
            Ok(Some(_)) => {
                self.filled = None;
                Ok(true)
            }
            Err(Fail(reason, why)) => Err(Fail(
                reason,
                format!(
                    "a secret has yet to be taken out of a page, which comes before anything else there: {why}"
                ),
            )),
        }
    }

    /// [`Session::empty`], after an action: `out` says what is still to be done.
    pub(crate) fn emptied(&mut self, out: &mut Outcome) {
        match self.empty() {
            Ok(true) => {}
            Ok(false) => out.stop(
                Reason::Changed,
                "the secret is still in the field, and is taken out once the dialog is answered",
            ),
            Err(Fail(reason, why)) => out.stop(reason, why),
        }
    }

    /// Runs [`LEFT`] where a secret was filled in: none while a dialog holds up the page, which is asked nothing then.
    fn left_in(&self, empty: bool) -> Result<Option<bool>, Fail> {
        let Some(filled) = &self.filled else {
            return Ok(Some(false));
        };
        let mut watch = self.watch();
        let tab = self.tab(&filled.tab);
        let Some(tab) = tab.filter(|tab| tab.loader == filled.loader) else {
            return Ok(Some(false));
        };
        if tab.dialog.is_some() {
            return Ok(None);
        }
        let expression = format!("({LEFT})({empty})");
        let script = Evaluate {
            expression: &expression,
            return_by_value: true,
            await_promise: false,
            user_gesture: false,
            context_id: Some(filled.world),
            object_group: None,
        };
        // A page that used up the time may still answer.
        let until = Instant::now() + self.reading();
        match self.ask(&mut watch, &tab, &script, until) {
            Ok(Answered::Answer(left)) => Ok(Some(left.result.value == Some(Value::Bool(true)))),
            Ok(Answered::Dialog) => Ok(None),
            Ok(Answered::Late) => Err(self.late()),
            Err(_) if self.moved_on(&filled.tab, &filled.loader) => Ok(Some(false)),
            Err(why) => Err(why.into()),
        }
    }

    /// Whether the document `loader` is no longer in `tab`, or is not in a moment: that is told a little after a request
    /// to it fails.
    fn moved_on(&self, tab: &str, loader: &str) -> bool {
        let gone = || self.gone().is_some();
        let went = self.shared.wait_for(Instant::now() + TOLD, |state| {
            let there = state.tab(tab).is_some_and(|tab| tab.loader == loader);
            (!there || gone()).then_some(())
        });
        went.is_some() && !gone()
    }

    /// Gives `target` the focus, and waits until the page has drawn that: false when a dialog holds it up.
    fn focus(&self, watch: &mut Watch, tab: &Tab, target: Ref) -> Result<bool, Fail> {
        let session = self.session_of(tab, target)?;
        let focus = Focus {
            backend_node_id: target.node,
        };
        Ok(self.input_in(watch, tab, &session, &focus)?.is_some()
            && self.drawn(watch, tab)?.is_some())
    }

    /// Whether all that was told of the field of `asked` is still so.
    fn still(&self, watch: &mut Watch, tab: &Tab, asked: &Asked) -> Result<bool, Fail> {
        let now = self.read_field(watch, tab, asked.target)?;
        Ok((&now.fact, &now.loader, &now.look) == (&asked.fact, &asked.loader, &asked.look))
    }

    /// Reads what [`FieldFact`] holds of `target`, once it is in view, if the page is still the one the ref was read on:
    /// it may by chance name something in the next.
    fn read_field(&self, watch: &mut Watch, tab: &Tab, target: Ref) -> Result<Asked, Fail> {
        let read = self.read_there(watch, tab, target);
        let now = self.tab(&tab.target);
        if now.is_none_or(|now| now.loader != tab.loader) && self.gone().is_none() {
            return Err(Fail(
                Reason::Changed,
                format!("the page changed while {target} was looked at"),
            ));
        }
        read
    }

    /// Reads that of what `target` names in the page `tab` has now.
    fn read_there(&self, watch: &mut Watch, tab: &Tab, target: Ref) -> Result<Asked, Fail> {
        let framed = || {
            refused(format!(
                "{target} is in a frame, where no secret is put: what is over it, and whose it is, cannot all be told"
            ))
        };
        if target.frame != 0 {
            return Err(framed());
        }
        let places = self.place(tab, target)?;
        let area = places.last().map(crate::page::Place::area);
        let area = area.ok_or_else(|| refused(format!("{target} takes no space on the page")))?;
        let call = format!("function () {{ {LOOK}\n return JSON.stringify(look(this)); }}");
        let look = self
            .on_node(watch, tab, target, &call, CallArgument::Value(""))?
            .ok_or_else(|| refused("a dialog holds up the page"))?;
        let looked: Looked =
            serde_json::from_str(&look).map_err(|_| refused(format!("{target} is not a field")))?;
        if looked.framed {
            return Err(framed());
        }
        if looked.site == "null" {
            return Err(refused(
                "the page is of no site, as one in a sandbox or from a file is, so no secret is put there",
            ));
        }
        if look.contains(BLANK) {
            return Err(refused(
                "the page's address holds a secret: open the page anew",
            ));
        }
        let sites = looked.sends.iter().chain([&looked.site]);
        if sites.map(String::len).sum::<usize>() > MAX_SITES {
            return Err(refused(
                "the page's site, or where its form sends to, is too long to be told whole",
            ));
        }
        let view = self.send(tab, &GetLayoutMetrics {})?.css_visual_viewport;
        let covered = self.over(watch, tab, target, &area, &view)?;
        let secure = self.secure(tab)? && looked.url.starts_with("https:");
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a page is far fewer pixels long than an i64 holds"
        )]
        let [x, y, width, height, across, down] = [
            area.x,
            area.y,
            area.width,
            area.height,
            view.client_width,
            view.client_height,
        ]
        .map(|side| side.round() as i64);
        Ok(Asked {
            target,
            // Any at all, so that none is another's, of this browser or of one before it.
            mark: 1 + RandomState::new().hash_one(self.at()) % MAX_MARK,
            tab: tab.target.clone(),
            loader: tab.loader.clone(),
            fact: FieldFact {
                site: looked.site,
                url: field(&looked.url, MAX_FIELD),
                secure,
                password: looked.password,
                visible: looked.visible,
                covered: covered.map(|over| field(&over, MAX_FIELD)),
                sends: looked.sends,
                at: [x, y, width, height],
                view: [across, down],
            },
            look,
        })
    }

    /// What is drawn over the element `target`, which is at `area` of `view`, though it may let the pointer through.
    fn over(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        area: &Area,
        view: &VisualViewport,
    ) -> Result<Option<String>, Fail> {
        for along in ACROSS {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a page is far fewer pixels long than an i64 holds"
            )]
            let at = GetNodeForLocation {
                x: (area.x + area.width * along + view.page_x).floor() as i64,
                y: (area.y + area.height / 2.0 + view.page_y).floor() as i64,
                ignore_pointer_events_none: true,
            };
            let hit = match self.send(tab, &at) {
                Ok(located) => Ref {
                    node: located.backend_node_id,
                    ..target
                },
                Err(Fail(Reason::Error, _)) if self.gone().is_none() => {
                    return Ok(Some("the edge of the view".to_owned()));
                }
                Err(fail) => return Err(fail),
            };
            if hit == target {
                continue;
            }
            let meant = self.object(&tab.session, target, self.left())?;
            let said = match self.on_node(watch, tab, hit, HIT, CallArgument::ObjectId(&meant)) {
                // A script is given nothing of another origin's document.
                Err(Fail(Reason::Error, _)) => Some("another site's frame".to_owned()),
                said => said?,
            };
            if let Some(said) = said.filter(|said| !said.is_empty()) {
                return Ok(Some(said));
            }
        }
        Ok(None)
    }

    /// Whether the browser holds the connection of the page in `tab` for secure, its certificate too. It says so as it is
    /// asked to tell of changes.
    fn secure(&self, tab: &Tab) -> Result<bool, Fail> {
        let mut watch = self.watch();
        self.send(tab, &EnableSecurity {})?;
        let until = self.until.min(Instant::now() + TOLD);
        let mut secure = false;
        while let Some(event) = watch.next_event(tab, until) {
            if event.method == "Security.visibleSecurityStateChanged"
                && event.session.as_deref() == Some(tab.session.as_str())
            {
                let state = VisibleSecurityState::deserialize(&event.params);
                secure = state.is_ok_and(|state| state.is_secure());
                break;
            }
        }
        self.client.post(Some(&tab.session), &DisableSecurity {});
        Ok(secure)
    }

    /// Fails if `key` with `modifiers` would leave a part of a secret the daemon was given in `tab`, which nothing would know
    /// for one: in the field that has the focus, or copied from anywhere.
    pub(crate) fn no_secret_edited(
        &mut self,
        tab: &Tab,
        key: &Key,
        modifiers: u8,
    ) -> Result<(), Fail> {
        if self.secrets.none() {
            return Ok(());
        }
        // Ctrl or Meta, and C, V or X. What is pasted may be there by a button of the page's.
        if modifiers & 6 != 0 && matches!(key.virtual_code, 0x43 | 0x56 | 0x58) {
            return Err(refused(
                "once a secret was filled in, nothing is copied, cut or pasted: a part of it would not be known for one",
            ));
        }
        let given = match key.dom.as_str() {
            "Tab" | "Escape" => return Ok(()),
            "Enter" => "line",
            _ => "",
        };
        let why = match self.held(&mut self.watch(), tab, None, given) {
            Some(held) if !held.contains(BLANK) => return Ok(()),
            Some(_) => "holds a secret, a part of which would not be known for one",
            None => "could not be read, and may hold a secret",
        };
        Err(refused(format!(
            "what has the focus {why}: only Tab, Escape and, in a field of one line, Enter are pressed there, but type \
             with submit still works"
        )))
    }

    /// Fails if a turn of the wheel in `tab` may count a secret the daemon was given up or down, as Chromium does with a
    /// number that has the focus.
    pub(crate) fn no_secret_scrolled(&self, tab: &Tab) -> Result<(), Fail> {
        if self.secrets.none() {
            return Ok(());
        }
        let held = self.held(&mut self.watch(), tab, None, "number");
        if held.is_some_and(|held| held.contains(BLANK)) {
            return Err(refused(
                "the number that has the focus is a secret, which scrolling may change: give something else the focus first",
            ));
        }
        Ok(())
    }

    /// Fails if a click on `hit`, which is under the pointer, may count a secret the daemon was given up or down.
    pub(crate) fn no_secret_clicked(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        hit: Ref,
    ) -> Result<(), Fail> {
        if self.secrets.none() {
            return Ok(());
        }
        let held = self.on_node(watch, tab, hit, COUNTED, CallArgument::Value(""))?;
        if held.is_some_and(|held| self.secrets.clean(&held).contains(BLANK)) {
            return Err(refused(
                "a number there is a secret, which the click may change",
            ));
        }
        Ok(())
    }

    /// Fails if `target`, which has the focus, holds a secret the daemon was given: what is typed there may leave a part. An
    /// input is emptied first, unless the text is to `append`.
    pub(crate) fn no_secret_typed_into(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        append: bool,
    ) -> Result<(), Fail> {
        if self.secrets.none() {
            return Ok(());
        }
        let mut holds = |given| {
            let held = self.held(watch, tab, Some(target), given);
            held.is_none_or(|held| held.contains(BLANK))
        };
        if holds("") && (append || holds("empty")) {
            return Err(refused(format!(
                "{target} holds a secret, or may, a part of which would not be known for one: nothing was typed"
            )));
        }
        Ok(())
    }

    /// What [`EDITED`] gives of what has the focus in `tab`, or in `target`, each secret blanked: followed from there down
    /// through the frames and the closed shadow roots it is in. None if it ends in what could not be read.
    fn held(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Option<Ref>,
        mut given: &str,
    ) -> Option<String> {
        let until = Instant::now() + READ_LATE;
        let left = || until.saturating_duration_since(Instant::now());
        let document = |session: &str, frame: &str| {
            let script = Evaluate {
                expression: "document",
                return_by_value: false,
                await_promise: false,
                user_gesture: false,
                context_id: Some(self.world(session, frame, left()).ok()?),
                object_group: Some(OURS),
            };
            let document = self.client.send_within(Some(session), &script, left());
            document.ok()?.result.object_id
        };
        let release = |session: &str| {
            let release = ReleaseObjectGroup { object_group: OURS };
            self.client.post(Some(session), &release);
        };
        let mut session = tab.session.clone();
        let mut object = if let Some(target) = target {
            session = self.session_of(tab, target).ok()?;
            self.object(&session, target, left()).ok()?
        } else {
            document(&session, &self.shown_by(&session).ok()?)?
        };
        loop {
            let call = CallFunctionOn {
                function_declaration: EDITED,
                object_id: &object,
                arguments: [CallArgument::Value(given)],
                return_by_value: false,
                user_gesture: false,
            };
            let Ok(Answered::Answer(done)) = self.ask_in(watch, tab, &session, &call, until) else {
                return None;
            };
            let Some(inner) = done.result.object_id else {
                release(&session);
                return Some(self.secrets.clean(done.result.value?.as_str()?));
            };
            let described = DescribeObject { object_id: &inner };
            let described = self.client.send_within(Some(&session), &described, left());
            let described = described.ok()?.node;
            // Not the browser's own, as a video has.
            let mut roots = described.shadow_roots.iter();
            let root = roots.find(|root| root.shadow_root_type != "user-agent");
            object = if let Some(frame) = described.frame_id {
                let state = self.shared.state();
                let apart = state.frames.iter().find(|apart| apart.id == frame);
                let apart = apart.map(|apart| apart.session.clone());
                drop(state);
                if let Some(apart) = apart {
                    release(&session);
                    session = apart;
                }
                document(&session, &frame)?
            } else if let Some(root) = root {
                let root = Ref {
                    frame: 0,
                    node: root.backend_node_id,
                };
                self.object(&session, root, left()).ok()?
            } else if given == "number" {
                release(&session);
                return Some(String::new());
            } else {
                given = "itself";
                inner
            };
        }
    }

    /// Fails if the page in `tab` shows a secret the daemon was given, or may: a picture cannot be blanked.
    pub(crate) fn no_secret_shown(&mut self, tab: &Tab) -> Result<(), Fail> {
        if self.secrets.none() {
            return Ok(());
        }
        let mut out = Outcome::default();
        let (said, _) = self.look(&mut out, tab, &mut Trace::new())?;
        // The next reply tells them.
        self.shared
            .change(|state| state.notes.splice(0..0, out.facts.notes).count());
        let mut watch = self.watch();
        let laid = self.laid_out(&mut watch, tab, &said.documents, SHOWN);
        let shows = |text: &String| text.contains(BLANK);
        if shows(&said.page.said) || laid.as_ref().is_some_and(shows) {
            return Err(refused(
                "the page shows a secret, so no picture is made of it",
            ));
        }
        if !said.page.whole || laid.is_none() {
            return Err(refused(
                "not all of the page could be read, and it may show a secret there, so no picture is made of it",
            ));
        }
        Ok(())
    }
}
