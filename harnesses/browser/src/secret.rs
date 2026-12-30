//! A secret put into a password field for a caller whose mind must never see it. The caller asks for `field` first: what
//! the browser itself knows of the page and the field, and a picture, for whoever decides. Then `fill` puts the secret
//! in, only if all of that is still so, and presses Enter; and it is out of the field again before `fill` is answered.
//! What a page then still says of it is blanked in every reply, and no picture is made of a page that shows it.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use harness_kit::{Reason, Reply, Trace};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::keys;
use crate::methods::{
    CallArgument, Clip, DisableSecurity, EnableSecurity, Focus, GetLayoutMetrics,
    GetNodeForLocation, VisibleSecurityState,
};
use crate::outcome::{Fail, Outcome, refused};
use crate::page::named;
use crate::session::{HIT, LOOK_AGAIN, Session};
use crate::settle::{SETTLE, Settled, Watch};
use crate::snapshot::{Ref, Snapshot, clean};
use crate::watch::Tab;
use crate::{MAX_FIELD, field};

/// What stands where a secret was.
pub(crate) const BLANK: &str = "[secret]";

/// How long a page may take to be done with a secret before it is taken out of the field again.
const TAKEN: Duration = Duration::from_secs(10);

/// How long the browser may take to say how a page is connected.
const CONNECTED: Duration = Duration::from_secs(2);

/// What of the field may be covered, across its width: past the last there is often a button that shows what it holds.
const ACROSS: [f64; 3] = [0.15, 0.4, 0.65];

/// What the page itself cannot lie about, as this runs in the harness's own world: a page may only give its form fields
/// the names of a form's properties, so those are read past them.
const LOOK: &str = "function look(input) {
    const form = input.form;
    const own = (of, name) => Object.getOwnPropertyDescriptor(of.prototype, name).get;
    const to = !form ? [] : [own(HTMLFormElement, 'action').call(form),
        ...[...input.getRootNode().querySelectorAll('[formaction]')].filter(e => e.form === form).map(e => e.formAction)];
    const sends = to.map(to => new URL(to, location.href)).filter(to => to.protocol !== 'javascript:')
        .map(to => to.origin === 'null' ? to.protocol : to.origin);
    let clear = 1;
    for (let up = input; up; up = up.assignedSlot || up.parentElement || up.getRootNode().host) clear *= getComputedStyle(up).opacity;
    const box = input.getBoundingClientRect();
    return {
        password: input.localName === 'input' && input.type === 'password' && !input.matches(':disabled') && !input.readOnly,
        // A frame of the same site may be read from the page itself.
        framed: window !== window.top || input.ownerDocument !== document,
        visible: input.isConnected && input.checkVisibility({visibilityProperty: true}) && clear > 0.5
            && box.width >= 24 && box.height >= 10,
        sends: [...new Set(sends)].sort(),
    };
}";

/// Where the page in a tab is.
const WHERE: &str = "[location.origin, location.href]";

/// Puts `text` in the input it is run on, in one step no script of the page's can come between, if the input and the page
/// are still as `was` says and the input is what is on top there: "" when they are not. It takes it out again when the
/// page goes, as one that is gone back to is shown as it was left.
const PUT: &str = "function (given) {
    const {text, was} = JSON.parse(given);
    const now = look(this);
    if (location.href !== was.href || Object.keys(now).some(key => JSON.stringify(now[key]) !== JSON.stringify(was[key]))) return '';
    const box = this.getBoundingClientRect();
    const top = this.getRootNode().elementFromPoint(box.x + box.width * 0.4, box.y + box.height / 2);
    if (top !== this && top?.closest('label')?.control !== this) return '';
    const {set} = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    window.addEventListener('pagehide', () => set.call(this, ''), {once: true});
    set.call(this, text);
    this.dispatchEvent(new InputEvent('input', {bubbles: true, composed: true, inputType: 'insertFromPaste'}));
    this.dispatchEvent(new Event('change', {bubbles: true}));
    return 'put';
}";

