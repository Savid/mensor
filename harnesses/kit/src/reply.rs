//! The reply every command answers with: a text view, typed facts, why the action stopped, what happened on the way,
//! and any images.

use std::fmt::Write as _;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Why an action stopped. The reply's code, and the client's exit status, follow from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// The action reached its target.
    Done,
    /// The environment changed in a way that may change the caller's decision.
    Changed,
    /// It stopped before something a guard names; nothing answered it.
    Guard,
    /// A bound ran out: steps, bytes or time.
    Bound,
    /// The environment ended: the program exited, the game is over.
    Ended,
    /// The harness or the environment failed.
    Error,
    /// Nothing was done: the request was malformed or out of bounds, or the command cannot run now.
    Refused,
}

impl Reason {
    /// Every reason, in the order of their exit codes.
    pub const ALL: [Reason; 7] = [
        Reason::Done,
        Reason::Changed,
        Reason::Guard,
        Reason::Bound,
        Reason::Ended,
        Reason::Error,
        Reason::Refused,
    ];

    /// The client's exit status for this reason.
    pub fn code(self) -> i32 {
        match self {
            Reason::Done => 0,
            Reason::Error => 1,
            Reason::Changed | Reason::Guard | Reason::Bound => 2,
            Reason::Ended => 3,
            Reason::Refused => 64,
        }
    }

    /// The reason's name in a reply.
    pub fn name(self) -> &'static str {
        match self {
            Reason::Done => "done",
            Reason::Changed => "changed",
            Reason::Guard => "guard",
            Reason::Bound => "bound",
            Reason::Ended => "ended",
            Reason::Error => "error",
            Reason::Refused => "refused",
        }
    }
}

/// The exit status of a client that could not print its reply, or did not wait for it as nobody would read it.
pub const UNPRINTED: i32 = 6;
/// The exit status of a client that could not reach a daemon, which `Reason::Error` shares.
pub const UNREACHED: i32 = 1;

/// Why an action stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// The reason.
    pub reason: Reason,
    /// What the reason is about, for a person.
    pub detail: String,
}

/// Most trace events one reply carries.
pub const TRACE_EVENTS: usize = 200;
/// Most bytes of text each trace event carries.
pub const TRACE_TEXT: usize = 400;

/// One thing that happened during an action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Milliseconds since the action began.
    pub ms: u64,
    /// What kind of event it is.
    pub event: String,
    /// What happened, at most `TRACE_TEXT` bytes.
    pub text: String,
}

/// What happened during an action, bounded: past `TRACE_EVENTS` events, the oldest are dropped, and the reply begins
/// with one `dropped` event that says how many.
#[derive(Debug)]
pub struct Trace {
    start: Instant,
    events: Vec<Event>,
    dropped: u64,
}

impl Default for Trace {
    fn default() -> Trace {
        Trace::new()
    }
}

impl Trace {
    /// An empty trace whose clock starts now.
    pub fn new() -> Trace {
        Trace {
            start: Instant::now(),
            events: Vec::new(),
            dropped: 0,
        }
    }

    /// Records one event; its text is cut to `TRACE_TEXT` bytes at a character boundary.
    pub fn push(&mut self, event: &str, text: &str) {
        // Room is kept for the `dropped` event.
        if self.events.len() + 1 >= TRACE_EVENTS {
            self.events.remove(0);
            self.dropped += 1;
        }
        self.events.push(Event {
            ms: u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX),
            event: event.to_owned(),
            text: clip(text, TRACE_TEXT).to_owned(),
        });
    }

    /// Counts `n` events that were never recorded, such as rows dropped before they could be read.
    pub fn dropped(&mut self, n: u64) {
        self.dropped += n;
    }

    /// The events recorded so far.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    fn finish(mut self) -> Vec<Event> {
        if self.dropped > 0 {
            let dropped = Event {
                ms: 0,
                event: "dropped".to_owned(),
                text: format!("{} earlier events", self.dropped),
            };
            self.events.insert(0, dropped);
        }
        self.events
    }
}

