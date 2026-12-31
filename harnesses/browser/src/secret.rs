//! A secret put into a password field for a caller whose mind must never see it. The caller asks for `field` first: what
//! the browser itself knows of the page and the field, and a picture, for whoever decides. Then `fill` puts the secret
//! in, only if all of that is still so, and presses Enter; and it is out of the field again before anything else is
//! done. What the browser then still says of it is blanked as it comes in, before any of it is cut or shown, and no
//! picture is made of a page that shows it.

use std::hash::{BuildHasher, RandomState};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use harness_kit::{Reason, Trace};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cdp::lock;
use crate::keys;
use crate::methods::{
    Area, CallArgument, Clip, DisableSecurity, EnableSecurity, Evaluate, Focus, GetLayoutMetrics,
    GetNodeForLocation, VisibleSecurityState, VisualViewport,
};
use crate::outcome::{Fail, Outcome, refused};
use crate::page::named;
use crate::session::{HIT, LOOK_AGAIN, Session};
use crate::settle::{Asked as Answered, SETTLE, Settled, Watch};
use crate::snapshot::{Ref, clean};
use crate::watch::Tab;
use crate::{MAX_FIELD, field};

/// What stands where a secret was.
pub(crate) const BLANK: &str = "[secret]";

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

/// How something may be written in a text: as it is, percent-encoded, or in JSON.
#[derive(Clone, Copy, PartialEq)]
enum Written {
    Plain,
    Percent,
    Json,
}

/// What a secret looks like in one of its forms.
#[derive(PartialEq)]
struct Form {
    /// Its bytes: in base64, one that also tells of what stands beside the secret is any letter.
    bytes: Vec<Option<u8>>,
    base64: bool,
    /// One more letter tells of its end, unless it was the last.
    more: bool,
}

/// The secrets the daemon was given. They outlive the browser, as its profile may.
#[derive(Default)]
pub(crate) struct Secrets(Mutex<Vec<Form>>);

impl Secrets {
    /// Blanks `secret` in all the browser says from now on.
    fn keep(&self, secret: &str) {
        let plain = [secret.to_owned(), clean(secret)].map(|secret| Form {
            bytes: secret.bytes().map(Some).collect(),
            base64: false,
            more: false,
        });
        let base64 = [0, 1, 2].map(|before| Form::base64(secret.as_bytes(), before));
        let mut forms = lock(&self.0);
        for form in plain.into_iter().chain(base64) {
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
    }

    fn none(&self) -> bool {
        lock(&self.0).is_empty()
    }

    /// `text` on one line, as [`clean`] makes it, with each secret blanked: it may be whole only then.
    pub(crate) fn clean(&self, text: &str) -> String {
        self.blank(clean(text))
    }

    /// `text` with each secret blanked.
    pub(crate) fn blank(&self, text: String) -> String {
        let forms = lock(&self.0);
        if forms.is_empty() {
            return text;
        }
        let bytes = text.as_bytes();
        let ways = [Written::Plain, Written::Percent, Written::Json];
        let mut out = String::new();
        let (mut from, mut at) = (0, 0);
        while at < bytes.len() {
            let ends = forms
                .iter()
                .flat_map(|form| ways.map(|written| form.end(bytes, at, written)));
            match ends.flatten().max() {
                Some(end) => {
                    out.push_str(&text[from..at]);
                    out.push_str(BLANK);
                    (from, at) = (end, end);
                }
                None => at += 1,
            }
        }
        if from == 0 {
            return text;
        }
        out + &text[from..]
    }

    /// Blanks them in every text of `value`.
    pub(crate) fn blank_in(&self, value: &mut Value) {
        if self.none() {
            return;
        }
        match value {
            Value::String(text) => *text = self.blank(std::mem::take(text)),
            Value::Array(values) => values.iter_mut().for_each(|value| self.blank_in(value)),
            Value::Object(fields) => fields.values_mut().for_each(|value| self.blank_in(value)),
            _ => {}
        }
    }
}

impl Form {
    /// `secret` in base64, where `before` bytes stand between it and the last three that were written together.
    fn base64(secret: &[u8], before: usize) -> Form {
        let letters: Vec<u8> = (b'A'..=b'Z')
            .chain(b'a'..=b'z')
            .chain(b'0'..=b'9')
            .chain(*b"+/")
            .collect();
        let bytes = [&[0; 2][..before], secret].concat();
        // Six bits a letter, of which the first and the last may be in part of what is beside it.
        let whole = |at: usize| at * 6 >= before * 8 && (at + 1) * 6 <= bytes.len() * 8;
        let letter = |at: usize| {
            let bits = (0..6).map(|bit| at * 6 + bit).fold(0, |bits, bit| {
                let one = bytes[bit / 8] >> (7 - bit % 8) & 1;
                bits << 1 | usize::from(one)
            });
            letters[bits]
        };
        let first = before * 8 / 6;
        Form {
            bytes: (first..bytes.len() * 8 / 6)
                .map(|at| whole(at).then(|| letter(at)))
                .collect(),
            base64: true,
            more: bytes.len() % 3 != 0,
        }
    }

