//! State Synchronization Protocol (SSP), after mosh.
//!
//! Each side owns one object (`Local`) that the other side mirrors
//! (`Remote`). The sender always transmits "diff from a state the receiver
//! has (or is assumed to have) to the newest state", so lost packets are
//! never retransmitted verbatim and intermediate states may be skipped.
//!
//! Compared to mosh's `TransportSender`/`Transport`:
//!
//! * sans-IO: time is passed in, datagrams are returned in an outbox;
//! * acks travel in every packet header instead of inside the fragmented
//!   instruction, so retransmitted diffs keep their fragment id;
//! * a multi-fragment diff that times out is resent *verbatim* (same id)
//!   instead of being replaced by a fresh diff to an even newer state, so a
//!   large redraw on a slow, lossy link always makes progress (mosh #832);
//! * nothing in here can abort the process on peer-controlled input.

use std::collections::VecDeque;
use std::net::SocketAddr;

use super::connection::{Connection, RecvError};
use super::fragment::{
    Assembler, FLAG_NO_BASE, Fragment, Fragmenter, Instruction, Report, SINGLE_ID,
};
use crate::wire::{Reader, WireError, Writer};

pub const SEND_INTERVAL_MIN: u64 = 20;
pub const SEND_INTERVAL_MAX: u64 = 250;
pub const ACK_INTERVAL: u64 = 3000;
pub const ACK_DELAY: u64 = 100;
pub const SHUTDOWN_RETRIES: u32 = 16;
pub const ACTIVE_RETRY_TIMEOUT: u64 = 10_000;
const MAX_SENT_STATES: usize = 32;
const MAX_RECEIVED_STATES: usize = 1024;
const SHUTDOWN_NUM: u64 = u64::MAX;

/// An object that can be synchronized with SSP.
pub trait SyncState: Clone {
    /// Encode the changes needed to turn `existing` into `self`.
    fn diff_from(&self, existing: &Self) -> Vec<u8>;
    /// Apply a diff produced by [`SyncState::diff_from`].
    ///
    /// # Errors
    /// Fails on malformed diffs.
    fn apply_diff(&mut self, diff: &[u8]) -> Result<(), WireError>;
    /// Cheap check for "same contents". May have false negatives only if
    /// that is merely a performance issue (it is not: an empty diff will be
    /// treated as equal by the sender).
    fn same_as(&self, other: &Self) -> bool;
    /// Drop history shared with `prefix` (used by append-only streams).
    fn subtract(&mut self, _prefix: &Self) {}
}

#[derive(Clone, Debug)]
pub struct Timestamped<S> {
    pub timestamp: u64,
    pub num: u64,
    pub state: S,
}

/// State of one data fragment of an [`InFlight`] instruction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FragState {
    /// Queued for initial send.
    Queued,
    /// Sent at `at` ms; awaiting report or acknowledgment.
    InFlight { at: u64 },
    /// Confirmed received by a [`Report`].
    Received,
    /// Reported missing; waiting to be resent.
    Missing,
}

/// A multi-fragment instruction in flight, kept for selective and paced
/// delivery.
struct InFlight {
    old_num: u64,
    new_num: u64,
    /// When the first fragment of this instruction was emitted.
    first_sent: Option<u64>,
    /// Delivery counter snapshot when the first fragment was emitted.
    delivered_at_first: u64,
    delivered_time_at_first: u64,
    /// Whether the sender had enough data in flight to measure bottleneck
    /// bandwidth (as opposed to an app-limited trickle).
    was_backlogged: bool,
    /// When a fragment of this instruction was last sent.
    sent_at: u64,
    fragments: Vec<Fragment>,
    /// Repair packets appended after the data fragments (when protected).
    repairs: Vec<Fragment>,
    repairs_sent: usize,
    /// Per-fragment delivery state (`states.len() == fragments.len()`).
    states: Vec<FragState>,
    /// Whether missing fragments of the current resend go out twice.
    resend_double: bool,
    /// Full resends after the base state was culled.
    resends: u32,
    /// A timeout sent only the last fragment, to learn what the receiver
    /// lacks (most timeouts are a lost ack or report, not lost data).
    probed: bool,
    /// The last fragment has gone out on its own (a probe, or to carry an
    /// ack), so its arrival no longer shows that the burst's tail arrived.
    last_sent_alone: bool,
    /// The last resend went out twice (see [`SenderCore::redundant`]).
    doubled: bool,
    /// Do not act on a report before this: the second copies of a doubled
    /// resend were still arriving when the receiver wrote it.
    hold_until: Option<u64>,
    /// Earliest time missing fragments from a report may be sent (reorder
    /// grace).
    resend_after: u64,
}

#[derive(Clone, Copy)]
struct DeliverySnap {
    first_sent: Option<u64>,
    delivered_at_first: u64,
    delivered_time_at_first: u64,
    last_sent: u64,
    was_backlogged: bool,
}

impl InFlight {
    fn delivery_snap(&self) -> DeliverySnap {
        DeliverySnap {
            first_sent: self.first_sent,
            delivered_at_first: self.delivered_at_first,
            delivered_time_at_first: self.delivered_time_at_first,
            last_sent: self.sent_at,
            was_backlogged: self.was_backlogged,
        }
    }

    fn has_queued(&self) -> bool {
        self.states.contains(&FragState::Queued) || self.repairs_sent < self.repairs.len()
    }

    fn has_missing(&self) -> bool {
        self.states.contains(&FragState::Missing)
    }

    fn in_flight_count(&self) -> usize {
        self.states
            .iter()
            .filter(|s| matches!(s, FragState::InFlight { .. }))
            .count()
    }

    fn unconfirmed_count(&self) -> usize {
        self.states
            .iter()
            .filter(|s| !matches!(s, FragState::Received))
            .count()
    }

    fn pending_count(&self) -> usize {
        self.states
            .iter()
            .filter(|s| matches!(s, FragState::Queued | FragState::Missing))
            .count()
            + self.repairs.len().saturating_sub(self.repairs_sent)
    }
}

const CULLED_BASE_RESENDS: u32 = 3;
/// Maximum pipelined multi-fragment instructions in flight at once.
const MAX_IN_FLIGHT: usize = 4;
/// Initial congestion window for multi-fragment transfers (packets).
const CWND_INIT: f64 = 16.0;
const CWND_MIN: f64 = 4.0;
const CWND_MAX: f64 = 1024.0;
/// Maximum paced fragments emitted in one tick.
const PACE_BURST_MAX: usize = 4;
/// An instruction of at most this many bytes is sent twice on a lossy
/// link.
const SMALL_INSTRUCTION: usize = 200;
/// Instructions kept for a state still arriving, at most.
const WAITING_MAX: usize = 64;
/// Datagrams remembered for [`SenderCore::on_loss`].
const SENT_LOG: usize = 256;

/// How long one sign of random loss keeps repair packets behind large
/// updates.
const LOSSY_HOLD: u64 = 30_000;
/// Updates of more fragments than this get no repair packets: among that
/// many groups one is likely to lose more than its packets restore, and
/// then the round trip for a report is owed anyway.
const PROTECTED_MAX_FRAGMENTS: usize = 16;

/// Acks on the wire leave room for a flag bit: the shutdown number
/// (`u64::MAX`) is sent as 0 and everything else as `n + 1` (state numbers
/// never come near 2^62).
const fn encode_ack(n: u64) -> u64 {
    if n == SHUTDOWN_NUM {
        0
    } else {
        (n + 1) & (u64::MAX >> 2)
    }
}

const fn decode_ack(v: u64) -> u64 {
    if v == 0 { SHUTDOWN_NUM } else { v - 1 }
}

/// How long the receiver waits before reporting gaps (so that a burst of
/// fragments has finished arriving).
const REPORT_DELAY: u64 = 5;
/// Longest wait for the second copy of a doubled send before a report of
/// what the first copy lost is acted on.
const DOUBLED_HOLD_MAX: u64 = 250;

