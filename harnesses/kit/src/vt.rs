//! A VT100/xterm screen emulator: enough of the protocol for shells, line-oriented programs and full-screen terminal
//! programs, on a screen of any size within the grid's limits.
//!
//! Besides the screen it keeps, each bounded: the operating-system commands (OSC) the program sent, such as a title or
//! a shell's semantic-prompt marks; the text of rows that scrolled off the top; and the answers to the program's
//! queries (cursor position, device attributes), which the caller writes back to the program.

use std::collections::VecDeque;

use crate::grid::{Cell, Colour, Grid, Pos};

/// Longest escape sequence kept; a longer one is dropped. It also bounds the parameters one sequence carries.
const ESCAPE_MAX: usize = 64;
/// Longest OSC payload kept, in bytes; a longer one is dropped whole.
pub const OSC_MAX: usize = 4096;
/// Most OSC payloads held until taken; the oldest is dropped past it.
pub const OSCS_MAX: usize = 64;
/// Most scrolled-off rows held until taken; the oldest is dropped past it.
pub const SCROLLED_MAX: usize = 2000;
/// Most answer bytes held until taken.
const ANSWERS_MAX: usize = 256;

/// The characters the DEC special graphics set redraws in line-drawing mode, and what it draws for each, in the
/// same order.
const DEC_FROM: &str = "`afgjklmnopqrstuvwxyz{|}~";
const DEC_TO: &str = "◆▒°±┘┐┌└┼⎺⎻─⎼⎽├┤┴┬│≤≥π≠£·";

/// The character the DEC special graphics set draws for `ch`; other characters are unchanged.
fn dec_graphics(ch: char) -> char {
    DEC_FROM
        .find(ch)
        .and_then(|i| DEC_TO.chars().nth(i))
        .unwrap_or(ch)
}

/// The attributes new characters are written with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Attr {
    fg: Colour,
    bold: bool,
    rev: bool,
}

/// Stands in for a non-ASCII character inside an escape sequence, which no sequence uses.
const FOREIGN: u8 = 0x80;

/// The numeric parameters of one control sequence. An empty or non-numeric parameter reads as 0, as does any
/// past the last.
struct Params {
    nums: [u32; ESCAPE_MAX],
    len: usize,
    /// The private-mode marker leading the parameters, such as `?` or `>`, if any.
    private: Option<u8>,
}

impl Params {
    /// Parses the bytes between `[` and the final byte.
    fn parse(raw: &[u8]) -> Params {
        let start = raw
            .iter()
            .position(|b| !b"?>=!".contains(b))
            .unwrap_or(raw.len());
        let mut p = Params {
            nums: [0; ESCAPE_MAX],
            len: 0,
            private: raw.first().copied().filter(|_| start > 0),
        };
        for (num, part) in p.nums.iter_mut().zip(raw[start..].split(|&b| b == b';')) {
            if part.iter().all(u8::is_ascii_digit) {
                *num = part.iter().fold(0u32, |n, &d| {
                    n.saturating_mul(10).saturating_add(u32::from(d - b'0'))
                });
            }
            p.len += 1;
        }
        p
    }

    fn get(&self, i: usize) -> u32 {
        self.nums.get(i).copied().unwrap_or(0)
    }
}

/// A string sequence in progress: an OSC, whose payload is kept, or a DCS, APC, PM or SOS, which is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Text {
    None,
    Osc,
    Ignored,
}

/// The emulator: a grid, a cursor and the parser state between `feed` calls.
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a terminal mode or parser state that changes on its own"
)]
pub struct Vt {
    grid: Grid,
    cursor: Pos,
    attr: Attr,
    top: u16,
    bottom: u16,
    wrap: bool,
    saved: (Pos, Attr),
    dec: bool,
    escaping: bool,
    esc: [u8; ESCAPE_MAX],
    esc_len: usize,
    utf8: [u8; 4],
    utf8_len: usize,
    complete: bool,
    touched: Vec<u64>,
    text: Text,
    /// An Escape inside a string sequence, which a `\` makes its terminator.
    text_esc: bool,
    osc: Vec<u8>,
    osc_over: bool,
    oscs: VecDeque<String>,
    scrolled: VecDeque<String>,
    scrolled_dropped: u64,
    answers: Vec<u8>,
}

