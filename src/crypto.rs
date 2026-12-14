//! Authenticated encryption of datagrams.
//!
//! mosh ships its own AES-OCB implementation (`ocb_internal.cc`, ~1.5k lines
//! with hand-written SIMD paths that bit-rot on some platforms, e.g. #1321)
//! or binds to whichever OpenSSL/Nettle/Apple backend is around. rosh uses
//! the audited, constant-time, pure-Rust `ChaCha20-Poly1305` AEAD from
//! RustCrypto, with a 256-bit key.
//!
//! The nonce is the 64-bit packet header (direction bit plus sequence
//! number), so every datagram on a session uses a unique nonce as long as
//! sequence numbers are never reused. Sequence numbers are 63 bits and
//! strictly increasing, which is far more than any session will use.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};

pub const KEY_LEN: usize = 32;
pub const TAG_LEN: usize = 16;
/// 4-byte cleartext header: direction bit and the low 31 bits of the
/// sequence number (the receiver reconstructs the rest, as QUIC does with
/// packet numbers). The full 64-bit number is in the nonce, so a forged or
/// misreconstructed header cannot authenticate.
pub const HEADER_LEN: usize = 4;
const SEQ_MASK: u64 = (1 << 31) - 1;
/// Bytes a sealed datagram adds on top of the plaintext.
pub const OVERHEAD: usize = HEADER_LEN + TAG_LEN;

const DIRECTION_BIT: u64 = 1 << 63;

#[derive(Debug)]
pub enum CryptoError {
    BadKey,
    Short,
    Auth,
    Rng(String),
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadKey => write!(f, "malformed key: expected {KEY_LEN} bytes of base64"),
            Self::Short => f.write_str("datagram too short"),
            Self::Auth => f.write_str("authentication failed"),
            Self::Rng(s) => write!(f, "random number generator unavailable: {s}"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Which way a datagram travels. Encoded in the top bit of the nonce so a
/// packet can never be reflected back at its sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ToServer,
    ToClient,
}

impl Direction {
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::ToServer => Self::ToClient,
            Self::ToClient => Self::ToServer,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; KEY_LEN]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(<redacted>)")
    }
}

impl Key {
    /// Generate a fresh random key.
    ///
    /// # Errors
    /// Fails if the OS random number generator is unavailable.
    pub fn generate() -> Result<Self, CryptoError> {
        let mut k = [0u8; KEY_LEN];
        getrandom::fill(&mut k).map_err(|e| CryptoError::Rng(e.to_string()))?;
        Ok(Self(k))
    }

    #[must_use]
    pub const fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Parse the printable form produced by [`Key::to_base64`].
    ///
    /// # Errors
    /// Returns [`CryptoError::BadKey`] if the string is not 32 bytes of base64.
    pub fn from_base64(s: &str) -> Result<Self, CryptoError> {
        let s = s.trim();
        let bytes = base64_decode(s).ok_or(CryptoError::BadKey)?;
        let arr: [u8; KEY_LEN] = bytes.try_into().map_err(|_| CryptoError::BadKey)?;
        Ok(Self(arr))
    }

