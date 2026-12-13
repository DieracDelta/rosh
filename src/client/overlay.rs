//! Client-side overlays drawn on top of the server's screen: speculative
//! local echo (prediction), the connection-status bar, and the title.
//!
//! The prediction engine follows mosh's design: predictions are grouped
//! into "epochs"; an epoch is shown only after one of its predictions has
//! been confirmed by the server, and the whole epoch is withdrawn when one
//! of its predictions turns out wrong. Predictions are confirmed against
//! the server's "echo ack" (the newest input the server has processed long
//! enough ago that its echo must be on screen).

use crate::terminal::cell::{Cell, Color, Renditions, attr, char_width};
use crate::terminal::framebuffer::Framebuffer;

const SRTT_TRIGGER_LOW: u64 = 20;
const SRTT_TRIGGER_HIGH: u64 = 30;
const FLAG_TRIGGER_LOW: u64 = 50;
const FLAG_TRIGGER_HIGH: u64 = 80;
const GLITCH_THRESHOLD: u64 = 250;
const GLITCH_REPAIR_COUNT: u32 = 10;
const GLITCH_REPAIR_MININTERVAL: u64 = 150;
const GLITCH_FLAG_THRESHOLD: u64 = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayPreference {
    Always,
    Never,
    #[default]
    Adaptive,
    Experimental,
}

