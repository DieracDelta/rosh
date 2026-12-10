//! Instructions, and their fragmentation into datagram-sized pieces.
//!
//! Differences from mosh's `transportfragment.cc`:
//!
//! * mosh puts `ack_num` and random chaff *inside* the fragmented
//!   instruction, and assigns a new instruction id whenever any field
//!   changes. Chaff is random on every send, so every retransmission gets a
//!   new id and the receiver throws away fragments it already has. A large
//!   frame on a lossy link therefore has to arrive in one lossless burst,
//!   which is a cause of the multi-second (sometimes indefinite) redraw
//!   stalls in mosh #832. rosh sends acks and chaff per *packet*, so the id
//!   depends only on the diff being carried, and fragments from different
//!   retransmissions combine.
//! * mosh tracks a single partial instruction and resets it whenever a
//!   fragment with a different id arrives; rosh keeps a few in parallel.
//! * mosh `assert`s and `fatal_assert`s on inconsistent fragments and on
//!   decode errors. rosh returns errors and drops the data.

use super::parity::Layout;
use crate::wire::{Reader, WireError, WireResult, Writer};

/// Wire protocol version (4 bits). 2: truncated sequence numbers, delta
/// state numbers, no chaff. 3: scrollback lines named as rows of the
/// client's screen.
pub const PROTOCOL_VERSION: u8 = 3;
/// Id given to single-packet instructions (which carry none on the wire).
pub const SINGLE_ID: u64 = u64::MAX;
/// Hard cap on fragments per instruction; bounds receiver memory.
pub const MAX_FRAGMENTS: u64 = 8192;
/// Hard cap on decompressed instruction size (zip-bomb guard).
const MAX_INSTRUCTION_BYTES: usize = 32 << 20;
/// Number of partially assembled instructions kept at once.
const MAX_PARTIAL: usize = 8;
/// Instruction flags: the diff is raw DEFLATE; the new state is the old
/// one plus one; no state before the old one need be kept.
const INST_COMPRESSED: u8 = 1;
const INST_NEXT: u8 = 1 << 1;
const INST_NONE_BEHIND: u8 = 1 << 2;
/// Below this, compression is not worth the CPU.
const COMPRESS_THRESHOLD: usize = 64;

/// A state-sync instruction: "apply `diff` to state `old_num` to obtain
/// state `new_num`; you may discard states older than `throwaway_num`".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    pub old_num: u64,
    pub new_num: u64,
    pub throwaway_num: u64,
    pub diff: Vec<u8>,
}

impl Instruction {
    /// Wire form: one byte (protocol version << 4 | flags), the old state
    /// number, then the new and throwaway numbers as differences from it,
    /// then the diff, compressed when that helps. The usual differences
    /// (the next state; nothing to throw away before the old one) are
    /// flags and take no bytes: `INST_*`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(self.diff.len() + 16);
        let mut compressed = None;
        if self.diff.len() >= COMPRESS_THRESHOLD {
            let c = miniz_oxide::deflate::compress_to_vec(&self.diff, 6);
            if c.len() < self.diff.len() {
                compressed = Some(c);
            }
        }
        let next = self.new_num.wrapping_sub(self.old_num);
        let behind = self.old_num.wrapping_sub(self.throwaway_num);
        let mut flags = 0;
        if compressed.is_some() {
            flags |= INST_COMPRESSED;
        }
        if next == 1 {
            flags |= INST_NEXT;
        }
        if behind == 0 {
            flags |= INST_NONE_BEHIND;
        }
        w.u8((PROTOCOL_VERSION << 4) | flags).varint(self.old_num);
        if next != 1 {
            w.varint(next);
        }
        if behind != 0 {
            w.varint(behind);
        }
        w.raw(compressed.as_deref().unwrap_or(&self.diff));
        w.finish()
    }

    /// # Errors
    /// Fails on malformed, oversized or wrong-version input.
    pub fn decode(buf: &[u8]) -> WireResult<Self> {
        let mut r = Reader::new(buf);
        let flags = r.u8()?;
        if flags >> 4 != PROTOCOL_VERSION {
            return Err(WireError::Version(flags >> 4));
        }
        if flags & 0x0f & !(INST_COMPRESSED | INST_NEXT | INST_NONE_BEHIND) != 0 {
            return Err(WireError::Invalid("unknown instruction flags"));
        }
        let old_num = r.varint()?;
        let next = if flags & INST_NEXT == 0 {
            r.varint()?
        } else {
            1
        };
        let behind = if flags & INST_NONE_BEHIND == 0 {
            r.varint()?
        } else {
            0
        };
        let new_num = old_num.wrapping_add(next);
        let throwaway_num = old_num.wrapping_sub(behind);
        let body = r.rest();
        let diff = if flags & INST_COMPRESSED == 0 {
            body.to_vec()
        } else {
            miniz_oxide::inflate::decompress_to_vec_with_limit(body, MAX_INSTRUCTION_BYTES)
                .map_err(|_| WireError::Invalid("bad compressed instruction"))?
        };
        Ok(Self {
            old_num,
            new_num,
            throwaway_num,
            diff,
        })
    }
}

