use std::collections::BTreeMap;

use mensor_protocol::{CallId, CapabilityDecl, MAX_MEDIA, Media, Name, Reply};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One entry in a mind's history.
///
/// The history only grows. An item's position in it is its index, which is
/// also the cursor a reader resumes from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Item {
    /// Something said to the mind.
    Prompt {
        /// The caller's key. A prompt under a key the history already holds
        /// is that prompt, not a new one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        /// What was said.
        text: String,
        /// The mind that said it: this mind's parent or one of its
        /// children. A prompt from anyone else has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Name>,
    },
    /// One reply from the model.
    Step {
        /// How many items the history held when the model was asked. A prompt
        /// at or past this index arrived too late for this step, and joins
        /// the next.
        seen: u64,
        /// What the model said and asked for.
        content: Vec<Block>,
        /// Why the model stopped.
        stop: Stop,
        /// What the step cost.
        usage: Usage,
        /// The model that answered, when the API named it: a request one
        /// model declined may be answered by another.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// What the model was asked under: a fingerprint of the model, the
        /// system prompt and the tools. The step's reasoning goes back to
        /// the model only under the same.
        under: String,
        /// Each name the mind's own tools had, and whether the model was
        /// shown it. A use of one shown means that tool or nothing, and of
        /// any other name a hand's, named as it was then, whatever a later
        /// mensor or host calls its own tools. A step stored before steps
        /// recorded them has none: a use of a name that means one of the
        /// mind's own tools now and could mean a hand's operation does not
        /// run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        own: Option<BTreeMap<String, bool>>,
    },
    /// A call to a hand, stored before it is sent.
    Call {
        /// The call's id, as the hand knows it.
        id: CallId,
        /// The hand it is for.
        hand: Name,
        /// The model's tool use this call carries out.
        tool_use: String,
        /// The capability asked.
        capability: String,
        /// The operation of that capability.
        operation: String,
        /// The operation's input, without the `hand` the model named.
        input: Value,
        /// Whether it runs in the background: the model's tool use ended
        /// when it was sent, and how it ends is an [`Item::Returned`].
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
    /// How a call in the background ended: told as a prompt is, and waking a
    /// mind at rest unless `quiet`.
    Returned {
        /// The call.
        call: CallId,
        /// The hand it ran on.
        hand: Name,
        /// What happened, as the hand said it, less the data of its images.
        outcome: Outcome,
        /// Why it wakes nothing, when it does not.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quiet: Option<Quiet>,
        /// Whether it woke the mind from rest: one that joins a turn, or that
        /// a pause or a failure holds, wakes nothing, and spends none of
        /// [`Settings::max_wakes`](crate::Settings::max_wakes).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        woke: bool,
    },
    /// How one of the model's tool uses ended.
    Outcome {
        /// The tool use this answers.
        tool_use: String,
        /// The call that carried it out, when one was made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<CallId>,
        /// What happened.
        outcome: Outcome,
    },
    /// A hand said hello as a process, or with capabilities, the mind had
    /// not recorded: a new hand, one that restarted, or one that can now do
    /// something else.
    Attached {
        /// The hand.
        hand: Name,
        /// That process's boot.
        boot: String,
        /// What it can do.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<CapabilityDecl>,
    },
    /// A clone of a hand was made into this mind. It is the mind's hand
    /// from now on, able to do what its original could, and joins when it
    /// says hello.
    Cloned {
        /// The clone.
        hand: Name,
        /// The hand it is a clone of.
        from: Name,
    },
    /// A hand is no longer the mind's. Its calls are settled, and it is
    /// refused if it says hello again.
    Released {
        /// The hand.
        hand: Name,
        /// Why, as the model is told it.
        reason: String,
    },
    /// This mind forked: the children its fork made, or may have made
    /// when the clone's outcome is unknown, and how many more minds it may
    /// fork.
    Forked {
        /// The children, in the order of the fork's prompts.
        children: Vec<Name>,
        /// How many more minds this mind may fork, or none for no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<u64>,
    },
    /// This mind was forked or spawned from `parent`: in a fork's child,
    /// which shares its parent's history, the first item of its own after
    /// the outcome of the fork that made it; in a spawn's, the first item
    /// of all.
    Parted {
        /// The mind it was forked from.
        parent: Name,
        /// How many minds it may fork, or none for no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<u64>,
        /// In a spawn's child, which shares none of its parent's history,
        /// the id of the call that cloned its hand: its own calls are
        /// numbered above it, as a fork's child's are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_call: Option<CallId>,
        /// In a spawn's child, its own name: what the window tells it
        /// names both minds, so a mind that shares this history later
        /// reads it as true too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<Name>,
    },
    /// This mind was made from the first `at` items of `from`'s history:
    /// the first item of its own after the hands it did not keep were let
    /// go. It is no kin of `from`, and starts with no parent, no children
    /// and a fork budget of its own.
    Branched {
        /// The mind whose items it shares.
        from: Name,
        /// How many of them.
        at: u64,
        /// How many minds it may fork, or none for no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<u64>,
        /// The highest id of a call `from` had made when this mind was
        /// made. This mind's own calls are numbered above it.
        last_call: CallId,
    },
    /// The mind ended: it let every hand go, asks its model no more, and
    /// takes no prompt, and every child it forked or spawned ends with it.
    /// Its history stays, for the minds made from it.
    Ended,
    /// The mind stopped without asking its model, and waits for a prompt.
    Paused {
        /// Why.
        reason: String,
    },
    /// The model could not be asked, and the mind waits for a prompt: one
    /// the request that failed did not see, even one stored before this.
    /// Or, when the failure may pass, it waits `retry_ms` and asks again.
    Failed {
        /// What went wrong.
        error: String,
        /// The `seen` of the request that failed: a prompt stored from there
        /// on was not in it, as one that came while a summary was written,
        /// and the mind asks once more for it.
        seen: u64,
        /// How many milliseconds the mind waits before it asks again, by
        /// itself, when the failure may pass: the model was busy or could
        /// not be reached, and [`Settings::max_retries`] allowed another.
        /// None when it waits for a prompt.
        ///
        /// [`Settings::max_retries`]: crate::Settings::max_retries
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_ms: Option<u64>,
    },
    /// A repeated visual exchange ended tool use for the current turn.
    Stalled {
        /// The instruction shown to the model for its final visible answer.
        text: String,
    },
    /// Older results were left out to keep requests short: from here on,
    /// each result of an outcome before `before` is shown to the model as
    /// a one-line note. The steps, and what the model said in them, stay.
    Trimmed {
        /// The index of the first outcome whose result is still shown.
        before: u64,
    },
    /// Older images were left out to keep requests short: from here on,
    /// each image of an outcome before `before` is shown to the model as a
    /// one-line note, and the rest of its result as it was.
    ImagesTrimmed {
        /// The index of the first outcome whose images are still shown.
        before: u64,
    },
    /// The mind asks another model from here on: every request after this
    /// item, a summary's included, goes to that model at that effort. A
    /// fork's children, and a mind made from this history after it, ask it
    /// too, unless made with a model of their own.
    Switched(Switch),
    /// The conversation so far, as the model summed it up once it had grown
    /// past what the mind lets one request hold. The model is shown this in
    /// place of everything the steps before it had seen.
    ///
    /// A summary is also where a mind can start from: it carries what a
    /// mind needs of the history before it, so a mind holds, and a host
    /// loads, only the items from the index it names.
    Summary {
        /// The summary.
        text: String,
        /// What writing it cost.
        usage: Usage,
        /// The model that wrote it, when the API named it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The index a mind starts from: that of the first item the steps
        /// before the summary had not seen.
        from: u64,
        /// Every hand the history had recorded, released ones included.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        hands: BTreeMap<Name, HandRecord>,
        /// The id of the last call the history holds, or 0.
        last_call: CallId,
        /// How many more minds the mind may fork, or none for no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forks_left: Option<u64>,
        /// The mind this one was forked from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<Name>,
        /// Every mind this one's forks made.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<Name>,
        /// The model the mind asks, when a switch before the summary
        /// changed it from the one it was made with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        switched: Option<Switch>,
        /// The calls running in the background where the mind starts from,
        /// oldest first: those that returned after it are told as they ended.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        background: Vec<Background>,
        /// How much of the background wake budget was used since the owner last wrote.
        #[serde(default, skip_serializing_if = "is_zero")]
        woke: usize,
    },
}

