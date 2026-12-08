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
const MAX_PARTIAL: usize = 4;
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
    /// Wire form: one byte (protocol version << 4 | compression), the old
    /// state number, then the new and throwaway numbers as differences from
    /// it (usually one byte each), then the diff, compressed when that helps.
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
        w.u8((PROTOCOL_VERSION << 4) | u8::from(compressed.is_some()))
            .varint(self.old_num)
            .varint(self.new_num.wrapping_sub(self.old_num))
            .varint(self.old_num.wrapping_sub(self.throwaway_num))
            .raw(compressed.as_deref().unwrap_or(&self.diff));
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
        let old_num = r.varint()?;
        let new_num = old_num.wrapping_add(r.varint()?);
        let throwaway_num = old_num.wrapping_sub(r.varint()?);
        let body = r.rest();
        let diff = match flags & 0x0f {
            0 => body.to_vec(),
            1 => miniz_oxide::inflate::decompress_to_vec_with_limit(body, MAX_INSTRUCTION_BYTES)
                .map_err(|_| WireError::Invalid("bad compressed instruction"))?,
            _ => return Err(WireError::Invalid("unknown compression")),
        };
        Ok(Self {
            old_num,
            new_num,
            throwaway_num,
            diff,
        })
    }
}

/// One datagram's worth of an encoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub id: u64,
    pub index: u64,
    pub last: bool,
    pub data: Vec<u8>,
}

impl Fragment {
    /// The fragment's data runs to the end of the packet. A whole
    /// instruction in one packet (keystrokes, echoes) carries no id: it
    /// needs no reassembly.
    pub fn write(&self, w: &mut Writer) {
        let single = self.index == 0 && self.last;
        w.varint((self.index << 2) | (u64::from(self.last) << 1) | u64::from(single));
        if !single {
            w.varint(self.id);
        }
        w.raw(&self.data);
    }

    /// # Errors
    /// Fails on malformed input.
    pub fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let v = r.varint()?;
        let single = v & 1 == 1;
        let id = if single { SINGLE_ID } else { r.varint()? };
        let index = v >> 2;
        if index >= MAX_FRAGMENTS || (single && index != 0) {
            return Err(WireError::Invalid("bad fragment header"));
        }
        let data = std::mem::replace(r, Reader::new(&[])).rest().to_vec();
        Ok(Self {
            id,
            index,
            last: v & 2 == 2 || single,
            data,
        })
    }

    /// Worst-case header bytes added by [`Fragment::write`].
    pub const MAX_HEADER: usize = 10 + 3;
}

/// Splits instructions into fragments, reusing the instruction id when the
/// same diff is re-sent.
#[derive(Debug, Default)]
pub struct Fragmenter {
    next_id: u64,
    last_key: Option<(u64, u64, usize, u64)>,
}

impl Fragmenter {
    /// Fragment `inst` into pieces of at most `max_data` bytes.
    pub fn fragment(&mut self, inst: &Instruction, max_data: usize) -> Vec<Fragment> {
        let max_data = max_data.max(1);
        // The id identifies "this diff from old_num to new_num". The diff
        // content is a pure function of the two states, so keying on the
        // numbers (plus length as a cheap sanity check) is enough.
        let key = (
            inst.old_num,
            inst.new_num,
            inst.diff.len(),
            inst.throwaway_num,
        );
        if self.last_key != Some(key) {
            self.next_id += 1;
            self.last_key = Some(key);
        }
        let encoded = inst.encode();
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
                last: i + 1 == n,
                data: c.to_vec(),
            })
            .collect()
    }
}

#[derive(Debug)]
struct Partial {
    id: u64,
    parts: Vec<Option<Vec<u8>>>,
    total: Option<usize>,
    arrived: usize,
    touched: u64,
}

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
}

