//! Compute the escape sequences that turn one framebuffer into another.
//!
//! Used twice: by the server to encode screen updates for the wire (the
//! client feeds them to its own emulator), and by the client to repaint the
//! real terminal with minimal output.
//!
//! Scrolling: mosh detects scrolls by matching row *contents*, which can
//! false-positive on identical rows (mosh #1400), and then scrolls with
//! DECSTBM + line feeds, which on real terminals also pushes rows into the
//! local scrollback. rosh matches rows by lineage id (rows remember where
//! they came from as they move), and scrolls with DL/IL, which never
//! touches the local scrollback. Correctness does not depend on the scroll
//! detection at all: whatever is emitted, the model rows are moved exactly
//! as the terminal moves them, and every row is then diffed against the
//! model.

use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use super::cell::{Cell, Color, Hyperlink, Renditions, Row};
use super::framebuffer::Framebuffer;

#[derive(Debug, Clone, Copy)]
pub struct Display {
    /// Terminal supports ECH (`CSI n X`).
    pub has_ech: bool,
    /// Terminal erases with the current background color.
    pub has_bce: bool,
    /// Emit window title changes.
    pub has_title: bool,
    /// Terminal supports Kitty graphics protocol APC sequences.
    pub has_kitty_graphics: bool,
    /// Hide the cursor while drawing (a real terminal shows it moving
    /// around otherwise; an emulator fed whole updates does not need it).
    pub hide_cursor: bool,
}

impl Display {
    /// Settings for encoding updates to a rosh client's emulator.
    #[must_use]
    pub const fn for_wire() -> Self {
        Self {
            has_ech: true,
            has_bce: true,
            has_title: true,
            has_kitty_graphics: true,
            hide_cursor: false,
        }
    }

    /// Settings for a real local terminal, guessed from `$TERM` and outer
    /// terminal environment variables.
    #[must_use]
    pub fn for_term(term: &str) -> Self {
        let bce = [
            "xterm",
            "tmux",
            "kitty",
            "alacritty",
            "foot",
            "wezterm",
            "ghostty",
            "vte",
            "rxvt",
        ]
        .iter()
        .any(|p| term.contains(p));
        let lower = term.to_ascii_lowercase();
        let term_program = std::env::var("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let has_kitty_graphics = lower.contains("ghostty")
            || lower.contains("kitty")
            || lower.contains("wezterm")
            || matches!(term_program.as_str(), "ghostty" | "kitty" | "wezterm")
            || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some_and(|v| !v.is_empty())
            || std::env::var_os("KITTY_WINDOW_ID").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WEZTERM_EXECUTABLE").is_some_and(|v| !v.is_empty());
        Self {
            has_ech: true,
            has_bce: bce,
            has_title: true,
            has_kitty_graphics,
            hide_cursor: true,
        }
    }

    /// Sequences to restore the terminal when exiting.
    #[must_use]
    pub fn close() -> &'static str {
        "\x1b[?1l\x1b[0m\x1b[?25h\x1b[ q\x1b[?1003l\x1b[?1002l\x1b[?1001l\x1b[?1000l\x1b[?1004l\x1b[?1015l\x1b[?1006l\x1b[?1005l\x1b[?2004l"
    }