/// Why a return from the background wakes nothing. The model is told it at its
/// next turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quiet {
    /// The mind let it go: an interrupt, a release, a `cancel`, a prompt from
    /// outside before its hand read it, or a mind made from this one.
    LetGo,
    /// It ended after a visual stop or the wake limit, and
    /// waits for the owner's next prompt.
    Held,
}

/// A call running in the background.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    /// The call's id, as the hand knows it.
    pub call: CallId,
    /// The hand it runs on.
    pub hand: Name,
    /// The capability asked.
    pub capability: String,
    /// The operation of that capability.
    pub operation: String,
    /// The operation's input.
    pub input: Value,
}

/// A model a mind was switched to, and how hard it works: see
/// [`Item::Switched`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switch {
    /// The model, as a mind is made with it.
    pub model: String,
    /// How hard it works, in its API's words; without one, as hard as its
    /// API works by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// What a history records of one hand.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandRecord {
    /// The hand process last recorded.
    pub boot: String,
    /// What it can do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityDecl>,
    /// Whether the mind released it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
    /// Whether the mind made it with `clone_hand`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloned: bool,
}

impl Item {
    /// This item without the data of any image it carries, each image's
    /// type, size and digest kept: what a history page or an event needs,
    /// copied without copying the images.
    #[must_use]
    pub fn without_image_data(&self) -> Self {
        let Self::Outcome {
            tool_use,
            call,
            outcome: Outcome::Shown { output, media },
        } = self
        else {
            return self.clone();
        };
        Self::Outcome {
            tool_use: tool_use.clone(),
            call: *call,
            outcome: Outcome::Shown {
                output: output.clone(),
                media: media.iter().map(Image::without_data).collect(),
            },
        }
    }

