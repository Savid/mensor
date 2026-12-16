//! Reading the page in a tab: the view a caller reads, its facts, and where its elements are.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::Duration;

use harness_kit::{Known, Reason, Trace};
use serde_json::Value;

use crate::allow::Verdict;
use crate::methods::{
    Clip, Evaluate, Evaluated, GetContentQuads, GetFullAxTree, GetLayoutMetrics, GetTargetInfo,
    ScrollIntoViewIfNeeded,
};
use crate::outcome::{Dialog, Fail, Outcome, blocked_lines, refusal, refused};
use crate::session::{READ, Session, UNTRUSTED};
use crate::settle::Settled;
use crate::snapshot;
use crate::watch::Tab;
use crate::{MAX_FIELD, field};

impl Session {
    // Reading the page.

    /// The page after an action, and why the action stopped: a dialog, a refused page, a new tab or the page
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
        let tab = self.tab(&tab.target).unwrap_or_else(|| tab.clone());
        if let Err(why) = self.view(&mut out, &tab, 0, trace) {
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
                "the page opened a {} dialog: \"{}\"; answer it with dialog",
                dialog.kind, dialog.message
            );
            out.unless_stopped(Reason::Changed, detail);
        } else if settled == Settled::Dialog {
            out.unless_stopped(
                Reason::Changed,
                "the page opened a dialog; answer it with dialog",
            );
        }
        if let Some(blocked) = out.facts.blocked.last() {
            let verdict = if blocked.why == "private" {
                Verdict::Private
            } else {
                Verdict::NotAllowed
            };
            let detail = refusal(&blocked.url, verdict);
            out.unless_stopped(Reason::Guard, detail);
        }
        if !opened.is_empty() {
            out.unless_stopped(Reason::Changed, format!("opened {}", opened.join(", ")));
        }
        if settled == Settled::Loading {
            out.facts.loading = true;
            out.unless_stopped(
                Reason::Bound,
                "the page was still loading when time ran out",
            );
        }
        out
    }

    /// The header of a page: its tab, title and URL, and what was refused or happened since the last view.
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
                READ,
            )?
            .target_info;
        let at = self.at();
        let title = field(&info.title, MAX_FIELD);
        let url = field(&info.url, MAX_FIELD);
        let _ = write!(out.view, "tab {}: \"{title}\"\nurl: {url}\n", tab.short);
        self.last = Some((url.clone(), title.clone(), at));
        out.facts.tab = Some(tab.short.clone());
        out.facts.url = Known::Seen { value: url, at };
        out.facts.title = Known::Seen { value: title, at };
        let blocked = std::mem::take(&mut self.shared.state().blocked);
        blocked_lines(out, &blocked, trace);
        if let Some((kind, message)) = &tab.dialog {
            let _ = writeln!(
                out.view,
                "dialog: a {kind} dialog holds up the page: \"{message}\""
            );
            trace.push("dialog", &format!("{kind} \"{message}\""));
            out.facts.dialog = Some(Dialog {
                kind: kind.clone(),
                message: message.clone(),
            });
        }
        Ok(())
    }

    /// Fills `out` with the page in `tab` from snapshot line `from`, and gives the whole page as text, uncut, to look
    /// in. A page a dialog holds up is not read: reading it would wait for the dialog.
    pub(crate) fn view(
        &mut self,
        out: &mut Outcome,
        tab: &Tab,
        from: usize,
        trace: &mut Trace,
    ) -> Result<String, String> {
        self.header(out, tab, trace)?;
        if tab.dialog.is_some() {
            return Ok(String::new());
        }
        let loader = self
            .tab(&tab.target)
            .map(|kept| kept.loader)
            .unwrap_or_default();
        let tree = self
            .client
            .send_within(Some(&tab.session), &GetFullAxTree {}, READ)?;
        let snapshot = snapshot::render(&tree.nodes, from, self.limits);
        out.facts.refs = snapshot.refs.len();
        out.facts.lines = snapshot.lines;
        out.facts.from = from.min(snapshot.lines);
        out.facts.shown = snapshot.shown;
        self.shared.change(|state| {
            if let Some(kept) = state.tab_mut(&tab.target) {
                // A document that came while the tree was read has none of these refs.
                kept.refs = if kept.loader == loader {
                    snapshot.refs
                } else {
                    HashSet::new()
                };
            }
        });
        out.view.push_str(UNTRUSTED);
        out.view.push_str(&snapshot.text);
        let title = out.facts.title.value().cloned().unwrap_or_default();
        Ok(format!("{title}\n{}", snapshot.whole))
    }

    /// The HTTP status of the page in `tab`, where the browser knows it.
    pub(crate) fn status(&self, tab: &Tab) -> Option<u64> {
        let script = "(() => { const e = performance.getEntriesByType('navigation')[0]; \
                      return e && e.responseStatus ? e.responseStatus : null; })()";
        let evaluated: Evaluated = self
            .client
            .send_within(
                Some(&tab.session),
                &evaluate(script, false),
                Duration::from_secs(2),
            )
            .ok()?;
        evaluated.result.value.as_ref().and_then(Value::as_u64)
    }

    /// The middle of `node` in the viewport, once it has been scrolled into view.
    pub(crate) fn point(&self, tab: &Tab, node: i64) -> Result<(f64, f64), String> {
        let _ = self.client.send(
            Some(&tab.session),
            &ScrollIntoViewIfNeeded {
                backend_node_id: node,
            },
        );
        let quads = self.client.send(
            Some(&tab.session),
            &GetContentQuads {
                backend_node_id: node,
            },
        )?;
        let quad = quads
            .quads
            .iter()
            .find(|quad| quad.len() == 8)
            .ok_or_else(|| format!("r{node} takes no space on the page: it may be hidden"))?;
        let x = (quad[0] + quad[2] + quad[4] + quad[6]) / 4.0;
        let y = (quad[1] + quad[3] + quad[5] + quad[7]) / 4.0;
        Ok((x, y))
    }

    /// What a screenshot covers, as a clip of the page, and its name.
    pub(crate) fn area(
        &self,
        tab: &Tab,
        full: bool,
        target: Option<&str>,
    ) -> Result<(Clip, String), Fail> {
        let metrics = self.client.send(Some(&tab.session), &GetLayoutMetrics {})?;
        if let Some(target) = target {
            let node = node(tab, target)?;
            self.point(tab, node)?;
            // Where it is now that it has been scrolled to.
            let metrics = self.client.send(Some(&tab.session), &GetLayoutMetrics {})?;
            let view = &metrics.css_visual_viewport;
            let quads = self.client.send(
                Some(&tab.session),
                &GetContentQuads {
                    backend_node_id: node,
                },
            )?;
            let points: Vec<f64> = quads.quads.into_iter().flatten().collect();
            let xs = points.iter().step_by(2);
            let ys = points.iter().skip(1).step_by(2);
            let (left, right) = xs.fold((f64::MAX, f64::MIN), |(l, r), &x| (l.min(x), r.max(x)));
            let (top, bottom) = ys.fold((f64::MAX, f64::MIN), |(t, b), &y| (t.min(y), b.max(y)));
            if right <= left || bottom <= top {
                return Err(Fail(
                    Reason::Error,
                    format!("r{node} takes no space on the page: it may be hidden"),
                ));
            }
            let clip = Clip {
                x: left + view.page_x,
                y: top + view.page_y,
                width: right - left,
                height: bottom - top,
                scale: 1.0,
            };
            return Ok((clip, format!("r{node}")));
        }
        let view = &metrics.css_visual_viewport;
        if full {
            let size = &metrics.css_content_size;
            let clip = Clip {
                x: 0.0,
                y: 0.0,
                width: size.width.max(1.0),
                height: size.height.clamp(1.0, 16_384.0),
                scale: 1.0,
            };
            return Ok((clip, "the whole page".to_owned()));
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

pub(crate) fn evaluate(expression: &str, await_promise: bool) -> Evaluate<'_> {
    Evaluate {
        expression,
        return_by_value: true,
        await_promise,
        user_gesture: false,
    }
}

/// The node a ref names, if the last snapshot of `tab` had it.
pub(crate) fn node(tab: &Tab, target: &str) -> Result<i64, Fail> {
    let id = target
        .trim()
        .trim_start_matches(['[', 'r', 'R'])
        .trim_end_matches(']')
        .parse::<i64>()
        .map_err(|_| refused(format!("{target} is not a ref such as r15")))?;
    if tab.refs.contains(&id) {
        Ok(id)
    } else {
        Err(refused(format!(
            "r{id} is not on this page, or the page has changed: take a snapshot for its refs"
        )))
    }
}