/// Packet flag: the last instruction received builds on a state the
/// receiver does not hold (the instruction that made that state was
/// lost): send from the acknowledged state.
pub const FLAG_NO_BASE: u8 = 1 << 2;
/// Packet flag: a note of datagrams that did not arrive follows the
/// fragment header.
const FLAG_LOSS: u8 = 1 << 3;
/// The packet's own flags.
const FLAGS: u8 = FLAG_NO_BASE | FLAG_LOSS;

/// Datagrams the receiver found missing from the sequence: the low 16
/// bits of the first one's sequence number, and how many. The sender
/// knows what those were and so what kind of loss it was
/// (`Sender::on_loss`).
pub type LossNote = (u16, u8);
/// Repair packets follow the fragments of this send (the fragment's own
/// flag, in the same bits).
const FLAG_REPAIRS: u8 = 1 << 1;

/// One datagram's worth of an encoded instruction, or a repair packet for
/// it ([`super::parity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub id: u64,
    /// Which fragment; a repair packet counts on from `total`.
    pub index: u64,
    /// How many fragments the instruction has. Every fragment says, so
    /// the receiver knows what is missing whichever ones are lost: were
    /// only the last one marked, losing it would hide every other gap
    /// until the sender timed out.
    pub total: u64,
    /// Repair packets come after the fragments of this send, so the
    /// burst ends with the last of them, not with the last fragment.
    pub repairs: bool,
    /// A repair packet's is the length of the last fragment (a varint)
    /// and the repair data.
    pub data: Vec<u8>,
}

impl Fragment {
    /// Whether this is the instruction's last fragment.
    #[must_use]
    pub const fn last(&self) -> bool {
        self.index + 1 == self.total
    }

    /// Whether nothing more of this send comes after this packet.
    #[must_use]
    pub fn ends_burst(&self) -> bool {
        let repairs = if self.repairs {
            usize::try_from(self.total)
                .ok()
                .and_then(Layout::new)
                .map_or(0, Layout::repairs)
        } else {
            0
        };
        self.index + 1 == self.total + repairs as u64
    }

    /// The fragment's data runs to the end of the packet. A whole
    /// instruction in one packet (keystrokes, echoes) carries no id and
    /// no count: it needs no reassembly. `flags` (`FLAG_NO_BASE`) and
    /// `loss` are the packet's own and ride with the header.
    pub fn write(&self, w: &mut Writer, flags: u8, loss: Option<LossNote>) {
        let single = self.total == 1;
        let mut bits = flags & FLAG_NO_BASE;
        if self.repairs {
            bits |= FLAG_REPAIRS;
        }
        if loss.is_some() {
            bits |= FLAG_LOSS;
        }
        w.varint((self.index << 4) | u64::from(bits) | u64::from(single));
        if !single {
            w.varint(self.id).varint(self.total);
        }
        if let Some((first, count)) = loss {
            w.u16(first).u8(count);
        }
        w.raw(&self.data);
    }

    /// The fragment, the packet's flags and its loss note.
    ///
    /// # Errors
    /// Fails on malformed input.
    pub fn read(r: &mut Reader<'_>) -> WireResult<(Self, u8, Option<LossNote>)> {
        let v = r.varint()?;
        let single = v & 1 == 1;
        // The mask keeps it within a byte.
        #[allow(clippy::cast_possible_truncation)]
        let bits = v as u8;
        let index = v >> 4;
        let (id, total) = if single {
            (SINGLE_ID, 1)
        } else {
            (r.varint()?, r.varint()?)
        };
        if total > MAX_FRAGMENTS || (total == 1) != single {
            return Err(WireError::Invalid("bad fragment header"));
        }
        let loss = if bits & FLAG_LOSS == 0 {
            None
        } else {
            Some((r.u16()?, r.u8()?))
        };
        let data = std::mem::replace(r, Reader::new(&[])).rest().to_vec();
        let frag = Self {
            id,
            index,
            total,
            repairs: bits & FLAG_REPAIRS != 0,
            data,
        };
        // A fragment, or one of the repair packets this send has.
        if index >= total && (!frag.repairs || index > total + MAX_REPAIRS) {
            return Err(WireError::Invalid("bad fragment header"));
        }
        Ok((frag, bits & FLAGS, loss))
    }

