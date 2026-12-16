//! A mind's history items: the kinds a turn turns on, read as they come, any other kept by its name; and each as a
//! line a caller reads.

use serde::Deserialize;
use serde_json::Value;

/// The most characters one item's line holds.
const LINE: usize = 2000;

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
#[allow(missing_docs)]
pub enum Item {
    Prompt {
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        from: Option<String>,
    },
    Step {
        #[serde(default)]
        seen: u64,
        #[serde(default)]
        content: Vec<Block>,
    },
    Call {
        #[serde(default)]
        hand: String,
        #[serde(default)]
        capability: String,
        #[serde(default)]
        operation: String,
        #[serde(default)]
        input: Value,
    },
    Outcome {
        #[serde(default)]
        outcome: Value,
    },
    /// What a mind waited on came back to it: like a prompt, it starts a turn.
    Returned {},
    Paused {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        seen: Option<u64>,
    },
    Failed {
        #[serde(default)]
        error: String,
        #[serde(default)]
        seen: Option<u64>,
    },
    Ended {},
    #[serde(skip)]
    Other(Value),
}

/// One block of a step.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Block {
    Text {
        #[serde(default)]
        text: String,
    },
    ToolUse {
        #[serde(default)]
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
        content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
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
            Item::Step { .. } if !self.uses().is_empty() => {
                line_of(&format!("step asking for {}", self.uses().join(", ")), 120)
            }
            _ => line_of(&self.kind, 60),
        }
    }

    /// One line: what was said to the mind, what it said, the calls it made and how they ended, and the rest in a
    /// word or two.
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
                match (said.is_empty(), uses.is_empty()) {
                    (_, true) => format!("said: {said}"),
                    (true, false) => format!("asked for {}", uses.join(", ")),
                    (false, false) => format!("said: {said}\n  and asked for {}", uses.join(", ")),
                }
            }
            Item::Call {
                hand,
                capability,
                operation,
                input,
            } => format!("call to {hand}: {capability}.{operation} {input}"),
            Item::Outcome { outcome } => format!("outcome: {}", outcome_of(outcome)),
            Item::Paused { reason, .. } => format!("paused: {reason}"),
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
            Item::Returned {} | Item::Ended {} => self.kind.clone(),
        };
        format!("#{} {}", self.index, clip(&body, LINE))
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