/// Whether the input it is run on still holds something.
const HOLDS: &str = "function () { return this.isConnected && this.value ? 'held' : ''; }";

/// Empties the input it is run on, as a person would.
const EMPTY: &str = "function () {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(this, '');
    this.dispatchEvent(new InputEvent('input', {bubbles: true, composed: true, inputType: 'deleteContentBackward'}));
    this.dispatchEvent(new Event('change', {bubbles: true}));
    return '';
}";

/// What [`LOOK`] says of an input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Looked {
    /// A password field, which takes one now.
    password: bool,
    /// It is in a frame, not in the page itself.
    framed: bool,
    /// It is drawn, large enough and clear enough to be seen.
    visible: bool,
    /// Every site its form's address and buttons may send it to, of which a script of the page's may still choose another.
    sends: Vec<String>,
}

/// A field, and the page it is on, as the browser knows them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FieldFact {
    /// The site of the page itself, whatever frame the field is in: scheme, host and port.
    site: String,
    /// The page's whole address.
    url: String,
    /// The browser holds the page's connection for secure, its certificate for that site included.
    secure: bool,
    #[serde(flatten)]
    looked: Looked,
    /// What is drawn over the field, if anything is.
    covered: Option<String>,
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
    href: String,
    fact: FieldFact,
}

/// The secrets this browser was given, and how each may be written.
#[derive(Default)]
pub(crate) struct Secrets(Vec<String>);

impl Secrets {
    fn keep(&mut self, secret: &str) {
        let percent = |plus: bool| {
            secret.bytes().fold(String::new(), |mut all, byte| {
                match byte {
                    b' ' if plus => all.push('+'),
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                        all.push(char::from(byte));
                    }
                    b'!' | b'~' | b'*' | b'\'' | b'(' | b')' if !plus => all.push(char::from(byte)),
                    b'*' => all.push('*'),
                    byte => {
                        let _ = write!(all, "%{byte:02X}");
                    }
                }
                all
            })
        };
        let quoted = Value::from(secret).to_string();
        let ways = [
            secret.to_owned(),
            clean(secret),
            quoted.trim_matches('"').to_owned(),
            percent(false),
            percent(true),
            base64(secret.as_bytes(), *b"+/"),
            base64(secret.as_bytes(), *b"-_"),
        ];
        for way in ways {
            if !way.is_empty() && !self.0.contains(&way) {
                self.0.push(way);
            }
        }
        // The longest first, as one may hold another.
        self.0.sort_by_key(|way| std::cmp::Reverse(way.len()));
    }

    /// Whether `text` has none of them.
    fn none_in(&self, text: &str) -> bool {
        !self.0.iter().any(|secret| text.contains(secret))
    }

    /// Blanks them in `text`.
    pub(crate) fn blank(&self, text: &mut String) {
        for secret in &self.0 {
            if text.contains(secret) {
                *text = text.replace(secret, BLANK);
            }
        }
    }

    pub(crate) fn blank_page(&self, page: &mut Snapshot) {
        if self.0.is_empty() {
            return;
        }
        self.blank(&mut page.said);
        page.lines
            .iter_mut()
            .for_each(|line| self.blank(&mut line.text));
    }

    /// Blanks them in all a reply says.
    pub(crate) fn blank_reply(&self, reply: &mut Reply) {
        if self.0.is_empty() {
            return;
        }
        self.blank(&mut reply.view);
        self.blank(&mut reply.stopped.detail);
        reply
            .facts
            .values_mut()
            .for_each(|fact| self.blank_in(fact));
        for event in &mut reply.trace {
            self.blank(&mut event.text);
        }
    }

    fn blank_in(&self, value: &mut Value) {
        match value {
            Value::String(text) => self.blank(text),
            Value::Array(values) => values.iter_mut().for_each(|value| self.blank_in(value)),
            Value::Object(fields) => fields.values_mut().for_each(|value| self.blank_in(value)),
            _ => {}
        }
    }
}

