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

/// The last multi-fragment instruction we sent, kept for verbatim resend.
struct InFlight {
    old_num: u64,
    new_num: u64,
    sent_at: u64,
    fragments: Vec<Fragment>,
    /// Fragments the receiver reported missing since we last sent.
    missing: Option<Vec<usize>>,
    /// Full resends after the base state was culled.
    resends: u32,
    /// A timeout sent only the last fragment, to learn what the receiver
    /// lacks (most timeouts are a lost ack or report, not lost data).
    probed: bool,
    /// The last fragment has gone out on its own (a probe, or to carry an
    /// ack), so its arrival no longer shows that the burst's tail arrived.
    last_sent_alone: bool,
    /// The last send was a resend of missing fragments that went out
    /// twice (see [`Sender::redundant`]).
    doubled: bool,
    /// Do not act on a report before this: the second copies of a doubled
    /// resend were still arriving when the receiver wrote it.
    hold_until: Option<u64>,
}

const CULLED_BASE_RESENDS: u32 = 3;
/// An instruction of at most this many bytes is sent twice on a lossy
/// link.
const SMALL_INSTRUCTION: usize = 200;
/// Instructions kept for a state still arriving, at most.
const WAITING_MAX: usize = 64;
/// Datagrams remembered for [`Sender::on_loss`].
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

pub struct Sender<S: SyncState> {
    current: S,
    sent: VecDeque<Timestamped<S>>,
    assumed: usize,
    fragmenter: Fragmenter,
    in_flight: Option<InFlight>,
    next_ack_time: u64,
    next_send_time: Option<u64>,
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
    /// The instruction being sent has an empty diff: an ack, a heartbeat.
    ack_only: bool,
    /// The instruction being sent carries nothing that was not sent
    /// before.
    again: bool,
    /// The datagrams sent lately: sequence number and when (ms), to tell
    /// what a datagram the peer reports missing was.
    sent_log: VecDeque<(u64, u64)>,
    /// The link is taken to lose datagrams at random (not from our own
    /// bursts overflowing a queue) until this time: see
    /// [`Sender::redundant`].
    lossy_until: u64,
}

impl<S: SyncState> Sender<S> {
    fn new(initial: S, now: u64) -> Self {
        let mut sent = VecDeque::new();
        sent.push_back(Timestamped {
            timestamp: now,
            num: 0,
            state: initial.clone(),
        });
        Self {
            current: initial,
            sent,
            assumed: 0,
            fragmenter: Fragmenter::default(),
            in_flight: None,
            next_ack_time: now,
            next_send_time: Some(now),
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
            ack_only: false,
            again: false,
            sent_log: VecDeque::new(),
            lossy_until: 0,
        }
    }

    fn back(&self) -> &Timestamped<S> {
        // `sent` is never empty: it always holds the acknowledged state.
        &self.sent[self.sent.len() - 1]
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
        fragments <= PROTECTED_MAX_FRAGMENTS && now < self.lossy_until && !conn.congested(now)
    }

    /// When a report of missing fragments may be acted on.
    fn report_due(inf: &InFlight, conn: &Connection) -> u64 {
        (inf.sent_at + Self::reorder_grace(conn)).max(inf.hold_until.unwrap_or(0))
    }

    fn update_assumed_receiver_state(&mut self, now: u64, conn: &Connection) {
        // Start from what is known, and give the benefit of the doubt to
        // unacknowledged states sent recently enough.
        // A large (multi-fragment) state is never assumed delivered: losing
        // any one fragment loses it, and nothing should be built on it
        // until it is acknowledged.
        let big = self.in_flight.as_ref().map(|f| f.new_num);
        self.assumed = 0;
        for (i, s) in self.sent.iter().enumerate().skip(1) {
            if Some(s.num) == big {
                return;
            }
            if now.saturating_sub(s.timestamp) < conn.rto() + ACK_DELAY {
                self.assumed = i;
            } else {
                return;
            }
        }
    }

