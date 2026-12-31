//! What a thread's messages tell beside its answer: who sent a prompt, what the agent did, and the files it handled.
//! Amp documents a block's type, its text and a sentence in place of it, and may change the rest. What is not there, or
//! not as expected, is left out.

use harness_kit::reply::clip;
use serde::Serialize;
use serde_json::Value;

/// The most bytes of a step's input or result, of a name and of an address.
const CUT: usize = 300;
/// How many files are told of, unless more steps are asked for: the last ones.
const FILES: u64 = 5;
/// The most steps a caller may ask for.
pub(crate) const STEPS: u64 = 50;

/// A tool call, or a block of a type not known here.
#[derive(Debug, Default, Serialize)]
pub(crate) struct Step {
    tool: String,
    input: String,
    /// `running` until it has a result, then in Amp's word: `done`, `error` or `cancelled`.
    state: String,
    result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<i64>,
}

/// A file or an artifact that the agent made or looked at.
#[derive(Debug, Serialize)]
pub(crate) struct File {
    /// An artifact's kind, or a file's media type.
    kind: String,
    name: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
}

/// What the messages tell, oldest first.
#[derive(Debug, Default, Serialize)]
pub struct Story {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<File>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    steps: Vec<Step>,
}

impl Story {
    /// Reads `messages`; the files are those at `origin`.
    pub(crate) fn of(messages: &[Value], origin: &str) -> Story {
        let mut story = Story::default();
        // The calls with no result yet: the id of each, and its place among the steps.
        let mut open = Vec::new();
        let all = messages
            .iter()
            .flat_map(|m| blocks(m).map(move |block| (&m["role"], block)));
        for (role, block) in all {
            match block["type"].as_str().unwrap_or_default() {
                "text" | "thinking" => {}
                "tool_use" => {
                    open.push((&block["id"], story.steps.len()));
                    story.steps.push(Step {
                        tool: cut(&block["name"]),
                        input: cut(&block["input"]),
                        state: "running".to_owned(),
                        ..Step::default()
                    });
                }
                "tool_result" => {
                    let run = &block["run"];
                    files(&mut story.files, &run["result"], origin);
                    if let Some((_, at)) = open.iter().find(|(id, _)| **id == block["toolUseID"]) {
                        let step = &mut story.steps[*at];
                        step.state = cut(&run["status"]);
                        step.exit = run["result"]["exitCode"].as_i64();
                        let told = [&run["error"]["message"], &run["result"]["output"]];
                        let told = told.into_iter().find(|said| said.is_string());
                        step.result = end(&plain(told.unwrap_or(&run["result"])));
                    }
                }
                other if role == "assistant" => story.steps.push(Step {
                    tool: clip(other, CUT).to_owned(),
                    result: cut(&block["fallbackText"]),
                    ..Step::default()
                }),
                _ => {}
            }
        }
        story
    }

    /// Keeps the last `steps`, and as many files, but a few in any case.
    pub(crate) fn keep(&mut self, steps: u64) {
        let past = |len: usize, most| len.saturating_sub(usize::try_from(most).unwrap_or(len));
        self.steps.drain(..past(self.steps.len(), steps));
        self.files.drain(..past(self.files.len(), steps.max(FILES)));
    }

    /// A line for each thing told.
    pub(crate) fn view(&self) -> String {
        let files = (self.files.iter()).map(|f| format!("{}: {} {}", f.kind, f.name, f.url));
        let steps = self.steps.iter().map(|s| {
            let exit = (s.exit).map_or(String::new(), |code| format!(", exit {code}"));
            format!(
                "step: {} {} [{}{exit}] {}",
                s.tool, s.input, s.state, s.result
            )
        });
        files.chain(steps).map(|text| line(&text) + "\n").collect()
    }
}

/// `text` on one line.
pub(crate) fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `id` has the form of a thread's.
pub(crate) fn is_thread(id: &str) -> bool {
    let id = id.strip_prefix("T-").unwrap_or_default();
    (1..=80).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Who sent `prompt`, which this session did not: `person`, a thread's id, `schedule`, or `other`. Amp says so of a
/// person; for the rest it only words the prompt so.
pub(crate) fn sender(prompt: &Value) -> String {
    if prompt["authorUserID"].is_string() {
        return "person".to_owned();
    }
    let mut who = "other";
    for block in blocks(prompt) {
        let text = block["text"].as_str().unwrap_or_default();
        let named = text
            .split_once("sent by Amp thread `")
            .and_then(|(_, rest)| rest.split_once('`'));
        match named {
            Some((id, _)) if block["hidden"] == true && is_thread(id) => return id.to_owned(),
            _ if text.starts_with("Scheduled run of schedule ") => who = "schedule",
            _ => {}
        }
    }
    who.to_owned()
}

fn blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message["content"].as_array().into_iter().flatten()
}

/// A text as it is, nothing for nothing, and all else as JSON.
fn plain(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    }
}

fn cut(value: &Value) -> String {
    clip(&plain(value), CUT).to_owned()
}

/// The end of `text`, where a program says what came of it.
fn end(text: &str) -> String {
    let from = text.ceil_char_boundary(text.len().saturating_sub(CUT));
    text[from..].to_owned()
}

/// Adds each artifact and file at `origin` that a tool's result holds. One named again takes the place of the first.
fn files(all: &mut Vec<File>, value: &Value, origin: &str) {
    let url = |name: &str| {
        // What follows the path may hold a token.
        let url = value[name].as_str()?.split(['?', '#']).next()?;
        (url.strip_prefix(origin)?.starts_with('/')).then(|| clip(url, CUT).to_owned())
    };
    let one = if value["artifact_id"].is_string() {
        let kind = value["kind"].as_str().or(Some("artifact"));
        (url("canonical_url").zip(kind)).map(|(url, kind)| (url, kind, cut(&value["title"])))
    } else {
        (url("url").zip(value["mimeType"].as_str())).map(|(url, media)| {
            let path = value["path"].as_str().or(value["savedPath"].as_str());
            let name = path.unwrap_or(&url).rsplit('/').next().unwrap_or_default();
            let name = clip(name, CUT).to_owned();
            (url, media, name)
        })
    };
    match (one, value) {
        (Some((url, kind, name)), _) => {
            all.retain(|other| other.url != url);
            let (kind, bytes) = (clip(kind, CUT).to_owned(), value["sizeBytes"].as_u64());
            all.push(File {
                kind,
                name,
                url,
                bytes,
            });
        }
        (None, Value::Array(items)) => items.iter().for_each(|item| files(all, item, origin)),
        (None, Value::Object(items)) => items.values().for_each(|item| files(all, item, origin)),
        _ => {}
    }
}