    /// Lets go of the data of any image this item carries, as
    /// [`without_image_data`](Self::without_image_data) leaves it out.
    pub fn shed_image_data(&mut self) {
        if let Self::Outcome {
            outcome: Outcome::Shown { media, .. },
            ..
        } = self
        {
            for image in media {
                image.media.data = String::new();
            }
        }
    }

    /// Whether this item is an outcome with images.
    pub fn has_images(&self) -> bool {
        matches!(
            self,
            Self::Outcome {
                outcome: Outcome::Shown { .. },
                ..
            }
        )
    }

    /// The item's type, as it is written: `prompt`, `step` and so on.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Prompt { .. } => "prompt",
            Self::Step { .. } => "step",
            Self::Call { .. } => "call",
            Self::Returned { .. } => "returned",
            Self::Outcome { .. } => "outcome",
            Self::Attached { .. } => "attached",
            Self::Cloned { .. } => "cloned",
            Self::Released { .. } => "released",
            Self::Forked { .. } => "forked",
            Self::Parted { .. } => "parted",
            Self::Branched { .. } => "branched",
            Self::Ended => "ended",
            Self::Paused { .. } => "paused",
            Self::Failed { .. } => "failed",
            Self::Stalled { .. } => "stalled",
            Self::Trimmed { .. } => "trimmed",
            Self::ImagesTrimmed { .. } => "images_trimmed",
            Self::Switched { .. } => "switched",
            Self::Summary { .. } => "summary",
        }
    }

    /// The key of a prompt that has one.
    pub fn key(&self) -> Option<&str> {
        match self {
            Self::Prompt { key, .. } => key.as_deref(),
            _ => None,
        }
    }
}

/// One part of a model's reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// Text.
    Text {
        /// The text.
        text: String,
    },
    /// A request to use a tool.
    ToolUse {
        /// The model's id for this use.
        id: String,
        /// The tool's name.
        name: String,
        /// The tool's input.
        input: Value,
    },
    /// A block the mind does not read, and hands back to the model exactly
    /// as it came: a model's signed reasoning, for one.
    Other {
        /// The block, as the model's provider wrote it.
        value: Value,
    },
}

/// Why a model stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// It finished what it had to say.
    EndTurn,
    /// It asked for tools.
    ToolUse,
    /// It ran out of output.
    MaxTokens,
    /// It declined.
    Refusal,
    /// Any other reason.
    Other,
}

/// How a tool use ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The hand ran it and returned this.
    Output(Value),
    /// The hand ran it and returned this, and these images with it.
    Shown {
        /// What it returned, as with [`Outcome::Output`].
        output: Value,
        /// The images.
        media: Vec<Image>,
    },
    /// The hand ran it, or tried to, and it failed.
    Error(String),
    /// Nothing ran it, for this reason.
    NotRun(String),
    /// The hand may have run it, but no result exists, for this reason.
    Unknown(String),
}

impl From<Reply> for Outcome {
    /// What a hand returned, as the history keeps it. A result with an
    /// image that is not valid, which no hand of mensor's sends, is an
    /// error that says what is wrong with it: a model refuses an image it
    /// cannot read, and every request after would carry it.
    fn from(reply: Reply) -> Self {
        match reply {
            Reply::Output(output) => Self::Output(output),
            Reply::Shown { media, .. } if media.len() > MAX_MEDIA => {
                Self::Error(format!("a result has more than {MAX_MEDIA} images"))
            }
            Reply::Shown { output, media } => match media.into_iter().map(Image::of).collect() {
                Ok(media) => Self::Shown { output, media },
                Err(problem) => Self::Error(problem),
            },
            Reply::Error(error) => Self::Error(error),
        }
    }
}