/// Non-generic transport sender state: pacing, fragmentation, congestion
/// control, and loss tracking. Kept separate from [`Sender<S>`] so client
/// and server instantiations share one copy of the machine code.
struct SenderCore {
    fragmenter: Fragmenter,
    in_flight: VecDeque<InFlight>,
    /// Congestion window (packets) for multi-fragment instructions.
    cwnd: f64,
    ssthresh: f64,
    last_cc_cut: Option<u64>,
    /// Until this time (ms), pace below `max_bw` to drain queues.
    drain_until: u64,
    /// BBR-style probe cycle: every 6 min_rtt intervals, pace at 1.25x for
    /// 1 min_rtt (probe), then 0.80x for 1 min_rtt (drain), else 1.0x.
    probe_at: u64,
    /// Cumulative multi-fragment packets confirmed delivered, and when.
    delivered: u64,
    delivered_time: u64,
    /// Windowed maximum delivery rate (packets / ms) over the last 5–10 s.
    bw_cur: f64,
    bw_prev: f64,
    bw_at: u64,
    /// Earliest time (ms) the next paced fragment may be emitted.
    next_pace: u64,
    /// Fractional millisecond remainder for pacing intervals.
    pace_carry: f64,
    next_ack_time: u64,
    next_send_time: Option<u64>,
    /// Neither a small follow-up nor a pipelined send could go out. The
    /// frame deadline alone cannot make this update sendable again.
    update_blocked: bool,
    mindelay_clock: Option<u64>,
    send_mindelay: u64,
    pending_data_ack: bool,
    ack_num: u64,
    last_heard: u64,
    shutdown_in_progress: bool,
    shutdown_tries: u32,
    shutdown_start: u64,
    /// Last ack number we put on the wire.
    last_ack_sent: u64,
    /// Heartbeat interval when there is nothing to send.
    ack_interval: u64,
    /// Gaps in the instruction we are receiving, reported to the peer.
    report: Option<Report>,
    /// An instruction arrived that builds on a state we do not hold: tell
    /// the peer in the next datagram.
    no_base: bool,
    /// When the peer last said that of ours and we started over, and how
    /// often it has.
    last_restart: Option<u64>,
    restarts: u64,
    /// The next frame carries input or answers it
    /// ([`Transport::expedite`]).
    expedite: bool,
    /// The next send is channel stream data: skip the screen frame
    /// interval and send delay (governed by `cwnd` and pacing instead).
    stream_urgent: bool,
    /// The instruction being sent has an empty diff: an ack, a heartbeat.
    ack_only: bool,
    /// The instruction being sent carries nothing that was not sent
    /// before.
    again: bool,
    /// The datagrams sent lately: sequence number, timestamp (ms), and
    /// whether it belonged to a multi-fragment instruction.
    sent_log: VecDeque<(u64, u64, bool)>,
    /// The link is taken to lose datagrams at random (not from our own
    /// bursts overflowing a queue) until this time: see
    /// [`SenderCore::redundant`].
    lossy_until: u64,
}

impl SenderCore {
    fn new(now: u64) -> Self {
        Self {
            fragmenter: Fragmenter::default(),
            in_flight: VecDeque::new(),
            cwnd: CWND_INIT,
            ssthresh: CWND_MAX,
            last_cc_cut: None,
            drain_until: 0,
            probe_at: now,
            delivered: 0,
            delivered_time: now,
            bw_cur: 0.0,
            bw_prev: 0.0,
            bw_at: now,
            next_pace: now,
            pace_carry: 0.0,
            next_ack_time: now,
            next_send_time: Some(now),
            update_blocked: false,
            mindelay_clock: None,
            send_mindelay: 8,
            pending_data_ack: false,
            ack_num: 0,
            last_heard: 0,
            shutdown_in_progress: false,
            shutdown_tries: 0,
            shutdown_start: 0,
            last_ack_sent: 0,
            ack_interval: ACK_INTERVAL,
            report: None,
            no_base: false,
            last_restart: None,
            restarts: 0,
            expedite: false,
            stream_urgent: false,
            ack_only: false,
            again: false,
            sent_log: VecDeque::new(),
            lossy_until: 0,
        }
    }

    fn send_interval(conn: &Connection) -> u64 {
        // Until a round trip is measured, do not throttle frames on the
        // 1 s placeholder SRTT (mosh does: the first screen of a session
        // waits 250 ms for no reason). Retransmission timing stays
        // conservative (RTO).
        if !conn.has_rtt() {
            return SEND_INTERVAL_MIN;
        }
        // SRTT is a small positive number; truncation is fine.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let i = (conn.srtt() / 2.0).ceil() as u64;
        i.clamp(SEND_INTERVAL_MIN, SEND_INTERVAL_MAX)
    }

    /// Time after a send before a gap report is believed (fragments may
    /// still be in flight or reordered).
    fn reorder_grace(conn: &Connection) -> u64 {
        // SRTT is small and positive; truncation is fine.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let half = (conn.srtt() / 2.0) as u64;
        half.max(5)
    }

    /// Whether a send of `fragments` fragments should carry more than
    /// itself: repair packets behind an update ([`super::parity`]), a
    /// second copy of fragments sent again.
    ///
    /// On a link that drops datagrams at random, an update of several
    /// fragments rarely arrives whole (six fragments at 10% loss: about
    /// half the time), and every gap costs a round trip to report and
    /// fill. Repair packets fill nearly all gaps with no round trip, for
    /// bytes that are only spent while the link is known to be lossy: a
    /// report showed a gap between fragments that arrived within the last
    /// [`LOSSY_HOLD`] ms. Never while the path signals congestion, where
    /// more datagrams are the wrong answer.
    fn redundant(&self, fragments: usize, now: u64, conn: &Connection) -> bool {
        let queue_congested = fragments > 1
            && self
                .last_cc_cut
                .is_some_and(|t| now.saturating_sub(t) < super::connection::CONGESTION_MEMORY);
        fragments <= PROTECTED_MAX_FRAGMENTS
            && now < self.lossy_until
            && !conn.congested(now)
            && !queue_congested
    }

    fn total_in_flight_pkts(&self) -> usize {
        self.in_flight.iter().map(InFlight::in_flight_count).sum()
    }

    fn total_unconfirmed_pkts(&self) -> usize {
        self.in_flight.iter().map(InFlight::unconfirmed_count).sum()
    }

    fn total_pending_pkts(&self) -> usize {
        self.in_flight.iter().map(InFlight::pending_count).sum()
    }

    fn max_bw(&self) -> Option<f64> {
        let bw = self.bw_cur.max(self.bw_prev);
        (bw > 0.0).then_some(bw)
    }

    fn on_delivered(&mut self, pkts: usize, snap: DeliverySnap, now: u64, conn: &Connection) {
        if pkts == 0 {
            return;
        }
        self.delivered += pkts as u64;
        self.delivered_time = now;

        if let Some(t0) = snap.first_sent {
            let d_deliv = self.delivered.saturating_sub(snap.delivered_at_first);
            let send_elapsed = snap.last_sent.saturating_sub(t0);
            let ack_elapsed = now.saturating_sub(snap.delivered_time_at_first);
            let interval = send_elapsed.max(ack_elapsed);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let min_interval = ((conn.min_rtt() / 2.0) as u64).max(20);
            if d_deliv >= 4
                && interval >= min_interval
                && (snap.was_backlogged || self.max_bw().is_some())
            {
                let sample = d_deliv as f64 / interval as f64;
                if now.saturating_sub(self.bw_at) >= 5_000 {
                    self.bw_prev = self.bw_cur;
                    self.bw_cur = if snap.was_backlogged { sample } else { 0.0 };
                    self.bw_at = now;
                } else if snap.was_backlogged || sample > self.bw_cur {
                    self.bw_cur = self.bw_cur.max(sample);
                }
            }
        }

        let n = pkts as f64;
        if self.cwnd < self.ssthresh {
            self.cwnd = (self.cwnd + n).min(CWND_MAX);
        } else {
            self.cwnd = (self.cwnd + n / self.cwnd).min(CWND_MAX);
        }
    }

