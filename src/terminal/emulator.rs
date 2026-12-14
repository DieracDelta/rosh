//! VT/xterm emulation on top of a [`Framebuffer`].
//!
//! Escape sequence parsing is done by the `vte` crate (Alacritty's
//! implementation of Paul Williams' DEC parser state machine), which is
//! fuzzed and used by several terminals. mosh carries its own parser and
//! action classes (~1k lines with a heap-allocated, virtually dispatched
//! `Action` per byte).

use super::cell::{Color, Hyperlink, char_width};
use super::framebuffer::{Charset, Framebuffer};
use std::sync::Arc;

/// Attributes that are visible even on a space.
const BLANK_VISIBLE: u16 =
    super::cell::attr::INVERSE | super::cell::attr::UNDERLINE | super::cell::attr::STRIKE;

/// Largest OSC string accepted (OSC 52 clipboard payloads can be big).
pub const OSC_MAX: usize = 1 << 16;
const TITLE_MAX: usize = 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ApcScan {
    #[default]
    Ground,
    SawEsc,
    SawApc,
    InKitty,
    InKittyEsc,
    DropKitty,
    DropKittyEsc,
}

/// Escape-sequence parser state. Boxed: the OSC buffer is inline.
pub struct Parser {
    vte: Box<vte::Parser<OSC_MAX>>,
    apc_state: ApcScan,
    apc_buf: Vec<u8>,
}

impl Default for Parser {
    fn default() -> Self {
        Self {
            vte: Box::new(vte::Parser::new_with_size()),
            apc_state: ApcScan::Ground,
            apc_buf: Vec::new(),
        }
    }
}

impl std::fmt::Debug for Parser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Parser")
    }
}

impl Parser {
    /// Feed terminal output into the framebuffer. Replies the terminal
    /// would send to the application (e.g. cursor position reports) are
    /// appended to `to_host`.
    pub fn feed(&mut self, fb: &mut Framebuffer, to_host: &mut Vec<u8>, bytes: &[u8]) {
        let mut plain_start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            match self.apc_state {
                ApcScan::Ground => {
                    if b == 0x1b {
                        if plain_start < i {
                            let mut p = Performer { fb, to_host };
                            self.vte.advance(&mut p, &bytes[plain_start..i]);
                        }
                        self.apc_state = ApcScan::SawEsc;
                        plain_start = i + 1;
                    }
                }
                ApcScan::SawEsc => {
                    if b == b'_' {
                        self.apc_state = ApcScan::SawApc;
                        plain_start = i + 1;
                    } else {
                        let mut p = Performer { fb, to_host };
                        self.vte.advance(&mut p, &[0x1b, b]);
                        self.apc_state = ApcScan::Ground;
                        plain_start = i + 1;
                    }
                }
                ApcScan::SawApc => {
                    if b == b'G' {
                        self.apc_buf.clear();
                        self.apc_buf.push(b'G');
                        self.apc_state = ApcScan::InKitty;
                        plain_start = i + 1;
                    } else {
                        let mut p = Performer { fb, to_host };
                        self.vte.advance(&mut p, &[0x1b, b'_', b]);
                        self.apc_state = ApcScan::Ground;
                        plain_start = i + 1;
                    }
                }
                ApcScan::InKitty => {
                    if b == 0x1b {
                        self.apc_state = ApcScan::InKittyEsc;
                    } else if b == 0x18 || b == 0x1a {
                        self.apc_buf.clear();
                        self.apc_state = ApcScan::Ground;
                    } else if self.apc_buf.len() < super::kitty::MAX_PAYLOAD_BYTES {
                        self.apc_buf.push(b);
                    } else {
                        self.apc_buf.clear();
                        self.apc_state = ApcScan::DropKitty;
                    }
                    plain_start = i + 1;
                }
                ApcScan::InKittyEsc => {
                    if b == b'\\' {
                        if let Ok(payload) = std::str::from_utf8(&self.apc_buf) {
                            if fb.kitty_graphics_capable()
                                && let Some(reply) = super::kitty::query_reply(payload)
                            {
                                to_host.extend_from_slice(reply.as_bytes());
                            } else {
                                fb.apply_kitty_graphics(payload);
                            }
                        }
                        self.apc_buf.clear();
                        self.apc_state = ApcScan::Ground;
                    } else if b == 0x18 || b == 0x1a {
                        self.apc_buf.clear();
                        self.apc_state = ApcScan::Ground;
                    } else {
                        self.apc_buf.clear();
                        self.apc_state = ApcScan::Ground;
                        let mut p = Performer { fb, to_host };
                        self.vte.advance(&mut p, &[0x1b, b]);
                    }
                    plain_start = i + 1;
                }
                ApcScan::DropKitty => {
                    if b == 0x1b {
                        self.apc_state = ApcScan::DropKittyEsc;
                    } else if b == 0x18 || b == 0x1a {
                        self.apc_state = ApcScan::Ground;
                    }
                    plain_start = i + 1;
                }
                ApcScan::DropKittyEsc => {
                    if b == b'\\' || b == 0x18 || b == 0x1a {
                        self.apc_state = ApcScan::Ground;
                    } else {
                        self.apc_state = ApcScan::DropKitty;
                    }
                    plain_start = i + 1;
                }
            }
            i += 1;
        }
        if self.apc_state == ApcScan::Ground && plain_start < bytes.len() {
            let mut p = Performer { fb, to_host };
            self.vte.advance(&mut p, &bytes[plain_start..]);
        }
    }
}

struct Performer<'a> {
    fb: &'a mut Framebuffer,
    to_host: &'a mut Vec<u8>,
}

fn dec_special_graphics(c: char) -> char {
    match c {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => c,
    }
}