/// The first `max` bytes of `text`, cut at a character boundary.
pub fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `text` within `max` characters: its start and its end, with how much was cut between them.
pub fn cap(text: &str, max: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max {
        return (text.to_owned(), false);
    }
    let head = max / 4;
    let tail = max - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(total - tail).collect();
    (
        format!("{start}\n[… {} characters cut …]\n{end}", total - max),
        true,
    )
}

/// Most images one reply carries.
pub const MEDIA_MAX: usize = 4;
/// Most base64 bytes of each image.
pub const MEDIA_BYTES: usize = 4 * 1024 * 1024;

/// The longest reply line a client reads, newline included: every image at its bound, and 1 MiB for the view, the
/// facts, the trace and the JSON around them, as much as a caller passes on in one message.
pub const REPLY_MAX: usize = MEDIA_MAX * MEDIA_BYTES + 1024 * 1024;

/// One image of a reply's `media`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Media {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub media_type: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Standard base64 with padding.
    pub data: String,
}

impl Media {
    /// Why this image breaks the contract, if it does.
    pub fn problem(&self) -> Option<String> {
        if !matches!(
            self.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            return Some(format!(
                "media type {:?} is not image/png, image/jpeg or image/webp",
                self.media_type
            ));
        }
        if self.width == 0 || self.height == 0 {
            return Some("an image has no width or no height".to_owned());
        }
        if self.data.len() > MEDIA_BYTES {
            return Some(format!(
                "an image is more than {MEDIA_BYTES} bytes of base64"
            ));
        }
        let base64 = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
        let body = self.data.trim_end_matches('=');
        let padded = self.data.len().is_multiple_of(4) && self.data.len() - body.len() <= 2;
        if !padded || !body.bytes().all(base64) {
            return Some("an image's data is not standard padded base64".to_owned());
        }
        None
    }
}

/// The answer to one request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// The client's exit status, as `stopped.reason` gives it.
    pub code: i32,
    /// What the environment shows, as text.
    pub view: String,
    /// What the harness knows, by name.
    pub facts: Map<String, Value>,
    /// Why the action stopped.
    pub stopped: Stopped,
    /// What happened during the action.
    pub trace: Vec<Event>,
    /// Images, at most `MEDIA_MAX`.
    pub media: Vec<Media>,
}

impl Reply {
    /// A reply that stopped for `reason`, with nothing else yet.
    pub fn new(reason: Reason, detail: impl Into<String>) -> Reply {
        Reply {
            code: reason.code(),
            view: String::new(),
            facts: Map::new(),
            stopped: Stopped {
                reason,
                detail: detail.into(),
            },
            trace: Vec::new(),
            media: Vec::new(),
        }
    }

    /// A refusal of the request, saying why.
    pub fn refused(detail: impl Into<String>) -> Reply {
        Reply::new(Reason::Refused, detail)
    }

    /// An error, saying what failed.
    pub fn error(detail: impl Into<String>) -> Reply {
        Reply::new(Reason::Error, detail)
    }

    /// The reply with this view.
    #[must_use]
    pub fn view(mut self, view: impl Into<String>) -> Reply {
        self.view = view.into();
        self
    }

    /// Sets the facts to `facts`, which must serialize as an object; anything else makes this an error reply.
    #[must_use]
    pub fn facts<T: Serialize>(mut self, facts: &T) -> Reply {
        match serde_json::to_value(facts) {
            Ok(Value::Object(map)) => {
                self.facts = map;
                self
            }
            Ok(_) => Reply::error("the harness's facts are not an object"),
            Err(e) => Reply::error(format!("cannot encode the facts: {e}")),
        }
    }

    /// The reply with this trace, bounded.
    #[must_use]
    pub fn trace(mut self, trace: Trace) -> Reply {
        self.trace = trace.finish();
        self
    }