    /// Worst-case header bytes added by [`Fragment::write`], and by a
    /// repair packet before its data.
    pub const MAX_HEADER: usize = 10 + 3 + 2 + 3 + 2;
}

/// More repair packets than any instruction has (two for every six
/// fragments at most).
const MAX_REPAIRS: u64 = MAX_FRAGMENTS / 2;

/// Splits instructions into fragments, reusing the instruction id when the
/// same diff is re-sent.
#[derive(Debug, Default)]
pub struct Fragmenter {
    next_id: u64,
    last_key: Option<(u64, u64, usize, u64)>,
    /// The encoding [`Fragmenter::encoded_len`] made, for the
    /// [`Fragmenter::fragment`] of the same instruction that follows it
    /// (compressing is most of the cost of sending).
    encoded: Option<Vec<u8>>,
}

impl Fragmenter {
    /// How many bytes `inst` is on the wire, before fragment headers.
    /// Fragmenting it straight afterwards does not encode it again.
    pub fn encoded_len(&mut self, inst: &Instruction) -> usize {
        self.identify(inst);
        let encoded = inst.encode();
        let len = encoded.len();
        self.encoded = Some(encoded);
        len
    }

    /// Whether `inst` is the instruction of the last call.
    fn identify(&mut self, inst: &Instruction) -> bool {
        // The id identifies "this diff from old_num to new_num". The diff
        // content is a pure function of the two states, so keying on the
        // numbers (plus length as a cheap sanity check) is enough.
        let key = (
            inst.old_num,
            inst.new_num,
            inst.diff.len(),
            inst.throwaway_num,
        );
        let same = self.last_key == Some(key);
        if !same {
            self.next_id += 1;
            self.last_key = Some(key);
        }
        same
    }

    /// Fragment `inst` into pieces of at most `max_data` bytes.
    pub fn fragment(&mut self, inst: &Instruction, max_data: usize) -> Vec<Fragment> {
        let max_data = max_data.max(1);
        let kept = self.encoded.take();
        let encoded = match kept {
            Some(encoded) if self.identify(inst) => encoded,
            _ => {
                self.identify(inst);
                inst.encode()
            }
        };
        let chunks: Vec<&[u8]> = if encoded.is_empty() {
            vec![&[][..]]
        } else {
            encoded.chunks(max_data).collect()
        };
        let n = chunks.len();
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| Fragment {
                id: self.next_id,
                index: i as u64,
                total: n as u64,
                repairs: false,
                data: c.to_vec(),
            })
            .collect()
    }

    /// The packets of a send of `fragments` (a whole instruction, of two
    /// fragments or more) with repair packets behind them.
    #[must_use]
    pub fn with_repairs(fragments: &[Fragment]) -> Vec<Fragment> {
        let Some(layout) = Layout::new(fragments.len()) else {
            return fragments.to_vec();
        };
        let last_len = fragments.last().map_or(0, |f| f.data.len());
        let data: Vec<&[u8]> = fragments.iter().map(|f| f.data.as_slice()).collect();
        let repairs = layout.encode(&data);
        fragments
            .iter()
            .cloned()
            .map(|mut f| {
                f.repairs = true;
                f
            })
            .chain(repairs.into_iter().enumerate().map(|(p, repair)| {
                let mut w = Writer::with_capacity(repair.len() + 2);
                w.varint(last_len as u64).raw(&repair);
                Fragment {
                    id: fragments[0].id,
                    index: (fragments.len() + p) as u64,
                    total: fragments.len() as u64,
                    repairs: true,
                    data: w.finish(),
                }
            }))
            .collect()
    }
}

#[derive(Debug)]
struct Partial {
    id: u64,
    parts: Vec<Option<Vec<u8>>>,
    arrived: usize,
    touched: u64,
    /// When a fragment of it last arrived (a copy of one already held
    /// counts: something is still coming).
    last_arrival: u64,
    /// The longest wait between two of its fragments.
    max_gap: u64,
    /// Reports made because nothing came (see [`Assembler::quiet_deadline`]),
    /// since a fragment last arrived, and when the last one was.
    quiet_reports: u8,
    last_quiet_report: u64,
    /// The last packet of a send has arrived: what is missing now is
    /// lost, not on its way.
    ended: bool,
    /// The repair packets held, and the last fragment's length as they
    /// give it.
    repairs: Vec<Option<Vec<u8>>>,
    last_len: usize,
}

