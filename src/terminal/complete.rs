//! The server-to-client synchronized object: the complete terminal state
//! (framebuffer plus "echo ack", the newest user input the server has
//! processed long enough ago that its echo should be on screen).

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use super::display::{Display, render_line};
use super::emulator::{Parser, UserInput};
use super::framebuffer::Framebuffer;
use crate::channel::ChanEvent;
use crate::network::transport::SyncState;
use crate::wire::{Reader, WireError, Writer};

/// How long after input arrives before we vouch that its echo is visible.
pub const ECHO_TIMEOUT: u64 = 50;

/// A scrollback line: kept as the row itself on the server (rendered only
/// if it is actually sent) and as text on the client.
#[derive(Debug, Clone)]
enum HistoryLine {
    Row(Rc<super::cell::Row>),
    Text(Arc<str>),
}

impl HistoryLine {
    fn text(&self) -> Arc<str> {
        match self {
            Self::Row(r) => render_line(r).into(),
            Self::Text(t) => t.clone(),
        }
    }
}

const TAG_BYTES: u8 = 0;
const TAG_RESIZE: u8 = 1;
const TAG_ECHO_ACK: u8 = 2;
const TAG_HISTORY: u8 = 3;
const TAG_CHANNEL: u8 = 4;

/// Scrollback bytes sent per update at most, so that `cat hugefile` cannot
/// flood a slow link; older lines are reported to the user as skipped. The
/// line count is bounded by the server's retention (`--scrollback`).
const HISTORY_BYTES_PER_DIFF: usize = 64 * 1024;

#[derive(Debug)]
pub struct Complete {
    fb: Framebuffer,
    echo_ack: u64,
    /// Bumped on every mutation; equal generations imply equal contents.
    generation: u64,
    /// Live-terminal state (not part of the synchronized value).
    parser: Option<Parser>,
    user_input: UserInput,
    input_history: VecDeque<(u64, u64)>,
    /// Lines that scrolled off the top of the primary screen, with
    /// `history_end` the absolute index one past the newest.
    /// Snapshots of the same scrollback share the deque as well as its rows.
    history: Rc<VecDeque<HistoryLine>>,
    history_end: u64,
    history_cap: usize,
    /// Server-to-client channel events (forwarding): a reliable log; the
    /// absolute index of `channel[0]` is `channel_base`.
    channel: VecDeque<ChanEvent>,
    channel_base: u64,
}

impl Clone for Complete {
    fn clone(&self) -> Self {
        Self {
            fb: self.fb.clone(),
            echo_ack: self.echo_ack,
            generation: self.generation,
            parser: None,
            user_input: self.user_input.clone(),
            input_history: self.input_history.clone(),
            history: self.history.clone(),
            history_end: self.history_end,
            history_cap: self.history_cap,
            channel: self.channel.clone(),
            channel_base: self.channel_base,
        }
    }
}