/// `bytes` in base64, without the `=` at its end: `last` are its last two letters.
fn base64(bytes: &[u8], last: [u8; 2]) -> String {
    let letters: Vec<u8> = (b'A'..=b'Z')
        .chain(b'a'..=b'z')
        .chain(b'0'..=b'9')
        .chain(last)
        .collect();
    let mut all = String::new();
    for three in bytes.chunks(3) {
        let bits = (0..3).fold(0, |bits, i| {
            bits << 8 | usize::from(three.get(i).copied().unwrap_or_default())
        });
        for i in 0..=three.len() {
            all.push(char::from(letters[bits >> (18 - 6 * i) & 63]));
        }
    }
    all
}

impl Session {
    /// What the browser knows of the field `target`, for whoever decides whether a secret may go there, with a picture of
    /// the page as it is now. `fill` takes its `mark`.
    pub(crate) fn field(&mut self, target: &str, trace: &mut Trace) -> Result<Outcome, Fail> {
        self.asked = None;
        let tab = self.page()?;
        let target = named(&tab, target)?;
        let mut watch = self.watch();
        let asked = self.read_field(&mut watch, &tab, target)?;
        let view = self.send(&tab, &GetLayoutMetrics {})?.css_visual_viewport;
        let clip = Clip {
            x: view.page_x,
            y: view.page_y,
            width: view.client_width.max(1.0),
            height: view.client_height.max(1.0),
            scale: 1.0,
        };
        let picture = self.picture(&tab, clip, false)?.0;
        let again = self.read_field(&mut watch, &tab, target)?;
        if (&again.fact, &again.loader) != (&asked.fact, &asked.loader) {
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

    /// Puts `secret` into the field `mark` stands for, if nothing the caller was told of it has changed, and presses Enter.
    pub(crate) fn fill(
        &mut self,
        mark: u64,
        secret: &str,
        trace: &mut Trace,
    ) -> Result<Outcome, Fail> {
        let changed = || {
            Fail(
                Reason::Refused,
                "the page or the field is not as it was looked at: nothing was filled in; ask for the field again"
                    .to_owned(),
            )
        };
        let asked = self.asked.take().filter(|asked| asked.mark == mark);
        let asked = asked.ok_or_else(changed)?;
        let target = asked.target;
        let tab = self.page()?;
        if (&tab.target, &tab.loader) != (&asked.tab, &asked.loader) {
            return Err(changed());
        }
        let before = self.page_tabs();
        let mut watch = self.watch_action(&tab);
        let same = self.still(&mut watch, &tab, &asked).or_else(|fail| {
            // An element that has gone cannot be asked.
            let gone = matches!(fail, Fail(Reason::Error | Reason::Refused, _));
            if gone && self.gone().is_none() {
                Ok(false)
            } else {
                Err(fail)
            }
        })?;
        if !same {
            return Err(changed());
        }
        // From here on it may be somewhere, whatever comes of this.
        self.secrets.keep(secret);
        let looked = &asked.fact.looked;
        let was = json!({
            "password": looked.password, "framed": looked.framed, "visible": looked.visible,
            "sends": looked.sends, "href": asked.href,
        });
        let given = json!({"text": secret, "was": was}).to_string();
        let put = PUT.replacen('{', &format!("{{ {LOOK}\n"), 1);
        let put = self.on_node(&mut watch, &tab, target, &put, CallArgument::Value(&given));
        match put {
            Ok(Some(put)) if put != "put" => return Err(changed()),
            Err(_) if self.moved(&asked) => return Err(changed()),
            put => put?,
        };
        trace.push("fill", &target.to_string());
        let mut out = Outcome::default();
        let mut settled = Settled::Done;
        match self.takes(&mut watch, &tab, target)?.as_deref() {
            None => settled = Settled::Dialog,
            Some("") => {
                trace.push("key", "Enter");
                let enter = keys::key("Enter").ok_or_else(|| "Enter is not a key".to_owned())?;
                if !self.press(&mut watch, &tab, &enter, 0, &[])? {
                    settled = Settled::Dialog;
                }
            }
            Some(_) => out.stop(
                Reason::Changed,
                "it was filled in, but the page moved the focus away, so Enter was not pressed",
            ),
        }
        if settled == Settled::Done {
            settled = self.settle(&mut watch, &tab, SETTLE);
        }
        let until = Instant::now() + TAKEN;
        self.until = self.until.max(until);
        loop {
            match self.holds(&mut watch, &tab, &asked)? {
                None => {
                    settled = Settled::Dialog;
                    out.stop(Reason::Changed, "it is still in the field");
                }
                Some(false) => {}
                Some(true) if Instant::now() < until && out.reason.is_none() => {
                    let next = until.min(Instant::now() + LOOK_AGAIN);
                    self.changes(&mut watch, &tab, next)?;
                    continue;
                }
                Some(true) => {
                    let empty = CallArgument::Value("");
                    if self
                        .on_node(&mut watch, &tab, target, EMPTY, empty)?
                        .is_none()
                    {
                        settled = Settled::Dialog;
                    }
                    out.stop(
                        Reason::Changed,
                        "the page kept it in the field, so it was taken out again",
                    );
                }
            }
            break;
        }
        let opened = self.opened(&before);
        let tab = self.tab(&tab.target).unwrap_or(tab);
        Ok(self.finish(out, &tab, settled, &opened, trace))
    }

    /// Gives the field of `asked` the focus, and says whether all that was told of it is still so.
    fn still(&mut self, watch: &mut Watch, tab: &Tab, asked: &Asked) -> Result<bool, Fail> {
        let session = self.session_of(tab, asked.target)?;
        let focus = Focus {
            backend_node_id: asked.target.node,
        };
        if self.input_in(watch, tab, &session, &focus)?.is_none() {
            return Ok(false);
        }
        let now = self.read_field(watch, tab, asked.target)?;
        Ok((&now.fact, &now.loader, &now.href) == (&asked.fact, &asked.loader, &asked.href))
    }

    /// Whether the document `asked` was of is no longer in its tab.
    fn moved(&self, asked: &Asked) -> bool {
        self.tab(&asked.tab)
            .is_none_or(|tab| tab.loader != asked.loader)
    }

    /// Whether the field of `asked` still holds something: none when a dialog holds up the page.
    fn holds(&self, watch: &mut Watch, tab: &Tab, asked: &Asked) -> Result<Option<bool>, Fail> {
        if self.moved(asked) {
            return Ok(Some(false));
        }
        match self.on_node(watch, tab, asked.target, HOLDS, CallArgument::Value("")) {
            Ok(held) => Ok(held.map(|held| held == "held")),
            Err(fail) => {
                // The page may be on its way to another, which is told a little later.
                let until = Instant::now() + CONNECTED;
                let gone = self.shared.wait_for(until, |state| {
                    let tab = state.tab(&asked.tab);
                    tab.is_none_or(|tab| tab.loader != asked.loader)
                        .then_some(())
                });
                gone.map(|()| Some(false)).ok_or(fail)
            }
        }
    }

    /// Reads what [`FieldFact`] holds of `target`, once it is in view.
    fn read_field(&mut self, watch: &mut Watch, tab: &Tab, target: Ref) -> Result<Asked, Fail> {
        let places = self.place(tab, target)?;
        let area = places.last().map(crate::page::Place::area);
        let area = area.ok_or_else(|| refused(format!("{target} takes no space on the page")))?;
        let call = format!("function () {{ {LOOK}\n return JSON.stringify(look(this)); }}");
        let looked = self
            .on_node(watch, tab, target, &call, CallArgument::Value(""))?
            .ok_or_else(|| refused("a dialog holds up the page"))?;
        let looked: Looked = serde_json::from_str(&looked)
            .map_err(|_| refused(format!("{target} is not a field")))?;
        let place = self.answered(self.script(&tab.session, WHERE, self.left()))?;
        let place = self.send(tab, &place)?.result.value.unwrap_or_default();
        let (site, href): (String, String) = serde_json::from_value(place)
            .map_err(|_| "the page did not say where it is".to_owned())?;
        let covered = if looked.framed {
            None
        } else {
            self.over(watch, tab, target, area.x, area.y, area.width, area.height)?
        };
        let secure = self.secure(tab)? && href.starts_with("https:");
        let view = self.send(tab, &GetLayoutMetrics {})?.css_visual_viewport;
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
        self.marks += 1;
        Ok(Asked {
            target,
            mark: self.marks,
            tab: tab.target.clone(),
            loader: self
                .tab(&tab.target)
                .map(|tab| tab.loader)
                .unwrap_or_default(),
            fact: FieldFact {
                site: field(&site, MAX_FIELD),
                url: field(&href, MAX_FIELD),
                secure,
                looked,
                covered: covered.map(|over| field(&over, MAX_FIELD)),
                at: [x, y, width, height],
                view: [across, down],
            },
            href,
        })
    }

    /// What is drawn over the element `target` in the box given, though it may let the pointer through.
    #[expect(clippy::too_many_arguments, reason = "a box has four sides")]
    fn over(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        target: Ref,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<Option<String>, Fail> {
        let view = self.send(tab, &GetLayoutMetrics {})?.css_visual_viewport;
        for along in ACROSS {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a page is far fewer pixels long than an i64 holds"
            )]
            let at = GetNodeForLocation {
                x: (x + width * along + view.page_x).floor() as i64,
                y: (y + height / 2.0 + view.page_y).floor() as i64,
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
        let until = self.until.min(Instant::now() + CONNECTED);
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

    /// Fails if the page in `tab` says a secret this browser was given: a picture cannot be blanked.
    pub(crate) fn no_secret_shown(&mut self, tab: &Tab) -> Result<(), Fail> {
        if self.secrets.0.is_empty() {
            return Ok(());
        }
        let refuse = || {
            Err(refused(
                "the page shows a secret, so no picture is made of it",
            ))
        };
        let mut out = Outcome::default();
        let (said, _) = self.look(&mut out, tab, &mut Trace::new())?;
        // The next reply tells them.
        self.shared
            .change(|state| state.notes.splice(0..0, out.facts.notes).count());
        if said.page.said.contains(BLANK) || !said.page.whole {
            return refuse();
        }
        let mut watch = self.watch();
        match self.laid_out(&mut watch, tab, &said.documents) {
            Some(laid) if self.secrets.none_in(&laid) && !laid.contains(BLANK) => Ok(()),
            _ => refuse(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_blanked_however_a_page_writes_it() {
        let mut secrets = Secrets::default();
        secrets.keep("p\"a s?s>~");
        for written in [
            "p\"a s?s>~",
            r#"p\"a s?s>~"#,
            "p%22a%20s%3Fs%3E~",
            "p%22a+s%3Fs%3E%7E",
            "cCJhIHM/cz5+",
            "cCJhIHM_cz5-",
        ] {
            let mut said = format!("user=me&pass={written}&go=1");
            secrets.blank(&mut said);
            assert_eq!(said, format!("user=me&pass={BLANK}&go=1"), "{written}");
        }
        let mut reply = Reply::new(Reason::Done, "p\"a s?s>~")
            .view("p\"a s?s>~")
            .facts(&json!({"tabs": [{"title": "p\"a s?s>~"}]}));
        secrets.blank_reply(&mut reply);
        let said = serde_json::to_string(&reply).unwrap();
        assert_eq!(said.matches(BLANK).count(), 3, "{said}");
    }
}
