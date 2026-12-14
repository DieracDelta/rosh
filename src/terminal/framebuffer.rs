//! Terminal screen state: rows of cells plus cursor/mode state.
//!
//! Rows are `Arc`-shared copy-on-write, so snapshotting a framebuffer (done
//! for every state the transport keeps) costs one pointer copy per row, and
//! unchanged rows compare by pointer.

use std::rc::Rc;
use std::sync::Arc;

use super::cell::{Cell, Color, Hyperlink, Renditions, Row};

/// Character sets selectable with SCS (`ESC ( 0` etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Charset {
    #[default]
    Ascii,
    DecSpecialGraphics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedCursor {
    pub col: usize,
    pub row: usize,
    pub renditions: Renditions,
    pub auto_wrap_mode: bool,
    pub origin_mode: bool,
    pub charsets: [Charset; 2],
    pub shift_out: bool,
}

impl Default for SavedCursor {
    fn default() -> Self {
        Self {
            col: 0,
            row: 0,
            renditions: Renditions::default(),
            auto_wrap_mode: true,
            origin_mode: false,
            charsets: [Charset::Ascii; 2],
            shift_out: false,
        }
    }
}

pub const MOUSE_REPORTING_NONE: u16 = 0;
pub const MOUSE_ENCODING_DEFAULT: u16 = 0;

#[derive(Debug, Clone)]
pub struct DrawState {
    width: usize,
    height: usize,
    cursor_col: usize,
    cursor_row: usize,
    combining: Option<(usize, usize)>,
    default_tabs: bool,
    tabs: Vec<bool>,
    scroll_top: usize,
    scroll_bottom: usize,
    pub renditions: Renditions,
    pub hyperlink: Option<Arc<Hyperlink>>,
    save: SavedCursor,
    pub next_print_will_wrap: bool,
    /// The cluster anchor holds a single plain character just printed
    /// (`cell::plain`): a plain character after it starts its own cluster
    /// without a look at the cell.
    pub anchor_plain: bool,
    pub origin_mode: bool,
    pub auto_wrap_mode: bool,
    pub insert_mode: bool,
    pub cursor_visible: bool,
    pub reverse_video: bool,
    pub bracketed_paste: bool,
    /// 0 (none), 9, 1000, 1001, 1002, 1003
    pub mouse_reporting_mode: u16,
    pub mouse_focus_event: bool,
    pub mouse_alternate_scroll: bool,
    /// 0 (default), 1005, 1006, 1015
    pub mouse_encoding_mode: u16,
    pub application_mode_cursor_keys: bool,
    pub application_keypad: bool,
    /// The last graphic character printed (for REP). Not displayed.
    pub last_graphic: Option<char>,
    /// DECSCUSR cursor style (0 = terminal default).
    pub cursor_style: u8,
    pub charsets: [Charset; 2],
    pub shift_out: bool,
}

impl PartialEq for DrawState {
    /// Only fields that affect what is displayed.
    fn eq(&self, x: &Self) -> bool {
        self.width == x.width
            && self.height == x.height
            && self.cursor_col == x.cursor_col
            && self.cursor_row == x.cursor_row
            && self.cursor_visible == x.cursor_visible
            && self.reverse_video == x.reverse_video
            && self.renditions == x.renditions
            && self.bracketed_paste == x.bracketed_paste
            && self.mouse_reporting_mode == x.mouse_reporting_mode
            && self.mouse_focus_event == x.mouse_focus_event
            && self.mouse_alternate_scroll == x.mouse_alternate_scroll
            && self.mouse_encoding_mode == x.mouse_encoding_mode
            && self.hyperlink == x.hyperlink
            && self.cursor_style == x.cursor_style
    }
}