    fn rationalize_states(&mut self) {
        let known = self.sent[0].state.clone();
        self.current.subtract(&known);
        for s in &mut self.sent {
            s.state.subtract(&known);
        }
    }

    fn calculate_timers(&mut self, now: u64, conn: &Connection) {
        self.update_assumed_receiver_state(now, conn);
        self.rationalize_states();

        if self.pending_data_ack && self.next_ack_time > now + ACK_DELAY {
            self.next_ack_time = now + ACK_DELAY;
        }

        let heard_recently = self.last_heard + ACTIVE_RETRY_TIMEOUT > now;
        let interval = Self::send_interval(conn);
        if !self.current.same_as(&self.back().state) {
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
            self.next_send_time =
                Some((clock + self.send_mindelay).max(self.back().timestamp + pace));
        } else if !self.current.same_as(&self.sent[self.assumed].state) && heard_recently {
            let mut t = self.back().timestamp + interval;
            if let Some(clock) = self.mindelay_clock {
                t = t.max(clock + self.send_mindelay);
            }
            self.next_send_time = Some(t);
        } else if !self.current.same_as(&self.sent[0].state) && heard_recently {
            self.next_send_time = Some(self.back().timestamp + conn.rto() + ACK_DELAY);
        } else {
            self.next_send_time = None;
        }

        if let Some(inf) = &self.in_flight {
            if self.sent[0].num >= inf.new_num || !self.sent.iter().any(|s| s.num == inf.new_num) {
                self.in_flight = None;
            } else if inf.missing.is_some() {
                self.next_send_time = Some(Self::report_due(inf, conn));
            } else if let Some(t) = self.next_send_time {
                // Another large diff waits until this one is acknowledged
                // or times out; a small one goes behind it when it is
                // due (`send_behind`).
                let timeout = inf.sent_at + conn.rto() + ACK_DELAY;
                self.next_send_time = Some(if self.current.same_as(&self.back().state) {
                    timeout
                } else {
                    t.min(timeout)
                });
            }
        }

        if self.shutdown_in_progress || self.ack_num == SHUTDOWN_NUM {
            self.next_ack_time = self.back().timestamp + interval;
        }
    }

    fn wait_time(&mut self, now: u64, conn: &Connection) -> Option<u64> {
        self.calculate_timers(now, conn);
        conn.remote_addr()?;
        let wake = self
            .next_send_time
            .map_or(self.next_ack_time, |s| s.min(self.next_ack_time));
        Some(wake.saturating_sub(now))
    }

    fn add_sent_state(&mut self, timestamp: u64, num: u64) {
        self.sent.push_back(Timestamped {
            timestamp,
            num,
            state: self.current.clone(),
        });
        if self.sent.len() > MAX_SENT_STATES {
            // Erase from the middle of the queue, keeping the acked state
            // and the most recent ones.
            let idx = self.sent.len() - 16;
            self.sent.remove(idx);
        }
    }

