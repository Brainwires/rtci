//! A set of TSNs kept as its runs of consecutive TSNs (perf-1). The payload queue held its TSNs
//! in a sorted `VecDeque`: a TSN arriving below others was put in its place by shifting those
//! after it (a peer sending TSNs so that each lands in the middle moved half of those held, per
//! DATA chunk), and each SACK walked every TSN held to build its Gap Ack Blocks. Here a TSN is
//! put in, or taken out, in O(log n), and the Gap Ack Blocks are the first runs, read without
//! walking the TSNs in them.
//!
//! TSNs are serial numbers (RFC 9260 1.6); they are kept by their extension to 64 bits
//! ([`SerialKeys`]), which orders the set as `sna32lt` ordered the sorted list as long as every
//! TSN held is within 2^31 of the others (the receive window is 2^16, the TSNs in flight fewer
//! than the chunks a sender holds).

use crate::queue::reassembly_queue::SerialKeys;
use std::collections::BTreeMap;

#[cfg(test)]
thread_local! {
    /// Runs and TSNs visited by [`TsnRanges`] on this thread; see [`steps`].
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts `n` units of work: a TSN put in or taken out, a run read, a TSN listed.
fn step(n: usize) {
    #[cfg(test)]
    STEPS.with(|s| s.set(s.get() + n));
    let _ = n;
}

/// Units of work done so far on this thread by every [`TsnRanges`]: one per TSN put in or
/// taken out (each O(log n)), one per run read for Gap Ack Blocks, one per TSN listed by
/// [`TsnRanges::iter`]. The cost tests bound it per chunk and per SACK.
#[cfg(test)]
pub(crate) fn steps() -> usize {
    STEPS.with(|s| s.get())
}

/// The TSNs held, as disjoint, non-adjacent runs `start -> end` (inclusive) of their serial
/// extensions.
#[derive(Default, Debug)]
pub(crate) struct TsnRanges {
    runs: BTreeMap<u64, u64>,
    keys: SerialKeys,
    // MUTATION: the sorted list again, each TSN shifted into place.
    shadow: std::collections::VecDeque<u32>,
}

impl TsnRanges {
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// The run holding `key`, if any.
    fn run_at(&self, key: u64) -> Option<(u64, u64)> {
        self.runs
            .range(..=key)
            .next_back()
            .filter(|&(_, &end)| end >= key)
            .map(|(&start, &end)| (start, end))
    }

    /// Puts `tsn` in. Returns false when it was there already.
    pub(crate) fn insert(&mut self, tsn: u32) -> bool {
        step(1);
        let key = self.keys.key32(tsn);
        let before = self.runs.range(..=key).next_back().map(|(&s, &e)| (s, e));
        if before.is_some_and(|(_, end)| end >= key) {
            return false;
        }
        self.keys.note(key);
        let idx = self
            .shadow
            .partition_point(|&x| crate::util::sna32lt(x, tsn));
        step(idx.min(self.shadow.len() - idx));
        self.shadow.insert(idx, tsn);
        let joins_before = before.filter(|&(_, end)| end + 1 == key).map(|(s, _)| s);
        let after_end = self.runs.remove(&(key + 1));
        match (joins_before, after_end) {
            (Some(start), after_end) => {
                if let Some(end) = self.runs.get_mut(&start) {
                    *end = after_end.unwrap_or(key);
                }
            }
            (None, after_end) => {
                self.runs.insert(key, after_end.unwrap_or(key));
            }
        }
        true
    }

    /// Takes `tsn` out. Returns false when it was not there.
    pub(crate) fn remove(&mut self, tsn: u32) -> bool {
        if self.runs.is_empty() {
            return false;
        }
        step(1);
        let key = self.keys.key32(tsn);
        let Some((start, end)) = self.run_at(key) else {
            return false;
        };
        if let Some(i) = self.shadow.iter().position(|&x| x == tsn) {
            self.shadow.remove(i);
        }
        if start == key {
            self.runs.remove(&start);
        } else if let Some(run_end) = self.runs.get_mut(&start) {
            *run_end = key - 1;
        }
        if key < end {
            self.runs.insert(key + 1, end);
        }
        if self.runs.is_empty() {
            // Nothing held: the next TSN put in starts the extension afresh.
            self.keys = SerialKeys::default();
        }
        true
    }

    /// The lowest TSN held.
    pub(crate) fn first(&self) -> Option<u32> {
        self.runs.first_key_value().map(|(&start, _)| start as u32)
    }

    /// The highest TSN held.
    pub(crate) fn last(&self) -> Option<u32> {
        self.runs.last_key_value().map(|(_, &end)| end as u32)
    }

    /// The TSNs held, lowest first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.runs
            .iter()
            .flat_map(|(&start, &end)| start..=end)
            .map(|key| {
                step(1);
                key as u32
            })
    }

    /// The runs of consecutive TSNs held, `(first, last)`, lowest first.
    pub(crate) fn runs(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.runs.iter().map(|(&start, &end)| {
            step(1);
            (start as u32, end as u32)
        })
    }

    /// The keys `first ..= first + len - 1` (`len` > 0) of the TSNs from `first` on.
    fn key_span(&self, first: u32, len: u64) -> (u64, u64) {
        let low = self.keys.key32(first);
        (low, low + len - 1)
    }

    /// The TSNs held among the `len` TSNs from `first` on, lowest first: O(log n) and one step
    /// per run touched and per TSN listed.
    pub(crate) fn in_range(&self, first: u32, len: u64) -> Vec<u32> {
        let mut out = vec![];
        if len == 0 || self.runs.is_empty() {
            return out;
        }
        let (low, high) = self.key_span(first, len);
        let before = self
            .runs
            .range(..low)
            .next_back()
            .filter(|&(_, &end)| end >= low)
            .map(|(&start, &end)| (start, end));
        for (start, end) in before
            .into_iter()
            .chain(self.runs.range(low..=high).map(|(&s, &e)| (s, e)))
        {
            step(1);
            for key in start.max(low)..=end.min(high) {
                step(1);
                out.push(key as u32);
            }
        }
        out
    }

    /// The lowest TSN held at or after `tsn` (in serial order, within 2^31 after it).
    pub(crate) fn next_from(&self, tsn: u32) -> Option<u32> {
        if self.runs.is_empty() {
            return None;
        }
        step(1);
        let key = self.keys.key32(tsn);
        if self.run_at(key).is_some() {
            return Some(tsn);
        }
        self.runs
            .range(key..key + (1 << 31))
            .next()
            .map(|(&start, _)| start as u32)
    }

    /// The first of the `len` TSNs from `first` on that is not held, if any.
    pub(crate) fn first_missing(&self, first: u32, len: u64) -> Option<u32> {
        if len == 0 {
            return None;
        }
        step(1);
        let (low, high) = if self.runs.is_empty() {
            return Some(first);
        } else {
            self.key_span(first, len)
        };
        match self.run_at(low) {
            None => Some(first),
            Some((_, end)) if end < high => Some((end + 1) as u32),
            Some(_) => None,
        }
    }

    /// Whether `tsn` is held.
    pub(crate) fn contains(&self, tsn: u32) -> bool {
        !self.runs.is_empty() && self.run_at(self.keys.key32(tsn)).is_some()
    }

    /// Empties the set.
    pub(crate) fn clear(&mut self) {
        self.shadow.clear();
        self.runs.clear();
        self.keys = SerialKeys::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::sna32lt;
    use std::collections::VecDeque;

    /// The sorted list the set replaces, with its operations as the payload queue had them.
    #[derive(Default)]
    struct Model(VecDeque<u32>);

    impl Model {
        fn insert(&mut self, tsn: u32) -> bool {
            if self.0.contains(&tsn) {
                return false;
            }
            let idx = self.0.partition_point(|&x| sna32lt(x, tsn));
            self.0.insert(idx, tsn);
            true
        }

        fn remove(&mut self, tsn: u32) -> bool {
            let idx = self.0.partition_point(|&x| sna32lt(x, tsn));
            if self.0.get(idx) != Some(&tsn) {
                return false;
            }
            self.0.remove(idx);
            true
        }

        fn runs(&self) -> Vec<(u32, u32)> {
            let mut runs: Vec<(u32, u32)> = vec![];
            for &tsn in &self.0 {
                match runs.last_mut() {
                    Some(run) if run.1.wrapping_add(1) == tsn => run.1 = tsn,
                    _ => runs.push((tsn, tsn)),
                }
            }
            runs
        }
    }

    /// Random insertions and removals in a window that moves across the wrap of the TSN space:
    /// after each, the TSNs in order, the first and last and the runs are the sorted list's.
    #[test]
    fn the_runs_answer_what_the_sorted_list_answered() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(bound)) as u32
        };
        for case in 0..200u32 {
            let mut set = TsnRanges::default();
            let mut model = Model::default();
            // Near the wrap for most cases, so that the window crosses it.
            let mut base = if case % 4 == 0 {
                next(u32::MAX)
            } else {
                u32::MAX - 300 + next(200)
            };
            let span = 8 + next(120);
            for op in 0..400u32 {
                let tsn = base.wrapping_add(next(span));
                match next(10) {
                    0..=5 => assert_eq!(model.insert(tsn), set.insert(tsn), "case {case} op {op}"),
                    6..=7 => assert_eq!(model.remove(tsn), set.remove(tsn), "case {case} op {op}"),
                    8 => {
                        // The cumulative TSN moves: everything below the new base leaves,
                        // lowest first, as `pop` takes it.
                        base = base.wrapping_add(next(span / 2 + 1));
                        while let Some(first) = model.0.front().copied() {
                            if !sna32lt(first, base) {
                                break;
                            }
                            assert_eq!(Some(first), set.first(), "case {case} op {op}");
                            assert!(model.remove(first) && set.remove(first));
                        }
                    }
                    _ => {
                        if next(20) == 0 {
                            model.0.clear();
                            set.clear();
                        }
                    }
                }
                let listed: Vec<u32> = set.iter().collect();
                assert_eq!(Vec::from(model.0.clone()), listed, "case {case} op {op}");
                assert_eq!(model.0.front().copied(), set.first(), "case {case} op {op}");
                assert_eq!(model.0.back().copied(), set.last(), "case {case} op {op}");
                assert_eq!(
                    model.runs(),
                    set.runs().collect::<Vec<_>>(),
                    "case {case} op {op}"
                );
                assert_eq!(model.0.is_empty(), set.is_empty());
                // Range queries against the sorted list.
                let first = base.wrapping_add(next(span + 4)).wrapping_sub(2);
                let len = u64::from(next(span + 4));
                let want: Vec<u32> = model
                    .0
                    .iter()
                    .copied()
                    .filter(|t| u64::from(t.wrapping_sub(first)) < len)
                    .collect();
                assert_eq!(want, set.in_range(first, len), "case {case} op {op}");
                let missing = (0..len)
                    .map(|i| first.wrapping_add(i as u32))
                    .find(|t| !model.0.contains(t));
                assert_eq!(
                    missing,
                    set.first_missing(first, len),
                    "case {case} op {op}"
                );
                let after = model
                    .0
                    .iter()
                    .copied()
                    .filter(|t| t.wrapping_sub(first) < 1 << 31)
                    .min_by_key(|t| t.wrapping_sub(first));
                assert_eq!(after, set.next_from(first), "case {case} op {op}");
                assert_eq!(model.0.contains(&first), set.contains(first));
            }
        }
    }
}
