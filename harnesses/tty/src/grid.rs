//! The cells of a terminal screen.

/// Most bytes of combining characters one cell keeps; more are dropped.
const MARKS_MAX: usize = 32;

/// One column of the screen: its character, and what combines with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    /// `None` in the second column of a character two columns wide.
    ch: Option<char>,
    marks: String,
}

impl Cell {
    /// What an empty cell shows.
    pub(crate) const BLANK: Cell = Cell::of(Some(' '));
    /// The second column of a wide character.
    pub(crate) const TAIL: Cell = Cell::of(None);

    pub(crate) const fn of(ch: Option<char>) -> Cell {
        Cell {
            ch,
            marks: String::new(),
        }
    }

    /// Adds a character that takes no column of its own, such as an accent or a joiner.
    fn mark(&mut self, ch: char) {
        if self.marks.len() + ch.len_utf8() <= MARKS_MAX {
            self.marks.push(ch);
        }
    }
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

/// The cells of one screen, by row, then column.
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
    fn row(&self, y: u16) -> &[Cell] {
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

    /// Parts column `x` of row `y` from the one before it: a wide character across the two is blanked, as half of
    /// one cannot stay when the other half changes.
    pub(crate) fn part(&mut self, y: u16, x: usize) {
        if let Some(pair) = self.row_mut(y).get_mut(x.wrapping_sub(1)..=x)
            && pair.last() == Some(&Cell::TAIL)
        {
            pair.fill(Cell::BLANK);
        }
    }

    /// Combines `ch` with the character that ends just before column `x` of row `y`, if there is one.
    pub(crate) fn mark(&mut self, y: u16, x: u16, ch: char) {
        let row = self.row_mut(y);
        let before = row.get_mut(..usize::from(x)).unwrap_or(&mut []);
        if let Some(cell) = before.iter_mut().rev().take(2).find(|c| c.ch.is_some()) {
            cell.mark(ch);
        }
    }

    /// Writes row `y`'s characters into `out`, replacing its contents, trailing blanks included.
    pub fn row_text(&self, y: u16, out: &mut String) {
        out.clear();
        for cell in self.row(y) {
            out.extend(cell.ch);
            out.push_str(&cell.marks);
        }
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
        g.row_mut(0)[0] = Cell::of(Some('a'));
        g.row_mut(2)[1] = Cell::of(Some('b'));
        assert_eq!(g.text(), "a\n\n b\n");
    }
}