impl DrawState {
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        let mut ds = Self {
            width,
            height,
            cursor_col: 0,
            cursor_row: 0,
            combining: None,
            default_tabs: true,
            tabs: vec![false; width],
            scroll_top: 0,
            scroll_bottom: height.saturating_sub(1),
            renditions: Renditions::default(),
            hyperlink: None,
            save: SavedCursor::default(),
            next_print_will_wrap: false,
            anchor_plain: false,
            origin_mode: false,
            auto_wrap_mode: true,
            insert_mode: false,
            cursor_visible: true,
            reverse_video: false,
            bracketed_paste: false,
            mouse_reporting_mode: MOUSE_REPORTING_NONE,
            mouse_focus_event: false,
            mouse_alternate_scroll: false,
            mouse_encoding_mode: MOUSE_ENCODING_DEFAULT,
            application_mode_cursor_keys: false,
            application_keypad: false,
            last_graphic: None,
            cursor_style: 0,
            charsets: [Charset::Ascii; 2],
            shift_out: false,
        };
        ds.reinitialize_tabs(0);
        ds
    }

    fn reinitialize_tabs(&mut self, start: usize) {
        for (i, t) in self.tabs.iter_mut().enumerate().skip(start) {
            *t = i % 8 == 0;
        }
    }

    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }
    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }
    #[must_use]
    pub const fn cursor_col(&self) -> usize {
        self.cursor_col
    }
    #[must_use]
    pub const fn cursor_row(&self) -> usize {
        self.cursor_row
    }
    #[must_use]
    pub const fn scroll_top(&self) -> usize {
        self.scroll_top
    }
    #[must_use]
    pub const fn scroll_bottom(&self) -> usize {
        self.scroll_bottom
    }
    #[must_use]
    pub const fn combining(&self) -> Option<(usize, usize)> {
        self.combining
    }

    #[must_use]
    pub const fn background(&self) -> Color {
        self.renditions.bg
    }

    const fn new_grapheme(&mut self) {
        self.combining = Some((self.cursor_row, self.cursor_col));
    }

    #[must_use]
    pub const fn limit_top(&self) -> usize {
        if self.origin_mode { self.scroll_top } else { 0 }
    }

    #[must_use]
    pub const fn limit_bottom(&self) -> usize {
        if self.origin_mode {
            self.scroll_bottom
        } else {
            self.height - 1
        }
    }

    /// The cluster anchor is the cell just printed (not the cell under a
    /// cursor that was moved there, which the next print overwrites).
    #[must_use]
    pub fn cluster_open(&self) -> bool {
        self.combining.is_some_and(|(r, c)| {
            (r, c) != (self.cursor_row, self.cursor_col) || self.next_print_will_wrap
        })
    }

    /// Step the cursor past a cluster that just became wide (a flag's
    /// second letter, VS16), keeping the cluster open: a skin tone or
    /// joiner may still follow.
    pub fn widen_cluster(&mut self) {
        let col = self.cursor_col as i64 + 1;
        self.next_print_will_wrap = col >= self.width as i64;
        self.snap_cursor(self.cursor_row as i64, col);
    }

    fn snap_cursor(&mut self, row: i64, col: i64) {
        let top = self.limit_top() as i64;
        let bottom = self.limit_bottom() as i64;
        self.cursor_row = row.clamp(top, bottom.max(top)) as usize;
        self.cursor_col = col.clamp(0, self.width as i64 - 1) as usize;
    }

    /// Move to an absolute row (relative to the origin) or by an offset.
    pub fn move_row(&mut self, n: i64, relative: bool) {
        let row = if relative {
            self.cursor_row as i64 + n
        } else {
            n + self.limit_top() as i64
        };
        self.snap_cursor(row, self.cursor_col as i64);
        self.new_grapheme();
        self.next_print_will_wrap = false;
    }

    /// Move to an absolute column or by an offset. `implicit` moves are the
    /// ones caused by printing, which may set the pending-wrap flag.
    pub fn move_col(&mut self, n: i64, relative: bool, implicit: bool) {
        if implicit {
            self.new_grapheme();
        }
        let col = if relative {
            self.cursor_col as i64 + n
        } else {
            n
        };
        if implicit {
            self.next_print_will_wrap = col >= self.width as i64;
        }
        self.snap_cursor(self.cursor_row as i64, col);
        if !implicit {
            self.new_grapheme();
            self.next_print_will_wrap = false;
        }
    }

    pub fn set_tab(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.cursor_col) {
            *t = true;
        }
    }

    pub fn clear_tab(&mut self, col: usize) {
        if let Some(t) = self.tabs.get_mut(col) {
            *t = false;
        }
    }

    pub fn clear_all_tabs(&mut self) {
        self.tabs.fill(false);
        self.default_tabs = false;
    }

    /// Column of the `count`th tab stop forward (`count > 0`) or backward.
    #[must_use]
    pub fn next_tab(&self, count: i64) -> usize {
        if count >= 0 {
            let mut count = count;
            for i in self.cursor_col + 1..self.width {
                if self.tabs[i] {
                    count -= 1;
                    if count == 0 {
                        return i;
                    }
                }
            }
            self.width - 1
        } else {
            let mut count = count;
            for i in (1..self.cursor_col).rev() {
                if self.tabs[i] {
                    count += 1;
                    if count == 0 {
                        return i;
                    }
                }
            }
            0
        }
    }

    pub fn set_scrolling_region(&mut self, top: usize, bottom: usize) {
        let bottom = bottom.min(self.height - 1);
        self.scroll_top = top.min(bottom);
        self.scroll_bottom = bottom;
        if self.origin_mode {
            self.snap_cursor(self.cursor_row as i64, self.cursor_col as i64);
            self.new_grapheme();
        }
    }

    pub fn save_cursor(&mut self) {
        self.save = SavedCursor {
            col: self.cursor_col,
            row: self.cursor_row,
            renditions: self.renditions,
            auto_wrap_mode: self.auto_wrap_mode,
            origin_mode: self.origin_mode,
            charsets: self.charsets,
            shift_out: self.shift_out,
        };
    }

    pub fn restore_cursor(&mut self) {
        let s = self.save.clone();
        self.renditions = s.renditions;
        self.auto_wrap_mode = s.auto_wrap_mode;
        self.origin_mode = s.origin_mode;
        self.charsets = s.charsets;
        self.shift_out = s.shift_out;
        self.snap_cursor(s.row as i64, s.col as i64);
        self.new_grapheme();
        self.next_print_will_wrap = false;
    }

    pub fn clear_saved_cursor(&mut self) {
        self.save = SavedCursor::default();
    }

    fn resize(&mut self, width: usize, height: usize) {
        if self.width != width || self.height != height {
            // xterm and urxvt reset the scrolling region on any resize.
            self.scroll_top = 0;
            self.scroll_bottom = height - 1;
        }
        let old_width = self.width;
        self.tabs.resize(width, false);
        if self.default_tabs {
            self.reinitialize_tabs(old_width);
        }
        self.width = width;
        self.height = height;
        self.snap_cursor(self.cursor_row as i64, self.cursor_col as i64);
        if let Some((r, c)) = self.combining
            && (r >= height || c >= width)
        {
            self.combining = None;
        }
    }

    /// Current active character set for GL.
    #[must_use]
    pub fn active_charset(&self) -> Charset {
        self.charsets[usize::from(self.shift_out)]
    }
}

