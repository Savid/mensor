use std::time::Duration;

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
        format!("{:016x}", crate::fork::fnv1a(sent.bytes()))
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

/// A model a host offers its minds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offered {
    /// Its name, as a mind asks for it.
    pub name: String,
    /// The efforts its API takes, or none when it takes any that is not
    /// empty.
    pub efforts: Option<&'static [&'static str]>,
}

/// Why a mind may not ask the model, or at the effort, asked for.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotOffered {
    /// The host does not offer the model.
    #[error("this host does not offer the model {asked}: it offers {}", .offered.join(", "))]
    Model {
        /// The model asked for.
        asked: String,
        /// Those it offers.
        offered: Vec<String>,
    },
    /// The model's API does not take the effort.
    #[error("{}", effort_refused(.asked, .taken.as_deref()))]
    Effort {
        /// The effort asked for.
        asked: String,
        /// Those the API takes, or none when it takes any that is not empty.
        taken: Option<String>,
    },
}

/// Why an effort is refused, for a person.
fn effort_refused(asked: &str, taken: Option<&str>) -> String {
    match (asked, taken) {
        ("", _) => "an effort is not empty".into(),
        (asked, Some(taken)) => {
            format!("this host's model does not take the effort {asked}: it takes {taken}")
        }
        (asked, None) => format!("this host's model does not take the effort {asked}"),
    }
}

/// Whether a host that offers `models` may ask `model` at `effort`.
///
/// # Errors
///
/// A model it does not offer, or an effort that model's API does not take.
pub fn offers(models: &[Offered], model: &str, effort: Option<&str>) -> Result<(), NotOffered> {
    let Some(offered) = models.iter().find(|offered| offered.name == model) else {
        return Err(NotOffered::Model {
            asked: model.to_owned(),
            offered: models.iter().map(|offered| offered.name.clone()).collect(),
        });
    };
    let takes = |effort: &str| {
        !effort.is_empty() && offered.efforts.is_none_or(|taken| taken.contains(&effort))
    };
    match effort {
        Some(effort) if !takes(effort) => Err(NotOffered::Effort {
            asked: effort.to_owned(),
            taken: offered.efforts.map(|taken| taken.join(", ")),
        }),
        _ => Ok(()),
    }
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
    /// The failure may pass, and the same request be answered later: the
    /// API was busy or failed (408, 409, 429, 5xx) and said nothing no
    /// retry mends, or could not be reached. The mind then asks again by
    /// itself, within [`Settings::max_retries`](crate::Settings::max_retries).
    pub transient: bool,
    /// The host stopped waiting for a server that sent nothing, or none of
    /// the answer, for as long as it may.
    pub silent: bool,
    /// How long the API asked to be left before the next request, in its
    /// `retry-after` header: the mind waits that long, if it asks again.
    pub retry_after: Option<Duration>,
}

impl ModelError {
    /// An error that says nothing of the request as written, and that no
    /// retry mends.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refused: false,
            transient: false,
            silent: false,
            retry_after: None,
        }
    }

    /// The API refused what the request holds.
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            refused: true,
            ..Self::new(message)
        }
    }

    /// A failure that may pass, after the wait the API asked for, if any.
    pub fn transient(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            transient: true,
            retry_after,
            ..Self::new(message)
        }
    }
}

/// The longest error, in characters, [`tidy_error`] leaves.
pub(crate) const LONGEST_ERROR: usize = 2000;

/// What replaces what [`tidy_error`] leaves out.
const ELIDED: &str = "[base64 elided]";

/// The shortest run [`tidy_error`] leaves out for being the start or end
/// of an image: shorter, it could be a word.
const SHORTEST_PIECE: usize = 8;

/// The shortest run of base64 [`tidy_error`] leaves out whatever it is.
const LONGEST_RUN: usize = 200;

/// `error` as a log, a history or an event may keep it, when it may echo a
/// request that carried `images`, their base64 data: a server may echo
/// what it refused, images and all. Left out are:
///
/// - every whole echo of an image, however short, with its slashes JSON
///   escaped (`\/`) or not;
/// - a run of base64 that is the start or the end of an image, as a
///   server that cuts what it echoes writes it, of eight characters or
///   more;
/// - the data of a `data:` URL, of any length;
/// - any run of base64 of 200 characters or more, wrapped in lines or with
///   escaped slashes, which are all one run.
///
/// No more than 2000 characters are kept.
pub fn tidy_error(error: &str, images: &[&str]) -> String {
    let images: Vec<&str> = images
        .iter()
        .copied()
        .filter(|data| !data.is_empty())
        .collect();
    let mut error = error.to_owned();
    for data in &images {
        error = error.replace(data, ELIDED);
        let escaped = data.replace('/', "\\/");
        if escaped != *data {
            error = error.replace(&escaped, ELIDED);
        }
    }
    let in_run =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '\\' | '\n' | '\r');
    // Whether a run is one to leave out, after what `out` holds before it.
    let elided = |run: &str, out: &str| {
        if run.len() >= LONGEST_RUN || out.ends_with(";base64,") {
            return true;
        }
        let bare: String = run
            .chars()
            .filter(|c| !matches!(c, '\\' | '\n' | '\r'))
            .collect();
        bare.len() >= SHORTEST_PIECE
            && images
                .iter()
                .any(|data| data.starts_with(&bare) || data.ends_with(&bare))
    };
    let mut out = String::new();
    let mut kept = 0;
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        let piece = if !run.is_empty() && elided(run, out) {
            ELIDED
        } else {
            run.as_str()
        };
        out.push_str(piece);
        let added = piece.len();
        run.clear();
        added
    };
    let mut chars = error.chars();
    while kept <= LONGEST_ERROR {
        match chars.next() {
            Some(c) if in_run(c) => run.push(c),
            Some(c) => {
                kept += flush(&mut run, &mut out) + 1;
                out.push(c);
            }
            None => {
                flush(&mut run, &mut out);
                return out;
            }
        }
    }
    let mut out: String = out.chars().take(LONGEST_ERROR).collect();
    out.push('…');
    out
}

