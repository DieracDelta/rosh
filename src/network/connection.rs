//! Datagram layer: encryption, sequence numbers, RTT estimation and roaming.
//!
//! This is "sans-IO": it turns payloads into datagrams and back, but never
//! touches a socket or reads the clock. The event loops own the sockets and
//! pass the current time in. That makes the whole protocol stack testable
//! with a simulated, lossy network and a fake clock (see `tests/`), which
//! mosh's design (timestamps read from a global, sockets owned deep inside
//! `Connection`) does not allow.

use std::net::SocketAddr;

use crate::crypto::{Direction, Key, OVERHEAD, Opened, Session};
use crate::wire::{Reader, Writer};

/// Datagram payload ceiling. 1200 bytes fits every path with an IPv6
/// minimum MTU of 1280 (and the QUIC-style conservative default), including
/// most VPN and tunnel encapsulations, without relying on PMTU discovery.
/// See mosh #299 where 1280-byte IP packets silently failed over IPsec.
pub const DEFAULT_DATAGRAM_SIZE: usize = 1200;
/// Fallback when the kernel reports `EMSGSIZE`.
pub const FALLBACK_DATAGRAM_SIZE: usize = 500;
/// Receive buffer size; anything larger is not ours.
pub const RECEIVE_MTU: usize = 2048;
/// Timestamps (4 bytes) added by this layer.
const TIMESTAMP_BYTES: usize = 4;

pub const MIN_RTO: u64 = 50;
pub const MAX_RTO: u64 = 1000;
/// In how many datagrams a gap in the peer's sequence is told to it.
pub const LOSS_NOTES: u8 = 2;
/// How long (ms) a Congestion Experienced mark counts as congestion.
pub const CONGESTION_MEMORY: u64 = 10_000;
/// Penalty (ms) applied to echoed timestamps when ECN reports congestion
/// (as mosh's `CONGESTION_TIMESTAMP_PENALTY`).
pub const CONGESTION_PENALTY: u16 = 500;
/// Timestamp field value meaning "none".
const NO_TIMESTAMP: u16 = u16::MAX;

#[must_use]
pub fn timestamp16(now: u64) -> u16 {
    let ts = (now % 65536) as u16;
    if ts == NO_TIMESTAMP { 0 } else { ts }
}

#[must_use]
pub const fn timestamp_diff(new: u16, old: u16) -> u16 {
    new.wrapping_sub(old)
}

#[derive(Debug)]
pub enum RecvError {
    Crypto(crate::crypto::CryptoError),
    WrongDirection,
    Malformed,
}

impl std::fmt::Display for RecvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Crypto(e) => std::fmt::Display::fmt(e, f),
            Self::WrongDirection => f.write_str("packet direction mismatch (reflected packet?)"),
            Self::Malformed => f.write_str("malformed packet"),
        }
    }
}

impl std::error::Error for RecvError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Crypto(e) => Some(e),
            Self::WrongDirection | Self::Malformed => None,
        }
    }
}

impl From<crate::crypto::CryptoError> for RecvError {
    fn from(e: crate::crypto::CryptoError) -> Self {
        Self::Crypto(e)
    }
}

/// Outcome of a successfully authenticated datagram.
#[derive(Debug)]
pub struct Received {
    pub payload: Vec<u8>,
    /// The packet was older than one already seen. Its payload is still
    /// usable (state sync is idempotent) but it did not update timing or
    /// the peer address.
    pub out_of_order: bool,
    /// The remote address changed (server side roaming).
    pub roamed: bool,
}

pub struct Connection {
    session: Session,
    direction: Direction,
    next_seq: u64,
    expected_receiver_seq: u64,
    saved_timestamp: Option<(u16, u64)>,
    srtt: f64,
    rttvar: f64,
    rtt_hit: bool,
    /// Minimum RTT observed in the current and previous 10 s windows.
    min_rtt_cur: f64,
    min_rtt_prev: f64,
    min_rtt_at: u64,
    last_heard: Option<u64>,
    remote_addr: Option<SocketAddr>,
    is_server: bool,
    datagram_size: usize,
    /// When a datagram last arrived marked Congestion Experienced.
    last_ce: Option<u64>,
    /// Datagrams missing from the peer's sequence, to tell it about: the
    /// first one's number, how many, and in how many more of our
    /// datagrams to say so.
    loss: Option<(u64, u8, u8)>,
}