impl Partial {
    /// Restores missing fragments from the repair packets held.
    fn restore(&mut self) {
        let Some(full) = self.repairs.iter().flatten().map(Vec::len).next() else {
            return;
        };
        if let Some(layout) = Layout::new(self.parts.len()) {
            let restored = layout.restore(&mut self.parts, &self.repairs, full, self.last_len);
            self.arrived += restored;
            if restored > 0 {
                self.quiet_reports = 0;
            }
        }
    }

    /// Fragments after the highest one held.
    fn unseen_tail(&self) -> usize {
        self.parts.iter().rev().take_while(|p| p.is_none()).count()
    }
}

/// Reports of what is still missing made on the receiver's own clock, per
/// arrival: after that the sender's timeout is all there is.
const MAX_QUIET_REPORTS: u8 = 3;
/// A burst is only taken to have ended early if no more than this many
/// fragments are still to come: more than that is left to the sender's
/// timeout, since a wrong guess has them all sent twice.
const QUIET_TAIL_MAX: usize = 16;

/// Which fragments of an instruction a receiver holds (for selective
/// retransmission): `have[i]` for fragment `i`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub id: u64,
    pub have: Vec<bool>,
}

impl Report {
    pub fn write(&self, w: &mut Writer) {
        w.varint(self.id).varint(self.have.len() as u64);
        for chunk in self.have.chunks(8) {
            let mut b = 0u8;
            for (i, &h) in chunk.iter().enumerate() {
                b |= u8::from(h) << i;
            }
            w.u8(b);
        }
    }

    /// # Errors
    /// Fails on malformed input.
    pub fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let id = r.varint()?;
        let n = r.varint()?;
        if n > MAX_FRAGMENTS {
            return Err(WireError::Invalid("report too long"));
        }
        let n = n as usize;
        let bytes = r.take(n.div_ceil(8))?;
        let have = (0..n).map(|i| bytes[i / 8] & (1 << (i % 8)) != 0).collect();
        Ok(Self { id, have })
    }

    /// Whether the gaps look like random loss: a missing fragment with a
    /// later one, other than the last, that arrived. A burst that
    /// overflows a queue loses its tail instead (and the last fragment
    /// then arrives alone, as the sender's probe), which more datagrams
    /// would only make worse.
    #[must_use]
    pub fn shows_random_loss(&self) -> bool {
        let body = &self.have[..self.have.len().saturating_sub(1)];
        body.iter()
            .position(|h| !*h)
            .is_some_and(|gap| body[gap..].iter().any(|h| *h))
    }

    /// Indices of the fragments not yet received.
    pub fn missing(&self) -> impl Iterator<Item = usize> + '_ {
        self.have
            .iter()
            .enumerate()
            .filter(|(_, h)| !**h)
            .map(|(i, _)| i)
    }
}

/// Reassembles fragments; tolerant of loss, reordering and duplication.
#[derive(Debug, Default)]
pub struct Assembler {
    partial: Vec<Partial>,
    clock: u64,
    completed: Vec<u64>,
    /// The longest wait between two fragments of the last instruction
    /// completed: how fast the link delivers a burst.
    burst_gap: Option<u64>,
}

impl Assembler {
    /// Whether `id` is a multi-fragment instruction already delivered.
    #[must_use]
    pub fn delivered(&self, id: u64) -> bool {
        id != SINGLE_ID && self.completed.contains(&id)
    }

    /// Whether a fragment of an instruction not yet whole arrived within
    /// the last `recent` ms.
    #[must_use]
    pub fn in_progress(&self, now: u64, recent: u64) -> bool {
        self.partial
            .iter()
            .any(|p| now.saturating_sub(p.last_arrival) < recent)
    }

    /// Drop any incomplete instruction older than `id`: a newer one has
    /// been applied directly, so those are no longer needed.
    pub fn discard_before(&mut self, id: u64) {
        self.partial.retain(|p| p.id >= id);
    }

    /// What we hold of the oldest incomplete instruction whose gaps can
    /// be believed: its last fragment has arrived (fragments go out in
    /// order, so the gaps are losses, or reordering, which the sender
    /// allows for), or nothing of it has arrived for long enough that the
    /// rest of the burst must be lost ([`Assembler::quiet_deadline`]).
    #[must_use]
    pub fn report(&self) -> Option<Report> {
        let p = self
            .partial
            .iter()
            .filter(|p| p.ended || p.quiet_reports > 0)
            .min_by_key(|p| p.id)?;
        Some(Report {
            id: p.id,
            have: p.parts.iter().map(Option::is_some).collect(),
        })
    }

