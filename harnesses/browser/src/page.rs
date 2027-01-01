//! Reading the page in a tab: the view a caller reads, its facts, and where its elements are.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_kit::{Known, Reason, Trace};
use serde_json::Value;

use crate::lines::{self, Changes, Line, SAVED};
use crate::methods::{
    Area, CallArgument, CallFunctionOn, CaptureSnapshot, Captured, Clip, DescribeNode, GetBoxModel,
    GetContentQuads, GetFullAxTree, GetLayoutMetrics, GetTargetInfo, ReleaseObjectGroup,
    ScrollIntoViewIfNeeded,
};
use crate::outcome::{Dialog, Fail, Outcome, note_lines, refused};
use crate::session::{DRAWN, OURS, REACH, READ_LATE, Session};
use crate::settle::{Asked, Settled, Watch};
use crate::snapshot::{self, Document, Ref, Snapshot, quoted};
use crate::watch::Tab;
use crate::{MAX_FIELD, field};

/// How long one frame may take to be read, when a page must not wait for a frame that hangs.
const FRAME_LATE: Duration = Duration::from_secs(1);

/// The text of a document as it is laid out.
pub(crate) const TEXT: &str = "function () { return this.body?.innerText || ''; }";

/// What of a page a reply shows.
#[derive(Clone, Copy)]
pub(crate) enum Show {
    /// Its lines from this one on.
    From(usize),
    /// What changed since the last reply, or all of it from the top where that says more.
    Changes,
}

/// A page as a reply showed it: what the next is told against.
#[derive(Clone, PartialEq)]
pub(crate) struct Seen {
    pub(crate) target: String,
    /// The document, and its address without what comes after its path: a page at another is another page.
    loader: String,
    path: String,
    title: String,
    pub(crate) lines: Arc<[Line]>,
}

/// What a page says, to look in.
pub(crate) struct Said {
    pub(crate) page: Snapshot,
    /// Its documents: its own, and those of the frames it shows.
    pub(crate) documents: Vec<Ref>,
}

/// Where an element is in the view of a session, which is a tab's, or that of a frame in a process of its own.
pub(crate) struct Place {
    pub(crate) target: Ref,
    pub(crate) session: String,
    /// The corners of each box, x and y in turn, clockwise.
    quads: Vec<[f64; 8]>,
}

impl Place {
    /// The middle of the first box.
    pub(crate) fn middle(&self) -> (f64, f64) {
        self.quads.first().map_or((0.0, 0.0), |quad| {
            (
                (quad[0] + quad[2] + quad[4] + quad[6]) / 4.0,
                (quad[1] + quad[3] + quad[5] + quad[7]) / 4.0,
            )
        })
    }