/// An image a result carries, as the history keeps it: the image, and how
/// many bytes it is and their SHA-256, worked out once as it arrives, so
/// that a history can say what it is without reading it again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    /// The image as the hand sent it. A mind leaves out of its own memory
    /// the data of an image its window no longer shows: its store keeps it.
    #[serde(flatten)]
    pub media: Media,
    /// How many bytes it is, decoded.
    pub bytes: u64,
    /// The SHA-256 of those bytes, in lowercase hex.
    pub sha256: String,
}

impl Image {
    /// This image without its data.
    #[must_use]
    pub fn without_data(&self) -> Self {
        Self {
            media: Media {
                media_type: self.media.media_type.clone(),
                width: self.media.width,
                height: self.media.height,
                data: String::new(),
            },
            bytes: self.bytes,
            sha256: self.sha256.clone(),
        }
    }

    /// `media`, with what its bytes are.
    ///
    /// # Errors
    ///
    /// What is wrong with `media`, if it is not a valid image.
    pub fn of(media: Media) -> Result<Self, String> {
        use sha2::Digest as _;
        use std::fmt::Write as _;
        let bytes = media.bytes()?;
        let sha256 =
            sha2::Sha256::digest(&bytes)
                .iter()
                .fold(String::with_capacity(64), |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                });
        Ok(Self {
            media,
            bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            sha256,
        })
    }
}

/// What one step cost: in tokens, each kind priced on its own, and in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Tokens neither read from nor written to the cache.
    pub input: u64,
    /// Tokens read from the cache.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read: u64,
    /// Tokens read and stored in the cache for later.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_written: u64,
    /// Tokens written.
    pub output: u64,
    /// Milliseconds from sending the request that was answered to the
    /// first of the reply in its streamed answer: when the model began to
    /// answer, reasoning included. Absent for an answer that did not
    /// stream, and where the host measures nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Milliseconds from sending the request that was answered to the end
    /// of its answer, so that less `firstTokenMs` is the time the model
    /// spent writing. Failed attempts before it are not counted. Absent
    /// where the host measures nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_ms: Option<u64>,
}

impl Usage {
    /// Every token the step read, cached or not.
    pub fn read(&self) -> u64 {
        self.input + self.cache_read + self.cache_written
    }
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn items_are_written_as_a_reader_expects() {
        let cases = [
            (
                Item::Prompt {
                    key: None,
                    text: "hi".into(),
                    from: None,
                },
                json!({"type": "prompt", "text": "hi"}),
            ),
            (
                Item::Prompt {
                    key: Some("m/3/tu_1".into()),
                    text: "and the tests?".into(),
                    from: Some(Name::new("m").unwrap()),
                },
                json!({"type": "prompt", "key": "m/3/tu_1", "text": "and the tests?", "from": "m"}),
            ),
            (
                Item::Call {
                    id: 3,
                    hand: Name::new("a1").unwrap(),
                    tool_use: "tu_1".into(),
                    capability: "commands".into(),
                    operation: "bash".into(),
                    input: json!({"command": "ls"}),
                    background: false,
                },
                json!({"type": "call", "id": 3, "hand": "a1", "toolUse": "tu_1", "capability": "commands",
                       "operation": "bash", "input": {"command": "ls"}}),
            ),
            (
                Item::Returned {
                    call: 4,
                    hand: Name::new("a1").unwrap(),
                    outcome: Outcome::Error("gone".into()),
                    quiet: Some(Quiet::LetGo),
                    woke: false,
                },
                json!({"type": "returned", "call": 4, "hand": "a1", "outcome": {"error": "gone"},
                       "quiet": "let_go"}),
            ),
            (
                Item::Outcome {
                    tool_use: "tu_1".into(),
                    call: Some(3),
                    outcome: Outcome::Unknown("the hand restarted".into()),
                },
                json!({"type": "outcome", "toolUse": "tu_1", "call": 3,
                       "outcome": {"unknown": "the hand restarted"}}),
            ),
            (
                Item::Step {
                    seen: 1,
                    content: vec![Block::Text { text: "ok".into() }],
                    stop: Stop::EndTurn,
                    usage: Usage {
                        input: 10,
                        cache_read: 90,
                        cache_written: 5,
                        output: 2,
                        first_token_ms: Some(800),
                        took_ms: Some(2100),
                    },
                    model: Some("claude-sonnet-5-5".into()),
                    under: "0123456789abcdef".into(),
                    own: Some(BTreeMap::from([
                        ("spawn".into(), false),
                        ("wait".into(), true),
                    ])),
                },
                json!({"type": "step", "seen": 1, "content": [{"type": "text", "text": "ok"}],
                       "stop": "end_turn",
                       "usage": {"input": 10, "cacheRead": 90, "cacheWritten": 5, "output": 2,
                                 "firstTokenMs": 800, "tookMs": 2100},
                       "model": "claude-sonnet-5-5", "under": "0123456789abcdef",
                       "own": {"spawn": false, "wait": true}}),
            ),
            (
                Item::Stalled {
                    text: "No progress.".into(),
                },
                json!({"type": "stalled", "text": "No progress."}),
            ),
            (
                Item::Trimmed { before: 52 },
                json!({"type": "trimmed", "before": 52}),
            ),
            // A spawned child's parted says its name, and which call its own are numbered above.
            (
                Item::Parted {
                    parent: Name::new("m").unwrap(),
                    left: Some(31),
                    last_call: Some(44),
                    child: Some(Name::new("m.d3342iuj").unwrap()),
                },
                json!({"type": "parted", "parent": "m", "left": 31, "lastCall": 44,
                       "child": "m.d3342iuj"}),
            ),
        ];
        round_trip(cases);
    }

