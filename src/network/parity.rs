//! Repair packets for an instruction sent as several fragments.
//!
//! On a link that loses datagrams at random, an instruction of several
//! fragments rarely arrives whole, and every gap costs a round trip to
//! report and fill. A few repair packets sent right behind the fragments
//! fill most gaps with no round trip: the fragments are split into groups
//! of at most [`GROUP_MAX`], and each group gets one packet that restores
//! any one of its fragments (their XOR) or, for groups of more than
//! three, two packets that restore any two (the XOR and a weighted sum
//! over GF(2^8), as RAID 6 does). Six fragments and two repair packets
//! survive any two losses among the eight: at 10% loss that is 96% of
//! the time, against 53% for the six alone and 94% for sending all six
//! twice.
//!
//! Fragment `i` of `n` belongs to group `i % groups`, so a run of
//! consecutive losses is spread over the groups. The layout is a function
//! of `n` alone: the receiver needs no description of it.

/// Fragments per group at most.
pub const GROUP_MAX: usize = 6;

/// Which fragments each repair packet covers, for an instruction of `n`
/// fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    n: usize,
    groups: usize,
}

/// What a repair packet holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The XOR of the group's fragments.
    Xor,
    /// The sum of the group's fragments, the `k`th times `2^k` in
    /// GF(2^8).
    Weighted,
}

impl Layout {
    /// `None` for fewer than two fragments: nothing to repair.
    #[must_use]
    pub const fn new(n: usize) -> Option<Self> {
        if n < 2 {
            return None;
        }
        Some(Self {
            n,
            groups: n.div_ceil(GROUP_MAX),
        })
    }

    const fn size(self, group: usize) -> usize {
        (self.n - group).div_ceil(self.groups)
    }

    const fn packets(self, group: usize) -> usize {
        if self.size(group) > 3 { 2 } else { 1 }
    }

    /// How many repair packets there are.
    #[must_use]
    pub fn repairs(self) -> usize {
        (0..self.groups).map(|g| self.packets(g)).sum()
    }

    /// The group and kind of repair packet `p`.
    fn repair(self, mut p: usize) -> Option<(usize, Kind)> {
        for group in 0..self.groups {
            match p {
                0 => return Some((group, Kind::Xor)),
                1 if self.packets(group) == 2 => return Some((group, Kind::Weighted)),
                _ => p = p.checked_sub(self.packets(group))?,
            }
        }
        None
    }

    fn members(self, group: usize) -> impl Iterator<Item = usize> {
        (group..self.n).step_by(self.groups)
    }

    /// The repair packets for `fragments` (all but the last of one
    /// length, the last no longer), each as long as the longest fragment
    /// it covers.
    #[must_use]
    pub fn encode(self, fragments: &[&[u8]]) -> Vec<Vec<u8>> {
        debug_assert_eq!(fragments.len(), self.n);
        (0..self.repairs())
            .filter_map(|p| self.repair(p))
            .map(|(group, kind)| {
                let len = self
                    .members(group)
                    .map(|i| fragments[i].len())
                    .max()
                    .unwrap_or(0);
                let mut out = vec![0; len];
                for (k, i) in self.members(group).enumerate() {
                    let weight = match kind {
                        Kind::Xor => 1,
                        Kind::Weighted => exp(k),
                    };
                    add_scaled(&mut out, fragments[i], weight);
                }
                out
            })
            .collect()
    }