    /// Diff `last` (what the terminal currently shows, if `initialized`)
    /// to `f`.
    #[must_use]
    pub fn new_frame(&self, initialized: bool, last: &Framebuffer, f: &Framebuffer) -> String {
        let mut frame = FrameState {
            out: String::with_capacity(256),
            cursor_x: 0,
            cursor_y: 0,
            current_rendition: Renditions::default(),
            current_hyperlink: None,
            cursor_visible: last.ds.cursor_visible,
            width: f.width() as i64,
            hide_cursor: self.hide_cursor,
        };
        let mut initialized = initialized;

        if f.bell_count() != last.bell_count() {
            frame.out.push('\x07');
        }

        if self.has_title
            && f.is_title_initialized()
            && (!initialized
                || f.icon_name() != last.icon_name()
                || f.window_title() != last.window_title())
        {
            if f.icon_name() == f.window_title() {
                let _ = write!(frame.out, "\x1b]0;{}\x07", f.window_title());
            } else {
                let _ = write!(
                    frame.out,
                    "\x1b]1;{}\x07\x1b]2;{}\x07",
                    f.icon_name(),
                    f.window_title()
                );
            }
        }

        if let Some(clip) = f.clipboard()
            && last.clipboard() != Some(clip)
        {
            let _ = write!(frame.out, "\x1b]52;c;{clip}\x07");
        }

        if !initialized || f.ds.reverse_video != last.ds.reverse_video {
            frame.out.push_str(if f.ds.reverse_video {
                "\x1b[?5h"
            } else {
                "\x1b[?5l"
            });
        }

        if !initialized || f.width() != last.width() || f.height() != last.height() {
            // ED 0 from home rather than ED 2: some terminals copy the
            // screen into their scrollback on ED 2, which would pollute
            // the scrollback that rosh maintains.
            frame.out.push_str("\x1b[r\x1b[0m\x1b[H\x1b[J");
            initialized = false;
            frame.cursor_x = 0;
            frame.cursor_y = 0;
            frame.current_rendition = Renditions::default();
            frame.current_hyperlink = None;
        } else {
            frame.cursor_x = last.ds.cursor_col() as i64;
            frame.cursor_y = last.ds.cursor_row() as i64;
            frame.current_rendition = last.ds.renditions;
            frame.current_hyperlink.clone_from(&last.ds.hyperlink);
        }

        if !initialized {
            frame.cursor_visible = false;
            frame.out.push_str("\x1b[?25l");
        }

        let height = f.height();
        let width = f.width();
        let mut rows: Vec<Rc<Row>> = last.rows().to_vec();
        if initialized {
            if last.width() < width {
                for r in &mut rows {
                    Rc::make_mut(r)
                        .cells
                        .resize(width, Cell::blank(Color::Default));
                }
            }
            if rows.len() < height {
                rows.resize(height, Rc::new(Row::new(width, Color::Default)));
            }
            self.scroll_optimization(&mut frame, f, &mut rows);
        }

        let mut wrap = false;
        for y in 0..height {
            let old = if initialized { rows.get(y) } else { None };
            wrap = self.put_row(&mut frame, f, y, old, wrap);
            if wrap && f.rows()[y + 1].cells[0].joins_after(last_cell(&f.rows()[y])) {
                // Written on, the next row's first cell would join this
                // row's last cluster: position it explicitly instead.
                wrap = false;
                frame.cursor_x = -1;
                frame.cursor_y = -1;
            }
        }

        if self.has_kitty_graphics {
            emit_kitty_graphics_diff(&mut frame, initialized, last, f);
        }

        if !initialized
            || f.ds.cursor_row() as i64 != frame.cursor_y
            || f.ds.cursor_col() as i64 != frame.cursor_x
        {
            frame.append_move(f.ds.cursor_row() as i64, f.ds.cursor_col() as i64);
        }

        if !initialized || f.ds.cursor_visible != frame.cursor_visible {
            frame.out.push_str(if f.ds.cursor_visible {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            });
        }

        frame.update_rendition(f.ds.renditions, !initialized);
        frame.update_hyperlink(f.ds.hyperlink.as_ref(), !initialized);

        if !initialized || f.ds.bracketed_paste != last.ds.bracketed_paste {
            frame.out.push_str(if f.ds.bracketed_paste {
                "\x1b[?2004h"
            } else {
                "\x1b[?2004l"
            });
        }

        if !initialized || f.ds.mouse_reporting_mode != last.ds.mouse_reporting_mode {
            if f.ds.mouse_reporting_mode == 0 {
                frame
                    .out
                    .push_str("\x1b[?1003l\x1b[?1002l\x1b[?1001l\x1b[?1000l");
            } else {
                if last.ds.mouse_reporting_mode != 0 && initialized {
                    let _ = write!(frame.out, "\x1b[?{}l", last.ds.mouse_reporting_mode);
                }
                let _ = write!(frame.out, "\x1b[?{}h", f.ds.mouse_reporting_mode);
            }
        }

        if !initialized || f.ds.mouse_focus_event != last.ds.mouse_focus_event {
            frame.out.push_str(if f.ds.mouse_focus_event {
                "\x1b[?1004h"
            } else {
                "\x1b[?1004l"
            });
        }

        if !initialized || f.ds.mouse_alternate_scroll != last.ds.mouse_alternate_scroll {
            frame.out.push_str(if f.ds.mouse_alternate_scroll {
                "\x1b[?1007h"
            } else {
                "\x1b[?1007l"
            });
        }

        if !initialized || f.ds.mouse_encoding_mode != last.ds.mouse_encoding_mode {
            if f.ds.mouse_encoding_mode == 0 {
                frame.out.push_str("\x1b[?1015l\x1b[?1006l\x1b[?1005l");
            } else {
                if last.ds.mouse_encoding_mode != 0 && initialized {
                    let _ = write!(frame.out, "\x1b[?{}l", last.ds.mouse_encoding_mode);
                }
                let _ = write!(frame.out, "\x1b[?{}h", f.ds.mouse_encoding_mode);
            }
        }

        if !initialized || f.ds.cursor_style != last.ds.cursor_style {
            let _ = write!(frame.out, "\x1b[{} q", f.ds.cursor_style);
        }

        frame.out
    }

    /// Detect that the top of the screen moved up by `k` rows, emit DL/IL
    /// to do the same on the terminal, and apply it to the model `rows`.
    fn scroll_optimization(&self, frame: &mut FrameState, f: &Framebuffer, rows: &mut [Rc<Row>]) {
        let h = f.height();
        let first_id = f.rows()[0].id();
        if rows[0].id() == first_id {
            return;
        }
        let Some(k) = (1..h).find(|&k| rows[k].id() == first_id) else {
            return;
        };
        let matched = (0..h - k)
            .take_while(|&i| f.rows()[i].id() == rows[i + k].id())
            .count();
        let bottom = k + matched - 1; // last row of the scrolled region
        // Not worth it if nothing that moved still has the same contents.
        let useful = (0..matched).any(|i| {
            let (a, b) = (&f.rows()[i], &rows[i + k]);
            (Rc::ptr_eq(a, b) || a == b) && !a.is_blank()
        });
        if !useful {
            return;
        }

        frame.update_rendition(Renditions::default(), true);
        frame.update_hyperlink(None, true);
        frame.append_silent_move(0, 0);
        let _ = write!(frame.out, "\x1b[{k}M");
        if bottom + 1 < h {
            frame.cursor_x = -1;
            frame.cursor_y = -1;
            frame.append_silent_move((bottom + 1 - k) as i64, 0);
            let _ = write!(frame.out, "\x1b[{k}L");
        }
        // DL/IL move the cursor to the left margin on some terminals.
        frame.cursor_x = -1;
        frame.cursor_y = -1;

        let blank = Rc::new(Row::new(f.width(), Color::Default));
        for i in 0..=bottom {
            rows[i] = if i + k <= bottom {
                rows[i + k].clone()
            } else {
                blank.clone()
            };
        }
        let _ = self;
    }