    fn on_congestion(&mut self, now: u64, conn: &Connection) {
        let min_rtt = conn.min_rtt().max(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cooldown = (min_rtt as u64).max(20);
        if self.last_cc_cut.is_some_and(|t| now < t + cooldown) {
            return;
        }
        self.last_cc_cut = Some(now);
        self.drain_until = now + cooldown;
        self.probe_at = now + cooldown * 2;
        let floor = self.max_bw().map_or(CWND_MIN, |bw| {
            (bw * min_rtt * 2.0).clamp(CWND_MIN, CWND_MAX)
        });
        self.cwnd = (self.cwnd * 0.7).max(floor).clamp(CWND_MIN, CWND_MAX);
        self.ssthresh = self.cwnd;
    }

    /// Approximate bytes of channel data the transport can take right now
    /// without building a single oversized instruction or outrunning `cwnd`.
    fn stream_budget(&self, conn: &Connection) -> usize {
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return 0;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cwnd_pkts = self.cwnd.ceil() as usize;
        let used = self.total_unconfirmed_pkts();
        let room = cwnd_pkts.saturating_sub(used);
        if room == 0 || (!self.in_flight.is_empty() && room < 4) {
            return 0;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let chunk_pkts = (self.cwnd / 2.0).clamp(14.0, 256.0) as usize;
        let max_data = conn
            .payload_budget()
            .saturating_sub(Fragment::MAX_HEADER + 10);
        room.min(chunk_pkts) * max_data.max(1)
    }

    /// Whether any `InFlight` has fragments queued or missing that can be
    /// emitted (now or at a future time), returning the earliest wake time.
    fn next_in_flight_work(&self, now: u64, conn: &Connection) -> Option<u64> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cwnd_pkts = self.cwnd.ceil() as usize;
        let in_flight_pkts = self.total_in_flight_pkts();
        let pacing = self.pacing_interval_ms(now, conn).is_some();
        let mut earliest: Option<u64> = None;
        for (idx, inf) in self.in_flight.iter().enumerate() {
            if idx > 0 && in_flight_pkts >= cwnd_pkts {
                break;
            }
            let ready_at = if inf.has_missing() {
                Some(inf.resend_after.max(inf.hold_until.unwrap_or(0)))
            } else if inf.has_queued() {
                Some(now)
            } else {
                None
            };
            if let Some(mut t) = ready_at {
                if pacing {
                    t = t.max(self.next_pace);
                }
                earliest = Some(earliest.map_or(t, |e| e.min(t)));
            }
        }
        earliest
    }

    fn pacing_interval_ms(&self, now: u64, conn: &Connection) -> Option<f64> {
        if !conn.has_rtt() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cwnd_pkts = self.cwnd.ceil() as usize;
        if self.ssthresh >= CWND_MAX && self.total_pending_pkts() <= cwnd_pkts {
            return None;
        }
        let min_rtt = conn.min_rtt().max(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rtt_ms = (min_rtt as u64).max(20);
        let gain = if now < self.drain_until {
            0.80
        } else {
            let phase = (now.saturating_sub(self.probe_at) / rtt_ms) % 6;
            match phase {
                0 => 1.25,
                1 => 0.80,
                _ => 1.0,
            }
        };
        let cwnd_rate = self.cwnd.max(CWND_MIN) / min_rtt;
        let rate = match self.max_bw() {
            Some(bw) => (bw * gain).clamp(CWND_MIN / conn.srtt().max(1.0), cwnd_rate * 1.25),
            None => cwnd_rate,
        };
        let ms = 1.0 / rate.max(1e-6);
        (ms >= 0.5).then_some(ms)
    }

    fn ack_in_flight_through(&mut self, acked_num: u64, now: u64, conn: &Connection) {
        while self
            .in_flight
            .front()
            .is_some_and(|inf| acked_num >= inf.new_num)
        {
            if let Some(done) = self.in_flight.pop_front() {
                self.on_delivered(done.unconfirmed_count(), done.delivery_snap(), now, conn);
            }
        }
    }

    fn update_timers(
        &mut self,
        now: u64,
        conn: &Connection,
        diff_from_back: bool,
        diff_from_assumed: bool,
        diff_from_acked: bool,
        back_ts: u64,
    ) {
        if self.pending_data_ack && self.next_ack_time > now + ACK_DELAY {
            self.next_ack_time = now + ACK_DELAY;
        }

        let heard_recently = self.last_heard + ACTIVE_RETRY_TIMEOUT > now;
        let interval = Self::send_interval(conn);
        if diff_from_back {
            if self.stream_urgent {
                self.next_send_time = Some(now);
            } else {
                let clock = *self.mindelay_clock.get_or_insert(now);
                // The frame interval (half a round trip) keeps a busy screen
                // from sending more frames than are of use. A frame that
                // carries input, or answers it, does not wait it out: on an
                // 80 ms link that was up to 40 ms on a keystroke's echo,
                // whenever another frame happened to go just before.
                let pace = if self.expedite {
                    interval.min(SEND_INTERVAL_MIN)
                } else {
                    interval
                };
                self.next_send_time = Some((clock + self.send_mindelay).max(back_ts + pace));
            }
        } else if diff_from_assumed && heard_recently {
            let mut t = back_ts + interval;
            if let Some(clock) = self.mindelay_clock {
                t = t.max(clock + self.send_mindelay);
            }
            self.next_send_time = Some(t);
        } else if diff_from_acked && heard_recently {
            self.next_send_time = Some(back_ts + conn.rto() + ACK_DELAY);
        } else {
            self.next_send_time = None;
        }

        if let Some(inf) = self.in_flight.front() {
            let mut wake = self.next_in_flight_work(now, conn);
            if !inf.has_queued() && !inf.has_missing() {
                let timeout = inf.sent_at + conn.rto() + ACK_DELAY;
                wake = Some(wake.map_or(timeout, |w| w.min(timeout)));
            }
            // Keep pacing and recovery deadlines live, but don't poll on
            // an expired frame timer while waiting for window space.
            if diff_from_back
                && !self.update_blocked
                && let Some(t) = self.next_send_time
            {
                wake = Some(wake.map_or(t, |w| w.min(t)));
            }
            self.next_send_time = wake;
        }

        if self.shutdown_in_progress || self.ack_num == SHUTDOWN_NUM {
            self.next_ack_time = back_ts + interval;
        }
    }

    /// Emit queued or missing fragments of in-flight instructions, paced
    /// when congested or when more fragments wait than fit in `cwnd`.
    fn drain_in_flight(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) -> bool {
        let mut emitted = false;
        let pace_ms = self.pacing_interval_ms(now, conn);
        if let Some(ms) = pace_ms {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let slack = (ms * 2.0) as u64;
            if now > self.next_pace.saturating_add(slack) {
                self.next_pace = now;
                self.pace_carry = 0.0;
            }
            let mut sent_this_tick = 0usize;
            while sent_this_tick < PACE_BURST_MAX && now >= self.next_pace {
                let Some(frag) = self.pop_next_in_flight_frag(now) else {
                    break;
                };
                self.emit(&[frag], now, conn, out);
                emitted = true;
                sent_this_tick += 1;
                self.pace_carry += ms;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let step = self.pace_carry.floor() as u64;
                self.pace_carry -= step as f64;
                self.next_pace += step;
            }
        } else {
            // Uncongested / fast link: emit ready batches immediately.
            // Handle doubled missing-fragment resends on lossy links first
            // so all first copies precede all second copies.
            for idx in 0..self.in_flight.len() {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let cwnd_pkts = self.cwnd.ceil() as usize;
                if idx > 0 && self.total_in_flight_pkts() >= cwnd_pkts {
                    break;
                }
                let ready_missing = {
                    let inf = &self.in_flight[idx];
                    inf.has_missing() && now >= inf.resend_after.max(inf.hold_until.unwrap_or(0))
                };
                if ready_missing {
                    let n_miss = self.in_flight[idx]
                        .states
                        .iter()
                        .filter(|s| matches!(s, FragState::Missing))
                        .count();
                    let want_double =
                        self.in_flight[idx].resend_double && self.redundant(n_miss, now, conn);
                    let mut batch = Vec::new();
                    let doubled = {
                        let inf = &mut self.in_flight[idx];
                        for (i, st) in inf.states.iter_mut().enumerate() {
                            if *st == FragState::Missing {
                                *st = FragState::InFlight { at: now };
                                batch.push(inf.fragments[i].clone());
                            }
                        }
                        inf.sent_at = now;
                        inf.probed = false;
                        inf.doubled = want_double;
                        inf.hold_until = None;
                        inf.resend_double = false;
                        want_double
                    };
                    if !batch.is_empty() {
                        self.emit(&batch, now, conn, out);
                        if doubled {
                            self.emit(&batch, now, conn, out);
                        }
                        emitted = true;
                    }
                }
            }
            while let Some(frag) = self.pop_next_in_flight_frag(now) {
                self.emit(&[frag], now, conn, out);
                emitted = true;
            }
        }
        if emitted {
            self.next_ack_time = now + self.ack_interval;
            self.mindelay_clock = None;
        }
        emitted
    }

    fn pop_next_in_flight_frag(&mut self, now: u64) -> Option<Fragment> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cwnd_pkts = self.cwnd.ceil() as usize;
        let in_flight_pkts = self.total_in_flight_pkts();
        let backlogged = self.total_unconfirmed_pkts() * 4 >= cwnd_pkts * 3;
        if in_flight_pkts == 0 {
            self.delivered_time = now;
        }
        let delivered = self.delivered;
        let delivered_time = self.delivered_time;
        for (idx, inf) in self.in_flight.iter_mut().enumerate() {
            if idx > 0 && in_flight_pkts >= cwnd_pkts {
                break;
            }
            if inf.has_missing()
                && now >= inf.resend_after.max(inf.hold_until.unwrap_or(0))
                && let Some((i, st)) = inf
                    .states
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| **s == FragState::Missing)
            {
                *st = FragState::InFlight { at: now };
                inf.sent_at = now;
                inf.probed = false;
                inf.doubled = false;
                inf.hold_until = None;
                return Some(inf.fragments[i].clone());
            }
            if let Some((i, st)) = inf
                .states
                .iter_mut()
                .enumerate()
                .find(|(_, s)| **s == FragState::Queued)
            {
                if inf.first_sent.is_none() {
                    inf.first_sent = Some(now);
                    inf.delivered_at_first = delivered;
                    inf.delivered_time_at_first = delivered_time;
                    inf.was_backlogged = backlogged;
                }
                *st = FragState::InFlight { at: now };
                inf.sent_at = now;
                return Some(inf.fragments[i].clone());
            }
            if inf.repairs_sent < inf.repairs.len() {
                let r = inf.repairs[inf.repairs_sent].clone();
                inf.repairs_sent += 1;
                inf.sent_at = now;
                return Some(r);
            }
        }
        None
    }

