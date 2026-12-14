use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Name;

/// The largest message either end accepts, in bytes.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// The id of a call. A mind numbers its calls from 1 and never reuses one.
pub type CallId = u64;

/// A message a hand sends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromHand {
    /// The first message on every connection.
    Hello(Box<Hello>),
    /// A call finished.
    Result(CallResult),
    /// A call the hand would not start.
    Refused(Refused),
}

/// A message a mind sends. It sends none until it has settled the [`Hello`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromMind {
    /// Start a call.
    Call(Call),
    /// Stop a running call. Its result follows.
    Cancel {
        /// The call to stop.
        id: CallId,
    },
    /// These results are stored: the hand may forget them.
    Ack {
        /// The ids of the stored results.
        ids: Vec<CallId>,
    },
}

/// What a hand says about itself when it connects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    /// The mind this hand joins. A name its host does not know starts a
    /// mind, unless it is the name of a fork child, which has a `.`: that
    /// mind is being made, and the hand dials again.
    pub mind: Name,
    /// The hand's name, unique within its mind.
    pub hand: Name,
    /// Random per hand process. A hand that restarted has a new one, and
    /// remembers nothing of earlier calls.
    pub boot: String,
    /// The highest call id this hand has read, or 0.
    pub last_id: CallId,
    /// The calls still running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<CallId>,
    /// The results not yet acked, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<CallResult>,
    /// What this hand can do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityDecl>,
}

/// A request for a hand to do one thing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    /// Above every id the hand has read.
    pub id: CallId,
    /// The capability asked, by name.
    pub capability: String,
    /// The operation of that capability.
    pub operation: String,
    /// The operation's input, shaped as its declared schema says.
    pub input: Value,
}

/// How a call ended on the hand.
///
/// On the wire: `{"id", "output"}`, `{"id", "output", "media"}` or
/// `{"id", "error"}`. `media` with `error` is not valid.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "WireResult", try_from = "WireResult")]
pub struct CallResult {
    /// The call this answers.
    pub id: CallId,
    /// What the capability returned.
    pub reply: Reply,
}

/// What a capability returned for one call.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The operation ran and gave this.
    Output(Value),
    /// The operation ran and gave this, and these images with it.
    Shown {
        /// What it gave, as with [`Reply::Output`].
        output: Value,
        /// The images, at most [`MAX_MEDIA`].
        media: Vec<Media>,
    },
    /// The operation failed, or the hand could not run it.
    Error(String),
}

impl Reply {
    /// `output`, with `media` if there is any.
    pub fn shown(output: Value, media: Vec<Media>) -> Self {
        if media.is_empty() {
            Self::Output(output)
        } else {
            Self::Shown { output, media }
        }
    }
}

/// The most images one result carries.
pub const MAX_MEDIA: usize = 4;

/// The most base64 bytes of one image.
pub const MAX_MEDIA_BYTES: usize = 4 * 1024 * 1024;

/// One image a result carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Media {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub media_type: String,
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
    /// The image, in standard base64 with padding.
    pub data: String,
}

impl Media {
    /// Why this image is not valid, if it is not.
    pub fn problem(&self) -> Option<String> {
        if !matches!(
            self.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            return Some(format!(
                "media type {} is not image/png, image/jpeg or image/webp",
                self.media_type
            ));
        }
        if self.width == 0 || self.height == 0 {
            return Some("an image has no width or no height".into());
        }
        if self.data.len() > MAX_MEDIA_BYTES {
            return Some(format!(
                "an image is more than {MAX_MEDIA_BYTES} bytes of base64"
            ));
        }
        if !is_base64(&self.data) {
            return Some("an image's data is not standard base64 with padding".into());
        }
        None
    }
}

/// Whether `data` is standard base64 with padding, and not empty: read
/// without decoding it.
fn is_base64(data: &str) -> bool {
    let bytes = data.as_bytes();
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    !bytes.is_empty()
        && bytes.len().is_multiple_of(4)
        && padding <= 2
        && bytes[..bytes.len() - padding]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

#[derive(Serialize, Deserialize)]
struct WireResult {
    id: CallId,
    /// `None` when there is no `output`; `"output": null` is `Some(Null)`.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media: Vec<Media>,
}

/// A field that is there, even as `null`.
fn present<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(field).map(Some)
}