    /// Draw one row. Returns whether the next row continues via a wrap.
    fn put_row(
        &self,
        frame: &mut FrameState,
        f: &Framebuffer,
        y: usize,
        old: Option<&Rc<Row>>,
        wrap: bool,
    ) -> bool {
        let row_arc = &f.rows()[y];
        let row: &Row = row_arc;
        let width = f.width();
        let mut x = 0usize;

        // Set when the terminal may have clobbered the cell at `x` (writing
        // over the left half of a wide character erases its right half).
        let mut force = false;

        // Forced to write the first column because of a wrap.
        if wrap {
            let cell = &row.cells[0];
            frame.update_rendition(cell.renditions, false);
            frame.update_hyperlink(cell.hyperlink(), false);
            frame.append_cell(cell);
            force = clobbers(cell, 0, old);
            x += cell.width();
            frame.cursor_x += cell.width() as i64;
        }

        if let Some(old) = old
            && Rc::ptr_eq(old, row_arc)
        {
            return false;
        }

        let wrap_this = row.wrap;
        let mut clear_count = 0usize;
        let mut wrote_last_cell = false;
        let mut blank_rend = Renditions::default();
        let mut blank_link: Option<Arc<Hyperlink>> = None;

        while x < width {
            let cell = &row.cells[x];
            if let Some(old) = old
                && clear_count == 0
                && !force
                && old.cells.get(x) == Some(cell)
            {
                x += cell.width();
                continue;
            }
            force = false;

            if cell.is_empty() {
                if clear_count == 0 {
                    blank_rend = cell.renditions;
                    blank_link = cell.hyperlink().cloned();
                }
                if cell.renditions == blank_rend && cell.hyperlink() == blank_link.as_ref() {
                    clear_count += 1;
                    x += 1;
                    continue;
                }
            }

            if clear_count > 0 {
                frame.append_silent_move(y as i64, (x - clear_count) as i64);
                frame.update_rendition(blank_rend, false);
                frame.update_hyperlink(blank_link.as_ref(), false);
                if self.can_use_erase(frame) && self.has_ech && clear_count > 4 {
                    let _ = write!(frame.out, "\x1b[{clear_count}X");
                } else {
                    frame.out.extend(std::iter::repeat_n(' ', clear_count));
                    frame.cursor_x = x as i64;
                }
                clear_count = 0;
                if cell.is_empty() {
                    blank_rend = cell.renditions;
                    blank_link = cell.hyperlink().cloned();
                    clear_count = 1;
                    x += 1;
                    continue;
                }
            }

            let cw = cell.width();
            // When printing the last character of a wrapping row, force an
            // explicit position: the input state may have the cursor in the
            // pending-wrap column, the output state in the last column.
            if wrap_this && x + cw >= width {
                frame.cursor_x = -1;
                frame.cursor_y = -1;
            }
            Self::write_through_gap(frame, row, y, x);
            if (frame.cursor_y, frame.cursor_x) == (y as i64, x as i64)
                && x > 0
                && cell.joins_after(cell_before(row, x))
            {
                // Written on, it would join the cluster before it.
                frame.cursor_x = -1;
                frame.cursor_y = -1;
            }
            frame.append_silent_move(y as i64, x as i64);
            frame.update_rendition(cell.renditions, false);
            frame.update_hyperlink(cell.hyperlink(), false);
            frame.append_cell(cell);
            if clobbers(cell, x, old) {
                force = true;
            }
            x += cw;
            frame.cursor_x += cw as i64;
            if x >= width {
                wrote_last_cell = true;
            }
        }

        if clear_count > 0 {
            frame.append_silent_move(y as i64, (x - clear_count) as i64);
            frame.update_rendition(blank_rend, false);
            frame.update_hyperlink(blank_link.as_ref(), false);
            if self.can_use_erase(frame) && !wrap_this {
                frame.out.push_str("\x1b[K");
            } else {
                frame.out.extend(std::iter::repeat_n(' ', clear_count));
                frame.cursor_x = x as i64;
                wrote_last_cell = true;
            }
        }

        if !(wrote_last_cell && y + 1 < f.height()) {
            if frame.cursor_x >= frame.width {
                // Pending-wrap position: semantics differ between
                // terminals, so forget where we are.
                frame.cursor_x = -1;
                frame.cursor_y = -1;
            }
            return false;
        }
        if wrap_this {
            // Let the real cursor wrap, so word selection groups the lines.
            frame.cursor_x = 0;
            frame.cursor_y += 1;
            return true;
        }
        frame.out.push_str("\r\n");
        frame.cursor_x = 0;
        frame.cursor_y += 1;
        false
    }