impl ModelRequest {
    /// The base64 data of every image the request shows.
    pub fn image_data(&self) -> Vec<&str> {
        self.messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolResult { images, .. } => Some(images),
                _ => None,
            })
            .flatten()
            .map(|image| image.data.as_str())
            .collect()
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
pub(crate) fn image_tokens(image: &Media) -> u64 {
    const LONGEST: u64 = 1568;
    let (width, height) = (u64::from(image.width), u64::from(image.height));
    let long = width.max(height).max(LONGEST);
    (width * LONGEST / long) * (height * LONGEST / long) / 750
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

#[cfg(test)]
mod tests {
    use super::*;

    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[test]
    fn an_image_echoed_in_an_error_is_left_out_however_short() {
        let slashed = "ab/cd+ef/gh==";
        let tidy = |error: &str| tidy_error(error, &[PIXEL, slashed]);
        for (error, kept) in [
            (
                format!("could not read {PIXEL}."),
                "could not read [base64 elided].",
            ),
            // Glued to other text.
            (format!("x{PIXEL}y"), "x[base64 elided]y"),
            (format!("x{}y", r"ab\/cd+ef\/gh=="), "x[base64 elided]y"),
            (
                format!("bad {} at 3", r"ab\/cd+ef\/gh=="),
                "bad [base64 elided] at 3",
            ),
            // Cut short, as a server that shortens what it echoes cuts it.
            (format!("got '{}…'", &PIXEL[..12]), "got '[base64 elided]…'"),
            (
                format!("ends '…{}'", &PIXEL[60..]),
                "ends '…[base64 elided]'",
            ),
            (
                "url data:image/png;base64,QUJD then".into(),
                "url data:image/png;base64,[base64 elided] then",
            ),
            (
                format!("wrapped {}\n{}", "QUJD".repeat(40), "QUJD".repeat(40)),
                "wrapped [base64 elided]",
            ),
        ] {
            assert_eq!(tidy(&error), kept, "{error}");
        }
        // Words, and the base64 of no image, short, are kept.
        let plain = "invalid_request_error: messages.1.content.0: Image does not match";
        assert_eq!(tidy(plain), plain);
        assert_eq!(tidy("token QUJDREVG"), "token QUJDREVG");
    }

    #[test]
    fn an_error_is_cut_short() {
        for long in ["no ".repeat(5000), "no ".repeat(LONGEST_ERROR / 3 + 1)] {
            let told = tidy_error(&long, &[]);
            assert_eq!(told.chars().count(), LONGEST_ERROR + 1);
            assert!(told.ends_with('…'));
        }
        let short = "no ".repeat(LONGEST_ERROR / 3);
        assert_eq!(tidy_error(&short, &[]), short);
    }

    #[test]
    fn an_image_counts_its_pixels_over_750_at_most_1568_on_its_longer_side() {
        let image = |width, height| Media {
            media_type: "image/png".into(),
            width,
            height,
            data: String::new(),
        };
        for ((width, height), tokens) in [
            ((100, 75), 10),
            ((1568, 1000), 2090),
            ((1000, 1568), 2090),
            // Scaled to 1568 x 784, then counted.
            ((3136, 1568), 1639),
            ((1568, 3136), 1639),
            ((6272, 100), 52),
        ] {
            assert_eq!(
                image_tokens(&image(width, height)),
                tokens,
                "{width}x{height}"
            );
        }
    }

    /// A step stored with a fingerprint is compared with requests made by
    /// later builds: the hash must not change with one.
    #[test]
    fn a_fingerprint_is_the_same_in_every_build() {
        let request = ModelRequest {
            seen: 0,
            model: Some("qwen".into()),
            effort: None,
            system: Some("Be brief.".into()),
            messages: Vec::new(),
            // Its schema's keys written out of order: a build that kept
            // their order would hash another text.
            tools: vec![Tool {
                name: "read".into(),
                description: "Reads a file.".into(),
                input: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            text_only: false,
        };
        assert_eq!(request.fingerprint(), "ff592eb43deb1e75");
    }
}