    /// Handle an in-flight timeout (probe or full resend). Returns `true`
    /// if handled in place, or `false` if `in_flight` was cleared so the
    /// caller should reset `assumed = 0` and start over.
    fn handle_in_flight_timeout(
        &mut self,
        now: u64,
        acked_num: u64,
        conn: &mut Connection,
        out: &mut Vec<Vec<u8>>,
    ) -> bool {
        let keep = self
            .in_flight
            .front()
            .is_some_and(|inf| inf.old_num == acked_num || inf.resends < CULLED_BASE_RESENDS);
        if !keep {
            self.in_flight.clear();
            return false;
        }
        let probe = self.in_flight.front().is_some_and(|inf| !inf.probed);
        if probe {
            let last = self
                .in_flight
                .front()
                .and_then(|inf| inf.fragments.last().cloned());
            if let Some(f) = self.in_flight.front_mut() {
                f.sent_at = now;
                f.probed = true;
                f.last_sent_alone = true;
                f.doubled = false;
                f.hold_until = None;
            }
            if let Some(last) = last {
                self.emit(&[last], now, conn, out);
            }
        } else {
            if let Some(f) = self.in_flight.front_mut() {
                for st in &mut f.states {
                    if *st != FragState::Received {
                        *st = FragState::Missing;
                    }
                }
                f.sent_at = now;
                f.probed = false;
                f.doubled = false;
                f.resend_double = false;
                f.hold_until = None;
                f.resend_after = now;
                if f.old_num != acked_num {
                    f.resends += 1;
                }
            }
            self.on_congestion(now, conn);
            self.drain_in_flight(now, conn, out);
        }
        self.next_ack_time = now + self.ack_interval;
        self.next_send_time = None;
        self.mindelay_clock = None;
        true
    }

    fn send_in_flight_ack(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) {
        // Acks ride on instructions: repeat the last fragment.
        let last = self
            .in_flight
            .front()
            .and_then(|inf| inf.fragments.last().cloned());
        if let Some(last) = last {
            self.emit(&[last], now, conn, out);
        }
        if let Some(f) = self.in_flight.front_mut() {
            f.last_sent_alone = true;
        }
        self.next_ack_time = now + self.ack_interval;
    }

    #[allow(clippy::too_many_arguments)]
    fn send_in_fragments(
        &mut self,
        diff: Vec<u8>,
        old_num: u64,
        new_num: u64,
        throwaway_num: u64,
        now: u64,
        conn: &mut Connection,
        out: &mut Vec<Vec<u8>>,
    ) {
        self.ack_only = diff.is_empty();
        let inst = Instruction {
            old_num,
            new_num,
            throwaway_num,
            diff,
        };
        if new_num == SHUTDOWN_NUM {
            self.shutdown_tries += 1;
        }
        let max_data = conn
            .payload_budget()
            .saturating_sub(Fragment::MAX_HEADER + 10);
        let frags = self.fragmenter.fragment(&inst, max_data);

        let multi = frags.len() > 1 && new_num != SHUTDOWN_NUM;
        if multi {
            let (data_frags, repairs) = if self.redundant(frags.len(), now, conn) {
                let mut all = Fragmenter::with_repairs(&frags);
                let repairs = all.split_off(frags.len());
                (all, repairs)
            } else {
                (frags, Vec::new())
            };
            let n = data_frags.len();
            self.in_flight.push_back(InFlight {
                old_num,
                new_num,
                first_sent: None,
                delivered_at_first: 0,
                delivered_time_at_first: 0,
                was_backlogged: false,
                sent_at: now,
                fragments: data_frags,
                repairs,
                repairs_sent: 0,
                states: vec![FragState::Queued; n],
                resend_double: false,
                resends: 0,
                probed: false,
                last_sent_alone: false,
                doubled: false,
                hold_until: None,
                resend_after: now,
            });
            self.drain_in_flight(now, conn, out);
        } else {
            self.emit(&frags, now, conn, out);
        }
        self.pending_data_ack = false;
    }

    fn emit(
        &mut self,
        frags: &[Fragment],
        now: u64,
        conn: &mut Connection,
        out: &mut Vec<Vec<u8>>,
    ) {
        for f in frags {
            let mut w = Writer::with_capacity(f.data.len() + 32);
            // The ack, and a flag for a fragment report after it.
            w.varint((encode_ack(self.ack_num) << 1) | u64::from(self.report.is_some()));
            if let Some(r) = &self.report {
                r.write(&mut w);
            }
            f.write(
                &mut w,
                if self.no_base { FLAG_NO_BASE } else { 0 },
                conn.take_loss_note(),
            );
            self.no_base = false;
            let payload = w.finish();
            // On a lossy link a small instruction that carries input or
            // answers it (a keystroke, its echo), an ack, and anything
            // sent again for want of an ack go out twice: losing one
            // stalls typing for a retransmission timeout, and a second
            // copy costs a few dozen bytes. Not a frame of a screen that
            // keeps changing: the next frame makes a lost one good.
            let copies = if frags.len() == 1
                && f.total == 1
                && f.data.len() <= SMALL_INSTRUCTION
                && (self.expedite || self.ack_only || self.again)
                && self.redundant(1, now, conn)
            {
                2
            } else {
                1
            };
            let from_large = f.total > 1;
            for _ in 0..copies {
                if self.sent_log.len() == SENT_LOG {
                    self.sent_log.pop_front();
                }
                self.sent_log.push_back((conn.next_seq(), now, from_large));
                out.push(conn.seal(&payload, now));
            }
        }
        self.last_ack_sent = self.ack_num;
        self.pending_data_ack = false;
    }

