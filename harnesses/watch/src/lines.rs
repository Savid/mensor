//! A command's output as lines: split however its writes fall, without the escapes and controls a terminal would take,
//! and none longer than a bound.

use std::time::Instant;

/// Most bytes of output taken as one line. A longer one is taken in pieces, so that all of it is looked at.
pub(crate) const LINE_MAX: usize = 64 * 1024;

/// Splits output into lines at `\n` and `\r`.
#[derive(Default)]
pub(crate) struct Splitter {
    /// The line begun and not ended, and since when.
    begun: Vec<u8>,
    pub(crate) since: Option<Instant>,
}

impl Splitter {
    /// Adds what `bytes` ends to `lines`, but for blank lines.
    pub(crate) fn feed(&mut self, bytes: &[u8], lines: &mut Vec<String>) {
        let mut since = self.since;
        let mut parts = bytes.split(|b| matches!(b, b'\n' | b'\r'));
        self.begin(parts.next().unwrap_or_default(), lines);
        for part in parts {
            self.end(lines);
            self.begin(part, lines);
            since = None;
        }
        let begun = !self.begun.is_empty();
        self.since = begun.then(|| since.unwrap_or_else(Instant::now));
    }

    fn begin(&mut self, mut part: &[u8], lines: &mut Vec<String>) {
        while self.begun.len() + part.len() > LINE_MAX {
            let (piece, rest) = part.split_at(LINE_MAX - self.begun.len());
            self.begun.extend_from_slice(piece);
            part = rest;
            let next = self
                .begun
                .split_off(self.begun.len() - unfinished(&self.begun));
            self.end(lines);
            self.begun = next;
        }
        self.begun.extend_from_slice(part);
    }

    /// Takes the line begun as a whole one, as when the command has exited or waits for an answer.
    pub(crate) fn end(&mut self, lines: &mut Vec<String>) {
        let line = clean(&self.begun);
        self.begun.clear();
        self.since = None;
        if !line.is_empty() {
            lines.push(line);
        }
    }
}

/// How many bytes at the end of `raw` begin a character that goes on after it.
fn unfinished(raw: &[u8]) -> usize {
    let tail = raw.iter().rev().take(3);
    for (i, byte) in (1..).zip(tail) {
        let whole = match byte {
            0x80..=0xbf => continue,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        return if whole > i { i } else { 0 };
    }
    0
}

/// `raw` as text, without ANSI escapes, control characters but tab, and trailing space.
fn clean(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => skip_escape(&mut chars),
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.truncate(out.trim_end().len());
    // What a line is kept for is counted by its length.
    if out.capacity() > out.len() + 64 {
        out.shrink_to_fit();
    }
    out
}

/// Takes the rest of an escape sequence, whose `ESC` was just taken.
fn skip_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        // CSI, such as a colour: up to its final byte.
        Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
        // OSC, such as a title or a link, and DCS, SOS, PM and APC: up to BEL or ESC \.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(c) = chars.next() {
                if c == '\u{1b}' {
                    chars.next();
                }
                if matches!(c, '\u{7}' | '\u{1b}') {
                    break;
                }
            }
        }
        // A sequence with intermediate bytes, such as a character set's.
        Some(' '..='/') => while chars.next().is_some_and(|c| (' '..='/').contains(&c)) {},
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_whole_however_its_writes_fall() {
        let text = "one\r\n\x1b[1;31mERROR\x1b[0m two é\n\n50%\r100%\r\n\x1b]8;;http://x\x07link\x1b]8;;\x1b\\ \x1b(Bend\n\x1bPq#0\x1b\\rest";
        let whole = ["one", "ERROR two é", "50%", "100%", "link end", "rest"];
        for size in 1..text.len() {
            let mut splitter = Splitter::default();
            let mut lines = Vec::new();
            for part in text.as_bytes().chunks(size) {
                splitter.feed(part, &mut lines);
            }
            splitter.end(&mut lines);
            assert_eq!(lines, whole, "in writes of {size}");
        }
    }

    #[test]
    fn nothing_of_a_long_line_is_left_out() {
        let long = format!("x{}ERROR", "é".repeat(LINE_MAX));
        for size in [1000, LINE_MAX, 3 * LINE_MAX] {
            let mut splitter = Splitter::default();
            let mut lines = Vec::new();
            for part in long.as_bytes().chunks(size) {
                splitter.feed(part, &mut lines);
            }
            splitter.feed(b"\nnext\n", &mut lines);
            assert_eq!(lines.pop().as_deref(), Some("next"));
            assert_eq!(lines.concat(), long, "in writes of {size}");
            assert!(lines.iter().all(|line| line.len() <= LINE_MAX));
        }
    }
}
