//! DATA held for a reset that is not performed yet (RFC 6525 5.2.2 E2), by stream and TSN
//! (perf-1). Each time a peer's reset was performed, every held chunk was sorted and checked
//! against every stored request, whether or not anything could be released: a peer holding
//! data back behind one request and sending other requests that are performed at once (each
//! a small RE-CONFIG chunk) made each cost a pass over all it held. Now a stream's held
//! chunks are ordered by TSN, the TSNs a stream may release are one arc of the TSN circle (the
//! TSNs no request covering the stream holds: [`TsnArc::released_by`]), and a release looks
//! only at the streams whose requests changed, taking out the chunks in the arc.

use crate::association::stream::StreamId;
use crate::chunk::chunk_payload_data::ChunkPayloadData;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

/// The number of TSNs.
const CIRCLE: u64 = 1 << 32;

/// A set of consecutive TSNs on the circle of 32-bit serial numbers: `len` TSNs from `start`
/// upwards, wrapping past `u32::MAX`; `len` is at most 2^32 (every TSN).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TsnArc {
    start: u32,
    len: u64,
}

impl TsnArc {
    /// Every TSN.
    pub(crate) const ALL: TsnArc = TsnArc {
        start: 0,
        len: CIRCLE,
    };

    /// The TSNs a request with Sender's Last Assigned TSN `slt` does not hold: those `t` with
    /// `!sna32gt(t, slt)`. `sna32gt(t, slt)` is `t - slt` (mod 2^32) in 1..=2^31, so these
    /// are the 2^31 TSNs from `slt + 2^31 + 1` up to `slt`.
    pub(crate) fn released_by(slt: u32) -> TsnArc {
        TsnArc {
            start: slt.wrapping_add((1 << 31) + 1),
            len: 1 << 31,
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.len == 0
    }

    #[cfg(test)]
    fn contains(self, tsn: u32) -> bool {
        u64::from(tsn.wrapping_sub(self.start)) < self.len
    }

    /// The TSNs in both. Two arcs of at most 2^31 TSNs (or one of them every TSN) meet in
    /// one arc at most.
    pub(crate) fn intersect(self, other: TsnArc) -> TsnArc {
        if self.len == CIRCLE {
            return other;
        }
        if other.len == CIRCLE {
            return self;
        }
        let d = u64::from(other.start.wrapping_sub(self.start));
        if d < self.len {
            return TsnArc {
                start: other.start,
                len: (self.len - d).min(other.len),
            };
        }
        let d = u64::from(self.start.wrapping_sub(other.start));
        if d < other.len {
            return TsnArc {
                start: self.start,
                len: (other.len - d).min(self.len),
            };
        }
        TsnArc { start: 0, len: 0 }
    }

    /// The arc as at most two ranges of raw TSNs, lowest first.
    fn ranges(self) -> Vec<(u32, u32)> {
        if self.len == 0 {
            return vec![];
        }
        let end = u64::from(self.start) + self.len - 1;
        if end < CIRCLE {
            vec![(self.start, end as u32)]
        } else {
            vec![(self.start, u32::MAX), (0, (end - CIRCLE) as u32)]
        }
    }
}

/// The held DATA chunks, per stream, keyed by (TSN, arrival).
#[derive(Debug, Default)]
pub(crate) struct HeldResetData {
    by_stream: FxHashMap<StreamId, BTreeMap<(u32, u64), ChunkPayloadData>>,
    next: u64,
    len: usize,
}

impl HeldResetData {
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn push(&mut self, d: ChunkPayloadData) {
        let seq = self.next;
        self.next += 1;
        self.len += 1;
        self.by_stream
            .entry(d.stream_identifier)
            .or_default()
            .insert((d.tsn, seq), d);
    }

    /// The streams holding a chunk.
    pub(crate) fn streams(&self) -> Vec<StreamId> {
        self.by_stream.keys().copied().collect()
    }

    pub(crate) fn holds_stream(&self, stream: StreamId) -> bool {
        self.by_stream.contains_key(&stream)
    }