    /// The peer found `count` datagrams missing from our sequence,
    /// starting at the one whose number ends in `first`. Whether that is
    /// the link losing datagrams at random depends on what they were:
    ///
    /// * a datagram sent on its own (a keystroke, an echo, a heartbeat):
    ///   yes, no queue overflows from one small datagram;
    /// * datagrams from inside a burst, with a later one of the same burst
    ///   arrived: yes, a full queue drops the end of a burst, not the
    ///   middle;
    /// * the end of a burst, or datagrams sent at different times (an
    ///   outage): no.
    ///
    /// So the link is known to be lossy from ordinary traffic, before a
    /// large update loses anything, and stays known while it lasts.
    fn on_loss(&mut self, first: u16, count: u8, now: u64) {
        // The low 16 bits are what was sent.
        #[allow(clippy::cast_possible_truncation)]
        let Some(&(first, at, from_large)) = self
            .sent_log
            .iter()
            .rev()
            .find(|(seq, _, _)| *seq as u16 == first)
        else {
            return;
        };
        let end = first + u64::from(count);
        let mut burst = 0;
        let mut lost_together = 0;
        let mut later = false;
        for &(seq, sent, _) in &self.sent_log {
            if sent == at {
                burst += 1;
                later |= seq >= end;
            }
            if (first..end).contains(&seq) && sent == at {
                lost_together += 1;
            }
        }
        if lost_together == u64::from(count) && ((!from_large && burst == 1) || later) {
            self.lossy_until = now + LOSSY_HOLD;
        }
    }

    fn on_report(&mut self, report: &Report, now: u64, conn: &Connection) {
        let Some(inf) = self.in_flight.iter_mut().find(|inf| {
            inf.fragments.first().is_some_and(|f| f.id == report.id)
                && report.have.len() == inf.fragments.len()
        }) else {
            return;
        };
        let random_loss = report.shows_random_loss()
            || (!inf.last_sent_alone
                && report.have.last() == Some(&true)
                && report.missing().next().is_some());
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let srtt = conn.srtt() as u64;
        let grace = Self::reorder_grace(conn);
        let mut newly_received = 0usize;
        let mut newly_lost = 0usize;
        let all_sent = !inf.has_queued();
        let min_age = if all_sent { 0 } else { (srtt / 2).max(10) };
        for (i, &got) in report.have.iter().enumerate() {
            if got {
                if inf.states[i] != FragState::Received {
                    inf.states[i] = FragState::Received;
                    newly_received += 1;
                }
            } else if let FragState::InFlight { at } = inf.states[i]
                && now.saturating_sub(at) >= min_age
            {
                inf.states[i] = FragState::Missing;
                newly_lost += 1;
            }
        }
        if inf.doubled && inf.hold_until.is_none() {
            let copy_time = now
                .saturating_sub(inf.sent_at + srtt + REPORT_DELAY)
                .min(DOUBLED_HOLD_MAX);
            inf.hold_until = Some(now + copy_time + 2 * REPORT_DELAY);
        }
        if newly_lost > 0 {
            inf.resend_after = inf.sent_at + grace;
            inf.resend_double = true;
        }
        let snap = inf.delivery_snap();
        if random_loss {
            self.lossy_until = now + LOSSY_HOLD;
        }
        self.on_delivered(newly_received, snap, now, conn);
        if newly_lost >= 2 && !report.shows_random_loss() {
            self.on_congestion(now, conn);
        }
    }

    /// Returns `true` if `in_flight` was cleared and `Sender::sent`
    /// timestamps should be reset.
    fn restart_from_acked(&mut self, now: u64, acked_num: u64, conn: &Connection) -> bool {
        // One instruction lost can have several others arrive after it.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let settle = ((conn.srtt() / 2.0) as u64).max(10);
        if self.last_restart.is_some_and(|t| now < t + settle) {
            return false;
        }
        self.last_restart = Some(now);
        self.restarts += 1;
        // If our head in-flight instruction builds on the acknowledged
        // state, a peer lacking a base for a later pipelined instruction
        // simply means the head instruction was lost whole (e.g. a fade):
        // resend just the head instruction and keep what follows.
        if let Some(front) = self.in_flight.front_mut()
            && front.old_num <= acked_num
        {
            if !front.has_queued() {
                for st in &mut front.states {
                    if *st != FragState::Received {
                        *st = FragState::Missing;
                    }
                }
                front.sent_at = now;
                front.probed = false;
                front.doubled = false;
                front.resend_double = false;
                front.hold_until = None;
                front.resend_after = now;
            }
            return false;
        }
        self.in_flight.clear();
        true
    }

    /// Whether `diff`, from `old_num` to `new_num`, takes more than one
    /// datagram.
    fn is_large(
        &mut self,
        diff: &[u8],
        old_num: u64,
        new_num: u64,
        throwaway_num: u64,
        conn: &Connection,
    ) -> bool {
        let max_data = conn
            .payload_budget()
            .saturating_sub(Fragment::MAX_HEADER + 10);
        // Compression only shrinks it.
        if diff.len() + 16 <= max_data {
            return false;
        }
        // The instruction as it will be sent if it is not: the encoding
        // is kept for that.
        let inst = Instruction {
            old_num,
            new_num,
            throwaway_num,
            diff: diff.to_vec(),
        };
        self.fragmenter.encoded_len(&inst) > max_data
    }

    fn schedule_reack(&mut self, now: u64) {
        self.next_ack_time = self.next_ack_time.min(now + ACK_DELAY);
    }
}

pub struct Sender<S: SyncState> {
    core: SenderCore,
    current: S,
    sent: VecDeque<Timestamped<S>>,
    assumed: usize,
}

impl<S: SyncState> Sender<S> {
    fn new(initial: S, now: u64) -> Self {
        let mut sent = VecDeque::new();
        let mut base = initial.clone();
        base.subtract(&initial);
        sent.push_back(Timestamped {
            timestamp: now,
            num: 0,
            state: base,
        });
        Self {
            core: SenderCore::new(now),
            current: initial,
            sent,
            assumed: 0,
        }
    }

    fn back(&self) -> &Timestamped<S> {
        // `sent` is never empty: it always holds the acknowledged state.
        &self.sent[self.sent.len() - 1]
    }

    fn update_assumed_receiver_state(&mut self, now: u64, conn: &Connection) {
        // Start from what is known, and give the benefit of the doubt to
        // unacknowledged states sent recently enough.
        // A large (multi-fragment) state is never assumed delivered: losing
        // any one fragment loses it, and nothing should be built on it
        // until it is acknowledged.
        self.assumed = 0;
        for (i, s) in self.sent.iter().enumerate().skip(1) {
            if self.core.in_flight.iter().any(|f| f.new_num == s.num) {
                return;
            }
            if now.saturating_sub(s.timestamp) < conn.rto() + ACK_DELAY {
                self.assumed = i;
            } else {
                return;
            }
        }
    }

    // Sent snapshots are already trimmed to the previous ack. Only an
    // advancing ack can change their common prefix; don't clone the whole
    // acknowledged terminal on every wait_time and tick.
    fn rationalize_states(&mut self) {
        let known = self.sent[0].state.clone();
        for s in &mut self.sent {
            s.state.subtract(&known);
        }
    }

    fn calculate_timers(&mut self, now: u64, conn: &Connection) {
        self.update_assumed_receiver_state(now, conn);
        // The caller can replace current with an untrimmed snapshot.
        self.current.subtract(&self.sent[0].state);
        self.core.ack_in_flight_through(self.sent[0].num, now, conn);
        self.core
            .in_flight
            .retain(|inf| self.sent.iter().any(|s| s.num == inf.new_num));

        let diff_from_back = !self.current.same_as(&self.back().state);
        let diff_from_assumed =
            !diff_from_back && !self.current.same_as(&self.sent[self.assumed].state);
        let diff_from_acked =
            !diff_from_back && !diff_from_assumed && !self.current.same_as(&self.sent[0].state);
        let back_ts = self.back().timestamp;
        self.core.update_timers(
            now,
            conn,
            diff_from_back,
            diff_from_assumed,
            diff_from_acked,
            back_ts,
        );
    }

    fn wait_time(&mut self, now: u64, conn: &Connection) -> Option<u64> {
        self.calculate_timers(now, conn);
        conn.remote_addr()?;
        let wake = self
            .core
            .next_send_time
            .map_or(self.core.next_ack_time, |s| s.min(self.core.next_ack_time));
        Some(wake.saturating_sub(now))
    }

    fn add_sent_state(&mut self, timestamp: u64, num: u64) {
        self.sent.push_back(Timestamped {
            timestamp,
            num,
            state: self.current.clone(),
        });
        if self.sent.len() > MAX_SENT_STATES {
            // Erase from the middle of the queue, keeping the acked state,
            // the most recent ones, and any state referenced in flight.
            let target = self.sent.len() - 16;
            if let Some(idx) = (1..self.sent.len() - 1)
                .filter(|&i| {
                    let num = self.sent[i].num;
                    !self
                        .core
                        .in_flight
                        .iter()
                        .any(|f| f.old_num == num || f.new_num == num)
                })
                .min_by_key(|&i| i.abs_diff(target))
            {
                self.sent.remove(idx);
            }
        }
    }

