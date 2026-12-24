//! A command's output as lines: split however its writes fall, without the escapes and controls a terminal would take,
//! and each bounded.

use std::fmt::Write as _;

/// Most bytes kept of one line.
pub(crate) const LINE_MAX: usize = 8 * 1024;

/// Splits output into lines at `\n` and `\r`. A line without its end waits for it.
#[derive(Default)]
pub(crate) struct Splitter {
    /// The line begun, up to `LINE_MAX` bytes of it, and how many more it had.
    begun: Vec<u8>,
    over: usize,
}

impl Splitter {
    /// Adds what `bytes` ends to `lines`, but for blank lines.
    pub(crate) fn feed(&mut self, bytes: &[u8], lines: &mut Vec<String>) {
        let mut parts = bytes.split(|b| matches!(b, b'\n' | b'\r'));
        self.begin(parts.next().unwrap_or_default());
        for part in parts {
            self.finish(lines);
            self.begin(part);
        }
    }

    fn begin(&mut self, part: &[u8]) {
        let (kept, over) = part.split_at(part.len().min(LINE_MAX - self.begun.len()));
        self.begun.extend_from_slice(kept);
        self.over += over.len();
    }

    /// Ends the line begun, as when the command has exited.
    pub(crate) fn finish(&mut self, lines: &mut Vec<String>) {
        let mut line = clean(&self.begun);
        if self.over > 0 {
            let _ = write!(line, " [{} more bytes, not kept]", self.over);
        }
        self.begun.clear();
        self.over = 0;
        if !line.is_empty() {
            lines.push(line);
        }
    }

    /// The line begun and not ended, if any.
    pub(crate) fn unended(&self) -> Option<String> {
        Some(clean(&self.begun)).filter(|line| !line.is_empty())
    }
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
    out
}

/// Takes the rest of an escape sequence, whose `ESC` was just taken.
fn skip_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        // CSI, such as a colour: up to its final byte.
        Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
        // OSC, such as a title or a link: up to BEL or ESC \.
        Some(']') => {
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
        let text = "one\r\n\x1b[1;31mERROR\x1b[0m two é\n\n50%\r100%\r\n\x1b]8;;http://x\x07link\x1b]8;;\x1b\\ \x1b(Bend\nrest";
        let whole = ["one", "ERROR two é", "50%", "100%", "link end"];
        for size in 1..text.len() {
            let mut splitter = Splitter::default();
            let mut lines = Vec::new();
            for part in text.as_bytes().chunks(size) {
                splitter.feed(part, &mut lines);
            }
            assert_eq!(lines, whole, "in writes of {size}");
            assert_eq!(splitter.unended().as_deref(), Some("rest"));
        }
    }

    #[test]
    fn a_line_past_its_bound_says_what_it_lost() {
        let mut splitter = Splitter::default();
        let mut lines = Vec::new();
        for _ in 0..3 {
            splitter.feed(&[b'x'; LINE_MAX - 1], &mut lines);
        }
        splitter.feed(b"\nnext\n", &mut lines);
        assert_eq!(
            lines[0].len(),
            LINE_MAX + " [16381 more bytes, not kept]".len()
        );
        assert!(lines[0].ends_with("x [16381 more bytes, not kept]"));
        assert_eq!(lines[1], "next");
    }
}