/// Primary-screen contents saved while the alternate screen is active.
#[derive(Debug, Clone)]
struct SavedScreen {
    rows: Vec<Rc<Row>>,
    cursor: SavedCursor,
    kitty_graphics: super::kitty::KittyGraphicsState,
}

#[derive(Debug, Clone)]
pub struct Framebuffer {
    rows: Vec<Rc<Row>>,
    pub ds: DrawState,
    icon_name: String,
    window_title: String,
    title_initialized: bool,
    clipboard: Option<Arc<str>>,
    kitty_graphics: super::kitty::KittyGraphicsState,
    bell_count: u32,
    alt: Option<Box<SavedScreen>>,
    /// Record rows that scroll off the top of the primary screen.
    record_scrollback: bool,
    scrolled_off: Vec<Rc<Row>>,
    /// Colors (OSC 10, 11, 12) reported by the client's terminal, used to
    /// answer applications' color queries. Not part of the displayed state.
    reported_colors: Option<Rc<[Option<String>; 3]>>,
    /// Local terminal pixel dimensions `(xpixel, ypixel)` from `TIOCGWINSZ`,
    /// used to answer `CSI 14 t` / `CSI 16 t` queries. Not displayed state.
    pixel_size: (u16, u16),
    /// Whether the client's terminal supports Kitty graphics (used to answer
    /// Kitty `a=q` capability queries). Not displayed state.
    kitty_graphics_capable: bool,
}

