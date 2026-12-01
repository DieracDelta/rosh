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

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};
use thiserror::Error;

pub const KEY_LEN: usize = 32;
pub const TAG_LEN: usize = 16;
/// 8-byte cleartext header carrying direction and sequence number.
pub const HEADER_LEN: usize = 8;
/// Bytes a sealed datagram adds on top of the plaintext.
pub const OVERHEAD: usize = HEADER_LEN + TAG_LEN;

const DIRECTION_BIT: u64 = 1 << 63;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("malformed key: expected {KEY_LEN} bytes of base64")]
    BadKey,
    #[error("datagram too short")]
    Short,
    #[error("authentication failed")]
    Auth,
    #[error("random number generator unavailable: {0}")]
    Rng(String),
}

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
        let bytes = STANDARD_NO_PAD
            .decode(s)
            .or_else(|_| STANDARD.decode(s))
            .map_err(|_| CryptoError::BadKey)?;
        let arr: [u8; KEY_LEN] = bytes.try_into().map_err(|_| CryptoError::BadKey)?;
        Ok(Self(arr))
    }

    #[must_use]
    pub fn to_base64(&self) -> String {
        STANDARD_NO_PAD.encode(self.0)
    }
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

    fn nonce(header: u64) -> Nonce {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&header.to_be_bytes());
        n.into()
    }

    /// Encrypt `plaintext` into a datagram.
    #[must_use]
    pub fn seal(&self, direction: Direction, seq: u64, plaintext: &[u8]) -> Vec<u8> {
        let header = (seq & !DIRECTION_BIT)
            | match direction {
                Direction::ToServer => 0,
                Direction::ToClient => DIRECTION_BIT,
            };
        let mut out = Vec::with_capacity(plaintext.len() + OVERHEAD);
        out.extend_from_slice(&header.to_be_bytes());
        out.extend_from_slice(plaintext);
        let (head, body) = out.split_at_mut(HEADER_LEN);
        let _ = head;
        // Encrypting a buffer that fits in memory cannot fail for this AEAD.
        let tag = self
            .cipher
            .encrypt_in_place_detached(&Self::nonce(header), &[], body)
            .unwrap_or_default();
        out.extend_from_slice(&tag);
        out
    }

    /// Authenticate and decrypt a datagram.
    ///
    /// # Errors
    /// Fails if the datagram is truncated or does not authenticate.
    pub fn open(&self, datagram: &[u8]) -> Result<Opened, CryptoError> {
        if datagram.len() < OVERHEAD {
            return Err(CryptoError::Short);
        }
        let mut hdr = [0u8; HEADER_LEN];
        hdr.copy_from_slice(&datagram[..HEADER_LEN]);
        let header = u64::from_be_bytes(hdr);
        let tag_at = datagram.len() - TAG_LEN;
        let mut plaintext = datagram[HEADER_LEN..tag_at].to_vec();
        let tag = Tag::from_slice(&datagram[tag_at..]);
        self.cipher
            .decrypt_in_place_detached(&Self::nonce(header), &[], &mut plaintext, tag)
            .map_err(|_| CryptoError::Auth)?;
        Ok(Opened {
            direction: if header & DIRECTION_BIT == 0 {
                Direction::ToServer
            } else {
                Direction::ToClient
            },
            seq: header & !DIRECTION_BIT,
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
        let o = s.open(&d).expect("open");
        assert_eq!(o.direction, Direction::ToClient);
        assert_eq!(o.seq, 42);
        assert_eq!(o.plaintext, b"hello");

        let mut bad = d.clone();
        bad[HEADER_LEN] ^= 1;
        assert!(s.open(&bad).is_err());
        let mut bad = d;
        bad[0] ^= 0x80; // flip direction: nonce changes, must not authenticate
        assert!(s.open(&bad).is_err());
        assert!(s.open(&[0; 5]).is_err());
    }
}
