//! What a thread's messages tell beside its answer: who sent a prompt, what the agent did and made, and its status line.
//! Amp documents a block's type, its text and a sentence in place of it, and may change the rest. What is not there, or
//! not as expected, is left out.

use harness_kit::reply::clip;
use serde::Serialize;
use serde_json::Value;

/// The most bytes of a step's input or result, and of a name.
const CUT: usize = 300;
/// The most things made that are told of: the last ones.
const MADE: usize = 20;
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

/// A picture, a file or an artifact that the agent made or looked at.
#[derive(Debug, Serialize)]
pub(crate) struct Made {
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
    #[serde(skip_serializing_if = "String::is_empty")]
    status_line: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    made: Vec<Made>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    steps: Vec<Step>,
}

impl Story {
    /// Reads `messages`; what was made has its address at `origin`.
    pub(crate) fn of(messages: &[Value], origin: &str) -> Story {
        let mut story = Story::default();
        // The calls with no result yet: the id of each, and its place among the steps.
        let mut open = Vec::new();
        for block in messages.iter().flat_map(blocks) {
            match block["type"].as_str().unwrap_or_default() {
                "text" | "thinking" => {}
                "tool_use" if block["name"] == "set_thread_status" => {
                    story.status_line = cut(&block["input"]["status"]);
                }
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
                    made(&mut story.made, &run["result"], origin);
                    if let Some((_, at)) = open.iter().find(|(id, _)| **id == block["toolUseID"]) {
                        let step = &mut story.steps[*at];
                        step.state = cut(&run["status"]);
                        step.exit = run["result"]["exitCode"].as_i64();
                        let told = [&run["error"]["message"], &run["result"]["output"]];
                        let told = told.into_iter().find(|said| said.is_string());
                        step.result = end(&plain(told.unwrap_or(&run["result"])));
                    }
                }
                other => story.steps.push(Step {
                    tool: clip(other, CUT).to_owned(),
                    result: cut(&block["fallbackText"]),
                    ..Step::default()
                }),
            }
        }
        story.made.drain(..story.made.len().saturating_sub(MADE));
        story
    }

    /// Keeps the last `steps`.
    pub(crate) fn keep(&mut self, steps: u64) {
        let steps = usize::try_from(steps).unwrap_or(usize::MAX);
        self.steps.drain(..self.steps.len().saturating_sub(steps));
    }

    /// A line for each thing told.
    pub(crate) fn view(&self) -> String {
        let status =
            (!self.status_line.is_empty()).then(|| format!("status: {}", self.status_line));
        let made = (self.made.iter()).map(|m| format!("{}: {} {}", m.kind, m.name, m.url));
        let steps = self.steps.iter().map(|s| {
            let exit = (s.exit).map_or(String::new(), |code| format!(", exit {code}"));
            format!(
                "step: {} {} [{}{exit}] {}",
                s.tool, s.input, s.state, s.result
            )
        });
        let lines = status.into_iter().chain(made).chain(steps);
        // What a thread says stays on its line.
        let line = |text: String| text.split_whitespace().collect::<Vec<_>>().join(" ") + "\n";
        lines.map(line).collect()
    }
}

/// Who sent `prompt`, which this session did not: a thread's id, `person`, `schedule`, or `other`. Amp says so of a
/// person; for the rest it only words the prompt so.
pub(crate) fn sender(prompt: &Value) -> String {
    let text = |hidden: bool| {
        let shown = move |b: &&Value| (b["hidden"] == true) == hidden;
        (blocks(prompt).filter(shown)).filter_map(|b| b["text"].as_str())
    };
    let thread = text(true).find_map(|t| t.split_once("sent by Amp thread `")?.1.split_once('`'));
    if let Some((id, _)) = thread {
        return clip(id, CUT).to_owned();
    }
    if prompt["authorUserID"].is_string() {
        return "person".to_owned();
    }
    let scheduled = text(false).any(|t| t.starts_with("Scheduled run of schedule "));
    if scheduled { "schedule" } else { "other" }.to_owned()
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
fn made(all: &mut Vec<Made>, value: &Value, origin: &str) {
    let url = |name: &str| {
        let url = value[name].as_str()?.split('#').next()?;
        (url.strip_prefix(origin)?.starts_with('/')).then(|| url.to_owned())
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
            all.push(Made {
                kind,
                name,
                url,
                bytes,
            });
        }
        (None, Value::Array(items)) => items.iter().for_each(|item| made(all, item, origin)),
        (None, Value::Object(items)) => items.values().for_each(|item| made(all, item, origin)),
        _ => {}
    }
}
