//! A thread's messages: whether the agent has answered the last message sent, and the text of its answer. The API
//! keeps only `messageID`, `messageVersion` and `createdAt` stable, so the rest is read leniently: a message's `role`,
//! and its `content` as a string or as blocks whose `type` is `text` or `tool_use`.

use std::time::Instant;

use serde_json::Value;

use crate::api::{Api, Failure};
use crate::ledger::{self, Entry};

/// The most pages one read follows.
const PAGES: usize = 40;
/// The most follow-ups to one thread told from others' messages by their ids.
const SENDS: u32 = 1000;

/// What the final message establishes when Amp reports idle.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum End {
    /// No final message for the current turn yet.
    #[default]
    Pending,
    /// The assistant gave a final answer.
    Answered,
    /// The last message, or the last tool's result, was cancelled.
    Interrupted,
    /// An unfinished assistant block followed by an idle report.
    Incomplete,
}

/// What the messages since the last one sent say.
#[derive(Debug, Default)]
pub struct Tail {
    /// The end of the latest turn, only conclusive with a matching idle report.
    pub end: End,
    /// Last delivered send in transcript order, which may differ from POST order.
    pub after: Option<String>,
    /// A later prompt appeared outside this session.
    pub external: bool,
    /// Newest message time, to detect a state from an earlier turn.
    pub latest: Option<u64>,
    /// The text of the agent's last message after it with text.
    pub reply: String,
    /// The last tool the agent called after it, and its input.
    pub tool: String,
    /// The cursor of the page holding the last message sent, to start the next read there.
    pub cursor: Option<String>,
}

/// Reads `entry`'s thread from the page holding its last message sent; from the start if that page no longer holds
/// it. `None` if the thread does not hold it yet.
pub fn tail(
    api: &Api,
    entry: &Entry,
    reported: u64,
    until: Instant,
) -> Result<Option<Tail>, Failure> {
    let read = |cursor: Option<&str>| since(api, entry, cursor, until);
    let found = match read(entry.cursor.as_deref()) {
        Ok(None) | Err(Failure::Status(400, _)) if entry.cursor.is_some() => read(None)?,
        other => other?,
    };
    let Some((since, cursor)) = found else {
        return Ok(None);
    };
    // The message sent counts toward the newest time, never toward the reply.
    let after = if entry.pending.is_empty() {
        entry.after.clone()
    } else {
        since
            .first()
            .and_then(|m| m["messageID"].as_str())
            .map(str::to_owned)
    };
    let from = usize::from(after.is_some() || since.first().is_some_and(is_user));
    let answer = &since[from.min(since.len())..];
    // Amp also uses the user role for tool results. Only a new prompt starts another answer.
    let prompt = answer
        .iter()
        .rposition(|m| is_user(m) && !text(m).is_empty());
    // The anchor is the last of this session's delivered sends, even when delivery was reordered.
    let external = prompt.is_some();
    let answer = prompt.map_or(answer, |i| &answer[i + 1..]);
    let agent = || answer.iter().rev().filter(|m| m["role"] == "assistant");
    Ok(Some(Tail {
        // A note of Amp's own, as of a compaction, may follow the last answer.
        end: answer
            .iter()
            .rfind(|m| m["role"] != "info")
            .map_or(End::Pending, |m| end(m, reported)),
        after,
        external,
        latest: since.iter().filter_map(created_at).max(),
        reply: agent()
            .map(text)
            .find(|t| !t.trim().is_empty())
            .unwrap_or_default(),
        tool: agent().find_map(tool).unwrap_or_default(),
        cursor,
    }))
}

pub(crate) fn created_at(message: &Value) -> Option<u64> {
    message["createdAt"].as_str().and_then(crate::time::parse)
}