    fn tick(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) {
        self.calculate_timers(now, conn);
        if conn.remote_addr().is_none() {
            return;
        }
        let send_due = self.core.next_send_time.is_some_and(|t| now >= t);
        let ack_due = now >= self.core.next_ack_time;
        if !send_due && !ack_due {
            return;
        }

        // One or more large diffs are in flight: drain paced/missing
        // fragments, pipeline another large diff if `cwnd` allows, or send
        // small updates behind them.
        if !self.core.in_flight.is_empty() && !self.core.shutdown_in_progress {
            let mut emitted = self.core.drain_in_flight(now, conn, out);

            let timed_out = self.core.in_flight.front().is_some_and(|inf| {
                !inf.has_queued()
                    && !inf.has_missing()
                    && now >= inf.sent_at + conn.rto() + ACK_DELAY
            });
            if timed_out {
                if self
                    .core
                    .handle_in_flight_timeout(now, self.sent[0].num, conn, out)
                {
                    return;
                }
                // Its base was never acknowledged: start over from the acked
                // state.
                self.assumed = 0;
            } else {
                if send_due && !self.current.same_as(&self.back().state) {
                    // Fragment work also gets us here, e.g. when the first
                    // paced fragment finally lets a small update follow it.
                    let sent =
                        self.send_behind(now, conn, out) || self.send_pipeline(now, conn, out);
                    self.core.update_blocked = !sent;
                    emitted |= sent;
                }
                if !emitted && ack_due {
                    self.core.send_in_flight_ack(now, conn, out);
                }
                return;
            }
        }

        let mut diff = self.current.diff_from(&self.sent[self.assumed].state);
        // On a lossy link a frame that carries input or answers it stands
        // on its own: built on a state only assumed delivered (a frame
        // that went out once, where this one goes twice), it would be
        // lost with that one.
        let alone = self.core.expedite && self.core.redundant(1, now, conn);
        self.attempt_prospective_resend_optimization(&mut diff, alone);
        // Nothing new to say: this is what was sent before, again,
        // because no ack came for it.
        self.core.again = self.current.same_as(&self.back().state);
        // A large update builds on what the receiver is known to hold,
        // never on a state only assumed delivered: if that one was lost,
        // every fragment of this one would be for nothing.
        if self.assumed != 0
            && self.core.is_large(
                &diff,
                self.sent[self.assumed].num,
                self.next_num(),
                self.sent[0].num,
                conn,
            )
        {
            self.assumed = 0;
            diff = self.current.diff_from(&self.sent[0].state);
        }

        if diff.is_empty() {
            if ack_due {
                self.send_empty_ack(now, conn, out);
                self.core.mindelay_clock = None;
            }
            if send_due {
                self.core.expedite = false;
                self.core.stream_urgent = false;
                self.core.next_send_time = None;
                self.core.mindelay_clock = None;
                // Contents are identical even if `same_as` could not tell;
                // adopt the current state so timers settle.
                if let Some(b) = self.sent.back_mut() {
                    b.state = self.current.clone();
                }
            }
        } else {
            self.send_to_receiver(diff, now, conn, out);
            self.core.expedite = false;
            self.core.stream_urgent = false;
            self.core.mindelay_clock = None;
        }
    }

    fn attempt_prospective_resend_optimization(&mut self, proposed: &mut Vec<u8>, alone: bool) {
        if self.assumed == 0 {
            return;
        }
        let resend = self.current.diff_from(&self.sent[0].state);
        // Resend from the known state if that is no bigger, or bigger by at
        // most 100 bytes while still under 1000 bytes; or, under 1000
        // bytes, whenever the frame should stand `alone`.
        if resend.len() <= proposed.len()
            || (resend.len() < 1000 && (alone || resend.len() - proposed.len() < 100))
        {
            self.assumed = 0;
            *proposed = resend;
        }
    }

    fn send_empty_ack(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) {
        let new_num = if self.core.shutdown_in_progress {
            SHUTDOWN_NUM
        } else {
            self.back().num + 1
        };
        let old_num = self.sent[self.assumed].num;
        self.add_sent_state(now, new_num);
        self.core.send_in_fragments(
            Vec::new(),
            old_num,
            new_num,
            self.sent[0].num,
            now,
            conn,
            out,
        );
        self.core.next_ack_time = now + self.core.ack_interval;
        self.core.next_send_time = None;
    }

    fn send_to_receiver(
        &mut self,
        diff: Vec<u8>,
        now: u64,
        conn: &mut Connection,
        out: &mut Vec<Vec<u8>>,
    ) {
        let new_num = self.next_num();
        let old_num = self.sent[self.assumed].num;
        if new_num == self.back().num {
            if let Some(b) = self.sent.back_mut() {
                b.timestamp = now;
            }
        } else {
            self.add_sent_state(now, new_num);
        }
        self.core
            .send_in_fragments(diff, old_num, new_num, self.sent[0].num, now, conn, out);
        self.assumed = self.sent.len() - 1;
        self.core.next_ack_time = now + self.core.ack_interval;
        self.core.next_send_time = None;
    }

    fn restart_from_acked(&mut self, now: u64, conn: &Connection) {
        if self.core.restart_from_acked(now, self.sent[0].num, conn) {
            self.assumed = 0;
            for s in self.sent.iter_mut().skip(1) {
                s.timestamp = 0;
            }
        }
    }

    /// Sends what has changed since the last state sent, if that fits a
    /// datagram, behind a large instruction still in flight; the
    /// receiver keeps it until the large one is whole.
    ///
    /// Everything used to wait for the large one's acknowledgment. For a
    /// screen that cost a frame or two. For a stream (a forwarded
    /// connection) it was a trap: what piled up during the wait made the
    /// next instruction large as well, and the stream went on in one
    /// batch per round trip for good, each piece late by up to a round
    /// trip and more.
    fn send_behind(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) -> bool {
        if self.core.in_flight.len() != 1 || self.core.in_flight[0].first_sent.is_none() {
            return false;
        }
        let last = self.sent.len() - 1;
        if self.current.same_as(&self.sent[last].state) {
            return false;
        }
        let diff = self.current.diff_from(&self.sent[last].state);
        if diff.is_empty() {
            return false;
        }
        self.assumed = last;
        if self.core.is_large(
            &diff,
            self.sent[last].num,
            self.next_num(),
            self.sent[0].num,
            conn,
        ) {
            return false;
        }
        self.send_to_receiver(diff, now, conn, out);
        self.core.expedite = false;
        self.core.stream_urgent = false;
        self.core.mindelay_clock = None;
        true
    }