    /// What holds every box.
    pub(crate) fn area(&self) -> Area {
        let corners = || self.quads.iter().flatten().copied();
        let ends = |skip| {
            let along = corners().skip(skip).step_by(2);
            along.fold((f64::MAX, f64::MIN), |(l, h), at| (l.min(at), h.max(at)))
        };
        let ((left, right), (top, bottom)) = (ends(0), ends(1));
        Area {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

impl Session {
    // Reading the page.

    /// The page after an action, and why the action stopped: a dialog, a new tab or the page
    /// still loading. If the page cannot be read, the action still was done, and the reply says so, so it is not
    /// done again.
    pub(crate) fn finish(
        &mut self,
        mut out: Outcome,
        tab: &Tab,
        settled: Settled,
        opened: &[String],
        trace: &mut Trace,
    ) -> Outcome {
        let Some(tab) = self.tab(&tab.target) else {
            "the action was done\n".clone_into(&mut out.view);
            out.facts.opened = opened.to_vec();
            out.stop(
                Reason::Changed,
                format!("{} closed: tabs lists the others", tab.short),
            );
            return out;
        };
        if let Err(Fail(_, why)) = self.view(&mut out, &tab, Show::Changes, trace) {
            let why = field(&why, 300);
            out.view = format!(
                "the action was done, but the page could not be read after it ({why}); the tab may have closed or \
                 be busy: take a snapshot, or list the tabs\n"
            );
            if let Some((url, title, at)) = &self.last {
                out.facts.url = Known::Remembered {
                    value: url.clone(),
                    at: *at,
                };
                out.facts.title = Known::Remembered {
                    value: title.clone(),
                    at: *at,
                };
            }
            out.facts.view_failed = Some(why);
        }
        for short in opened {
            trace.push("opened", short);
        }
        out.facts.opened = opened.to_vec();
        if let Some(dialog) = &out.facts.dialog {
            let detail = format!(
                "the page opened a {} dialog: {}; answer it with dialog",
                dialog.kind,
                quoted(&dialog.message, MAX_FIELD)
            );
            out.stop(Reason::Changed, detail);
        } else if settled == Settled::Dialog {
            out.stop(
                Reason::Changed,
                "the page opened a dialog; answer it with dialog",
            );
        }
        if !opened.is_empty() {
            out.stop(Reason::Changed, format!("opened {}", opened.join(", ")));
        }
        let asks = self.shared.change(|state| {
            let asks = state.tab_mut(&tab.target)?.asks.as_mut()?;
            Some(!std::mem::replace(&mut asks.told, true))
        });
        if asks == Some(true) {
            out.stop(
                Reason::Changed,
                if self.guarded {
                    "the page asks for a file, and with the policy secrets none is given"
                } else {
                    "the page asks for a file: upload gives it one"
                },
            );
        }
        if settled == Settled::Loading {
            out.facts.loading = true;
            out.stop(
                Reason::Bound,
                "the page is still loading: this is what it shows so far",
            );
        }
        if settled == Settled::Fetching {
            out.stop(
                Reason::Done,
                "the page is still fetching something: wait shows what it brings",
            );
        }
        out
    }

    /// The header of a page: its tab, title and URL, and what happened since the last view.
    pub(crate) fn header(
        &mut self,
        out: &mut Outcome,
        tab: &Tab,
        trace: &mut Trace,
    ) -> Result<(), String> {
        let info = self
            .client
            .send_within(
                None,
                &GetTargetInfo {
                    target_id: &tab.target,
                },
                self.reading(),
            )?
            .target_info;
        let at = self.at();
        let title = field(&info.title, MAX_FIELD);
        let url = field(&info.url, MAX_FIELD);
        let _ = write!(
            out.view,
            "tab {}: {}\nurl: {url}\n",
            tab.short,
            quoted(&title, MAX_FIELD)
        );
        self.last = Some((url.clone(), title.clone(), at));
        out.facts.tab = Some(tab.short.clone());
        out.facts.url = Known::Seen { value: url, at };
        out.facts.title = Known::Seen { value: title, at };
        let notes = self.shared.change(|state| {
            for name in state.downloads.begun() {
                state.note(format!("a download has begun: {name}"));
            }
            std::mem::take(&mut state.notes)
        });
        note_lines(out, &notes, trace);
        if let Some((kind, message)) = &tab.dialog {
            let _ = writeln!(
                out.view,
                "dialog: a {kind} dialog holds up the page: {}{}",
                quoted(message, MAX_FIELD),
                if tab.prompt.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", its answer filled in as {}",
                        quoted(&field(&tab.prompt, MAX_FIELD), MAX_FIELD)
                    )
                }
            );
            trace.push("dialog", &format!("{kind} \"{message}\""));
            out.facts.dialog = Some(Dialog {
                kind: kind.clone(),
                message: message.clone(),
            });
        }
        Ok(())
    }

    /// How long reading a page may take: what the command has left, and a moment after an action used it up.
    pub(crate) fn reading(&self) -> Duration {
        self.left().max(READ_LATE)
    }

    /// Fills `out` with what `show` says of the page in `tab`, and gives all the page says. A page a dialog holds up is not
    /// read: reading it would wait for the dialog.
    pub(crate) fn view(
        &mut self,
        out: &mut Outcome,
        tab: &Tab,
        show: Show,
        trace: &mut Trace,
    ) -> Result<Said, Fail> {
        let (said, seen) = self.look(out, tab, trace)?;
        let Some(seen) = seen else {
            return Ok(said);
        };
        let page = &said.page.lines;
        let same = |last: &&Seen| {
            (&last.target, &last.loader, &last.path) == (&seen.target, &seen.loader, &seen.path)
        };
        let last = self.shown.as_ref().filter(same);
        let mut from = match show {
            Show::From(from) => from,
            Show::Changes => 0,
        };
        let (mut text, mut shown) = lines::window(page, from);
        if let (Show::Changes, Some(last)) = (show, last) {
            let whole = lines::since(page, &last.lines);
            // What a menu or a dialog hid while it was open is new to the last reply, not to the one before.
            let before = self.before.as_ref().filter(same);
            let before = before.map(|before| lines::since(page, &before.lines));
            let size = |changes: &Changes| match changes {
                Changes::None => 0,
                Changes::Told(text, _) => text.len(),
                Changes::From(_) => usize::MAX,
            };
            let (since, when) = match before {
                Some(before) if size(&before) + SAVED < size(&whole) => {
                    (before, "the reply before the last")
                }
                _ => (whole, "the last reply"),
            };
            out.facts.changed = match since {
                Changes::None => {
                    let nothing = format!("nothing on the page is other than in {when}\n");
                    text = if nothing.len() + SAVED < text.len() {
                        nothing
                    } else {
                        nothing + &text
                    };
                    Some(0)
                }
                // Where not all of the page is shown, that is no help to find them.
                Changes::Told(told, changed)
                    if told.len() + SAVED < text.len() || shown < page.len() =>
                {
                    text = format!(
                        "what changed since {when}, + new and - gone (snapshot shows all {} lines):\n{told}",
                        page.len()
                    );
                    Some(changed)
                }
                Changes::Told(..) => None,
                Changes::From(first) => {
                    // Shown from there, if it is past what the page is shown of from its top.
                    if first >= shown {
                        from = first;
                        (text, shown) = lines::window(page, from);
                    }
                    text.insert_str(
                        0,
                        &format!("too much changed to tell apart, from line {first} on:\n"),
                    );
                    None
                }
            };
        }
        out.view.push_str(&text);
        if out
            .facts
            .changed
            .is_none_or(|changed| changed == 0 && text.len() > SAVED)
        {
            out.facts.from = Some(from.min(page.len()));
            out.facts.shown = Some(shown);
        }
        // A part of a page that was shown before leaves the rest for the next reply to tell.
        if matches!(show, Show::Changes) || last.is_none() || shown == page.len() {
            self.read = Some(seen);
        }
        Ok(said)
    }

    /// Reads the page in `tab`, and fills `out` with its header and facts: nothing is seen of one a dialog holds up.
    pub(crate) fn look(
        &mut self,
        out: &mut Outcome,
        tab: &Tab,
        trace: &mut Trace,
    ) -> Result<(Said, Option<Seen>), Fail> {
        let mut watch = self.watch();
        let mut held = |session: &mut Session| {
            // What an earlier look of this command saw was not shown, so the next reply still tells it.
            session.read = None;
            let tab = session.tab(&tab.target).unwrap_or_else(|| tab.clone());
            session.header(out, &tab, trace)?;
            let page = Snapshot::default();
            let documents = Vec::new();
            Ok((Said { page, documents }, None))
        };
        if self
            .tab(&tab.target)
            .is_some_and(|tab| tab.dialog.is_some())
        {
            return held(self);
        }
        let shows = |session: &Session| session.tab(&tab.target).map(|kept| kept.loader);
        let mut tries = 0;
        let (tree, loader) = loop {
            let loader = shows(self);
            let ask = GetFullAxTree { frame_id: None };
            let Some(tree) = self.read_in(&mut watch, tab, &ask)? else {
                return held(self);
            };
            tries += 1;
            // A document that came meanwhile has none of these refs: it is read instead.
            if shows(self) == loader || tries == 3 {
                break (tree, loader.unwrap_or_default());
            }
        };
        let documents = self.with_frames(
            tab,
            Document {
                frame: 0,
                owner: None,
                nodes: tree.nodes,
            },
        );
        let Some(clickable) = self.clickable(&mut watch, tab, &documents)? else {
            return held(self);
        };
        self.header(out, tab, trace)?;
        let mut page = snapshot::render(&documents, &clickable, &self.secrets);
        out.facts.refs = page.refs.len();
        out.facts.lines = page.lines.len();
        self.shared.change(|state| {
            if let Some(kept) = state.tab_mut(&tab.target)
                && kept.loader == loader
            {
                kept.refs = std::mem::take(&mut page.refs);
                kept.frames = documents
                    .iter()
                    .filter_map(|document| Some((document.frame, document.owner?)))
                    .filter(|(frame, owner)| *frame != owner.frame)
                    .collect();
                out.facts.loading = kept.loading;
            }
        });
        let title = out.facts.title.value().cloned().unwrap_or_default();
        page.said.insert_str(0, &format!("{title}\n"));
        let url = out.facts.url.value().cloned().unwrap_or_default();
        let seen = Seen {
            target: tab.target.clone(),
            loader,
            path: url.split(['?', '#']).next().unwrap_or_default().to_owned(),
            title,
            lines: Arc::from(page.lines.as_slice()),
        };
        let documents = documents.iter().filter_map(Document::node).collect();
        Ok((Said { page, documents }, Some(seen)))
    }

    /// The elements of `documents` a pointer shows can be clicked, whatever their role: of a frame's process, none if it
    /// does not say in time. None at all once a dialog holds up the page.
    fn clickable(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        documents: &[Document],
    ) -> Result<Option<HashSet<Ref>>, Fail> {
        let styles = CaptureSnapshot {
            computed_styles: ["cursor"],
        };
        let until = Instant::now() + READ_LATE;
        let named = |frame: u32, captured: &Captured| -> Vec<Ref> {
            let nodes = captured.clickable().into_iter();
            nodes.map(|node| Ref { frame, node }).collect()
        };
        let Some(captured) = self.read_in(watch, tab, &styles)? else {
            return Ok(None);
        };
        let mut found: HashSet<Ref> = named(0, &captured).into_iter().collect();
        // One that has not told what is in it is not asked again.
        let read = documents
            .iter()
            .filter(|document| !document.nodes.is_empty());
        let frames: HashSet<u32> = read.map(|document| document.frame).collect();
        for frame in frames.into_iter().filter(|&frame| frame != 0) {
            let left = until.saturating_duration_since(Instant::now());
            if let Ok(session) = self.session_of(tab, Ref { frame, node: 0 })
                && let Ok(captured) =
                    (self.client).send_within(Some(&session), &styles, left.min(FRAME_LATE))
            {
                found.extend(named(frame, &captured));
            }
        }
        Ok(Some(found))
    }

    /// `page`, the document `tab` shows, and those of the frames in it, each after the one it is in.
    fn with_frames(&self, tab: &Tab, page: Document) -> Vec<Document> {
        let until = Instant::now() + READ_LATE;
        let mut documents = vec![page];
        let mut at = 0;
        while let Some(document) = documents.get(at) {
            let owners = document.frames();
            documents.extend(
                owners
                    .into_iter()
                    .filter_map(|owner| self.in_frame(tab, owner, until)),
            );
            at += 1;
        }
        documents
    }

    /// The document the frame element `owner` shows, if any: with no nodes if it could not be read.
    fn in_frame(&self, tab: &Tab, owner: Ref, until: Instant) -> Option<Document> {
        let left = || {
            until
                .saturating_duration_since(Instant::now())
                .min(FRAME_LATE)
        };
        let unread = Document {
            frame: owner.frame,
            owner: Some(owner),
            nodes: Vec::new(),
        };
        let Ok(session) = self.session_of(tab, owner) else {
            return Some(unread);
        };
        let element = DescribeNode {
            backend_node_id: owner.node,
        };
        let Ok(described) = self.client.send_within(Some(&session), &element, left()) else {
            return Some(unread);
        };
        let id = described.node.frame_id?;
        let apart = {
            let state = self.shared.state();
            let mut frames = state.frames.iter();
            let frame = frames.find(|frame| frame.id == id);
            frame.map(|frame| (frame.number, frame.session.clone()))
        };
        let (frame, session, inside) = match apart {
            Some((number, session)) => (number, session, None),
            None => (owner.frame, session, Some(id.as_str())),
        };
        let tree = GetFullAxTree { frame_id: inside };
        let tree = self.client.send_within(Some(&session), &tree, left());
        Some(Document {
            frame,
            nodes: tree.map(|tree| tree.nodes).unwrap_or_default(),
            ..unread
        })
    }

    /// The session of the process `target` is in: refused once that shows another document than the one `target` is of.
    pub(crate) fn session_of(&self, tab: &Tab, target: Ref) -> Result<String, Fail> {
        if target.frame == 0 {
            return Ok(tab.session.clone());
        }
        let state = self.shared.state();
        let mut frames = state.frames.iter();
        let frame = frames.find(|frame| frame.number == target.frame);
        frame
            .map(|frame| frame.session.clone())
            .ok_or_else(|| left(target))
    }

    /// What the function `says`, `given` that, answers of each of `documents` in `tab`, such as its [`TEXT`], a line each,
    /// its spaces and lines each one space, if all could be read before a dialog held up the page.
    pub(crate) fn laid_out(
        &self,
        watch: &mut Watch,
        tab: &Tab,
        documents: &[Ref],
        says: &str,
        given: &str,
    ) -> Option<String> {
        let until = Instant::now() + self.reading();
        let left = || until.saturating_duration_since(Instant::now());
        let texts: Option<Vec<String>> = documents
            .iter()
            .map(|&document| {
                let session = self.session_of(tab, document).ok()?;
                // This request is not told of a dialog that opens meanwhile, so it has not all the time there is.
                let most = left().min(READ_LATE);
                let object = self.object(&session, document, most).ok()?;
                let text = CallFunctionOn {
                    function_declaration: says,
                    object_id: &object,
                    arguments: [CallArgument::Value(given)],
                    return_by_value: true,
                    user_gesture: false,
                };
                let text = self.ask_in(watch, tab, &session, &text, until);
                self.client
                    .post(Some(&session), &ReleaseObjectGroup { object_group: OURS });
                let Ok(Asked::Answer(text)) = text else {
                    return None;
                };
                Some(self.secrets.clean(text.result.value?.as_str()?))
            })
            .collect();
        Some(texts?.join("\n"))
    }

    /// The HTTP status of the page in `tab`, where the browser knows it.
    pub(crate) fn status(&self, tab: &Tab) -> Option<u64> {
        let script = "(() => { const e = performance.getEntriesByType('navigation')[0]; \
                      return e && e.responseStatus ? e.responseStatus : null; })()";
        let wait = Duration::from_secs(2);
        let script = self.script(&tab.session, script, wait).ok()?;
        let evaluated = self.client.send_within(Some(&tab.session), &script, wait);
        let evaluated = evaluated.ok()?;
        evaluated.result.value.as_ref().and_then(Value::as_u64)
    }

    /// Scrolls `target` into view, and says where it is: in the view of its own session, then, for as long as that is a
    /// frame's, where the frame's element puts it in the view around it. The last is where it is in the tab's.
    pub(crate) fn place(&self, tab: &Tab, target: Ref) -> Result<Vec<Place>, Fail> {
        let session = self.session_of(tab, target)?;
        let backend_node_id = target.node;
        let scroll = |rect| {
            let into_view = ScrollIntoViewIfNeeded {
                backend_node_id,
                rect,
            };
            self.send_to(&session, &into_view)
        };
        let _ = scroll(None);
        let corners = GetContentQuads { backend_node_id };
        let mut quads = self.send_to(&session, &corners)?.quads;
        // Of one larger than the view, its middle is what is wanted there.
        let view = self.send_to(&session, &GetLayoutMetrics {})?;
        let view = view.css_visual_viewport;
        if let [[left, top, _, _, right, bottom, _, _]] = quads[..]
            && (right - left > view.client_width || bottom - top > view.client_height)
        {
            let _ = scroll(Some(Area {
                x: (right - left) / 2.0,
                y: (bottom - top) / 2.0,
                width: 1.0,
                height: 1.0,
            }));
            quads = self.send_to(&session, &corners)?.quads;
        }
        if quads.is_empty() {
            return Err(hidden(target).into());
        }
        let mut place = Place {
            target,
            session,
            quads,
        };
        let mut places = Vec::new();
        while place.target.frame != 0 {
            let owner = *(tab.frames.get(&place.target.frame)).ok_or_else(|| left(target))?;
            let session = self.session_of(tab, owner)?;
            let size = self.script(&place.session, "[innerWidth, innerHeight]", self.left());
            let size = self.send_to(&place.session, &self.answered(size)?)?;
            let size = size.result.value;
            let size = size.and_then(|size| serde_json::from_value::<[f64; 2]>(size).ok());
            let [width, height] = size
                .filter(|s| s[0] > 0.0 && s[1] > 0.0)
                .ok_or_else(|| hidden(target))?;
            let element = GetBoxModel {
                backend_node_id: owner.node,
            };
            // The frame scrolls what is around it too, but later: this is done once it is answered.
            let edges = self.send_to(&session, &element)?.model;
            let mut rect = place.area();
            rect.x += edges.content[0] - edges.border[0];
            rect.y += edges.content[1] - edges.border[1];
            let _ = self.send_to(
                &session,
                &ScrollIntoViewIfNeeded {
                    backend_node_id: owner.node,
                    rect: Some(rect),
                },
            );
            let [x, y, right_x, right_y, _, _, down_x, down_y] =
                self.send_to(&session, &element)?.model.content;
            let mut quads = place.quads.clone();
            for corner in quads.iter_mut().flat_map(|quad| quad.chunks_exact_mut(2)) {
                let (along, down) = (corner[0] / width, corner[1] / height);
                corner[0] = x + (right_x - x) * along + (down_x - x) * down;
                corner[1] = y + (right_y - y) * along + (down_y - y) * down;
            }
            places.push(std::mem::replace(
                &mut place,
                Place {
                    target: owner,
                    session,
                    quads,
                },
            ));
        }
        places.push(place);
        Ok(places)
    }

    /// What a screenshot covers, as a clip of the page, and its name.
    pub(crate) fn area(
        &self,
        tab: &Tab,
        full: bool,
        target: Option<&str>,
    ) -> Result<(Clip, String), Fail> {
        let shown = match target {
            Some(target) => {
                let target = named(tab, target)?;
                let places = self.place(tab, target)?;
                // A frame of another process draws by itself, and what is around it shows that later.
                if places.len() > 1 {
                    for place in &places {
                        let wait = self.left().min(REACH);
                        let drawn = self.script(&place.session, DRAWN, wait).and_then(|drawn| {
                            self.client.send_within(Some(&place.session), &drawn, wait)
                        });
                        // The browser draws no frame that is out of view.
                        drawn.map_err(|why| match self.gone() {
                            Some(_) => Fail::from(why),
                            None => refused(format!(
                                "{target} is not drawn: its frame may be out of view"
                            )),
                        })?;
                    }
                }
                places.last().map(|place| (target, place.area()))
            }
            None => None,
        };
        // Where the view is now that it has been scrolled.
        let metrics = self.send(tab, &GetLayoutMetrics {})?;
        let view = &metrics.css_visual_viewport;
        if let Some((target, area)) = shown {
            if area.width <= 0.0 || area.height <= 0.0 {
                return Err(hidden(target).into());
            }
            let clip = Clip {
                x: area.x + view.page_x,
                y: area.y + view.page_y,
                width: area.width,
                height: area.height,
                scale: 1.0,
            };
            return Ok(clamped(clip, target.to_string()));
        }
        if full {
            let size = &metrics.css_content_size;
            let clip = Clip {
                x: 0.0,
                y: 0.0,
                width: size.width.max(1.0),
                height: size.height.max(1.0),
                scale: 1.0,
            };
            return Ok(clamped(clip, "the whole page".to_owned()));
        }
        let clip = Clip {
            x: view.page_x,
            y: view.page_y,
            width: view.client_width.max(1.0),
            height: view.client_height.max(1.0),
            scale: 1.0,
        };
        Ok((clip, "the view".to_owned()))
    }

    pub(crate) fn page_tabs(&self) -> HashSet<String> {
        self.shared
            .state()
            .tabs
            .iter()
            .map(|tab| tab.target.clone())
            .collect()
    }

    /// The tabs that are new since `before`, by their short names.
    pub(crate) fn opened(&self, before: &HashSet<String>) -> Vec<String> {
        self.shared
            .state()
            .tabs
            .iter()
            .filter(|tab| !before.contains(&tab.target))
            .map(|tab| tab.short.clone())
            .collect()
    }
}

/// `clip`, and `what` it is of, no larger than the browser can draw at once: much past this it exits.
fn clamped(clip: Clip, what: String) -> (Clip, String) {
    let most = |side: f64| side.min(16_384.0);
    let (width, height) = (most(clip.width), most(clip.height));
    if (width, height) == (clip.width, clip.height) {
        return (clip, what);
    }
    let what = format!(
        "the first {width:.0}×{height:.0} px of {what}'s {:.0}×{:.0}",
        clip.width, clip.height
    );
    let clip = Clip {
        width,
        height,
        ..clip
    };
    (clip, what)
}

/// The element a ref names, if the last snapshot of `tab` had it.
pub(crate) fn named(tab: &Tab, target: &str) -> Result<Ref, Fail> {
    let target =
        Ref::parse(target).ok_or_else(|| refused(format!("{target} is not a ref such as r15")))?;
    if tab.refs.contains(&target) {
        Ok(target)
    } else {
        Err(left(target))
    }
}

/// Why a ref of a page, or of a frame's document, that is no longer shown is not acted on.
fn left(target: Ref) -> Fail {
    refused(format!(
        "{target} is not on this page, or the page has changed: take a snapshot for its refs"
    ))
}

fn hidden(target: Ref) -> String {
    format!("{target} takes no space on the page: it may be hidden")
}