impl Connection {
    #[must_use]
    pub fn new_server(key: &Key) -> Self {
        Self::new(key, true, None)
    }

    #[must_use]
    pub fn new_client(key: &Key, remote: SocketAddr) -> Self {
        Self::new(key, false, Some(remote))
    }

    fn new(key: &Key, is_server: bool, remote_addr: Option<SocketAddr>) -> Self {
        Self {
            session: Session::new(key),
            direction: if is_server {
                Direction::ToClient
            } else {
                Direction::ToServer
            },
            next_seq: 0,
            expected_receiver_seq: 0,
            saved_timestamp: None,
            srtt: 1000.0,
            rttvar: 500.0,
            rtt_hit: false,
            min_rtt_cur: 1000.0,
            min_rtt_prev: 1000.0,
            min_rtt_at: 0,
            last_heard: None,
            remote_addr,
            is_server,
            datagram_size: DEFAULT_DATAGRAM_SIZE,
            last_ce: None,
            loss: None,
        }
    }

    /// Bytes available to the layer above for one datagram.
    #[must_use]
    pub const fn payload_budget(&self) -> usize {
        self.datagram_size - OVERHEAD - TIMESTAMP_BYTES
    }

    pub fn set_datagram_size(&mut self, size: usize) {
        self.datagram_size = size.clamp(256, 65000);
    }

    /// Called when the kernel rejected a datagram as too large.
    pub fn shrink_datagram_size(&mut self) {
        self.datagram_size = self.datagram_size.min(FALLBACK_DATAGRAM_SIZE);
    }