impl PartialEq for Framebuffer {
    fn eq(&self, x: &Self) -> bool {
        self.ds == x.ds
            && self.bell_count == x.bell_count
            && self.window_title == x.window_title
            && self.icon_name == x.icon_name
            && self.clipboard == x.clipboard
            && self.kitty_graphics == x.kitty_graphics
            && self.rows.len() == x.rows.len()
            && self
                .rows
                .iter()
                .zip(&x.rows)
                .all(|(a, b)| Rc::ptr_eq(a, b) || a == b)
    }
}

/// Distinct blank rows (each with its own lineage id).
fn blank_rows(width: usize, n: usize, bg: Color) -> Vec<Rc<Row>> {
    (0..n).map(|_| Rc::new(Row::new(width, bg))).collect()
}

/// Clamp terminal dimensions to something sane; never zero (mosh #1386).
#[must_use]
pub fn sane_size(width: usize, height: usize) -> (usize, usize) {
    let max = usize::from(crate::user::MAX_DIMENSION);
    (width.clamp(1, max), height.clamp(1, max))
}

impl Framebuffer {
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        let (width, height) = sane_size(width, height);
        Self {
            rows: blank_rows(width, height, Color::Default),
            ds: DrawState::new(width, height),
            icon_name: String::new(),
            window_title: String::new(),
            title_initialized: false,
            clipboard: None,
            kitty_graphics: super::kitty::KittyGraphicsState::default(),
            bell_count: 0,
            alt: None,
            record_scrollback: false,
            scrolled_off: Vec::new(),
            reported_colors: None,
            pixel_size: (0, 0),
            kitty_graphics_capable: false,
        }
    }

    /// Local terminal size in pixels `(width_px, height_px)`, or `(0, 0)` if unknown.
    #[must_use]
    pub const fn pixel_size(&self) -> (u16, u16) {
        self.pixel_size
    }

    pub const fn set_pixel_size(&mut self, xpixel: u16, ypixel: u16) {
        self.pixel_size = (xpixel, ypixel);
    }

    #[must_use]
    pub const fn kitty_graphics_capable(&self) -> bool {
        self.kitty_graphics_capable
    }

    pub const fn set_kitty_graphics_capable(&mut self, capable: bool) {
        self.kitty_graphics_capable = capable;
    }

    /// Color `idx` (0 = foreground, 1 = background, 2 = cursor) as the
    /// client's terminal reported it, e.g. `rgb:ffff/ffff/ffff`.
    #[must_use]
    pub fn reported_color(&self, idx: usize) -> Option<&str> {
        self.reported_colors.as_ref()?.get(idx)?.as_deref()
    }

    pub fn set_reported_color(&mut self, idx: usize, value: String) {
        let mut colors = self.reported_colors.as_deref().cloned().unwrap_or_default();
        if let Some(c) = colors.get_mut(idx) {
            *c = Some(value);
        }
        self.reported_colors = Some(Rc::new(colors));
    }

    pub const fn set_record_scrollback(&mut self, on: bool) {
        self.record_scrollback = on;
    }

    /// Rows that scrolled off the top of the primary screen since the last
    /// call.
    pub fn take_scrolled_off(&mut self) -> Vec<Rc<Row>> {
        std::mem::take(&mut self.scrolled_off)
    }

    #[must_use]
    pub fn width(&self) -> usize {
        self.ds.width()
    }

    #[must_use]
    pub fn height(&self) -> usize {
        self.ds.height()
    }

    #[must_use]
    pub fn rows(&self) -> &[Rc<Row>] {
        &self.rows
    }

    #[must_use]
    pub fn row(&self, row: usize) -> &Row {
        &self.rows[row.min(self.rows.len() - 1)]
    }

    #[must_use]
    pub fn cell(&self, row: usize, col: usize) -> &Cell {
        let r = self.row(row);
        &r.cells[col.min(r.cells.len() - 1)]
    }

    pub fn row_mut(&mut self, row: usize) -> &mut Row {
        let n = self.rows.len() - 1;
        Rc::make_mut(&mut self.rows[row.min(n)])
    }

    pub fn cell_mut(&mut self, row: usize, col: usize) -> &mut Cell {
        let r = self.row_mut(row);
        let n = r.cells.len() - 1;
        &mut r.cells[col.min(n)]
    }

    pub fn cursor_cell_mut(&mut self) -> &mut Cell {
        let (r, c) = (self.ds.cursor_row(), self.ds.cursor_col());
        self.cell_mut(r, c)
    }

    /// The cell that a combining character should attach to.
    pub fn combining_cell_mut(&mut self) -> Option<&mut Cell> {
        let (r, c) = self.ds.combining()?;
        if r >= self.height() || c >= self.width() {
            return None;
        }
        Some(self.cell_mut(r, c))
    }

    fn new_rows(&self, n: usize) -> impl Iterator<Item = Rc<Row>> + use<> {
        blank_rows(self.width(), n, self.ds.background()).into_iter()
    }

    #[must_use]
    pub fn in_alt_screen(&self) -> bool {
        self.alt.is_some()
    }

    /// Scroll the scrolling region up (`n > 0`) or down (`n < 0`).
    pub fn scroll(&mut self, n: i64) {
        let top = self.ds.scroll_top();
        if n >= 0 {
            self.delete_line(top, n.unsigned_abs() as usize);
        } else {
            self.insert_line(top, n.unsigned_abs() as usize);
        }
    }

    /// Move the cursor by `n` rows, scrolling at the region margins.
    pub fn move_rows_autoscroll(&mut self, n: i64) {
        let row = self.ds.cursor_row() as i64;
        let top = self.ds.scroll_top() as i64;
        let bottom = self.ds.scroll_bottom() as i64;
        if row < top || row > bottom {
            self.ds.move_row(n, true);
            return;
        }
        if row + n > bottom {
            let k = row + n - bottom;
            self.scroll(k);
            self.ds.move_row(-k, true);
        } else if row + n < top {
            let k = row + n - top;
            self.scroll(k);
            self.ds.move_row(-k, true);
        }
        self.ds.move_row(n, true);
    }

    pub fn insert_line(&mut self, before_row: usize, count: usize) {
        let top = self.ds.scroll_top();
        let bottom = self.ds.scroll_bottom();
        if before_row < top || before_row > bottom + 1 {
            return;
        }
        let n = count.min(bottom + 1 - before_row);
        if n == 0 {
            return;
        }
        let blank = self.new_rows(n);
        self.rows.drain(bottom + 1 - n..=bottom);
        self.rows.splice(before_row..before_row, blank);
        self.kitty_graphics.insert_lines(before_row, bottom, n);
    }

    pub fn delete_line(&mut self, row: usize, count: usize) {
        let top = self.ds.scroll_top();
        let bottom = self.ds.scroll_bottom();
        if row < top || row > bottom {
            return;
        }
        let n = count.min(bottom + 1 - row);
        if n == 0 {
            return;
        }
        let bg = self.ds.background();
        let width = self.width();
        let removed: Vec<Rc<Row>> = self.rows.drain(row..row + n).collect();
        let mut blank = Vec::with_capacity(n);
        let record = self.record_scrollback && row == 0 && self.alt.is_none();
        for mut r in removed {
            if record {
                // Scrollback keeps only the used part of the line.
                self.scrolled_off.push(Rc::new(r.trimmed()));
            }
            // Recycle rows nobody else holds: avoids an allocation and a
            // free per scrolled line.
            if let Some(row) = Rc::get_mut(&mut r)
                && row.cells.len() == width
            {
                row.recycle(bg);
                blank.push(r);
            }
        }
        blank.extend(blank_rows(width, n - blank.len(), bg));
        let at = bottom + 1 - n;
        self.rows.splice(at..at, blank);
        self.kitty_graphics.delete_lines(row, bottom, n);
    }

    pub fn insert_cell(&mut self, row: usize, col: usize) {
        let bg = self.ds.background();
        self.row_mut(row).insert_cell(col, bg);
    }

    pub fn delete_cell(&mut self, row: usize, col: usize) {
        let bg = self.ds.background();
        self.row_mut(row).delete_cell(col, bg);
    }

    pub fn reset_cell(&mut self, row: usize, col: usize) {
        let bg = self.ds.background();
        self.cell_mut(row, col).reset(bg);
    }

    pub fn reset_row(&mut self, row: usize) {
        let bg = self.ds.background();
        self.row_mut(row).reset(bg);
    }

    /// RIS: full reset (keeps the bell count and window size).
    pub fn reset(&mut self) {
        let (w, h) = (self.width(), self.height());
        self.alt = None;
        self.ds = DrawState::new(w, h);
        self.rows = blank_rows(w, h, Color::Default);
        self.window_title.clear();
        self.icon_name.clear();
        self.clipboard = None;
        self.kitty_graphics.clear();
    }

    /// DECSTR: soft reset.
    pub fn soft_reset(&mut self) {
        let h = self.height();
        let ds = &mut self.ds;
        ds.insert_mode = false;
        ds.origin_mode = false;
        ds.cursor_visible = true;
        ds.application_mode_cursor_keys = false;
        ds.application_keypad = false;
        ds.set_scrolling_region(0, h - 1);
        ds.renditions = Renditions::default();
        ds.hyperlink = None;
        ds.charsets = [Charset::Ascii; 2];
        ds.shift_out = false;
        ds.clear_saved_cursor();
    }

    /// Resize. Unlike mosh, when the screen gets shorter we drop rows from
    /// the top (as xterm and VTE do) if that keeps the cursor's line on
    /// screen, instead of always truncating the bottom (which loses the
    /// shell prompt).
    pub fn resize(&mut self, width: usize, height: usize) {
        let (width, height) = sane_size(width, height);
        let old_height = self.height();
        let old_width = self.width();
        if old_height == height && old_width == width {
            return;
        }
        if width != old_width && self.alt.is_none() {
            // Rewrap soft-wrapped lines for the new width (mosh truncates).
            self.reflow(width, height);
            if let Some(alt) = &mut self.alt {
                Self::resize_rows(&mut alt.rows, width, height, old_width, Color::Default);
            }
            self.ds.combining = None;
            self.ds.resize(width, height);
            return;
        }
        if height < old_height && self.alt.is_none() {
            let cursor = self.ds.cursor_row();
            let excess = (cursor + 1).saturating_sub(height);
            if excess > 0 {
                let removed: Vec<_> = self.rows.drain(..excess).collect();
                if self.record_scrollback {
                    self.scrolled_off
                        .extend(removed.iter().map(|r| Rc::new(r.trimmed())));
                }
                self.kitty_graphics
                    .delete_lines(0, old_height.saturating_sub(1), excess);
                self.ds.cursor_row -= excess;
                if let Some((r, c)) = self.ds.combining {
                    self.ds.combining = r.checked_sub(excess).map(|r| (r, c));
                }
            }
        }
        Self::resize_rows(
            &mut self.rows,
            width,
            height,
            old_width,
            self.ds.background(),
        );
        if let Some(alt) = &mut self.alt {
            Self::resize_rows(&mut alt.rows, width, height, old_width, Color::Default);
        }
        self.ds.resize(width, height);
    }

    /// Rewrap the screen's logical lines (rows joined by soft wraps) to
    /// `width`, keeping the cursor on the same character. Lines that no
    /// longer fit go to the scrollback; blank rows below the cursor go first.
    fn reflow(&mut self, width: usize, height: usize) {
        let bg = self.ds.background();
        let (cursor_row, cursor_col) = (self.ds.cursor_row(), self.ds.cursor_col());

        // Logical lines, with the cursor's offset in its line.
        let mut lines: Vec<(Vec<Cell>, Option<usize>)> = Vec::new();
        let mut current: Vec<Cell> = Vec::new();
        let mut cursor_at = None;
        for (y, row) in self.rows.iter().enumerate() {
            let used = if row.wrap {
                row.cells.len()
            } else {
                row.trimmed().cells.len()
            };
            if y == cursor_row {
                cursor_at = Some(current.len() + cursor_col);
            }
            current.extend(row.cells[..used].iter().cloned());
            if !row.wrap {
                lines.push((std::mem::take(&mut current), cursor_at.take()));
            }
        }
        if !current.is_empty() || cursor_at.is_some() {
            lines.push((current, cursor_at));
        }

        let mut out: Vec<Row> = Vec::new();
        let mut cursor = (0, 0);
        for (cells, cursor_off) in lines {
            let mut row = Row::new(width, bg);
            let mut col = 0;
            let mut i = 0;
            while i < cells.len() {
                let cell = &cells[i];
                let w = if cell.wide && width > 1 { 2 } else { 1 };
                if col + w > width {
                    row.wrap = true;
                    out.push(std::mem::replace(&mut row, Row::new(width, bg)));
                    col = 0;
                }
                if cursor_off == Some(i) {
                    cursor = (out.len(), col);
                }
                row.cells[col] = cell.clone();
                if w == 1 {
                    row.cells[col].wide = false;
                } else {
                    row.cells[col + 1] = Cell::default();
                }
                if cursor_off == Some(i + 1) && cell.wide {
                    // The cursor was on the placeholder half.
                    cursor = (out.len(), col + 1);
                }
                col += w;
                i += if cell.wide { 2 } else { 1 };
            }
            if let Some(off) = cursor_off
                && off >= cells.len()
            {
                cursor = (out.len(), (col + off - cells.len()).min(width - 1));
            }
            out.push(row);
        }

        // Fit `height` rows: drop blank rows below the cursor first, then
        // rows from the top.
        while out.len() > height
            && out.len() > cursor.0 + 1
            && out.last().is_some_and(Row::is_blank)
        {
            out.pop();
        }
        if out.len() > height {
            let excess = out.len() - height;
            let removed: Vec<Row> = out.drain(..excess).collect();
            if self.record_scrollback {
                self.scrolled_off
                    .extend(removed.iter().map(|r| Rc::new(r.trimmed())));
            }
            cursor.0 = cursor.0.saturating_sub(excess);
        }
        let mut rows: Vec<Rc<Row>> = out.into_iter().map(Rc::new).collect();
        let n = rows.len();
        rows.extend(blank_rows(width, height - n, bg));
        self.rows = rows;
        self.ds.cursor_row = cursor.0.min(height - 1);
        self.ds.cursor_col = cursor.1.min(width - 1);
        self.ds.next_print_will_wrap = false;
    }

    fn resize_rows(
        rows: &mut Vec<Rc<Row>>,
        width: usize,
        height: usize,
        old_width: usize,
        bg: Color,
    ) {
        let kept = rows.len().min(height);
        rows.truncate(height);
        rows.extend(blank_rows(width, height - kept, bg));
        if old_width != width {
            for r in rows.iter_mut().take(kept) {
                let row = Rc::make_mut(r);
                row.wrap = false;
                row.cells.resize(width, Cell::blank(bg));
                // A wide character cut in half at the new right edge.
                if let Some(last) = row.cells.last_mut()
                    && last.wide
                {
                    last.reset(bg);
                }
            }
        }
    }

    /// Switch to the alternate screen (`clear` it first).
    pub fn enter_alt_screen(&mut self, save_cursor: bool) {
        if self.alt.is_some() {
            return;
        }
        if save_cursor {
            self.ds.save_cursor();
        }
        let alt_rows = blank_rows(self.width(), self.height(), self.ds.background());
        let primary = std::mem::replace(&mut self.rows, alt_rows);
        self.alt = Some(Box::new(SavedScreen {
            rows: primary,
            cursor: self.ds.save.clone(),
            kitty_graphics: std::mem::take(&mut self.kitty_graphics),
        }));
    }

    pub fn leave_alt_screen(&mut self, restore_cursor: bool) {
        if let Some(saved) = self.alt.take() {
            self.rows = saved.rows;
            self.kitty_graphics = saved.kitty_graphics;
            if restore_cursor {
                self.ds.save = saved.cursor;
                self.ds.restore_cursor();
            }
        }
    }

    pub fn ring_bell(&mut self) {
        self.bell_count = self.bell_count.wrapping_add(1);
    }

    #[must_use]
    pub const fn bell_count(&self) -> u32 {
        self.bell_count
    }

    pub fn set_title_initialized(&mut self) {
        self.title_initialized = true;
    }

    #[must_use]
    pub const fn is_title_initialized(&self) -> bool {
        self.title_initialized
    }

    pub fn set_icon_name(&mut self, s: String) {
        self.icon_name = s;
    }

    pub fn set_window_title(&mut self, s: String) {
        self.window_title = s;
    }

    #[must_use]
    pub fn icon_name(&self) -> &str {
        &self.icon_name
    }

    #[must_use]
    pub fn window_title(&self) -> &str {
        &self.window_title
    }

    pub fn set_clipboard(&mut self, s: &str) {
        self.clipboard = Some(Arc::from(s));
    }

    fn cell_pixel_size(&self) -> Option<(u32, u32)> {
        let (xp, yp) = self.pixel_size;
        let w = u32::try_from(self.width()).ok()?;
        let h = u32::try_from(self.height()).ok()?;
        if xp == 0 || yp == 0 || w == 0 || h == 0 {
            return None;
        }
        let cw = u32::from(xp) / w;
        let ch = u32::from(yp) / h;
        (cw > 0 && ch > 0).then_some((cw, ch))
    }

    pub fn apply_kitty_graphics(&mut self, payload: &str) {
        let row = self.ds.cursor_row();
        let col = self.ds.cursor_col();
        let cell_px = self.cell_pixel_size();
        if let Some((rows, cols)) = self.kitty_graphics.apply(row, col, cell_px, payload) {
            if rows > 1 {
                let down = (rows.min(self.height()) - 1) as i64;
                self.move_rows_autoscroll(down);
            }
            if cols > 0 {
                let target_col = col.saturating_add(cols).min(self.width().saturating_sub(1));
                self.ds.move_col(target_col as i64, false, false);
            }
        }
    }

    pub fn clear_kitty_graphics(&mut self) {
        self.kitty_graphics.clear();
    }

    pub fn clear_kitty_graphics_rows(&mut self, start: usize, end: usize) {
        self.kitty_graphics.clear_rows(start, end);
    }

    #[must_use]
    pub fn kitty_graphics(&self) -> &super::kitty::KittyGraphicsState {
        &self.kitty_graphics
    }

    #[must_use]
    pub fn clipboard(&self) -> Option<&Arc<str>> {
        self.clipboard.as_ref()
    }

    /// Plain-text dump of the screen (tests, debugging).
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for r in &self.rows {
            out.push_str(&r.text());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::emulator::Parser;

    fn feed(fb: &mut Framebuffer, s: &str) {
        let mut sink = Vec::new();
        Parser::default().feed(fb, &mut sink, s.as_bytes());
    }

    #[test]
    fn reflow_rewraps_and_keeps_the_cursor() {
        let mut fb = Framebuffer::new(10, 6);
        feed(&mut fb, "$ abcdefghijklmnopqrstuvwxyz\r\nshort\r\n$ ");
        assert_eq!(fb.row(0).text(), "$ abcdefgh");
        fb.resize(20, 6);
        assert_eq!(fb.row(0).text(), "$ abcdefghijklmnopqr");
        assert_eq!(fb.row(1).text(), "stuvwxyz");
        assert_eq!(fb.row(2).text(), "short");
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (3, 2));
        fb.resize(5, 6);
        // 28 characters -> 6 rows, plus "short" and the prompt: 8 rows; the
        // top two go.
        assert_eq!(fb.row(fb.ds.cursor_row()).text(), "$");
        assert_eq!(fb.row(fb.ds.cursor_row() - 1).text(), "short");
        assert_eq!(fb.ds.cursor_col(), 2);
        // Typing continues where it was.
        feed(&mut fb, "x");
        assert_eq!(fb.row(fb.ds.cursor_row()).text(), "$ x");
    }

    #[test]
    fn reflow_handles_wide_characters_and_the_cursor_mid_line() {
        let mut fb = Framebuffer::new(5, 4);
        feed(&mut fb, "ab中文字x\x1b[1;3H");
        // Row 0: "ab中" + wrap... the cursor sits on 中.
        fb.resize(4, 4);
        assert_eq!(fb.row(0).text(), "ab中");
        assert_eq!(fb.row(1).text(), "文 字"); // text() shows the placeholder halves
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (0, 2));
        fb.resize(3, 4);
        assert!(!fb.row(0).cells.last().is_some_and(|c| c.wide));
    }
}
