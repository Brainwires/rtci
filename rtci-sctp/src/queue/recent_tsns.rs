//! The TSNs a sender remembers in arrival order up to a fixed number (`RecentTsns`), each taken
//! out by its TSN in O(1): what a SACK's Duplicate TSNs are looked up in, once per duplicate
//! (perf-1: each was a pass over up to 512 and 4096 remembered TSNs, about 4,600 steps for every
//! one of the up to 4,000 duplicates a SACK can list).

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

/// A FIFO of `(tsn, value)` holding at most `cap` entries (the oldest goes when a new one comes
/// with it full), from which the oldest entry of a TSN is taken out by TSN. A TSN may be in it
/// more than once. What a `VecDeque` with `iter().position()` and `remove()` gave, without the
/// pass.
#[derive(Debug, Clone)]
pub(crate) struct RecentTsns<V, const CAP: usize> {
    order: VecDeque<(u32, u64)>,
    live: FxHashMap<u32, VecDeque<(u64, V)>>,
    dead: FxHashSet<u64>,
    next: u64,
    len: usize,
}

impl<V: Copy, const CAP: usize> RecentTsns<V, CAP> {
    pub(crate) fn new() -> Self {
        RecentTsns {
            order: VecDeque::new(),
            live: FxHashMap::default(),
            dead: FxHashSet::default(),
            next: 0,
            len: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Remembers `tsn`, dropping the oldest entry first when full.
    pub(crate) fn push(&mut self, tsn: u32, value: V) {
        if CAP == 0 {
            return;
        }
        if self.len >= CAP {
            self.evict_oldest();
        }
        let seq = self.next;
        self.next += 1;
        self.order.push_back((tsn, seq));
        self.live.entry(tsn).or_default().push_back((seq, value));
        self.len += 1;
        if self.order.len() > 2 * CAP + 16 {
            // Entries taken out stay in `order` until they reach its front; compact.
            let dead = std::mem::take(&mut self.dead);
            self.order.retain(|(_, seq)| !dead.contains(seq));
        }
    }

    fn evict_oldest(&mut self) {
        while let Some((tsn, seq)) = self.order.pop_front() {
            if self.dead.remove(&seq) {
                continue;
            }
            if let Some(entries) = self.live.get_mut(&tsn) {
                entries.pop_front();
                if entries.is_empty() {
                    self.live.remove(&tsn);
                }
            }
            self.len -= 1;
            return;
        }
    }

    /// Takes out the oldest entry of `tsn`, if one is held, and gives its value.
    pub(crate) fn take(&mut self, tsn: u32) -> Option<V> {
        let entries = self.live.get_mut(&tsn)?;
        let (seq, value) = entries.pop_front()?;
        if entries.is_empty() {
            self.live.remove(&tsn);
        }
        self.dead.insert(seq);
        self.len -= 1;
        Some(value)
    }
}

impl<V: Copy, const CAP: usize> Default for RecentTsns<V, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against a `VecDeque` used as the code used it (push with the oldest dropped at the cap,
    /// take the first occurrence by `position` and `remove`), through random pushes of TSNs that
    /// repeat and takes.
    #[test]
    fn answers_as_the_deque_with_a_pass_did() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let cap = 16;
        let mut fast: RecentTsns<u32, 16> = RecentTsns::new();
        let mut plain: VecDeque<(u32, u32)> = VecDeque::new();
        for step in 0..50_000u32 {
            let tsn = next(40) as u32;
            if next(2) == 0 {
                if plain.len() >= cap {
                    plain.pop_front();
                }
                plain.push_back((tsn, step));
                fast.push(tsn, step);
            } else {
                let expected = plain
                    .iter()
                    .position(|(t, _)| *t == tsn)
                    .and_then(|at| plain.remove(at))
                    .map(|(_, v)| v);
                assert_eq!(expected, fast.take(tsn), "step {step}");
            }
            assert_eq!(plain.len(), fast.len(), "step {step}");
        }
    }
}