    /// Takes out every chunk (in no particular order).
    pub(crate) fn take_all(&mut self) -> Vec<ChunkPayloadData> {
        self.len = 0;
        std::mem::take(&mut self.by_stream)
            .into_values()
            .flat_map(BTreeMap::into_values)
            .collect()
    }

    /// Takes out the chunks of `stream` whose TSN is in `arc`; `visit` is called once per
    /// range looked up and once per chunk taken.
    pub(crate) fn take_in(
        &mut self,
        stream: StreamId,
        arc: TsnArc,
        mut visit: impl FnMut(),
    ) -> Vec<ChunkPayloadData> {
        let Some(held) = self.by_stream.get_mut(&stream) else {
            return vec![];
        };
        let mut taken = vec![];
        for (low, high) in arc.ranges() {
            visit();
            let keys: Vec<(u32, u64)> = held
                .range((low, 0)..=(high, u64::MAX))
                .map(|(&key, _)| key)
                .collect();
            for key in keys {
                visit();
                if let Some(d) = held.remove(&key) {
                    taken.push(d);
                }
            }
        }
        if held.is_empty() {
            self.by_stream.remove(&stream);
        }
        self.len -= taken.len();
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::sna32gt;

    fn next(seed: &mut u64) -> u32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed as u32
    }

    /// `released_by(slt)` is exactly the TSNs `sna32gt` does not put after `slt`, and the
    /// intersection of such arcs is exactly the TSNs none of their requests holds; both
    /// checked at the arcs' ends and at random TSNs.
    #[test]
    fn the_arcs_are_what_sna32gt_releases() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for case in 0..2_000 {
            let slts: Vec<u32> = (0..1 + case % 4)
                .map(|i| {
                    let x = next(&mut seed);
                    // Near one another now and then, so that the arcs overlap in every way.
                    if i > 0 && case % 3 == 0 { x % 64 } else { x }
                })
                .collect();
            let arc = slts.iter().fold(TsnArc::ALL, |arc, &slt| {
                arc.intersect(TsnArc::released_by(slt))
            });
            let mut probes: Vec<u32> = (0..64).map(|_| next(&mut seed)).collect();
            for &slt in &slts {
                for delta in [0u32, 1, 2, (1 << 31) - 1, 1 << 31, (1 << 31) + 1, u32::MAX] {
                    probes.push(slt.wrapping_add(delta));
                }
            }
            for tsn in probes {
                let released = slts.iter().all(|&slt| !sna32gt(tsn, slt));
                assert_eq!(
                    released,
                    arc.contains(tsn),
                    "case {case}: {slts:?} at {tsn}"
                );
                let in_ranges = arc
                    .ranges()
                    .iter()
                    .any(|&(low, high)| low <= tsn && tsn <= high);
                assert_eq!(
                    released, in_ranges,
                    "case {case}: ranges of {arc:?} at {tsn}"
                );
            }
        }
    }

    #[test]
    fn chunks_in_the_arc_are_taken_out_by_stream() {
        let mut held = HeldResetData::default();
        for (tsn, stream) in [(10u32, 1u16), (u32::MAX, 1), (5, 2), (11, 1), (0, 1)] {
            held.push(ChunkPayloadData {
                tsn,
                stream_identifier: stream,
                ..Default::default()
            });
        }
        assert_eq!(5, held.len());
        // Up to TSN 10: u32::MAX, 0 and 10 of stream 1.
        let mut taken: Vec<u32> = held
            .take_in(1, TsnArc::released_by(10), || {})
            .iter()
            .map(|d| d.tsn)
            .collect();
        taken.sort_unstable();
        assert_eq!(vec![0, 10, u32::MAX], taken);
        assert_eq!(2, held.len());
        assert!(held.holds_stream(1) && held.holds_stream(2));
        assert_eq!(1, held.take_in(1, TsnArc::ALL, || {}).len());
        assert!(!held.holds_stream(1));
        assert_eq!(1, held.take_all().len());
        assert!(held.is_empty());
    }
}