impl Complete {
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            fb: Framebuffer::new(width, height),
            echo_ack: 0,
            generation: 0,
            parser: None,
            user_input: UserInput::default(),
            input_history: VecDeque::new(),
            history: Rc::default(),
            history_end: 0,
            history_cap: 0,
            channel: VecDeque::new(),
            channel_base: 0,
        }
    }

    /// Forget per-client protocol state when a new client takes over the
    /// session (state numbers and channels start over; the screen and
    /// scrollback stay).
    pub fn reset_for_new_client(&mut self) {
        self.generation += 1;
        self.echo_ack = 0;
        self.input_history.clear();
        self.channel.clear();
        self.channel_base = 0;
        self.fb.set_kitty_graphics_capable(false);
    }

    /// Append a channel event for the client.
    pub fn push_channel(&mut self, ev: ChanEvent) {
        self.generation += 1;
        self.channel.push_back(ev);
    }

    /// Absolute index one past the newest channel event.
    #[must_use]
    pub fn channel_end(&self) -> u64 {
        self.channel_base + self.channel.len() as u64
    }

    /// Channel events with index `>= from` that are still held.
    #[must_use]
    pub fn channel_since(&self, from: u64) -> (u64, Vec<ChanEvent>) {
        let first = from.max(self.channel_base);
        let skip = usize::try_from(first - self.channel_base).unwrap_or(usize::MAX);
        (first, self.channel.iter().skip(skip).cloned().collect())
    }

    /// Payload bytes of channel data events at index `>= from`.
    #[must_use]
    pub fn channel_bytes_since(&self, from: u64) -> usize {
        let first = from.max(self.channel_base);
        let skip = usize::try_from(first - self.channel_base).unwrap_or(usize::MAX);
        self.channel
            .iter()
            .skip(skip)
            .map(ChanEvent::data_len)
            .sum()
    }

    /// Forget channel events before `end` (acknowledged / consumed).
    pub fn trim_channel(&mut self, end: u64) {
        while self.channel_base < end && self.channel.pop_front().is_some() {
            self.channel_base += 1;
        }
    }

    /// Keep up to `lines` of scrollback (server side; 0 disables).
    pub fn set_scrollback(&mut self, lines: usize) {
        self.history_cap = lines;
        self.fb.set_record_scrollback(lines > 0);
    }

    /// Absolute index one past the newest scrollback line.
    #[must_use]
    pub const fn history_end(&self) -> u64 {
        self.history_end
    }

    /// Scrollback lines with absolute index `>= from` that are still held,
    /// and the index of the first one returned.
    #[must_use]
    pub fn history_since(&self, from: u64) -> (u64, Vec<Arc<str>>) {
        let start = self.history_end - self.history.len() as u64;
        let first = from.max(start);
        let skip = usize::try_from(first - start).unwrap_or(usize::MAX);
        (
            first,
            self.history
                .iter()
                .skip(skip)
                .map(HistoryLine::text)
                .collect(),
        )
    }

    fn collect_scrollback(&mut self) {
        let rows = self.fb.take_scrolled_off();
        if self.history_cap == 0 || rows.is_empty() {
            return;
        }
        self.history_end += rows.len() as u64;
        self.append_history(rows.into_iter().map(HistoryLine::Row));
    }

    fn push_history(&mut self, start: u64, lines: Vec<Arc<str>>) {
        let held_start = self.history_end - self.history.len() as u64;
        if start > self.history_end {
            // Lines were skipped: start over from here.
            self.history = Rc::default();
            self.history_end = start;
        } else if start < held_start {
            return;
        }
        let new_end = start + lines.len() as u64;
        if new_end <= self.history_end {
            return;
        }
        let skip = usize::try_from(self.history_end - start).unwrap_or(usize::MAX);
        self.append_history(lines.into_iter().skip(skip).map(HistoryLine::Text));
        self.history_end = new_end;
    }

    fn append_history(&mut self, lines: impl ExactSizeIterator<Item = HistoryLine>) {
        let cap = self.history_cap.max(1);
        let n = lines.len();
        // Trim before growing. A burst replacing the entire history need
        // not copy the old deque or allocate space for the discarded lines.
        if n >= cap {
            self.history = Rc::new(lines.skip(n - cap).collect());
        } else {
            let history = Rc::make_mut(&mut self.history);
            let drop = history.len().saturating_sub(cap - n);
            history.drain(..drop);
            history.extend(lines);
        }
    }

    #[must_use]
    pub const fn fb(&self) -> &Framebuffer {
        &self.fb
    }

    pub const fn fb_mut(&mut self) -> &mut Framebuffer {
        self.generation += 1;
        &mut self.fb
    }

    #[must_use]
    pub const fn echo_ack(&self) -> u64 {
        self.echo_ack
    }

    /// Feed output from the application. Returns bytes the terminal must
    /// send back to the application (e.g. cursor position reports).
    pub fn act_host(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.generation += 1;
        let mut to_host = Vec::new();
        self.parser
            .get_or_insert_with(Parser::default)
            .feed(&mut self.fb, &mut to_host, bytes);
        self.collect_scrollback();
        to_host
    }

    /// Translate user keystrokes into bytes for the application.
    pub fn act_user(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        self.user_input
            .translate(bytes, self.fb.ds.application_mode_cursor_keys, &mut out);
        out
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.generation += 1;
        self.fb.resize(width, height);
        self.collect_scrollback();
    }

    pub fn register_input_frame(&mut self, n: u64, now: u64) {
        self.input_history.push_back((n, now));
    }

    /// Advance the echo ack. Returns true if it changed.
    pub fn set_echo_ack(&mut self, now: u64) -> bool {
        let mut newest = None;
        for &(n, t) in &self.input_history {
            if t + ECHO_TIMEOUT <= now {
                newest = Some(n);
            }
        }
        let Some(newest) = newest else {
            return false;
        };
        while self.input_history.front().is_some_and(|&(n, _)| n < newest) {
            self.input_history.pop_front();
        }
        if newest != self.echo_ack {
            self.echo_ack = newest;
            self.generation += 1;
            return true;
        }
        false
    }

    /// The scrollback lines `existing` lacks. A line that reads the same
    /// as a row of
    /// `existing`'s screen is named by its place there: the client holds
    /// that screen (it is what the diff applies to) and renders the line
    /// from it, as we would. In ordinary scrolling that is every line, so
    /// scrollback costs a few bytes per update, not the text a second
    /// time. (The client's copy of a row can hold a space where ours has
    /// a no-break space, the two being one to the screen update: then so
    /// does its scrollback.)
    ///
    /// Items, until the line count is reached: a varint `count << 1 | 1`
    /// and a varint first row, for `count` consecutive rows; or a varint
    /// `length << 1` and that many bytes of text.
    fn write_history(&self, existing: &Self, w: &mut Writer) {
        enum Line {
            Row(usize),
            Text(Arc<str>),
        }
        let (mut first, texts) = self.history_since(existing.history_end);
        let screen: Vec<String> = existing.fb.rows().iter().map(|r| render_line(r)).collect();
        let mut anywhere: Option<std::collections::BTreeMap<&str, usize>> = None;
        // Rows leave the screen top to bottom: look below the last match
        // first.
        let mut next = 0;
        let mut lines: Vec<Line> = texts
            .into_iter()
            .map(|text| {
                let found = if screen.get(next).is_some_and(|row| **row == *text) {
                    Some(next)
                } else {
                    anywhere
                        .get_or_insert_with(|| {
                            let mut map = std::collections::BTreeMap::new();
                            for (i, row) in screen.iter().enumerate() {
                                map.entry(row.as_str()).or_insert(i);
                            }
                            map
                        })
                        .get(&*text)
                        .copied()
                };
                found.map_or(Line::Text(text), |at| {
                    next = at + 1;
                    Line::Row(at)
                })
            })
            .collect();
        // The same bound as for text alone, on the newest lines.
        let mut bytes = 0;
        let keep = lines
            .iter()
            .rev()
            .take_while(|l| {
                bytes += match l {
                    Line::Row(_) => 2,
                    Line::Text(t) => t.len() + 2,
                };
                bytes <= HISTORY_BYTES_PER_DIFF
            })
            .count();
        first += (lines.len() - keep) as u64;
        lines.drain(..lines.len() - keep);
        // Where they start, as lines skipped since `existing`'s last one
        // (none, unless more scrolled by than is kept or fits).
        w.u8(TAG_HISTORY)
            .varint(first - existing.history_end)
            .varint(lines.len() as u64);
        let mut i = 0;
        while i < lines.len() {
            match &lines[i] {
                Line::Text(t) => {
                    w.varint((t.len() as u64) << 1).raw(t.as_bytes());
                    i += 1;
                }
                Line::Row(start) => {
                    let mut count = 1;
                    while matches!(lines.get(i + count), Some(Line::Row(r)) if *r == start + count)
                    {
                        count += 1;
                    }
                    w.varint(((count as u64) << 1) | 1).varint(*start as u64);
                    i += count;
                }
            }
        }
    }

    /// Milliseconds until [`Complete::set_echo_ack`] has work to do.
    #[must_use]
    pub fn wait_time(&self, now: u64) -> Option<u64> {
        // The oldest entry is the current ack; the next one matters.
        let &(_, t) = self.input_history.get(1)?;
        Some((t + ECHO_TIMEOUT).saturating_sub(now))
    }
}

