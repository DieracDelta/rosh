//! Cells, rows and character renditions.

use std::fmt::Write as _;
use std::sync::Arc;

use unicode_segmentation::GraphemeCursor;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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

/// Rarely used cell data, boxed so that ordinary cells stay small.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct Extra {
    /// Full grapheme cluster (base plus combining characters), if any.
    cluster: Option<Box<str>>,
    hyperlink: Option<Arc<Hyperlink>>,
}

/// Maximum bytes of a grapheme cluster kept per cell: room for an emoji ZWJ
/// sequence (a family of four with skin tones is about 40).
const MAX_CLUSTER_BYTES: usize = 128;

/// One character cell: 24 bytes (mosh's is about three times that, with a
/// `std::string` and a `shared_ptr` in every cell). Rows of cells are
/// copied whenever a shared row is written, so size matters.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct Cell {
    /// Base character; `'\0'` means empty.
    ch: char,
    pub renditions: Renditions,
    /// Occupies two columns (the next cell is a placeholder).
    pub wide: bool,
    extra: Option<Box<Extra>>,
}

impl Cell {
    #[must_use]
    pub const fn blank(bg: Color) -> Self {
        Self {
            ch: '\0',
            renditions: Renditions::with_bg(bg),
            wide: false,
            extra: None,
        }
    }

    pub fn reset(&mut self, bg: Color) {
        *self = Self::blank(bg);
    }

    /// A cell holding one character.
    #[must_use]
    pub const fn with_char(c: char, renditions: Renditions, wide: bool) -> Self {
        Self {
            ch: c,
            renditions,
            wide,
            extra: None,
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ch == '\0'
    }

    fn cluster(&self) -> Option<&str> {
        self.extra.as_ref().and_then(|e| e.cluster.as_deref())
    }

    /// The single character in this cell, if it holds exactly one.
    #[must_use]
    pub fn single_char(&self) -> Option<char> {
        (!self.is_empty() && self.cluster().is_none()).then_some(self.ch)
    }

    /// Empty, space or no-break space. (A cell that starts with a
    /// combining character holds a no-break space base, so it is drawn and
    /// stored the same way on both ends; mosh kept a "fallback" flag that
    /// made the two ends' representations differ.)
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.is_empty() || (self.cluster().is_none() && (self.ch == ' ' || self.ch == '\u{a0}'))
    }

    #[must_use]
    pub fn contents_match(&self, other: &Self) -> bool {
        (self.is_blank() && other.is_blank())
            || (self.ch == other.ch && self.cluster() == other.cluster())
    }

    #[must_use]
    pub const fn width(&self) -> usize {
        if self.wide { 2 } else { 1 }
    }

    #[must_use]
    pub fn hyperlink(&self) -> Option<&Arc<Hyperlink>> {
        self.extra.as_ref().and_then(|e| e.hyperlink.as_ref())
    }

    pub fn set_hyperlink(&mut self, link: Option<Arc<Hyperlink>>) {
        match (&mut self.extra, link) {
            (None, None) => {}
            (Some(e), link) => {
                e.hyperlink = link;
                if e.cluster.is_none() && e.hyperlink.is_none() {
                    self.extra = None;
                }
            }
            (None, link) => {
                self.extra = Some(Box::new(Extra {
                    cluster: None,
                    hyperlink: link,
                }));
            }
        }
    }

    pub fn set_char(&mut self, c: char) {
        self.ch = c;
        if let Some(e) = &mut self.extra {
            e.cluster = None;
            if e.hyperlink.is_none() {
                self.extra = None;
            }
        }
    }

    /// Whether `c` continues this cell's grapheme cluster (UAX #29): a
    /// combining mark, a skin tone, the second flag letter, the emoji after
    /// a zero-width joiner, a spacing vowel sign.
    #[must_use]
    pub fn continues_cluster(&self, c: char) -> bool {
        if self.is_empty() || self.cluster().is_some_and(|s| s.len() >= MAX_CLUSTER_BYTES) {
            return false;
        }
        if self.cluster().is_none() && plain(self.ch) && plain(c) {
            return false; // the common case, without the Unicode tables
        }
        // On the stack: this runs for every non-ASCII character printed.
        let mut buf = [0u8; MAX_CLUSTER_BYTES + 4];
        let at = match self.cluster() {
            Some(s) => {
                buf[..s.len()].copy_from_slice(s.as_bytes());
                s.len()
            }
            None => self.ch.encode_utf8(&mut buf).len(),
        };
        let end = at + c.encode_utf8(&mut buf[at..]).len();
        if end > MAX_CLUSTER_BYTES {
            return false; // full: it starts a cell of its own
        }
        let Ok(s) = std::str::from_utf8(&buf[..end]) else {
            return false;
        };
        GraphemeCursor::new(at, end, true).is_boundary(s, 0) == Ok(false)
    }

