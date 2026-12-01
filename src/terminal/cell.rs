//! Cells, rows and character renditions.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use unicode_width::UnicodeWidthChar;

/// A color as set by SGR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Color {
    #[default]
    Default,
    /// 0-255 palette index (0-15 are the classic ANSI colors).
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// SGR attribute bits.
pub mod attr {
    pub const BOLD: u16 = 1 << 0;
    pub const FAINT: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const UNDERLINE: u16 = 1 << 3;
    pub const BLINK: u16 = 1 << 4;
    pub const INVERSE: u16 = 1 << 5;
    pub const INVISIBLE: u16 = 1 << 6;
    pub const STRIKE: u16 = 1 << 7;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Renditions {
    pub fg: Color,
    pub bg: Color,
    pub attrs: u16,
}

impl Renditions {
    /// Blank renditions carrying a background color (for BCE erasing).
    #[must_use]
    pub const fn with_bg(bg: Color) -> Self {
        Self {
            fg: Color::Default,
            bg,
            attrs: 0,
        }
    }

    #[must_use]
    pub const fn has(&self, a: u16) -> bool {
        self.attrs & a != 0
    }

    pub const fn set(&mut self, a: u16, on: bool) {
        if on {
            self.attrs |= a;
        } else {
            self.attrs &= !a;
        }
    }

    /// Apply one simple SGR parameter (colors with sub-parameters are
    /// handled by the emulator).
    pub const fn apply_sgr(&mut self, p: u16) {
        match p {
            0 => *self = Self::with_bg(Color::Default),
            1 => self.set(attr::BOLD, true),
            2 => self.set(attr::FAINT, true),
            3 => self.set(attr::ITALIC, true),
            4 => self.set(attr::UNDERLINE, true),
            5 | 6 => self.set(attr::BLINK, true),
            7 => self.set(attr::INVERSE, true),
            8 => self.set(attr::INVISIBLE, true),
            9 => self.set(attr::STRIKE, true),
            21 | 24 => self.set(attr::UNDERLINE, false),
            22 => self.set(attr::BOLD | attr::FAINT, false),
            23 => self.set(attr::ITALIC, false),
            25 => self.set(attr::BLINK, false),
            27 => self.set(attr::INVERSE, false),
            28 => self.set(attr::INVISIBLE, false),
            29 => self.set(attr::STRIKE, false),
            30..=37 => self.fg = Color::Indexed((p - 30) as u8),
            39 => self.fg = Color::Default,
            40..=47 => self.bg = Color::Indexed((p - 40) as u8),
            49 => self.bg = Color::Default,
            90..=97 => self.fg = Color::Indexed((p - 90 + 8) as u8),
            100..=107 => self.bg = Color::Indexed((p - 100 + 8) as u8),
            _ => {}
        }
    }

    /// Full SGR sequence that sets exactly these renditions from any state.
    pub fn write_sgr(&self, out: &mut String) {
        out.push_str("\x1b[0");
        for (bit, code) in [
            (attr::BOLD, "1"),
            (attr::FAINT, "2"),
            (attr::ITALIC, "3"),
            (attr::UNDERLINE, "4"),
            (attr::BLINK, "5"),
            (attr::INVERSE, "7"),
            (attr::INVISIBLE, "8"),
            (attr::STRIKE, "9"),
        ] {
            if self.has(bit) {
                out.push(';');
                out.push_str(code);
            }
        }
        write_color(out, self.fg, 30);
        write_color(out, self.bg, 40);
        out.push('m');
    }
}

fn write_color(out: &mut String, c: Color, base: u16) {
    // Writing to a String cannot fail.
    let _ = match c {
        Color::Default => Ok(()),
        Color::Indexed(n) if n < 8 => write!(out, ";{}", base + u16::from(n)),
        Color::Indexed(n) if n < 16 => write!(out, ";{}", base + 60 + u16::from(n) - 8),
        Color::Indexed(n) => write!(out, ";{};5;{n}", base + 8),
        Color::Rgb(r, g, b) => write!(out, ";{};2;{r};{g};{b}", base + 8),
    };
}

/// An OSC 8 hyperlink.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hyperlink {
    pub params: String,
    pub url: String,
}

/// What is drawn in a cell: nothing, one scalar value, or a grapheme
/// cluster (base plus combining characters).
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub enum Contents {
    #[default]
    Empty,
    Char(char),
    Cluster(Box<str>),
}

/// Maximum bytes of combining characters kept per cell.
const MAX_CLUSTER_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct Cell {
    pub contents: Contents,
    pub renditions: Renditions,
    pub hyperlink: Option<Arc<Hyperlink>>,
    /// Occupies two columns (the next cell is a dummy).
    pub wide: bool,
}

impl Cell {
    #[must_use]
    pub const fn blank(bg: Color) -> Self {
        Self {
            contents: Contents::Empty,
            renditions: Renditions::with_bg(bg),
            hyperlink: None,
            wide: false,
        }
    }

