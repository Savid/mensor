//! A VT100/xterm screen emulator: enough of the protocol for shells, line-oriented programs and full-screen terminal
//! programs, on a screen of any size within the grid's limits.
//!
//! Besides the screen it keeps, each bounded: the operating-system commands (OSC) the program sent, such as a title or
//! a shell's semantic-prompt marks; the text of rows that scrolled off the top; and the answers to the program's
//! queries (cursor position, device attributes), which the caller writes back to the program.

use std::collections::VecDeque;

use unicode_width::UnicodeWidthChar;

use crate::grid::{Cell, Grid, Pos};

/// Longest escape sequence kept; the middle of a longer one is dropped. It also bounds the parameters one sequence
/// carries.
const ESCAPE_MAX: usize = 64;
/// Longest OSC payload kept, in bytes; a longer one is dropped whole.
pub const OSC_MAX: usize = 4096;
/// Most OSC payloads held until taken; past it the oldest that is no shell's mark is dropped.
pub const OSCS_MAX: usize = 64;
/// Most bytes of scrolled-off rows held until taken; the oldest rows are dropped past it.
pub const SCROLLED_MAX: usize = 16 * 1024;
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

/// One line of the screen, which may take several rows.
#[derive(Debug, Default)]
pub struct Line {
    /// What it says.
    pub text: String,
    /// The cursor is on it.
    pub cursor: bool,
    /// It says something the last [`Vt::news`] did not.
    pub new: bool,
}

/// The main screen, kept while a full-screen program shows the alternate one.
struct Main {
    grid: Grid,
    wraps: Vec<bool>,
    told: Vec<String>,
    cursor: Pos,
}

/// The emulator: a grid, a cursor and the parser state between `feed` calls.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a terminal mode or parser state that changes on its own"
)]
pub struct Vt {
    grid: Grid,
    /// The main screen, while the alternate one shows.
    main: Option<Main>,
    cursor: Pos,
    top: u16,
    bottom: u16,
    /// The last column is filled, so the next character goes on in the next row, unless `autowrap` is off.
    wrap: bool,
    autowrap: bool,
    /// Characters push the rest of the row along rather than overwrite it.
    insert: bool,
    /// The program tells what is pasted from what is typed, by the marks around it.
    bracketed: bool,
    application_keys: bool,
    /// The last character drawn, which a program may ask to repeat.
    last: Option<char>,
    saved: Pos,
    /// Whether each of the two character sets draws lines, and which of them is in use.
    line_sets: [bool; 2],
    set: usize,
    escaping: bool,
    esc: [u8; ESCAPE_MAX],
    esc_len: usize,
    utf8: [u8; 4],
    utf8_len: usize,
    text: Text,
    /// An Escape inside a string sequence, which a `\` makes its terminator.
    text_esc: bool,
    osc: Vec<u8>,
    osc_over: bool,
    /// The row up to the last mark that a prompt ends there (OSC 133;B).
    prompt: Option<String>,
    /// Each with where the cursor was.
    oscs: VecDeque<(String, Pos)>,
    /// The rows whose text goes on in the next, having reached the last column.
    wraps: Vec<bool>,
    /// What each row said when it was last told; nothing, when it was blank or is to be told again.
    told: Vec<String>,
    scrolled: VecDeque<String>,
    scrolled_bytes: usize,
    scrolled_dropped: u64,
    answers: Vec<u8>,
}

