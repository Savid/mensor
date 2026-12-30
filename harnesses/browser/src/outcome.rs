//! What an action answers with: why it stopped, the view, the facts, and images.

use std::fmt::Write as _;

use harness_kit::{Known, Media, Reason, Trace};
use serde::Serialize;

use crate::secret::FieldFact;

/// How an action ended, and what the caller is shown.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub(crate) reason: Option<Reason>,
    pub(crate) detail: String,
    pub(crate) view: String,
    pub(crate) facts: Facts,
    pub(crate) media: Vec<Media>,
}

impl Outcome {
    /// Stops for `reason`, unless it already has for another than being done. Either way `detail` is told.
    pub(crate) fn stop(&mut self, reason: Reason, detail: impl AsRef<str>) {
        if self.reason.is_none_or(|earlier| earlier == Reason::Done) {
            self.reason = Some(reason);
        }
        if !self.detail.is_empty() {
            self.detail.push_str("; ");
        }
        self.detail.push_str(detail.as_ref());
    }
}

/// An action that could not run, or failed part way.
pub(crate) struct Fail(pub(crate) Reason, pub(crate) String);

impl From<String> for Fail {
    fn from(why: String) -> Fail {
        Fail(Reason::Error, why)
    }
}

pub(crate) fn refused(why: impl Into<String>) -> Fail {
    Fail(Reason::Refused, why.into())
}

/// What the harness knows of the browser and the page, as typed values.
#[derive(Debug, Default, Serialize)]
pub(crate) struct Facts {
    /// The current tab.
    pub(crate) tab: Option<String>,
    pub(crate) url: Known<String>,
    pub(crate) title: Known<String>,
    /// The HTTP status of the page just opened, where the browser knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<u64>,
    /// The page was still loading when the action stopped.
    pub(crate) loading: bool,
    /// A JavaScript dialog the page opened that no one has answered.
    pub(crate) dialog: Option<Dialog>,
    /// What happened on its own since the last view, such as a download.
    pub(crate) notes: Vec<String>,
    /// Tabs this action opened.
    pub(crate) opened: Vec<String>,
    /// The page's refs and lines.
    pub(crate) refs: usize,
    pub(crate) lines: usize,
    /// Which lines are shown, from `from` on, when the page is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) shown: Option<usize>,
    /// How many lines are new or gone since the last reply, when only those are shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) changed: Option<usize>,
    /// How many lines say what `find` looked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) found: Option<usize>,
    /// The action was done but the page could not be read after it: why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) view_failed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scroll: Option<Scroll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tabs: Option<Vec<TabFact>>,
    /// A field a secret may go into, and what `fill` takes for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) field: Option<FieldFact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mark: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Dialog {
    pub(crate) kind: String,
    pub(crate) message: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Scroll {
    /// CSS pixels from the top of the page to the top of the view.
    pub(crate) y: f64,
    pub(crate) height: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct TabFact {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) current: bool,
}

/// Says in `out` what happened since the last view.
pub(crate) fn note_lines(out: &mut Outcome, notes: &[String], trace: &mut Trace) {
    for note in notes {
        let _ = writeln!(out.view, "note: {note}");
        trace.push("note", note);
        out.facts.notes.push(note.clone());
    }
}