/// CSI parameters with mosh/xterm defaulting (0 or missing => default).
struct Params {
    v: Vec<Vec<u16>>,
}

impl Params {
    fn get(&self, n: usize, default: i64) -> i64 {
        match self.v.get(n).and_then(|p| p.first()) {
            Some(&x) if x >= 1 => i64::from(x),
            _ => default,
        }
    }

    /// Raw value, 0 if missing.
    fn raw(&self, n: usize) -> u16 {
        self.v.get(n).and_then(|p| p.first()).copied().unwrap_or(0)
    }

    fn len(&self) -> usize {
        self.v.len()
    }
}

impl Performer<'_> {
    fn ds(&mut self) -> &mut super::framebuffer::DrawState {
        &mut self.fb.ds
    }

    fn clear_line(&mut self, row: usize, start: usize, end_inclusive: usize) {
        let w = self.fb.width();
        let end = end_inclusive.min(w - 1);
        if start > end {
            return;
        }
        let bg = self.fb.ds.background();
        let r = self.fb.row_mut(row);
        r.clear_wide_overlap(start, bg);
        for c in &mut r.cells[start..=end] {
            c.reset(bg);
        }
        if end == w - 1 {
            r.wrap = false;
        }
    }

    fn ht_n(&mut self, count: i64) {
        let col = self.fb.ds.next_tab(count);
        // HT is the only operation that preserves, but does not set, the
        // pending-wrap state. It also starts a new grapheme.
        let saved = self.fb.ds.next_print_will_wrap;
        self.ds().move_col(col as i64, false, false);
        self.fb.ds.next_print_will_wrap = saved;
    }

    fn linefeed(&mut self) {
        self.fb.move_rows_autoscroll(1);
    }

    fn reverse_index(&mut self) {
        self.fb.move_rows_autoscroll(-1);
    }

    fn set_dec_mode(&mut self, p: u16, on: bool) {
        let ds = &mut self.fb.ds;
        match p {
            1 => ds.application_mode_cursor_keys = on,
            3 => {
                // 80/132 column switch: ignore, but clear the screen.
                ds.move_row(0, false);
                ds.move_col(0, false, false);
                for y in 0..self.fb.height() {
                    self.fb.reset_row(y);
                }
            }
            5 => ds.reverse_video = on,
            6 => {
                ds.origin_mode = on;
                ds.move_row(0, false);
                ds.move_col(0, false, false);
            }
            7 => ds.auto_wrap_mode = on,
            25 => ds.cursor_visible = on,
            9 | 1000..=1003 => ds.mouse_reporting_mode = if on { p } else { 0 },
            1004 => ds.mouse_focus_event = on,
            1005 | 1006 | 1015 => ds.mouse_encoding_mode = if on { p } else { 0 },
            1007 => ds.mouse_alternate_scroll = on,
            2004 => ds.bracketed_paste = on,
            47 => {
                if on {
                    self.fb.enter_alt_screen(false);
                } else {
                    self.fb.leave_alt_screen(false);
                }
            }
            1047 => {
                if on {
                    self.fb.enter_alt_screen(false);
                } else {
                    self.fb.leave_alt_screen(false);
                }
            }
            1048 => {
                if on {
                    ds.save_cursor();
                } else {
                    ds.restore_cursor();
                }
            }
            1049 => {
                if on {
                    self.fb.enter_alt_screen(true);
                } else {
                    self.fb.leave_alt_screen(true);
                }
            }
            _ => {}
        }
    }

    fn sgr(&mut self, params: &Params) {
        let r = &mut self.fb.ds.renditions;
        if params.len() == 0 {
            r.apply_sgr(0);
            return;
        }
        let mut i = 0;
        while i < params.len() {
            let sub = &params.v[i];
            let p = sub.first().copied().unwrap_or(0);
            if p == 38 || p == 48 || p == 58 {
                // Extended colors, either colon sub-parameters (38:2::r:g:b,
                // 38:5:n) or semicolon-separated (38;2;r;g;b, 38;5;n).
                let (color, consumed) = if sub.len() > 1 {
                    (parse_ext_color(&sub[1..], true), 1)
                } else {
                    let rest: Vec<u16> = params.v[i + 1..]
                        .iter()
                        .map(|s| s.first().copied().unwrap_or(0))
                        .collect();
                    let n = match rest.first() {
                        Some(5) => 2,
                        Some(2) => 4,
                        _ => 0,
                    };
                    (parse_ext_color(&rest, false), 1 + n)
                };
                if let Some(c) = color {
                    match p {
                        38 => r.fg = c,
                        48 => r.bg = c,
                        _ => {} // underline color: not tracked
                    }
                }
                i += consumed;
                continue;
            }
            r.apply_sgr(p);
            i += 1;
        }
    }

    fn osc(&mut self, params: &[&[u8]], bell_terminated: bool) {
        let Some(cmd) = params.first() else { return };
        let join_from = |n: usize| -> String {
            let parts: Vec<String> = params
                .iter()
                .skip(n)
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();
            parts.join(";")
        };
        match *cmd {
            b"0" | b"1" | b"2" | b"" => {
                let mut title = join_from(1);
                if title.len() > TITLE_MAX {
                    let mut end = TITLE_MAX;
                    while !title.is_char_boundary(end) {
                        end -= 1;
                    }
                    title.truncate(end);
                }
                self.fb.set_title_initialized();
                if *cmd != b"2" {
                    self.fb.set_icon_name(title.clone());
                }
                if *cmd != b"1" {
                    self.fb.set_window_title(title);
                }
            }
            b"52" => {
                // OSC 52 ; selection ; base64-data. Queries ("?") are not
                // forwarded: a remote program must not read the local
                // clipboard.
                if params.len() >= 3 && params[2] != b"?" {
                    let data = String::from_utf8_lossy(params[2]);
                    if data.len() < OSC_MAX - 16 {
                        self.fb.set_clipboard(&data);
                    }
                }
            }
            // Foreground/background/cursor color queries (mosh #1145),
            // answered with the colors the client's terminal reported.
            b"10" | b"11" | b"12" if params.get(1) == Some(&&b"?"[..]) => {
                let idx = usize::from(cmd[1] - b'0');
                if let Some(color) = self.fb.reported_color(idx) {
                    let end = if bell_terminated { "\x07" } else { "\x1b\\" };
                    let cmd = String::from_utf8_lossy(cmd);
                    self.to_host
                        .extend_from_slice(format!("\x1b]{cmd};{color}{end}").as_bytes());
                }
            }
            b"8" if params.len() >= 3 => {
                let url = join_from(2);
                let printable = |s: &str| s.bytes().all(|b| (32..=126).contains(&b));
                let link_params = String::from_utf8_lossy(params[1]).into_owned();
                if url.is_empty() {
                    self.fb.ds.hyperlink = None;
                } else if printable(&url) && printable(&link_params) {
                    self.fb.ds.hyperlink = Some(Arc::new(Hyperlink {
                        params: link_params,
                        url,
                    }));
                }
            }
            _ => {}
        }
    }
}

