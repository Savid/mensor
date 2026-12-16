//! What an image's own bytes say it is: its format and size, read from its
//! header and nothing more.

/// What the header of an image says: its media type, width and height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) media_type: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// The header of `bytes`, if they start as a PNG, JPEG or WebP image.
pub(crate) fn header(bytes: &[u8]) -> Option<Header> {
    png(bytes).or_else(|| jpeg(bytes)).or_else(|| webp(bytes))
}

fn header_of(media_type: &'static str, width: u32, height: u32) -> Header {
    Header {
        media_type,
        width,
        height,
    }
}

fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at + 2)?;
    Some(u32::from(u16::from_be_bytes([pair[0], pair[1]])))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([four[0], four[1], four[2], four[3]]))
}

fn le16(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at + 2)?;
    Some(u32::from(u16::from_le_bytes([pair[0], pair[1]])))
}

fn le24(bytes: &[u8], at: usize) -> Option<u32> {
    let three = bytes.get(at..at + 3)?;
    Some(u32::from_le_bytes([three[0], three[1], three[2], 0]))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([four[0], four[1], four[2], four[3]]))
}

/// A PNG: its signature, then the IHDR chunk, which must come first.
fn png(bytes: &[u8]) -> Option<Header> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    Some(header_of("image/png", be32(bytes, 16)?, be32(bytes, 20)?))
}

/// A JPEG: the markers after its start, each with its length, up to the
/// first start of frame, which holds the size.
fn jpeg(bytes: &[u8]) -> Option<Header> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        // Any number of 0xFF may pad a marker.
        while *bytes.get(at)? == 0xFF {
            at += 1;
        }
        let marker = *bytes.get(at)?;
        at += 1;
        match marker {
            // Markers that stand alone, with no length.
            0x01 | 0xD0..=0xD7 => {}
            // The end of the image, or its scan, before any frame.
            0xD9 | 0xDA => return None,
            // A start of frame: every 0xCn but DHT, JPG and DAC.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return Some(header_of(
                    "image/jpeg",
                    be16(bytes, at + 5)?,
                    be16(bytes, at + 3)?,
                ));
            }
            _ => {
                let length = usize::try_from(be16(bytes, at)?).ok()?;
                if length < 2 {
                    return None;
                }
                at += length;
            }
        }
    }
}

/// A WebP: a RIFF of WEBP, whose first chunk is a lossy (`VP8 `),
/// lossless (`VP8L`) or extended (`VP8X`) image.
fn webp(bytes: &[u8]) -> Option<Header> {
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let (width, height) = match bytes.get(12..16)? {
        b"VP8 " => {
            if bytes.get(23..26)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            (le16(bytes, 26)? & 0x3FFF, le16(bytes, 28)? & 0x3FFF)
        }
        b"VP8L" => {
            if *bytes.get(20)? != 0x2F {
                return None;
            }
            let bits = le32(bytes, 21)?;
            ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
        }
        b"VP8X" => (le24(bytes, 24)? + 1, le24(bytes, 27)? + 1),
        _ => return None,
    };
    Some(header_of("image/webp", width, height))
}