impl SyncState for Complete {
    fn diff_from(&self, existing: &Self) -> Vec<u8> {
        let mut w = Writer::new();
        if existing.echo_ack != self.echo_ack {
            w.u8(TAG_ECHO_ACK).varint(self.echo_ack);
        }
        if self.history_end > existing.history_end {
            self.write_history(existing, &mut w);
        }
        if self.channel_end() > existing.channel_end() {
            let (first, evs) = self.channel_since(existing.channel_end());
            w.u8(TAG_CHANNEL).varint(first).varint(evs.len() as u64);
            for e in &evs {
                e.write(&mut w);
            }
        }
        if existing.generation != self.generation && existing.fb != self.fb {
            if existing.fb.width() != self.fb.width() || existing.fb.height() != self.fb.height() {
                w.u8(TAG_RESIZE)
                    .varint(self.fb.width() as u64)
                    .varint(self.fb.height() as u64);
            }
            let update = Display::for_wire().new_frame(true, &existing.fb, &self.fb);
            if !update.is_empty() {
                w.u8(TAG_BYTES).bytes(update.as_bytes());
            }
        }
        w.finish()
    }

    fn apply_diff(&mut self, diff: &[u8]) -> Result<(), WireError> {
        let mut r = Reader::new(diff);
        self.generation += 1;
        while !r.is_empty() {
            match r.u8()? {
                TAG_BYTES => {
                    let bytes = r.bytes()?;
                    let mut sink = Vec::new();
                    Parser::default().feed(&mut self.fb, &mut sink, bytes);
                }
                TAG_RESIZE => {
                    let w = r.varint_u16()?;
                    let h = r.varint_u16()?;
                    self.fb.resize(usize::from(w), usize::from(h));
                }
                TAG_ECHO_ACK => {
                    let n = r.varint()?;
                    self.echo_ack = self.echo_ack.max(n);
                }
                TAG_HISTORY => {
                    let first = self
                        .history_end
                        .checked_add(r.varint()?)
                        .ok_or(WireError::Invalid("history index"))?;
                    let n = usize::try_from(r.varint()?)
                        .map_err(|_| WireError::Invalid("history count"))?;
                    let mut lines: Vec<Arc<str>> = Vec::new();
                    while lines.len() < n {
                        let v = usize::try_from(r.varint()?)
                            .map_err(|_| WireError::Invalid("history item"))?;
                        if v & 1 == 0 {
                            let text = r.take(v >> 1)?;
                            lines.push(Arc::from(String::from_utf8_lossy(text).as_ref()));
                            continue;
                        }
                        // Rows of the screen as it is before this diff's
                        // update (which comes after the history).
                        let start = usize::try_from(r.varint()?)
                            .map_err(|_| WireError::Invalid("history row"))?;
                        let rows = start
                            .checked_add(v >> 1)
                            .and_then(|end| self.fb.rows().get(start..end))
                            .filter(|rows| !rows.is_empty() && lines.len() + rows.len() <= n)
                            .ok_or(WireError::Invalid("history rows out of range"))?;
                        lines.extend(rows.iter().map(|row| Arc::from(render_line(row))));
                    }
                    if self.history_cap == 0 {
                        self.history_cap = 4096;
                    }
                    self.push_history(first, lines);
                }
                TAG_CHANNEL => {
                    let first = r.varint()?;
                    let n = r.varint()?;
                    let mut evs = Vec::new();
                    for _ in 0..n {
                        evs.push(ChanEvent::read(&mut r)?);
                    }
                    let end = self.channel_end();
                    if first > end {
                        return Err(WireError::Invalid("gap in channel log"));
                    }
                    let skip = usize::try_from(end - first).unwrap_or(usize::MAX);
                    self.channel.extend(evs.into_iter().skip(skip));
                }
                _ => return Err(WireError::Invalid("unknown host instruction")),
            }
        }
        Ok(())
    }