fn parse_ext_color(v: &[u16], colon: bool) -> Option<Color> {
    match v.first()? {
        5 => v
            .get(1)
            .map(|&n| Color::Indexed(u8::try_from(n).unwrap_or(255))),
        2 => {
            // Colon form may include a color-space id: 38:2:<cs>:r:g:b.
            let rgb = if colon && v.len() >= 5 {
                &v[2..5]
            } else {
                v.get(1..4)?
            };
            let c = |x: u16| u8::try_from(x).unwrap_or(255);
            Some(Color::Rgb(c(rgb[0]), c(rgb[1]), c(rgb[2])))
        }
        _ => None,
    }
}

impl Performer<'_> {
    /// Add `c` to the cluster in the cell just printed. A cluster that
    /// becomes wide (a flag, VS16) takes the next column too and the cursor
    /// steps past it; in the last column it moves to the next line, as a
    /// wide character that does not fit does. False when it cannot be
    /// added: without autowrap there, or after the cursor was moved onto
    /// the cell. (A cell is never left narrow with a wide cluster: drawn
    /// elsewhere later, it would come out wide.)
    fn extend_cluster(&mut self, c: char) -> bool {
        let fb = &mut *self.fb;
        let Some((row, col)) = fb.ds.combining() else {
            return false;
        };
        let w = fb.width();
        if row >= fb.height() || col >= w {
            return false;
        }
        fb.ds.anchor_plain = false;
        if !matches!(c, '\u{1F1E6}'..='\u{1F1FF}' | '\u{FE0F}') {
            // Only a flag letter or VS16 makes a cluster wide: the common
            // case (marks, vowel signs, skin tones, ZWJ sequences) appends
            // in place.
            fb.cell_mut(row, col).append(c);
            return true;
        }
        let mut cell = fb.cell(row, col).clone();
        cell.append(c);
        if cell.wide || cell.cluster_width() < 2 {
            *fb.cell_mut(row, col) = cell;
            return true;
        }
        cell.wide = true;
        let bg = fb.ds.background();
        if (fb.ds.cursor_row(), fb.ds.cursor_col()) == (row, col + 1) && !fb.ds.next_print_will_wrap
        {
            if fb.ds.insert_mode {
                fb.insert_cell(row, col + 1);
            }
            let cells = &mut fb.row_mut(row).cells;
            if cells[col + 1].wide && col + 2 < w {
                // The new right half lands on the left half of a wide
                // character.
                cells[col + 2].reset(bg);
            }
            cells[col] = cell;
            cells[col + 1] = super::cell::Cell::default();
            fb.ds.widen_cluster();
            return true;
        }
        if !(fb.ds.next_print_will_wrap && fb.ds.auto_wrap_mode && col == w - 1 && w >= 2) {
            return false;
        }
        // The last column: the cluster moves to the start of the next line.
        fb.reset_cell(row, col);
        fb.row_mut(row).wrap = false;
        fb.ds.move_col(0, false, false);
        fb.move_rows_autoscroll(1);
        let row = fb.ds.cursor_row();
        if fb.ds.insert_mode {
            fb.insert_cell(row, 0);
            fb.insert_cell(row, 0);
        }
        let cells = &mut fb.row_mut(row).cells;
        if cells[1].wide && w > 2 {
            cells[2].reset(bg);
        }
        cells[0] = cell;
        cells[1] = super::cell::Cell::default();
        fb.ds.move_col(2, true, true);
        true
    }
}