    /// Where this ends in `text`, if it is there from `at` on, `written` so.
    fn end(&self, text: &[u8], mut at: usize, written: Written) -> Option<usize> {
        let any = |byte: u8| byte.is_ascii_alphanumeric() || b"+/".contains(&byte);
        let read = |at: usize, space: bool| {
            let rest = text.get(at..)?;
            let (byte, long) = match (written, rest) {
                (Written::Percent, [b'%', high, low, ..]) => {
                    let digit = |digit: u8| char::from(digit).to_digit(16);
                    let byte = digit(*high)? * 16 + digit(*low)?;
                    (u8::try_from(byte).ok()?, 3)
                }
                (Written::Percent, [b'+', ..]) if space => (b' ', 1),
                (Written::Json, [b'\\', byte, ..]) => (*byte, 2),
                (_, [byte, ..]) => (*byte, 1),
                (_, []) => return None,
            };
            let byte = match byte {
                b'-' if self.base64 => b'+',
                b'_' if self.base64 => b'/',
                byte => byte,
            };
            Some((byte, at + long))
        };
        for byte in &self.bytes {
            let (is, next) = read(at, *byte == Some(b' '))?;
            if !byte.map_or_else(|| any(is), |byte| byte == is) {
                return None;
            }
            at = next;
        }
        let more = read(at, false).filter(|(byte, _)| self.more && any(*byte));
        Some(more.map_or(at, |(_, next)| next))
    }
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

    /// Fails if the page in `tab` says a secret the daemon was given: a picture cannot be blanked.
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
        let laid = self.laid_out(&mut watch, tab, &said.documents);
        if said.page.whole
            && !said.page.said.contains(BLANK)
            && laid.is_some_and(|laid| !laid.contains(BLANK))
        {
            return Ok(());
        }
        Err(refused(
            "the page shows a secret, so no picture is made of it",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_blanked_however_a_page_writes_it() {
        let secrets = Secrets::default();
        secrets.keep("p\"a s?s>~");
        for written in [
            "p\"a s?s>~",
            r#"p\"a s?s>~"#,
            "p%22a%20s%3Fs%3E~",
            "p%22a+s%3Fs%3E%7E",
            // In part, and in small letters.
            "p\"a%20s?s%3e~",
            "cCJhIHM/cz5+",
            "cCJhIHM_cz5-",
            "cCJhIHM%2Fcz5%2B",
        ] {
            let said = secrets.blank(format!("user=mé&pass={written}&go=1"));
            assert_eq!(said, format!("user=mé&pass={BLANK}&go=1"), "{written}");
        }
        // `u:` and `me:` before it, and `;` after: a letter that is in part of another byte goes too.
        for (written, blanked) in [
            ("dTpwImEgcz9zPn4=", "dT[secret]="),
            ("bWU6cCJhIHM/cz5+Ow==", "bWU6[secret]Ow=="),
            ("bTpwImEgcz9zPn47", "bT[secret]7"),
            ("dXM6cCJhIHM/cz5+", "dXM6[secret]"),
            ("dXNlOnAiYSBzP3M+fjs=", "dXNlO[secret]s="),
        ] {
            assert_eq!(secrets.blank(written.to_owned()), blanked);
        }
        assert_eq!(secrets.blank("p\"a s?s>".to_owned()), "p\"a s?s>");
    }
}
