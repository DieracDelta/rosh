//! The server-to-client synchronized object: the complete terminal state
//! (framebuffer plus "echo ack", the newest user input the server has
//! processed long enough ago that its echo should be on screen).

use std::collections::VecDeque;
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
    Row(std::rc::Rc<super::cell::Row>),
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
    history: VecDeque<HistoryLine>,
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
            history: VecDeque::new(),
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
        self.history.extend(rows.into_iter().map(HistoryLine::Row));
        self.trim_history();
    }

    fn push_history(&mut self, start: u64, lines: Vec<Arc<str>>) {
        let held_start = self.history_end - self.history.len() as u64;
        if start > self.history_end {
            // Lines were skipped: start over from here.
            self.history.clear();
            self.history_end = start;
        } else if start < held_start {
            return;
        }
        let new_end = start + lines.len() as u64;
        if new_end <= self.history_end {
            return;
        }
        let skip = usize::try_from(self.history_end - start).unwrap_or(usize::MAX);
        self.history
            .extend(lines.into_iter().skip(skip).map(HistoryLine::Text));
        self.history_end = new_end;
        self.trim_history();
    }

    fn trim_history(&mut self) {
        let cap = self.history_cap.max(1);
        if self.history.len() > cap {
            self.history.drain(..self.history.len() - cap);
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
            let (mut first, mut lines) = self.history_since(existing.history_end);
            let mut bytes = 0;
            let keep = lines
                .iter()
                .rev()
                .take_while(|l| {
                    bytes += l.len() + 2;
                    bytes <= HISTORY_BYTES_PER_DIFF
                })
                .count();
            first += (lines.len() - keep) as u64;
            lines.drain(..lines.len() - keep);
            w.u8(TAG_HISTORY).varint(first).varint(lines.len() as u64);
            for l in &lines {
                w.bytes(l.as_bytes());
            }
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
                    let first = r.varint()?;
                    let n = r.varint()?;
                    let mut lines = Vec::new();
                    for _ in 0..n {
                        lines.push(Arc::from(String::from_utf8_lossy(r.bytes()?).as_ref()));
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
        // Re-applying an overlapping diff does not duplicate lines.
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.history_since(0).1.len(), 3);
        let _ = old;

        let old = server.clone();
        server.resize(30, 3);
        let d = server.diff_from(&old);
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.fb().width(), 30);
        assert_eq!(client.fb().text(), server.fb().text());
    }
}