    fn same_as(&self, other: &Self) -> bool {
        self.generation == other.generation
            || (self.echo_ack == other.echo_ack
                && self.history_end == other.history_end
                && self.channel_end() == other.channel_end()
                && self.fb == other.fb)
    }

    fn subtract(&mut self, prefix: &Self) {
        self.trim_channel(prefix.channel_end());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    /// Output that scrolls, and now and then does what makes a row on
    /// screen differ from the one that later scrolls off, or scroll in
    /// another order.
    fn chatter(rng: &mut Rng, w: usize, h: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..rng.below(2 * h as u64) {
            match rng.below(24) {
                0 => out.extend_from_slice(b"\x1b[A\rover"),
                1 => out.extend_from_slice(format!("\x1b[{};{}r", 2, 2 + rng.below(4)).as_bytes()),
                2 => out.extend_from_slice(b"\x1b[r"),
                3 => out.extend_from_slice(b"\x1b[L"),
                4 => out.extend_from_slice(b"\x1b[M"),
                5 => out.extend_from_slice(b"\x1b[2J"),
                6 => out.extend_from_slice(b"\x1b[?1049h alt \r\n"),
                7 => out.extend_from_slice(b"\x1b[?1049l"),
                8 => out.extend_from_slice(b"\x1bM"),
                9 => out.extend_from_slice(format!("\x1b[{}H", 1 + rng.below(h as u64)).as_bytes()),
                10 => out.extend_from_slice("\u{754c}\u{1f600}e\u{301}".as_bytes()),
                _ => {
                    out.extend_from_slice(format!("\x1b[3{}m", rng.below(8)).as_bytes());
                    for _ in 0..rng.below(w as u64 + 4) {
                        out.push(b'a' + u8::try_from(rng.below(26)).expect("small"));
                    }
                    out.extend_from_slice(b"\x1b[0m \r\n");
                }
            }
        }
        out
    }

    #[test]
    fn scrollback_from_the_clients_own_rows_is_what_the_server_holds() {
        for seed in 0..300 {
            let mut rng = Rng(seed);
            let (w, h) = (
                usize::try_from(8 + rng.below(40)).expect("small"),
                usize::try_from(3 + rng.below(12)).expect("small"),
            );
            let mut server = Complete::new(w, h);
            server.set_scrollback(60);
            let mut base = server.clone();
            let mut client = Complete::new(w, h);
            for step in 0..40 {
                server.act_host(&chatter(&mut rng, w, h));
                if rng.below(20) == 0 {
                    let (w, h) = (
                        usize::try_from(8 + rng.below(40)).expect("small"),
                        usize::try_from(3 + rng.below(12)).expect("small"),
                    );
                    server.resize(w, h);
                }
                // Several outputs between updates, sometimes.
                if rng.below(3) == 0 {
                    continue;
                }
                client.apply_diff(&server.diff_from(&base)).expect("apply");
                assert_eq!(
                    client.fb().text(),
                    server.fb().text(),
                    "seed {seed} step {step}"
                );
                // Line for line what the server would have sent as text
                // (the client may have started later, if more scrolled
                // between two updates than the server keeps).
                assert_eq!(client.history_end(), server.history_end());
                let (first, lines) = server.history_since(0);
                let (client_first, client_lines) = client.history_since(first);
                let skip = usize::try_from(client_first - first).expect("small");
                assert_eq!(client_lines, lines[skip..], "seed {seed} step {step}");
                base = server.clone();
            }
        }
    }

    #[test]
    fn lines_scrolling_off_the_screen_are_not_sent_again() {
        let (w, h) = (80, 10);
        let mut server = Complete::new(w, h);
        server.set_scrollback(100);
        let mut client = Complete::new(w, h);
        let mut rng = Rng(7);
        let mut line = |n: usize| -> String {
            let text: String = (0..60)
                .map(|_| char::from(b'a' + u8::try_from(rng.below(26)).expect("small")))
                .collect();
            format!("{n} {text}\r\n")
        };
        // Fill the screen.
        let mut base = server.clone();
        for n in 0..h {
            server.act_host(line(n).as_bytes());
        }
        client.apply_diff(&server.diff_from(&base)).expect("apply");
        // Three more lines: three leave the screen, and the client has
        // all three on its own.
        base = server.clone();
        let mut fresh = 0;
        for n in h..h + 3 {
            let l = line(n);
            fresh += l.len();
            server.act_host(l.as_bytes());
        }
        let d = server.diff_from(&base);
        assert!(
            d.len() < fresh + 50,
            "{} bytes to add {fresh} bytes of new lines",
            d.len()
        );
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.fb().text(), server.fb().text());
        assert_eq!(client.history_since(0), server.history_since(0));
    }