impl Assembler {
    /// Whether `id` is a multi-fragment instruction already delivered.
    #[must_use]
    pub fn delivered(&self, id: u64) -> bool {
        id != SINGLE_ID && self.completed.contains(&id)
    }
    /// What we hold of the most recent incomplete instruction whose last
    /// fragment has arrived. Fragments go out in order, so the gaps are
    /// losses (or reordering, which the sender allows for). If the last
    /// one is lost the sender times out and probes with it.
    #[must_use]
    pub fn report(&self) -> Option<Report> {
        let p = self.partial.iter().max_by_key(|p| p.touched)?;
        let total = p.total?;
        Some(Report {
            id: p.id,
            have: (0..total)
                .map(|i| p.parts.get(i).is_some_and(Option::is_some))
                .collect(),
        })
    }

    /// Add a fragment. Returns the decoded instruction once complete.
    ///
    /// # Errors
    /// Returns an error if a completed instruction fails to decode.
    pub fn add(&mut self, frag: Fragment) -> WireResult<Option<Instruction>> {
        self.clock += 1;
        if frag.id == SINGLE_ID {
            // Complete in itself; duplicates are caught by the transport.
            return Instruction::decode(&frag.data).map(Some);
        }
        if self.completed.contains(&frag.id) {
            return Ok(None); // duplicate of something we already delivered
        }
        let idx = usize::try_from(frag.index).map_err(|_| WireError::Invalid("index"))?;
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
                parts: Vec::new(),
                total: None,
                arrived: 0,
                touched: 0,
            });
            self.partial.len() - 1
        };
        let p = &mut self.partial[pos];
        p.touched = self.clock;
        if frag.last {
            match p.total {
                Some(t) if t != idx + 1 => {
                    return Err(WireError::Invalid("inconsistent fragment count"));
                }
                _ => {}
            }
            if p.parts.len() > idx + 1 {
                return Err(WireError::Invalid("fragment beyond end"));
            }
            p.total = Some(idx + 1);
        }
        if let Some(t) = p.total
            && idx >= t
        {
            return Err(WireError::Invalid("fragment beyond end"));
        }
        if p.parts.len() <= idx {
            p.parts.resize(idx + 1, None);
        }
        if p.parts[idx].is_none() {
            p.parts[idx] = Some(frag.data);
            p.arrived += 1;
        }
        if p.total != Some(p.arrived) {
            return Ok(None);
        }
        let done = self.partial.swap_remove(pos);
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
            assert_eq!(asm.add(fr.clone()), Ok(None));
        }
        let mut got = None;
        for fr in b.iter().filter(|f| f.index % 2 == 1).rev() {
            if let Some(x) = asm.add(fr.clone()).expect("decode") {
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
            done += usize::from(asm.add(x.clone()).expect("ok").is_some());
            done += usize::from(asm.add(y.clone()).expect("ok").is_some());
        }
        assert_eq!(done, 2);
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
        assert_eq!(asm.add(frags[0].clone()), Ok(Some(i)));
    }

    #[test]
    fn reports_name_the_missing_fragments() {
        let mut f = Fragmenter::default();
        let frags = f.fragment(&inst(9, 6000), 500);
        let mut asm = Assembler::default();
        for fr in frags.iter().filter(|f| f.index != 3 && f.index != 7) {
            assert_eq!(asm.add(fr.clone()), Ok(None));
        }
        let report = asm.report().expect("report");
        assert_eq!(report.id, frags[0].id);
        assert_eq!(report.missing().collect::<Vec<_>>(), vec![3, 7]);
        let mut w = Writer::new();
        report.write(&mut w);
        let buf = w.finish();
        assert_eq!(Report::read(&mut Reader::new(&buf)), Ok(report));
        // Filling the gaps completes it and clears the report.
        asm.add(frags[3].clone()).expect("ok");
        assert!(asm.add(frags[7].clone()).expect("ok").is_some());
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
        let r = asm.add(Fragment {
            id: 1,
            index: 0,
            last: true,
            data: vec![1, 2, 3, 4],
        });
        assert!(r.is_err());
        let r = asm.add(Fragment {
            id: 2,
            index: 5,
            last: true,
            data: vec![],
        });
        assert_eq!(r, Ok(None));
        let r = asm.add(Fragment {
            id: 2,
            index: 7,
            last: false,
            data: vec![],
        });
        assert!(r.is_err());
    }
}
