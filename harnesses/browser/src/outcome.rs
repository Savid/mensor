//! What an action answers with: why it stopped, the view, the facts, and images.

use std::fmt::Write as _;

use harness_kit::{Known, Media, Reason, Trace};
use serde::Serialize;

use crate::allow::{self, Verdict};
use crate::watch::Blocked;
use crate::{MAX_FIELD, field};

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
    /// Stops for `reason` unless an earlier, weightier reason was found.
    pub(crate) fn unless_stopped(&mut self, reason: Reason, detail: impl Into<String>) {
        if self.reason.is_none() {
            self.reason = Some(reason);
            self.detail = detail.into();
        }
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
    /// Pages and frames refused since the last view.
    pub(crate) blocked: Vec<BlockedDocument>,
    /// Other requests refused since the last view, and some of their hosts.
    pub(crate) blocked_requests: usize,
    pub(crate) blocked_hosts: Vec<String>,
    pub(crate) notes: Vec<String>,
    /// Tabs this action opened.
    pub(crate) opened: Vec<String>,
    /// The refs of the last snapshot, and its lines: shown from `from`, `shown` of `lines`.
    pub(crate) refs: usize,
    pub(crate) lines: usize,
    pub(crate) from: usize,
    pub(crate) shown: usize,
    /// The action was done but the page could not be read after it: why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) view_failed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scroll: Option<Scroll>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tabs: Option<Vec<TabFact>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Dialog {
    pub(crate) kind: String,
    pub(crate) message: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct BlockedDocument {
    pub(crate) url: String,
    /// `allow`: not on the allow list; `private`: on a private network.
    pub(crate) why: &'static str,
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

/// Says in `out` what was refused or happened since the last view.
pub(crate) fn blocked_lines(out: &mut Outcome, blocked: &Blocked, trace: &mut Trace) {
    for (url, why) in &blocked.documents {
        let (how, word) = if *why == Verdict::Private {
            ("as a private address", "private")
        } else {
            ("by the allow list", "allow")
        };
        let url = field(url, MAX_FIELD);
        let _ = writeln!(out.view, "blocked {how}: {url}");
        trace.push("blocked", &format!("{word}: {url}"));
        out.facts.blocked.push(BlockedDocument { url, why: word });
    }
    if blocked.others > 0 {
        let hosts: Vec<String> = blocked.hosts.iter().map(|host| field(host, 60)).collect();
        let _ = writeln!(
            out.view,
            "blocked {} other requests of the page (images, scripts, fetches) to: {}",
            blocked.others,
            hosts.join(", ")
        );
        trace.push(
            "blocked",
            &format!("{} requests to {}", blocked.others, hosts.join(", ")),
        );
        out.facts.blocked_requests = blocked.others;
        out.facts.blocked_hosts = hosts;
    }
    for note in &blocked.notes {
        let _ = writeln!(out.view, "note: {note}");
        trace.push("note", note);
        out.facts.notes.push(note.clone());
    }
}

/// Why the browser may not load `url`.
pub(crate) fn refusal(url: &str, why: Verdict) -> String {
    let host = field(
        &allow::host(url).unwrap_or_else(|| url.to_owned()),
        MAX_FIELD,
    );
    match why {
        Verdict::Private => {
            format!("{host} is on a private network, which this browser may not reach")
        }
        _ => format!("{host} is not on the allow list"),
    }
}
