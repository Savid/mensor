//! The HTTP API's shapes, which every host of minds serves alike.
//!
//! `mensor serve` and the Cloudflare worker answer the same requests under
//! `/v1/minds` with the same JSON, so a client reads either the same way.
//! These are the bodies of those requests and answers, and who may ask:
//! [`access`]. How a request is routed and how an answer is sent stay with
//! each host.
//!
//! This crate is pure: no I/O, no clock and no randomness.

pub mod access;

pub use access::{Access, NotRoot, Token, mind_token};

use mensor_mind::{
    Background, Image, Item, MadeFrom, MindRecord, MindSettings, Outcome, Report, Retrying, State,
    Switch, Trim,
};
use mensor_protocol::{CallId, Name};
use serde::{Deserialize, Serialize, Serializer};

/// A refusal, as RFC 9457 problem details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// The HTTP status the refusal is sent with.
    pub status: u16,
    /// What was wrong, for a person.
    pub detail: String,
}

impl Problem {
    /// The content type a problem is sent as.
    pub const CONTENT_TYPE: &'static str = "application/problem+json";

    /// A refusal with this status.
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
}

/// The body of `POST /v1/minds/{name}/prompt`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptBody {
    /// The caller's key. A prompt under a key the history already holds is
    /// that prompt, not a new one.
    #[serde(default)]
    pub key: Option<String>,
    /// What to say to the mind.
    pub text: String,
}

/// What became of a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Prompted {
    /// It is stored, and the mind will answer it.
    Accepted,
    /// The history already held it under its key.
    Existing,
}

impl Prompted {
    /// The HTTP status the answer is sent with.
    pub const fn status(self) -> u16 {
        match self {
            Self::Accepted => 202,
            Self::Existing => 200,
        }
    }
}

/// The answer to a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PromptReply {
    /// What became of the prompt.
    pub status: Prompted,
}

/// The body of `PUT /v1/minds/{name}`, which makes a mind: its settings,
/// each the host's when left out, and the history it starts from.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakeBody {
    /// The model it asks: one the host offers.
    #[serde(default)]
    pub model: Option<String>,
    /// How hard that model works, in its API's words.
    #[serde(default)]
    pub effort: Option<String>,
    /// The system prompt it gives its model.
    #[serde(default)]
    pub system: Option<String>,
    /// When it leaves older results out of its requests.
    #[serde(default)]
    pub trim: Option<Trim>,
    /// Another mind's history to start from: the first `at` items of
    /// `mind`'s, keeping its hand `hand`. Without it, the mind starts from
    /// nothing. Each setting the body leaves out is then that mind's.
    #[serde(default)]
    pub from: Option<MadeFrom>,
}

impl MakeBody {
    /// The settings it names.
    pub fn settings(&self) -> MindSettings {
        MindSettings {
            model: self.model.clone(),
            effort: self.effort.clone(),
            system: self.system.clone(),
            trim: self.trim,
        }
    }
}

/// What became of a mind asked to be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Made {
    /// It is made.
    Made,
    /// It was made before, the same way.
    Existing,
}

impl Made {
    /// The HTTP status the answer is sent with.
    pub const fn status(self) -> u16 {
        match self {
            Self::Made => 201,
            Self::Existing => 200,
        }
    }
}

/// The `after` of a request's query, the index its history is read from,
/// or 0.
pub fn after(query: Option<&str>) -> Result<u64, Problem> {
    let Some(value) = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .find_map(|pair| pair.strip_prefix("after="))
    else {
        return Ok(0);
    };
    value
        .parse()
        .map_err(|_| Problem::new(400, "after is the index of an item"))
}

/// A mind and what it is doing: the answer to `GET /v1/minds/{name}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MindStatus {
    /// The mind, where its history begins, and the settings it was made
    /// with.
    #[serde(flatten)]
    pub mind: MindRecord,
    /// What it is doing.
    pub state: State,
    /// Its hands that are connected.
    pub hands: Vec<Name>,
    /// The hands its turn waits for, because they are not connected.
    pub waiting: Vec<Name>,
    /// The children a `wait` of its turn waits for.
    pub watching: Vec<Name>,
    /// Its calls running in the background, oldest first.
    pub background: Vec<Background>,
    /// How many returns are held past the mind's wake budget for the owner's
    /// next prompt.
    pub held: usize,
    /// How many items its history holds.
    pub length: u64,
    /// How its last turn ended, while it is at rest: what it said, or why
    /// it failed or stopped. Left out of a list of minds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<Report>,
    /// The failure of its model it waits out before it asks again, while
    /// it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrying: Option<Retrying>,
    /// The model it asks, and how hard, when a switch changed it from the
    /// one it was made with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switched: Option<Switch>,
}

