//! A thread's messages: whether the agent has answered the last message sent, and the text of its answer. The API
//! keeps only `messageID`, `messageVersion` and `createdAt` stable, so the rest is read leniently: a message's `role`,
//! and its `content` as a string or as blocks whose `type` is `text` or `tool_use`.

use std::time::Instant;

use serde_json::Value;

use crate::api::{Api, Failure};
use crate::ledger::{self, Entry};

/// The most pages one read follows.
pub(crate) const PAGES: usize = 40;

/// What the final message establishes when Amp reports idle.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum End {
    /// No final message for the current turn yet.
    #[default]
    Pending,
    /// The assistant gave a final answer.
    Answered,
    /// The last tool result was cancelled.
    Interrupted,
    /// An unfinished assistant block followed by an idle report.
    Incomplete,
}

/// What the messages since the last one sent say.
#[derive(Debug, Default)]
pub struct Tail {
    /// The end of the latest turn, only conclusive with a matching idle report.
    pub end: End,
    /// A later prompt appeared outside this session.
    pub external: bool,
    /// Newest message time, to detect a state from an earlier turn.
    pub latest: Option<u64>,
    /// In-process comparison of the last message across two reads.
    pub(crate) last: Option<u64>,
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
    let after = entry.after.as_deref();
    let read = |cursor: Option<&str>| since(api, &entry.thread, after, cursor, until);
    let found = match read(entry.cursor.as_deref()) {
        Ok(None) | Err(Failure::Status(400, _)) if entry.cursor.is_some() => read(None)?,
        other => other?,
    };
    let Some((since, cursor)) = found else {
        return Ok(None);
    };
    // Include the boundary in revision and time comparisons, but never in the reply.
    let from = usize::from(after.is_some() || since.first().is_some_and(is_user));
    let answer = &since[from.min(since.len())..];
    // Amp also uses the user role for tool results. Only a new prompt starts another answer.
    let prompt = answer
        .iter()
        .rposition(|m| is_user(m) && !text(m).is_empty());
    // A queued prompt can appear after a more recently sent steering message.
    let external = match prompt {
        Some(i) => !ours(entry, &answer[i], until)?,
        None => false,
    };
    let answer = prompt.map_or(answer, |i| &answer[i + 1..]);
    let agent = || answer.iter().rev().filter(|m| m["role"] == "assistant");
    Ok(Some(Tail {
        end: answer.last().map_or(End::Pending, |m| end(m, reported)),
        external,
        last: since.last().map(revision),
        latest: since.iter().filter_map(created_at).max(),
        reply: agent()
            .map(text)
            .find(|t| !t.trim().is_empty())
            .unwrap_or_default(),
        tool: agent().find_map(tool).unwrap_or_default(),
        cursor,
    }))
}

// At most one full history's worth of follow-up numbers, most recent first.
fn ours(entry: &Entry, message: &Value, until: Instant) -> Result<bool, Failure> {
    let Some(id) = message["messageID"].as_str().filter(|s| s.len() == 24) else {
        return Ok(false);
    };
    let body = text(message);
    for n in (0..entry.sends).rev().take(PAGES * 100) {
        if Instant::now() >= until {
            return Err(Failure::Late);
        }
        if id == ledger::message_id(&entry.thread, n, &body) {
            return Ok(true);
        }
    }
    Ok(false)
}

// Include block changes even if a streaming message still has the same ID.
pub(crate) fn revision(message: &impl std::hash::Hash) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hash = DefaultHasher::new();
    message.hash(&mut hash);
    hash.finish()
}

pub(crate) fn created_at(message: &Value) -> Option<u64> {
    message["createdAt"].as_str().and_then(crate::time::parse)
}

/// Amp can leave a cancelled tool result as the last user message, or a partial
/// streaming block on the assistant. An older idle report cannot end either turn.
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
    if blocks.iter().any(|b| b["blockState"] == "streaming") {
        return if created.is_some() {
            End::Incomplete
        } else {
            End::Pending
        };
    }
    if blocks.iter().any(|b| b["type"] == "tool_use") || text(message).trim().is_empty() {
        return End::Pending;
    }
    End::Answered
}

/// Messages since one sent, and the cursor of the page holding it.
type Found = (Vec<Value>, Option<String>);

/// The messages starting with `after` (all of them if `None`) reading from `cursor`, and the cursor of the page holding it;
/// `None` if it is not there.
fn since(
    api: &Api,
    thread: &str,
    after: Option<&str>,
    start: Option<&str>,
    until: Instant,
) -> Result<Option<Found>, Failure> {
    let mut cursor = start.map(str::to_owned);
    let mut held = None;
    let mut found = after.is_none();
    let mut since = Vec::new();
    for _ in 0..PAGES {
        let page = api.messages(thread, cursor.as_deref(), until)?;
        for message in page.items {
            if after.is_some() && message["messageID"].as_str() == after {
                found = true;
                held.clone_from(&cursor);
                since.clear();
            }
            if found {
                since.push(message);
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(found.then_some((since, held))),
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

struct Prompt {
    position: usize,
    id: String,
    body: String,
    at: Option<u64>,
    page: usize,
}

/// The follow-ups this harness sent `thread`, found among its messages.
pub fn taken(api: &Api, thread: &str, until: Instant) -> Result<Taken, Failure> {
    let mut cursor: Option<String> = None;
    let mut prompts = std::collections::VecDeque::new();
    let mut cursors = Vec::new();
    for page_index in 0..PAGES {
        let page = api.messages(thread, cursor.as_deref(), until)?;
        cursors.push(cursor);
        for message in page.items.iter().filter(|m| is_user(m)) {
            let Some(id) = message["messageID"].as_str().filter(|s| s.len() == 24) else {
                continue;
            };
            let body = text(message);
            if !body.is_empty() {
                prompts.push_back(Prompt {
                    position: prompts.len(),
                    id: id.to_owned(),
                    body,
                    at: created_at(message),
                    page: page_index,
                });
            }
        }
        match page.next {
            Some(_) if page_index + 1 == PAGES => return Err(Failure::HistoryLimit),
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    // Match IDs in send order, retaining the last prompt in delivery order.
    let mut taken = Taken::default();
    let mut latest = 0;
    for n in 0..u32::try_from(prompts.len()).map_err(|_| Failure::HistoryLimit)? {
        let mut index = None;
        for (i, prompt) in prompts.iter().enumerate() {
            if Instant::now() >= until {
                return Err(Failure::Late);
            }
            if prompt.id == ledger::message_id(thread, n, &prompt.body) {
                index = Some(i);
                break;
            }
        }
        if let Some(prompt) = index.and_then(|i| prompts.remove(i)) {
            taken.sends = n + 1;
            if prompt.position >= latest {
                latest = prompt.position;
                taken.after = Some(prompt.id);
                taken.sent = prompt.at;
                taken.cursor.clone_from(&cursors[prompt.page]);
            }
        }
    }
    Ok(taken)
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
