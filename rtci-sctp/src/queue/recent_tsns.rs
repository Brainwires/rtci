//! The TSNs a sender remembers in arrival order up to a fixed number (`RecentTsns`), each taken
//! out by its TSN in O(1): what a SACK's Duplicate TSNs are looked up in, once per duplicate
//! (perf-1: each was a pass over up to 512 and 4096 remembered TSNs, about 4,600 steps for every
//! one of the up to 4,000 duplicates a SACK can list).

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

#[derive(Debug, Clone)]
enum TsnEntries<V> {
    One(u64, V),
    Many(VecDeque<(u64, V)>),
}

impl<V: Copy> TsnEntries<V> {
    fn push_back(&mut self, seq: u64, value: V) {
        match self {
            TsnEntries::One(first_seq, first_val) => {
                let mut q = VecDeque::with_capacity(2);
                q.push_back((*first_seq, *first_val));
                q.push_back((seq, value));
                *self = TsnEntries::Many(q);
            }
            TsnEntries::Many(q) => q.push_back((seq, value)),
        }
    }

    /// Pops the oldest entry, returning `(entry, is_now_empty)`.
    fn pop_front(&mut self) -> ((u64, V), bool) {
        match self {
            TsnEntries::One(seq, val) => ((*seq, *val), true),
            TsnEntries::Many(q) => {
                let item = q.pop_front().expect("TsnEntries::Many is never empty");
                let empty = q.is_empty();
                (item, empty)
            }
        }
    }
}

/// A FIFO of `(tsn, value)` holding at most `cap` entries (the oldest goes when a new one comes
/// with it full), from which the oldest entry of a TSN is taken out by TSN. A TSN may be in it
/// more than once. What a `VecDeque` with `iter().position()` and `remove()` gave, without the
/// pass.
#[derive(Debug, Clone)]
pub(crate) struct RecentTsns<V, const CAP: usize> {
    order: VecDeque<(u32, u64)>,
    /// Direct-mapped fast ring (allocated lazily when `CAP.is_power_of_two()`) storing unique
    /// entries at `(tsn as usize) & (CAP - 1)` with O(1) array indexing and zero hashing.
    ring: Vec<Option<(u32, u64, V)>>,
    /// Overflow map used only when two live entries collide on the same ring slot (e.g.
    /// duplicate TSNs or non-power-of-two CAP).
    live: FxHashMap<u32, TsnEntries<V>>,
    dead: FxHashSet<u64>,
    next: u64,
    len: usize,
}

impl<V: Copy, const CAP: usize> RecentTsns<V, CAP> {
    pub(crate) fn new() -> Self {
        RecentTsns {
            order: VecDeque::new(),
            ring: Vec::new(),
            live: FxHashMap::default(),
            dead: FxHashSet::default(),
            next: 0,
            len: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn shrink_idle(&mut self) {
        if self.len == 0 {
            self.order = VecDeque::new();
            self.ring = Vec::new();
            self.live = FxHashMap::default();
            self.dead = FxHashSet::default();
        } else {
            if self.dead.is_empty() && self.dead.capacity() > 0 {
                self.dead = FxHashSet::default();
            }
            if self.live.is_empty() && self.live.capacity() > 0 {
                self.live = FxHashMap::default();
            }
            if self.order.capacity() > self.order.len() {
                self.order.shrink_to_fit();
            }
        }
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
        if CAP.is_power_of_two() {
            if self.ring.is_empty() {
                self.ring = vec![None; CAP.min(16)];
            }
            let mut slot = (tsn as usize) & (self.ring.len() - 1);
            if let Some((r_tsn, _, _)) = self.ring[slot]
                && r_tsn != tsn
                && self.ring.len() < CAP
            {
                let new_len = (self.ring.len() * 2).min(CAP);
                let new_mask = new_len - 1;
                let mut grown = vec![None; new_len];
                for entry in self.ring.drain(..).flatten() {
                    grown[(entry.0 as usize) & new_mask] = Some(entry);
                }
                self.ring = grown;
                slot = (tsn as usize) & new_mask;
            }
            if self.ring[slot].is_none() && !self.live.contains_key(&tsn) {
                self.ring[slot] = Some((tsn, seq, value));
            } else {
                match self.live.get_mut(&tsn) {
                    Some(entries) => entries.push_back(seq, value),
                    None => {
                        self.live.insert(tsn, TsnEntries::One(seq, value));
                    }
                }
            }
        } else {
            match self.live.get_mut(&tsn) {
                Some(entries) => entries.push_back(seq, value),
                None => {
                    self.live.insert(tsn, TsnEntries::One(seq, value));
                }
            }
        }
        self.len += 1;
        if self.order.len() > 2 * CAP + 16 {
            // Entries taken out stay in `order` until they reach its front; compact.
            let dead = std::mem::take(&mut self.dead);
            self.order.retain(|(_, seq)| !dead.contains(seq));
        }
    }

    fn evict_oldest(&mut self) {
        while let Some((tsn, seq)) = self.order.pop_front() {
            if !self.dead.is_empty() && self.dead.remove(&seq) {
                continue;
            }
            if !self.ring.is_empty() {
                let slot = (tsn as usize) & (self.ring.len() - 1);
                if let Some((r_tsn, r_seq, _)) = self.ring[slot]
                    && r_tsn == tsn
                    && r_seq == seq
                {
                    self.ring[slot] = None;
                    self.len -= 1;
                    return;
                }
            }
            let remove = if let Some(entries) = self.live.get_mut(&tsn) {
                let (_, empty) = entries.pop_front();
                empty
            } else {
                false
            };
            if remove {
                self.live.remove(&tsn);
            }
            self.len -= 1;
            return;
        }
    }

    /// Takes out the oldest entry of `tsn`, if one is held, and gives its value.
    #[inline]
    pub(crate) fn take(&mut self, tsn: u32) -> Option<V> {
        if self.len == 0 {
            return None;
        }
        if !self.ring.is_empty() {
            let slot = (tsn as usize) & (self.ring.len() - 1);
            if let Some((r_tsn, r_seq, r_val)) = self.ring[slot]
                && r_tsn == tsn
            {
                // The ring always holds an entry pushed earlier than any `live` overflow entry
                // for the same `tsn` (since `push` only inserts into `ring` when `live` has none
                // for `tsn`), EXCEPT if a previous `take` emptied `ring[slot]` while `live` still
                // had entries (prevented because `push` checks `!self.live.contains_key(&tsn)`).
                self.ring[slot] = None;
                self.dead.insert(r_seq);
                self.len -= 1;
                return Some(r_val);
            }
        }
        if self.live.is_empty() {
            return None;
        }
        let ((seq, value), empty) = self.live.get_mut(&tsn)?.pop_front();
        if empty {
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