/// The body of `PUT /v1/minds/{name}/model`, which has a mind ask another
/// model from its next request on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
    /// The model it asks: one the host offers.
    pub model: String,
    /// How hard that model works, in its API's words: the host's when left
    /// out, as for a mind made with that model.
    #[serde(default)]
    pub effort: Option<String>,
}

/// The body of `POST /v1/minds/{name}/trim`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrimBody {
    /// How many of the newest results stay whole: the `keep` of the mind's
    /// own trim, or none, when left out.
    #[serde(default)]
    pub keep: Option<u64>,
}

/// The body of `POST /v1/minds/{name}/release`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    /// The hand to let go.
    pub hand: Name,
}

/// The most items one answer to `GET /v1/minds/{name}/history` holds. A
/// reader carries on from the answer's `next` until an answer holds none.
pub const PAGE: usize = 512;

/// Some of a history: the answer to `GET /v1/minds/{name}/history`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct History<'a> {
    /// The items from the cursor asked for, each [`Listed`].
    #[serde(serialize_with = "listed")]
    pub items: &'a [Item],
    /// The cursor to read on from.
    pub next: u64,
}

impl<'a> History<'a> {
    /// The items a history holds from index `after`.
    pub fn from(after: u64, items: &'a [Item]) -> Self {
        let read = u64::try_from(items.len()).unwrap_or(u64::MAX);
        Self {
            items,
            next: after.saturating_add(read),
        }
    }
}

fn listed<S: Serializer>(items: &&[Item], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(items.iter().map(Listed))
}

/// An item as the API writes it, in a history and as an event: as it is
/// stored, but for the images of an outcome, each of which is written as
/// [`MediaInfo`], never its data. `GET /v1/minds/{name}/media/{at}/{index}`
/// serves an image's bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Listed<'a>(pub &'a Item);

impl Serialize for Listed<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Item::Outcome {
            tool_use,
            call,
            outcome: Outcome::Shown { output, media },
        } = self.0
        else {
            return self.0.serialize(serializer);
        };
        ListedOutcome {
            kind: "outcome",
            tool_use,
            call: *call,
            outcome: ListedShown {
                shown: ShownInfo {
                    output,
                    media: media.iter().map(MediaInfo::of).collect(),
                },
            },
        }
        .serialize(serializer)
    }
}

/// An outcome with images as an item is written, its images described.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedOutcome<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    tool_use: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    call: Option<CallId>,
    outcome: ListedShown<'a>,
}

#[derive(Serialize)]
struct ListedShown<'a> {
    shown: ShownInfo<'a>,
}

#[derive(Serialize)]
struct ShownInfo<'a> {
    output: &'a serde_json::Value,
    media: Vec<MediaInfo<'a>>,
}

/// What a history says of an image: what it is, not its data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo<'a> {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub media_type: &'a str,
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
    /// How many bytes it is, decoded.
    pub bytes: u64,
    /// The SHA-256 of those bytes, in lowercase hex.
    pub sha256: &'a str,
}

impl<'a> MediaInfo<'a> {
    /// What a history says of `image`: what the mind worked out when it
    /// arrived, so no image is read again to list it.
    pub fn of(image: &'a Image) -> Self {
        Self {
            media_type: &image.media.media_type,
            width: image.media.width,
            height: image.media.height,
            bytes: image.bytes,
            sha256: &image.sha256,
        }
    }
}

/// The headers every host serves an image with, besides its type and
/// [`Served::etag`]. Only same-origin pages may embed it. A cache keeps it
/// but asks again each time, by its digest: an in-memory store can give
/// the same index another image after a restart.
pub const MEDIA_HEADERS: [(&str, &str); 4] = [
    ("x-content-type-options", "nosniff"),
    ("content-security-policy", "sandbox"),
    ("cross-origin-resource-policy", "same-origin"),
    ("cache-control", "private, no-cache"),
];

/// An image as `GET /v1/minds/{name}/media/{at}/{index}` serves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    /// Its media type.
    pub media_type: String,
    /// Its `ETag`: its SHA-256, quoted.
    pub etag: String,
    /// Its bytes, or `None` when the request's `If-None-Match` names its
    /// `ETag`, which is served as a 304 with no body.
    pub bytes: Option<Vec<u8>>,
}

/// Whether an `If-None-Match` header names `etag`, weakly or not, or is `*`.
fn matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match
        .split(',')
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