impl Vt {
    /// A blank screen of `rows` by `cols` (clamped to the grid's limits) with the cursor home and every row touched.
    pub fn new(rows: u16, cols: u16) -> Vt {
        let grid = Grid::new(rows, cols);
        let words = usize::from(grid.rows()).div_ceil(64);
        let mut vt = Vt {
            bottom: grid.rows() - 1,
            grid,
            cursor: Pos::new(0, 0),
            attr: Attr::default(),
            top: 0,
            wrap: false,
            saved: (Pos::new(0, 0), Attr::default()),
            dec: false,
            escaping: false,
            esc: [0; ESCAPE_MAX],
            esc_len: 0,
            utf8: [0; 4],
            utf8_len: 0,
            complete: false,
            touched: vec![0; words],
            text: Text::None,
            text_esc: false,
            osc: Vec::with_capacity(256),
            osc_over: false,
            oscs: VecDeque::with_capacity(OSCS_MAX),
            scrolled: VecDeque::new(),
            scrolled_dropped: 0,
            answers: Vec::with_capacity(ANSWERS_MAX),
        };
        vt.touch_all();
        vt
    }

    /// Clears the screen and all parser state, as after a terminal reset, keeping the size. What was queued for the
    /// caller (OSCs, scrolled rows, answers) stays queued.
    pub fn reset(&mut self) {
        let mut fresh = Vt::new(self.grid.rows(), self.grid.cols());
        std::mem::swap(&mut fresh.oscs, &mut self.oscs);
        std::mem::swap(&mut fresh.scrolled, &mut self.scrolled);
        std::mem::swap(&mut fresh.answers, &mut self.answers);
        fresh.scrolled_dropped = self.scrolled_dropped;
        *self = fresh;
    }

    /// Interprets terminal output. UTF-8 split across calls is carried over; invalid UTF-8 becomes U+FFFD.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    /// The screen's cells.
    pub fn grid(&self) -> &Grid {
        &self.grid
    }

    /// Where the cursor is.
    pub fn cursor(&self) -> Pos {
        self.cursor
    }

    /// Whether the whole screen has been cleared since the last reset, so every cell is current.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Marks every row untouched.
    pub fn clear_touched(&mut self) {
        self.touched.fill(0);
    }

    /// Whether row `y` was written since `clear_touched`.
    pub fn touched(&self, y: u16) -> bool {
        let y = usize::from(y);
        self.touched
            .get(y / 64)
            .is_some_and(|w| w & (1 << (y % 64)) != 0)
    }