impl From<CallResult> for WireResult {
    fn from(result: CallResult) -> Self {
        let (output, error, media) = match result.reply {
            Reply::Output(output) => (Some(output), None, Vec::new()),
            Reply::Shown { output, media } => (Some(output), None, media),
            Reply::Error(error) => (None, Some(error), Vec::new()),
        };
        Self {
            id: result.id,
            output,
            error,
            media,
        }
    }
}

impl TryFrom<WireResult> for CallResult {
    type Error = String;

    fn try_from(wire: WireResult) -> Result<Self, String> {
        let reply = match (wire.output, wire.error) {
            (Some(_), Some(_)) => return Err("a result has both output and error".into()),
            (None, Some(error)) if wire.media.is_empty() => Reply::Error(error),
            (None, Some(_)) => return Err("a result has error and media".into()),
            (None, None) => return Err("a result has neither output nor error".into()),
            (Some(output), None) => {
                if wire.media.len() > MAX_MEDIA {
                    return Err(format!("a result has more than {MAX_MEDIA} images"));
                }
                if let Some(problem) = wire.media.iter().find_map(Media::problem) {
                    return Err(problem);
                }
                Reply::shown(output, wire.media)
            }
        };
        Ok(Self { id: wire.id, reply })
    }
}

/// A call a hand would not start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Refused {
    /// The refused call.
    pub id: CallId,
    /// Why, for a log.
    pub reason: String,
}

/// One thing a hand can do, as its [`Hello`] declares it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityDecl {
    /// The capability's name, such as `commands` or `files`.
    pub name: String,
    /// The operations it offers.
    pub operations: Vec<OperationDecl>,
}

/// One operation of a capability.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationDecl {
    /// The operation's name, such as `bash` or `read`.
    pub name: String,
    /// What it does, written for the model that will choose it.
    pub description: String,
    /// The JSON Schema of its input.
    pub input: Value,
}

/// A message that could not be read.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// The message is longer than [`MAX_FRAME_BYTES`].
    #[error("a message of {0} bytes is longer than the {MAX_FRAME_BYTES} allowed")]
    TooLong(usize),
    /// The message is not the JSON the protocol defines.
    #[error("not a message of the protocol: {0}")]
    Json(#[from] serde_json::Error),
}

fn decode<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T, DecodeError> {
    if text.len() > MAX_FRAME_BYTES {
        return Err(DecodeError::TooLong(text.len()));
    }
    Ok(serde_json::from_str(text)?)
}

fn encode<T: Serialize>(message: &T) -> String {
    serde_json::to_string(message).expect("a message of the protocol is always JSON")
}

impl FromHand {
    /// Reads one message.
    pub fn decode(text: &str) -> Result<Self, DecodeError> {
        decode(text)
    }

    /// Writes this message as one line of JSON.
    pub fn encode(&self) -> String {
        encode(self)
    }
}

impl FromMind {
    /// Reads one message.
    pub fn decode(text: &str) -> Result<Self, DecodeError> {
        decode(text)
    }

