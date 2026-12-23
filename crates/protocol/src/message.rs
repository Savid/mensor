use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Name;

/// The largest message either end accepts, in bytes: a result's every image
/// at its limit, and room for the rest.
pub const MAX_FRAME_BYTES: usize = MAX_MEDIA * MAX_MEDIA_BYTES + 1024 * 1024;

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
/// `{"id", "error"}`. Media of the wrong shape reads as an error for the
/// call, and media with an error is dropped. A result with neither output
/// nor error, or with output and an error, cannot be read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "WireOut", try_from = "WireIn")]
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

/// The most pixels an image may have on either side.
pub const MAX_MEDIA_SIDE: u32 = 8000;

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
        self.bytes().err()
    }

    /// The image's bytes, if it is valid: of one of the three media types,
    /// no larger than [`MAX_MEDIA_BYTES`] of canonical base64, and an image
    /// of that type whose header gives the size it says, of at most
    /// [`MAX_MEDIA_SIDE`] pixels a side and none of 0. A model refuses an
    /// image it cannot read, so an image is checked before it is kept.
    ///
    /// # Errors
    ///
    /// What is wrong with it, for the hand that sent it, in words that
    /// never repeat what it sent: an error is kept in the history.
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        if !matches!(
            self.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            return Err("an image's media type must be image/png, image/jpeg or image/webp".into());
        }
        if self.data.len() > MAX_MEDIA_BYTES {
            return Err(format!(
                "an image may be at most {MAX_MEDIA_BYTES} bytes of base64"
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.data)
            .ok()
            .filter(|bytes| !bytes.is_empty())
            .ok_or("an image's data must be canonical standard base64 with padding")?;
        let header = crate::image::header(&bytes)
            .ok_or("an image's data must be a PNG, JPEG or WebP image")?;
        if header.media_type != self.media_type {
            return Err("an image's media type must be that of its data".into());
        }
        if header.width == 0 || header.height == 0 {
            return Err("an image must have a width and a height".into());
        }
        if header.width.max(header.height) > MAX_MEDIA_SIDE {
            return Err(format!(
                "an image may be at most {MAX_MEDIA_SIDE} pixels on a side"
            ));
        }
        if (header.width, header.height) != (self.width, self.height) {
            return Err("an image's width and height must be those of its data".into());
        }
        Ok(bytes)
    }
}

/// A result as a hand writes it.
#[derive(Serialize)]
struct WireOut {
    id: CallId,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    media: Vec<Media>,
}

/// A result as a mind reads it. `media` is read as any JSON, so that media
/// of the wrong shape fails only its own call, and not the message that
/// carries it: a hello holding it would otherwise be refused on every
/// reconnect, and the call never settle.
#[derive(Deserialize)]
struct WireIn {
    id: CallId,
    /// `None` when there is no `output`; `"output": null` is `Some(Null)`.
    #[serde(default, deserialize_with = "present")]
    output: Option<Value>,
    #[serde(default)]
    error: Option<String>,
    /// `None` when there is no `media`; `"media": null` is `Some(Null)`.
    #[serde(default, deserialize_with = "present")]
    media: Option<Value>,
}

/// A field that is there, even as `null`.
fn present<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(field).map(Some)
}

/// The images `media` holds: none for no field or `null`, else a list of
/// [`Media`]. What is wrong is worded without the values, which may be
/// base64.
fn media(media: Option<Value>) -> Result<Vec<Media>, String> {
    let list = match media {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err("a result's media is not a list".into()),
    };
    list.into_iter()
        .enumerate()
        .map(|(at, image)| {
            Media::deserialize(image).map_err(|_| {
                format!(
                    "image {at} of a result is not an object with a mediaType, \
                     a width and a height in whole pixels, and its data as a string"
                )
            })
        })
        .collect()
}

impl From<CallResult> for WireOut {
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

impl TryFrom<WireIn> for CallResult {
    type Error = String;