    #[must_use]
    pub fn to_base64(&self) -> String {
        base64_encode(&self.0)
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(B64[((n >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64[((n >> 6) & 0x3f) as usize]));
        }
        if chunk.len() > 2 {
            out.push(char::from(B64[(n & 0x3f) as usize]));
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let raw = s.as_bytes();
    let trimmed = if let Some(t) = raw.strip_suffix(b"==") {
        if !raw.len().is_multiple_of(4) {
            return None;
        }
        t
    } else if let Some(t) = raw.strip_suffix(b"=") {
        if !raw.len().is_multiple_of(4) {
            return None;
        }
        t
    } else {
        raw
    };
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((trimmed.len() * 3) / 4);
    for chunk in trimmed.chunks(4) {
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        match chunk.len() {
            2 => {
                if v1 & 0x0f != 0 {
                    return None;
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            }
            3 => {
                let v2 = b64_val(chunk[2])?;
                if v2 & 0x03 != 0 {
                    return None;
                }
                let n = (v0 << 12) | (v1 << 6) | v2;
                out.push((n >> 10) as u8);
                out.push((n >> 2) as u8);
            }
            4 => {
                let v2 = b64_val(chunk[2])?;
                let v3 = b64_val(chunk[3])?;
                let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
                out.push((n >> 16) as u8);
                out.push((n >> 8) as u8);
                out.push(n as u8);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// A keyed AEAD context for one direction pair.
pub struct Session {
    cipher: ChaCha20Poly1305,
}

/// A successfully authenticated datagram.
#[derive(Debug)]
pub struct Opened {
    pub direction: Direction,
    pub seq: u64,
    pub plaintext: Vec<u8>,
}

impl Session {
    #[must_use]
    pub fn new(key: &Key) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new((&key.0).into()),
        }
    }

    fn nonce(direction: Direction, seq: u64) -> Nonce {
        let header = (seq & !DIRECTION_BIT)
            | match direction {
                Direction::ToServer => 0,
                Direction::ToClient => DIRECTION_BIT,
            };
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&header.to_be_bytes());
        n.into()
    }

    /// The full sequence number closest to `expected` with these low bits.
    #[must_use]
    pub fn reconstruct_seq(low: u64, expected: u64) -> u64 {
        const WINDOW: u64 = SEQ_MASK + 1;
        const HALF: u64 = WINDOW / 2;
        let candidate = (expected & !SEQ_MASK) | (low & SEQ_MASK);
        if candidate + HALF <= expected {
            candidate + WINDOW
        } else if candidate > expected + HALF && candidate >= WINDOW {
            candidate - WINDOW
        } else {
            candidate
        }
    }

    /// Encrypt `plaintext` into a datagram.
    #[must_use]
    pub fn seal(&self, direction: Direction, seq: u64, plaintext: &[u8]) -> Vec<u8> {
        let header = (seq & SEQ_MASK) as u32
            | if direction == Direction::ToClient {
                1 << 31
            } else {
                0
            };
        let mut out = Vec::with_capacity(plaintext.len() + OVERHEAD);
        out.extend_from_slice(&header.to_be_bytes());
        out.extend_from_slice(plaintext);
        // Encrypting a buffer that fits in memory cannot fail for this
        // AEAD; if it ever did, nothing goes out (an empty datagram is
        // dropped by the peer), least of all the plaintext.
        match self.cipher.encrypt_in_place_detached(
            &Self::nonce(direction, seq),
            &[],
            &mut out[HEADER_LEN..],
        ) {
            Ok(tag) => {
                out.extend_from_slice(&tag);
                out
            }
            Err(_) => Vec::new(),
        }
    }

    /// Authenticate and decrypt a datagram. `expected_seq` is the next
    /// sequence number the receiver expects (to rebuild the full number).
    ///
    /// # Errors
    /// Fails if the datagram is truncated or does not authenticate.
    pub fn open(&self, datagram: &[u8], expected_seq: u64) -> Result<Opened, CryptoError> {
        if datagram.len() < OVERHEAD {
            return Err(CryptoError::Short);
        }
        let header = u32::from_be_bytes([datagram[0], datagram[1], datagram[2], datagram[3]]);
        let direction = if header >> 31 == 0 {
            Direction::ToServer
        } else {
            Direction::ToClient
        };
        let seq = Self::reconstruct_seq(u64::from(header) & SEQ_MASK, expected_seq);
        let tag_at = datagram.len() - TAG_LEN;
        let mut plaintext = datagram[HEADER_LEN..tag_at].to_vec();
        let tag = Tag::from_slice(&datagram[tag_at..]);
        self.cipher
            .decrypt_in_place_detached(&Self::nonce(direction, seq), &[], &mut plaintext, tag)
            .map_err(|_| CryptoError::Auth)?;
        Ok(Opened {
            direction,
            seq,
            plaintext,
        })
    }
}

/// Fill a buffer from the OS RNG; used for chaff and similar non-key uses.
pub fn random_bytes(buf: &mut [u8]) {
    // Chaff is not security critical; on RNG failure send zeros.
    if getrandom::fill(buf).is_err() {
        buf.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper() {
        let key = Key::generate().expect("rng");
        let parsed = Key::from_base64(&key.to_base64()).expect("parse");
        assert_eq!(key, parsed);
        let s = Session::new(&key);
        let d = s.seal(Direction::ToClient, 42, b"hello");
        let o = s.open(&d, 40).expect("open");
        assert_eq!(o.direction, Direction::ToClient);
        assert_eq!(o.seq, 42);
        assert_eq!(o.plaintext, b"hello");

        let mut bad = d.clone();
        bad[HEADER_LEN] ^= 1;
        assert!(s.open(&bad, 40).is_err());
        let mut bad = d;
        bad[0] ^= 0x80; // flip direction: nonce changes, must not authenticate
        assert!(s.open(&bad, 40).is_err());
        assert!(s.open(&[0; 5], 0).is_err());
        // Far from the expected number, the reconstruction is wrong and the
        // packet does not authenticate (it is not ours to use).
        let d = s.seal(Direction::ToServer, 5, b"x");
        assert!(s.open(&d, 5 + (1 << 31)).is_err());
        // Across the 31-bit wrap.
        let big = (1u64 << 31) + 3;
        let d = s.seal(Direction::ToServer, big, b"y");
        assert_eq!(s.open(&d, (1 << 31) - 10).expect("open").seq, big);
        let d = s.seal(Direction::ToServer, (1 << 31) - 2, b"z");
        assert_eq!(s.open(&d, big).expect("open").seq, (1 << 31) - 2);
    }

    #[test]
    fn base64_padded_and_invalid() {
        let key = Key::from_bytes([0xab; KEY_LEN]);
        let unpadded = key.to_base64();
        assert_eq!(unpadded.len(), 43);
        assert_eq!(Key::from_base64(&unpadded).expect("unpadded"), key);
        assert_eq!(
            Key::from_base64(&format!("  {unpadded}= \n")).expect("padded"),
            key
        );
        assert!(Key::from_base64("not-a-key").is_err());
        assert!(Key::from_base64(&format!("{unpadded}==")).is_err());
        assert!(Key::from_base64(&unpadded[..42]).is_err());
    }
}