    /// Adds images. Those that break the contract, and all but the last `MEDIA_MAX`, are left out, and `stopped.detail`
    /// says so and why: what the action did is told all the same.
    #[must_use]
    pub fn media(mut self, mut media: Vec<Media>) -> Reply {
        let given = media.len();
        let mut problem = media.iter().find_map(Media::problem);
        media.retain(|image| image.problem().is_none());
        if media.len() > MEDIA_MAX {
            media.drain(..media.len() - MEDIA_MAX);
            problem = problem.or(Some(format!("a reply carries the last {MEDIA_MAX}")));
        }
        if let Some(problem) = problem {
            let detail = &mut self.stopped.detail;
            if !detail.is_empty() {
                detail.push_str("; ");
            }
            let left = given - media.len();
            let _ = write!(detail, "{left} of {given} images left out: {problem}");
        }
        self.media = media;
        self
    }

    /// Why the action stopped.
    pub fn reason(&self) -> Reason {
        self.stopped.reason
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_code_follows_the_reason() {
        for reason in Reason::ALL {
            assert_eq!(Reply::new(reason, "").code, reason.code());
        }
        let wire = serde_json::to_value(Reply::new(Reason::Guard, "a prompt").view("v")).unwrap();
        assert_eq!(
            wire,
            json!({"code": 2, "view": "v", "facts": {}, "stopped": {"reason": "guard", "detail": "a prompt"},
                   "trace": [], "media": []})
        );
    }

    #[test]
    fn facts_must_be_an_object() {
        assert_eq!(
            Reply::new(Reason::Done, "").facts(&3).reason(),
            Reason::Error
        );
        let ok = Reply::new(Reason::Done, "").facts(&json!({"a": 1}));
        assert_eq!(ok.facts.get("a"), Some(&json!(1)));
    }

    #[test]
    fn the_trace_is_bounded_and_counts_what_it_drops() {
        let mut trace = Trace::new();
        for i in 0..TRACE_EVENTS + 10 {
            trace.push("output", &format!("{i}{}", "é".repeat(TRACE_TEXT)));
        }
        let events = Reply::new(Reason::Done, "").trace(trace).trace;
        assert_eq!(events.len(), TRACE_EVENTS);
        assert!(events.iter().all(|e| e.text.len() <= TRACE_TEXT));
        assert_eq!(
            (events[0].event.as_str(), events[0].text.as_str()),
            ("dropped", "11 earlier events")
        );
        assert!(events[1].text.starts_with("11é"));
        assert!(events[TRACE_EVENTS - 1].text.starts_with("209é"));
    }

    #[test]
    fn images_left_out_do_not_hide_what_the_action_did() {
        let image = |width, data: &str| Media {
            media_type: "image/png".into(),
            width,
            height: 1,
            data: data.into(),
        };
        let mut images: Vec<Media> = (1..=6).map(|width| image(width, "iVBO")).collect();
        images.push(image(7, "not base64"));
        let reply = Reply::new(Reason::Changed, "ran 7 steps").media(images);
        assert_eq!(reply.reason(), Reason::Changed);
        assert!(
            reply
                .stopped
                .detail
                .starts_with("ran 7 steps; 3 of 7 images left out")
        );
        let widths: Vec<u32> = reply.media.iter().map(|m| m.width).collect();
        assert_eq!(widths, [3, 4, 5, 6]);
    }

    #[test]
    fn media_is_checked() {
        let png = |data: &str| Media {
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            data: data.into(),
        };
        assert_eq!(
            Reply::new(Reason::Done, "")
                .media(vec![png("iVBO")])
                .reason(),
            Reason::Done
        );
        assert!(png("iVB").problem().is_some());
        assert!(png("iV!O").problem().is_some());
        let gif = Media {
            media_type: "image/gif".into(),
            ..png("iVBO")
        };
        assert!(gif.problem().is_some());
    }
}