    /// Writes this message as one line of JSON.
    pub fn encode(&self) -> String {
        encode(self)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    #[test]
    fn a_hello_reads_as_it_is_written() {
        let text = r#"{"type":"hello","mind":"m","hand":"a1","boot":"9f3c","lastId":41}"#;
        let FromHand::Hello(hello) = FromHand::decode(text).unwrap() else {
            panic!("not a hello");
        };
        assert_eq!((&hello.mind, &hello.hand), (&name("m"), &name("a1")));
        assert_eq!(hello.last_id, 41);
        assert!(hello.running.is_empty() && hello.held.is_empty());
        assert_eq!(FromHand::Hello(hello).encode(), text);
    }

    #[test]
    fn a_result_carries_an_output_or_an_error() {
        let done = FromHand::Result(CallResult {
            id: 7,
            reply: Reply::Output(json!({"exit": 0})),
        });
        assert_eq!(
            done.encode(),
            r#"{"type":"result","id":7,"output":{"exit":0}}"#
        );
        assert_eq!(FromHand::decode(&done.encode()).unwrap(), done);

        let failed = FromHand::Result(CallResult {
            id: 8,
            reply: Reply::Error("spawn".into()),
        });
        assert_eq!(
            failed.encode(),
            r#"{"type":"result","id":8,"error":"spawn"}"#
        );
        assert_eq!(FromHand::decode(&failed.encode()).unwrap(), failed);
    }

    #[test]
    fn a_minds_messages_are_written_as_the_protocol_shows_them() {
        let call = FromMind::Call(Call {
            id: 42,
            capability: "commands".into(),
            operation: "bash".into(),
            input: json!({"command": "cargo test"}),
        });
        for (message, text) in [
            (
                call,
                r#"{"type":"call","id":42,"capability":"commands","operation":"bash","input":{"command":"cargo test"}}"#,
            ),
            (FromMind::Cancel { id: 42 }, r#"{"type":"cancel","id":42}"#),
            (
                FromMind::Ack { ids: vec![40, 41] },
                r#"{"type":"ack","ids":[40,41]}"#,
            ),
        ] {
            assert_eq!(message.encode(), text);
            assert_eq!(FromMind::decode(text).unwrap(), message);
        }
    }

    #[test]
    fn an_unknown_field_is_ignored() {
        let text = r#"{"type":"ack","ids":[1],"later":"field"}"#;
        assert_eq!(
            FromMind::decode(text).unwrap(),
            FromMind::Ack { ids: vec![1] }
        );
    }
}

#[cfg(test)]
mod media_tests {
    use serde_json::json;

    use super::*;

    fn png() -> Media {
        Media {
            media_type: "image/png".into(),
            width: 2,
            height: 1,
            data: "iVBORw0KGgo=".into(),
        }
    }

    #[test]
    fn a_result_keeps_its_wire_shapes() {
        for (reply, wire) in [
            (
                Reply::Output(json!({"a": 1})),
                json!({"id": 7, "output": {"a": 1}}),
            ),
            (Reply::Error("no".into()), json!({"id": 7, "error": "no"})),
            (
                Reply::shown(json!("seen"), vec![png()]),
                json!({"id": 7, "output": "seen", "media": [
                    {"mediaType": "image/png", "width": 2, "height": 1, "data": "iVBORw0KGgo="}]}),
            ),
        ] {
            let result = CallResult { id: 7, reply };
            assert_eq!(serde_json::to_value(&result).unwrap(), wire);
            assert_eq!(serde_json::from_value::<CallResult>(wire).unwrap(), result);
        }
        assert_eq!(Reply::shown(json!(1), vec![]), Reply::Output(json!(1)));
    }

    #[test]
    fn media_must_be_valid_and_never_comes_with_an_error() {
        let bad = |wire| serde_json::from_value::<CallResult>(wire).is_err();
        assert!(bad(json!({"id": 1, "error": "x", "media": [png()]})));
        assert!(bad(json!({"id": 1, "output": 1, "error": "x"})));
        assert!(bad(json!({"id": 1})));
        assert!(bad(json!({"id": 1, "media": [png()]})));
        let null = serde_json::from_value::<CallResult>(json!({"id": 1, "output": null}));
        assert_eq!(null.unwrap().reply, Reply::Output(Value::Null));
        assert!(bad(
            json!({"id": 1, "output": 1, "media": [png(), png(), png(), png(), png()]})
        ));
        let mut gif = png();
        gif.media_type = "image/gif".into();
        assert!(bad(json!({"id": 1, "output": 1, "media": [gif]})));
        for data in ["", "abc", "ab=c", "a===", "ab c", "YWJj\n", "YW-_"] {
            let mut broken = png();
            broken.data = data.into();
            assert!(
                bad(json!({"id": 1, "output": 1, "media": [broken]})),
                "{data:?}"
            );
        }
        for data in ["YWJj", "YWI=", "YQ==", "+/+/"] {
            let mut fine = png();
            fine.data = data.into();
            assert!(
                !bad(json!({"id": 1, "output": 1, "media": [fine]})),
                "{data:?}"
            );
        }
    }
}