    /// When the cursor is a few unchanged cells to the left of `x` on row
    /// `y`, rewriting those cells is shorter than moving over them.
    fn write_through_gap(frame: &mut FrameState, row: &Row, y: usize, x: usize) {
        const MAX_GAP: usize = 4;
        let (cx, cy) = (frame.cursor_x, frame.cursor_y);
        if cy != y as i64 || cx < 0 || cx as usize >= x || x - cx as usize > MAX_GAP {
            return;
        }
        let start = cx as usize;
        if start > 0 && row.cells[start - 1].wide {
            return; // the cursor sits on a placeholder half
        }
        let gap = &row.cells[start..x];
        let plain = gap.iter().all(|c| {
            !c.wide
                && c.renditions == frame.current_rendition
                && c.hyperlink() == frame.current_hyperlink.as_ref()
        }) && (start.max(1)..=x.min(row.cells.len() - 1))
            .all(|i| !row.cells[i].joins_after(cell_before(row, i)));
        if !plain {
            return;
        }
        let mut text = String::new();
        for c in gap {
            c.write_grapheme(&mut text);
        }
        if text.len() < cuf((x - start) as i64).len() {
            frame.out.push_str(&text);
            frame.cursor_x = x as i64;
        }
    }

    fn can_use_erase(&self, frame: &FrameState) -> bool {
        self.has_bce
            || (frame.current_rendition == Renditions::default()
                && frame.current_hyperlink.is_none())
    }
}

/// Whether drawing `cell` at `x` erases the cell after it on the terminal:
/// it lands on the left half of a wide character there (a narrow cell on
/// one at `x`, a wide cell's right half on one at `x + 1`), whose right half
/// the terminal then blanks.
fn clobbers(cell: &Cell, x: usize, old: Option<&Rc<Row>>) -> bool {
    let wide_at = |i: usize| old.is_some_and(|o| o.cells.get(i).is_some_and(|c| c.wide));
    if cell.wide {
        wide_at(x + 1)
    } else {
        wide_at(x)
    }
}

/// The cell drawn just before column `x` (> 0): the wide character when
/// `x - 1` is its placeholder.
fn cell_before(row: &Row, x: usize) -> &Cell {
    if x >= 2 && row.cells[x - 2].wide {
        &row.cells[x - 2]
    } else {
        &row.cells[x - 1]
    }
}

/// The cell drawn in a row's last column.
fn last_cell(row: &Row) -> &Cell {
    cell_before(row, row.cells.len())
}

/// Render a row as a self-contained line of text with SGR attributes
/// (used for scrollback lines). Trailing blanks are dropped.
#[must_use]
pub fn render_line(row: &Row) -> String {
    let end = row
        .cells
        .iter()
        .rposition(|c| !c.is_blank() || c.renditions.bg != Color::Default)
        .map_or(0, |i| i + 1);
    let mut out = String::new();
    let mut current = Renditions::default();
    let mut x = 0;
    while x < end {
        let cell = &row.cells[x];
        if cell.renditions != current {
            cell.renditions.write_sgr(&mut out);
            current = cell.renditions;
        }
        cell.write_grapheme(&mut out);
        x += cell.width();
    }
    if current != Renditions::default() {
        out.push_str("\x1b[0m");
    }
    out
}

fn cup(y: i64, x: i64) -> String {
    match (y, x) {
        (0, 0) => "\x1b[H".into(),
        (_, 0) => format!("\x1b[{}H", y + 1),
        _ => format!("\x1b[{};{}H", y + 1, x + 1),
    }
}

