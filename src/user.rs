//! The client-to-server synchronized object: the user's input stream.
//!
//! mosh stores every keystroke byte as a separate polymorphic `Action`
//! object in a `std::deque`, copies the deque for each of up to 32 sent
//! states, and walks it element by element (with assertions) to compute
//! diffs and to subtract acknowledged prefixes. A large paste therefore
//! costs O(bytes x states) memory and time.
//!
//! rosh stores input as an append-only log of chunks addressed by absolute
//! index. Chunks are reference counted, so cloning a state is cheap, diffs
//! are O(new chunks), and equality is a single integer comparison.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::channel::ChanEvent;
use crate::network::transport::SyncState;
use crate::wire::{Reader, WireError, Writer};

/// Upper bound on terminal dimensions accepted from the network.
pub const MAX_DIMENSION: u16 = 4096;
/// Client capability bit: local terminal displays Kitty graphics sequences.
pub const CAP_KITTY_GRAPHICS: u8 = 1 << 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserEvent {
    Bytes(Arc<[u8]>),
    Resize {
        width: u16,
        height: u16,
        xpixel: u16,
        ypixel: u16,
    },
    Channel(ChanEvent),
    /// The client asks the server to send heartbeats this often (ms).
    Keepalive(u32),
    /// The client's terminal reported color `idx` (0 fg, 1 bg, 2 cursor).
    Color {
        idx: u8,
        value: String,
    },
    /// Bitmask of local client terminal capabilities (`CAP_*`).
    Capabilities(u8),
}

#[derive(Debug, Clone, Default)]
pub struct UserStream {
    /// Absolute index of `events[0]`.
    base: u64,
    events: VecDeque<UserEvent>,
}

const TAG_BYTES: u8 = 0;
const TAG_RESIZE: u8 = 1;
const TAG_CHANNEL: u8 = 2;
const TAG_KEEPALIVE: u8 = 3;
const TAG_COLOR: u8 = 4;
const TAG_RESIZE_PIXELS: u8 = 5;
const TAG_CAPS: u8 = 6;

impl UserStream {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Absolute index one past the newest event.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.base + self.events.len() as u64
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.events.push_back(UserEvent::Bytes(bytes.into()));
        }
    }

    pub fn push_resize(&mut self, width: u16, height: u16) {
        self.push_resize_pixels(width, height, 0, 0);
    }

    pub fn push_resize_pixels(&mut self, width: u16, height: u16, xpixel: u16, ypixel: u16) {
        self.events.push_back(UserEvent::Resize {
            width,
            height,
            xpixel,
            ypixel,
        });
    }

    pub fn push_capabilities(&mut self, caps: u8) {
        self.events.push_back(UserEvent::Capabilities(caps));
    }

    pub fn push_color(&mut self, idx: u8, value: String) {
        self.events.push_back(UserEvent::Color { idx, value });
    }

    pub fn push_keepalive(&mut self, ms: u32) {
        self.events.push_back(UserEvent::Keepalive(ms));
    }

    pub fn push_channel(&mut self, ev: ChanEvent) {
        self.events.push_back(UserEvent::Channel(ev));
    }

    /// Payload bytes of channel data events at index `>= from`.
    #[must_use]
    pub fn channel_bytes_since(&self, from: u64) -> usize {
        let first = from.max(self.base);
        let skip = usize::try_from(first - self.base).unwrap_or(usize::MAX);
        self.events
            .iter()
            .skip(skip)
            .map(|e| match e {
                UserEvent::Channel(c) => c.data_len(),
                _ => 0,
            })
            .sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = &UserEvent> {
        self.events.iter()
    }

    /// Decode a diff into its events (used by the server to feed the pty).
    ///
    /// # Errors
    /// Fails on malformed input.
    pub fn parse_diff(diff: &[u8]) -> Result<Vec<UserEvent>, WireError> {
        let mut r = Reader::new(diff);
        let mut out = Vec::new();
        while !r.is_empty() {
            match r.u8()? {
                TAG_BYTES => out.push(UserEvent::Bytes(r.bytes()?.into())),
                TAG_RESIZE => {
                    let width = r.varint_u16()?;
                    let height = r.varint_u16()?;
                    out.push(UserEvent::Resize {
                        width,
                        height,
                        xpixel: 0,
                        ypixel: 0,
                    });
                }
                TAG_RESIZE_PIXELS => {
                    let width = r.varint_u16()?;
                    let height = r.varint_u16()?;
                    let xpixel = r.varint_u16()?;
                    let ypixel = r.varint_u16()?;
                    out.push(UserEvent::Resize {
                        width,
                        height,
                        xpixel,
                        ypixel,
                    });
                }
                TAG_CAPS => out.push(UserEvent::Capabilities(r.u8()?)),
                TAG_CHANNEL => out.push(UserEvent::Channel(ChanEvent::read(&mut r)?)),
                TAG_COLOR => {
                    let idx = r.u8()?;
                    let value = String::from_utf8(r.bytes()?.to_vec())
                        .map_err(|_| WireError::Invalid("color"))?;
                    out.push(UserEvent::Color { idx, value });
                }
                TAG_KEEPALIVE => out.push(UserEvent::Keepalive(
                    u32::try_from(r.varint()?).map_err(|_| WireError::Invalid("keepalive"))?,
                )),
                _ => return Err(WireError::Invalid("unknown user event")),
            }
        }
        Ok(out)
    }
}