    #[test]
    fn what_a_mind_knows_of_itself_is_written_as_a_reader_expects() {
        let cases = [
            (
                Item::Summary {
                    text: "So far.".into(),
                    usage: Usage {
                        input: 10,
                        output: 2,
                        ..Usage::default()
                    },
                    model: None,
                    from: 4,
                    hands: BTreeMap::from([(
                        Name::new("a1").unwrap(),
                        HandRecord {
                            boot: "9f3c".into(),
                            capabilities: Vec::new(),
                            released: false,
                            cloned: false,
                        },
                    )]),
                    last_call: 3,
                    forks_left: Some(20),
                    parent: Some(Name::new("m").unwrap()),
                    children: vec![Name::new("m.d3342iuj").unwrap()],
                    switched: None,
                    background: Vec::new(),
                    woke: 2,
                },
                json!({"type": "summary", "text": "So far.", "usage": {"input": 10, "output": 2},
                       "from": 4, "hands": {"a1": {"boot": "9f3c"}}, "lastCall": 3, "forksLeft": 20,
                       "parent": "m", "children": ["m.d3342iuj"], "woke": 2}),
            ),
            (
                Item::Released {
                    hand: Name::new("b2").unwrap(),
                    reason: "it stayed with m".into(),
                },
                json!({"type": "released", "hand": "b2", "reason": "it stayed with m"}),
            ),
            (
                Item::Forked {
                    children: vec![Name::new("m.d3342iuj").unwrap()],
                    left: Some(31),
                },
                json!({"type": "forked", "children": ["m.d3342iuj"], "left": 31}),
            ),
            // A mind with no limit to its forks says nothing of one.
            (
                Item::Parted {
                    parent: Name::new("m").unwrap(),
                    left: None,
                    last_call: None,
                    child: None,
                },
                json!({"type": "parted", "parent": "m"}),
            ),
            (
                Item::Summary {
                    text: "So far.".into(),
                    usage: Usage::default(),
                    model: None,
                    from: 0,
                    hands: BTreeMap::new(),
                    last_call: 0,
                    forks_left: None,
                    parent: None,
                    children: Vec::new(),
                    switched: None,
                    background: Vec::new(),
                    woke: 0,
                },
                json!({"type": "summary", "text": "So far.", "usage": {"input": 0, "output": 0},
                       "from": 0, "lastCall": 0}),
            ),
            (
                Item::Branched {
                    from: Name::new("k").unwrap(),
                    at: 40,
                    left: Some(64),
                    last_call: 17,
                },
                json!({"type": "branched", "from": "k", "at": 40, "left": 64, "lastCall": 17}),
            ),
            (
                Item::Switched(Switch {
                    model: "openai-codex/gpt-6.1-terra".into(),
                    effort: Some("high".into()),
                }),
                json!({"type": "switched", "model": "openai-codex/gpt-6.1-terra", "effort": "high"}),
            ),
            (Item::Ended, json!({"type": "ended"})),
        ];
        round_trip(cases);
    }

    fn round_trip<const N: usize>(cases: [(Item, Value); N]) {
        for (item, written) in cases {
            assert_eq!(serde_json::to_value(&item).unwrap(), written);
            assert_eq!(written["type"], item.kind());
            assert_eq!(serde_json::from_value::<Item>(written).unwrap(), item);
        }
    }
}
