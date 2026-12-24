//! A mind's history items: the kinds a turn turns on, read as they come, any other kept by its name; and each as a
//! line a caller reads.

use serde::Deserialize;
use serde_json::Value;

/// One item of a history, at its index.
#[derive(Debug)]
pub struct Entry {
    /// Its index in the history.
    pub index: u64,
    /// Its `type`, as the host names it.
    pub kind: String,
    /// What it holds, when it is a kind this harness reads.
    pub item: Item,
}

/// The kinds of item this harness reads. Any other, or one it cannot read, is `Other`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(
    missing_docs,
    reason = "the items and their fields are mensor's own, as its API names them"
)]
pub enum Item {
    Prompt {
        key: Option<String>,
        text: String,
        from: Option<String>,
    },
    Step {
        seen: u64,
        content: Vec<Block>,
        #[serde(default)]
        stop: String,
    },
    Call {
        hand: String,
        capability: String,
        operation: String,
        input: Value,
        #[serde(default)]
        background: bool,
    },
    Returned {
        call: u64,
        hand: String,
        outcome: Value,
        quiet: Option<String>,
        #[serde(default)]
        woke: bool,
    },
    Outcome {
        outcome: Value,
    },
    Paused {
        reason: String,
    },
    Failed {
        error: String,
        seen: u64,
        #[serde(default, rename = "retryMs")]
        retry_ms: Option<u64>,
    },
    Ended {},
    #[serde(skip)]
    Other(Value),
}

/// One block of a step.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(missing_docs, reason = "a step's blocks as mensor's API names them")]
pub enum Block {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
    },
    #[serde(other)]
    Other,
}

impl Entry {
    /// The item at `index`, read from the host's JSON.
    pub fn new(index: u64, value: Value) -> Entry {
        let kind = value["type"].as_str().unwrap_or("item").to_owned();
        let item = match Item::deserialize(&value) {
            Ok(item) => item,
            Err(_) => Item::Other(value),
        };
        Entry { index, kind, item }
    }

    /// What a step says, its text blocks joined; nothing for any other item.
    pub fn said(&self) -> String {
        let Item::Step { content, .. } = &self.item else {
            return String::new();
        };
        let said: Vec<&str> = content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        plain(&said.join("\n"))
    }

    /// Why a step is not all its model had to say, if it is not.
    pub fn cut_off(&self) -> Option<&'static str> {
        let Item::Step { stop, .. } = &self.item else {
            return None;
        };
        match stop.as_str() {
            "max_tokens" => Some("its reply was cut off, too long for its model"),
            "refusal" => Some("its model declined to go on"),
            _ => None,
        }
    }

    /// The tools a step asks for.
    pub fn uses(&self) -> Vec<&str> {
        let Item::Step { content, .. } = &self.item else {
            return Vec::new();
        };
        content
            .iter()
            .filter_map(|b| match b {
                Block::ToolUse { name } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The item in a few words: what kind, and for a call what it asks.
    pub fn short(&self) -> String {
        match &self.item {
            Item::Call {
                hand,
                capability,
                operation,
                ..
            } => line_of(&format!("call to {hand}: {capability}.{operation}"), 120),
            Item::Returned { call, hand, .. } => {
                line_of(&format!("call {call} on {hand} returned"), 120)
            }
            Item::Step { .. } if !self.uses().is_empty() => {
                line_of(&format!("step asking for {}", self.uses().join(", ")), 120)
            }
            _ => line_of(&self.kind, 60),
        }
    }

    /// One item, whole: what was said to the mind, what it said, the calls it made and how they ended, and the rest in
    /// a word or two. Its further lines are indented, so each item starts a line of its own.
    pub fn line(&self) -> String {
        let body = match &self.item {
            Item::Prompt {
                text,
                from: Some(from),
                ..
            } => format!("prompt from {from}: {text}"),
            Item::Prompt { text, .. } => format!("prompt: {text}"),
            Item::Step { .. } => {
                let (said, uses) = (self.said(), self.uses());
                let how = self
                    .cut_off()
                    .map_or_else(String::new, |why| format!(" ({why})"));
                match (said.is_empty(), uses.is_empty()) {
                    (_, true) => format!("said{how}: {said}"),
                    (true, false) => format!("asked for {}", uses.join(", ")),
                    (false, false) => {
                        format!("said{how}: {said}\nand asked for {}", uses.join(", "))
                    }
                }
            }
            Item::Call {
                hand,
                capability,
                operation,
                input,
                background,
            } => {
                let how = if *background {
                    " in the background"
                } else {
                    ""
                };
                format!("call{how} to {hand}: {capability}.{operation} {input}")
            }
            Item::Returned {
                call,
                hand,
                outcome,
                quiet,
                ..
            } => {
                let quiet = quiet
                    .as_ref()
                    .map_or_else(String::new, |why| format!(" ({})", why.replace('_', " ")));
                format!(
                    "call {call} on {hand} returned{quiet}: {}",
                    outcome_of(outcome)
                )
            }
            Item::Outcome { outcome } => format!("outcome: {}", outcome_of(outcome)),
            Item::Paused { reason, .. } => format!("paused: {reason}"),
            Item::Failed {
                error,
                retry_ms: Some(ms),
                ..
            } => format!("failed, asks again in {}s: {error}", ms.div_ceil(1000)),
            Item::Failed { error, .. } => format!("failed: {error}"),
            Item::Other(value) => match self.kind.as_str() {
                "attached" | "cloned" => format!("{}: {}", self.kind, text(value, "hand")),
                "released" => format!(
                    "released {}: {}",
                    text(value, "hand"),
                    text(value, "reason")
                ),
                "forked" => format!("forked: {}", value["children"]),
                "parted" => format!("parted from {}", text(value, "parent")),
                "branched" => format!("branched from {} at {}", text(value, "from"), value["at"]),
                kind => kind.to_owned(),
            },
            Item::Ended {} => self.kind.clone(),
        };
        format!("#{} {}", self.index, plain(&body).replace('\n', "\n  "))
    }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

/// How a call ended, in a few words: its output, an error, images shown, or why it did not run.
fn outcome_of(outcome: &Value) -> String {
    let Some((how, what)) = outcome.as_object().and_then(|o| o.iter().next()) else {
        return outcome.as_str().unwrap_or("?").to_owned();
    };
    match (how.as_str(), what) {
        ("output", Value::String(s)) => s.clone(),
        ("output", v) => v.to_string(),
        ("shown", v) => {
            let images = v["media"].as_array().map_or(0, Vec::len);
            format!("{} with {images} image(s)", v["output"])
        }
        (how, Value::String(why)) => format!("{}: {why}", how.replace('_', " ")),
        (how, v) => format!("{}: {v}", how.replace('_', " ")),
    }
}

/// `text` with every line break a `\n` and no other control character but a tab, so that none of it can pass for a line
/// of the harness's own.
fn plain(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(c),
            '\r' | '\x0b' | '\x0c' | '\u{85}' | '\u{2028}' | '\u{2029}' => Some('\n'),
            c => (!c.is_control()).then_some(c),
        })
        .collect()
}

/// `text` as one printable line of at most `max` characters: control characters and line breaks become spaces.
pub fn line_of(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    clip(flat.trim(), max)
}

/// `text` cut to `max` characters, with how many were left out.
pub fn clip(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}… [{} more]", count - max)
}
