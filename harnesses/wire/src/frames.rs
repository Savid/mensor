//! The messages of one direction of a WebSocket, read from its frames as they pass.

use miniz_oxide::DataFormat;

use crate::inflate::Inflate;

/// The most bytes of one message kept.
pub(crate) const MESSAGE_MAX: usize = 4 * 1024;

/// One message, or one ping, pong or close.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    /// `text`, `binary`, `ping`, `pong` or `close`.
    pub(crate) kind: &'static str,
    /// Its bytes on the wire.
    pub(crate) size: u64,
    /// Its first bytes, inflated if they were compressed; none if they could not be.
    pub(crate) start: Option<Vec<u8>>,
    /// Whether `start` is not all of it.
    pub(crate) cut: bool,
}

/// A frame's header once it has all come.
struct Frame {
    fin: bool,
    code: u8,
    mask: Option<[u8; 4]>,
    /// Bytes of its data read, and to come.
    read: u64,
    left: u64,
}

/// A message whose frames are still coming.
struct Partial {
    message: Message,
    deflated: bool,
}

impl Partial {
    /// Adds `data`, unmasked, inflating it if the message is compressed.
    fn add(&mut self, data: &[u8], inflate: Option<&mut Inflate>) {
        let Some(start) = &mut self.message.start else {
            return;
        };
        let cut = &mut self.message.cut;
        let mut keep = |piece: &[u8]| {
            let room = (MESSAGE_MAX - start.len()).min(piece.len());
            start.extend_from_slice(&piece[..room]);
            *cut |= room < piece.len();
        };
        let read = match inflate {
            _ if !self.deflated => {
                keep(data);
                true
            }
            Some(inflate) => inflate.read(data, keep),
            None => false,
        };
        if !read {
            self.message.start = None;
        }
    }
}

/// One direction's frames.
pub(crate) struct Frames {
    head: Vec<u8>,
    frame: Option<Frame>,
    /// The message whose frames may have a control frame between them, and that control frame.
    message: Option<Partial>,
    control: Option<Partial>,
    inflate: Option<Inflate>,
}

impl Frames {
    /// Frames, whose messages may be compressed if the two ends agreed to `permessage-deflate`.
    pub(crate) fn new(deflate: bool) -> Frames {
        Frames {
            head: Vec::new(),
            frame: None,
            message: None,
            control: None,
            inflate: deflate.then(|| Inflate::new(DataFormat::Raw)),
        }
    }

    /// Reads the next bytes, and gives each message they end.
    pub(crate) fn read(&mut self, mut bytes: &[u8]) -> Vec<Message> {
        let mut done = Vec::new();
        loop {
            let Some(frame) = &mut self.frame else {
                let Some((&first, rest)) = bytes.split_first() else {
                    return done;
                };
                self.head.push(first);
                bytes = rest;
                if let Some(frame) = header(&self.head) {
                    self.begin(&frame);
                    self.frame = Some(frame);
                    self.head.clear();
                }
                continue;
            };
            let used = usize::try_from(frame.left)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            if used == 0 && frame.left > 0 {
                return done;
            }
            let mut data = bytes[..used].to_vec();
            if let Some(mask) = frame.mask {
                for (at, byte) in (frame.read..).zip(&mut data) {
                    *byte ^= mask[usize::try_from(at % 4).unwrap_or_default()];
                }
            }
            bytes = &bytes[used..];
            frame.read += used as u64;
            frame.left -= used as u64;
            let (control, fin, over) = (frame.code >= 8, frame.fin, frame.left == 0);
            let partial = if control {
                &mut self.control
            } else {
                &mut self.message
            };
            if let Some(partial) = partial {
                partial.message.size += used as u64;
                partial.add(&data, self.inflate.as_mut());
                if over && fin && partial.deflated {
                    // The end of the block the sender left out.
                    partial.add(&[0, 0, 0xff, 0xff], self.inflate.as_mut());
                }
            }
            if over {
                self.frame = None;
                if fin {
                    done.extend(partial.take().map(|p| p.message));
                }
            }
        }
    }

    fn begin(&mut self, frame: &Frame) {
        let kind = match frame.code & 0x0f {
            0 => return,
            1 => "text",
            8 => "close",
            9 => "ping",
            10 => "pong",
            _ => "binary",
        };
        let partial = Partial {
            message: Message {
                kind,
                size: 0,
                start: Some(Vec::new()),
                cut: false,
            },
            deflated: self.head[0] & 0x40 != 0,
        };
        if frame.code >= 8 {
            self.control = Some(partial);
        } else {
            self.message = Some(partial);
        }
    }
}

/// The frame header `head` is, or none while more must come.
fn header(head: &[u8]) -> Option<Frame> {
    let second = *head.get(1)?;
    let long = match second & 0x7f {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    let mask = if second & 0x80 != 0 { 4 } else { 0 };
    if head.len() < 2 + long + mask {
        return None;
    }
    let left = match long {
        0 => u64::from(second & 0x7f),
        _ => (head[2..2 + long].iter()).fold(0, |n, &b| n << 8 | u64::from(b)),
    };
    Some(Frame {
        fin: head[0] & 0x80 != 0,
        code: head[0] & 0x0f,
        mask: head[2 + long..].try_into().ok(),
        read: 0,
        left,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: &'static str, size: u64, start: &[u8]) -> Message {
        Message {
            kind,
            size,
            start: Some(start.to_vec()),
            cut: false,
        }
    }

    #[test]
    fn messages_are_read_from_frames_however_they_are_split() {
        // RFC 6455's own examples: a masked "Hello", then "Hello" in two frames with a ping between, then a close.
        let stream = b"\x81\x85\x37\xfa\x21\x3d\x7f\x9f\x4d\x51\x58\x01\x03Hel\x89\x02hi\x80\x02lo\x88\x05\x0f\xa0bye";
        for size in 1..=stream.len() {
            let mut frames = Frames::new(false);
            let read: Vec<_> = stream.chunks(size).flat_map(|p| frames.read(p)).collect();
            let want = [
                message("text", 5, b"Hello"),
                message("ping", 2, b"hi"),
                message("text", 5, b"Hello"),
                message("close", 5, b"\x0f\xa0bye"),
            ];
            assert_eq!(read, want, "in pieces of {size}");
        }
    }

    #[test]
    fn compressed_messages_are_inflated_with_what_came_before() {
        // RFC 7692's examples: "Hello", then "Hello" again as a reference to the first.
        let stream = b"\xc1\x07\xf2\x48\xcd\xc9\xc9\x07\x00\xc1\x05\xf2\x00\x11\x00\x00";
        for size in 1..=stream.len() {
            let mut frames = Frames::new(true);
            let read: Vec<_> = stream.chunks(size).flat_map(|p| frames.read(p)).collect();
            let want = [message("text", 7, b"Hello"), message("text", 5, b"Hello")];
            assert_eq!(read, want, "in pieces of {size}");
        }
    }

    #[test]
    fn a_long_message_is_counted_whole_and_kept_to_a_bound() {
        let mut stream = vec![0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0];
        stream.extend(vec![7; 65536]);
        stream.extend(b"\x81\x02ok");
        let read = Frames::new(false).read(&stream);
        assert_eq!((read[0].size, read[0].cut), (65536, true));
        assert_eq!(read[0].start.as_ref().unwrap().len(), MESSAGE_MAX);
        assert_eq!(read[1], message("text", 2, b"ok"));
    }
}