    /// Pipelines a subsequent large instruction behind those already in
    /// flight when `cwnd` and the pipeline limit allow. Always builds on
    /// the previous in-flight instruction's state so no link in the chain
    /// can be silently lost.
    fn send_pipeline(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) -> bool {
        if self.core.in_flight.len() >= MAX_IN_FLIGHT {
            return false;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cwnd_pkts = self.core.cwnd.ceil() as usize;
        if self.core.total_unconfirmed_pkts() >= cwnd_pkts {
            return false;
        }
        let Some(prev_num) = self.core.in_flight.back().map(|f| f.new_num) else {
            return false;
        };
        let Some(base_idx) = self.sent.iter().position(|s| s.num == prev_num) else {
            return false;
        };
        let diff = self.current.diff_from(&self.sent[base_idx].state);
        if diff.is_empty() {
            return false;
        }
        self.assumed = base_idx;
        self.send_to_receiver(diff, now, conn, out);
        self.core.expedite = false;
        self.core.stream_urgent = false;
        self.core.mindelay_clock = None;
        true
    }

    /// The number of the state a send now would make.
    fn next_num(&self) -> u64 {
        if self.core.shutdown_in_progress {
            SHUTDOWN_NUM
        } else if self.current.same_as(&self.back().state) {
            self.back().num
        } else {
            self.back().num + 1
        }
    }

    fn process_acknowledgment_through(&mut self, ack_num: u64, now: u64, conn: &Connection) {
        // Ignore acks for states we have already culled.
        if self.sent.iter().any(|s| s.num == ack_num) {
            if self.sent[0].num < ack_num {
                while self.sent.len() > 1 && self.sent[0].num < ack_num {
                    self.sent.pop_front();
                }
                self.rationalize_states();
            }
            self.assumed = 0;
        }
        self.core.ack_in_flight_through(self.sent[0].num, now, conn);
    }
}

/// Non-generic datagram receive result returned by [`recv_datagram_core`].
struct RecvCore {
    roamed: bool,
    fresh: bool,
    ack_num: u64,
    restart: bool,
    frag_id: u64,
    multi: bool,
    reack: bool,
    assembled: Option<Instruction>,
}

fn recv_datagram_core(
    conn: &mut Connection,
    core: &mut SenderCore,
    assembler: &mut Assembler,
    datagram: &[u8],
    from: SocketAddr,
    now: u64,
    ce: bool,
) -> Result<RecvCore, TransportError> {
    let rx = conn.open_ecn(datagram, from, now, ce)?;
    // What a datagram says about our own sending (its ack, its report,
    // its flags) counts once, in order. One that arrives again or late has
    // nothing new to say, and someone who recorded a "send that again"
    // could otherwise replay it for as long as they liked. (What it
    // carries is still applied if it is of use: that is idempotent.)
    let fresh = !rx.out_of_order;
    let mut r = Reader::new(&rx.payload);
    let ack_field = r.varint()?;
    let ack_num = decode_ack(ack_field >> 1);
    if ack_field & 1 == 1 {
        let report = Report::read(&mut r)?;
        if fresh {
            core.on_report(&report, now, conn);
        }
    }
    let (frag, flags, loss) = Fragment::read(&mut r)?;
    let restart = fresh && flags & FLAG_NO_BASE != 0;
    if fresh {
        if let Some((first, count)) = loss {
            core.on_loss(first, count, now);
        }
        if conn.ecn_congested(now) && !core.in_flight.is_empty() {
            core.on_congestion(now, conn);
        }
    }
    let frag_id = frag.id;
    let last = frag.ends_burst();
    let multi = frag_id != SINGLE_ID;

    // A resend of something we already have means our ack was lost:
    // repeat it soon rather than at the next heartbeat.
    let reack = assembler.delivered(frag_id);
    let assembled = assembler.add(frag, now);
    // Report gaps promptly so the sender can fill them.
    let report = assembler.report();
    // (The last fragment again is a probe, or an ack carrier: answer.)
    if report.is_some() && (last || report != core.report) {
        core.next_ack_time = core.next_ack_time.min(now + REPORT_DELAY);
    }
    core.report = report;
    Ok(RecvCore {
        roamed: rx.roamed,
        fresh,
        ack_num,
        restart,
        frag_id,
        multi,
        reack,
        assembled: assembled?,
    })
}

/// Events surfaced by [`Transport::recv`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecvOutcome {
    /// A new remote state became available.
    pub new_state: bool,
    /// The server-side peer address changed.
    pub roamed: bool,
}

#[derive(Debug)]
pub enum TransportError {
    Recv(RecvError),
    Wire(WireError),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recv(e) => std::fmt::Display::fmt(e, f),
            Self::Wire(e) => write!(f, "malformed packet: {e}"),
        }
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Recv(e) => Some(e),
            Self::Wire(e) => Some(e),
        }
    }
}

impl From<RecvError> for TransportError {
    fn from(e: RecvError) -> Self {
        Self::Recv(e)
    }
}

impl From<WireError> for TransportError {
    fn from(e: WireError) -> Self {
        Self::Wire(e)
    }
}

/// One end of an SSP session.
pub struct Transport<L: SyncState, R: SyncState> {
    conn: Connection,
    sender: Sender<L>,
    received: VecDeque<Timestamped<R>>,
    assembler: Assembler,
    receiver_quench_timer: u64,
    last_receiver_state: R,
    /// Instructions that arrived before the state they build on, which a
    /// large instruction still arriving will make.
    waiting: Vec<Instruction>,
}

impl<L: SyncState, R: SyncState> Transport<L, R> {
    pub fn new(conn: Connection, local: L, remote: R, now: u64) -> Self {
        let mut received = VecDeque::new();
        received.push_back(Timestamped {
            timestamp: now,
            num: 0,
            state: remote.clone(),
        });
        Self {
            conn,
            sender: Sender::new(local, now),
            received,
            assembler: Assembler::default(),
            receiver_quench_timer: 0,
            last_receiver_state: remote,
            waiting: Vec::new(),
        }
    }

    /// Heartbeat interval when idle (ms), clamped to 1-60 s.
    pub fn set_ack_interval(&mut self, ms: u64) {
        let ms = ms.clamp(1000, 60_000);
        if ms < self.sender.core.ack_interval {
            // Speeding up: do not wait out the old, longer interval.
            self.sender.core.next_ack_time = self
                .sender
                .core
                .next_ack_time
                .min(self.sender.back().timestamp + ms);
        }
        self.sender.core.ack_interval = ms;
    }

    #[must_use]
    pub const fn ack_interval(&self) -> u64 {
        self.sender.core.ack_interval
    }

    /// Minimum delay between a local change and sending it (ms).
    pub const fn set_send_delay(&mut self, ms: u64) {
        self.sender.core.send_mindelay = ms;
    }

    pub const fn connection(&self) -> &Connection {
        &self.conn
    }

    pub const fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub const fn current_state(&self) -> &L {
        &self.sender.current
    }

    pub const fn current_state_mut(&mut self) -> &mut L {
        // A replacement update might now fit behind the pending one.
        self.sender.core.update_blocked = false;
        &mut self.sender.current
    }

    pub fn set_current_state(&mut self, s: L) {
        *self.current_state_mut() = s;
    }

    /// The newest local state the peer has acknowledged.
    pub fn acked_state(&self) -> &L {
        &self.sender.sent[0].state
    }

    /// The newest local state that has been sent (not necessarily
    /// acknowledged).
    pub fn last_sent_state(&self) -> &L {
        &self.sender.back().state
    }

    /// Approximate bytes of channel data the transport can accept right
    /// now without overflowing `cwnd` or building an oversized instruction.
    #[must_use]
    pub fn stream_budget(&self) -> usize {
        self.sender.core.stream_budget(&self.conn)
    }

    /// Drop history shared by all received states (for append-only parts
    /// of the remote state that the caller has consumed).
    pub fn rationalize_remote(&mut self) {
        let oldest = self.received[0].state.clone();
        for s in &mut self.received {
            s.state.subtract(&oldest);
        }
        self.last_receiver_state.subtract(&oldest);
    }

    /// The newest remote state received.
    pub fn latest_remote(&self) -> &Timestamped<R> {
        &self.received[self.received.len() - 1]
    }

    pub fn remote_state_num(&self) -> u64 {
        self.latest_remote().num
    }

    /// Diff between the state last fetched with this method and the newest
    /// remote state; used by the server to feed new keystrokes to the pty.
    pub fn take_remote_diff(&mut self) -> Vec<u8> {
        let newest = &self.received[self.received.len() - 1].state;
        let diff = newest.diff_from(&self.last_receiver_state);
        let oldest = self.received[0].state.clone();
        for s in &mut self.received {
            s.state.subtract(&oldest);
        }
        self.last_receiver_state = self.received[self.received.len() - 1].state.clone();
        diff
    }

    /// Milliseconds until [`Transport::tick`] has work to do, or `None` if
    /// there is no peer yet.
    pub fn wait_time(&mut self, now: u64) -> Option<u64> {
        let wait = self.sender.wait_time(now, &self.conn)?;
        let quiet = self
            .quiet_deadline()
            .map_or(u64::MAX, |t| t.saturating_sub(now));
        Some(wait.min(quiet))
    }

    /// When the instruction being received has gone quiet for long enough
    /// to report what is missing of it.
    fn quiet_deadline(&self) -> Option<u64> {
        // SRTT is small and positive; truncation is fine.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let srtt = self.conn.srtt() as u64;
        self.assembler.quiet_deadline(srtt)
    }