    pub fn reset(&mut self, bg: Color) {
        *self = Self::blank(bg);
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self.contents, Contents::Empty)
    }

    /// Empty, space or no-break space. (A cell that starts with a
    /// combining character holds a no-break space base, so it is drawn and
    /// stored the same way on both ends; mosh kept a "fallback" flag that
    /// made the two ends' representations differ.)
    #[must_use]
    pub fn is_blank(&self) -> bool {
        match &self.contents {
            Contents::Empty => true,
            Contents::Char(c) => *c == ' ' || *c == '\u{a0}',
            Contents::Cluster(_) => false,
        }
    }

    #[must_use]
    pub fn contents_match(&self, other: &Self) -> bool {
        (self.is_blank() && other.is_blank()) || self.contents == other.contents
    }

    #[must_use]
    pub const fn width(&self) -> usize {
        if self.wide { 2 } else { 1 }
    }

    pub fn set_char(&mut self, c: char) {
        self.contents = Contents::Char(c);
    }

    /// Append a (combining) character.
    pub fn append(&mut self, c: char) {
        self.contents = match std::mem::take(&mut self.contents) {
            Contents::Empty => Contents::Char(c),
            Contents::Char(b) => {
                let mut s = String::with_capacity(8);
                s.push(b);
                s.push(c);
                Contents::Cluster(s.into_boxed_str())
            }
            Contents::Cluster(s) => {
                if s.len() + c.len_utf8() > MAX_CLUSTER_BYTES {
                    Contents::Cluster(s)
                } else {
                    let mut s = String::from(s);
                    s.push(c);
                    Contents::Cluster(s.into_boxed_str())
                }
            }
        };
    }

    /// Write the cell's grapheme (a space if empty).
    pub fn write_grapheme(&self, out: &mut String) {
        match &self.contents {
            Contents::Empty => out.push(' '),
            Contents::Char(c) => out.push(*c),
            Contents::Cluster(s) => out.push_str(s),
        }
    }

    /// Text content for tests and debugging.
    #[must_use]
    pub fn text(&self) -> String {
        match &self.contents {
            Contents::Empty => String::new(),
            Contents::Char(c) => c.to_string(),
            Contents::Cluster(s) => s.to_string(),
        }
    }
}

/// Display width of a character: `None` for non-printing characters.
///
/// Both ends use the same Unicode tables (compiled in), so they always agree
/// on widths. mosh calls the C library's `wcwidth`, whose tables differ
/// between client and server systems and cause display corruption with
/// newer characters (e.g. mosh #234, #1295).
#[must_use]
pub fn char_width(c: char) -> Option<usize> {
    if (' '..='~').contains(&c) {
        return Some(1);
    }
    c.width()
}

static NEXT_ROW_ID: AtomicU64 = AtomicU64::new(1);

/// A row of cells.
///
/// `id` is a lineage identifier: it is assigned when a row is created and
/// kept when the row moves (scrolling, line insertion) or is modified. The
/// display diff uses it to recognise scrolling. It is deliberately not part
/// of equality.
#[derive(Debug, Clone)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// The line continues on the next row (soft wrap).
    pub wrap: bool,
    id: u64,
}

impl PartialEq for Row {
    fn eq(&self, other: &Self) -> bool {
        self.wrap == other.wrap && self.cells == other.cells
    }
}
impl Eq for Row {}

impl Row {
    #[must_use]
    pub fn new(width: usize, bg: Color) -> Self {
        Self {
            cells: vec![Cell::blank(bg); width],
            wrap: false,
            id: NEXT_ROW_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn reset(&mut self, bg: Color) {
        for c in &mut self.cells {
            c.reset(bg);
        }
        self.wrap = false;
    }

    pub fn insert_cell(&mut self, col: usize, bg: Color) {
        if col < self.cells.len() {
            self.clear_wide_overlap(col, bg);
            self.cells.insert(col, Cell::blank(bg));
            self.cells.pop();
            self.fix_right_edge(bg);
        }
    }

    pub fn delete_cell(&mut self, col: usize, bg: Color) {
        if col < self.cells.len() {
            self.clear_wide_overlap(col, bg);
            self.cells.remove(col);
            self.cells.push(Cell::blank(bg));
        }
    }

    /// Before writing at `col`: if that is the right half of a wide
    /// character, erase the wide character (as real terminals do).
    pub fn clear_wide_overlap(&mut self, col: usize, bg: Color) {
        if col > 0 && col < self.cells.len() && self.cells[col - 1].wide {
            self.cells[col - 1].reset(bg);
        }
    }

    /// A wide character cannot sit in the last column.
    pub fn fix_right_edge(&mut self, bg: Color) {
        if let Some(last) = self.cells.last_mut()
            && last.wide
        {
            last.reset(bg);
        }
    }

    /// Plain text of the row with trailing blanks removed.
    #[must_use]
    pub fn text(&self) -> String {
        let mut s = String::new();
        for c in &self.cells {
            if c.is_empty() {
                s.push(' ');
            } else {
                s.push_str(&c.text());
            }
        }
        s.trim_end().to_string()
    }

    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.cells
            .iter()
            .all(|c| c.is_empty() && c.renditions == Renditions::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sgr_output() {
        let mut r = Renditions::default();
        r.apply_sgr(1);
        r.apply_sgr(31);
        r.bg = Color::Indexed(200);
        let mut s = String::new();
        r.write_sgr(&mut s);
        assert_eq!(s, "\x1b[0;1;31;48;5;200m");
        r.fg = Color::Rgb(1, 2, 3);
        r.apply_sgr(22);
        r.apply_sgr(102);
        s.clear();
        r.write_sgr(&mut s);
        assert_eq!(s, "\x1b[0;38;2;1;2;3;102m");
    }

    #[test]
    fn clusters() {
        let mut c = Cell::default();
        c.append('e');
        c.append('\u{301}');
        assert_eq!(c.text(), "e\u{301}");
        for _ in 0..100 {
            c.append('\u{301}');
        }
        assert!(c.text().len() <= MAX_CLUSTER_BYTES);
    }
}