impl vte::Perform for Performer<'_> {
    fn print(&mut self, c: char) {
        let c = if self.fb.ds.active_charset() == Charset::DecSpecialGraphics {
            dec_special_graphics(c)
        } else {
            c
        };
        let Some(width) = char_width(c) else {
            return; // unprintable
        };
        // A character continuing the previous grapheme cluster (a skin
        // tone, a flag's second letter, the emoji after a joiner) joins its
        // cell. ASCII never does, so the common case skips the check.
        if width > 0
            && !c.is_ascii()
            && !(self.fb.ds.anchor_plain && super::cell::plain(c))
            && self.fb.ds.cluster_open()
            && self.fb.ds.combining().is_some_and(|(r, col)| {
                r < self.fb.height()
                    && col < self.fb.width()
                    && self.fb.cell(r, col).continues_cluster(c)
            })
            && self.extend_cluster(c)
        {
            return;
        }
        if width > 0 {
            self.fb.ds.last_graphic = Some(c);
        }
        let fb = &mut *self.fb;
        match width {
            0 => {
                let Some(cell) = fb.combining_cell_mut() else {
                    return;
                };
                if cell.is_empty() {
                    // A combining character with nothing to combine with is
                    // drawn on a no-break space, printed like any other
                    // character so wrapping and wide-char rules apply.
                    vte::Perform::print(self, '\u{a0}');
                    self.fb.ds.anchor_plain = false;
                    if let Some(cell) = self.fb.combining_cell_mut() {
                        cell.append(c);
                    }
                } else {
                    // A mark that cannot join (it would widen a cell with no
                    // room) is dropped.
                    let _ = self.extend_cluster(c);
                }
            }
            1 | 2 => {
                let w = fb.width();
                if fb.ds.auto_wrap_mode && fb.ds.next_print_will_wrap {
                    let r = fb.ds.cursor_row();
                    fb.row_mut(r).wrap = true;
                    fb.ds.move_col(0, false, false);
                    fb.move_rows_autoscroll(1);
                } else if fb.ds.auto_wrap_mode && width == 2 && fb.ds.cursor_col() == w - 1 {
                    // Wrap a wide char if it does not fit, even without the
                    // pending-wrap flag.
                    let r = fb.ds.cursor_row();
                    fb.reset_cell(r, w - 1);
                    fb.row_mut(r).wrap = false;
                    fb.ds.move_col(0, false, false);
                    fb.move_rows_autoscroll(1);
                }
                let (row, col) = (fb.ds.cursor_row(), fb.ds.cursor_col());
                if width == 2 && col == w - 1 {
                    // No room and no autowrap: cannot display.
                    return;
                }
                if fb.ds.insert_mode {
                    for _ in 0..width {
                        fb.insert_cell(row, col);
                    }
                }
                let rend = fb.ds.renditions;
                let link = fb.ds.hyperlink.clone();
                let bg = fb.ds.background();
                // Hot path: one copy-on-write check per character.
                let cells = &mut fb.row_mut(row).cells;
                if col > 0 && cells[col - 1].wide {
                    // Writing over the right half of a wide character.
                    cells[col - 1].reset(bg);
                }
                if width == 1 && cells[col].wide && col + 1 < w {
                    // Overwriting the left half of a wide character erases
                    // its right half.
                    cells[col + 1].reset(bg);
                }
                // A plain space is stored as a blank cell, so runs of them
                // (padding, cleared areas) can be sent as one erase.
                cells[col] = if c == ' ' && link.is_none() && !rend.has(BLANK_VISIBLE) {
                    super::cell::Cell::blank(rend.bg)
                } else {
                    super::cell::Cell::with_char(c, rend, width == 2)
                };
                if link.is_some() {
                    cells[col].set_hyperlink(link);
                }
                if width == 2 && col + 1 < w {
                    // The right half of a wide character is a canonical
                    // blank placeholder; it is never drawn.
                    cells[col + 1] = super::cell::Cell::default();
                }
                fb.ds.move_col(width as i64, true, true);
                fb.ds.anchor_plain = super::cell::plain(c);
            }
            _ => {}
        }
    }

    fn execute(&mut self, byte: u8) {
        if byte != 0x09 {
            self.fb.ds.next_print_will_wrap = false;
        }
        match byte {
            0x07 => self.fb.ring_bell(),
            0x08 => self.ds().move_col(-1, true, false),
            0x09 => self.ht_n(1),
            0x0a..=0x0c => self.linefeed(),
            0x0d => self.ds().move_col(0, false, false),
            0x0e => self.fb.ds.shift_out = true,
            0x0f => self.fb.ds.shift_out = false,
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore {
            return;
        }
        let p = Params {
            v: params.iter().map(<[u16]>::to_vec).collect(),
        };
        let keeps_wrap = matches!(
            (intermediates, action),
            ([], 'I' | 'Z' | 'g' | 'm') | ([b'?'], 'h' | 'l')
        );
        if !keeps_wrap {
            self.fb.ds.next_print_will_wrap = false;
        }
        let fb = &mut *self.fb;
        match (intermediates, action) {
            ([], 'A') => fb.ds.move_row(-p.get(0, 1), true),
            ([], 'B' | 'e') => fb.ds.move_row(p.get(0, 1), true),
            ([], 'C' | 'a') => fb.ds.move_col(p.get(0, 1), true, false),
            ([], 'D') => fb.ds.move_col(-p.get(0, 1), true, false),
            ([], 'E') => {
                fb.ds.move_row(p.get(0, 1), true);
                fb.ds.move_col(0, false, false);
            }
            ([], 'F') => {
                fb.ds.move_row(-p.get(0, 1), true);
                fb.ds.move_col(0, false, false);
            }
            ([], 'H' | 'f') => {
                fb.ds.move_row(p.get(0, 1) - 1, false);
                fb.ds.move_col(p.get(1, 1) - 1, false, false);
            }
            ([], 'G' | '`') => fb.ds.move_col(p.get(0, 1) - 1, false, false),
            ([], 'd') => fb.ds.move_row(p.get(0, 1) - 1, false),
            ([], 'J') => {
                let (row, col, h) = (fb.ds.cursor_row(), fb.ds.cursor_col(), fb.height());
                match p.raw(0) {
                    0 => {
                        self.clear_line(row, col, usize::MAX);
                        for y in row + 1..h {
                            self.fb.reset_row(y);
                        }
                        self.fb.clear_kitty_graphics_rows(row, h.saturating_sub(1));
                    }
                    1 => {
                        for y in 0..row {
                            self.fb.reset_row(y);
                        }
                        self.clear_line(row, 0, col);
                        self.fb.clear_kitty_graphics_rows(0, row);
                    }
                    2 | 3 => {
                        for y in 0..h {
                            self.fb.reset_row(y);
                        }
                        self.fb.clear_kitty_graphics();
                    }
                    _ => {}
                }
            }
            ([], 'K') => {
                let (row, col) = (fb.ds.cursor_row(), fb.ds.cursor_col());
                match p.raw(0) {
                    0 => self.clear_line(row, col, usize::MAX),
                    1 => self.clear_line(row, 0, col),
                    2 => self.fb.reset_row(row),
                    _ => {}
                }
            }
            ([], 'X') => {
                let (row, col) = (fb.ds.cursor_row(), fb.ds.cursor_col());
                let n = p.get(0, 1) as usize;
                self.clear_line(row, col, col.saturating_add(n - 1));
            }
            ([], 'L') => {
                let row = fb.ds.cursor_row();
                fb.insert_line(row, p.get(0, 1) as usize);
                fb.ds.move_col(0, false, false);
            }
            ([], 'M') => {
                let row = fb.ds.cursor_row();
                fb.delete_line(row, p.get(0, 1) as usize);
                fb.ds.move_col(0, false, false);
            }
            ([], '@') => {
                let (row, col) = (fb.ds.cursor_row(), fb.ds.cursor_col());
                let n = (p.get(0, 1) as usize).min(fb.width());
                for _ in 0..n {
                    fb.insert_cell(row, col);
                }
            }
            ([], 'P') => {
                let (row, col) = (fb.ds.cursor_row(), fb.ds.cursor_col());
                let n = (p.get(0, 1) as usize).min(fb.width());
                for _ in 0..n {
                    fb.delete_cell(row, col);
                }
            }
            ([], 'S') => fb.scroll(p.get(0, 1).min(fb.height() as i64)),
            ([], 'T') => fb.scroll(-p.get(0, 1).min(fb.height() as i64)),
            ([], 'b') => {
                // REP: repeat the last graphic character printed.
                if let Some(c) = fb.ds.last_graphic {
                    let n = (p.get(0, 1) as usize).min(fb.width() * fb.height());
                    for _ in 0..n {
                        vte::Perform::print(self, c);
                    }
                }
            }
            ([], 'I') => self.ht_n(p.get(0, 1)),
            ([], 'Z') => self.ht_n(-p.get(0, 1)),
            ([], 'g') => match p.raw(0) {
                0 => {
                    let c = fb.ds.cursor_col();
                    fb.ds.clear_tab(c);
                }
                3 => fb.ds.clear_all_tabs(),
                _ => {}
            },
            ([], 'm') => self.sgr(&p),
            ([], 'h' | 'l') => {
                for i in 0..p.len() {
                    if p.raw(i) == 4 {
                        fb.ds.insert_mode = action == 'h';
                    }
                }
            }
            ([b'?'], 'h' | 'l') => {
                for i in 0..p.len() {
                    self.set_dec_mode(p.raw(i), action == 'h');
                }
            }
            ([], 'r') => {
                let h = fb.height() as i64;
                let top = p.get(0, 1);
                let bottom = p.get(1, h).min(h);
                if bottom <= top || top > h {
                    return; // invalid; xterm ignores
                }
                fb.ds
                    .set_scrolling_region((top - 1) as usize, (bottom - 1) as usize);
                fb.ds.move_row(0, false);
                fb.ds.move_col(0, false, false);
            }
            ([], 's') if p.len() == 0 => fb.ds.save_cursor(),
            ([], 'u') => fb.ds.restore_cursor(),
            ([], 'n') => match p.raw(0) {
                5 => self.to_host.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let row = fb.ds.cursor_row() - fb.ds.limit_top() + 1;
                    let col = fb.ds.cursor_col() + 1;
                    self.to_host
                        .extend_from_slice(format!("\x1b[{row};{col}R").as_bytes());
                }
                _ => {}
            },
            ([], 't') => match p.raw(0) {
                14 => {
                    let (xp, yp) = fb.pixel_size();
                    if xp > 0 && yp > 0 {
                        self.to_host
                            .extend_from_slice(format!("\x1b[4;{yp};{xp}t").as_bytes());
                    }
                }
                16 => {
                    let (xp, yp) = fb.pixel_size();
                    let w = u16::try_from(fb.width()).unwrap_or(0);
                    let h = u16::try_from(fb.height()).unwrap_or(0);
                    if xp > 0 && yp > 0 && w > 0 && h > 0 {
                        let cw = xp / w;
                        let ch = yp / h;
                        if cw > 0 && ch > 0 {
                            self.to_host
                                .extend_from_slice(format!("\x1b[6;{ch};{cw}t").as_bytes());
                        }
                    }
                }
                18 => {
                    let (w, h) = (fb.width(), fb.height());
                    self.to_host
                        .extend_from_slice(format!("\x1b[8;{h};{w}t").as_bytes());
                }
                _ => {}
            },
            ([], 'c') => self.to_host.extend_from_slice(b"\x1b[?62c"),
            ([b'>'], 'c') => self.to_host.extend_from_slice(b"\x1b[>1;10;0c"),
            ([b'!'], 'p') => fb.soft_reset(),
            ([b' '], 'q') => fb.ds.cursor_style = u8::try_from(p.raw(0)).unwrap_or(0).min(6),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if ignore || (intermediates.is_empty() && byte == b'\\') {
            // ST (the terminator of an OSC string) is not an operation and
            // must not disturb the pending-wrap state.
            return;
        }
        self.fb.ds.next_print_will_wrap = false;
        match (intermediates, byte) {
            ([], b'7') => self.fb.ds.save_cursor(),
            ([], b'8') => self.fb.ds.restore_cursor(),
            ([], b'c') => self.fb.reset(),
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.ds().move_col(0, false, false);
                self.linefeed();
            }
            ([], b'H') => self.fb.ds.set_tab(),
            ([], b'M') => self.reverse_index(),
            ([], b'=') => self.fb.ds.application_keypad = true,
            ([], b'>') => self.fb.ds.application_keypad = false,
            ([b'#'], b'8') => {
                for y in 0..self.fb.height() {
                    let row = self.fb.row_mut(y);
                    for c in &mut row.cells {
                        c.reset(Color::Default);
                        c.set_char('E');
                    }
                }
            }
            ([g @ (b'(' | b')')], set) => {
                let idx = usize::from(*g == b')');
                self.fb.ds.charsets[idx] = if set == b'0' {
                    Charset::DecSpecialGraphics
                } else {
                    Charset::Ascii
                };
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        self.osc(params, bell_terminated);
    }
}

/// Translates the user's keystrokes for the application.
///
/// The client always puts the local terminal in application cursor key
/// mode; the server converts `ESC O A`..`ESC O D` back to `ESC [ A`..
/// when the application has not asked for application mode. This is done
/// server-side so that keys are interpreted in the mode in effect when they
/// reach the application, not when they were typed.
#[derive(Debug, Default, Clone)]
pub struct UserInput {
    state: InputState,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum InputState {
    #[default]
    Ground,
    Esc,
    Ss3,
}

impl UserInput {
    pub fn translate(&mut self, bytes: &[u8], application_cursor_keys: bool, out: &mut Vec<u8>) {
        for &b in bytes {
            match self.state {
                InputState::Ground => {
                    if b == 0x1b {
                        self.state = InputState::Esc;
                    }
                    out.push(b);
                }
                InputState::Esc => {
                    if b == b'O' {
                        self.state = InputState::Ss3;
                    } else {
                        self.state = if b == 0x1b {
                            InputState::Esc
                        } else {
                            InputState::Ground
                        };
                        out.push(b);
                    }
                }
                InputState::Ss3 => {
                    self.state = InputState::Ground;
                    if !application_cursor_keys && (b'A'..=b'D').contains(&b) {
                        out.extend_from_slice(&[b'[', b]);
                    } else {
                        out.extend_from_slice(&[b'O', b]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(w: usize, h: usize, s: &str) -> Framebuffer {
        let mut fb = Framebuffer::new(w, h);
        let mut p = Parser::default();
        let mut out = Vec::new();
        p.feed(&mut fb, &mut out, s.as_bytes());
        fb
    }

    #[test]
    fn print_wrap_scroll() {
        let fb = run(5, 3, "abcdefg\r\nxy\r\n1\r\n2");
        assert_eq!(fb.text(), "xy\n1\n2\n");
        let fb = run(5, 3, "abcdefg");
        assert_eq!(fb.row(0).text(), "abcde");
        assert!(fb.row(0).wrap);
        assert_eq!(fb.row(1).text(), "fg");
    }

    #[test]
    fn csi_basics() {
        let fb = run(10, 4, "hello\x1b[2;3HX\x1b[1;1H\x1b[K\x1b[4;1Hlast\x1b[1L");
        assert_eq!(fb.row(0).text(), "");
        assert_eq!(fb.row(1).text(), "  X");
        assert_eq!(fb.row(3).text(), "");
        let fb = run(10, 2, "\x1b[31;1mred\x1b[0m");
        assert_eq!(fb.cell(0, 0).renditions.fg, Color::Indexed(1));
        assert!(fb.cell(0, 0).renditions.has(super::super::cell::attr::BOLD));
        let fb = run(10, 2, "\x1b[38;2;10;20;30mx\x1b[38:5:200my");
        assert_eq!(fb.cell(0, 0).renditions.fg, Color::Rgb(10, 20, 30));
        assert_eq!(fb.cell(0, 1).renditions.fg, Color::Indexed(200));
    }

    #[test]
    fn wide_and_combining() {
        let fb = run(4, 2, "e\u{301}中x");
        assert_eq!(fb.cell(0, 0).text(), "e\u{301}");
        assert!(fb.cell(0, 1).wide);
        assert_eq!(fb.cell(0, 3).text(), "x");
        let fb = run(3, 2, "ab中");
        assert_eq!(fb.row(1).text(), "中");
    }

    /// Cells of row 0 as (text, wide), placeholders skipped, up to the
    /// first empty cell; and the cursor column.
    fn clusters(w: usize, s: &str) -> (Vec<(String, bool)>, usize) {
        let fb = run(w, 2, s);
        let mut out = Vec::new();
        let mut col = 0;
        while col < w && !fb.cell(0, col).is_empty() {
            let cell = fb.cell(0, col);
            out.push((cell.text(), cell.wide));
            col += cell.width();
        }
        (out, fb.ds.cursor_col())
    }

    fn wide(s: &str) -> (String, bool) {
        (s.to_owned(), true)
    }
    fn narrow(s: &str) -> (String, bool) {
        (s.to_owned(), false)
    }

    #[test]
    fn grapheme_clusters_share_a_cell() {
        // A flag: two regional indicators, one wide cell; a third starts the
        // next flag.
        let us = "\u{1F1FA}\u{1F1F8}";
        assert_eq!(
            clusters(10, &format!("{us}|")),
            (vec![wide(us), narrow("|")], 3)
        );
        assert_eq!(
            clusters(10, &format!("{us}\u{1F1E6}|")),
            (vec![wide(us), narrow("\u{1F1E6}"), narrow("|")], 4)
        );
        // A family joined by ZWJs: one wide cell.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert_eq!(
            clusters(10, &format!("{family}|")),
            (vec![wide(family), narrow("|")], 3)
        );
        // Without a joiner, two emoji are two cells.
        assert_eq!(
            clusters(10, "\u{1F468}\u{1F469}"),
            (vec![wide("\u{1F468}"), wide("\u{1F469}")], 4)
        );
        // VS16 makes a text-style character an emoji: wide.
        assert_eq!(
            clusters(10, "\u{2764}\u{FE0F}|"),
            (vec![wide("\u{2764}\u{FE0F}"), narrow("|")], 3)
        );
        assert_eq!(
            clusters(10, "\u{2764}|"),
            (vec![narrow("\u{2764}"), narrow("|")], 2)
        );
        // A keycap and a rainbow flag (VS16 then a ZWJ sequence).
        assert_eq!(
            clusters(10, "1\u{FE0F}\u{20E3}|"),
            (vec![wide("1\u{FE0F}\u{20E3}"), narrow("|")], 3)
        );
        let rainbow = "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}";
        assert_eq!(
            clusters(10, &format!("{rainbow}|")),
            (vec![wide(rainbow), narrow("|")], 3)
        );
        // A skin tone joins its emoji.
        assert_eq!(
            clusters(10, "\u{1F44D}\u{1F3FD}|"),
            (vec![wide("\u{1F44D}\u{1F3FD}"), narrow("|")], 3)
        );
        // A spacing vowel sign joins its consonant, as kitty draws it.
        assert_eq!(
            clusters(10, "\u{915}\u{93E}|"),
            (vec![narrow("\u{915}\u{93E}"), narrow("|")], 2)
        );
        // macOS's wcwidth rejects U+23F5; it prints.
        assert_eq!(
            clusters(10, "\u{23F5}|"),
            (vec![narrow("\u{23F5}"), narrow("|")], 2)
        );
    }

    #[test]
    fn cluster_boundaries_at_cursor_motion_and_edges() {
        // Printing over a cell the cursor was moved to replaces it.
        let fb = run(10, 2, "\u{1F1FA}\x1b[1G\u{1F1F8}");
        assert_eq!(fb.cell(0, 0).text(), "\u{1F1F8}");
        let fb = run(10, 2, "\u{1F44D}\x1b[1G\u{1F3FD}");
        assert_eq!(fb.cell(0, 0).text(), "\u{1F3FD}");
        // Cursor motion ends a cluster: the second letter is a new cell.
        let fb = run(10, 2, "\u{1F1FA}\x1b[C\u{1F1F8}");
        assert_eq!(fb.cell(0, 0).text(), "\u{1F1FA}");
        assert_eq!(fb.cell(0, 2).text(), "\u{1F1F8}");
        // So does a line feed.
        let fb = run(10, 2, "\u{1F44D}\r\n\u{1F3FD}");
        assert_eq!(fb.cell(0, 0).text(), "\u{1F44D}");
        assert_eq!(fb.cell(1, 0).text(), "\u{1F3FD}");
        // An erased cell takes no continuation.
        let fb = run(10, 2, "\u{1F1FA}\x1b[1K\u{1F1F8}");
        assert_eq!(fb.cell(0, 1).text(), "\u{1F1F8}");
        // A flag completed in the last-but-one column wraps the next print.
        let fb = run(4, 2, "ab\u{1F1FA}\u{1F1F8}c");
        assert!(fb.cell(0, 2).wide);
        assert_eq!(fb.row(1).text(), "c");
        // In the last column there is no room to widen: the flag moves to
        // the next line, as a wide character would.
        let fb = run(3, 2, "ab\u{1F1FA}\u{1F1F8}c");
        assert_eq!(fb.row(0).text(), "ab");
        assert!(fb.cell(1, 0).wide);
        assert_eq!(fb.row(1).text(), "\u{1F1FA}\u{1F1F8} c");
        // Without autowrap the second letter does not join; it replaces.
        let fb = run(3, 2, "\x1b[?7lab\u{1F1FA}\u{1F1F8}");
        assert_eq!(fb.row(0).text(), "ab\u{1F1F8}");
        // VS16 on a cell the cursor was moved onto (no room to widen) is
        // dropped; an accent there still joins.
        let fb = run(5, 2, "\u{2764}x\x1b[1G\u{FE0F}");
        assert_eq!(fb.cell(0, 0).text(), "\u{2764}");
        assert!(!fb.cell(0, 0).wide);
        let fb = run(5, 2, "ex\x1b[1G\u{301}");
        assert_eq!(fb.cell(0, 0).text(), "e\u{301}");
        // Widening over the left half of a wide character erases it.
        let fb = run(10, 2, "x中\x1b[1G\u{1F1FA}\u{1F1F8}");
        assert!(fb.cell(0, 0).wide);
        assert!(fb.cell(0, 2).is_blank());
        // In insert mode, widening pushes the rest of the line right.
        let fb = run(10, 2, "xyz\x1b[1G\x1b[4h\u{1F1FA}\u{1F1F8}");
        assert!(fb.cell(0, 0).wide);
        assert_eq!(fb.row(0).text(), "\u{1F1FA}\u{1F1F8} xyz");
    }

    #[test]
    fn alt_screen_restores_primary() {
        let fb = run(10, 3, "shell$ \x1b[?1049h\x1b[2J\x1b[Hvim stuff\x1b[?1049l");
        assert_eq!(fb.row(0).text(), "shell$");
        assert_eq!(fb.ds.cursor_col(), 7);
    }

    #[test]
    fn title_and_clipboard() {
        let fb = run(10, 2, "\x1b]0;my;title\x07\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(fb.window_title(), "my;title");
        assert_eq!(fb.clipboard().map(|s| &**s), Some("aGVsbG8="));
    }

    #[test]
    fn responses() {
        let mut fb = Framebuffer::new(10, 5);
        let mut p = Parser::default();
        let mut out = Vec::new();
        p.feed(&mut fb, &mut out, b"\x1b[3;4H\x1b[6n\x1b[c");
        assert_eq!(out, b"\x1b[3;4R\x1b[?62c");
    }

    #[test]
    fn color_queries() {
        let mut fb = Framebuffer::new(10, 2);
        let mut p = Parser::default();
        let mut out = Vec::new();
        p.feed(&mut fb, &mut out, b"\x1b]11;?\x07");
        assert!(out.is_empty(), "unknown colors are not answered");
        fb.set_reported_color(1, "rgb:1e1e/1e1e/2e2e".into());
        p.feed(&mut fb, &mut out, b"\x1b]11;?\x07\x1b]10;?\x1b\\");
        assert_eq!(out, b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07");
    }

    #[test]
    fn dec_graphics() {
        let fb = run(5, 1, "\x1b(0lqk\x1b(Bq");
        assert_eq!(fb.row(0).text(), "┌─┐q");
    }

    #[test]
    fn user_input_translation() {
        let mut u = UserInput::default();
        let mut out = Vec::new();
        u.translate(b"\x1bOA\x1bOP", false, &mut out);
        assert_eq!(out, b"\x1b[A\x1bOP");
        out.clear();
        u.translate(b"\x1bO", true, &mut out);
        u.translate(b"B", true, &mut out);
        assert_eq!(out, b"\x1bOB");
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let mut fb = Framebuffer::new(3, 2);
        let mut p = Parser::default();
        let mut out = Vec::new();
        let nasty = [
            "\x1b[99999;99999H",
            "\x1b[0;0r",
            "\x1b[5;2r",
            "\x1b[99999@",
            "\x1b[99999P",
            "\x1b[99999L",
            "\x1b[99999M",
            "\x1b[99999S",
            "\x1b[99999T",
            "\x1b[99999X",
            "\x1b[99999b",
            "\x1b[99999Z",
            "\x1b[99999I",
            "\x1b[?6h\x1b[9;9H",
            "中中中中",
            "\x1b[3 q",
            "\u{301}\u{301}",
            "\x1b#8",
        ];
        for s in nasty {
            p.feed(&mut fb, &mut out, s.as_bytes());
        }
        fb.resize(1, 1);
        p.feed(&mut fb, &mut out, "中x\u{301}".as_bytes());
    }

    #[test]
    fn pixel_size_and_kitty_query_replies() {
        let mut fb = Framebuffer::new(80, 24);
        let mut p = Parser::default();
        let mut out = Vec::new();
        // Without pixel dimensions or Kitty capability, 14t/16t and a=q stay silent.
        p.feed(
            &mut fb,
            &mut out,
            b"\x1b[14t\x1b[16t\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
        );
        assert!(out.is_empty());

        fb.set_pixel_size(800, 480);
        fb.set_kitty_graphics_capable(true);
        p.feed(
            &mut fb,
            &mut out,
            b"\x1b[14t\x1b[16t\x1b[18t\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b_Gi=32,a=q,t=t,s=1,v=1;AAAA\x1b\\",
        );
        assert_eq!(
            out,
            b"\x1b[4;480;800t\x1b[6;20;10t\x1b[8;24;80t\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ENOTSUP:direct transmission only\x1b\\"
        );
        assert!(fb.kitty_graphics().is_empty());
    }

    #[test]
    fn kitty_placement_advances_cursor_and_scrolls() {
        let mut fb = Framebuffer::new(80, 24);
        fb.set_pixel_size(800, 480); // 10x20 px cells
        let mut p = Parser::default();
        let mut out = Vec::new();

        // 160x120 px = 16x6 cells placed at row 2, col 32 -> cursor moves to
        // (7, 48), and trailing \r\n lands on row 8 right below the image.
        p.feed(
            &mut fb,
            &mut out,
            b"\x1b[3;33H\x1b_Ga=T,q=2,f=100,s=160,v=120;AAAA\x1b\\\r\n",
        );
        assert_eq!(fb.kitty_graphics().images().len(), 1);
        assert_eq!(fb.kitty_graphics().images()[0].row, 2);
        assert_eq!(fb.kitty_graphics().images()[0].col, 32);
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (8, 0));

        // C=1 suppresses cursor movement.
        p.feed(
            &mut fb,
            &mut out,
            b"\x1b_Ga=T,q=2,C=1,f=100,s=160,v=120;AAAA\x1b\\",
        );
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (8, 0));

        // Multi-chunk placement near bottom (row 20 on 24-row screen) advances
        // only on m=0 and scrolls the image anchor up to fit.
        p.feed(
            &mut fb,
            &mut out,
            b"\x1b[21;1H\x1b_Ga=T,q=2,f=24,m=1,s=160,v=120;AAAA\x1b\\",
        );
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (20, 0));
        p.feed(&mut fb, &mut out, b"\x1b_Gm=0;BBBB\x1b\\\r\n");
        // 6 rows at row 20 -> scrolled 2 lines on placement (row 18) + 1 on \r\n (row 17).
        assert_eq!(fb.kitty_graphics().images().back().map(|i| i.row), Some(17));
        assert_eq!((fb.ds.cursor_row(), fb.ds.cursor_col()), (23, 0));
    }
}