impl std::str::FromStr for DisplayPreference {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            "adaptive" => Ok(Self::Adaptive),
            "experimental" => Ok(Self::Experimental),
            _ => Err("expected always, never, adaptive, or experimental"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Validity {
    Pending,
    Correct,
    CorrectNoCredit,
    IncorrectOrExpired,
    Inactive,
}

#[derive(Debug, Clone)]
struct Conditional {
    expiration_frame: u64,
    col: usize,
    active: bool,
    tentative_until_epoch: u64,
    prediction_time: u64,
}

impl Conditional {
    const fn new(exp: u64, col: usize, tentative: u64) -> Self {
        Self {
            expiration_frame: exp,
            col,
            active: false,
            tentative_until_epoch: tentative,
            prediction_time: u64::MAX,
        }
    }

    const fn tentative(&self, confirmed_epoch: u64) -> bool {
        self.tentative_until_epoch > confirmed_epoch
    }

    const fn reset(&mut self) {
        self.expiration_frame = u64::MAX;
        self.tentative_until_epoch = u64::MAX;
        self.active = false;
    }

    const fn expire(&mut self, exp: u64, now: u64) {
        self.expiration_frame = exp;
        self.prediction_time = now;
    }
}

#[derive(Debug, Clone)]
struct CursorMove {
    c: Conditional,
    row: usize,
}

impl CursorMove {
    fn validity(&self, fb: &Framebuffer, late_ack: u64) -> Validity {
        if !self.c.active {
            return Validity::Inactive;
        }
        if self.row >= fb.height() || self.c.col >= fb.width() {
            return Validity::IncorrectOrExpired;
        }
        if late_ack >= self.c.expiration_frame {
            if fb.ds.cursor_col() == self.c.col && fb.ds.cursor_row() == self.row {
                return Validity::Correct;
            }
            return Validity::IncorrectOrExpired;
        }
        Validity::Pending
    }

    fn apply(&self, fb: &mut Framebuffer, confirmed_epoch: u64) {
        if !self.c.active || self.c.tentative(confirmed_epoch) {
            return;
        }
        if self.row < fb.height() && self.c.col < fb.width() && !fb.ds.origin_mode {
            fb.ds.move_row(self.row as i64, false);
            fb.ds.move_col(self.c.col as i64, false, false);
        }
    }
}

#[derive(Debug, Clone)]
struct OverlayCell {
    c: Conditional,
    replacement: Cell,
    unknown: bool,
    /// Correct predictions that match what was already there earn no credit.
    original_contents: Vec<Cell>,
}

impl OverlayCell {
    fn new(exp: u64, col: usize, tentative: u64) -> Self {
        Self {
            c: Conditional::new(exp, col, tentative),
            replacement: Cell::default(),
            unknown: false,
            original_contents: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.unknown = false;
        self.original_contents.clear();
        self.c.reset();
    }

    fn reset_with_orig(&mut self) {
        if !self.c.active || self.unknown {
            self.reset();
            return;
        }
        self.original_contents.push(self.replacement.clone());
        self.c.reset();
    }

    fn validity(&self, fb: &Framebuffer, row: usize, late_ack: u64) -> Validity {
        if !self.c.active {
            return Validity::Inactive;
        }
        if row >= fb.height() || self.c.col >= fb.width() {
            return Validity::IncorrectOrExpired;
        }
        if late_ack < self.c.expiration_frame {
            return Validity::Pending;
        }
        if self.unknown || self.replacement.is_blank() {
            return Validity::CorrectNoCredit;
        }
        let current = fb.cell(row, self.c.col);
        if current.contents_match(&self.replacement) {
            if self
                .original_contents
                .iter()
                .any(|o| o.contents_match(&self.replacement))
            {
                return Validity::CorrectNoCredit;
            }
            return Validity::Correct;
        }
        Validity::IncorrectOrExpired
    }

    fn apply(&self, fb: &mut Framebuffer, confirmed_epoch: u64, row: usize, flag: bool) {
        if !self.c.active
            || row >= fb.height()
            || self.c.col >= fb.width()
            || self.c.tentative(confirmed_epoch)
        {
            return;
        }
        let col = self.c.col;
        let flag = flag && !(self.replacement.is_blank() && fb.cell(row, col).is_blank());
        if self.unknown {
            if flag && col != fb.width() - 1 {
                fb.cell_mut(row, col).renditions.set(attr::UNDERLINE, true);
            }
            return;
        }
        if *fb.cell(row, col) != self.replacement {
            let cell = fb.cell_mut(row, col);
            *cell = self.replacement.clone();
            if flag {
                cell.renditions.set(attr::UNDERLINE, true);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct OverlayRow {
    row_num: usize,
    cells: Vec<OverlayCell>,
}

/// Minimal parse of user keystrokes into the actions prediction cares
/// about.
#[derive(Debug, PartialEq, Eq)]
enum KeyAction {
    Print(char),
    Execute(u8),
    Csi(char),
    Esc,
}

#[derive(Default)]
struct KeyParser {
    actions: Vec<KeyAction>,
}

impl vte::Perform for KeyParser {
    fn print(&mut self, c: char) {
        self.actions.push(KeyAction::Print(c));
    }
    fn execute(&mut self, byte: u8) {
        self.actions.push(KeyAction::Execute(byte));
    }
    fn csi_dispatch(&mut self, _p: &vte::Params, _i: &[u8], _ignore: bool, action: char) {
        self.actions.push(KeyAction::Csi(action));
    }
    fn esc_dispatch(&mut self, _i: &[u8], _ignore: bool, _byte: u8) {
        self.actions.push(KeyAction::Esc);
    }
}

pub struct PredictionEngine {
    last_byte: u8,
    parser: vte::Parser<64>,
    overlays: Vec<OverlayRow>,
    cursors: Vec<CursorMove>,
    local_frame_sent: u64,
    local_frame_acked: u64,
    local_frame_late_acked: u64,
    prediction_epoch: u64,
    confirmed_epoch: u64,
    flagging: bool,
    srtt_trigger: bool,
    glitch_trigger: u32,
    last_quick_confirmation: u64,
    send_interval: u64,
    last_size: (usize, usize),
    pub display_preference: DisplayPreference,
    pub predict_overwrite: bool,
}

impl Default for PredictionEngine {
    fn default() -> Self {
        Self {
            last_byte: 0,
            parser: vte::Parser::new_with_size(),
            overlays: Vec::new(),
            cursors: Vec::new(),
            local_frame_sent: 0,
            local_frame_acked: 0,
            local_frame_late_acked: 0,
            prediction_epoch: 1,
            confirmed_epoch: 0,
            flagging: false,
            srtt_trigger: false,
            glitch_trigger: 0,
            last_quick_confirmation: 0,
            send_interval: 250,
            last_size: (0, 0),
            display_preference: DisplayPreference::Adaptive,
            predict_overwrite: false,
        }
    }
}

impl PredictionEngine {
    pub const fn set_local_frame_sent(&mut self, x: u64) {
        self.local_frame_sent = x;
    }
    pub const fn set_local_frame_acked(&mut self, x: u64) {
        self.local_frame_acked = x;
    }
    pub const fn set_local_frame_late_acked(&mut self, x: u64) {
        self.local_frame_late_acked = x;
    }
    pub const fn set_send_interval(&mut self, x: u64) {
        self.send_interval = x;
    }

    const fn timing_tests_necessary(&self) -> bool {
        !(self.glitch_trigger > 0 && self.flagging)
    }

    /// Milliseconds until predictions need re-evaluation.
    #[must_use]
    pub fn wait_time(&self) -> Option<u64> {
        (self.timing_tests_necessary() && self.active()).then_some(50)
    }

    fn active(&self) -> bool {
        !self.cursors.is_empty()
            || self
                .overlays
                .iter()
                .any(|r| r.cells.iter().any(|c| c.c.active))
    }

    pub fn reset(&mut self) {
        self.cursors.clear();
        self.overlays.clear();
        self.become_tentative();
    }

    const fn become_tentative(&mut self) {
        if !matches!(self.display_preference, DisplayPreference::Experimental) {
            self.prediction_epoch += 1;
        }
    }

    fn cursor(&mut self) -> &mut CursorMove {
        // Callers ensure a cursor exists via init_cursor.
        let n = self.cursors.len();
        &mut self.cursors[n - 1]
    }

    fn init_cursor(&mut self, fb: &Framebuffer) {
        let exp = self.local_frame_sent + 1;
        let epoch = self.prediction_epoch;
        if let Some(last) = self.cursors.last() {
            if last.c.tentative_until_epoch != epoch {
                let (row, col) = (last.row, last.c.col);
                let mut c = CursorMove {
                    c: Conditional::new(exp, col, epoch),
                    row,
                };
                c.c.active = true;
                self.cursors.push(c);
            }
        } else {
            let mut c = CursorMove {
                c: Conditional::new(exp, fb.ds.cursor_col(), epoch),
                row: fb.ds.cursor_row(),
            };
            c.c.active = true;
            self.cursors.push(c);
        }
    }

    fn kill_epoch(&mut self, epoch: u64, fb: &Framebuffer) {
        self.cursors.retain(|c| !c.c.tentative(epoch - 1));
        let mut c = CursorMove {
            c: Conditional::new(
                self.local_frame_sent + 1,
                fb.ds.cursor_col(),
                self.prediction_epoch,
            ),
            row: fb.ds.cursor_row(),
        };
        c.c.active = true;
        self.cursors.push(c);
        for row in &mut self.overlays {
            for cell in &mut row.cells {
                if cell.c.tentative(epoch - 1) {
                    cell.reset();
                }
            }
        }
        self.become_tentative();
    }

    fn get_or_make_row(&mut self, row_num: usize, num_cols: usize) -> usize {
        if let Some(i) = self.overlays.iter().position(|r| r.row_num == row_num) {
            return i;
        }
        let epoch = self.prediction_epoch;
        self.overlays.push(OverlayRow {
            row_num,
            cells: (0..num_cols)
                .map(|i| OverlayCell::new(0, i, epoch))
                .collect(),
        });
        self.overlays.len() - 1
    }

    /// Drop predictions that were confirmed or proved wrong by `fb` (the
    /// newest server state).
    pub fn cull(&mut self, fb: &Framebuffer, now: u64) {
        if self.display_preference == DisplayPreference::Never {
            return;
        }
        if self.last_size != (fb.width(), fb.height()) {
            self.last_size = (fb.width(), fb.height());
            self.reset();
        }

        if self.send_interval > SRTT_TRIGGER_HIGH {
            self.srtt_trigger = true;
        } else if self.srtt_trigger && self.send_interval <= SRTT_TRIGGER_LOW && !self.active() {
            self.srtt_trigger = false;
        }
        if self.send_interval > FLAG_TRIGGER_HIGH {
            self.flagging = true;
        } else if self.send_interval <= FLAG_TRIGGER_LOW {
            self.flagging = false;
        }
        if self.glitch_trigger > GLITCH_REPAIR_COUNT {
            self.flagging = true;
        }

        let experimental = self.display_preference == DisplayPreference::Experimental;
        let late = self.local_frame_late_acked;
        let mut i = 0;
        while i < self.overlays.len() {
            let row_num = self.overlays[i].row_num;
            if row_num >= fb.height() {
                self.overlays.remove(i);
                continue;
            }
            let mut j = 0;
            while j < self.overlays[i].cells.len() {
                let cell = &self.overlays[i].cells[j];
                match cell.validity(fb, row_num, late) {
                    Validity::IncorrectOrExpired => {
                        if cell.c.tentative(self.confirmed_epoch) {
                            if experimental {
                                self.overlays[i].cells[j].reset();
                            } else {
                                let epoch = cell.c.tentative_until_epoch;
                                self.kill_epoch(epoch, fb);
                            }
                        } else if experimental {
                            self.overlays[i].cells[j].reset();
                        } else {
                            self.reset();
                            return;
                        }
                    }
                    Validity::Correct => {
                        if cell.c.tentative_until_epoch > self.confirmed_epoch {
                            self.confirmed_epoch = cell.c.tentative_until_epoch;
                        }
                        if now.saturating_sub(cell.c.prediction_time) < GLITCH_THRESHOLD
                            && self.glitch_trigger > 0
                            && now.saturating_sub(GLITCH_REPAIR_MININTERVAL)
                                >= self.last_quick_confirmation
                        {
                            self.glitch_trigger -= 1;
                            self.last_quick_confirmation = now;
                        }
                        // Match the rest of the row to the actual renditions.
                        let actual = fb.cell(row_num, cell.c.col).renditions;
                        for k in &mut self.overlays[i].cells[j..] {
                            k.replacement.renditions = actual;
                        }
                        self.overlays[i].cells[j].reset();
                    }
                    Validity::CorrectNoCredit => self.overlays[i].cells[j].reset(),
                    Validity::Pending => {
                        let age = now.saturating_sub(cell.c.prediction_time);
                        if age >= GLITCH_FLAG_THRESHOLD {
                            self.glitch_trigger = GLITCH_REPAIR_COUNT * 2;
                        } else if age >= GLITCH_THRESHOLD
                            && self.glitch_trigger < GLITCH_REPAIR_COUNT
                        {
                            self.glitch_trigger = GLITCH_REPAIR_COUNT;
                        }
                    }
                    Validity::Inactive => {}
                }
                j += 1;
            }
            i += 1;
        }

        if let Some(c) = self.cursors.last()
            && c.validity(fb, late) == Validity::IncorrectOrExpired
        {
            if experimental {
                self.cursors.clear();
            } else {
                self.reset();
                return;
            }
        }
        self.cursors
            .retain(|c| c.validity(fb, late) == Validity::Pending);
    }

    /// Draw predictions onto `fb`.
    pub fn apply(&self, fb: &mut Framebuffer) {
        let show = match self.display_preference {
            DisplayPreference::Never => false,
            DisplayPreference::Always | DisplayPreference::Experimental => true,
            DisplayPreference::Adaptive => self.srtt_trigger || self.glitch_trigger > 0,
        };
        if !show {
            return;
        }
        for c in &self.cursors {
            c.apply(fb, self.confirmed_epoch);
        }
        for row in &self.overlays {
            for cell in &row.cells {
                cell.apply(fb, self.confirmed_epoch, row.row_num, self.flagging);
            }
        }
    }

    /// Predict the effect of one keystroke byte. `fb` is what is currently
    /// displayed.
    pub fn new_user_byte(&mut self, byte: u8, fb: &Framebuffer, now: u64) {
        if self.display_preference == DisplayPreference::Never {
            return;
        }
        if self.display_preference == DisplayPreference::Experimental {
            self.prediction_epoch = self.confirmed_epoch;
        }
        self.cull(fb, now);

        // The local terminal is in application cursor mode; treat
        // `ESC O x` like `ESC [ x`.
        let byte = if self.last_byte == 0x1b && byte == b'O' {
            b'['
        } else {
            byte
        };
        let after_escape = self.last_byte == 0x1b;
        self.last_byte = byte;
        if (byte == 0x7f || byte == 0x08) && !after_escape {
            // DEL or BS (mosh #655: some terminals send BS for backspace).
            // A wrong guess is withdrawn when the server disagrees.
            self.predict_print('\x7f', fb, now);
            return;
        }
        let mut kp = KeyParser::default();
        self.parser.advance(&mut kp, &[byte]);

        for action in kp.actions {
            match action {
                KeyAction::Print(c) => self.predict_print(c, fb, now),
                KeyAction::Execute(0x0d) => {
                    self.become_tentative();
                    self.newline_carriage_return(fb, now);
                }
                KeyAction::Execute(_) | KeyAction::Esc => self.become_tentative(),
                KeyAction::Csi('C') => {
                    self.init_cursor(fb);
                    let w = fb.width();
                    let exp = self.local_frame_sent + 1;
                    let cur = self.cursor();
                    if cur.c.col + 1 < w {
                        cur.c.col += 1;
                        cur.c.expire(exp, now);
                    }
                }
                KeyAction::Csi('D') => {
                    self.init_cursor(fb);
                    let exp = self.local_frame_sent + 1;
                    let cur = self.cursor();
                    if cur.c.col > 0 {
                        cur.c.col -= 1;
                        cur.c.expire(exp, now);
                    }
                }
                KeyAction::Csi(_) => self.become_tentative(),
            }
        }
    }

    fn predict_print(&mut self, ch: char, fb: &Framebuffer, now: u64) {
        self.init_cursor(fb);
        let w = fb.width();
        let exp = self.local_frame_sent + 1;
        let epoch = self.prediction_epoch;

        if ch == '\x7f' {
            // Backspace.
            let row = self.cursor().row;
            let ri = self.get_or_make_row(row, w);
            if self.cursor().c.col == 0 {
                return;
            }
            self.cursor().c.col -= 1;
            self.cursor().c.expire(exp, now);
            let col = self.cursor().c.col;
            if self.predict_overwrite {
                let orig = fb.cell(row, col).clone();
                let cell = &mut self.overlays[ri].cells[col];
                cell.reset_with_orig();
                cell.c.active = true;
                cell.c.tentative_until_epoch = epoch;
                cell.c.expire(exp, now);
                cell.original_contents.push(orig.clone());
                cell.replacement = orig;
                cell.replacement.set_char(' ');
            } else {
                for i in col..w {
                    let orig = fb.cell(row, i).clone();
                    let next = if i + 2 < w {
                        let next_overlay = &self.overlays[ri].cells[i + 1];
                        Some(if next_overlay.c.active {
                            if next_overlay.unknown {
                                None
                            } else {
                                Some(next_overlay.replacement.clone())
                            }
                        } else {
                            Some(fb.cell(row, i + 1).clone())
                        })
                    } else {
                        None
                    };
                    let cell = &mut self.overlays[ri].cells[i];
                    cell.reset_with_orig();
                    cell.c.active = true;
                    cell.c.tentative_until_epoch = epoch;
                    cell.c.expire(exp, now);
                    cell.original_contents.push(orig);
                    match next.flatten() {
                        Some(r) => {
                            cell.unknown = false;
                            cell.replacement = r;
                        }
                        None => cell.unknown = true,
                    }
                }
            }
            return;
        }

        if (ch as u32) < 0x20 || char_width(ch) != Some(1) {
            // Not something we can predict.
            self.become_tentative();
            return;
        }

        let row = self.cursor().row;
        let col = self.cursor().c.col;
        if row >= fb.height() || col >= w {
            self.become_tentative();
            return;
        }
        if !ch.is_ascii() && joins_cluster_before(fb, row, col, ch) {
            // It joins the character before it (a flag's second letter, a
            // vowel sign): the server's screen will show that, not a new
            // cell.
            self.become_tentative();
            return;
        }
        let ri = self.get_or_make_row(row, w);
        if col + 1 >= w {
            // Prediction in the last column is tricky (emacs shows a wrap
            // glyph, shells just print).
            self.become_tentative();
        }

        // Insert: shift the rest of the row right.
        let rightmost = if self.predict_overwrite { col } else { w - 1 };
        for i in (col + 1..=rightmost).rev() {
            let orig = fb.cell(row, i).clone();
            let prev = if i == w - 1 {
                None
            } else {
                let p = &self.overlays[ri].cells[i - 1];
                if p.c.active {
                    if p.unknown {
                        None
                    } else {
                        Some(p.replacement.clone())
                    }
                } else {
                    Some(fb.cell(row, i - 1).clone())
                }
            };
            let cell = &mut self.overlays[ri].cells[i];
            cell.reset_with_orig();
            cell.c.active = true;
            cell.c.tentative_until_epoch = epoch;
            cell.c.expire(exp, now);
            cell.original_contents.push(orig);
            match prev {
                Some(r) => {
                    cell.unknown = false;
                    cell.replacement = r;
                }
                None => cell.unknown = true,
            }
        }

        // Renditions: match the character to the left.
        let mut rend = fb.ds.renditions;
        if col > 0 {
            let p = &self.overlays[ri].cells[col - 1];
            rend = if p.c.active && !p.unknown {
                p.replacement.renditions
            } else {
                fb.cell(row, col - 1).renditions
            };
        }
        let orig = fb.cell(row, col).clone();
        let cell = &mut self.overlays[ri].cells[col];
        cell.reset_with_orig();
        cell.c.active = true;
        cell.c.tentative_until_epoch = epoch;
        cell.c.expire(exp, now);
        cell.replacement = Cell::blank(Color::Default);
        cell.replacement.renditions = rend;
        cell.replacement.set_char(ch);
        cell.original_contents.push(orig);

        self.cursor().c.expire(exp, now);
        if col + 1 < w {
            self.cursor().c.col += 1;
        } else {
            self.become_tentative();
            self.newline_carriage_return(fb, now);
        }
    }

    fn newline_carriage_return(&mut self, fb: &Framebuffer, now: u64) {
        self.init_cursor(fb);
        self.cursor().c.col = 0;
        if self.cursor().row + 1 >= fb.height() {
            // Do not predict scrolling; predict a blank last row instead.
            let row = self.cursor().row;
            let ri = self.get_or_make_row(row, fb.width());
            let exp = self.local_frame_sent + 1;
            let epoch = self.prediction_epoch;
            for cell in &mut self.overlays[ri].cells {
                cell.c.active = true;
                cell.c.tentative_until_epoch = epoch;
                cell.c.expire(exp, now);
                cell.replacement = Cell::default();
            }
        } else {
            self.cursor().row += 1;
        }
    }
}

/// The blue status bar shown when the connection is in trouble.
pub struct NotificationEngine {
    last_word_from_server: u64,
    last_acked_state: u64,
    escape_key_string: String,
    message: String,
    message_is_network_error: bool,
    message_expiration: u64,
    show_quit_keystroke: bool,
    /// Current heartbeat interval; "late" thresholds scale with it.
    keepalive: u64,
}

impl NotificationEngine {
    #[must_use]
    pub fn new(now: u64) -> Self {
        Self {
            last_word_from_server: now,
            last_acked_state: now,
            escape_key_string: String::new(),
            message: String::new(),
            message_is_network_error: false,
            message_expiration: u64::MAX,
            show_quit_keystroke: true,
            keepalive: crate::network::transport::ACK_INTERVAL,
        }
    }

    fn server_late(&self, now: u64) -> bool {
        now.saturating_sub(self.last_word_from_server) > 6500.max(2 * self.keepalive + 500)
    }
    fn reply_late(&self, now: u64) -> bool {
        now.saturating_sub(self.last_acked_state) > 10_000.max(3 * self.keepalive + 1000)
    }
    fn need_countup(&self, now: u64) -> bool {
        self.server_late(now) || self.reply_late(now)
    }

    pub const fn set_keepalive(&mut self, ms: u64) {
        self.keepalive = ms;
    }

    pub const fn server_heard(&mut self, t: u64) {
        self.last_word_from_server = t;
    }
    pub const fn server_acked(&mut self, t: u64) {
        self.last_acked_state = t;
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn set_escape_key_string(&mut self, name: &str) {
        self.escape_key_string = format!(" [To quit: {name} .]");
    }

    /// Show `msg` for `ms` milliseconds.
    pub fn show_for(&mut self, msg: &str, ms: u64, now: u64) {
        self.set_notification(msg, false, false, now);
        self.message_expiration = now + ms;
    }

    pub fn set_notification(
        &mut self,
        msg: &str,
        permanent: bool,
        show_quit_keystroke: bool,
        now: u64,
    ) {
        msg.clone_into(&mut self.message);
        self.message_expiration = if permanent { u64::MAX } else { now + 1000 };
        self.message_is_network_error = false;
        self.show_quit_keystroke = show_quit_keystroke;
    }

    pub fn set_network_error(&mut self, msg: &str, now: u64) {
        msg.clone_into(&mut self.message);
        self.message_is_network_error = true;
        self.message_expiration = now + crate::network::transport::ACK_INTERVAL + 100;
    }

    pub fn clear_network_error(&mut self, now: u64) {
        if self.message_is_network_error {
            self.message_expiration = self.message_expiration.min(now + 1000);
        }
    }

    pub fn adjust_message(&mut self, now: u64) {
        if now >= self.message_expiration {
            self.message.clear();
        }
    }

    #[must_use]
    pub fn wait_time(&self, now: u64) -> Option<u64> {
        // Only a pending expiry is a reason to wake up (an expired one
        // would otherwise make the loop spin).
        let mut next = (!self.message.is_empty() && self.message_expiration != u64::MAX)
            .then(|| self.message_expiration.saturating_sub(now).max(1));
        if self.need_countup(now) {
            // After a minute disconnected, update less often to save power.
            let interval = if now.saturating_sub(self.last_word_from_server) > 60_000 {
                crate::network::transport::ACK_INTERVAL
            } else {
                1000
            };
            next = Some(next.map_or(interval, |n| n.min(interval)));
        }
        next
    }

    /// Is the bar currently visible?
    #[must_use]
    pub fn visible(&self, now: u64) -> bool {
        !self.message.is_empty() || self.need_countup(now)
    }

    pub fn apply(&self, fb: &mut Framebuffer, now: u64) {
        let expired = self.need_countup(now);
        if self.message.is_empty() && !expired {
            return;
        }
        if fb.ds.cursor_row() == 0 {
            fb.ds.cursor_visible = false;
        }
        let since_heard = now.saturating_sub(self.last_word_from_server) / 1000;
        let since_ack = now.saturating_sub(self.last_acked_state) / 1000;
        let (elapsed, explanation) = if self.reply_late(now) && !self.server_late(now) {
            (since_ack, "reply")
        } else {
            (since_heard, "contact")
        };
        let keys = if self.show_quit_keystroke {
            self.escape_key_string.as_str()
        } else {
            ""
        };
        let text = if self.message.is_empty() {
            format!(
                "rosh: Last {explanation} {} ago.{keys}",
                human_duration(elapsed, "seconds")
            )
        } else if !expired {
            format!("rosh: {}{keys}", self.message)
        } else {
            format!(
                "rosh: {} ({} without {explanation}.){keys}",
                self.message,
                human_duration(elapsed, "s")
            )
        };
        draw_bar(fb, &text);
    }
}

fn human_duration(secs: u64, unit: &str) -> String {
    if secs < 60 {
        format!("{secs} {unit}")
    } else if secs < 3600 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    }
}

fn draw_bar(fb: &mut Framebuffer, text: &str) {
    let w = fb.width();
    let rend = Renditions {
        fg: Color::Indexed(7),
        bg: Color::Indexed(4),
        attrs: 0,
    };
    let mut bar = Cell::blank(Color::Indexed(4));
    bar.renditions = rend;
    bar.set_char(' ');
    let row = fb.row_mut(0);
    for c in &mut row.cells {
        *c = bar.clone();
    }
    row.wrap = false;
    let mut col = 0;
    let mut text_rend = rend;
    text_rend.attrs = attr::BOLD;
    for ch in text.chars() {
        let Some(cw) = char_width(ch) else { continue };
        if cw == 0 {
            if col > 0 {
                row.cells[col - 1].append(ch);
            }
            continue;
        }
        if col + cw > w {
            break;
        }
        let cell = &mut row.cells[col];
        *cell = Cell::blank(Color::Indexed(4));
        cell.renditions = text_rend;
        cell.set_char(ch);
        cell.wide = cw == 2;
        if cw == 2 {
            row.cells[col + 1] = Cell::default();
        }
        col += cw;
    }
}

/// Whether `ch`, typed at (`row`, `col`), would join the grapheme cluster
/// of the character before it. Flag letters always might (the one before
/// may be a prediction not on the server's screen yet).
fn joins_cluster_before(fb: &Framebuffer, row: usize, col: usize, ch: char) -> bool {
    if ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch) {
        return true;
    }
    if col == 0 {
        return false;
    }
    let before = if col >= 2 && fb.cell(row, col - 2).wide {
        fb.cell(row, col - 2)
    } else {
        fb.cell(row, col - 1)
    };
    before.continues_cluster(ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::emulator::Parser;

    fn fb_with(s: &str) -> Framebuffer {
        let mut fb = Framebuffer::new(20, 5);
        let mut sink = Vec::new();
        Parser::default().feed(&mut fb, &mut sink, s.as_bytes());
        fb
    }

    #[test]
    fn predicts_and_confirms_typing() {
        let mut p = PredictionEngine {
            display_preference: DisplayPreference::Always,
            ..PredictionEngine::default()
        };
        let shown = fb_with("$ ");
        p.set_local_frame_sent(0);
        p.new_user_byte(b'l', &shown, 0);
        p.new_user_byte(b's', &shown, 1);
        // Epoch 1 is tentative until something is confirmed: nothing shown.
        let mut out = shown.clone();
        p.apply(&mut out);
        assert_eq!(out.row(0).text(), "$");

        // Server echoes "ls" and acks frame 1: predictions confirmed.
        let server = fb_with("$ ls");
        p.set_local_frame_late_acked(1);
        p.cull(&server, 100);
        p.set_local_frame_sent(1);
        p.new_user_byte(b'x', &server, 101);
        let mut out = server.clone();
        p.apply(&mut out);
        assert_eq!(out.row(0).text(), "$ lsx");
        assert_eq!(out.ds.cursor_col(), 5);

        // Server shows something else: prediction withdrawn.
        let server = fb_with("$ lsQ");
        p.set_local_frame_late_acked(5);
        p.cull(&server, 200);
        let mut out = server.clone();
        p.apply(&mut out);
        assert_eq!(out.row(0).text(), "$ lsQ");
    }

    #[test]
    fn characters_joining_a_cluster_are_not_predicted() {
        let confirmed = || {
            let mut p = PredictionEngine {
                display_preference: DisplayPreference::Always,
                ..PredictionEngine::default()
            };
            let server = fb_with("$ l");
            p.set_local_frame_sent(0);
            p.new_user_byte(b'l', &fb_with("$ "), 0);
            p.set_local_frame_late_acked(1);
            p.cull(&server, 100);
            p.set_local_frame_sent(1);
            p
        };
        let typed = |p: &mut PredictionEngine, server: &Framebuffer, s: &str| {
            for (i, b) in s.bytes().enumerate() {
                p.new_user_byte(b, server, 101 + i as u64);
            }
            let mut out = server.clone();
            p.apply(&mut out);
            out.row(0).text()
        };
        // A flag letter and a vowel sign after its consonant wait for the
        // server; an accented letter is predicted.
        let mut p = confirmed();
        assert_eq!(typed(&mut p, &fb_with("$ l"), "\u{1F1FA}"), "$ l");
        let mut p = confirmed();
        assert_eq!(typed(&mut p, &fb_with("$ \u{915}"), "\u{93E}"), "$ \u{915}");
        let mut p = confirmed();
        assert_eq!(typed(&mut p, &fb_with("$ l"), "\u{e9}"), "$ l\u{e9}");
    }

    #[test]
    fn expired_message_does_not_spin() {
        let mut n = NotificationEngine::new(0);
        n.set_notification("hi", false, true, 0);
        assert_eq!(n.wait_time(10), Some(990));
        n.adjust_message(2000);
        assert_eq!(n.wait_time(2000), None);
    }

    #[test]
    fn notification_bar() {
        let mut n = NotificationEngine::new(0);
        n.set_escape_key_string("Ctrl-^");
        let mut fb = Framebuffer::new(60, 3);
        n.apply(&mut fb, 7000);
        assert!(
            fb.row(0)
                .text()
                .starts_with("rosh: Last contact 7 seconds ago."),
            "{}",
            fb.row(0).text()
        );
    }
}