/// Where `GET /v1/minds/{name}/media/{at}/{index}` points, read from its
/// last two parts: an item's index and an image's place in it, each a
/// number written as a number is written, with no sign and no leading
/// zero.
///
/// # Errors
///
/// A 400 problem when either part is not such a number.
pub fn media_place(at: &str, index: &str) -> Result<(u64, usize), Problem> {
    fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        let canonical = digits && (text == "0" || !text.starts_with('0'));
        canonical.then(|| text.parse().ok()).flatten()
    }
    match (number(at), number(index)) {
        (Some(at), Some(index)) => Ok((at, index)),
        _ => Err(Problem::new(
            400,
            format!("media/{at}/{index} is not an item's index and an image's place in it"),
        )),
    }
}

/// The image `GET /v1/minds/{name}/media/{at}/{index}` serves: the
/// `index`th of the outcome `item`, the history's item at `at`, unless the
/// request's `if_none_match` names it.
///
/// # Errors
///
/// A 404 when `item` is no outcome with that image, and a 500 when what
/// the store holds of it is not an image, which a mind never stores.
pub fn image(
    item: Option<&Item>,
    (at, index): (u64, usize),
    if_none_match: Option<&str>,
) -> Result<Served, Problem> {
    let missing = || Problem::new(404, format!("item {at} has no image {index}"));
    let Some(Item::Outcome {
        outcome: Outcome::Shown { media, .. },
        ..
    }) = item
    else {
        return Err(missing());
    };
    let image = media.get(index).ok_or_else(missing)?;
    let etag = format!("\"{}\"", image.sha256);
    let bytes = match if_none_match {
        Some(tags) if matches(tags, &etag) => None,
        _ => Some(image.media.bytes().map_err(|problem| {
            Problem::new(
                500,
                format!("item {at}'s image {index} is stored broken: {problem}"),
            )
        })?),
    };
    Ok(Served {
        media_type: image.media.media_type.clone(),
        etag,
        bytes,
    })
}

/// Text a model has written of a reply that is not stored yet: the data of
/// a `writing` event, which `GET /v1/minds/{name}/events` sends between the
/// items of a history, with no id.
///
/// A reply's text comes in pieces, in order. A piece at 0 starts a reply,
/// or starts it over when the model had to be asked again. The item that is
/// stored when the turn moves on, a step as a rule, replaces all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Writing<'a> {
    /// How many bytes of the reply's text came before this piece.
    pub at: u64,
    /// The piece.
    pub text: &'a str,
}

impl Writing<'_> {
    /// The name of the event.
    pub const EVENT: &'static str = "writing";
}

#[cfg(test)]
mod tests {
    use mensor_mind::Origin;
    use serde_json::json;

    use super::*;