    /// The rows written since `clear_touched`, top to bottom.
    pub fn touched_rows(&self) -> impl Iterator<Item = u16> + '_ {
        (0..self.grid.rows()).filter(|&y| self.touched(y))
    }

    /// Takes the OSC payloads received since the last take, oldest first: `0;title`, `7;file://host/path`,
    /// `133;D;0` and so on.
    pub fn take_oscs(&mut self) -> impl Iterator<Item = String> + '_ {
        self.oscs.drain(..)
    }

    /// Takes the rows that scrolled off the top since the last take, oldest first, without trailing blanks, and how
    /// many more were dropped for want of room.
    pub fn take_scrolled(&mut self) -> (Vec<String>, u64) {
        let dropped = std::mem::take(&mut self.scrolled_dropped);
        (self.scrolled.drain(..).collect(), dropped)
    }

    /// Takes the bytes the program's queries are answered with, to write back to it.
    pub fn take_answers(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.answers)
    }

    /// Decodes one byte of UTF-8. A byte that cannot continue the pending sequence ends it as one U+FFFD and is
    /// then decoded afresh.
    fn byte(&mut self, b: u8) {
        if self.utf8_len == 0 && b.is_ascii() {
            self.char(char::from(b));
            return;
        }
        self.utf8[self.utf8_len] = b;
        self.utf8_len += 1;
        match std::str::from_utf8(&self.utf8[..self.utf8_len]).map(|s| s.chars().next()) {
            Ok(ch) => {
                self.utf8_len = 0;
                self.char(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            // The start of a valid sequence waits for the rest.
            Err(e) if e.error_len().is_none() => {}
            Err(_) => {
                let pending = self.utf8_len > 1;
                self.utf8_len = 0;
                self.char(char::REPLACEMENT_CHARACTER);
                if pending {
                    self.byte(b);
                }
            }
        }
    }

    fn char(&mut self, ch: char) {
        if self.text != Text::None {
            self.string_char(ch);
            return;
        }
        match ch {
            // An Escape starts a sequence, abandoning any unfinished one; CAN and SUB cancel one. Other controls
            // take effect without ending a sequence, and DEL is ignored, as on a hardware terminal.
            '\x1b' => {
                self.escaping = true;
                self.esc_len = 0;
            }
            '\x18' | '\x1a' => self.end_escape(),
            '\x7f' => {}
            '\x00'..='\x1f' => self.control(ch),
            _ if self.escaping => {
                self.esc[self.esc_len] = if ch.is_ascii() { ch as u8 } else { FOREIGN };
                self.esc_len += 1;
                self.escape();
            }
            _ => self.put(ch),
        }
    }

    /// One character of a string sequence, which BEL or ST (`ESC \`) ends.
    fn string_char(&mut self, ch: char) {
        if self.text_esc {
            self.text_esc = false;
            if ch == '\\' {
                self.end_string();
                return;
            }
            // Any other Escape starts a new sequence and abandons the string.
            self.abandon_string();
            self.escaping = true;
            self.esc_len = 0;
            self.char(ch);
            return;
        }
        match ch {
            '\x07' => self.end_string(),
            '\x1b' => self.text_esc = true,
            '\x18' | '\x1a' => self.abandon_string(),
            _ if self.text == Text::Osc => {
                let mut buf = [0u8; 4];
                let bytes = ch.encode_utf8(&mut buf).as_bytes();
                if self.osc.len() + bytes.len() <= OSC_MAX {
                    self.osc.extend_from_slice(bytes);
                } else {
                    self.osc_over = true;
                }
            }
            _ => {}
        }
    }

    fn end_string(&mut self) {
        if self.text == Text::Osc && !self.osc_over {
            if self.oscs.len() == OSCS_MAX {
                self.oscs.pop_front();
            }
            self.oscs
                .push_back(String::from_utf8_lossy(&self.osc).into_owned());
        }
        self.abandon_string();
    }

    fn abandon_string(&mut self) {
        self.text = Text::None;
        self.text_esc = false;
        self.osc.clear();
        self.osc_over = false;
    }

    fn end_escape(&mut self) {
        self.escaping = false;
        self.esc_len = 0;
    }

    fn touch(&mut self, row: u16) {
        let y = usize::from(row);
        if let Some(w) = self.touched.get_mut(y / 64) {
            *w |= 1 << (y % 64);
        }
    }

    fn touch_all(&mut self) {
        for y in 0..self.grid.rows() {
            self.touch(y);
        }
    }

    fn last_row(&self) -> u16 {
        self.grid.rows() - 1
    }

    fn last_col(&self) -> u16 {
        self.grid.cols() - 1
    }

    fn move_to(&mut self, y: usize, x: usize) {
        let y = u16::try_from(y).unwrap_or(u16::MAX).min(self.last_row());
        let x = u16::try_from(x).unwrap_or(u16::MAX).min(self.last_col());
        self.cursor = Pos::new(y, x);
    }

    fn put(&mut self, ch: char) {
        let ch = if self.dec { dec_graphics(ch) } else { ch };
        if self.wrap {
            self.cursor.x = 0;
            self.linefeed();
        }
        let (y, x) = (self.cursor.y, self.cursor.x);
        let Attr { fg, bold, rev } = self.attr;
        if let Some(cell) = self.grid.row_mut(y).get_mut(usize::from(x)) {
            *cell = Cell { ch, fg, bold, rev };
        }
        self.touch(y);
        if x == self.last_col() {
            self.wrap = true;
        } else {
            self.cursor.x += 1;
        }
    }

    fn control(&mut self, ch: char) {
        match ch {
            '\r' => {
                self.cursor.x = 0;
                self.wrap = false;
            }
            '\n' | '\x0b' | '\x0c' => self.linefeed(),
            '\x08' => {
                self.cursor.x = self.cursor.x.saturating_sub(1);
                self.wrap = false;
            }
            '\t' => self.cursor.x = ((self.cursor.x / 8 + 1) * 8).min(self.last_col()),
            '\x0e' => self.dec = true,
            '\x0f' => self.dec = false,
            _ => {}
        }
    }

    fn linefeed(&mut self) {
        self.wrap = false;
        if self.cursor.y == self.bottom {
            self.scroll(self.top, 1, true);
        } else if self.cursor.y < self.last_row() {
            self.cursor.y += 1;
        }
    }

    /// Blanks columns `x0..x1` of row `y`, stopping at the row's end.
    fn blank(&mut self, y: u16, x0: usize, x1: usize) {
        self.touch(y);
        let row = self.grid.row_mut(y);
        let x1 = x1.min(row.len());
        if let Some(cells) = row.get_mut(x0.min(x1)..x1) {
            cells.fill(Cell::BLANK);
        }
    }

    fn blank_rows(&mut self, from: u16, to: u16) {
        for y in from..to {
            self.blank(y, 0, usize::MAX);
        }
    }

    /// Scrolls the rows from `top` to the bottom of the scroll region up by `n`, or down when not `up`, blanking
    /// the rows uncovered. Rows scrolled off the top of the whole screen are kept for `take_scrolled`.
    fn scroll(&mut self, top: u16, n: usize, up: bool) {
        let bottom = self.bottom;
        if top > bottom {
            return;
        }
        let n = n.min(usize::from(bottom - top) + 1);
        if up && top == 0 {
            let mut row = String::new();
            for y in (0..=bottom).take(n) {
                self.grid.row_text(y, &mut row);
                if self.scrolled.len() == SCROLLED_MAX {
                    self.scrolled.pop_front();
                    self.scrolled_dropped += 1;
                }
                self.scrolled.push_back(row.trim_end().to_owned());
            }
        }
        for y in top..=bottom {
            self.touch(y);
        }
        let cols = usize::from(self.grid.cols());
        let rows = self.grid.rows_mut(top, bottom);
        shift(rows, n * cols, up, Cell::BLANK);
    }

    fn escape(&mut self) {
        match self.esc[..self.esc_len] {
            // These start longer sequences.
            [b'[' | b'(' | b')' | b'#' | b'%'] => return,
            [b']'] => self.text = Text::Osc,
            [b'P' | b'_' | b'^' | b'X'] => self.text = Text::Ignored,
            [b'7'] => self.saved = (self.cursor, self.attr),
            [b'8'] => {
                (self.cursor, self.attr) = self.saved;
                self.wrap = false;
            }
            [b'D'] => self.linefeed(),
            [b'E'] => {
                self.cursor.x = 0;
                self.linefeed();
            }
            // Reverse index: up a row, scrolling down at the top of the scroll region.
            [b'M'] => {
                self.wrap = false;
                if self.cursor.y == self.top {
                    self.scroll(self.top, 1, false);
                } else {
                    self.cursor.y = self.cursor.y.saturating_sub(1);
                }
            }
            [b'c'] => {
                self.reset();
                self.complete = true;
            }
            [b'(', set] => self.dec = set == b'0',
            [b'[', .., last @ b'@'..=b'~'] => {
                let params = Params::parse(&self.esc[1..self.esc_len - 1]);
                self.csi(&params, last);
            }
            // A control sequence continues to its final byte unless it grows too long.
            [b'[', ..] if self.esc_len < ESCAPE_MAX => return,
            _ => {}
        }
        self.end_escape();
    }

    fn answer(&mut self, bytes: &[u8]) {
        if self.answers.len() + bytes.len() <= ANSWERS_MAX {
            self.answers.extend_from_slice(bytes);
        }
    }

    fn csi(&mut self, p: &Params, final_byte: u8) {
        // Every sequence but a colour change ends a pending wrap at the last column.
        if final_byte != b'm' {
            self.wrap = false;
        }
        let Pos { y: cy, x: cx } = self.cursor;
        let (y, x) = (usize::from(cy), usize::from(cx));
        let rows = self.grid.rows();
        // A count or a 1-based coordinate, where 0 also means 1.
        let n = p.get(0).max(1) as usize;
        match (final_byte, p.private) {
            (b'H' | b'f', None) => self.move_to(n - 1, p.get(1).max(1) as usize - 1),
            (b'A', None) => self.move_to(y.saturating_sub(n), x),
            (b'B', None) => self.move_to(y.saturating_add(n), x),
            (b'C', None) => self.move_to(y, x.saturating_add(n)),
            (b'D', None) => self.move_to(y, x.saturating_sub(n)),
            (b'E', None) => self.move_to(y.saturating_add(n), 0),
            (b'F', None) => self.move_to(y.saturating_sub(n), 0),
            (b'G' | b'`', None) => self.move_to(y, n - 1),
            (b'd', None) => self.move_to(n - 1, x),
            // Erasing below from home clears the whole screen.
            (b'J', None) => match p.get(0) {
                0 if (y, x) != (0, 0) => {
                    self.blank(cy, x, usize::MAX);
                    self.blank_rows(cy + 1, rows);
                }
                1 => {
                    self.blank_rows(0, cy);
                    self.blank(cy, 0, x + 1);
                }
                _ => {
                    self.blank_rows(0, rows);
                    self.complete = true;
                }
            },
            (b'K', None) => match p.get(0) {
                0 => self.blank(cy, x, usize::MAX),
                1 => self.blank(cy, 0, x + 1),
                _ => self.blank(cy, 0, usize::MAX),
            },
            (b'm', None) => self.sgr(p),
            (b'r', None) => {
                let top = n - 1;
                let bottom = match p.get(1) {
                    0 => usize::from(rows),
                    last => last as usize,
                } - 1;
                if let (Ok(top), Ok(bottom)) = (u16::try_from(top), u16::try_from(bottom))
                    && top < bottom
                    && bottom < rows
                {
                    self.top = top;
                    self.bottom = bottom;
                }
                self.cursor = Pos::new(0, 0);
            }
            (b'L' | b'M', None) if (self.top..=self.bottom).contains(&self.cursor.y) => {
                self.scroll(cy, n, final_byte == b'M');
                self.cursor.x = 0;
            }
            (b'S' | b'T', None) => self.scroll(self.top, n, final_byte == b'S'),
            (b'P' | b'@', None) => {
                self.touch(cy);
                let row = self.grid.row_mut(cy);
                if let Some(rest) = row.get_mut(x..) {
                    shift(rest, n, final_byte == b'P', Cell::BLANK);
                }
            }
            (b'X', None) => self.blank(cy, x, x.saturating_add(n)),
            // Entering or leaving the alternate screen shows a blank one.
            (b'h' | b'l', Some(b'?'))
                if p.nums[..p.len]
                    .iter()
                    .any(|m| matches!(m, 47 | 1047 | 1049)) =>
            {
                self.blank_rows(0, rows);
            }
            // Device status: 5 asks whether the terminal is well, 6 where the cursor is.
            (b'n', None) => match p.get(0) {
                5 => self.answer(b"\x1b[0n"),
                6 => {
                    let at = format!("\x1b[{};{}R", y + 1, x + 1);
                    self.answer(at.as_bytes());
                }
                _ => {}
            },
            (b'c', None) if p.get(0) == 0 => self.answer(b"\x1b[?1;2c"),
            (b'c', Some(b'>')) if p.get(0) == 0 => self.answer(b"\x1b[>0;0;0c"),
            _ => {}
        }
    }

    fn sgr(&mut self, p: &Params) {
        let mut i = 0;
        while i < p.len.max(1) {
            match p.get(i) {
                0 => self.attr = Attr::default(),
                1 => self.attr.bold = true,
                22 => self.attr.bold = false,
                7 => self.attr.rev = true,
                27 => self.attr.rev = false,
                39 => self.attr.fg = Colour::Default,
                // An extended colour is skipped with its arguments, `5;n` or `2;r;g;b`.
                38 | 48 => i += if p.get(i + 1) == 5 { 2 } else { 4 },
                n => {
                    if let Some(fg) = u16::try_from(n).ok().and_then(Colour::from_sgr) {
                        self.attr.fg = fg;
                    }
                }
            }
            i += 1;
        }
    }
}

/// Moves `items` `n` places toward the start when `to_start`, else toward the end, filling the places left with
/// `blank`.
fn shift<T: Copy>(items: &mut [T], n: usize, to_start: bool, blank: T) {
    let len = items.len();
    let n = n.min(len);
    if to_start {
        items.rotate_left(n);
        items[len - n..].fill(blank);
    } else {
        items.rotate_right(n);
        items[..n].fill(blank);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vt() -> Vt {
        Vt::new(24, 80)
    }

    fn line(vt: &Vt, r: u16) -> String {
        let mut out = String::new();
        vt.grid().row_text(r, &mut out);
        out
    }

    fn cell(vt: &Vt, y: u16, x: u16) -> Cell {
        vt.grid().cell(Pos::new(y, x))
    }

    #[test]
    fn clear_position_colour() {
        let mut vt = vt();
        vt.feed(b"\x1b[H\x1b[2Jhello\x1b[3;5H\x1b[1;33m@\x1b[0m.");
        assert!(vt.complete());
        assert_eq!(&line(&vt, 0)[..5], "hello");
        assert_eq!(&line(&vt, 2)[4..6], "@.");
        let at = cell(&vt, 2, 4);
        assert_eq!((at.fg, at.bold), (Colour::Brown, true));
        let dot = cell(&vt, 2, 5);
        assert_eq!((dot.fg, dot.bold), (Colour::Default, false));
        assert_eq!(vt.cursor(), Pos::new(2, 6));
    }

    #[test]
    fn split_sequences_and_utf8() {
        let mut vt = vt();
        let data = "\x1b[2J\x1b[1;1Hé\x1b[7mX\x1b[27m".as_bytes();
        for i in 0..data.len() {
            vt.feed(&data[i..=i]);
        }
        assert!(line(&vt, 0).starts_with("éX"));
        assert!(cell(&vt, 0, 1).rev);
    }

    #[test]
    fn invalid_utf8_becomes_replacement() {
        let mut vt = vt();
        vt.feed(b"\x1b[2Ja\xffb\xc3c\xe2\x82");
        vt.feed(b"d");
        assert!(line(&vt, 0).starts_with("a\u{fffd}b\u{fffd}c\u{fffd}d"));
        vt.feed(b"\x1b[1;1H\xe2\x82");
        vt.feed(b"\xac");
        assert_eq!(cell(&vt, 0, 0).ch, '€');
    }

    #[test]
    fn invalid_utf8_is_replaced_by_maximal_subpart() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\xe0\x80|\xed\xa0\x80|\xf4\x90|\xc0\xaf|\xf0\x9f\x98x|\xf0\x9f");
        vt.feed(b"\x98\x80|\xf5");
        let r = '\u{fffd}';
        let want = format!("{r}{r}|{r}{r}{r}|{r}{r}|{r}{r}|{r}x|😀|{r} ");
        assert!(line(&vt, 0).starts_with(&want), "{}", line(&vt, 0));
    }

    #[test]
    fn private_markers_are_not_colours_or_regions() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[?1m\x1b[>31ma\x1b[?5;10r");
        assert_eq!(
            (cell(&vt, 0, 0).bold, cell(&vt, 0, 0).fg),
            (false, Colour::Default)
        );
        assert_eq!(vt.cursor(), Pos::new(0, 1));
        vt.feed(b"\x1b[24;1H\n");
        assert_eq!(cell(&vt, 22, 0).ch, ' ');
        assert_eq!(cell(&vt, 0, 0).ch, ' ');
    }

    #[test]
    fn erase_and_wrap() {
        let mut vt = vt();
        let mut data = b"\x1b[2J".to_vec();
        data.extend([b'a'; 81]);
        vt.feed(&data);
        assert_eq!(cell(&vt, 1, 0).ch, 'a');
        vt.feed(b"\x1b[1;3H\x1b[K");
        assert_eq!(line(&vt, 0), format!("aa{}", " ".repeat(78)));
    }

    #[test]
    fn colour_change_keeps_a_pending_wrap() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;80Hx\x1b[31my");
        assert_eq!(cell(&vt, 0, 79).ch, 'x');
        assert_eq!(cell(&vt, 1, 0).ch, 'y');
        assert_eq!(cell(&vt, 1, 0).fg, Colour::Red);
        vt.feed(b"\x1b[3;80Hx\x1b[3;80Hz");
        assert_eq!(cell(&vt, 2, 79).ch, 'z');
        assert_eq!(vt.cursor(), Pos::new(2, 79));
    }

    #[test]
    fn scroll_region() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;1Hone\r\ntwo\x1b[1;2r\x1b[2;1H\n");
        assert!(line(&vt, 0).starts_with("two"));
        assert!(line(&vt, 1).trim().is_empty());
    }

    #[test]
    fn reverse_index_and_line_insertion() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;1Hone\r\ntwo\r\nthree\x1b[1;1H\x1bM");
        assert!(line(&vt, 0).trim().is_empty());
        assert!(line(&vt, 1).starts_with("one"));
        assert!(line(&vt, 3).starts_with("three"));
        vt.feed(b"\x1b[2;3H\x1b[M");
        assert!(line(&vt, 1).starts_with("two"));
        assert_eq!(vt.cursor(), Pos::new(1, 0));
        vt.feed(b"\x1b[2L");
        assert!(line(&vt, 3).starts_with("two"));
        vt.feed(b"\x1b[S");
        assert!(line(&vt, 2).starts_with("two"));
        vt.feed(b"\x1b[T");
        assert!(line(&vt, 3).starts_with("two"));
    }

    #[test]
    fn insert_delete_and_erase_characters() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;1Habcdef\x1b[1;2H\x1b[2P");
        assert!(line(&vt, 0).starts_with("adef "));
        vt.feed(b"\x1b[3@");
        assert!(line(&vt, 0).starts_with("a   def "));
        vt.feed(b"\x1b[1;1H\x1b[2X");
        assert!(line(&vt, 0).starts_with("    def "));
        vt.feed(b"\x1b[1;80H\x1b[5@\x1b[5P");
        assert_eq!(line(&vt, 0).chars().count(), 80);
    }

    #[test]
    fn erase_display_parts() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;1Haaa\r\nbbb\r\nccc\x1b[2;2H\x1b[1J");
        assert!(line(&vt, 0).trim().is_empty());
        assert!(line(&vt, 1).starts_with("  b"));
        assert!(line(&vt, 2).starts_with("ccc"));
        vt.feed(b"\x1b[2;3H\x1b[J");
        assert!(line(&vt, 2).trim().is_empty());
        vt.feed(b"\x1b[1;1Hxyz\x1b[1;2H\x1b[1K");
        assert!(line(&vt, 0).starts_with("  z"));
        vt.feed(b"\x1b[2K");
        assert!(line(&vt, 0).trim().is_empty());
    }

    #[test]
    fn rows_written_since_cleared() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;1HYou miss.\x1b[5;3H@");
        vt.clear_touched();
        vt.feed(b"\x1b[5;3H.\x1b[5;4H@");
        assert_eq!(vt.touched_rows().collect::<Vec<_>>(), [4]);
        assert!(!vt.touched(0));
        vt.feed(b"\x1b[1;1H\x1b[K");
        assert!(vt.touched(0));
    }

    #[test]
    fn complete_needs_a_whole_screen_clear() {
        let mut vt = vt();
        vt.feed(b"\x1b[5;1H\x1b[J");
        assert!(!vt.complete());
        vt.feed(b"\x1b[H\x1b[J");
        assert!(vt.complete());
        vt.reset();
        assert!(!vt.complete());
        assert_eq!(vt.touched_rows().count(), 24);
        vt.feed(b"x\x1bc");
        assert!(vt.complete());
        assert_eq!(cell(&vt, 0, 0).ch, ' ');
    }

    #[test]
    fn line_drawing_set() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b(0lqk\x1b(Bq\x0ex\x0fx");
        assert!(line(&vt, 0).starts_with("┌─┐q│x"));
        assert_eq!(dec_graphics('~'), '·');
        assert_eq!(dec_graphics('A'), 'A');
    }

    #[test]
    fn colours_and_extended_colour_skips() {
        let mut vt = vt();
        vt.feed(
            b"\x1b[2J\x1b[94ma\x1b[38;5;196mb\x1b[38;2;1;2;3;32mc\x1b[39;1md\x1b[22;7me\x1b[me",
        );
        let shades: Vec<(Colour, bool, bool)> = (0..6)
            .map(|x| {
                let c = cell(&vt, 0, x);
                (c.fg, c.bold, c.rev)
            })
            .collect();
        assert_eq!(
            shades,
            [
                (Colour::BrightBlue, false, false),
                (Colour::BrightBlue, false, false),
                (Colour::Green, false, false),
                (Colour::Default, true, false),
                (Colour::Default, false, true),
                (Colour::Default, false, false),
            ]
        );
    }

    #[test]
    fn save_restore_and_cursor_moves() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[5;10H\x1b[1m\x1b7\x1b[H\x1b[0m\x1b8x");
        assert!(cell(&vt, 4, 9).bold);
        vt.feed(b"\x1b[3A\x1b[2C\x1b[B\x1b[0D");
        assert_eq!(vt.cursor(), Pos::new(2, 11));
        vt.feed(b"\x1b[99B\x1b[99C");
        assert_eq!(vt.cursor(), Pos::new(23, 79));
        vt.feed(b"\x1b[2F");
        assert_eq!(vt.cursor(), Pos::new(21, 0));
        vt.feed(b"\x1b[7G\x1b[4d");
        assert_eq!(vt.cursor(), Pos::new(3, 6));
        vt.feed(b"\x1b[E\t");
        assert_eq!(vt.cursor(), Pos::new(4, 8));
        vt.feed(b"\x08\x08");
        assert_eq!(vt.cursor(), Pos::new(4, 6));
    }

    #[test]
    fn interrupted_and_overlong_sequences() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[12\x1b[3;4Hx");
        assert_eq!(cell(&vt, 2, 3).ch, 'x');
        vt.feed(b"\x1b[1;1H\x1b[1\x18y");
        assert_eq!(cell(&vt, 0, 0).ch, 'y');
        let mut long = b"\x1b[".to_vec();
        long.extend([b'1'; 70]);
        long.extend(b"Hz");
        vt.feed(&long);
        assert!(line(&vt, 0).contains('z'));
    }

    #[test]
    fn alternate_screen_clears() {
        let mut vt = vt();
        vt.feed(b"\x1b[2Jabc\x1b[?1049h");
        assert!(line(&vt, 0).trim().is_empty());
        vt.feed(b"\x1b[?25l\x1b[1;1Hq\x1b[?1049l");
        assert!(line(&vt, 0).trim().is_empty());
    }

    #[test]
    fn oscs_are_kept_and_never_drawn() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b]0;my title\x07a\x1b]133;D;1\x1b\\b\x1b]7;file://h/t");
        vt.feed("mp/é\x07c".as_bytes());
        assert!(line(&vt, 0).starts_with("abc "));
        let oscs: Vec<String> = vt.take_oscs().collect();
        assert_eq!(oscs, ["0;my title", "133;D;1", "7;file://h/tmp/é"]);
        assert_eq!(vt.take_oscs().count(), 0);
        // An Escape that is not ST abandons the string and starts a sequence; DCS strings are dropped.
        vt.feed(b"\x1b]2;lost\x1b[1;1HX\x1bPqdata\x1b\\Y");
        assert!(line(&vt, 0).starts_with("XY"));
        assert_eq!(vt.take_oscs().count(), 0);
        // An overlong payload is dropped whole.
        let mut long = b"\x1b]2;".to_vec();
        long.extend([b'x'; OSC_MAX + 1]);
        long.push(7);
        vt.feed(&long);
        assert_eq!(vt.take_oscs().count(), 0);
    }

    #[test]
    fn rows_scrolled_off_the_top_are_kept() {
        let mut vt = Vt::new(3, 20);
        vt.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let (rows, dropped) = vt.take_scrolled();
        assert_eq!(
            (rows, dropped),
            (vec!["one".to_owned(), "two".to_owned()], 0)
        );
        assert_eq!(vt.grid().text(), "three\nfour\nfive\n");
        // A scroll inside a region below the top keeps nothing.
        vt.feed(b"\x1b[2;3r\x1b[3;1H\n");
        assert!(vt.take_scrolled().0.is_empty());
    }

    #[test]
    fn queries_are_answered() {
        let mut vt = vt();
        vt.feed(b"\x1b[3;7H\x1b[6n\x1b[5n\x1b[c\x1b[>c");
        assert_eq!(vt.take_answers(), b"\x1b[3;7R\x1b[0n\x1b[?1;2c\x1b[>0;0;0c");
        assert!(vt.take_answers().is_empty());
    }

    #[test]
    fn any_size_within_limits() {
        let mut vt = Vt::new(100, 200);
        vt.feed(b"\x1b[100;200Hz\x1b[99B\x1b[999C");
        assert_eq!(cell(&vt, 99, 199).ch, 'z');
        assert_eq!(vt.cursor(), Pos::new(99, 199));
        vt.clear_touched();
        vt.feed(b"\x1b[70;1Hx");
        assert_eq!(vt.touched_rows().collect::<Vec<_>>(), [69]);
    }
}