impl SyncState for UserStream {
    fn diff_from(&self, existing: &Self) -> Vec<u8> {
        let skip = usize::try_from(existing.end().saturating_sub(self.base)).unwrap_or(usize::MAX);
        let mut w = Writer::new();
        for ev in self.events.iter().skip(skip) {
            match ev {
                UserEvent::Bytes(b) => {
                    w.u8(TAG_BYTES).bytes(b);
                }
                UserEvent::Resize {
                    width,
                    height,
                    xpixel,
                    ypixel,
                } => {
                    if *xpixel == 0 && *ypixel == 0 {
                        w.u8(TAG_RESIZE)
                            .varint(u64::from(*width))
                            .varint(u64::from(*height));
                    } else {
                        w.u8(TAG_RESIZE_PIXELS)
                            .varint(u64::from(*width))
                            .varint(u64::from(*height))
                            .varint(u64::from(*xpixel))
                            .varint(u64::from(*ypixel));
                    }
                }
                UserEvent::Capabilities(caps) => {
                    w.u8(TAG_CAPS).u8(*caps);
                }
                UserEvent::Channel(ev) => {
                    w.u8(TAG_CHANNEL);
                    ev.write(&mut w);
                }
                UserEvent::Keepalive(ms) => {
                    w.u8(TAG_KEEPALIVE).varint(u64::from(*ms));
                }
                UserEvent::Color { idx, value } => {
                    w.u8(TAG_COLOR).u8(*idx).bytes(value.as_bytes());
                }
            }
        }
        w.finish()
    }

    fn apply_diff(&mut self, diff: &[u8]) -> Result<(), WireError> {
        self.events.extend(Self::parse_diff(diff)?);
        Ok(())
    }

    fn same_as(&self, other: &Self) -> bool {
        self.end() == other.end()
    }

    fn subtract(&mut self, prefix: &Self) {
        while self.base < prefix.end() && self.events.pop_front().is_some() {
            self.base += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_apply_subtract() {
        let mut a = UserStream::new();
        a.push_bytes(b"ls");
        let snapshot = a.clone();
        a.push_resize(80, 24);
        a.push_bytes(b"\r");
        let d = a.diff_from(&snapshot);
        let mut b = snapshot.clone();
        b.apply_diff(&d).expect("apply");
        assert!(a.same_as(&b));
        assert_eq!(
            UserStream::parse_diff(&d).expect("parse"),
            vec![
                UserEvent::Resize {
                    width: 80,
                    height: 24,
                    xpixel: 0,
                    ypixel: 0,
                },
                UserEvent::Bytes(Arc::from(&b"\r"[..]))
            ]
        );
        let mut p = UserStream::new();
        p.push_resize_pixels(120, 40, 1200, 800);
        p.push_capabilities(CAP_KITTY_GRAPHICS);
        let pd = p.diff_from(&UserStream::new());
        assert_eq!(
            UserStream::parse_diff(&pd).expect("parse pixels"),
            vec![
                UserEvent::Resize {
                    width: 120,
                    height: 40,
                    xpixel: 1200,
                    ypixel: 800,
                },
                UserEvent::Capabilities(CAP_KITTY_GRAPHICS),
            ]
        );
        a.subtract(&snapshot);
        assert_eq!(a.events.len(), 2);
        assert_eq!(a.end(), 3);
        // Diff from an older state than our base still works for the part
        // we have.
        assert_eq!(a.diff_from(&UserStream::new()), d);
    }
}