    #[test]
    fn answers_are_written_as_a_client_reads_them() {
        let status = MindStatus {
            mind: MindRecord::root(Name::new("m").unwrap()),
            state: State::Working,
            hands: vec![Name::new("a1").unwrap()],
            waiting: vec![Name::new("b2").unwrap()],
            watching: vec![Name::new("m.d3342iuj").unwrap()],
            background: Vec::new(),
            held: 0,
            length: 3,
            report: None,
            retrying: None,
            switched: None,
        };
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            json!({"name": "m", "origin": "root", "state": "working", "hands": ["a1"],
                   "waiting": ["b2"], "watching": ["m.d3342iuj"], "background": [], "held": 0,
                   "length": 3})
        );
        let reply = PromptReply {
            status: Prompted::Accepted,
        };
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            json!({"status": "accepted"})
        );
        assert_eq!(
            (Prompted::Accepted.status(), Prompted::Existing.status()),
            (202, 200)
        );
        assert_eq!(
            serde_json::to_value(Problem::new(404, "no mind is named m")).unwrap(),
            json!({"status": 404, "detail": "no mind is named m"})
        );
        let writing = Writing {
            at: 5,
            text: " there",
        };
        assert_eq!(
            serde_json::to_value(writing).unwrap(),
            json!({"at": 5, "text": " there"})
        );
    }

    /// As much of a PNG of 2 by 1 pixels as says its size.
    fn png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
        png
    }

    fn picture() -> Item {
        use base64::Engine as _;
        let media = mensor_mind::Media {
            media_type: "image/png".into(),
            width: 2,
            height: 1,
            data: base64::engine::general_purpose::STANDARD.encode(png()),
        };
        Item::Outcome {
            tool_use: "tu_1".into(),
            call: Some(4),
            outcome: Outcome::Shown {
                output: json!({"app": "settings"}),
                media: vec![Image::of(media).unwrap()],
            },
        }
    }

    #[test]
    fn a_history_describes_each_image_and_never_carries_its_data() {
        let items = [Item::Paused { reason: "x".into() }, picture()];
        let written = serde_json::to_value(History::from(3, &items)).unwrap();
        let mut stored = serde_json::to_value(&items[1]).unwrap();
        let Item::Outcome {
            outcome: Outcome::Shown { media, .. },
            ..
        } = &items[1]
        else {
            unreachable!()
        };
        let data = media[0].media.data.clone();
        stored["outcome"]["shown"]["media"] = json!([{
            "mediaType": "image/png",
            "width": 2,
            "height": 1,
            "bytes": 33,
            "sha256": media[0].sha256,
        }]);
        assert_eq!(written["items"][1], stored);
        assert_eq!(media[0].sha256.len(), 64);
        assert_eq!(
            written["items"][0],
            serde_json::to_value(&items[0]).unwrap()
        );
        assert!(!serde_json::to_string(&written).unwrap().contains(&data));
        // An event is written the same way.
        assert_eq!(serde_json::to_value(Listed(&items[1])).unwrap(), stored);
    }

    #[test]
    fn an_image_is_served_by_where_its_outcome_is_and_its_place_in_it() {
        let item = picture();
        let served = image(Some(&item), (7, 0), None).unwrap();
        assert_eq!(
            (served.media_type.as_str(), served.bytes),
            ("image/png", Some(png()))
        );
        assert!(served.etag.len() == 66 && served.etag.starts_with('"'));
        // A cache that holds it is told it still may, by its digest.
        for tags in [
            served.etag.clone(),
            format!("W/{}", served.etag),
            format!("\"other\", {}", served.etag),
            "*".into(),
        ] {
            let again = image(Some(&item), (7, 0), Some(&tags)).unwrap();
            assert_eq!(again.bytes, None, "{tags}");
        }
        let other = image(Some(&item), (7, 0), Some("\"other\"")).unwrap();
        assert_eq!(other.bytes, Some(png()));
        // What a store holds broken is a fault of the host's, never an
        // empty image.
        let mut broken = item.clone();
        if let Item::Outcome {
            outcome: Outcome::Shown { media, .. },
            ..
        } = &mut broken
        {
            media[0].media.data = "YR==".into();
        }
        assert_eq!(image(Some(&broken), (7, 0), None).unwrap_err().status, 500);
        assert_eq!(image(Some(&item), (7, 1), None).unwrap_err().status, 404);
        let paused = Item::Paused { reason: "x".into() };
        assert_eq!(image(Some(&paused), (7, 0), None).unwrap_err().status, 404);
        assert_eq!(image(None, (7, 0), None).unwrap_err().status, 404);
    }

    #[test]
    fn an_images_place_is_written_one_way() {
        assert_eq!(media_place("12", "0"), Ok((12, 0)));
        assert_eq!(media_place("0", "3"), Ok((0, 3)));
        for (at, index) in [
            ("012", "0"),
            ("+12", "0"),
            ("12", "00"),
            ("", "0"),
            ("12", "x"),
            ("1 2", "0"),
            ("18446744073709551616", "0"),
        ] {
            let refused = media_place(at, index).unwrap_err();
            assert_eq!(refused.status, 400, "{at}/{index}");
        }
    }

    #[test]
    fn a_history_says_where_to_read_on_from() {
        let items = [Item::Paused {
            reason: "forked".into(),
        }];
        let history = History::from(7, &items);
        assert_eq!(
            serde_json::to_value(history).unwrap(),
            json!({"items": [{"type": "paused", "reason": "forked"}], "next": 8})
        );
        assert_eq!(History::from(9, &[]).next, 9);
    }

    #[test]
    fn a_mind_is_made_with_settings_and_maybe_from_another() {
        let body: MakeBody = serde_json::from_value(json!({
            "model": "claude-haiku-5-5", "system": "Play.",
            "from": {"mind": "k", "at": 41, "hand": "vm"},
        }))
        .unwrap();
        assert_eq!(body.settings().model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(body.settings().effort, None);
        let from = body.from.unwrap();
        assert_eq!(
            (from.mind.as_str(), from.at, from.hand.as_str()),
            ("k", 41, "vm")
        );
        let plain: MakeBody = serde_json::from_value(json!({})).unwrap();
        assert_eq!(plain.settings(), MindSettings::default());
        let trimming: MakeBody =
            serde_json::from_value(json!({"trim": {"keep": 2, "at": 60000}})).unwrap();
        assert_eq!(
            trimming.settings().trim,
            Some(Trim {
                keep: 2,
                at: Some(60_000)
            })
        );
        assert!(serde_json::from_value::<MakeBody>(json!({"trim": {"at": 60000}})).is_err());
        assert!(
            serde_json::from_value::<MakeBody>(json!({"trim": {"keep": 2, "after": 1}})).is_err()
        );
        // A word misspelt is refused, not left out.
        assert!(serde_json::from_value::<MakeBody>(json!({"modle": "x"})).is_err());
        assert!(
            serde_json::from_value::<MakeBody>(json!({"from": {"mind": "k", "at": 1}})).is_err()
        );
        assert_eq!((Made::Made.status(), Made::Existing.status()), (201, 200));

        let made = MindStatus {
            mind: MindRecord {
                name: Name::new("r2").unwrap(),
                origin: Origin::From {
                    from: MadeFrom {
                        mind: Name::new("k").unwrap(),
                        at: 41,
                        hand: Name::new("vm").unwrap(),
                    },
                },
                settings: std::sync::Arc::new(MindSettings {
                    model: Some("claude-haiku-5-5".into()),
                    ..MindSettings::default()
                }),
            },
            state: State::Ended,
            hands: Vec::new(),
            waiting: Vec::new(),
            watching: Vec::new(),
            background: Vec::new(),
            held: 0,
            length: 44,
            report: None,
            retrying: None,
            switched: None,
        };
        assert_eq!(
            serde_json::to_value(&made).unwrap(),
            json!({"name": "r2", "origin": "from", "from": {"mind": "k", "at": 41, "hand": "vm"},
                   "model": "claude-haiku-5-5", "state": "ended", "hands": [], "waiting": [],
                   "watching": [], "background": [], "held": 0, "length": 44})
        );
        // A switched mind says what it was made with, and what it asks now.
        let switched = MindStatus {
            switched: Some(Switch {
                model: "openai-codex/gpt-6.1-terra".into(),
                effort: Some("high".into()),
            }),
            ..made
        };
        let written = serde_json::to_value(switched).unwrap();
        assert_eq!(written["model"], "claude-haiku-5-5");
        assert_eq!(
            written["switched"],
            json!({"model": "openai-codex/gpt-6.1-terra", "effort": "high"})
        );
    }

    #[test]
    fn a_cursor_is_read_from_the_query() {
        assert_eq!(after(None), Ok(0));
        assert_eq!(after(Some("x=1")), Ok(0));
        assert_eq!(after(Some("x=1&after=42")), Ok(42));
        assert_eq!(after(Some("after=-1")).unwrap_err().status, 400);
    }

    #[test]
    fn a_switch_names_a_model_and_may_name_an_effort() {
        let body: SwitchBody =
            serde_json::from_value(json!({"model": "openai-codex/gpt-6.2-sol", "effort": "high"}))
                .unwrap();
        assert_eq!(
            (body.model.as_str(), body.effort.as_deref()),
            ("openai-codex/gpt-6.2-sol", Some("high"))
        );
        let plain: SwitchBody =
            serde_json::from_value(json!({"model": "claude-haiku-5-5"})).unwrap();
        assert_eq!(plain.effort, None);
        assert!(serde_json::from_value::<SwitchBody>(json!({"effort": "high"})).is_err());
        assert!(serde_json::from_value::<SwitchBody>(json!({"modle": "x"})).is_err());
        let misspelt = json!({"model": "x", "efort": "high"});
        assert!(serde_json::from_value::<SwitchBody>(misspelt).is_err());
    }

    #[test]
    fn a_prompt_may_carry_a_key() {
        let keyed: PromptBody = serde_json::from_value(json!({"key": "k", "text": "hi"})).unwrap();
        assert_eq!(keyed.key.as_deref(), Some("k"));
        let plain: PromptBody = serde_json::from_value(json!({"text": "hi"})).unwrap();
        assert_eq!(plain.key, None);
        assert!(serde_json::from_value::<PromptBody>(json!({"key": "k"})).is_err());
        let misspelt = json!({"text": "hi", "kye": "k"});
        assert!(serde_json::from_value::<PromptBody>(misspelt).is_err());
        let trim: TrimBody = serde_json::from_value(json!({"keep": 3})).unwrap();
        assert_eq!(trim.keep, Some(3));
        let trim: TrimBody = serde_json::from_value(json!({})).unwrap();
        assert_eq!(trim.keep, None);
        let released: ReleaseBody = serde_json::from_value(json!({"hand": "a1"})).unwrap();
        assert_eq!(released.hand.as_str(), "a1");
        let misspelt = json!({"hand": "a1", "why": "done"});
        assert!(serde_json::from_value::<ReleaseBody>(misspelt).is_err());
    }
}