impl Vt {
    /// A blank screen of `rows` by `cols` (clamped to the grid's limits) with the cursor home.
    pub fn new(rows: u16, cols: u16) -> Vt {
        let grid = Grid::new(rows, cols);
        Vt {
            bottom: grid.rows() - 1,
            wraps: vec![false; usize::from(grid.rows())],
            told: vec![String::new(); usize::from(grid.rows())],
            grid,
            main: None,
            cursor: Pos::new(0, 0),
            top: 0,
            wrap: false,
            autowrap: true,
            insert: false,
            bracketed: false,
            application_keys: false,
            last: None,
            saved: Pos::new(0, 0),
            line_sets: [false; 2],
            set: 0,
            escaping: false,
            esc: [0; ESCAPE_MAX],
            esc_len: 0,
            utf8: [0; 4],
            utf8_len: 0,
            text: Text::None,
            text_esc: false,
            osc: Vec::with_capacity(256),
            osc_over: false,
            prompt: None,
            oscs: VecDeque::with_capacity(OSCS_MAX),
            scrolled: VecDeque::new(),
            scrolled_bytes: 0,
            scrolled_dropped: 0,
            answers: Vec::with_capacity(ANSWERS_MAX),
        }
    }

    /// Clears the screen and all parser state, as after a terminal reset, keeping the size. What was queued for the
    /// caller (OSCs, scrolled rows, answers) stays queued.
    pub fn reset(&mut self) {
        let mut fresh = Vt::new(self.grid.rows(), self.grid.cols());
        std::mem::swap(&mut fresh.oscs, &mut self.oscs);
        std::mem::swap(&mut fresh.scrolled, &mut self.scrolled);
        std::mem::swap(&mut fresh.answers, &mut self.answers);
        fresh.scrolled_bytes = self.scrolled_bytes;
        fresh.scrolled_dropped = self.scrolled_dropped;
        *self = fresh;
    }

