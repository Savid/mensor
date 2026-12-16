//! The cells of a terminal screen.

/// A foreground colour as the emulator stores it: the default, SGR 30–37 or SGR 90–97.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Colour {
    /// The terminal's own colour.
    #[default]
    Default,
    /// SGR 30.
    Black,
    /// SGR 31.
    Red,
    /// SGR 32.
    Green,
    /// SGR 33, yellow on most terminals.
    Brown,
    /// SGR 34.
    Blue,
    /// SGR 35.
    Magenta,
    /// SGR 36.
    Cyan,
    /// SGR 37.
    White,
    /// SGR 90.
    BrightBlack,
    /// SGR 91.
    BrightRed,
    /// SGR 92.
    BrightGreen,
    /// SGR 93.
    BrightBrown,
    /// SGR 94.
    BrightBlue,
    /// SGR 95.
    BrightMagenta,
    /// SGR 96.
    BrightCyan,
    /// SGR 97.
    BrightWhite,
}

impl Colour {
    /// The colour SGR parameter `n` sets, if it sets one: 30–37 or 90–97.
    pub fn from_sgr(n: u16) -> Option<Colour> {
        use Colour::{
            Black, Blue, BrightBlack, BrightBlue, BrightBrown, BrightCyan, BrightGreen,
            BrightMagenta, BrightRed, BrightWhite, Brown, Cyan, Green, Magenta, Red, White,
        };
        #[rustfmt::skip]
        const SGR: [Colour; 16] = [
            Black, Red, Green, Brown, Blue, Magenta, Cyan, White,
            BrightBlack, BrightRed, BrightGreen, BrightBrown, BrightBlue, BrightMagenta, BrightCyan, BrightWhite,
        ];
        match n {
            30..=37 => Some(SGR[usize::from(n - 30)]),
            90..=97 => Some(SGR[usize::from(n - 82)]),
            _ => None,
        }
    }
}

/// One cell: its character and how it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// The character shown.
    pub ch: char,
    /// The foreground colour.
    pub fg: Colour,
    /// Bold, SGR 1.
    pub bold: bool,
    /// Reverse video.
    pub rev: bool,
}

impl Cell {
    /// A space in the default colour, with no attributes.
    pub const BLANK: Cell = Cell {
        ch: ' ',
        fg: Colour::Default,
        bold: false,
        rev: false,
    };
}

/// A position on the screen, row then column, from 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pos {
    /// The row, from 0.
    pub y: u16,
    /// The column, from 0.
    pub x: u16,
}

impl Pos {
    /// The position at row `y`, column `x`.
    pub const fn new(y: u16, x: u16) -> Pos {
        Pos { y, x }
    }
}

/// Fewest rows a screen may have.
pub const ROWS_MIN: u16 = 2;
/// Most rows a screen may have.
pub const ROWS_MAX: u16 = 200;
/// Fewest columns a screen may have.
pub const COLS_MIN: u16 = 10;
/// Most columns a screen may have.
pub const COLS_MAX: u16 = 500;

/// The cells of one screen, by row, then column, allocated once.
#[derive(Clone, PartialEq, Eq)]
pub struct Grid {
    rows: u16,
    cols: u16,
    cells: Vec<Cell>,
}

impl std::fmt::Debug for Grid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut row = String::new();
        let mut list = f.debug_list();
        for r in 0..self.rows {
            self.row_text(r, &mut row);
            list.entry(&row.trim_end().to_owned());
        }
        list.finish()
    }
}

impl Grid {
    /// A blank grid of `rows` by `cols`, each clamped to the limits.
    pub fn new(rows: u16, cols: u16) -> Grid {
        let rows = rows.clamp(ROWS_MIN, ROWS_MAX);
        let cols = cols.clamp(COLS_MIN, COLS_MAX);
        Grid {
            rows,
            cols,
            cells: vec![Cell::BLANK; usize::from(rows) * usize::from(cols)],
        }
    }

    /// The number of rows.
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// The number of columns.
    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// The cells of row `y`; empty off the screen.
    pub fn row(&self, y: u16) -> &[Cell] {
        let w = usize::from(self.cols);
        let start = usize::from(y) * w;
        self.cells.get(start..start + w).unwrap_or(&[])
    }

    pub(crate) fn row_mut(&mut self, y: u16) -> &mut [Cell] {
        let w = usize::from(self.cols);
        let start = usize::from(y) * w;
        self.cells.get_mut(start..start + w).unwrap_or(&mut [])
    }

    /// Rows `from..=to` as whole rows, for scrolling.
    pub(crate) fn rows_mut(&mut self, from: u16, to: u16) -> &mut [Cell] {
        let w = usize::from(self.cols);
        let (a, b) = (usize::from(from) * w, (usize::from(to) + 1) * w);
        self.cells.get_mut(a..b).unwrap_or(&mut [])
    }

    /// The cell at `p`, or a blank one off the screen.
    pub fn cell(&self, p: Pos) -> Cell {
        self.row(p.y)
            .get(usize::from(p.x))
            .copied()
            .unwrap_or(Cell::BLANK)
    }

    /// Writes row `y`'s characters into `out`, replacing its contents, trailing blanks included.
    pub fn row_text(&self, y: u16, out: &mut String) {
        out.clear();
        out.extend(self.row(y).iter().map(|c| c.ch));
    }

    /// The screen as text: each row without trailing blanks, without the blank rows at the end.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut row = String::new();
        let mut blank_run = 0;
        for y in 0..self.rows {
            self.row_text(y, &mut row);
            let line = row.trim_end();
            if line.is_empty() {
                blank_run += 1;
                continue;
            }
            for _ in 0..blank_run {
                out.push('\n');
            }
            blank_run = 0;
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_clamped_and_text_drops_trailing_blanks() {
        let g = Grid::new(1, 1000);
        assert_eq!((g.rows(), g.cols()), (ROWS_MIN, COLS_MAX));
        let mut g = Grid::new(4, 10);
        g.row_mut(0)[0].ch = 'a';
        g.row_mut(2)[1].ch = 'b';
        assert_eq!(g.text(), "a\n\n b\n");
        assert_eq!(g.cell(Pos::new(9, 9)), Cell::BLANK);
    }
}
