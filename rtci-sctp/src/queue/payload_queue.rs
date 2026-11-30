use crate::chunk::chunk_payload_data::{ChunkPayloadData, MessageId};
use crate::chunk::chunk_selective_ack::GapAckBlock;
use crate::queue::tsn_ranges::TsnRanges;
use crate::util::*;

use rustc_hash::FxHashMap;
use std::collections::{VecDeque, hash_map::Entry};

/// How far past the cumulative TSN a received DATA chunk may be. A SACK's gap blocks carry
/// 16-bit offsets from the cumulative TSN, so a chunk further ahead cannot be reported (its
/// offset would wrap); such chunks are dropped, as chunks outside the receive window are.
pub(crate) const MAX_RECEIVE_TSN_WINDOW: u32 = u16::MAX as u32;

/// Repeats kept between SACKs, as Chrome's dcSCTP and usrsctp keep.
pub(crate) const MAX_DUPLICATE_TSNS: usize = 20;

/// A fragmented message may have only one retained DATA chunk. Store that TSN
/// inline until another fragment is queued.
#[derive(Debug)]
enum MessageTsns {
    One(u32),
    Fragmented(VecDeque<u32>),
}

impl MessageTsns {
    fn insert(&mut self, tsn: u32) {
        match self {
            Self::One(first) => {
                let pair = if sna32lt(tsn, *first) {
                    [tsn, *first]
                } else {
                    [*first, tsn]
                };
                *self = Self::Fragmented(VecDeque::from(pair));
            }
            Self::Fragmented(tsns) => {
                if tsns.back().is_none_or(|last| sna32lt(*last, tsn)) {
                    tsns.push_back(tsn);
                } else {
                    let index = tsns.partition_point(|&item| sna32lt(item, tsn));
                    tsns.insert(index, tsn);
                }
            }
        }
    }

    /// Cumulative acknowledgment removes only a prefix of a message's TSNs.
    /// Returns None without mutation if the expected prefix is missing, or
    /// Some(true) when the whole index entry can be removed.
    fn pop(&mut self, tsn: u32) -> Option<bool> {
        match self {
            Self::One(first) if *first == tsn => Some(true),
            Self::Fragmented(tsns) if tsns.front() == Some(&tsn) => {
                tsns.pop_front();
                Some(tsns.is_empty())
            }
            _ => None,
        }
    }

    /// Removes `tsn` wherever it is. Returns whether the entry is left empty.
    fn remove(&mut self, tsn: u32) -> bool {
        match self {
            Self::One(first) => *first == tsn,
            Self::Fragmented(tsns) => {
                if let Some(index) = tsns.iter().position(|&item| item == tsn) {
                    tsns.remove(index);
                }
                tsns.is_empty()
            }
        }
    }