    fn deadline_of(&self, p: &Partial, srtt: u64) -> Option<u64> {
        if p.quiet_reports >= MAX_QUIET_REPORTS {
            return None;
        }
        // Long enough for a report to bring the missing fragments.
        let answer = srtt * 3 / 2 + 20;
        if p.quiet_reports > 0 {
            return Some(p.last_quiet_report + answer);
        }
        if p.ended {
            // Reported when the last packet of the send arrived.
            return Some(p.last_arrival + answer);
        }
        if p.unseen_tail() > QUIET_TAIL_MAX {
            return None;
        }
        // Several fragment times, as this burst or the one before showed
        // them; without either, a round trip.
        let gap = p.max_gap.max(self.burst_gap.unwrap_or(0));
        let quiet = if p.arrived < 2 && self.burst_gap.is_none() {
            srtt.max(50)
        } else {
            (3 * gap).max(srtt / 2).max(20)
        };
        Some(p.last_arrival + quiet)
    }

    /// When to tell the sender what is missing because nothing more is
    /// arriving: the burst's tail was lost (the last fragment with it, or
    /// no report would be owed to a timer), or a report, or the fragments
    /// sent in answer to one, were. `srtt` is the round trip in ms.
    ///
    /// The sender's own timeout covers all of these, but it has to be
    /// long enough for an ack that the receiver may hold back, and the
    /// receiver sees a burst stop within a few fragment times.
    #[must_use]
    pub fn quiet_deadline(&self, srtt: u64) -> Option<u64> {
        self.partial
            .iter()
            .filter_map(|p| self.deadline_of(p, srtt))
            .min()
    }

    /// The quiet deadline passed: [`Assembler::report`] now reports.
    pub fn quiet_report(&mut self, now: u64, srtt: u64) {
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in self.partial.iter().enumerate() {
            if let Some(d) = self.deadline_of(p, srtt)
                && d <= now
                && best.is_none_or(|(_, id)| p.id < id)
            {
                best = Some((i, p.id));
            }
        }
        if let Some((i, _)) = best {
            let p = &mut self.partial[i];
            p.quiet_reports += 1;
            p.last_quiet_report = now;
        }
    }