    /// Restores what can be restored of the missing `fragments` from the
    /// `repairs` that arrived. A restored fragment is `full` bytes long,
    /// the last one `last` bytes. Returns how many were restored.
    pub fn restore(
        self,
        fragments: &mut [Option<Vec<u8>>],
        repairs: &[Option<Vec<u8>>],
        full: usize,
        last: usize,
    ) -> usize {
        if fragments.len() != self.n || repairs.len() != self.repairs() || last > full {
            return 0;
        }
        let mut restored = 0;
        let mut p = 0;
        for group in 0..self.groups {
            let xor = repairs[p].as_deref();
            let weighted = if self.packets(group) == 2 {
                repairs[p + 1].as_deref()
            } else {
                None
            };
            p += self.packets(group);
            // (place in the group, fragment index) of what is missing.
            let missing: Vec<(usize, usize)> = self
                .members(group)
                .enumerate()
                .filter(|&(_, i)| fragments[i].is_none())
                .collect();
            // What the group's held fragments leave of a repair packet.
            let rest = |repair: &[u8], kind: Kind| -> Option<Vec<u8>> {
                if repair.len() != full {
                    return None;
                }
                let mut out = repair.to_vec();
                for (k, i) in self.members(group).enumerate() {
                    if let Some(held) = &fragments[i] {
                        if held.len() > full {
                            return None;
                        }
                        let weight = match kind {
                            Kind::Xor => 1,
                            Kind::Weighted => exp(k),
                        };
                        add_scaled(&mut out, held, weight);
                    }
                }
                Some(out)
            };
            let found: Vec<Vec<u8>> = match (missing.as_slice(), xor, weighted) {
                (&[_], Some(x), _) => rest(x, Kind::Xor).into_iter().collect(),
                (&[(k, _)], None, Some(w)) => rest(w, Kind::Weighted)
                    .map(|mut q| {
                        // q = 2^k d
                        scale(&mut q, inverse(exp(k)));
                        q
                    })
                    .into_iter()
                    .collect(),
                (&[(a, _), (b, _)], Some(x), Some(w)) => {
                    match (rest(x, Kind::Xor), rest(w, Kind::Weighted)) {
                        (Some(sum), Some(mut q)) => {
                            // d_a + d_b = sum; 2^a d_a + 2^b d_b = q, so
                            // d_a (2^a + 2^b) = q + 2^b sum.
                            add_scaled(&mut q, &sum, exp(b));
                            scale(&mut q, inverse(exp(a) ^ exp(b)));
                            let mut other = sum;
                            add_scaled(&mut other, &q, 1);
                            vec![q, other]
                        }
                        _ => Vec::new(),
                    }
                }
                _ => Vec::new(),
            };
            for (&(_, i), mut data) in missing.iter().zip(found) {
                data.truncate(if i + 1 == self.n { last } else { full });
                fragments[i] = Some(data);
                restored += 1;
            }
        }
        restored
    }
}

// GF(2^8) with the polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d), in which
// 2 generates every nonzero element.

const fn tables() -> ([u8; 255], [u8; 256]) {
    let mut exp = [0u8; 255];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        // Both fit: x < 256 and i < 255.
        #[allow(clippy::cast_possible_truncation)]
        {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
        }
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    (exp, log)
}

const TABLES: ([u8; 255], [u8; 256]) = tables();

/// `2^k`.
const fn exp(k: usize) -> u8 {
    TABLES.0[k % 255]
}

const fn multiply(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    exp(TABLES.1[a as usize] as usize + TABLES.1[b as usize] as usize)
}

/// `1 / a` for nonzero `a` (0 for 0, which no caller asks).
const fn inverse(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    exp(255 - TABLES.1[a as usize] as usize)
}

/// `out += weight * data`, `data` taken as zero past its end.
fn add_scaled(out: &mut [u8], data: &[u8], weight: u8) {
    for (o, d) in out.iter_mut().zip(data) {
        *o ^= multiply(*d, weight);
    }
}