    #[test]
    fn snapshots_share_scrollback_until_it_changes() {
        let mut term = Complete::new(10, 2);
        term.set_scrollback(3);
        term.act_host(b"a\r\nb\r\nc\r\nd");
        let old = term.clone();
        term.act_host(b"!");
        assert!(Rc::ptr_eq(&term.history, &old.history));
        term.act_host(b"\r\ne");
        assert_eq!(old.history_since(0), (0, vec!["a".into(), "b".into()]));
        assert_eq!(term.history_end(), 3);
        term.act_host(b"\r\nf\r\ng\r\nh\r\ni\r\nj");
        assert_eq!(
            term.history_since(0),
            (5, vec!["f".into(), "g".into(), "h".into()])
        );
        assert_eq!(old.history_end(), 2);
    }

    #[test]
    fn history_rows_out_of_range_are_an_error() {
        let mut client = Complete::new(10, 4);
        for item in [
            // 2 rows from row 3 of a 4-row screen; 0 rows; more rows than
            // lines announced.
            &[(2 << 1) | 1, 3][..],
            &[1, 0],
            &[(3 << 1) | 1, 0],
        ] {
            let mut w = Writer::new();
            w.u8(TAG_HISTORY).varint(0).varint(2);
            for v in item {
                w.varint(*v);
            }
            assert!(client.apply_diff(&w.finish()).is_err(), "{item:?}");
        }
        // And the same within range.
        let mut w = Writer::new();
        w.u8(TAG_HISTORY).varint(0).varint(2);
        w.varint((2 << 1) | 1).varint(2);
        client.apply_diff(&w.finish()).expect("in range");
        assert_eq!(client.history_end(), 2);
    }

    #[test]
    fn diff_roundtrip() {
        let mut server = Complete::new(20, 5);
        let mut client = server.clone();
        let old = server.clone();
        server.act_host(b"hello\r\nworld");
        server.register_input_frame(3, 0);
        server.set_echo_ack(100);
        let d = server.diff_from(&old);
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.fb().text(), server.fb().text());
        assert_eq!(client.echo_ack(), 3);
        assert!(server.diff_from(&server.clone()).is_empty());

        let old = server.clone();
        server.set_scrollback(100);
        let before = server.clone();
        server.act_host(b"\r\n\x1b[1mbold\x1b[0m\r\n3\r\n4\r\n5\r\n6\r\n7");
        assert_eq!(server.history_end(), 3);
        let d = server.diff_from(&before);
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.history_end(), 3);
        let (first, lines) = client.history_since(0);
        assert_eq!(first, 0);
        assert_eq!(lines[0].as_ref(), "hello");
        assert_eq!(lines[2].as_ref(), "\x1b[0;1mbold\x1b[0m");
        let _ = old;

        let old = server.clone();
        server.resize(30, 3);
        let d = server.diff_from(&old);
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.fb().width(), 30);
        assert_eq!(client.fb().text(), server.fb().text());
    }
}