    /// Whether this cell, written straight after `prev`, would join `prev`'s
    /// cluster instead of starting its own (two cells that met by cursor
    /// motion: a lone flag letter beside another, a skin tone beside an
    /// emoji). The display then moves the cursor between them.
    #[must_use]
    pub fn joins_after(&self, prev: &Self) -> bool {
        !self.is_empty() && !self.ch.is_ascii() && prev.continues_cluster(self.ch)
    }

    /// Columns this cell's cluster takes, as terminals that draw clusters
    /// (kitty, Ghostty, WezTerm, iTerm2) do: the first character's width,
    /// but 2 for a flag (two regional indicators) or an emoji variation
    /// sequence (VS16, U+FE0F).
    #[must_use]
    pub fn cluster_width(&self) -> usize {
        let base = char_width(self.ch).unwrap_or(1).max(1);
        let Some(s) = self.cluster() else {
            return base;
        };
        let regional = |c: &char| ('\u{1F1E6}'..='\u{1F1FF}').contains(c);
        if base == 1
            && (s.chars().filter(regional).count() >= 2
                || (s.contains('\u{FE0F}') && emoji_presentation_width(self.ch) == 2))
        {
            2
        } else {
            base
        }
    }

    /// Append a (combining) character.
    pub fn append(&mut self, c: char) {
        if self.is_empty() {
            self.set_char(c);
            return;
        }
        let mut buf = [0u8; 4];
        let base = match self.cluster() {
            Some(s) => s,
            None => self.ch.encode_utf8(&mut buf),
        };
        let len = base.len() + c.len_utf8();
        if len > MAX_CLUSTER_BYTES {
            return;
        }
        // One allocation, of the exact size.
        let mut s = String::with_capacity(len);
        s.push_str(base);
        s.push(c);
        self.extra.get_or_insert_with(Box::default).cluster = Some(s.into_boxed_str());
    }

    /// Write the cell's grapheme (a space if empty).
    pub fn write_grapheme(&self, out: &mut String) {
        match self.cluster() {
            _ if self.is_empty() => out.push(' '),
            Some(s) => out.push_str(s),
            None => out.push(self.ch),
        }
    }

    /// Text content for tests and debugging.
    #[must_use]
    pub fn text(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        self.cluster()
            .map_or_else(|| self.ch.to_string(), str::to_string)
    }
}

/// Characters that never take part in a grapheme cluster with a neighbour
/// that is also plain: no combining or spacing marks, prepended marks,
/// joiners, flag letters or Hangul jamo. CJK, Latin, Greek, Cyrillic, box
/// drawing, symbols and most emoji. (Checked exhaustively in the tests.)
pub const fn plain(c: char) -> bool {
    matches!(c as u32,
        0x20..=0x7E
        | 0xA0..=0x2FF
        | 0x370..=0x482
        | 0x2010..=0x2027
        | 0x2030..=0x205E
        | 0x2190..=0x23FF
        | 0x2500..=0x27BF
        | 0x3000..=0x3029
        | 0x3030..=0x303F
        | 0x3041..=0x3096
        | 0x30A0..=0x30FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFF01..=0xFF9D
        | 0x1F300..=0x1F3FA
        | 0x1F400..=0x1FAFF
        | 0x20000..=0x3FFFD)
}

/// Width of `c` followed by VS16: 2 when it has an emoji form.
fn emoji_presentation_width(c: char) -> usize {
    let mut buf = [0u8; 8];
    let len = c.encode_utf8(&mut buf).len();
    let vs16 = '\u{FE0F}'.encode_utf8(&mut buf[len..]).len();
    std::str::from_utf8(&buf[..len + vs16]).map_or(1, UnicodeWidthStr::width)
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

/// Row lineage IDs never repeat within a process. 32-bit MIPS and PowerPC
/// have no 64-bit atomics, so there a mutex guards the counter; a 32-bit
/// counter could wrap in a long session and make the diff see a scroll that
/// did not happen.
#[cfg(target_has_atomic = "64")]
fn next_row_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ROW_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ROW_ID.fetch_add(1, Ordering::Relaxed)
}

