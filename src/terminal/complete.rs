//! The server-to-client synchronized object: the complete terminal state
//! (framebuffer plus "echo ack", the newest user input the server has
//! processed long enough ago that its echo should be on screen).

use std::collections::VecDeque;

use super::display::Display;
use super::emulator::{Parser, UserInput};
use super::framebuffer::Framebuffer;
use crate::network::transport::SyncState;
use crate::wire::{Reader, WireError, Writer};

/// How long after input arrives before we vouch that its echo is visible.
pub const ECHO_TIMEOUT: u64 = 50;

const TAG_BYTES: u8 = 0;
const TAG_RESIZE: u8 = 1;
const TAG_ECHO_ACK: u8 = 2;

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
                _ => return Err(WireError::Invalid("unknown host instruction")),
            }
        }
        Ok(())
    }

    fn same_as(&self, other: &Self) -> bool {
        self.generation == other.generation || (self.echo_ack == other.echo_ack && self.fb == other.fb)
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
        server.resize(30, 3);
        let d = server.diff_from(&old);
        client.apply_diff(&d).expect("apply");
        assert_eq!(client.fb().width(), 30);
        assert_eq!(client.fb().text(), server.fb().text());
    }
}
