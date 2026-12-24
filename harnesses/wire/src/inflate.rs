//! gzip, deflate and a WebSocket's `permessage-deflate`, undone for what is shown.

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

/// A deflate stream read in pieces.
pub(crate) struct Inflate {
    state: Box<InflateState>,
    /// Whether it read what is not deflate, or came to its end.
    over: bool,
}

impl Inflate {
    pub(crate) fn new(format: DataFormat) -> Inflate {
        Inflate {
            state: InflateState::new_boxed(format),
            over: false,
        }
    }

    /// Reads `bytes`, and gives `take` what they hold in pieces; false when they cannot be read.
    pub(crate) fn read(&mut self, mut bytes: &[u8], mut take: impl FnMut(&[u8])) -> bool {
        let mut out = [0u8; 16 * 1024];
        loop {
            if self.over {
                return false;
            }
            let got = inflate(&mut self.state, bytes, &mut out, MZFlush::None);
            bytes = &bytes[got.bytes_consumed..];
            take(&out[..got.bytes_written]);
            match got.status {
                Ok(MZStatus::Ok) if got.bytes_consumed + got.bytes_written > 0 => {
                    if bytes.is_empty() && got.bytes_written < out.len() {
                        return true;
                    }
                }
                // Nothing more to read or write for now.
                Ok(MZStatus::Ok) | Err(miniz_oxide::MZError::Buf) => return true,
                Ok(MZStatus::StreamEnd) => {
                    self.over = true;
                    return true;
                }
                _ => self.over = true,
            }
        }
    }
}

/// What a body kept from its start holds, of at most `max` bytes, by its `content-encoding`. None when that is no
/// coding this knows, or the body is not in it.
pub(crate) fn body(coding: &str, bytes: &[u8], max: usize) -> Option<Vec<u8>> {
    let (format, bytes) = match coding {
        "gzip" | "x-gzip" => (DataFormat::Raw, gzip(bytes)?),
        "deflate" => (DataFormat::Zlib, bytes),
        _ => return None,
    };
    let mut out = Vec::new();
    let read = Inflate::new(format).read(bytes, |piece| {
        let room = max.saturating_sub(out.len()).min(piece.len());
        out.extend_from_slice(&piece[..room]);
    });
    (read || !out.is_empty()).then_some(out)
}

/// What follows a gzip header.
fn gzip(bytes: &[u8]) -> Option<&[u8]> {
    let flags = *bytes
        .get(3)
        .filter(|_| bytes.starts_with(&[0x1f, 0x8b, 8]))?;
    let mut rest = bytes.get(10..)?;
    if flags & 4 != 0 {
        let extra = usize::from(*rest.first()?) + 256 * usize::from(*rest.get(1)?);
        rest = rest.get(2 + extra..)?;
    }
    // A name and a comment, each up to a zero byte.
    for flag in [8, 16] {
        if flags & flag != 0 {
            rest = &rest[rest.iter().position(|&b| b == 0)? + 1..];
        }
    }
    if flags & 2 != 0 {
        rest.get(2..)
    } else {
        Some(rest)
    }
}