    /// Interprets terminal output. UTF-8 split across calls is carried over; invalid UTF-8 becomes U+FFFD.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
        // A row that says something else is new, though it say the same as before by the time it is told.
        let mut row = String::new();
        for y in 0..self.grid.rows() {
            self.grid.row_text(y, &mut row);
            if self.is_new(y, row.trim_end())
                && let Some(told) = self.told.get_mut(usize::from(y))
            {
                told.clear();
            }
        }
    }

    /// Whether there is something to tell.
    pub fn has_news(&self) -> bool {
        !self.scrolled.is_empty() || self.lines().iter().any(|l| l.new)
    }

    /// The screen's cells.
    pub fn grid(&self) -> &Grid {
        &self.grid
    }

    /// The screen's lines, each with the rows it wrapped into joined, without the blanks at its end.
    pub fn lines(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut line = Line::default();
        let mut row = String::new();
        for y in 0..self.grid.rows() {
            self.grid.row_text(y, &mut row);
            line.text.push_str(&row);
            line.cursor |= y == self.cursor.y;
            line.new |= self.is_new(y, row.trim_end());
            if self.wraps.get(usize::from(y)) != Some(&true) {
                line.text.truncate(line.text.trim_end().len());
                lines.push(std::mem::take(&mut line));
            }
        }
        lines
    }

    /// Whether row `y`, which says `text`, says something that was not told. A blank one says nothing.
    fn is_new(&self, y: u16, text: &str) -> bool {
        let told = self.told.get(usize::from(y));
        !text.is_empty() && told.is_some_and(|told| told != text)
    }

    /// Tells what the program wrote and was not told before: the rows that scrolled off, then those on the screen, with a
    /// note where others are left out between them, or all of the screen when `whole` is asked for, or a full-screen program shows its own.
    pub fn news(&mut self, whole: bool) -> String {
        let mut news = String::new();
        // What the main screen lost before a full-screen program came is told once that is over, with the rest of it.
        if !self.alternate() {
            if self.scrolled_dropped > 0 {
                news = format!("[{} rows before these are lost]\n", self.scrolled_dropped);
                self.scrolled_dropped = 0;
            }
            for row in self.scrolled.drain(..) {
                news.push_str(&row);
                news.push('\n');
            }
            self.scrolled_bytes = 0;
        }
        if whole && !news.is_empty() {
            news.push_str("[the screen:]\n");
        }
        let whole = whole || self.alternate();
        let mut row = String::new();
        let (mut blank, mut same) = (0, None);
        for y in 0..self.grid.rows() {
            self.grid.row_text(y, &mut row);
            let text = row.trim_end();
            if text.is_empty() {
                // One below the cursor is not output, but the program has yet to come to it.
                blank += usize::from(whole || y < self.cursor.y && !news.is_empty());
            } else if whole || self.is_new(y, text) {
                if let Some(same @ 1..) = same.replace(0) {
                    news.extend(["[rows as before: ", &same.to_string(), "]\n"]);
                }
                news.extend(std::iter::repeat_n('\n', std::mem::take(&mut blank)));
                news.push_str(text);
                news.push('\n');
            } else {
                same = same.map(|n| n + 1);
            }
            if let Some(told) = self.told.get_mut(usize::from(y)) {
                text.clone_into(told);
            }
        }
        news
    }

    /// Whether the alternate screen shows, as it does while a full-screen program runs.
    pub fn alternate(&self) -> bool {
        self.main.is_some()
    }

    /// Whether the program asked for arrow, Home and End keys in their application form.
    pub fn application_keys(&self) -> bool {
        self.application_keys
    }

    /// What the cursor's row says up to the cursor.
    fn before_cursor(&self) -> String {
        let mut text = String::new();
        self.grid
            .row_text_to(self.cursor.y, self.cursor.x, &mut text);
        text
    }

    /// Whether the cursor is where the program last marked that a prompt ends, with nothing after it. A question that it
    /// asks in the same place says something else.
    pub fn at_marked_prompt(&self) -> bool {
        let before = self.before_cursor();
        let mut row = String::new();
        self.grid.row_text(self.cursor.y, &mut row);
        self.prompt.as_ref() == Some(&before) && row.trim_end() == before.trim_end()
    }

    /// Whether the program asks for what is pasted to be marked as such.
    pub fn bracketed(&self) -> bool {
        self.bracketed
    }

    /// Where the cursor is.
    pub fn cursor(&self) -> Pos {
        self.cursor
    }

    /// Takes the OSC payloads received since the last take, oldest first: `0;title`, `7;file://host/path`,
    /// `133;D;0` and so on, each with where the cursor was.
    pub fn take_oscs(&mut self) -> impl Iterator<Item = (String, Pos)> + '_ {
        self.oscs.drain(..)
    }

    /// Whether a row that scrolled off, and is still to be told, holds `text`.
    pub fn scrolled_has(&self, text: &str) -> bool {
        self.scrolled.iter().any(|row| row.contains(text))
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
                self.esc_len = self.esc_len.min(ESCAPE_MAX - 1);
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
                // A shell's marks say what it does: a title goes before one of them.
                let title = self
                    .oscs
                    .iter()
                    .position(|(osc, _)| !osc.starts_with("133;"));
                self.oscs.remove(title.unwrap_or(0));
            }
            if self.osc == b"133;B" || self.osc.starts_with(b"133;B;") {
                self.prompt = Some(self.before_cursor());
            }
            self.oscs
                .push_back((String::from_utf8_lossy(&self.osc).into_owned(), self.cursor));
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

    /// The row `n` above the cursor, stopping at the top of the scroll region when it is not above it already.
    fn above(&self, n: usize) -> usize {
        let y = self.cursor.y;
        let stop = if y < self.top { 0 } else { self.top };
        usize::from(y).saturating_sub(n).max(usize::from(stop))
    }

    /// The row `n` below, likewise.
    fn below(&self, n: usize) -> usize {
        let y = self.cursor.y;
        let stop = if y > self.bottom {
            self.last_row()
        } else {
            self.bottom
        };
        usize::from(y).saturating_add(n).min(usize::from(stop))
    }

    fn put(&mut self, ch: char) {
        let ch = if self.line_sets[self.set] {
            dec_graphics(ch)
        } else {
            ch
        };
        // A control of the C1 set, which takes no column and combines with nothing, is not drawn.
        let Some(width) = ch.width() else { return };
        let cols = usize::from(self.grid.cols());
        if width == 0 {
            // A pending wrap means the character before is in the cursor's own column.
            let x = self.cursor.x + u16::from(self.wrap);
            self.grid.mark(self.cursor.y, x, ch);
            return;
        }
        if self.autowrap && (self.wrap || usize::from(self.cursor.x) + width > cols) {
            self.set_wrapped(self.cursor.y, true);
            self.cursor.x = 0;
            self.linefeed();
        }
        let y = self.cursor.y;
        let x = usize::from(self.cursor.x).min(cols - width);
        if self.insert {
            self.shift_row(y, x, width, false);
        }
        self.grid.part(y, x);
        self.grid.part(y, x + width);
        if let Some(cells) = self.grid.row_mut(y).get_mut(x..x + width) {
            cells.fill(Cell::TAIL);
            cells[0] = Cell::of(Some(ch));
        }
        self.last = Some(ch);
        if x + width == cols {
            self.set_wrapped(y, false);
            self.wrap = true;
            self.cursor.x = self.last_col();
        } else {
            self.move_to(usize::from(y), x + width);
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
            '\x0e' => self.set = 1,
            '\x0f' => self.set = 0,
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

    fn set_wrapped(&mut self, y: u16, wrapped: bool) {
        if let Some(wraps) = self.wraps.get_mut(usize::from(y)) {
            *wraps = wrapped;
        }
    }

    /// Blanks columns `x0..x1` of row `y`, stopping at the row's end.
    fn blank(&mut self, y: u16, x0: usize, x1: usize) {
        if x1 >= usize::from(self.grid.cols()) {
            self.set_wrapped(y, false);
        }
        self.grid.part(y, x0);
        self.grid.part(y, x1);
        // What is written where a whole row was erased is new, though it be the same again.
        if x0 == 0
            && x1 >= usize::from(self.grid.cols())
            && let Some(told) = self.told.get_mut(usize::from(y))
        {
            told.clear();
        }
        let row = self.grid.row_mut(y);
        let x1 = x1.min(row.len());
        if let Some(cells) = row.get_mut(x0.min(x1)..x1) {
            cells.fill(Cell::BLANK);
        }
    }

    /// Moves what row `y` holds from column `x` on by `n` columns, to the left or the right; what passes the end is lost.
    fn shift_row(&mut self, y: u16, x: usize, n: usize, left: bool) {
        let cols = usize::from(self.grid.cols());
        let n = n.min(cols - x);
        self.grid.part(y, x);
        self.grid.part(y, if left { x + n } else { cols - n });
        if let Some(rest) = self.grid.row_mut(y).get_mut(x..) {
            shift(rest, n, left, &Cell::BLANK);
        }
    }

    /// Shows the alternate screen, blank, or the main one again as it was left.
    fn show_alternate(&mut self, alternate: bool) {
        if alternate && self.main.is_none() {
            let grid = Grid::new(self.grid.rows(), self.grid.cols());
            let wraps = vec![false; self.wraps.len()];
            let told = vec![String::new(); self.told.len()];
            self.main = Some(Main {
                grid: std::mem::replace(&mut self.grid, grid),
                wraps: std::mem::replace(&mut self.wraps, wraps),
                told: std::mem::replace(&mut self.told, told),
                cursor: self.cursor,
            });
        } else if !alternate && let Some(main) = self.main.take() {
            self.grid = main.grid;
            self.wraps = main.wraps;
            self.told = main.told;
            self.cursor = main.cursor;
        }
    }

    /// Sets or clears one of the private modes (`CSI ? … h` and `l`).
    fn private_mode(&mut self, mode: u32, on: bool) {
        match mode {
            1 => self.application_keys = on,
            7 => self.autowrap = on,
            2004 => self.bracketed = on,
            47 | 1047 | 1049 => self.show_alternate(on),
            _ => {}
        }
    }

    fn blank_rows(&mut self, from: u16, to: u16) {
        for y in from..to {
            self.blank(y, 0, usize::MAX);
        }
    }

    /// Scrolls the rows from `top` to the bottom of the scroll region up by `n`, or down when not `up`, blanking
    /// the rows uncovered. Rows scrolled off the top of the main screen are kept to be told; a full-screen
    /// program's are its own to show again.
    fn scroll(&mut self, top: u16, n: usize, up: bool) {
        let bottom = self.bottom;
        if top > bottom {
            return;
        }
        let n = n.min(usize::from(bottom - top) + 1);
        if up && top == 0 && self.main.is_none() {
            let mut row = String::new();
            for y in (0..=bottom).take(n) {
                self.grid.row_text(y, &mut row);
                let row = row.trim_end();
                // A blank one is output only after others.
                if !self.is_new(y, row) && (!row.is_empty() || self.scrolled.is_empty()) {
                    continue;
                }
                self.scrolled_bytes += row.len() + 1;
                self.scrolled.push_back(row.to_owned());
                while self.scrolled_bytes > SCROLLED_MAX
                    && let Some(oldest) = self.scrolled.pop_front()
                {
                    self.scrolled_bytes -= oldest.len() + 1;
                    self.scrolled_dropped += 1;
                }
            }
        }
        self.grid.scroll(top, bottom, n, up);
        let region = usize::from(top)..=usize::from(bottom);
        if let Some(wraps) = self.wraps.get_mut(region.clone()) {
            shift(wraps, n, up, &false);
        }
        if let Some(told) = self.told.get_mut(region) {
            shift(told, n, up, &String::new());
        }
    }

    fn escape(&mut self) {
        match self.esc[..self.esc_len] {
            [b']'] => self.text = Text::Osc,
            [b'P' | b'_' | b'^' | b'X'] => self.text = Text::Ignored,
            [b'7'] => self.saved = self.cursor,
            [b'8'] => {
                self.cursor = self.saved;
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
            [b'c'] => self.reset(),
            [b'(', set] => self.line_sets[0] = set == b'0',
            [b')', set] => self.line_sets[1] = set == b'0',
            [b'[', .., last @ b'@'..=b'~'] => {
                let params = Params::parse(&self.esc[1..self.esc_len - 1]);
                self.csi(&params, last);
            }
            // These start longer sequences, and a control sequence continues to its final byte.
            [b' ' | b'(' | b')' | b'*' | b'+' | b'#' | b'%'] | [b'[', ..] => return,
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
        // Every sequence but a colour, a mode or a query ends a pending wrap at the last column.
        if !b"mhlnc".contains(&final_byte) {
            self.wrap = false;
        }
        let Pos { y: cy, x: cx } = self.cursor;
        let (y, x) = (usize::from(cy), usize::from(cx));
        let rows = self.grid.rows();
        // A count or a 1-based coordinate, where 0 also means 1.
        let n = p.get(0).max(1) as usize;
        match (final_byte, p.private) {
            (b'H' | b'f', None) => self.move_to(n - 1, p.get(1).max(1) as usize - 1),
            (b'A', None) => self.move_to(self.above(n), x),
            (b'B', None) => self.move_to(self.below(n), x),
            (b'C', None) => self.move_to(y, x.saturating_add(n)),
            (b'D', None) => self.move_to(y, x.saturating_sub(n)),
            (b'E', None) => self.move_to(self.below(n), 0),
            (b'F', None) => self.move_to(self.above(n), 0),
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
                // 3 clears what has scrolled off, not the screen.
                3 => {}
                _ => self.blank_rows(0, rows),
            },
            (b'K', None) => match p.get(0) {
                0 => self.blank(cy, x, usize::MAX),
                1 => self.blank(cy, 0, x + 1),
                _ => self.blank(cy, 0, usize::MAX),
            },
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
            (b'P' | b'@', None) => self.shift_row(cy, x, n, final_byte == b'P'),
            // The last character, `n` times more, as `xterm` in terminfo offers (`rep`).
            (b'b', None) => {
                if let Some(ch) = self.last {
                    let sets = std::mem::take(&mut self.line_sets);
                    for _ in 0..n.min(usize::from(rows) * usize::from(self.grid.cols())) {
                        self.put(ch);
                    }
                    self.line_sets = sets;
                }
            }
            (b'Z', None) => self.move_to(y, (x.div_ceil(8)).saturating_sub(n) * 8),
            (b's', None) => self.saved = self.cursor,
            (b'u', None) => self.cursor = self.saved,
            (b'h' | b'l', None) if p.nums[..p.len].contains(&4) => self.insert = final_byte == b'h',
            (b'X', None) => self.blank(cy, x, x.saturating_add(n)),
            (b'h' | b'l', Some(b'?')) => {
                for &mode in &p.nums[..p.len] {
                    self.private_mode(mode, final_byte == b'h');
                }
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
}

/// Moves `items` `n` places toward the start when `to_start`, else toward the end, filling the places left with
/// `blank`.
fn shift<T: Clone>(items: &mut [T], n: usize, to_start: bool, blank: &T) {
    let len = items.len();
    let n = n.min(len);
    if to_start {
        items.rotate_left(n);
        items[len - n..].fill(blank.clone());
    } else {
        items.rotate_right(n);
        items[..n].fill(blank.clone());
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

    fn cell(vt: &Vt, y: u16, x: u16) -> char {
        line(vt, y).chars().nth(usize::from(x)).unwrap()
    }

    #[test]
    fn clear_and_position() {
        let mut vt = vt();
        vt.feed(b"\x1b[H\x1b[2Jhello\x1b[3;5H\x1b[1;33m@\x1b[0m.");
        assert_eq!(&line(&vt, 0)[..5], "hello");
        assert_eq!(&line(&vt, 2)[4..6], "@.");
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
    }

    #[test]
    fn invalid_utf8_becomes_replacement() {
        let mut vt = vt();
        vt.feed(b"\x1b[2Ja\xffb\xc3c\xe2\x82");
        vt.feed(b"d");
        assert!(line(&vt, 0).starts_with("a\u{fffd}b\u{fffd}c\u{fffd}d"));
        vt.feed(b"\x1b[1;1H\xe2\x82");
        vt.feed(b"\xac");
        assert_eq!(cell(&vt, 0, 0), '€');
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
    fn private_markers_are_not_regions() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[?1m\x1b[>31ma\x1b[?5;10r");
        assert_eq!(vt.cursor(), Pos::new(0, 1));
        vt.feed(b"\x1b[24;1H\n");
        assert_eq!(cell(&vt, 22, 0), ' ');
        assert_eq!(cell(&vt, 0, 0), ' ');
    }

    #[test]
    fn erase_and_wrap() {
        let mut vt = vt();
        let mut data = b"\x1b[2J".to_vec();
        data.extend([b'a'; 81]);
        vt.feed(&data);
        assert_eq!(cell(&vt, 1, 0), 'a');
        vt.feed(b"\x1b[1;3H\x1b[K");
        assert_eq!(line(&vt, 0), format!("aa{}", " ".repeat(78)));
    }

    #[test]
    fn colour_change_keeps_a_pending_wrap() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[1;80Hx\x1b[31my");
        assert_eq!(cell(&vt, 0, 79), 'x');
        assert_eq!(cell(&vt, 1, 0), 'y');
        vt.feed(b"\x1b[3;80Hx\x1b[3;80Hz");
        assert_eq!(cell(&vt, 2, 79), 'z');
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
    fn line_drawing_set() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b(0lqk\x1b(Bq\x0ex\x1b)0x\x0fx");
        assert!(line(&vt, 0).starts_with("┌─┐qx│x"));
        assert_eq!(dec_graphics('~'), '·');
        assert_eq!(dec_graphics('A'), 'A');
    }

    #[test]
    fn save_restore_and_cursor_moves() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b[5;10H\x1b[1m\x1b7\x1b[H\x1b[0m\x1b8x");
        assert_eq!(cell(&vt, 4, 9), 'x');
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
        assert_eq!(cell(&vt, 2, 3), 'x');
        vt.feed(b"\x1b[1;1H\x1b[1\x18y");
        assert_eq!(cell(&vt, 0, 0), 'y');
        let mut long = b"\x1b[".to_vec();
        long.extend([b'1'; 70]);
        long.extend(b"Hz");
        vt.feed(&long);
        // It moves the cursor to the last row, and no part of it is drawn.
        assert_eq!(line(&vt, 23).trim(), "z");
    }

    #[test]
    fn a_full_screen_program_leaves_the_main_screen_as_it_was() {
        let mut vt = Vt::new(3, 20);
        vt.feed(b"$ vim\r\n\x1b[?1049h");
        assert_eq!(vt.grid().text(), "");
        vt.feed(b"\x1b[Hone\r\ntwo\r\nthree\r\nfour\x1b[?1049l");
        assert_eq!(vt.grid().text(), "$ vim\n");
        assert_eq!(vt.cursor(), Pos::new(1, 0));
        // What scrolled off its screen is not the shell's output, and what the shell wrote is still to be told, though
        // the program's screen was shown meanwhile.
        vt.feed(b"\x1b[?1049h\x1b[Hone");
        assert_eq!(vt.news(false), "one\n");
        vt.feed(b"\x1b[?1049la\r\nb\r\nc");
        assert_eq!(vt.news(false), "$ vim\na\nb\nc\n");
    }

    #[test]
    fn wide_and_combining_characters_take_the_columns_they_do_in_a_terminal() {
        let mut vt = Vt::new(3, 10);
        vt.feed("日本e\u{301}x\x1b[1;6H!".as_bytes());
        assert_eq!(vt.grid().text(), "日本e\u{301}!\n");
        // One that does not fit in the last column goes on in the next row.
        vt.feed("\x1b[1;10H語".as_bytes());
        assert_eq!(vt.cursor(), Pos::new(1, 2));
        // Half of one cannot stay when the other half is written over.
        vt.feed(b"\x1b[1;2Ha\x1b[1;3Hb");
        assert_eq!(vt.grid().text(), " ab e\u{301}!\n語\n");
    }

    #[test]
    fn what_terminfo_offers_for_xterm_is_drawn() {
        let mut vt = Vt::new(3, 20);
        // rep, cbt, smir and rmir, rmam and smam.
        vt.feed(b"-\x1b[4b\x1b[2;1H\t\tx\x1b[2Zy\x1b[1;1H\x1b[4hab\x1b[4lc");
        assert_eq!(vt.grid().text(), "abc----\n        y       x\n");
        vt.feed(b"\x1b[3;18H\x1b[?7labcdef\x1b[?7h");
        assert_eq!(line(&vt, 2).trim(), "abf");
        assert_eq!(vt.cursor(), Pos::new(2, 19));
    }

    #[test]
    fn oscs_are_kept_and_never_drawn() {
        let mut vt = vt();
        vt.feed(b"\x1b[2J\x1b]0;my title\x07a\x1b]133;D;1\x1b\\b\x1b]7;file://h/t");
        vt.feed("mp/é\x07c".as_bytes());
        assert!(line(&vt, 0).starts_with("abc "));
        let oscs: Vec<String> = vt.take_oscs().map(|(osc, _)| osc).collect();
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
    fn news_is_what_was_not_told_before() {
        let mut vt = Vt::new(3, 20);
        // Rows that scrolled off are told too, blank ones between others included.
        vt.feed(b"one\r\n\r\nthree\r\nfour\r\n> ");
        assert_eq!(vt.news(false), "one\n\nthree\nfour\n>\n");
        assert_eq!(vt.news(false), "");
        assert_eq!(vt.news(true), "three\nfour\n>\n");
        // A row that changed is told again, and one that is only drawn again is not.
        vt.feed(b"\rfive\r\nsix\x1b[1;1Hfour");
        assert_eq!(vt.news(false), "five\nsix\n");
        // One that said something else meanwhile is told, and that rows were left out before it.
        vt.feed(b"\x1b[1;1H\x1b[Kup\x1b[3;1Hseven");
        vt.feed(b"\x1b[1;1H\x1b[Kfour\x1b[3;1Hsix\x1b[K");
        assert_eq!(vt.news(false), "four\n[rows as before: 1]\nsix\n");
        // A row told before it scrolls off is not told again, and neither is what an inner region scrolls away.
        vt.feed(b"\x1b[3;4H\r\nseven\x1b[2;3r\x1b[3;1H\n");
        assert_eq!(vt.news(false), "seven\n");
        // What is cleared and written again is new.
        vt.feed(b"\x1b[r\x1b[H\x1b[2Jfive");
        assert_eq!(vt.news(false), "five\n");
        // A full-screen program's screen is told whole.
        vt.feed(b"\x1b[?1049h\x1b[Ha\r\nb");
        assert_eq!(vt.news(false), "a\nb\n");
        vt.feed(b"\rc");
        assert_eq!(vt.news(false), "a\nc\n");
        vt.feed(b"\x1b[?1049l$");
        assert_eq!(vt.news(false), "five$\n");
        // What was told stays told while another screen shows, and as rows above push it down.
        vt.feed(b"\r\nsix\r\n");
        assert_eq!(vt.news(false), "six\n");
        vt.feed(b"\x1b[?1049hx\x1b[?1049l\x1b[H\x1bM^");
        assert_eq!(vt.news(false), "^\n");
        // Rows between the output and a status line below it are not output.
        let mut vt = Vt::new(9, 20);
        for n in ["1", "2"] {
            vt.feed(format!("out{n}\r\n\x1b7\x1b[9;1Hat {n}\x1b8").as_bytes());
            assert_eq!(vt.news(false), format!("out{n}\nat {n}\n"));
        }
    }

    #[test]
    fn news_is_bounded_and_says_what_it_lost() {
        let mut vt = Vt::new(3, 20);
        for n in 0..5000 {
            vt.feed(format!("line {n}\r\n").as_bytes());
        }
        let news = vt.news(false);
        assert!(news.len() < SCROLLED_MAX + 100, "{}", news.len());
        assert!(news.starts_with('[') && news.contains("rows before these are lost]\nline "));
        assert!(news.ends_with("line 4998\nline 4999\n"));
    }

    #[test]
    fn a_prompt_is_where_the_program_marks_its_end() {
        let mut vt = Vt::new(3, 20);
        vt.feed(b"\x1b[3;1H>>> ");
        assert!(!vt.at_marked_prompt());
        vt.feed(b"\x1b]133;B\x07");
        assert!(vt.at_marked_prompt());
        // Keys typed at it, or behind the cursor.
        vt.feed(b"1+1");
        assert!(!vt.at_marked_prompt());
        vt.feed(b"\x1b[3D");
        assert!(!vt.at_marked_prompt());
        // A question in the same place, and then the prompt again.
        vt.feed(b"\r\nok? ");
        assert!(!vt.at_marked_prompt());
        vt.feed(b"\r\n>>> \x1b]133;B\x1b\\");
        assert!(vt.at_marked_prompt());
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
        assert_eq!(cell(&vt, 99, 199), 'z');
        assert_eq!(vt.cursor(), Pos::new(99, 199));
    }
}
