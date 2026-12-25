//! The key escape syntax of `send`: `\e` Escape, `\r` Enter, `\n`, `\t`, `\\`, and `\xHH` for any
//! byte. Other characters stand for their UTF-8 bytes.

const ESCAPES: [(u8, u8); 5] = [
    (0x1b, b'e'),
    (b'\r', b'r'),
    (b'\n', b'n'),
    (b'\t', b't'),
    (b'\\', b'\\'),
];

/// The bytes `keys` stands for. A backslash must start one of the escapes.
pub fn unescape(keys: &str) -> Result<Vec<u8>, String> {
    let bytes = keys.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let next = bytes.get(i + 1).copied();
        if let Some(&(byte, _)) = ESCAPES.iter().find(|&&(_, name)| Some(name) == next) {
            out.push(byte);
            i += 2;
            continue;
        }
        let hex = keys
            .get(i + 2..i + 4)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (next, hex) {
            (Some(b'x'), Some(byte)) => {
                out.push(byte);
                i += 4;
            }
            _ => {
                return Err(format!(
                    "a backslash at byte {i} starts no escape; use \\e \\r \\n \\t \\\\ or \\xHH"
                ));
            }
        }
    }
    Ok(out)
}

/// `keys` with the arrows, Home and End as a program that asked for them in application form expects them: `ESC O` in
/// place of `ESC [`. A terminal's own keys follow what the program asked for, too.
pub fn application(keys: &[u8]) -> Vec<u8> {
    let mut out = keys.to_vec();
    for at in 2..out.len() {
        if let [0x1b, bracket @ b'[', b'A'..=b'D' | b'F' | b'H'] = &mut out[at - 2..=at] {
            *bracket = b'O';
        }
    }
    out
}

/// Writes `bytes` in escape syntax: the inverse of `unescape` for printable text and the named controls.
pub fn escape(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ESCAPES
                .iter()
                .find(|&&(byte, _)| u32::from(byte) == u32::from(ch))
            {
                Some(&(_, name)) => {
                    out.push('\\');
                    out.push(char::from(name));
                }
                None if ch.is_control() => {
                    let _ = write!(out, "\\x{:02x}", u32::from(ch));
                }
                None => out.push(ch),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_round_trip() {
        assert_eq!(unescape("ls\\r").unwrap(), b"ls\r");
        assert_eq!(
            unescape("\\e:q\\x21\\\\é").unwrap(),
            "\x1b:q!\\é".as_bytes()
        );
        assert_eq!(
            application(b"\x1b[A\x1b[H\x1b[5~\x1b[1;5A[B"),
            b"\x1bOA\x1bOH\x1b[5~\x1b[1;5A[B"
        );
        assert!(unescape("a\\q").unwrap_err().contains("byte 1"));
        assert!(unescape("\\x4").is_err());
        let all = "\\e\\r\\n\\t\\\\\\x01é\\xff";
        assert_eq!(escape(&unescape(all).unwrap()), all);
    }
}