    /// Run timers; returns datagrams to send to [`Connection::remote_addr`].
    pub fn tick(&mut self, now: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if self.quiet_deadline().is_some_and(|t| now >= t) {
            // The rest of a burst, a report, or what a report asked for
            // was lost: say what is missing, now.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let srtt = self.conn.srtt() as u64;
            self.assembler.quiet_report(now, srtt);
            self.sender.core.report = self.assembler.report();
            self.sender.core.next_ack_time = now;
        }
        self.sender.tick(now, &mut self.conn, &mut out);
        out
    }

    /// Process one incoming datagram.
    ///
    /// # Errors
    /// Returns an error for forged or malformed datagrams; callers should
    /// log and otherwise ignore these.
    pub fn recv(
        &mut self,
        datagram: &[u8],
        from: SocketAddr,
        now: u64,
    ) -> Result<RecvOutcome, TransportError> {
        self.recv_ecn(datagram, from, now, false)
    }

    /// [`Transport::recv`] for a datagram that may have been marked
    /// Congestion Experienced on the way (`ce`).
    ///
    /// # Errors
    /// As [`Transport::recv`].
    pub fn recv_ecn(
        &mut self,
        datagram: &[u8],
        from: SocketAddr,
        now: u64,
        ce: bool,
    ) -> Result<RecvOutcome, TransportError> {
        let rx = recv_datagram_core(
            &mut self.conn,
            &mut self.sender.core,
            &mut self.assembler,
            datagram,
            from,
            now,
            ce,
        )?;
        let mut outcome = RecvOutcome {
            new_state: false,
            roamed: rx.roamed,
        };
        if rx.fresh {
            // Acks and fragment reports can both free window space.
            self.sender.core.update_blocked = false;
            if rx.restart {
                self.sender.restart_from_acked(now, &self.conn);
            }
            self.sender
                .process_acknowledgment_through(rx.ack_num, now, &self.conn);
        }
        let mut reack = rx.reack;
        let Some(inst) = rx.assembled else {
            if reack && rx.fresh {
                self.sender.core.schedule_reack(now);
            }
            return Ok(outcome);
        };

        // Already have it?
        if self.received.iter().any(|s| s.num == inst.new_num) {
            reack |= !inst.diff.is_empty();
            if reack && rx.fresh {
                self.sender.core.schedule_reack(now);
            }
            return Ok(outcome);
        }
        // Need the reference state (security-sensitive: this is how
        // idempotency is enforced).
        let mut next = Some(inst);
        let mut applied_any = false;
        while let Some(inst) = next.take() {
            if !self.apply(inst, rx.multi, rx.fresh, now, &mut outcome)? {
                break;
            }
            applied_any = true;
            // What was waiting for this state can be applied now.
            let newest = self.received.back().map_or(0, |s| s.num);
            self.waiting.retain(|w| w.new_num > newest);
            if let Some(at) = self.waiting.iter().position(|w| w.old_num == newest) {
                next = Some(self.waiting.swap_remove(at));
            }
        }
        if applied_any && rx.multi {
            self.assembler.discard_before(rx.frag_id);
            self.sender.core.report = self.assembler.report();
        }
        // If later instructions are still waiting on a state that is not
        // currently being assembled (e.g. an entire pipelined instruction
        // was lost in a fade), ask the sender for it now instead of waiting
        // out an RTO.
        if applied_any && !self.waiting.is_empty() {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let recent = 2 * self.conn.srtt() as u64 + 200;
            if !self.assembler.in_progress(now, recent) {
                self.sender.core.no_base = true;
                self.sender.core.next_ack_time = now;
            }
        }
        Ok(outcome)
    }

    /// Applies `inst` to the state it builds on. Returns whether that made
    /// the newest state.
    fn apply(
        &mut self,
        inst: Instruction,
        multi: bool,
        fresh: bool,
        now: u64,
        outcome: &mut RecvOutcome,
    ) -> Result<bool, TransportError> {
        let Some(reference) = self.received.iter().find(|s| s.num == inst.old_num) else {
            // An instruction from the past, whose states we have let go
            // of: a datagram late or played back. Nothing to say to it.
            if !fresh || !self.received.back().is_some_and(|s| inst.new_num > s.num) {
                return Ok(false);
            }
            // A large instruction is still arriving: most likely that is
            // what makes the state this one builds on (small instructions
            // are sent behind a large one, not held back for it). Keep
            // this one until then.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let recent = 2 * self.conn.srtt() as u64 + 200;
            let in_prog = self.assembler.in_progress(now, recent);
            if (in_prog || multi) && self.waiting.len() < WAITING_MAX {
                if !self.waiting.iter().any(|w| w.new_num == inst.new_num) {
                    self.waiting.push(inst);
                }
                if in_prog {
                    return Ok(false);
                }
            }
            // What made that state never arrived: say so at once.
            self.sender.core.no_base = true;
            self.sender.core.next_ack_time = now;
            return Ok(false);
        };
        let mut new_state = reference.state.clone();
        if !inst.diff.is_empty() {
            new_state.apply_diff(&inst.diff)?;
        }

        // Throw away states the sender will never reference again, keeping
        // at least one.
        while self.received.len() > 1 && self.received[0].num < inst.throwaway_num {
            self.received.pop_front();
        }
        if self.received.len() > MAX_RECEIVED_STATES {
            if now < self.receiver_quench_timer {
                return Ok(false);
            }
            self.receiver_quench_timer = now + 15_000;
        }

        let ts = Timestamped {
            timestamp: now,
            num: inst.new_num,
            state: new_state,
        };
        if let Some(pos) = self.received.iter().position(|s| s.num > ts.num) {
            // Out-of-order arrival: insert, but do not ack or announce.
            self.received.insert(pos, ts);
            return Ok(false);
        }
        self.received.push_back(ts);
        self.sender.core.ack_num = inst.new_num;
        self.sender.core.last_heard = now;
        if !inst.diff.is_empty() {
            self.sender.core.pending_data_ack = true;
            if multi {
                // The sender holds other large updates back until this
                // one is acknowledged: tell it now, not after ACK_DELAY.
                self.sender.core.next_ack_time =
                    self.sender.core.next_ack_time.min(now + REPORT_DELAY);
            }
        }
        outcome.new_state = true;
        Ok(true)
    }

    /// The next frame carries the user's input, or answers it: it goes
    /// after the minimum frame interval, not after the one the round trip
    /// sets.
    pub const fn expedite(&mut self) {
        self.sender.core.expedite = true;
    }

    /// The next send carries forwarded stream data: skip the screen frame
    /// interval and send delay (rate is governed by `cwnd` and pacing).
    pub const fn expedite_stream(&mut self) {
        self.sender.core.expedite = true;
        self.sender.core.stream_urgent = true;
    }

    /// How often the peer could not apply an instruction of ours for lack
    /// of the state it built on (a lost datagram each time, on a link
    /// that keeps order).
    #[must_use]
    pub const fn restarts(&self) -> u64 {
        self.sender.core.restarts
    }

    pub const fn start_shutdown(&mut self, now: u64) {
        if !self.sender.core.shutdown_in_progress {
            self.sender.core.shutdown_in_progress = true;
            self.sender.core.shutdown_start = now;
        }
    }

    pub const fn shutdown_in_progress(&self) -> bool {
        self.sender.core.shutdown_in_progress
    }

    pub fn shutdown_acknowledged(&self) -> bool {
        self.sender.sent[0].num == SHUTDOWN_NUM
    }

    pub const fn shutdown_ack_timed_out(&self, now: u64) -> bool {
        self.sender.core.shutdown_in_progress
            && (self.sender.core.shutdown_tries >= SHUTDOWN_RETRIES
                || now.saturating_sub(self.sender.core.shutdown_start) >= ACTIVE_RETRY_TIMEOUT)
    }

    /// The peer asked to shut down and we have acknowledged it.
    pub const fn counterparty_shutdown_ack_sent(&self) -> bool {
        self.sender.core.last_ack_sent == SHUTDOWN_NUM
    }

    /// Timestamp at which our newest acknowledged state was sent.
    pub fn sent_state_acked_timestamp(&self) -> u64 {
        self.sender.sent[0].timestamp
    }

    pub fn sent_state_acked(&self) -> u64 {
        self.sender.sent[0].num
    }

    pub fn sent_state_last(&self) -> u64 {
        self.sender.back().num
    }

    pub fn send_interval(&self) -> u64 {
        SenderCore::send_interval(&self.conn)
    }
}