    fn try_from(wire: WireIn) -> Result<Self, String> {
        let reply = match (wire.output, wire.error) {
            // A hand that writes every field writes `"output": null` with
            // an error, which is the error. Media with an error is dropped:
            // the call failed either way.
            (Some(Value::Null) | None, Some(error)) => Reply::Error(error),
            (Some(_), Some(_)) => return Err("a result has both output and error".into()),
            (None, None) => return Err("a result has neither output nor error".into()),
            // Keep the call id even for a bad image: media of the wrong
            // shape is that call's error, and the mind checks the bytes of
            // the rest when it stores the result, held in a hello or not.
            (Some(output), None) => match media(wire.media) {
                Ok(media) => Reply::shown(output, media),
                Err(error) => Reply::Error(error),
            },
        };
        Ok(Self { id: wire.id, reply })
    }
}

/// The most levels of arrays and objects a value may nest: a result's
/// output, a call's input or an operation's schema. What reads JSON here
/// stops at 128, and a history wraps each value in a few levels of its own,
/// so a deeper one could be stored and never read back.
pub const MAX_DEPTH: usize = 100;

/// Whether `value` nests more than [`MAX_DEPTH`] levels.
pub fn too_deep(value: &Value) -> bool {
    fn over(value: &Value, left: usize) -> bool {
        match value {
            Value::Array(values) => left == 0 || values.iter().any(|value| over(value, left - 1)),
            Value::Object(fields) => {
                left == 0 || fields.values().any(|value| over(value, left - 1))
            }
            _ => false,
        }
    }
    over(value, MAX_DEPTH)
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
    /// The message is not the JSON the protocol defines.
    #[error("not a message of the protocol: {0}")]
    Json(#[from] serde_json::Error),
}

// A message longer than MAX_FRAME_BYTES never gets here: both hosts' sockets refuse it first.
fn decode<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T, DecodeError> {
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
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    use super::*;
    use crate::image::png_stub;

    fn png_of(width: u32, height: u32) -> Media {
        Media {
            media_type: "image/png".into(),
            width,
            height,
            data: STANDARD.encode(png_stub(width, height)),
        }
    }

    fn png() -> Media {
        png_of(2, 1)
    }

    /// A PNG whose base64 is `length` bytes long.
    fn png_sized(length: usize) -> Media {
        let mut bytes = png_stub(2, 1);
        bytes.resize(length / 4 * 3, 0);
        Media {
            data: STANDARD.encode(bytes),
            ..png()
        }
    }

    #[test]
    fn a_result_keeps_its_wire_shapes() {
        let data = png().data;
        for (reply, wire) in [
            (
                Reply::Output(json!({"a": 1})),
                json!({"id": 7, "output": {"a": 1}}),
            ),
            (Reply::Error("no".into()), json!({"id": 7, "error": "no"})),
            (
                Reply::shown(json!("seen"), vec![png()]),
                json!({"id": 7, "output": "seen", "media": [
                    {"mediaType": "image/png", "width": 2, "height": 1, "data": data}]}),
            ),
        ] {
            let result = CallResult { id: 7, reply };
            assert_eq!(serde_json::to_value(&result).unwrap(), wire);
            assert_eq!(serde_json::from_value::<CallResult>(wire).unwrap(), result);
        }
        assert_eq!(Reply::shown(json!(1), vec![]), Reply::Output(json!(1)));
    }

    #[test]
    fn a_result_is_read_however_a_hand_writes_its_fields() {
        let out = |value| Some(Reply::Output(value));
        let error = || Some(Reply::Error("x".into()));
        let image = serde_json::to_value(png()).unwrap();
        for (wire, reply) in [
            // An error wins over anything else written, null or not.
            (json!({"id": 1, "output": null, "error": "x"}), error()),
            (json!({"id": 1, "error": "x", "media": null}), error()),
            (
                json!({"id": 1, "output": null, "error": "x", "media": null}),
                error(),
            ),
            (json!({"id": 1, "error": "x", "media": [image]}), error()),
            (json!({"id": 1, "output": 5, "media": null}), out(json!(5))),
            (json!({"id": 1, "output": null}), out(Value::Null)),
            // Media needs an output; an output and an error together, or
            // neither, are no result.
            (json!({"id": 1, "media": [image]}), None),
            (json!({"id": 1, "media": null}), None),
            (json!({"id": 1}), None),
            (json!({"id": 1, "output": 1, "error": "x"}), None),
        ] {
            let read = serde_json::from_value::<CallResult>(wire.clone()).ok();
            assert_eq!(read.map(|result| result.reply), reply, "{wire}");
        }
        let shown = json!({"id": 1, "output": 1, "media": [image]});
        assert!(serde_json::from_value::<CallResult>(shown).is_ok());
    }

    #[test]
    fn media_of_the_wrong_shape_is_its_calls_error() {
        let image = serde_json::to_value(png()).unwrap();
        let with = |change: &dyn Fn(&mut Value)| {
            let mut image = image.clone();
            change(&mut image);
            json!({"id": 9, "output": "seen", "media": [image]})
        };
        for wire in [
            with(&|image| image["width"] = json!(96.0)),
            with(&|image| image["width"] = json!(-2)),
            with(&|image| image["height"] = json!(u64::from(u32::MAX) + 1)),
            with(&|image| image["height"] = json!("1")),
            with(&|image| image["data"] = Value::Null),
            with(&|image| _ = image.as_object_mut().unwrap().remove("data")),
            with(&|image| *image = json!("an image")),
            json!({"id": 9, "output": "seen", "media": {}}),
            json!({"id": 9, "output": "seen", "media": "AAAA"}),
        ] {
            let text = json!({"type": "result"});
            let mut text = text.as_object().unwrap().clone();
            text.extend(wire.as_object().unwrap().clone());
            let read = FromHand::decode(&Value::Object(text).to_string()).unwrap();
            let FromHand::Result(CallResult {
                id: 9,
                reply: Reply::Error(error),
            }) = read
            else {
                panic!("{wire} should be call 9's error, not {read:?}");
            };
            assert!(
                !error.contains("AAAA") && error.contains("media"),
                "{error}"
            );
        }
        // The same, held in a hello: the hello is read, and the call settles.
        let hello = json!({"type": "hello", "mind": "m", "hand": "h", "boot": "b",
            "lastId": 9, "held": [with(&|image| image["width"] = json!(96.0))]});
        let FromHand::Hello(hello) = FromHand::decode(&hello.to_string()).unwrap() else {
            panic!("not a hello");
        };
        assert!(matches!(hello.held[0].reply, Reply::Error(_)));
    }

    #[test]
    fn an_image_is_what_its_header_says() {
        let problem = |media: Media| media.problem();
        assert_eq!(problem(png()), None);
        assert_eq!(problem(png_of(MAX_MEDIA_SIDE, 1)), None);
        let mut gif = png();
        gif.media_type = "image/gif".into();
        assert!(problem(gif).is_some());
        let mut jpeg = png();
        jpeg.media_type = "image/jpeg".into();
        assert!(problem(jpeg).is_some());
        let mut lying = png();
        lying.width = u32::MAX;
        lying.height = u32::MAX;
        assert!(problem(lying).is_some());
        assert!(problem(png_of(MAX_MEDIA_SIDE + 1, 1)).is_some());
        assert!(problem(png_of(0, 5)).is_some());
        // Not base64, base64 that is not canonical, or bytes that are no
        // image: `YR==` decodes leniently to `a`, but not canonically.
        for data in [
            "", "abc", "ab=c", "a===", "ab c", "YWJj\n", "YW-_", "YR==", "YWJj",
        ] {
            let mut broken = png();
            broken.data = data.into();
            assert!(problem(broken).is_some(), "{data:?}");
        }
        // An image at its size limit is one, and one past it is not.
        assert_eq!(problem(png_sized(MAX_MEDIA_BYTES)), None);
        assert!(problem(png_sized(MAX_MEDIA_BYTES + 4)).is_some());
    }

    #[test]
    fn a_result_with_an_image_at_its_limit_fits_in_a_frame() {
        let reply = Reply::shown(json!("seen"), vec![png_sized(MAX_MEDIA_BYTES)]);
        let text = FromHand::Result(CallResult { id: 1, reply }).encode();
        assert!(text.len() <= MAX_FRAME_BYTES);
        assert!(FromHand::decode(&text).is_ok());
    }

    #[test]
    fn a_result_with_every_image_at_its_limit_fits_in_a_message() {
        let mut bytes = png_stub(1, 1);
        bytes.resize(MAX_MEDIA_BYTES / 4 * 3, 0);
        let image = Media {
            data: STANDARD.encode(bytes),
            ..png_of(1, 1)
        };
        assert_eq!(image.problem(), None);
        let result = FromHand::Result(CallResult {
            id: 1,
            reply: Reply::shown(
                json!({"said": "x".repeat(64 * 1024)}),
                vec![image; MAX_MEDIA],
            ),
        });
        let text = result.encode();
        assert!(text.len() <= MAX_FRAME_BYTES);
        assert_eq!(FromHand::decode(&text).unwrap(), result);
    }

    #[test]
    fn what_is_wrong_with_an_image_never_repeats_it() {
        let mut sent = png();
        sent.media_type = "image/QUJDREVGR0hJSktM".into();
        sent.width = 987_654;
        assert!(!sent.problem().unwrap().contains("QUJDREVGR0hJSktM"));
        sent.media_type = "image/png".into();
        assert!(!sent.problem().unwrap().contains("987654"));
        sent.data = "QUJDREVGR0hJSktM".into();
        assert!(!sent.problem().unwrap().contains("QUJDREVGR0hJSktM"));
    }
}