#[cfg(not(target_has_atomic = "64"))]
fn next_row_id() -> u64 {
    use std::sync::Mutex;
    static NEXT_ROW_ID: Mutex<u64> = Mutex::new(1);
    let mut next = NEXT_ROW_ID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let id = *next;
    *next += 1;
    id
}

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
            id: next_row_id(),
        }
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn reset(&mut self, bg: Color) {
        self.cells.fill(Cell::blank(bg));
        self.wrap = false;
    }

    /// Reset and give the row a new identity (it is a new line now).
    pub fn recycle(&mut self, bg: Color) {
        self.reset(bg);
        self.id = next_row_id();
    }

    /// Copy of the row without trailing blank cells.
    #[must_use]
    pub fn trimmed(&self) -> Self {
        let end = self
            .cells
            .iter()
            .rposition(|c| !c.is_blank() || c.renditions.bg != Color::Default)
            .map_or(0, |i| i + 1);
        Self {
            cells: self.cells[..end].to_vec(),
            wrap: self.wrap,
            id: self.id,
        }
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
        assert!(!c.continues_cluster('\u{301}'), "a full cell takes no more");
    }

    /// `plain` is exact: two plain characters never join. A plain character
    /// joins nothing before it on its own (it is no Extend, SpacingMark, ZWJ,
    /// flag letter or Hangul jamo / syllable: those would join `a`, a Hangul
    /// L or LV, or a flag letter), and nothing joins after it (it is no
    /// Prepend, flag letter, ZWJ or Hangul jamo / syllable).
    #[test]
    fn plain_characters_never_join() {
        let joins = |a: char, b: char| {
            let s: String = [a, b].iter().collect();
            let at = a.len_utf8();
            GraphemeCursor::new(at, s.len(), true).is_boundary(&s, 0) != Ok(true)
        };
        let befores = ['a', '\u{1100}', '\u{AC00}', '\u{1F1FA}'];
        let afters = [
            'a',
            '\u{1100}',
            '\u{1161}',
            '\u{11A8}',
            '\u{AC00}',
            '\u{1F1FA}',
            '\u{1F600}',
            '\u{915}',
        ];
        let mut checked = 0;
        for c in (0..=0x3_FFFDu32)
            .filter_map(char::from_u32)
            .filter(|&c| plain(c))
        {
            for &b in &befores {
                assert!(!joins(b, c), "{b:?} then {c:?}");
            }
            for &a in &afters {
                assert!(!joins(c, a), "{c:?} then {a:?}");
            }
            checked += 1;
        }
        assert!(checked > 100_000);
    }

    #[test]
    fn cluster_boundaries_and_widths() {
        let cell = |s: &str| {
            let mut c = Cell::default();
            for ch in s.chars() {
                c.append(ch);
            }
            c
        };
        // Continues: skin tone, second flag letter, emoji after a ZWJ, VS16,
        // a spacing vowel sign.
        assert!(cell("\u{1F44D}").continues_cluster('\u{1F3FD}'));
        assert!(cell("\u{1F1FA}").continues_cluster('\u{1F1F8}'));
        assert!(cell("\u{1F468}\u{200D}").continues_cluster('\u{1F469}'));
        assert!(cell("\u{2764}").continues_cluster('\u{FE0F}'));
        assert!(cell("\u{915}").continues_cluster('\u{93E}'));
        // Does not: a third flag letter, an emoji without a joiner, letters.
        assert!(!cell("\u{1F1FA}\u{1F1F8}").continues_cluster('\u{1F1E6}'));
        assert!(!cell("\u{1F468}").continues_cluster('\u{1F469}'));
        assert!(!cell("a").continues_cluster('b'));
        assert!(!cell("\u{4E2D}").continues_cluster('\u{6587}'));
        assert!(!Cell::default().continues_cluster('\u{301}'));

        assert_eq!(cell("\u{1F1FA}\u{1F1F8}").cluster_width(), 2);
        assert_eq!(cell("\u{1F1FA}").cluster_width(), 1);
        assert_eq!(cell("\u{2764}\u{FE0F}").cluster_width(), 2);
        assert_eq!(cell("\u{2764}").cluster_width(), 1);
        assert_eq!(cell("1\u{FE0F}\u{20E3}").cluster_width(), 2);
        assert_eq!(
            cell("\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}").cluster_width(),
            2
        );
        assert_eq!(cell("\u{1F44D}\u{1F3FD}").cluster_width(), 2);
        assert_eq!(cell("e\u{301}").cluster_width(), 1);
        assert_eq!(cell("\u{915}\u{93E}").cluster_width(), 1);
        // VS16 after a character with no emoji form does not widen it.
        assert_eq!(cell("a\u{FE0F}").cluster_width(), 1);
    }
}