    /// Add a fragment that arrived at `now` (ms). Returns the decoded
    /// instruction once complete.
    ///
    /// # Errors
    /// Returns an error if a completed instruction fails to decode.
    pub fn add(&mut self, frag: Fragment, now: u64) -> WireResult<Option<Instruction>> {
        self.clock += 1;
        if frag.id == SINGLE_ID {
            // Complete in itself; duplicates are caught by the transport.
            return Instruction::decode(&frag.data).map(Some);
        }
        if self.completed.contains(&frag.id) {
            return Ok(None); // duplicate of something we already delivered
        }
        let idx = usize::try_from(frag.index).map_err(|_| WireError::Invalid("index"))?;
        let total = usize::try_from(frag.total).map_err(|_| WireError::Invalid("count"))?;
        // A repair packet's place among them, if it is one.
        let repair = match idx.checked_sub(total) {
            None => None,
            Some(p) => {
                let count = Layout::new(total).map_or(0, Layout::repairs);
                if !frag.repairs || p >= count {
                    return Err(WireError::Invalid("fragment beyond end"));
                }
                Some((p, count))
            }
        };
        let pos = if let Some(p) = self.partial.iter().position(|p| p.id == frag.id) {
            p
        } else {
            if self.partial.len() >= MAX_PARTIAL {
                // Evict the least recently touched partial instruction.
                if let Some((oldest, _)) = self
                    .partial
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, p)| p.touched)
                {
                    self.partial.swap_remove(oldest);
                }
            }
            self.partial.push(Partial {
                id: frag.id,
                parts: vec![None; total],
                arrived: 0,
                touched: 0,
                last_arrival: now,
                max_gap: 0,
                quiet_reports: 0,
                last_quiet_report: 0,
                ended: false,
                repairs: Vec::new(),
                last_len: 0,
            });
            self.partial.len() - 1
        };
        let p = &mut self.partial[pos];
        if p.parts.len() != total {
            return Err(WireError::Invalid("inconsistent fragment count"));
        }
        p.touched = self.clock;
        p.max_gap = p.max_gap.max(now.saturating_sub(p.last_arrival));
        p.last_arrival = now;
        p.ended |= frag.ends_burst();
        if let Some((at, count)) = repair {
            let mut r = Reader::new(&frag.data);
            p.last_len = usize::try_from(r.varint()?).map_err(|_| WireError::Invalid("length"))?;
            p.repairs.resize(count, None);
            p.repairs[at] = Some(r.rest().to_vec());
        } else if p.parts[idx].is_none() {
            p.parts[idx] = Some(frag.data);
            p.arrived += 1;
            p.quiet_reports = 0;
        }
        if p.arrived != total {
            p.restore();
        }
        if p.arrived != total {
            return Ok(None);
        }
        let done = self.partial.swap_remove(pos);
        self.burst_gap = Some(done.max_gap);
        self.completed.push(done.id);
        if self.completed.len() > 16 {
            self.completed.remove(0);
        }
        let encoded: Vec<u8> = done.parts.into_iter().flatten().flatten().collect();
        Instruction::decode(&encoded).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(n: u64, size: usize) -> Instruction {
        // Pseudo-random, poorly compressible payload.
        let mut x: u32 = 0x1234_5678 ^ (n as u32);
        let diff = (0..size)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x & 0xff) as u8
            })
            .collect();
        Instruction {
            old_num: n,
            new_num: n + 1,
            throwaway_num: n,
            diff,
        }
    }

    #[test]
    fn roundtrip_with_loss_across_retransmissions() {
        let mut f = Fragmenter::default();
        let i = inst(3, 5000);
        let a = f.fragment(&i, 500);
        let b = f.fragment(&i, 500);
        assert!(a.len() > 5);
        assert_eq!(a[0].id, b[0].id, "same diff must reuse the id");

        let mut asm = Assembler::default();
        // First transmission: odd fragments lost. Second: even ones lost.
        for fr in a.iter().filter(|f| f.index % 2 == 0) {
            assert_eq!(asm.add(fr.clone(), 0), Ok(None));
        }
        let mut got = None;
        for fr in b.iter().filter(|f| f.index % 2 == 1).rev() {
            if let Some(x) = asm.add(fr.clone(), 0).expect("decode") {
                got = Some(x);
            }
        }
        assert_eq!(got, Some(i));
    }

    #[test]
    fn new_diff_new_id_and_interleaving() {
        let mut f = Fragmenter::default();
        let a = f.fragment(&inst(1, 3000), 400);
        let b = f.fragment(&inst(2, 3000), 400);
        assert_ne!(a[0].id, b[0].id);
        let mut asm = Assembler::default();
        let mut done = 0;
        for (x, y) in a.iter().zip(b.iter()) {
            done += usize::from(asm.add(x.clone(), 0).expect("ok").is_some());
            done += usize::from(asm.add(y.clone(), 0).expect("ok").is_some());
        }
        assert_eq!(done, 2);
    }

    #[test]
    fn an_encoding_is_kept_for_its_own_instruction_only() {
        let mut f = Fragmenter::default();
        let a = inst(1, 3000);
        let len = f.encoded_len(&a);
        let frags = f.fragment(&a, 400);
        assert_eq!(frags.iter().map(|x| x.data.len()).sum::<usize>(), len);
        // Asked about one instruction, then given another of the same
        // length to send.
        let mut b = inst(2, 3000);
        f.encoded_len(&a);
        let sent = f.fragment(&b, 400);
        let mut asm = Assembler::default();
        let mut got = None;
        for fr in sent {
            got = asm.add(fr, 0).expect("add");
        }
        assert_eq!(got.as_ref(), Some(&b));
        // And the same numbers with other content, not asked about first.
        b.diff.reverse();
        let mut got = None;
        for mut fr in f.fragment(&b, 400) {
            fr.id += 100; // (the id is the same: a fresh assembly)
            got = asm.add(fr, 0).expect("add");
        }
        assert_eq!(got, Some(b));
    }

    #[test]
    fn the_usual_state_numbers_take_no_bytes() {
        let inst = |old_num, new_num, throwaway_num| Instruction {
            old_num,
            new_num,
            throwaway_num,
            diff: b"x".to_vec(),
        };
        // The next state from the acknowledged one: a keystroke, an echo.
        assert_eq!(inst(5, 6, 5).encode().len(), 3);
        for i in [
            inst(5, 6, 5),
            inst(5, 6, 3),
            inst(5, 9, 5),
            inst(300, 302, 200),
            inst(7, u64::MAX, 7),
        ] {
            assert_eq!(Instruction::decode(&i.encode()), Ok(i));
        }
        // A flag this version does not know.
        let mut bytes = inst(5, 6, 5).encode();
        bytes[0] |= 1 << 3;
        assert!(Instruction::decode(&bytes).is_err());
    }

    #[test]
    fn empty_and_compressible() {
        let mut f = Fragmenter::default();
        let i = Instruction {
            old_num: 0,
            new_num: 1,
            throwaway_num: 0,
            diff: vec![b'a'; 10_000],
        };
        let frags = f.fragment(&i, 1000);
        assert_eq!(
            frags.len(),
            1,
            "highly compressible diff fits in one fragment"
        );
        let mut asm = Assembler::default();
        assert_eq!(asm.add(frags[0].clone(), 0), Ok(Some(i)));
    }

    #[test]
    fn reports_name_the_missing_fragments() {
        let mut f = Fragmenter::default();
        let frags = f.fragment(&inst(9, 6000), 500);
        let mut asm = Assembler::default();
        for fr in frags.iter().filter(|f| f.index != 3 && f.index != 7) {
            assert_eq!(asm.add(fr.clone(), 0), Ok(None));
        }
        let report = asm.report().expect("report");
        assert_eq!(report.id, frags[0].id);
        assert_eq!(report.missing().collect::<Vec<_>>(), vec![3, 7]);
        let mut w = Writer::new();
        report.write(&mut w);
        let buf = w.finish();
        assert_eq!(Report::read(&mut Reader::new(&buf)), Ok(report));
        // Filling the gaps completes it and clears the report.
        asm.add(frags[3].clone(), 0).expect("ok");
        assert!(asm.add(frags[7].clone(), 0).expect("ok").is_some());
        assert!(asm.report().is_none());
    }

    #[test]
    fn random_loss_and_a_dropped_tail_look_different() {
        let report = |have: &[u8]| Report {
            id: 1,
            have: have.iter().map(|&h| h == 1).collect(),
        };
        // A gap with a later fragment (not the last) that arrived.
        assert!(report(&[1, 0, 1, 1, 1, 1]).shows_random_loss());
        assert!(report(&[0, 1, 1, 0, 0, 1]).shows_random_loss());
        // A missing tail, with the last fragment (a probe) or without.
        assert!(!report(&[1, 1, 1, 0, 0, 1]).shows_random_loss());
        assert!(!report(&[1, 1, 1, 0, 0, 0]).shows_random_loss());
        assert!(!report(&[1, 1, 1, 1, 1, 1]).shows_random_loss());
        assert!(!report(&[1]).shows_random_loss());
        assert!(!report(&[]).shows_random_loss());
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut asm = Assembler::default();
        let frag = |id, index, total, data: &[u8]| Fragment {
            id,
            index,
            total,
            repairs: false,
            data: data.to_vec(),
        };
        // Complete, and not an instruction.
        assert!(asm.add(frag(1, 0, 1, &[1, 2, 3, 4]), 0).is_err());
        assert_eq!(asm.add(frag(2, 5, 6, &[]), 0), Ok(None));
        // Another count for the same instruction; an index past the end.
        assert!(asm.add(frag(2, 7, 8, &[]), 0).is_err());
        assert!(asm.add(frag(3, 4, 4, &[]), 0).is_err());
        // On the wire: an index past the count, a count of one with an id.
        for header in [&[4 << 4, 9, 4][..], &[0, 9, 1]] {
            assert!(Fragment::read(&mut Reader::new(header)).is_err());
        }
    }

    #[test]
    fn every_fragment_says_how_many_there_are() {
        let mut f = Fragmenter::default();
        let frags = f.fragment(&inst(4, 3000), 500);
        assert!(frags.len() > 5);
        for fr in &frags {
            let mut w = Writer::new();
            let note = Some((0xbeef, 3));
            fr.write(&mut w, FLAG_NO_BASE, note);
            assert_eq!(
                Fragment::read(&mut Reader::new(&w.finish())),
                Ok((fr.clone(), FLAG_NO_BASE | FLAG_LOSS, note))
            );
        }
        assert!(frags.last().expect("some").last() && !frags[0].last());
        // A whole instruction in one packet: one byte of header.
        let one = f.fragment(&inst(5, 10), 500);
        let mut w = Writer::new();
        one[0].write(&mut w, 0, None);
        assert_eq!(w.finish().len(), one[0].data.len() + 1);
    }

    #[test]
    fn a_lost_tail_is_reported_once_the_burst_has_stopped() {
        let mut f = Fragmenter::default();
        let frags = f.fragment(&inst(9, 6000), 500);
        let n = frags.len();
        let srtt = 80;
        let mut asm = Assembler::default();
        // One fragment every 6 ms; 2 is lost, and so are the last two.
        for fr in frags.iter().filter(|f| f.index != 2).take(n - 3) {
            assert_eq!(asm.add(fr.clone(), 1000 + 6 * fr.index), Ok(None));
            // Mid-burst nothing is known to be missing.
            assert!(asm.report().is_none());
        }
        let last_arrival = 1000 + 6 * (n as u64 - 3);
        // Quiet for half a round trip (longer than several fragment
        // times): the burst is over.
        assert_eq!(asm.quiet_deadline(srtt), Some(last_arrival + 40));
        asm.quiet_report(last_arrival + 40, srtt);
        let report = asm.report().expect("report");
        assert_eq!(report.have.len(), n);
        assert_eq!(report.missing().collect::<Vec<_>>(), vec![2, n - 2, n - 1]);
        // The gap at 2 has later fragments that arrived: no queue drops
        // from the middle of a burst.
        assert!(report.shows_random_loss());
        // If nothing comes of it (the report lost, or what it brought),
        // again after time for an answer, a few times.
        let again = asm.quiet_deadline(srtt).expect("again");
        assert_eq!(again, last_arrival + 40 + 140);
        asm.quiet_report(again, srtt);
        asm.quiet_report(again + 140, srtt);
        assert_eq!(asm.quiet_deadline(srtt), None);
        // A fragment arriving starts over; the last one makes the report
        // owed at once, and the timer only repeats it.
        assert_eq!(asm.add(frags[n - 1].clone(), 2000), Ok(None));
        assert_eq!(asm.report().expect("report").missing().count(), 2);
        assert_eq!(asm.quiet_deadline(srtt), Some(2000 + 140));
        asm.add(frags[2].clone(), 2001).expect("ok");
        assert!(asm.add(frags[n - 2].clone(), 2002).expect("ok").is_some());
        assert!(asm.report().is_none() && asm.quiet_deadline(srtt).is_none());
    }

    #[test]
    fn repair_packets_restore_lost_fragments() {
        let mut f = Fragmenter::default();
        let i = inst(9, 2700);
        let frags = f.fragment(&i, 500);
        assert_eq!(frags.len(), 6);
        let sent = Fragmenter::with_repairs(&frags);
        assert_eq!(sent.len(), 8);
        // Each as it goes on the wire and comes off it.
        let wire = |fr: &Fragment| {
            let mut w = Writer::new();
            fr.write(&mut w, 0, None);
            Fragment::read(&mut Reader::new(&w.finish()))
                .expect("read")
                .0
        };
        // Any two of the eight lost: the instruction arrives whole, at
        // the latest with the last packet.
        for a in 0..8 {
            for b in a + 1..8 {
                let mut asm = Assembler::default();
                let mut got = None;
                for fr in sent.iter().filter(|fr| fr.index != a && fr.index != b) {
                    assert!(got.is_none(), "{a} {b}: complete before the end");
                    // Nothing is reported missing while more is coming.
                    assert!(asm.report().is_none(), "{a} {b}");
                    got = asm.add(wire(fr), 0).expect("add");
                }
                assert_eq!(got.as_ref(), Some(&i), "lost {a} and {b}");
            }
        }
        // Three lost: what is still missing is reported when the last
        // packet has arrived, not when the last fragment has.
        let mut asm = Assembler::default();
        for fr in sent.iter().filter(|fr| ![1, 3, 4].contains(&fr.index)) {
            assert!(asm.report().is_none());
            assert_eq!(asm.add(wire(fr), 0), Ok(None));
        }
        let report = asm.report().expect("report");
        assert_eq!(report.have.len(), 6);
        assert_eq!(report.missing().collect::<Vec<_>>(), vec![1, 3, 4]);
        // One of them sent again is enough: the other two are restored.
        assert_eq!(asm.add(wire(&frags[3]), 0), Ok(Some(i)));
        // A repair packet the layout has no place for.
        let mut asm = Assembler::default();
        let mut stray = sent[7].clone();
        stray.index = 8;
        assert!(asm.add(stray, 0).is_err());
    }

    #[test]
    fn a_long_unseen_tail_is_left_to_the_sender() {
        let mut f = Fragmenter::default();
        let frags = f.fragment(&inst(9, 40_000), 500);
        assert!(frags.len() > 2 * QUIET_TAIL_MAX);
        let mut asm = Assembler::default();
        asm.add(frags[0].clone(), 0).expect("ok");
        asm.add(frags[1].clone(), 5).expect("ok");
        // A stall here may be the link's: guessing wrong would have most
        // of the update sent twice.
        assert_eq!(asm.quiet_deadline(80), None);
        assert!(asm.report().is_none());
    }
}