/// How a turn ends whose last message is `message`, with the state `reported` then. An interrupt can leave a message
/// marked cancelled, its text whole or not, a cancelled tool's result, which is a user message, or a block still
/// streaming. A report older than the message says nothing of it.
fn end(message: &Value, reported: u64) -> End {
    let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    let created = created_at(message);
    if created.is_some_and(|at| at > reported) {
        return End::Pending;
    }
    if is_user(message)
        && blocks
            .iter()
            .any(|b| b["type"] == "tool_result" && b["run"]["status"] == "cancelled")
    {
        return End::Interrupted;
    }
    if message["role"] != "assistant" {
        return End::Pending;
    }
    if message["stopReason"] == "cancelled" || message["state"]["type"] == "cancelled" {
        return End::Interrupted;
    }
    if blocks.iter().any(|b| b["blockState"] == "streaming") {
        return End::Incomplete;
    }
    if blocks.iter().any(|b| b["type"] == "tool_use") || text(message).trim().is_empty() {
        return End::Pending;
    }
    End::Answered
}

/// Messages since one sent, and the cursor of the page holding it.
type Found = (Vec<Value>, Option<String>);

/// Read from the last delivered send in transcript order. Keep the page cursor there only
/// once every outstanding ID is present. An earlier queue may appear after a later steer.
fn since(
    api: &Api,
    entry: &Entry,
    start: Option<&str>,
    until: Instant,
) -> Result<Option<Found>, Failure> {
    let mut cursor = start.map(str::to_owned);
    let mut held = None;
    let mut missing = entry.pending.clone();
    if missing.is_empty()
        && let Some(id) = &entry.after
    {
        missing.insert(id.clone());
    }
    let mut since = Vec::new();
    for _ in 0..PAGES {
        let page = api.messages(&entry.thread, cursor.as_deref(), until)?;
        for message in page.items {
            if let Some(id) = message["messageID"].as_str()
                && missing.remove(id)
                && missing.is_empty()
            {
                held.clone_from(&cursor);
            }
            if missing.is_empty() {
                since.push(message);
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(missing.is_empty().then_some((since, held))),
        }
    }
    Err(Failure::HistoryLimit)
}

/// What a thread whose ledger entry was lost has taken: the follow-ups this harness sent it, known by their ids.
#[derive(Debug, Default)]
pub struct Taken {
    /// How many follow-ups it took.
    pub sends: u32,
    /// The id of the last of them.
    pub after: Option<String>,
    /// When the last of them was sent, if the API says.
    pub sent: Option<u64>,
    /// The cursor of the page the last of them is on.
    pub cursor: Option<String>,
}

/// The follow-ups this harness sent `thread`, found among its messages.
pub fn taken(api: &Api, thread: &str, until: Instant) -> Result<Taken, Failure> {
    let mut taken = Taken::default();
    let mut cursor: Option<String> = None;
    for _ in 0..PAGES {
        let page = api.messages(thread, cursor.as_deref(), until)?;
        for message in page.items.iter().filter(|m| is_user(m)) {
            let Some(id) = message["messageID"].as_str().filter(|s| s.len() == 24) else {
                continue;
            };
            if Instant::now() >= until {
                return Err(Failure::Late);
            }
            let body = text(message);
            if !id.starts_with(&ledger::keyed_prefix(thread, &body)) {
                let Some(n) = (0..SENDS).find(|n| id == ledger::message_id(thread, *n, &body))
                else {
                    continue;
                };
                // POST order sets the next number. Delivery order determines the answer.
                taken.sends = taken.sends.max(n + 1);
            }
            taken.after = Some(id.to_owned());
            taken.sent = created_at(message);
            taken.cursor.clone_from(&cursor);
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(taken),
        }
    }
    Err(Failure::HistoryLimit)
}

fn is_user(message: &Value) -> bool {
    message["role"].as_str() == Some("user")
}

/// A message's text: its `content` if a string, else its text blocks joined.
pub fn text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"].as_str() == Some("text"))
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A message's last tool call: its name and input.
fn tool(message: &Value) -> Option<String> {
    let block = message["content"]
        .as_array()?
        .iter()
        .rfind(|b| b["type"].as_str() == Some("tool_use"))?;
    let name = block["name"].as_str().unwrap_or("a tool");
    Some(match &block["input"] {
        Value::Null => name.to_owned(),
        input => format!(
            "{name} {}",
            harness_kit::reply::clip(&input.to_string(), 500)
        ),
    })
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
        format!(
            "{start}\n[… {} characters cut …]\n{end}",
            total - head - tail
        ),
        true,
    )
}