/// The smallest bytes [`header`] reads as a PNG of this size: for tests.
#[cfg(test)]
pub(crate) fn png_stub(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jpeg_says_its_size_after_any_markers() {
        // SOI, APP0 of 16 bytes, padding, a restart marker, SOF2 of 200x100.
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(&[0; 14]);
        bytes.extend_from_slice(&[0xFF, 0xFF, 0xD0, 0xFF, 0xC2, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&[0x00, 0x64, 0x00, 0xC8, 0x03]);
        assert_eq!(header(&bytes), Some(header_of("image/jpeg", 200, 100)));
        // A DHT is no frame, and an empty segment is passed over.
        let sof = [0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x64, 0x00, 0xC8, 0x03];
        let dht = [&[0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x08][..], &[1; 6], &sof].concat();
        assert_eq!(header(&dht), Some(header_of("image/jpeg", 200, 100)));
        let empty = [&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02][..], &sof].concat();
        assert_eq!(header(&empty), Some(header_of("image/jpeg", 200, 100)));
        // A scan before any frame, or a cut, is no JPEG.
        let scan = [&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02][..], &sof].concat();
        assert_eq!(header(&scan), None);
        assert_eq!(header(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01]), None);
        assert_eq!(header(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x40, 0, 0]), None);
        assert_eq!(header(&[0xFF, 0xD8, 0x00]), None);
    }

    #[test]
    fn a_webp_says_its_size_in_each_form() {
        let riff = |chunk: &[u8], rest: &[u8]| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            bytes.extend_from_slice(chunk);
            bytes.extend_from_slice(&[0; 4]);
            bytes.extend_from_slice(rest);
            bytes
        };
        let lossy = riff(
            b"VP8 ",
            &[0, 0, 0, 0x9D, 0x01, 0x2A, 0x20, 0x03, 0x58, 0x02],
        );
        assert_eq!(header(&lossy), Some(header_of("image/webp", 800, 600)));
        // 800x600 as width-1 and height-1 in 14 bits each.
        let bits: u32 = 0x31f | (0x257 << 14);
        let mut lossless = vec![0x2F];
        lossless.extend_from_slice(&bits.to_le_bytes());
        let lossless = riff(b"VP8L", &lossless);
        assert_eq!(header(&lossless), Some(header_of("image/webp", 800, 600)));
        let extended = riff(b"VP8X", &[0, 0, 0, 0, 0x1F, 0x03, 0, 0x57, 0x02, 0]);
        assert_eq!(header(&extended), Some(header_of("image/webp", 800, 600)));
        let mut wave = lossy.clone();
        wave[8..12].copy_from_slice(b"WAVE");
        assert_eq!(header(&wave), None);
        assert_eq!(header(&riff(b"VP8 ", &[0; 10])), None);
        assert_eq!(header(&riff(b"ALPH", &[0; 10])), None);
    }

    /// How each format starts, up to where its size is read.
    const STARTS: [&[u8]; 9] = [
        b"\x89PNG\r\n\x1a\n",
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR",
        &[0xFF, 0xD8],
        &[0xFF, 0xD8, 0xFF, 0xC0],
        &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0, 0, 0xFF, 0xC2],
        b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9D\x01\x2A",
        b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2F",
        b"RIFF\0\0\0\0WEBPVP8X",
        b"",
    ];

    proptest::proptest! {
        #![proptest_config(crate::tests::config())]

        /// A hand sends any bytes it likes: none panics the reader, however
        /// a header starts or is cut; bytes that start as no format are no
        /// image; and a PNG of any size is read as that size, or cut before
        /// it, as none.
        #[test]
        fn any_bytes_are_read_without_a_panic(
            start in proptest::sample::select(STARTS.as_slice()),
            tail in proptest::collection::vec(proptest::num::u8::ANY, 0..32),
            width in 1..u32::MAX,
            height in 1..u32::MAX,
            cut in 0..40usize,
        ) {
            let bytes = [start, tail.as_slice()].concat();
            let read = header(&bytes);
            let known = [&b"\x89PNG"[..], &[0xFF, 0xD8], b"RIFF"];
            if !known.iter().any(|magic| bytes.starts_with(magic)) {
                assert_eq!(read, None);
            }
            if read.is_some_and(|read| read.media_type == "image/png") {
                assert_eq!(&bytes[12..16], b"IHDR");
            }
            let png = png_stub(width, height);
            let whole = header_of("image/png", width, height);
            assert_eq!(header(&png), Some(whole));
            let cut = cut.min(png.len());
            let expected = (cut >= 24).then_some(whole);
            assert_eq!(header(&png[..cut]), expected);
        }
    }
}
