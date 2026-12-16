//! Screenshots: Android's raw `screencap` frame in, a small PNG out.
//!
//! `screencap` without `-p` writes a header and the pixels as they are. Encoding the full-size frame as PNG on the
//! device takes about three times as long as copying it, and a screenshot's longer edge is at most 1568 pixels, so the
//! frame is shrunk first and only what is shown is encoded.

use crate::deflate;
use crate::units::Rect;

/// A frame of RGB pixels, three bytes each, row after row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// Its width in pixels.
    pub width: u32,
    /// Its height in pixels.
    pub height: u32,
    /// `width * height * 3` bytes.
    pub rgb: Vec<u8>,
}

/// Reads the frame `screencap` writes without `-p` into `frame`, whose buffer is reused: width, height and pixel
/// format as little-endian `u32`s, on newer Androids a fourth for the colour space, then the pixels with no padding.
pub fn decode(raw: &[u8], frame: &mut Frame) -> Result<(), String> {
    let word = |at: usize| {
        raw.get(at..at + 4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let (Some(width), Some(height), Some(format)) = (word(0), word(4), word(8)) else {
        return Err(format!(
            "a screen capture of {} bytes has no header",
            raw.len()
        ));
    };
    let bytes_per_pixel = match format {
        1 | 2 => 4, // RGBA_8888, RGBX_8888
        3 => 3,     // RGB_888
        4 => 2,     // RGB_565
        other => {
            return Err(format!(
                "screen captures in pixel format {other} are not read"
            ));
        }
    };
    let pixels = usize::try_from(u64::from(width) * u64::from(height))
        .map_err(|_| "a screen capture is too large".to_owned())?;
    if pixels == 0 {
        return Err("a screen capture has no pixels".into());
    }
    let body = pixels * bytes_per_pixel;
    let Some(header @ (12 | 16)) = raw.len().checked_sub(body) else {
        return Err(format!(
            "a {width}x{height} screen capture should be {body} bytes and a header, not {}",
            raw.len()
        ));
    };
    let body = &raw[header..];
    let rgb = &mut frame.rgb;
    rgb.clear();
    rgb.reserve(pixels * 3);
    match bytes_per_pixel {
        4 => body
            .as_chunks::<4>()
            .0
            .iter()
            .for_each(|p| rgb.extend_from_slice(&p[..3])),
        3 => rgb.extend_from_slice(body),
        _ => body.as_chunks::<2>().0.iter().for_each(|p| {
            let v = u16::from_le_bytes([p[0], p[1]]);
            let (r, g, b) = ((v >> 11) & 0x1f, (v >> 5) & 0x3f, v & 0x1f);
            // Each channel widened to eight bits, its top bits repeated below.
            for (value, bits) in [(r, 5), (g, 6), (b, 5)] {
                let wide = (value << (8 - bits)) | (value >> (2 * bits - 8));
                rgb.push(u8::try_from(wide).unwrap_or(u8::MAX));
            }
        }),
    }
    frame.width = width;
    frame.height = height;
    Ok(())
}

/// The part `crop` of `frame`, shrunk to `width` by `height` by averaging
/// each block of pixels that becomes one. Never larger than `crop`.
pub fn shrink(frame: &Frame, crop: Rect, width: u32, height: u32) -> Frame {
    let crop = crop.within(frame.width, frame.height);
    let width = width.clamp(1, crop.width.max(1));
    let height = height.clamp(1, crop.height.max(1));
    let span = |i: u32, of: u32, from: u32, length: u32| {
        // The source pixels [start, end) that output pixel `i` of `of` covers.
        let start =
            from + u32::try_from(u64::from(i) * u64::from(length) / u64::from(of)).unwrap_or(0);
        let end = from
            + u32::try_from(u64::from(i + 1) * u64::from(length) / u64::from(of)).unwrap_or(length);
        (start, end.max(start + 1))
    };
    let stride = frame.width as usize * 3;
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height {
        let (top, bottom) = span(y, height, crop.y, crop.height);
        for x in 0..width {
            let (left, right) = span(x, width, crop.x, crop.width);
            let mut sum = [0u64; 3];
            for row in top..bottom {
                let start = row as usize * stride + left as usize * 3;
                let end = row as usize * stride + right as usize * 3;
                for pixel in frame.rgb[start..end].as_chunks::<3>().0 {
                    for (total, &value) in sum.iter_mut().zip(pixel) {
                        *total += u64::from(value);
                    }
                }
            }
            let count = u64::from(bottom - top) * u64::from(right - left);
            rgb.extend(
                sum.map(|total| u8::try_from((total + count / 2) / count).unwrap_or(u8::MAX)),
            );
        }
    }
    Frame { width, height, rgb }
}

/// `frame` as a PNG: 8-bit RGB, each row filtered the way that leaves it
/// smallest, compressed with zlib.
pub fn png(frame: &Frame) -> Vec<u8> {
    let stride = frame.width as usize * 3;
    let mut filtered = Vec::with_capacity((stride + 1) * frame.height as usize);
    let zero = vec![0u8; stride];
    let mut candidate = vec![0u8; stride];
    let mut best = vec![0u8; stride];
    for (index, row) in frame.rgb.chunks_exact(stride).enumerate() {
        let above = if index == 0 {
            &zero[..]
        } else {
            &frame.rgb[(index - 1) * stride..index * stride]
        };
        let mut best_kind = 0u8;
        let mut best_cost = u64::MAX;
        for kind in 0..=4u8 {
            for i in 0..stride {
                let left = if i >= 3 { row[i - 3] } else { 0 };
                let up = above[i];
                let corner = if i >= 3 { above[i - 3] } else { 0 };
                let predicted = match kind {
                    0 => 0,
                    1 => left,
                    2 => up,
                    3 => u8::try_from(u16::midpoint(u16::from(left), u16::from(up))).unwrap_or(0),
                    _ => paeth(left, up, corner),
                };
                candidate[i] = row[i].wrapping_sub(predicted);
            }
            // The usual heuristic: the smallest sum of bytes read as signed.
            let cost = candidate
                .iter()
                .map(|&b| u64::from(b.min(b.wrapping_neg())))
                .sum();
            if cost < best_cost {
                best_cost = cost;
                best_kind = kind;
                std::mem::swap(&mut best, &mut candidate);
            }
        }
        filtered.push(best_kind);
        filtered.extend_from_slice(&best);
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&frame.width.to_be_bytes());
    header.extend_from_slice(&frame.height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &header);
    chunk(&mut out, *b"IDAT", &deflate::zlib(&filtered));
    chunk(&mut out, *b"IEND", &[]);
    out
}

fn paeth(left: u8, up: u8, corner: u8) -> u8 {
    let (a, b, c) = (i16::from(left), i16::from(up), i16::from(corner));
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        left
    } else if pb <= pc {
        up
    } else {
        corner
    }
}

fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `bytes` in standard base64, padded.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let n = group
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= group.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The bytes of standard base64, padded or not; `None` when it is not base64.
pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let body = text.trim_end_matches('=').as_bytes();
    if text.len() - body.len() > 2 || body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    for group in body.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in group.iter().enumerate() {
            n |= digit(c)? << (18 - 6 * i);
        }
        for i in 0..group.len() - 1 {
            out.push((n >> (16 - 8 * i) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_goes_both_ways() {
        for text in ["", "a", "ab", "abc", "abcd", "zen_mode ✓ 2"] {
            assert_eq!(unbase64(&base64(text.as_bytes())).unwrap(), text.as_bytes());
        }
        assert_eq!(unbase64("Mg").unwrap(), b"2");
        assert!(unbase64("M").is_none());
        assert!(unbase64("M!==").is_none());
    }

    fn read(raw: &[u8]) -> Result<Frame, String> {
        let mut frame = Frame::default();
        decode(raw, &mut frame).map(|()| frame)
    }

    fn raw(width: u32, height: u32, format: u32, header: usize, pixel: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        for word in &[width, height, format, 0][..header / 4] {
            raw.extend_from_slice(&word.to_le_bytes());
        }
        for _ in 0..width * height {
            raw.extend_from_slice(pixel);
        }
        raw
    }

    #[test]
    fn a_capture_is_read_with_either_header_and_any_common_format() {
        for header in [12, 16] {
            let frame = read(&raw(3, 2, 1, header, &[10, 20, 30, 255])).unwrap();
            assert_eq!((frame.width, frame.height), (3, 2));
            assert_eq!(&frame.rgb[..3], &[10, 20, 30]);
            assert_eq!(frame.rgb.len(), 18);
        }
        let rgb888 = read(&raw(1, 1, 3, 16, &[1, 2, 3])).unwrap();
        assert_eq!(rgb888.rgb, vec![1, 2, 3]);
        // Pure red, green and blue in 5-6-5 widen to 255 in their channel.
        let red = read(&raw(1, 1, 4, 16, &0xf800u16.to_le_bytes())).unwrap();
        assert_eq!(red.rgb, vec![255, 0, 0]);
        let green = read(&raw(1, 1, 4, 16, &0x07e0u16.to_le_bytes())).unwrap();
        assert_eq!(green.rgb, vec![0, 255, 0]);
    }

    #[test]
    fn a_capture_that_does_not_add_up_is_refused() {
        assert!(read(&[1, 2, 3]).is_err());
        let mut short = raw(2, 2, 1, 16, &[0, 0, 0, 0]);
        short.pop();
        assert!(read(&short).unwrap_err().contains("should be 16 bytes"));
        assert!(
            read(&raw(1, 1, 9, 16, &[0, 0, 0, 0]))
                .unwrap_err()
                .contains("format 9")
        );
    }

    #[test]
    fn shrinking_averages_each_block() {
        // 4x2: left half black, right half white.
        let mut rgb = Vec::new();
        for _ in 0..2 {
            rgb.extend([0u8; 6]);
            rgb.extend([255u8; 6]);
        }
        let frame = Frame {
            width: 4,
            height: 2,
            rgb,
        };
        let half = shrink(&frame, Rect::of(0, 0, 4, 2), 2, 1);
        assert_eq!(half.rgb, vec![0, 0, 0, 255, 255, 255]);
        let one = shrink(&frame, Rect::of(0, 0, 4, 2), 1, 1);
        assert_eq!(one.rgb, vec![128, 128, 128]);
        let right = shrink(&frame, Rect::of(2, 0, 2, 2), 1, 1);
        assert_eq!(right.rgb, vec![255, 255, 255]);
        // Never grows past the crop.
        let same = shrink(&frame, Rect::of(0, 0, 4, 2), 400, 200);
        assert_eq!((same.width, same.height), (4, 2));
    }

    #[test]
    fn a_png_has_a_valid_signature_header_and_checksums() {
        let frame = Frame {
            width: 2,
            height: 1,
            rgb: vec![255, 0, 0, 0, 0, 255],
        };
        let png = png(&frame);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 2);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        // The CRC of an empty IEND chunk is fixed by the format.
        assert_eq!(&png[png.len() - 4..], &[0xae, 0x42, 0x60, 0x82]);
        // The pixels come back out of the zlib stream, each row behind its filter byte.
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        let data = deflate::tests::inflate(&png[41..41 + idat_len]);
        assert_eq!(data.len(), 7);
        assert!(data[0] <= 4);
    }

    #[test]
    fn base64_is_the_standard_alphabet_padded() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }
}