    fn tick(&mut self, now: u64, conn: &mut Connection, out: &mut Vec<Vec<u8>>) {
        self.calculate_timers(now, conn);
        if conn.remote_addr().is_none() {
            return;
        }
        let send_due = self.next_send_time.is_some_and(|t| now >= t);
        let ack_due = now >= self.next_ack_time;
        if !send_due && !ack_due {
            return;
        }

        // A large diff is in flight: finish it before starting a newer one,
        // so a big update always makes progress on a lossy link.
        if let Some(inf) = &self.in_flight
            && !self.shutdown_in_progress
        {
            let timed_out = now >= inf.sent_at + conn.rto() + ACK_DELAY;
            // The receiver told us which fragments it lacks: resend just
            // those, about a round trip after the last send.
            if let Some(missing) = &inf.missing
                && (timed_out || now >= Self::report_due(inf, conn))
            {
                let frags: Vec<Fragment> = missing
                    .iter()
                    .filter_map(|&i| inf.fragments.get(i).cloned())
                    .collect();
                let doubled = self.redundant(frags.len(), now, conn);
                if let Some(f) = &mut self.in_flight {
                    f.sent_at = now;
                    f.missing = None;
                    f.probed = false;
                    f.doubled = doubled;
                    f.hold_until = None;
                }
                self.emit(&frags, now, conn, out);
                if doubled {
                    self.emit(&frags, now, conn, out);
                }
                self.next_ack_time = now + self.ack_interval;
                self.next_send_time = None;
                self.mindelay_clock = None;
                return;
            }
            if !timed_out {
                let last = inf.fragments.last().cloned();
                if send_due && self.send_behind(now, conn, out) {
                    return;
                }
                if ack_due {
                    // Acks ride on instructions: repeat the last fragment.
                    if let Some(last) = last {
                        self.emit(&[last], now, conn, out);
                    }
                    if let Some(f) = &mut self.in_flight {
                        f.last_sent_alone = true;
                    }
                    self.next_ack_time = now + self.ack_interval;
                }
                return;
            }
            // Resend verbatim (same id) so fragments combine. The base may
            // have been culled by a newer ack meanwhile; the receiver still
            // holds it (nothing since told it to throw states away), but
            // only trust that for a few rounds.
            if inf.old_num == self.sent[0].num || inf.resends < CULLED_BASE_RESENDS {
                let probe = !inf.probed;
                let frags = if probe {
                    inf.fragments.last().cloned().into_iter().collect()
                } else {
                    inf.fragments.clone()
                };
                if let Some(f) = &mut self.in_flight {
                    f.sent_at = now;
                    f.probed = probe;
                    f.last_sent_alone |= probe;
                    f.doubled = false;
                    f.hold_until = None;
                    if !probe && f.old_num != self.sent[0].num {
                        f.resends += 1;
                    }
                }
                self.emit(&frags, now, conn, out);
                self.next_ack_time = now + self.ack_interval;
                self.next_send_time = None;
                self.mindelay_clock = None;
                return;
            }
            // Its base was never acknowledged: start over from the acked
            // state.
            self.in_flight = None;
            self.assumed = 0;
        }

        let mut diff = self.current.diff_from(&self.sent[self.assumed].state);
        // On a lossy link a frame that carries input or answers it stands
        // on its own: built on a state only assumed delivered (a frame
        // that went out once, where this one goes twice), it would be
        // lost with that one.
        let alone = self.expedite && self.redundant(1, now, conn);
        self.attempt_prospective_resend_optimization(&mut diff, alone);
        // Nothing new to say: this is what was sent before, again,
        // because no ack came for it.
        self.again = self.current.same_as(&self.back().state);
        // A large update builds on what the receiver is known to hold,
        // never on a state only assumed delivered: if that one was lost,
        // every fragment of this one would be for nothing.
        if self.assumed != 0 && self.is_large(&diff, conn) {
            self.assumed = 0;
            diff = self.current.diff_from(&self.sent[0].state);
        }

        if diff.is_empty() {
            if ack_due {
                self.send_empty_ack(now, conn, out);
                self.mindelay_clock = None;
            }
            if send_due {
                self.expedite = false;
                self.next_send_time = None;
                self.mindelay_clock = None;
                // Contents are identical even if `same_as` could not tell;
                // adopt the current state so timers settle.
                if let Some(b) = self.sent.back_mut() {
                    b.state = self.current.clone();
                }
            }
        } else {
            self.send_to_receiver(diff, now, conn, out);
            self.expedite = false;
            self.mindelay_clock = None;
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
        let new_num = if self.shutdown_in_progress {
            SHUTDOWN_NUM
        } else {
            self.back().num + 1
        };
        let old_num = self.sent[self.assumed].num;
        self.add_sent_state(now, new_num);
        self.send_in_fragments(Vec::new(), old_num, new_num, now, conn, out);
        self.next_ack_time = now + self.ack_interval;
        self.next_send_time = None;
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
        self.send_in_fragments(diff, old_num, new_num, now, conn, out);
        self.assumed = self.sent.len() - 1;
        self.next_ack_time = now + self.ack_interval;
        self.next_send_time = None;
    }

    fn send_in_fragments(
        &mut self,
        diff: Vec<u8>,
        old_num: u64,
        new_num: u64,
        now: u64,
        conn: &mut Connection,
        out: &mut Vec<Vec<u8>>,
    ) {
        self.ack_only = diff.is_empty();
        let inst = Instruction {
            old_num,
            new_num,
            throwaway_num: self.sent[0].num,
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
            self.in_flight = Some(InFlight {
                old_num,
                new_num,
                sent_at: now,
                fragments: frags.clone(),
                missing: None,
                resends: 0,
                probed: false,
                last_sent_alone: false,
                doubled: false,
                hold_until: None,
            });
        }
        if multi && self.redundant(frags.len(), now, conn) {
            // The fragments first: the update is complete as soon as
            // they are, when nothing is lost.
            self.emit(&Fragmenter::with_repairs(&frags), now, conn, out);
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
            for _ in 0..copies {
                if self.sent_log.len() == SENT_LOG {
                    self.sent_log.pop_front();
                }
                self.sent_log.push_back((conn.next_seq(), now));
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
        let Some(&(first, at)) = self
            .sent_log
            .iter()
            .rev()
            .find(|(seq, _)| *seq as u16 == first)
        else {
            return;
        };
        let end = first + u64::from(count);
        let mut burst = 0;
        let mut lost_together = 0;
        let mut later = false;
        for &(seq, sent) in &self.sent_log {
            if sent == at {
                burst += 1;
                later |= seq >= end;
            }
            if (first..end).contains(&seq) && sent == at {
                lost_together += 1;
            }
        }
        if lost_together == u64::from(count) && (burst == 1 || later) {
            self.lossy_until = now + LOSSY_HOLD;
        }
    }

    /// The peer does not hold the state our last instruction builds on:
    /// what made that state was lost. Nothing unacknowledged is taken as
    /// delivered any more, and the next send (now) starts from the
    /// acknowledged state. Without this the receiver could only ignore
    /// what it cannot apply, until our assumption timed out.
    fn restart_from_acked(&mut self, now: u64, conn: &Connection) {
        // One instruction lost can have several others arrive after it.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let settle = ((conn.srtt() / 2.0) as u64).max(10);
        if self.last_restart.is_some_and(|t| now < t + settle) {
            return;
        }
        self.last_restart = Some(now);
        self.restarts += 1;
        self.in_flight = None;
        self.assumed = 0;
        for s in self.sent.iter_mut().skip(1) {
            s.timestamp = 0;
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
        let last = self.sent.len() - 1;
        if self.current.same_as(&self.sent[last].state) {
            return false;
        }
        let diff = self.current.diff_from(&self.sent[last].state);
        if diff.is_empty() {
            return false;
        }
        self.assumed = last;
        if self.is_large(&diff, conn) {
            return false;
        }
        self.send_to_receiver(diff, now, conn, out);
        self.expedite = false;
        self.mindelay_clock = None;
        true
    }

    /// The number of the state a send now would make.
    fn next_num(&self) -> u64 {
        if self.shutdown_in_progress {
            SHUTDOWN_NUM
        } else if self.current.same_as(&self.back().state) {
            self.back().num
        } else {
            self.back().num + 1
        }
    }

    /// Whether `diff`, from the assumed state, takes more than one
    /// datagram.
    fn is_large(&mut self, diff: &[u8], conn: &Connection) -> bool {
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
            old_num: self.sent[self.assumed].num,
            new_num: self.next_num(),
            throwaway_num: self.sent[0].num,
            diff: diff.to_vec(),
        };
        self.fragmenter.encoded_len(&inst) > max_data
    }

    fn schedule_reack(&mut self, now: u64) {
        self.next_ack_time = self.next_ack_time.min(now + ACK_DELAY);
    }

    fn process_acknowledgment_through(&mut self, ack_num: u64) {
        // Ignore acks for states we have already culled.
        if self.sent.iter().any(|s| s.num == ack_num) {
            while self.sent.len() > 1 && self.sent[0].num < ack_num {
                self.sent.pop_front();
            }
            self.assumed = 0;
        }
    }
}

/// Events surfaced by [`Transport::recv`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecvOutcome {
    /// A new remote state became available.
    pub new_state: bool,
    /// The server-side peer address changed.
    pub roamed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error(transparent)]
    Recv(#[from] RecvError),
    #[error("malformed packet: {0}")]
    Wire(#[from] WireError),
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
        if ms < self.sender.ack_interval {
            // Speeding up: do not wait out the old, longer interval.
            self.sender.next_ack_time = self
                .sender
                .next_ack_time
                .min(self.sender.back().timestamp + ms);
        }
        self.sender.ack_interval = ms;
    }

    #[must_use]
    pub const fn ack_interval(&self) -> u64 {
        self.sender.ack_interval
    }

    /// Minimum delay between a local change and sending it (ms).
    pub const fn set_send_delay(&mut self, ms: u64) {
        self.sender.send_mindelay = ms;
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
        &mut self.sender.current
    }

    pub fn set_current_state(&mut self, s: L) {
        self.sender.current = s;
    }

    /// The newest local state the peer has acknowledged.
    pub fn acked_state(&self) -> &L {
        &self.sender.sent[0].state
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
            self.assembler.quiet_report(now);
            self.sender.report = self.assembler.report();
            self.sender.next_ack_time = now;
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
        let rx = self.conn.open_ecn(datagram, from, now, ce)?;
        let mut outcome = RecvOutcome {
            new_state: false,
            roamed: rx.roamed,
        };
        // What a datagram says about our own sending (its ack, its
        // report, its flags) counts once, in order. One that arrives
        // again or late has nothing new to say, and someone who recorded
        // a "send that again" could otherwise replay it for as long as
        // they liked. (What it carries is still applied if it is of use:
        // that is idempotent.)
        let fresh = !rx.out_of_order;
        let mut r = Reader::new(&rx.payload);
        let ack_field = r.varint()?;
        let ack_num = decode_ack(ack_field >> 1);
        if ack_field & 1 == 1 {
            let report = Report::read(&mut r)?;
            if fresh
                && let Some(inf) = &mut self.sender.in_flight
                && inf.fragments.first().is_some_and(|f| f.id == report.id)
                && report.have.len() == inf.fragments.len()
            {
                // A gap below the last fragment of the burst itself, or
                // between fragments that arrived, is not a queue dropping
                // the tail of the burst.
                if report.shows_random_loss()
                    || (!inf.last_sent_alone
                        && report.have.last() == Some(&true)
                        && report.missing().next().is_some())
                {
                    self.sender.lossy_until = now + LOSSY_HOLD;
                }
                if inf.doubled && inf.hold_until.is_none() {
                    // The receiver wrote this when the first copy of
                    // what was missing arrived; the second copy takes as
                    // long again to arrive, and then a newer report (or
                    // the ack) takes the place of this one.
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let srtt = self.conn.srtt() as u64;
                    let copy_time = now
                        .saturating_sub(inf.sent_at + srtt + REPORT_DELAY)
                        .min(DOUBLED_HOLD_MAX);
                    inf.hold_until = Some(now + copy_time + 2 * REPORT_DELAY);
                }
                inf.missing = Some(report.missing().collect());
            }
        }
        let (frag, flags, loss) = Fragment::read(&mut r)?;
        if fresh {
            if flags & FLAG_NO_BASE != 0 {
                self.sender.restart_from_acked(now, &self.conn);
            }
            if let Some((first, count)) = loss {
                self.sender.on_loss(first, count, now);
            }
            self.sender.process_acknowledgment_through(ack_num);
        }
        let last = frag.ends_burst();
        let multi = frag.id != SINGLE_ID;

        // A resend of something we already have means our ack was lost:
        // repeat it soon rather than at the next heartbeat.
        let mut reack = self.assembler.delivered(frag.id);
        let assembled = self.assembler.add(frag, now);
        // Report gaps promptly so the sender can fill them.
        let report = self.assembler.report();
        // (The last fragment again is a probe, or an ack carrier: answer.)
        if report.is_some() && (last || report != self.sender.report) {
            self.sender.next_ack_time = self.sender.next_ack_time.min(now + REPORT_DELAY);
        }
        self.sender.report = report;
        let Some(inst) = assembled? else {
            if reack && fresh {
                self.sender.schedule_reack(now);
            }
            return Ok(outcome);
        };

        // Already have it?
        if self.received.iter().any(|s| s.num == inst.new_num) {
            reack |= !inst.diff.is_empty();
            if reack && fresh {
                self.sender.schedule_reack(now);
            }
            return Ok(outcome);
        }
        // Need the reference state (security-sensitive: this is how
        // idempotency is enforced).
        let mut next = Some(inst);
        while let Some(inst) = next.take() {
            if !self.apply(inst, multi, fresh, now, &mut outcome)? {
                break;
            }
            // What was waiting for this state can be applied now.
            let newest = self.received.back().map_or(0, |s| s.num);
            self.waiting.retain(|w| w.new_num > newest);
            if let Some(at) = self.waiting.iter().position(|w| w.old_num == newest) {
                next = Some(self.waiting.swap_remove(at));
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
            if self.assembler.in_progress(now, recent) && self.waiting.len() < WAITING_MAX {
                if !self.waiting.iter().any(|w| w.new_num == inst.new_num) {
                    self.waiting.push(inst);
                }
                return Ok(false);
            }
            // What made that state never arrived: say so at once.
            self.sender.no_base = true;
            self.sender.next_ack_time = now;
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
        self.sender.ack_num = inst.new_num;
        self.sender.last_heard = now;
        if !inst.diff.is_empty() {
            self.sender.pending_data_ack = true;
            if multi {
                // The sender holds other large updates back until this
                // one is acknowledged: tell it now, not after ACK_DELAY.
                self.sender.next_ack_time = self.sender.next_ack_time.min(now + REPORT_DELAY);
            }
        }
        outcome.new_state = true;
        Ok(true)
    }

    /// The next frame carries the user's input, or answers it: it goes
    /// after the minimum frame interval, not after the one the round trip
    /// sets.
    pub const fn expedite(&mut self) {
        self.sender.expedite = true;
    }

    /// How often the peer could not apply an instruction of ours for lack
    /// of the state it built on (a lost datagram each time, on a link
    /// that keeps order).
    #[must_use]
    pub const fn restarts(&self) -> u64 {
        self.sender.restarts
    }

    pub const fn start_shutdown(&mut self, now: u64) {
        if !self.sender.shutdown_in_progress {
            self.sender.shutdown_in_progress = true;
            self.sender.shutdown_start = now;
        }
    }

    pub const fn shutdown_in_progress(&self) -> bool {
        self.sender.shutdown_in_progress
    }

    pub fn shutdown_acknowledged(&self) -> bool {
        self.sender.sent[0].num == SHUTDOWN_NUM
    }

    pub const fn shutdown_ack_timed_out(&self, now: u64) -> bool {
        self.sender.shutdown_in_progress
            && (self.sender.shutdown_tries >= SHUTDOWN_RETRIES
                || now.saturating_sub(self.sender.shutdown_start) >= ACTIVE_RETRY_TIMEOUT)
    }

    /// The peer asked to shut down and we have acknowledged it.
    pub const fn counterparty_shutdown_ack_sent(&self) -> bool {
        self.sender.last_ack_sent == SHUTDOWN_NUM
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
        Sender::<L>::send_interval(&self.conn)
    }
}
