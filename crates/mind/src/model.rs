use mensor_protocol::Media;
use serde_json::Value;

use crate::{Block, Stop, Usage};

/// What a mind asks its model.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelRequest {
    /// How many items the history held when this was built. The host hands it
    /// back with the reply.
    pub seen: u64,
    /// The model to ask. A host names its own for a mind that has none, so
    /// that the request says which it is; with none the host's is asked.
    pub model: Option<String>,
    /// How hard the model works, when the mind says: otherwise as the host
    /// says.
    pub effort: Option<String>,
    /// The system prompt.
    pub system: Option<String>,
    /// The conversation so far, user first, roles alternating.
    pub messages: Vec<Message>,
    /// The tools the model may use.
    pub tools: Vec<Tool>,
    /// Whether the model must answer in text. It is still shown the tools,
    /// so that the request extends the last one's prefix, but may use none.
    pub text_only: bool,
}

impl ModelRequest {
    /// A fingerprint of what a model's reasoning is bound to besides the
    /// conversation: the model, the system prompt and the tools, as sent.
    /// It is the same in every process and build, so a step stored with it
    /// can be compared with a request made long after: the 64-bit FNV-1a
    /// hash of them as one JSON array, in 16 hex digits.
    pub(crate) fn fingerprint(&self) -> String {
        // No system prompt and an empty one are sent alike.
        let system = self.system.as_deref().filter(|system| !system.is_empty());
        let tools: Vec<_> = self
            .tools
            .iter()
            .map(|tool| (&tool.name, &tool.description, &tool.input))
            .collect();
        let sent = serde_json::to_string(&(&self.model, system, tools))
            .expect("strings and JSON values are always written");
        let hash = sent.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        format!("{hash:016x}")
    }
}

/// What a model answers.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelReply {
    /// The model that answered, when the API names it.
    pub model: Option<String>,
    /// What it said and asked for.
    pub content: Vec<Block>,
    /// Why it stopped.
    pub stop: Stop,
    /// What the reply cost.
    pub usage: Usage,
}

/// Why a model could not answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ModelError {
    /// What went wrong, for a person.
    pub message: String,
    /// The API refused what the request holds (400, 413, 415 or 422):
    /// sent again as it is, it would be refused again, and a request with
    /// images refused so may be refused for one of them. A request refused
    /// for its credential, model or route, or that the API was too busy
    /// for, could not be reached for, or failed to answer, is not.
    pub refused: bool,
}

impl ModelError {
    /// An error that says nothing of the request as written.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refused: false,
        }
    }

    /// The API refused what the request holds.
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refused: true,
        }
    }
}

/// One message of a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    /// Who speaks.
    pub role: Role,
    /// What they say.
    pub content: Vec<Content>,
}

/// Who speaks a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The mind's side: prompts and tool results.
    User,
    /// The model.
    Assistant,
}

/// One part of a message.
#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// Text.
    Text(String),
    /// The model's request to use a tool.
    ToolUse {
        /// The model's id for this use.
        id: String,
        /// The tool's name.
        name: String,
        /// The tool's input.
        input: Value,
    },
    /// A block of the model's own, handed back exactly as it came.
    Other(Value),
    /// How a tool use ended.
    ToolResult {
        /// The tool use this answers.
        tool_use: String,
        /// What the model is told.
        text: String,
        /// Whether it is told as an error.
        error: bool,
        /// The images it returned that the model is shown, after the text.
        images: Vec<Media>,
    },
}

/// How many tokens the mind counts an image as: its pixels over 750, as
/// Claude counts one no larger than it reads, of the image scaled down to
/// 1568 pixels on its longer side if it is larger, as models scale what
/// they read. Other models count fewer.
pub fn image_tokens(image: &Media) -> u64 {
    const LONGEST: u64 = 1568;
    let (width, height) = (u64::from(image.width), u64::from(image.height));
    let long = width.max(height);
    let (width, height) = if long > LONGEST {
        (width * LONGEST / long, height * LONGEST / long)
    } else {
        (width, height)
    };
    width * height / 750
}

/// A tool the model is shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    /// The name the model uses.
    pub name: String,
    /// What the tool does, written for the model.
    pub description: String,
    /// The JSON Schema of the tool's input.
    pub input: Value,
}