    fn to_vec(&self) -> Vec<u32> {
        match self {
            Self::One(tsn) => vec![*tsn],
            Self::Fragmented(tsns) => tsns.iter().copied().collect(),
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct PayloadQueue {
    // length: usize,
    /// Keyed by TSN; per-chunk lookups on both the send (in-flight) and
    /// receive paths. TSNs are window-bounded, so the faster non-SipHash
    /// hasher is safe.
    chunk_map: FxHashMap<u32, ChunkPayloadData>,
    /// The TSNs held, in serial-number order, as runs of consecutive TSNs: one put in or
    /// taken out anywhere in O(log n), and a SACK's Gap Ack Blocks read from the first runs
    /// (perf-1; a sorted `VecDeque` shifted the TSNs after each one put in, and each SACK
    /// walked every TSN held).
    tsns: TsnRanges,
    dup_tsn: Vec<u32>,
    n_bytes: usize,
    /// The outstanding chunks' size on the wire (header and padding included), which the
    /// congestion control counts (RFC 9260 7.2: "the length of the DATA chunk, including the
    /// padding, SHOULD be used"). `n_bytes` is user data, which rwnd counts (6.2.1).
    n_wire_bytes: usize,
    /// Sent fragments of messages eligible for abandonment. A whole message
    /// uses its candidate TSN directly; only fragmented messages need a group.
    message_tsns: FxHashMap<MessageId, MessageTsns>,
    #[cfg(test)]
    pub(crate) track_lookups: bool,
    #[cfg(test)]
    pub(crate) lookups: std::cell::Cell<usize>,
}

impl PayloadQueue {
    pub(crate) fn new() -> Self {
        PayloadQueue::default()
    }

    pub(crate) fn can_push(&self, p: &ChunkPayloadData, cumulative_tsn: u32) -> bool {
        !(self.chunk_map.contains_key(&p.tsn)
            || sna32lte(p.tsn, cumulative_tsn)
            || p.tsn.wrapping_sub(cumulative_tsn) > MAX_RECEIVE_TSN_WINDOW)
    }

    fn abandonment_id(p: &ChunkPayloadData) -> Option<MessageId> {
        if p.beginning_fragment && p.ending_fragment {
            return None;
        }
        // A message of the priority policy (RFC 7496 3.2) is never abandoned once sent.
        if p.reliability.limits_retransmission() {
            p.message_id
        } else {
            None
        }
    }

    pub(crate) fn push_no_check(&mut self, p: ChunkPayloadData) {
        if let Some(id) = Self::abandonment_id(&p) {
            self.message_tsns
                .entry(id)
                .and_modify(|tsns| tsns.insert(p.tsn))
                .or_insert(MessageTsns::One(p.tsn));
        }
        self.n_bytes += p.user_data.len();
        self.n_wire_bytes += counted_wire_size(&p);
        self.tsns.insert(p.tsn);
        self.chunk_map.insert(p.tsn, p);
        //self.length += 1;
    }

    /// push pushes a payload data. If the payload data is already in our queue or
    /// older than our cumulative_tsn marker, it will be recored as duplications,
    /// which can later be retrieved using popDuplicates.
    pub(crate) fn push(&mut self, p: ChunkPayloadData, cumulative_tsn: u32) -> bool {
        let ok = self.chunk_map.contains_key(&p.tsn);
        if ok || sna32lte(p.tsn, cumulative_tsn) {
            self.record_duplicate(p.tsn);
            return false;
        }

        self.push_no_check(p);

        true
    }

    /// pop pops only if the oldest chunk's TSN matches the given TSN.
    pub(crate) fn pop(&mut self, tsn: u32) -> Option<ChunkPayloadData> {
        if self.tsns.first() != Some(tsn) {
            return None;
        }
        let Entry::Occupied(entry) = self.chunk_map.entry(tsn) else {
            return None;
        };
        // Validate the message index before removing DATA or updating accounting.
        if let Some(id) = Self::abandonment_id(entry.get()) {
            let tsns = self.message_tsns.get_mut(&id)?;
            if tsns.pop(tsn)? {
                self.message_tsns.remove(&id);
            }
        }
        let c = entry.remove();
        self.tsns.remove(tsn);
        if !c.payload_held {
            self.n_bytes -= c.user_data.len();
            self.n_wire_bytes -= counted_wire_size(&c);
        }
        Some(c)
    }

    /// Removes the chunk with `tsn` wherever it is in the queue: a receiver dropping a chunk
    /// it holds above its cumulative TSN (RFC 9260 6.2, the zero window renege). Its TSN is
    /// then neither held nor reported.
    pub(crate) fn remove(&mut self, tsn: u32) -> Option<ChunkPayloadData> {
        if !self.chunk_map.contains_key(&tsn) || !self.tsns.remove(tsn) {
            return None;
        }
        let c = self.chunk_map.remove(&tsn)?;
        if let Some(id) = Self::abandonment_id(&c)
            && let Some(tsns) = self.message_tsns.get_mut(&id)
            && tsns.remove(tsn)
        {
            self.message_tsns.remove(&id);
        }
        if !c.payload_held {
            self.n_bytes -= c.user_data.len();
            self.n_wire_bytes -= counted_wire_size(&c);
        }
        Some(c)
    }

    pub(crate) fn message_tsns(&self, id: MessageId) -> Vec<u32> {
        self.message_tsns
            .get(&id)
            .map_or_else(Vec::new, MessageTsns::to_vec)
    }

    /// get returns reference to chunkPayloadData with the given TSN value.
    pub(crate) fn get(&self, tsn: u32) -> Option<&ChunkPayloadData> {
        #[cfg(test)]
        if self.track_lookups {
            self.lookups.set(self.lookups.get() + 1);
        }
        self.chunk_map.get(&tsn)
    }
    pub(crate) fn get_mut(&mut self, tsn: u32) -> Option<&mut ChunkPayloadData> {
        #[cfg(test)]
        if self.track_lookups {
            self.lookups.set(self.lookups.get() + 1);
        }
        self.chunk_map.get_mut(&tsn)
    }

    /// Lists a TSN received again for the next SACK, once per repeat (RFC 9260 section 3.3.4).
    pub(crate) fn record_duplicate(&mut self, tsn: u32) {
        if self.dup_tsn.len() < MAX_DUPLICATE_TSNS {
            self.dup_tsn.push(tsn);
        }
    }

    /// popDuplicates returns an array of TSN values that were found duplicate.
    pub(crate) fn pop_duplicates(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.dup_tsn)
    }

    /// The first `max` Gap Ack Blocks (RFC 9260 3.3.4) of the TSNs held, lowest first: one per
    /// run of consecutive TSNs, read without walking the TSNs in it. Their offsets are from the
    /// Cumulative TSN Ack, in serial number arithmetic (the TSNs held may have wrapped past
    /// zero while the cumulative TSN has not). A received TSN is held only within
    /// `MAX_RECEIVE_TSN_WINDOW` above the cumulative TSN, so each offset fits its 16 bits and
    /// two runs are never adjacent in them: the blocks are those a walk of every TSN held made.
    pub(crate) fn get_gap_ack_blocks(&self, cumulative_tsn: u32, max: usize) -> Vec<GapAckBlock> {
        // MUTATION: every TSN held walked per SACK again.
        let mut blocks: Vec<GapAckBlock> = vec![];
        for tsn in self.tsns.iter() {
            let diff = tsn.wrapping_sub(cumulative_tsn) as u16;
            match blocks.last_mut() {
                Some(b) if b.end.checked_add(1) == Some(diff) => b.end += 1,
                _ => blocks.push(GapAckBlock {
                    start: diff,
                    end: diff,
                }),
            }
        }
        blocks.truncate(max);
        blocks
    }

    /// Whether any TSN is held, so that a SACK would carry a Gap Ack Block.
    pub(crate) fn has_gap_ack_blocks(&self) -> bool {
        !self.tsns.is_empty()
    }

    /// The first `max` Gap Ack Blocks as text, for the log.
    pub(crate) fn get_gap_ack_blocks_string(&self, cumulative_tsn: u32, max: usize) -> String {
        let mut s = format!("cumTSN={}", cumulative_tsn);
        for b in self.get_gap_ack_blocks(cumulative_tsn, max) {
            s += format!(",{}-{}", b.start, b.end).as_str();
        }
        s
    }

    /// The TSNs held, in serial-number order.
    pub(crate) fn tsns(&self) -> impl Iterator<Item = u32> + '_ {
        self.tsns.iter()
    }

    /// The lowest TSN held.
    pub(crate) fn front(&self) -> Option<u32> {
        self.tsns.first()
    }

    pub(crate) fn acknowledge(&mut self, tsn: u32) -> bool {
        self.chunk_map
            .get_mut(&tsn)
            .is_some_and(ChunkPayloadData::acknowledge)
    }

    /// Release each payload byte once, preserving its acknowledgment state. A held payload
    /// ([`Self::hold_acknowledged`]) is dropped now; its bytes were counted out already.
    pub(crate) fn release_payload(&mut self, tsn: u32) -> usize {
        if let Some(c) = self.chunk_map.get_mut(&tsn) {
            let n = c.user_data.len();
            if c.payload_held {
                c.user_data.clear();
                return 0;
            }
            self.n_bytes -= n;
            self.n_wire_bytes -= counted_wire_size(c);
            c.user_data.clear();
            n
        } else {
            0
        }
    }

    /// A chunk a Gap Ack Block acknowledged: its bytes leave the outstanding count, once, and
    /// its payload stays until the Cumulative TSN Ack covers the chunk, so that it can be
    /// sent again if the receiver reneges (RFC 9260 6.2.1). Returns the bytes counted out.
    pub(crate) fn hold_acknowledged(&mut self, tsn: u32) -> usize {
        match self.chunk_map.get_mut(&tsn) {
            Some(c) if !c.payload_held => {
                let n = c.user_data.len();
                self.n_bytes -= n;
                self.n_wire_bytes -= counted_wire_size(c);
                c.payload_held = true;
                n
            }
            _ => 0,
        }
    }

    /// The receiver reneged on `tsn` (RFC 9260 6.2.1 D iii): it is outstanding again, its
    /// bytes with it. Returns whether it was a gap-acknowledged chunk.
    pub(crate) fn renege(&mut self, tsn: u32) -> bool {
        match self.chunk_map.get_mut(&tsn) {
            Some(c) if c.acknowledged && !c.abandoned() => {
                c.renege();
                if c.payload_held {
                    c.payload_held = false;
                    self.n_bytes += c.user_data.len();
                    self.n_wire_bytes += counted_wire_size(c);
                }
                true
            }
            _ => false,
        }
    }

    /// The TSNs a Gap Ack Block acknowledged and that are still here (above the Cumulative
    /// TSN Ack).
    pub(crate) fn gap_acknowledged(&self) -> Vec<u32> {
        self.tsns
            .iter()
            .filter(|tsn| {
                self.chunk_map
                    .get(tsn)
                    .is_some_and(|c| c.acknowledged && !c.abandoned())
            })
            .collect()
    }

    /// Takes every chunk, in TSN order, leaving the queue empty: the sent chunks of an
    /// association that ended, which were not cumulatively acknowledged.
    pub(crate) fn take_all(&mut self) -> Vec<ChunkPayloadData> {
        let sorted: Vec<u32> = self.tsns.iter().collect();
        self.tsns.clear();
        let mut chunks = std::mem::take(&mut self.chunk_map);
        self.message_tsns.clear();
        self.n_bytes = 0;
        sorted
            .into_iter()
            .filter_map(|tsn| chunks.remove(&tsn))
            .collect()
    }

    pub(crate) fn get_last_tsn_received(&self) -> Option<u32> {
        self.tsns.last()
    }

    pub(crate) fn mark_all_to_retrasmit(&mut self) {
        for c in self.chunk_map.values_mut() {
            if !c.is_outstanding() {
                continue;
            }
            c.retransmit = true;
        }
    }

    /// The bytes of the chunks marked for retransmission: taken as lost, they are outstanding
    /// but not in flight (RFC 9260 6.1, 7.2.3).
    pub(crate) fn marked_for_retransmission_bytes(&self) -> usize {
        self.chunk_map
            .values()
            .filter(|c| c.retransmit)
            .map(|c| c.user_data.len())
            .sum()
    }

    pub(crate) fn get_num_bytes(&self) -> usize {
        self.n_bytes
    }

    /// The outstanding chunks' size on the wire, header and padding included: the flight size
    /// the congestion control compares with cwnd (RFC 9260 7.2).
    pub(crate) fn get_num_wire_bytes(&self) -> usize {
        self.n_wire_bytes
    }

    /// Marks every outstanding chunk for retransmission (RFC 9260 6.3.3 E3). Returns the
    /// bytes of user data newly marked, which go back to the peer's rwnd (6.2.1 C).
    pub(crate) fn mark_all_for_retransmission(&mut self) -> usize {
        let mut newly = 0;
        for c in self.chunk_map.values_mut() {
            if !c.is_outstanding() || c.retransmit {
                continue;
            }
            c.retransmit = true;
            newly += c.user_data.len();
        }
        newly
    }

    pub(crate) fn len(&self) -> usize {
        //assert_eq!(self.chunk_map.len(), self.length);
        self.chunk_map.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::chunk_payload_data::MessageReliability;
    use bytes::Bytes;

    #[test]
    fn inconsistent_message_index_preserves_data_and_accounting() {
        let id = MessageId::new(0).unwrap();
        for invalid_index in [
            None,
            Some(MessageTsns::One(101)),
            Some(MessageTsns::Fragmented(VecDeque::from([101, 100]))),
        ] {
            let mut queue = PayloadQueue::new();
            for tsn in [100, 101] {
                queue.push_no_check(ChunkPayloadData {
                    tsn,
                    message_id: Some(id),
                    reliability: MessageReliability::Rexmit { max_retransmits: 1 },
                    beginning_fragment: tsn == 100,
                    ending_fragment: tsn == 101,
                    user_data: Bytes::from_static(b"data"),
                    ..Default::default()
                });
            }
            if let Some(index) = invalid_index {
                queue.message_tsns.insert(id, index);
            } else {
                queue.message_tsns.remove(&id);
            }
            let before = queue.message_tsns(id);
            assert!(queue.pop(100).is_none());
            assert_eq!(vec![100, 101], queue.tsns().collect::<Vec<_>>());
            assert_eq!(2, queue.len());
            assert_eq!(8, queue.get_num_bytes());
            for tsn in [100, 101] {
                assert_eq!(
                    Bytes::from_static(b"data"),
                    queue.get(tsn).unwrap().user_data
                );
            }
            assert_eq!(before, queue.message_tsns(id));

            // Repairing only the index must leave both DATA chunks removable.
            queue
                .message_tsns
                .insert(id, MessageTsns::Fragmented(VecDeque::from([100, 101])));
            assert!(queue.pop(100).is_some());
            assert!(queue.pop(101).is_some());
            assert!(queue.is_empty());
            assert!(queue.message_tsns(id).is_empty());
            assert_eq!(0, queue.get_num_bytes());
        }
    }
}

/// The bytes a chunk counts for in the flight size: its size on the wire, or nothing once its
/// payload was released (a DATA chunk carries at least one byte, RFC 9260 3.3.1, so an empty
/// one is a released one, already counted out).
pub(crate) fn counted_wire_size(c: &ChunkPayloadData) -> usize {
    if c.user_data.is_empty() {
        0
    } else {
        c.wire_size()
    }
}