fn emit_kitty_graphics_diff(
    frame: &mut FrameState,
    initialized: bool,
    last: &Framebuffer,
    f: &Framebuffer,
) {
    let prev = last.kitty_graphics();
    let curr = f.kitty_graphics();
    if initialized && prev == curr {
        return;
    }
    let push_chunks = |frame: &mut FrameState, chunks: &[std::sync::Arc<str>]| {
        for chunk in chunks {
            frame.out.push_str("\x1b_");
            frame.out.push_str(chunk);
            frame.out.push_str("\x1b\\");
        }
    };
    // Its data, its animation (frames, then playback), then its placements.
    let emit_image = |frame: &mut FrameState, img: &super::kitty::KittyImage| {
        frame.append_silent_move(img.row as i64, img.col as i64);
        push_chunks(frame, img.data_chunks());
        push_chunks(frame, &img.frames);
        push_chunks(frame, &img.controls);
        push_chunks(frame, img.placement_chunks());
        frame.cursor_x = -1;
        frame.cursor_y = -1;
    };

    if !initialized {
        if !curr.is_empty() {
            frame.out.push_str(super::kitty::DELETE_ALL_SEQ);
            for img in curr.images() {
                emit_image(frame, img);
            }
        } else if !prev.is_empty() {
            frame.out.push_str(super::kitty::DELETE_ALL_SEQ);
        }
        return;
    }

    if curr.is_empty() {
        if !prev.is_empty() {
            frame.out.push_str(super::kitty::DELETE_ALL_SEQ);
        }
        return;
    }

    // The client already has an image's data when only its placements
    // changed (`a=d,d=a` then `a=p`, or scrolling): delete its placements
    // (lowercase `d=i` keeps the data) and place it again, instead of
    // sending the whole image again.
    // The same data, and frames only added to (a frame sent twice is two).
    let placement_only = |old: &super::kitty::KittyImage, new: &super::kitty::KittyImage| {
        old.key == new.key
            && old.explicit_id.is_some()
            && old.data_id == new.data_id
            && !new.data_places()
            && new.frames.len() >= old.frames.len()
            && new.frames[..old.frames.len()] == old.frames[..]
    };
    // Only frames added or playback changed: drawn as it was, however placed.
    let animation_only = |old: &super::kitty::KittyImage, new: &super::kitty::KittyImage| {
        old.key == new.key
            && old.explicit_id.is_some()
            && old.data_id == new.data_id
            && new.placed == old.placed
            && new.row == old.row
            && new.col == old.col
            && new.chunks == old.chunks
            && new.frames.len() >= old.frames.len()
            && new.frames[..old.frames.len()] == old.frames[..]
    };
    let same = |old: &super::kitty::KittyImage, new: &super::kitty::KittyImage| {
        new.placed == old.placed
            && new.row == old.row
            && new.col == old.col
            && new.chunks == old.chunks
            && new.frames.len() == old.frames.len()
            && new.controls == old.controls
    };

    // Find removed or replaced images from `prev`. If any removed/replaced
    // image lacked an explicit Kitty image ID, fall back to delete-all + redraw.
    let mut removed_ids = Vec::new();
    let mut need_full_redraw = false;
    for old in prev.images() {
        let next = curr.images().iter().find(|n| n.key == old.key);
        if next.is_some_and(|n| same(old, n) || animation_only(old, n) || placement_only(old, n)) {
            continue;
        }
        if let Some(id) = old.explicit_id {
            removed_ids.push(id);
        } else {
            need_full_redraw = true;
            break;
        }
    }

    if need_full_redraw {
        frame.out.push_str(super::kitty::DELETE_ALL_SEQ);
        for img in curr.images() {
            emit_image(frame, img);
        }
        return;
    }

    for id in removed_ids {
        let _ = write!(frame.out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
    }
    for img in curr.images() {
        let old = prev.images().iter().find(|o| o.key == img.key);
        if old.is_some_and(|o| same(o, img)) {
            continue;
        }
        match (old, img.explicit_id) {
            (Some(old), Some(_)) if animation_only(old, img) => {
                push_chunks(frame, &img.frames[old.frames.len()..]);
                for control in &img.controls {
                    if !old.controls.contains(control) {
                        push_chunks(frame, std::slice::from_ref(control));
                    }
                }
            }
            (Some(old), Some(id)) if placement_only(old, img) => {
                // The frames it has not had, and the playback commands changed.
                push_chunks(frame, &img.frames[old.frames.len()..]);
                for control in &img.controls {
                    if !old.controls.contains(control) {
                        push_chunks(frame, std::slice::from_ref(control));
                    }
                }
                let placements_changed = old.placed != img.placed
                    || old.row != img.row
                    || old.col != img.col
                    || old.placement_chunks() != img.placement_chunks();
                if !placements_changed {
                    continue;
                }
                if old.placed {
                    let _ = write!(frame.out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\");
                }
                if img.placed {
                    frame.append_silent_move(img.row as i64, img.col as i64);
                    for chunk in img.placement_chunks() {
                        frame.out.push_str("\x1b_");
                        frame.out.push_str(chunk);
                        frame.out.push_str("\x1b\\");
                    }
                    frame.cursor_x = -1;
                    frame.cursor_y = -1;
                }
            }
            _ => emit_image(frame, img),
        }
    }
}

fn cuf(n: i64) -> String {
    if n == 1 {
        "\x1b[C".into()
    } else {
        format!("\x1b[{n}C")
    }
}

struct FrameState {
    out: String,
    /// -1 means unknown.
    cursor_x: i64,
    cursor_y: i64,
    current_rendition: Renditions,
    current_hyperlink: Option<Arc<Hyperlink>>,
    cursor_visible: bool,
    width: i64,
    hide_cursor: bool,
}

impl FrameState {
    fn append_cell(&mut self, cell: &Cell) {
        cell.write_grapheme(&mut self.out);
    }

    fn append_silent_move(&mut self, y: i64, x: i64) {
        if self.cursor_x == x && self.cursor_y == y {
            return;
        }
        if self.cursor_visible && self.hide_cursor {
            self.out.push_str("\x1b[?25l");
            self.cursor_visible = false;
        }
        self.append_move(y, x);
    }

    /// Move the cursor with the shortest sequence that does it.
    fn append_move(&mut self, y: i64, x: i64) {
        let (last_x, last_y) = (self.cursor_x, self.cursor_y);
        self.cursor_x = x;
        self.cursor_y = y;
        let mut best = cup(y, x);
        if last_x >= 0 && last_y >= 0 && last_x < self.width {
            let mut consider = |s: String| {
                if s.len() < best.len() {
                    best = s;
                }
            };
            let dy = y - last_y;
            let dx = x - last_x;
            if dy == 0 && dx < 0 && dx > -5 {
                consider("\x08".repeat(dx.unsigned_abs() as usize));
            }
            if dy == 0 && dx > 0 {
                consider(cuf(dx));
            }
            if dy == 0 && dx != 0 {
                consider(if x == 0 {
                    "\r".into()
                } else {
                    format!("\x1b[{}G", x + 1)
                });
            }
            if (1..5).contains(&dy) {
                // CR LF... then right: LF never scrolls here (y < height).
                let mut s = String::new();
                if last_x != 0 && x < last_x {
                    s.push('\r');
                    s.extend(std::iter::repeat_n('\n', dy as usize));
                    if x > 0 {
                        s.push_str(&cuf(x));
                    }
                } else {
                    s.extend(std::iter::repeat_n('\n', dy as usize));
                    if x > last_x {
                        s.push_str(&cuf(x - last_x));
                    }
                }
                consider(s);
            }
        }
        self.out.push_str(&best);
    }

    fn update_rendition(&mut self, r: Renditions, force: bool) {
        if force || self.current_rendition != r {
            r.write_sgr(&mut self.out);
            self.current_rendition = r;
        }
    }

    fn update_hyperlink(&mut self, h: Option<&Arc<Hyperlink>>, force: bool) {
        if force || self.current_hyperlink.as_ref() != h {
            match h {
                Some(l) => {
                    let _ = write!(self.out, "\x1b]8;{};{}\x1b\\", l.params, l.url);
                }
                None => self.out.push_str("\x1b]8;;\x1b\\"),
            }
            self.current_hyperlink = h.cloned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::emulator::Parser;
    use super::*;

    fn feed(fb: &mut Framebuffer, s: &[u8]) {
        let mut p = Parser::default();
        let mut sink = Vec::new();
        p.feed(fb, &mut sink, s);
    }

    /// Applying `new_frame(old -> new)` to a copy of `old` must give `new`.
    fn check_roundtrip(old: &Framebuffer, new: &Framebuffer) {
        let d = Display::for_wire();
        let diff = d.new_frame(true, old, new);
        let mut replay = old.clone();
        feed(&mut replay, diff.as_bytes());
        assert_eq!(replay.text(), new.text(), "diff {diff:?}");
        for y in 0..new.height() {
            assert_eq!(
                replay.row(y).cells,
                new.row(y).cells,
                "row {y} diff {diff:?}"
            );
        }
        assert_eq!(replay.ds, new.ds, "diff {diff:?}");

        let full = d.new_frame(false, old, new);
        let mut replay = Framebuffer::new(new.width(), new.height());
        feed(&mut replay, full.as_bytes());
        assert_eq!(replay.text(), new.text());
    }

    #[test]
    fn scroll_and_edit() {
        let mut a = Framebuffer::new(20, 6);
        feed(&mut a, b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix");
        let mut b = a.clone();
        feed(&mut b, b"\r\nseven\r\neight\x1b[1;1Hx");
        check_roundtrip(&a, &b);
        let d = Display::for_wire().new_frame(true, &a, &b);
        assert!(d.contains("\x1b[2M"), "expected a scroll: {d:?}");
    }

    #[test]
    fn partial_region_scroll() {
        let mut a = Framebuffer::new(10, 6);
        feed(&mut a, b"a\r\nb\r\nc\r\nd\r\ne\r\nstatus");
        let mut b = a.clone();
        feed(&mut b, b"\x1b[1;5r\x1b[5;1H\nnew\x1b[r");
        check_roundtrip(&a, &b);
    }

    #[test]
    fn blank_rows_are_not_scroll_candidates() {
        // mosh #1400: identical blank rows must not trigger a bogus scroll.
        let mut a = Framebuffer::new(10, 5);
        feed(&mut a, b"x\r\n\r\n\r\n\r\ny");
        let mut b = a.clone();
        feed(&mut b, b"\x1b[1;1H\x1b[K\x1b[5;1H\x1b[K");
        check_roundtrip(&a, &b);
    }

    #[test]
    fn attributes_wide_wrap() {
        let mut a = Framebuffer::new(8, 4);
        feed(&mut a, b"hello");
        let mut b = a.clone();
        feed(
            &mut b,
            "\x1b[1;31mred\x1b[44m   \x1b[0m中文 wraps here and more".as_bytes(),
        );
        check_roundtrip(&a, &b);
        let mut c = b.clone();
        feed(
            &mut c,
            b"\x1b[2J\x1b[H\x1b[?25l\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[5 q",
        );
        check_roundtrip(&b, &c);
    }

    #[test]
    fn resize_full_redraw() {
        let mut a = Framebuffer::new(10, 4);
        feed(&mut a, b"abc");
        let mut b = a.clone();
        b.resize(12, 3);
        feed(&mut b, b"def");
        let d = Display::for_wire().new_frame(true, &a, &b);
        let mut replay = a.clone();
        replay.resize(12, 3);
        feed(&mut replay, d.as_bytes());
        assert_eq!(replay.text(), b.text());
    }

    #[test]
    fn kitty_graphics_roundtrip_over_wire_and_deletes_cleanly() {
        let a = Framebuffer::new(20, 6);
        let mut b = a.clone();
        feed(
            &mut b,
            b"\x1b[2;3H\x1b_Ga=T,f=100,i=42,q=2,C=1,m=1;AAAA\x1b\\\x1b_Gm=0;BBBB\x1b\\",
        );
        assert_eq!(b.kitty_graphics().images().len(), 1);
        check_roundtrip(&a, &b);

        // Removing the image emits a targeted delete and round-trips cleanly.
        let mut c = b.clone();
        feed(&mut c, b"\x1b_Ga=d,d=I,i=42,q=2\x1b\\");
        assert!(c.kitty_graphics().is_empty());
        let diff = Display::for_wire().new_frame(true, &b, &c);
        assert!(diff.contains("\x1b_Ga=d,d=A,q=2\x1b\\"), "{diff:?}");
        check_roundtrip(&b, &c);
    }

    /// pi-tui's alt-screen redraws (chorus's TUI): an image is uploaded
    /// once, then each redraw deletes the placements (`d=a`, data kept) and
    /// places it again (`a=p,i=N`). The image must stay, and the client only
    /// gets the placement, not the data again.
    #[test]
    fn kitty_placement_only_redraws_keep_the_image() {
        let a = Framebuffer::new(20, 6);
        let mut b = a.clone();
        feed(
            &mut b,
            b"\x1b[2;1H\x1b_Ga=T,f=100,i=42,q=2,c=4,r=2,C=1,m=1;AAAA\x1b\\\x1b_Gm=0;BBBB\x1b\\",
        );
        assert!(b.kitty_graphics().images()[0].placed);

        // Placements deleted: hidden, its data kept.
        let mut hidden = b.clone();
        feed(&mut hidden, b"\x1b_Ga=d,d=a,q=2\x1b\\");
        let img = &hidden.kitty_graphics().images()[0];
        assert!(!img.placed);
        assert!(img.chunks[0].starts_with("Ga=t,"), "{:?}", img.chunks[0]);
        let diff = Display::for_wire().new_frame(true, &b, &hidden);
        assert!(diff.contains("\x1b_Ga=d,d=i,i=42,q=2\x1b\\"), "{diff:?}");
        assert!(
            !diff.contains("d=I") && !diff.contains("d=A") && !diff.contains("AAAA"),
            "{diff:?}"
        );

        // Placed again, one row lower: shown, and only the placement is sent.
        let mut c = b.clone();
        feed(
            &mut c,
            b"\x1b_Ga=d,d=a,q=2\x1b\\\x1b[3;1H\x1b_Ga=p,i=42,c=4,r=2,C=1,q=2\x1b\\",
        );
        let img = &c.kitty_graphics().images()[0];
        assert!(img.placed);
        assert_eq!(img.row, 2);
        let diff = Display::for_wire().new_frame(true, &b, &c);
        assert!(diff.contains("\x1b_Ga=d,d=i,i=42,q=2\x1b\\"), "{diff:?}");
        assert!(
            diff.contains("\x1b_Ga=p,i=42,c=4,r=2,C=1,q=2\x1b\\"),
            "{diff:?}"
        );
        assert!(
            !diff.contains("d=I") && !diff.contains("d=A") && !diff.contains("AAAA"),
            "{diff:?}"
        );
        check_roundtrip(&b, &c);

        // A client starting fresh gets the data (transmit only) and the placement.
        let full = Display::for_wire().new_frame(false, &a, &c);
        assert!(
            full.contains("Ga=t,f=100,i=42") && full.contains("BBBB"),
            "{full:?}"
        );
        assert!(full.contains("Ga=p,i=42"), "{full:?}");
        let mut fresh = Framebuffer::new(20, 6);
        feed(&mut fresh, full.as_bytes());
        assert!(fresh.kitty_graphics().images()[0].placed);
        assert_eq!(fresh.kitty_graphics().images()[0].row, 2);

        // Erasing the screen while it is hidden keeps the data, and freeing
        // it (uppercase) removes it.
        let mut erased = hidden.clone();
        feed(&mut erased, b"\x1b[H\x1b[J\x1b[3S");
        assert_eq!(erased.kitty_graphics().images().len(), 1);
        feed(&mut erased, b"\x1b_Ga=d,d=I,i=42,q=2\x1b\\");
        assert!(erased.kitty_graphics().is_empty());
    }

    /// Kitty animation (Ghostty 1.4 plays it): frames, compositions and
    /// playback reach a new client whole, and an update sends only what the
    /// client has not had, since a frame sent twice is two frames.
    #[test]
    fn kitty_animation_reaches_clients_once() {
        let count = |s: &str, pat: &str| s.matches(pat).count();
        let empty = Framebuffer::new(30, 8);
        let mut a = empty.clone();
        feed(
            &mut a,
            b"\x1b[2;1H\x1b_Ga=T,f=100,i=7,q=2,c=4,r=2,C=1;BASE\x1b\\\x1b_Ga=f,i=7,f=100,z=500,q=2;F2\x1b\\\x1b_Ga=f,i=7,f=100,z=500,q=2,m=1;F3a\x1b\\\x1b_Gm=0;F3b\x1b\\\x1b_Ga=a,i=7,s=3,v=1,q=2\x1b\\",
        );
        let img = &a.kitty_graphics().images()[0];
        assert_eq!(img.frames.len(), 3, "two frames, the second in two chunks");
        assert_eq!(img.controls.len(), 1);

        // A new client: data, frames, playback, once each.
        let full = Display::for_wire().new_frame(false, &empty, &a);
        assert_eq!(count(&full, "BASE"), 1, "{full:?}");
        assert_eq!(count(&full, "Ga=f,i=7"), 2, "{full:?}");
        assert_eq!(count(&full, "Gm=0;F3b"), 1, "{full:?}");
        assert!(
            full.find("BASE") < full.find("F2") && full.find("F3b") < full.find("s=3"),
            "{full:?}"
        );
        let mut fresh = empty.clone();
        feed(&mut fresh, full.as_bytes());
        assert_eq!(fresh.kitty_graphics(), a.kitty_graphics());

        // Another frame: only it.
        let mut b = a.clone();
        feed(&mut b, b"\x1b_Ga=f,i=7,f=100,z=500,q=2;F4\x1b\\");
        let diff = Display::for_wire().new_frame(true, &a, &b);
        assert_eq!(count(&diff, "Ga=f"), 1, "{diff:?}");
        assert!(
            diff.contains("F4") && !diff.contains("BASE") && !diff.contains("F2"),
            "{diff:?}"
        );
        assert!(
            !diff.contains("d=i") && !diff.contains("d=I") && !diff.contains("d=A"),
            "{diff:?}"
        );
        let mut replay = a.clone();
        feed(&mut replay, diff.as_bytes());
        assert_eq!(replay.kitty_graphics(), b.kitty_graphics());

        // A TUI's redraw (delete placements, place again): no frame again.
        let mut c = b.clone();
        feed(
            &mut c,
            b"\x1b_Ga=d,d=a,q=2\x1b\\\x1b[3;1H\x1b_Ga=p,i=7,c=4,r=2,C=1,q=2\x1b\\",
        );
        assert_eq!(c.kitty_graphics().images()[0].frames.len(), 4, "kept");
        let diff = Display::for_wire().new_frame(true, &b, &c);
        assert!(!diff.contains("Ga=f") && !diff.contains("BASE"), "{diff:?}");
        assert!(
            diff.contains("Ga=d,d=i,i=7") && diff.contains("Ga=p,i=7"),
            "{diff:?}"
        );

        // Stepping it by hand: one command kept, only the step sent.
        let mut d = c.clone();
        for n in 1..=20 {
            feed(&mut d, format!("\x1b_Ga=a,i=7,c={n},q=2\x1b\\").as_bytes());
        }
        assert_eq!(
            d.kitty_graphics().images()[0].controls.len(),
            2,
            "play state and current frame"
        );
        let diff = Display::for_wire().new_frame(true, &c, &d);
        assert_eq!(count(&diff, "Ga=a"), 1, "{diff:?}");
        assert!(diff.contains("c=20") && !diff.contains("Ga=p"), "{diff:?}");

        // Frames of an image not here are not kept; freeing it frees them.
        let mut e = d.clone();
        feed(
            &mut e,
            b"\x1b_Ga=f,i=99,f=100;X\x1b\\\x1b_Ga=d,d=I,i=7,q=2\x1b\\",
        );
        assert!(e.kitty_graphics().is_empty());
    }

    #[test]
    fn kitty_graphics_clear_on_erase_and_scroll_off() {
        let mut a = Framebuffer::new(20, 6);
        feed(&mut a, b"\x1b[3;2H\x1b_Ga=T,f=100,q=2;AAAA\x1b\\");
        assert_eq!(a.kitty_graphics().images().len(), 1);
        assert_eq!(a.kitty_graphics().images()[0].row, 2);

        // `clear` (CSI 2 J) clears the image and emits delete-all.
        let mut cleared = a.clone();
        feed(&mut cleared, b"\x1b[H\x1b[2J");
        assert!(cleared.kitty_graphics().is_empty());
        let diff = Display::for_wire().new_frame(true, &a, &cleared);
        assert!(diff.contains("\x1b_Ga=d,d=A,q=2\x1b\\"), "{diff:?}");
        let repaint = Display::for_wire().new_frame(false, &a, &cleared);
        assert!(repaint.contains("\x1b_Ga=d,d=A,q=2\x1b\\"), "{repaint:?}");

        // Fish-style clear (`CSI H` + `CSI 0 J`) also clears it.
        let mut fish_cleared = a.clone();
        feed(&mut fish_cleared, b"\x1b[H\x1b[J");
        assert!(fish_cleared.kitty_graphics().is_empty());

        // Scrolling shifts the image up and evicts it once past row 0.
        let mut scrolled = a.clone();
        feed(&mut scrolled, b"\x1b[2S");
        assert_eq!(scrolled.kitty_graphics().images().len(), 1);
        assert_eq!(scrolled.kitty_graphics().images()[0].row, 0);
        feed(&mut scrolled, b"\x1b[1S");
        assert!(scrolled.kitty_graphics().is_empty());
        let off = Display::for_wire().new_frame(true, &a, &scrolled);
        assert!(off.contains("\x1b_Ga=d,d=A,q=2\x1b\\"), "{off:?}");
    }
}