fn scale(out: &mut [u8], weight: u8) {
    for o in out {
        *o = multiply(*o, weight);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize, full: usize, last: usize) -> Vec<Vec<u8>> {
        let mut x: u32 = 0x9e37_79b9;
        (0..n)
            .map(|i| {
                (0..if i + 1 == n { last } else { full })
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        (x & 0xff) as u8
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_field_is_a_field() {
        for a in 1..=255u8 {
            assert_eq!(multiply(a, inverse(a)), 1, "{a}");
            assert_eq!(multiply(a, 1), a);
        }
        // 2 generates all 255 nonzero elements.
        let mut seen = [false; 256];
        for k in 0..255 {
            assert!(!std::mem::replace(&mut seen[usize::from(exp(k))], true));
        }
        assert_eq!(multiply(multiply(3, 7), 11), multiply(3, multiply(7, 11)));
    }

    #[test]
    fn layouts() {
        assert_eq!(Layout::new(1), None);
        let repairs = |n| Layout::new(n).expect("layout").repairs();
        // One packet for two or three fragments, two for four to six,
        // then groups of at most six.
        assert_eq!(
            [repairs(2), repairs(3), repairs(4), repairs(6)],
            [1, 1, 2, 2]
        );
        assert_eq!(
            [repairs(7), repairs(12), repairs(13), repairs(16)],
            [3, 4, 6, 6]
        );
        for n in 2..200 {
            let l = Layout::new(n).expect("layout");
            let mut covered = vec![0; n];
            for g in 0..l.groups {
                assert!((2..=GROUP_MAX).contains(&l.size(g)), "{n} group {g}");
                assert_eq!(l.members(g).count(), l.size(g));
                for i in l.members(g) {
                    covered[i] += 1;
                }
            }
            assert!(covered.iter().all(|&c| c == 1), "{n}");
            assert!((0..l.repairs()).all(|p| l.repair(p).is_some()));
            assert_eq!(l.repair(l.repairs()), None);
        }
    }

    /// Every way of losing packets of an instruction of `n` fragments:
    /// exactly what the layout promises is restored, byte for byte.
    #[test]
    fn restores_one_or_two_losses_per_group() {
        for n in 2..=13 {
            let (full, last) = (40, 1 + n % 40);
            let l = Layout::new(n).expect("layout");
            let original = data(n, full, last);
            let slices: Vec<&[u8]> = original.iter().map(Vec::as_slice).collect();
            let repairs = l.encode(&slices);
            let m = repairs.len();
            assert_eq!(m, l.repairs());
            for lost in 0u32..1 << (n + m) {
                // Enough to cover every case of up to three packets lost,
                // and all of them for small n.
                if n > 6 && lost.count_ones() > 3 {
                    continue;
                }
                let mut have: Vec<Option<Vec<u8>>> = original
                    .iter()
                    .enumerate()
                    .map(|(i, d)| (lost & (1 << i) == 0).then(|| d.clone()))
                    .collect();
                let held: Vec<Option<Vec<u8>>> = repairs
                    .iter()
                    .enumerate()
                    .map(|(p, d)| (lost & (1 << (n + p)) == 0).then(|| d.clone()))
                    .collect();
                l.restore(&mut have, &held, full, last);
                // A group is whole again if it lost no more packets (of
                // its fragments and repair packets together) than it has
                // repair packets.
                let mut p = 0;
                for g in 0..l.groups {
                    let lost_here = l.members(g).filter(|&i| lost & (1 << i) != 0).count()
                        + (0..l.packets(g))
                            .filter(|k| lost & (1 << (n + p + k)) != 0)
                            .count();
                    p += l.packets(g);
                    for i in l.members(g) {
                        if lost_here <= l.packets(g) {
                            assert_eq!(
                                have[i].as_ref(),
                                Some(&original[i]),
                                "n {n} lost {lost:b} fragment {i}"
                            );
                        } else if let Some(d) = &have[i] {
                            // Never something else in its place.
                            assert_eq!(d, &original[i], "n {n} lost {lost:b} fragment {i}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn nonsense_restores_nothing() {
        let l = Layout::new(4).expect("layout");
        let original = data(4, 10, 3);
        let slices: Vec<&[u8]> = original.iter().map(Vec::as_slice).collect();
        let repairs: Vec<Option<Vec<u8>>> = l.encode(&slices).into_iter().map(Some).collect();
        let mut have: Vec<Option<Vec<u8>>> = original.iter().cloned().map(Some).collect();
        have[1] = None;
        // A length that is not the fragments', a last fragment longer
        // than the others, the wrong number of repair packets.
        assert_eq!(l.restore(&mut have.clone(), &repairs, 9, 3), 0);
        assert_eq!(l.restore(&mut have.clone(), &repairs, 10, 11), 0);
        assert_eq!(l.restore(&mut have.clone(), &repairs[..1], 10, 3), 0);
        assert_eq!(l.restore(&mut have, &repairs, 10, 3), 1);
        assert_eq!(have[1].as_ref(), Some(&original[1]));
    }
}