    #[must_use]
    pub const fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote_addr
    }

    /// Client: send to a different server address from now on.
    pub fn set_remote(&mut self, addr: SocketAddr) {
        self.remote_addr = Some(addr);
    }

    pub fn forget_remote(&mut self) {
        self.remote_addr = None;
    }

    #[must_use]
    pub const fn last_heard(&self) -> Option<u64> {
        self.last_heard
    }

    #[must_use]
    pub const fn srtt(&self) -> f64 {
        self.srtt
    }

    /// Lowest round trip seen over the last 10–20 s (the path's base
    /// propagation delay without queue buildup).
    #[must_use]
    pub fn min_rtt(&self) -> f64 {
        if self.rtt_hit {
            self.min_rtt_cur.min(self.min_rtt_prev)
        } else {
            self.srtt
        }
    }

    /// Whether a round trip has been measured yet.
    #[must_use]
    pub const fn has_rtt(&self) -> bool {
        self.rtt_hit
    }

    /// Whether the path is signalling congestion: a datagram arrived
    /// marked Congestion Experienced within [`CONGESTION_MEMORY`] ms, or
    /// the round trip is as long as the peer's marks make it (it echoes
    /// timestamps [`CONGESTION_PENALTY`] ms early). Then nothing beyond
    /// what is needed should be sent.
    #[must_use]
    pub fn congested(&self, now: u64) -> bool {
        self.last_ce
            .is_some_and(|t| now.saturating_sub(t) < CONGESTION_MEMORY)
            || (self.rtt_hit && self.srtt >= f64::from(CONGESTION_PENALTY))
    }

    /// Like [`Connection::congested`], but does not false-trigger on a
    /// path whose baseline round trip is already >= 500 ms.
    #[must_use]
    pub fn ecn_congested(&self, now: u64) -> bool {
        self.last_ce
            .is_some_and(|t| now.saturating_sub(t) < CONGESTION_MEMORY)
            || (self.rtt_hit && self.srtt >= self.min_rtt() + f64::from(CONGESTION_PENALTY) * 0.8)
    }

    /// The sequence number the next datagram sealed will have.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Datagrams found missing from the peer's sequence, for the datagram
    /// about to be sent: the low 16 bits of the first one's number, and
    /// how many. Each gap is told [`LOSS_NOTES`] times (the datagram
    /// telling it can be lost too).
    pub fn take_loss_note(&mut self) -> Option<(u16, u8)> {
        let (first, count, left) = self.loss?;
        self.loss = (left > 1).then_some((first, count, left - 1));
        // The low 16 bits are what is sent.
        #[allow(clippy::cast_possible_truncation)]
        Some((first as u16, count))
    }

    /// Retransmission timeout (RFC 6298 style).
    #[must_use]
    pub fn rto(&self) -> u64 {
        // Both terms are non-negative and small; truncation is intended.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rto = (self.srtt + 4.0 * self.rttvar).ceil() as u64;
        rto.clamp(MIN_RTO, MAX_RTO)
    }

    /// Wrap a payload into an encrypted datagram.
    pub fn seal(&mut self, payload: &[u8], now: u64) -> Vec<u8> {
        let mut reply = NO_TIMESTAMP;
        if let Some((ts, at)) = self.saved_timestamp
            && now.saturating_sub(at) < 1000
        {
            // Echo the peer's timestamp, corrected for how long we held it.
            reply = ts.wrapping_add((now - at) as u16);
            if reply == NO_TIMESTAMP {
                reply = 0;
            }
            self.saved_timestamp = None;
        }
        let mut w = Writer::with_capacity(payload.len() + TIMESTAMP_BYTES);
        w.u16(timestamp16(now)).u16(reply).raw(payload);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.session.seal(self.direction, seq, &w.finish())
    }

    /// Authenticate and unwrap a datagram from `from`.
    ///
    /// # Errors
    /// Fails for forged, reflected, or malformed datagrams. Such errors
    /// should be ignored by the caller: they are noise, not fatal.
    pub fn open(
        &mut self,
        datagram: &[u8],
        from: SocketAddr,
        now: u64,
    ) -> Result<Received, RecvError> {
        self.open_ecn(datagram, from, now, false)
    }

    /// [`Connection::open`] for a datagram that a router may have marked
    /// Congestion Experienced (`ce`). Like mosh, we then echo its timestamp
    /// [`CONGESTION_PENALTY`] ms early: the peer sees a longer round trip,
    /// so it sends frames less often and retransmits later, easing off
    /// until the marks stop.
    ///
    /// # Errors
    /// As [`Connection::open`].
    pub fn open_ecn(
        &mut self,
        datagram: &[u8],
        from: SocketAddr,
        now: u64,
        ce: bool,
    ) -> Result<Received, RecvError> {
        let Opened {
            direction,
            seq,
            plaintext,
        } = self.session.open(datagram, self.expected_receiver_seq)?;
        if direction != self.direction.opposite() {
            return Err(RecvError::WrongDirection);
        }
        let mut r = Reader::new(&plaintext);
        let ts = r.u16().map_err(|_| RecvError::Malformed)?;
        let ts_reply = r.u16().map_err(|_| RecvError::Malformed)?;
        let payload = r.rest().to_vec();

        if seq < self.expected_receiver_seq {
            // Late, not lost.
            if self
                .loss
                .is_some_and(|(first, count, _)| (first..first + u64::from(count)).contains(&seq))
            {
                self.loss = None;
            }
            // Replayed or reordered: usable payload, but must not drive
            // timing or roaming (that would let an attacker redirect us).
            return Ok(Received {
                payload,
                out_of_order: true,
                roamed: false,
            });
        }
        if seq > self.expected_receiver_seq {
            let count = u8::try_from(seq - self.expected_receiver_seq).unwrap_or(u8::MAX);
            self.loss = Some((self.expected_receiver_seq, count, LOSS_NOTES));
        }
        self.expected_receiver_seq = seq + 1;
        if ce {
            self.last_ce = Some(now);
        }

        if ts != NO_TIMESTAMP {
            let ts = if ce {
                ts.wrapping_sub(CONGESTION_PENALTY)
            } else {
                ts
            };
            self.saved_timestamp = Some((ts, now));
        }
        if ts_reply != NO_TIMESTAMP {
            let r = f64::from(timestamp_diff(timestamp16(now), ts_reply));
            if r < 5000.0 {
                if self.rtt_hit {
                    const ALPHA: f64 = 1.0 / 8.0;
                    const BETA: f64 = 1.0 / 4.0;
                    self.rttvar = (1.0 - BETA) * self.rttvar + BETA * (self.srtt - r).abs();
                    self.srtt = (1.0 - ALPHA) * self.srtt + ALPHA * r;
                    if now.saturating_sub(self.min_rtt_at) >= 10_000 {
                        self.min_rtt_prev = self.min_rtt_cur;
                        self.min_rtt_cur = r;
                        self.min_rtt_at = now;
                    } else if r < self.min_rtt_cur {
                        self.min_rtt_cur = r;
                    }
                } else {
                    self.srtt = r;
                    self.rttvar = r / 2.0;
                    self.min_rtt_cur = r;
                    self.min_rtt_prev = r;
                    self.min_rtt_at = now;
                    self.rtt_hit = true;
                }
            }
        }
        self.last_heard = Some(now);

        let mut roamed = false;
        if self.is_server && self.remote_addr != Some(from) {
            self.remote_addr = Some(from);
            roamed = true;
        }
        Ok(Received {
            payload,
            out_of_order: false,
            roamed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(p: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], p))
    }

    #[test]
    fn congestion_marks_inflate_the_peers_rtt() {
        let key = Key::generate().expect("rng");
        let mut server = Connection::new_server(&key);
        let mut client = Connection::new_client(&key, addr(1));
        // Client -> server marked CE; the server's echo makes the client's
        // RTT sample the real 20 ms plus the penalty.
        let d = client.seal(b"", 1000);
        server.open_ecn(&d, addr(5000), 1010, true).expect("open");
        let d = server.seal(b"", 1010);
        client.open(&d, addr(1), 1020).expect("open");
        assert!((client.srtt() - 520.0).abs() < 1.0, "{}", client.srtt());
        // Both ends know the path is congested: the server saw the mark,
        // the client the round trip it caused.
        assert!(server.congested(1010) && client.congested(1020));
        assert!(server.congested(1010 + CONGESTION_MEMORY - 1));
        assert!(!server.congested(1010 + CONGESTION_MEMORY));
        // Unmarked: the true 20 ms.
        let mut server = Connection::new_server(&key);
        let mut fresh = Connection::new_client(&key, addr(1));
        let d = fresh.seal(b"", 1000);
        server.open(&d, addr(5000), 1010).expect("open");
        let d = server.seal(b"", 1010);
        fresh.open(&d, addr(1), 1020).expect("open");
        assert!((fresh.srtt() - 20.0).abs() < 1.0, "{}", fresh.srtt());
        assert!(!server.congested(1010) && !fresh.congested(1020));
    }

    #[test]
    fn roundtrip_rtt_and_roaming() {
        let key = Key::generate().expect("rng");
        let mut server = Connection::new_server(&key);
        let mut client = Connection::new_client(&key, addr(1));

        let d = client.seal(b"hi", 1000);
        let r = server.open(&d, addr(5000), 1010).expect("open");
        assert_eq!(r.payload, b"hi");
        assert!(r.roamed);
        assert_eq!(server.remote_addr(), Some(addr(5000)));

        let d = server.seal(b"yo", 1020);
        let r = client.open(&d, addr(1), 1100).expect("open");
        assert_eq!(r.payload, b"yo");
        // 1100 - 1000 = 100ms measured, minus the 10ms the server held it.
        assert!((client.srtt() - 90.0).abs() < 1.0, "srtt {}", client.srtt());

        // Client roams: new source address is picked up.
        let d = client.seal(b"moved", 1200);
        let r = server.open(&d, addr(6000), 1210).expect("open");
        assert!(r.roamed);
        // Replayed old packet from another address must not redirect.
        let old = client.seal(b"x", 1300);
        let newer = client.seal(b"y", 1301);
        server.open(&newer, addr(6000), 1310).expect("open");
        let r = server.open(&old, addr(7777), 1311).expect("open");
        assert!(r.out_of_order);
        assert_eq!(server.remote_addr(), Some(addr(6000)));
    }

    #[test]
    fn reflected_packets_rejected() {
        let key = Key::generate().expect("rng");
        let mut client = Connection::new_client(&key, addr(1));
        let d = client.seal(b"hi", 0);
        assert!(matches!(
            client.open(&d, addr(1), 0),
            Err(RecvError::WrongDirection)
        ));
    }
}
