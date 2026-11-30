use crate::StreamId;
use crate::chunk::chunk_payload_data::{ChunkPayloadData, PayloadProtocolIdentifier};
use crate::util::*;
use shared::error::{Error, Result};

use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A chunk of data from the stream
#[derive(Debug, PartialEq)]
pub struct Chunk {
    /// The contents of the chunk
    pub bytes: Bytes,
}

/// Chunks is a set of chunks that share the same SSN
#[derive(Debug, Clone)]
pub struct Chunks {
    /// used only with the ordered chunks
    pub ssn: u16,
    /// The Message Identifier, when the message came in I-DATA chunks (RFC 8260): counted
    /// per stream, separately for ordered and unordered messages. Zero otherwise.
    pub mid: u32,
    /// The payload protocol identifier shared by every fragment of this message.
    pub ppi: PayloadProtocolIdentifier,
    /// The Payload Protocol Identifier as the number the peer sent (RFC 9260 3.3.1): the
    /// value of `ppi` when that has a name for it, and the only way to tell apart the values
    /// it calls `Unknown`.
    pub ppid: u32,
    /// The fragments, in order, that make up one complete message.
    pub chunks: Vec<ChunkPayloadData>,
    offset: usize,
    index: usize,
    /// Arrival order, used only to decide which of two ready messages came first.
    /// A counter rather than an instant: this is sequencing, not time.
    arrival: u64,
}

impl Chunks {
    /// Whether the reassembled message carries no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The total length in bytes of the reassembled message.
    pub fn len(&self) -> usize {
        let mut l = 0;
        for c in &self.chunks {
            l += c.user_data.len();
        }
        l
    }

    /// Reassemble all fragments into a single freshly-allocated, exactly-sized
    /// buffer with one copy.
    ///
    /// Unlike [`read`](Self::read), this does not round-trip through a
    /// caller-provided scratch buffer, eliminating one full-payload copy on the
    /// receive path (the reassembled message would otherwise be copied into the
    /// scratch buffer and then again into the delivered `BytesMut`). Returns
    /// [`Error::ErrShortBuffer`] when the message exceeds `max_len`, mirroring
    /// `read`'s bound so oversized inbound messages are still rejected.
    pub fn to_payload(&self, max_len: usize) -> Result<BytesMut> {
        let total = self.len();
        if total > max_len {
            return Err(Error::ErrShortBuffer);
        }
        let mut buf = BytesMut::with_capacity(total);
        for c in &self.chunks {
            buf.extend_from_slice(&c.user_data);
        }
        Ok(buf)
    }

    /// Concatenates every fragment into `buf`, returning the number of bytes written.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ErrShortBuffer`](shared::error::Error::ErrShortBuffer) if `buf` cannot
    /// hold the whole message; the partial copy is left in place.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut n_written = 0;
        for c in &self.chunks {
            let to_copy = c.user_data.len();
            let n = std::cmp::min(to_copy, buf.len() - n_written);
            buf[n_written..n_written + n].copy_from_slice(&c.user_data[..n]);
            n_written += n;
            if n < to_copy {
                return Err(Error::ErrShortBuffer);
            }
        }
        Ok(n_written)
    }

    /// Yields the next slice of the reassembled message, up to `max_length` bytes.
    ///
    /// Advances an internal cursor, so repeated calls walk the message; returns `None` once it is
    /// exhausted.
    pub fn next(&mut self, max_length: usize) -> Option<Chunk> {
        if self.index >= self.chunks.len() {
            return None;
        }

        let mut buf = BytesMut::with_capacity(max_length);

        let mut n_written = 0;
        while self.index < self.chunks.len() {
            let to_copy = self.chunks[self.index].user_data[self.offset..].len();
            let n = std::cmp::min(to_copy, max_length - n_written);
            buf.extend_from_slice(&self.chunks[self.index].user_data[self.offset..self.offset + n]);
            n_written += n;
            if n < to_copy {
                self.offset += n;
                return Some(Chunk {
                    bytes: buf.freeze(),
                });
            }
            self.index += 1;
            self.offset = 0;
        }

        Some(Chunk {
            bytes: buf.freeze(),
        })
    }

    pub(crate) fn new(
        arrival: u64,
        ssn: u16,
        ppi: PayloadProtocolIdentifier,
        chunks: Vec<ChunkPayloadData>,
    ) -> Self {
        Chunks {
            ssn,
            mid: 0,
            ppi,
            ppid: chunks.first().map_or(ppi.number(), ChunkPayloadData::ppid),
            chunks,
            offset: 0,
            index: 0,
            arrival,
        }
    }
}

/// Extends serial numbers (RFC 1982) to 64 bits, so that a sorted map orders them as serial
/// number arithmetic does: each value is taken as the one nearest to the last value extended.
/// What a reassembly queue holds together lies within half the number space (the TSN window,
/// the sequence numbers it accepts), which serial order needs as well. A map empty again starts
/// afresh ([`SerialKeys::reset`]).
#[derive(Debug, Default, Clone, Copy)]
struct SerialKeys {
    last: Option<u64>,
}

/// Where the first value extended goes: far from either end of the 64-bit space, at a multiple
/// of 2^32.
const SERIAL_KEY_ORIGIN: u64 = 1 << 62;

impl SerialKeys {
    fn last_or(&self, origin: u64) -> u64 {
        self.last.unwrap_or(origin)
    }

    /// The 32-bit `value` extended (not remembered: see [`SerialKeys::note`]).
    fn key32(&self, value: u32) -> u64 {
        let last = self.last_or(SERIAL_KEY_ORIGIN + u64::from(value));
        let delta = i64::from(value.wrapping_sub(last as u32) as i32);
        last.wrapping_add_signed(delta)
    }

    /// The 16-bit `value` extended.
    fn key16(&self, value: u16) -> u64 {
        let last = self.last_or(SERIAL_KEY_ORIGIN + u64::from(value));
        let delta = i64::from(value.wrapping_sub(last as u16) as i16);
        last.wrapping_add_signed(delta)
    }

    /// `key` was inserted: the next values are extended near it.
    fn note(&mut self, key: u64) {
        self.last = Some(key);
    }

    fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
thread_local! {
    /// Fragments (and messages) walked by the reassembly queue's bookkeeping on this thread;
    /// see [`fragments_walked`].
    static WALKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts `n` fragments or messages walked: what the cost tests bound.
fn walked(n: usize) {
    #[cfg(test)]
    WALKED.with(|w| w.set(w.get() + n));
    let _ = n;
}

/// Fragments and messages walked so far on this thread by the queue's bookkeeping: the
/// recomputation of a leading run, the split of a run of unordered fragments, a look through
/// the messages for one that can start delivering in parts. Tests bound it per chunk.
#[cfg(test)]
pub(crate) fn fragments_walked() -> usize {
    WALKED.with(|w| w.get())
}

/// The fragments from a message's first held one that follow it without a gap, up to (not
/// including) a later fragment that begins a message and through one that ends it: what
/// [`Assembly::leading_run`] reports when the first can be handed on. Kept up to date as
/// fragments come and go, so that the question, asked after every DATA chunk, costs no walk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Chain {
    count: usize,
    bytes: usize,
    ends: bool,
}

/// A message being put together in a [`ReassemblyQueue`]: its fragments in a map ordered by
/// Fragment Sequence Number (I-DATA) or TSN, so that one arriving anywhere costs no shifting of
/// the others (perf-1, review item S1: a sorted vector moved every fragment held for one sent
/// ahead of them). Handed to the application as [`Chunks`], whole or in parts.
#[derive(Debug, Clone)]
pub(crate) struct Assembly {
    pub(crate) ssn: u16,
    pub(crate) mid: u32,
    ppi: PayloadProtocolIdentifier,
    ppid: u32,
    keys: SerialKeys,
    frags: BTreeMap<u64, ChunkPayloadData>,
    /// Arrival order, used only to decide which of two ready messages came first.
    arrival: u64,
    /// The fragments are I-DATA chunks: ordered and checked by their Fragment Sequence
    /// Number, not by their TSN (RFC 8260 2.2.3).
    by_fsn: bool,
    /// The message is in partial delivery (RFC 9260 6.9): its fragments up to this one were
    /// handed to the application, and `frags` holds those received after them. The Fragment
    /// Sequence Number with I-DATA, the TSN otherwise.
    next_part: Option<u32>,
    /// The chain of fragments from the first held one (see [`Chain`]).
    chain: Chain,
}

impl Assembly {
    /// An empty set for the DATA fragments of a message, put together by TSN.
    pub(crate) fn new(arrival: u64, ssn: u16, ppi: PayloadProtocolIdentifier) -> Self {
        Assembly {
            ssn,
            mid: 0,
            ppi,
            ppid: ppi.number(),
            keys: SerialKeys::default(),
            frags: BTreeMap::new(),
            arrival,
            by_fsn: false,
            next_part: None,
            chain: Chain::default(),
        }
    }

    /// A set of the DATA fragments `run`, consecutive by TSN.
    fn from_run(arrival: u64, run: Vec<ChunkPayloadData>) -> Self {
        let first = run.first();
        let ppi = first.map(|c| c.payload_type).unwrap_or_default();
        let mut set = Assembly::new(arrival, 0, ppi);
        set.ppid = first.map_or(ppi.number(), ChunkPayloadData::ppid);
        for chunk in run {
            set.append(chunk);
        }
        set
    }

    /// An empty set for the I-DATA fragments of message `mid`.
    fn new_interleaved(arrival: u64, mid: u32) -> Self {
        Assembly {
            ssn: mid as u16,
            mid,
            ppi: PayloadProtocolIdentifier::default(),
            ppid: 0,
            keys: SerialKeys::default(),
            frags: BTreeMap::new(),
            arrival,
            by_fsn: true,
            next_part: None,
            chain: Chain::default(),
        }
    }

    /// The map key of the fragment numbered `value` (FSN or TSN).
    fn map_key(&self, value: u32) -> u64 {
        self.keys.key32(value)
    }

    /// The key a new fragment numbered `value` goes under; `None` when one is held there.
    fn place(&mut self, value: u32) -> Option<u64> {
        if self.frags.is_empty() {
            self.keys.reset();
        }
        let key = self.map_key(value);
        (!self.frags.contains_key(&key)).then_some(key)
    }

    /// Adds an I-DATA fragment at its place by Fragment Sequence Number. `false` for a
    /// fragment already held.
    fn insert_fragment(&mut self, chunk: ChunkPayloadData) -> bool {
        let Some(key) = self.place(chunk.fsn) else {
            return false;
        };
        if chunk.beginning_fragment {
            // Only the first fragment carries the Payload Protocol Identifier.
            self.ppi = chunk.payload_type;
            self.ppid = chunk.ppid();
        }
        self.insert_at(key, chunk);
        true
    }

    /// Adds a DATA fragment at its place by TSN; whether the message is complete with it
    /// (`false` for a fragment already held).
    pub(crate) fn push(&mut self, chunk: ChunkPayloadData) -> bool {
        let Some(key) = self.place(chunk.tsn) else {
            return false;
        };
        if self.frags.is_empty() && self.next_part.is_none() {
            self.ppid = chunk.ppid();
        }
        self.insert_at(key, chunk);
        self.is_complete()
    }

    /// Adds a DATA fragment the caller knows is not held, by TSN.
    fn append(&mut self, chunk: ChunkPayloadData) {
        if let Some(key) = self.place(chunk.tsn) {
            self.insert_at(key, chunk);
        }
    }

    /// Puts `chunk` under `key` (not held) and brings the chain up to date: a fragment that
    /// continues it extends it (and takes in those held right after it), one in front of the
    /// first starts it afresh (joined to the old chain when adjacent), one further on changes
    /// nothing.
    fn insert_at(&mut self, key: u64, chunk: ChunkPayloadData) {
        let first = self.frags.keys().next().copied();
        let (len, begins, ends) = (
            chunk.user_data.len(),
            chunk.beginning_fragment,
            chunk.ending_fragment,
        );
        self.keys.note(key);
        self.frags.insert(key, chunk);
        let alone = Chain {
            count: 1,
            bytes: len,
            ends,
        };
        let Some(first) = first else {
            self.chain = alone;
            return;
        };
        let chain = self.chain;
        if key < first {
            let old_first_begins = self.frags.get(&first).is_some_and(|c| c.beginning_fragment);
            self.chain = if key + 1 == first && !ends && !old_first_begins {
                Chain {
                    count: chain.count + 1,
                    bytes: chain.bytes + len,
                    ends: chain.ends,
                }
            } else {
                alone
            };
        } else if !chain.ends && key == first + chain.count as u64 && !begins {
            self.chain = Chain {
                count: chain.count + 1,
                bytes: chain.bytes + len,
                ends,
            };
            // Fragments held right after it, which a gap kept out, join it now.
            while !self.chain.ends {
                let next = first + self.chain.count as u64;
                match self.frags.get(&next) {
                    Some(c) if !c.beginning_fragment => {
                        walked(1);
                        self.chain.count += 1;
                        self.chain.bytes += c.user_data.len();
                        self.chain.ends = c.ending_fragment;
                    }
                    _ => break,
                }
            }
        }
    }

    /// The chain walked afresh from the first fragment held.
    fn rechain(&mut self) {
        let mut chain = Chain::default();
        let mut expected = None;
        for (&key, c) in &self.frags {
            if expected.is_some_and(|e| e != key || c.beginning_fragment) {
                break;
            }
            walked(1);
            chain.count += 1;
            chain.bytes += c.user_data.len();
            if c.ending_fragment {
                chain.ends = true;
                break;
            }
            expected = Some(key + 1);
        }
        self.chain = chain;
    }

    /// Takes out the fragment under `key` and brings the chain up to date: one past the chain
    /// changes nothing, its first or last shortens it by one, one inside cuts it there.
    fn remove_key(&mut self, key: u64) -> Option<ChunkPayloadData> {
        let first = *self.frags.keys().next()?;
        let chunk = self.frags.remove(&key)?;
        let len = chunk.user_data.len();
        let chain = self.chain;
        let end = first + chain.count as u64;
        if key >= end {
            // Past the chain.
        } else if key == first {
            if chain.count > 1 {
                self.chain = Chain {
                    count: chain.count - 1,
                    bytes: chain.bytes - len,
                    ends: chain.ends,
                };
            } else {
                self.rechain();
            }
        } else if key + 1 == end {
            self.chain = Chain {
                count: chain.count - 1,
                bytes: chain.bytes - len,
                ends: false,
            };
        } else {
            // Cut at `key`: the bytes of the shorter side are counted.
            let before = (key - first) as usize;
            let after = chain.count - before - 1;
            let bytes = if before <= after {
                walked(before);
                self.frags
                    .range(first..key)
                    .map(|(_, c)| c.user_data.len())
                    .sum()
            } else {
                walked(after);
                chain.bytes
                    - len
                    - self
                        .frags
                        .range(key + 1..end)
                        .map(|(_, c)| c.user_data.len())
                        .sum::<usize>()
            };
            self.chain = Chain {
                count: before,
                bytes,
                ends: false,
            };
        }
        Some(chunk)
    }

    /// Keeps the fragments `keep` says to keep; the chain is walked afresh when one went.
    fn retain_fragments(&mut self, mut keep: impl FnMut(&ChunkPayloadData) -> bool) {
        let before = self.frags.len();
        self.frags.retain(|_, c| keep(c));
        if self.frags.len() != before {
            self.rechain();
        }
    }

    fn clear_fragments(&mut self) {
        self.frags.clear();
        self.chain = Chain::default();
    }

    /// How many fragments are held.
    pub(crate) fn fragment_count(&self) -> usize {
        self.frags.len()
    }

    fn has_no_fragment(&self) -> bool {
        self.frags.is_empty()
    }

    fn first(&self) -> Option<&ChunkPayloadData> {
        self.frags.first_key_value().map(|(_, c)| c)
    }

    /// The bytes held.
    fn len(&self) -> usize {
        self.frags.values().map(|c| c.user_data.len()).sum()
    }

    /// The message whole, as the application reads it.
    fn into_chunks(self) -> Chunks {
        let chunks = self.frags.into_values().collect();
        Chunks {
            ssn: self.ssn,
            mid: self.mid,
            ppi: self.ppi,
            ppid: self.ppid,
            chunks,
            offset: 0,
            index: 0,
            arrival: self.arrival,
        }
    }

    /// Whether the fragment with `tsn` is held. With I-DATA the fragments are keyed by FSN,
    /// so they are looked through.
    fn holds_tsn(&self, tsn: u32) -> bool {
        if self.by_fsn {
            self.frags.values().any(|c| c.tsn == tsn)
        } else {
            self.frags
                .get(&self.map_key(tsn))
                .is_some_and(|c| c.tsn == tsn)
        }
    }

    /// Takes out the fragment with `tsn`.
    fn remove_tsn(&mut self, tsn: u32) -> Option<ChunkPayloadData> {
        let key = if self.by_fsn {
            *self.frags.iter().find(|(_, c)| c.tsn == tsn)?.0
        } else {
            let key = self.map_key(tsn);
            self.frags.get(&key).filter(|c| c.tsn == tsn)?;
            key
        };
        self.remove_key(key)
    }

    /// Takes out the leading fragments up to the first that begins a message (all of them if
    /// none does).
    fn take_until_beginning(&mut self) -> Vec<ChunkPayloadData> {
        let n = self
            .frags
            .values()
            .position(|c| c.beginning_fragment)
            .unwrap_or(self.frags.len());
        let taken = (0..n)
            .filter_map(|_| self.frags.pop_first().map(|(_, c)| c))
            .collect();
        self.rechain();
        taken
    }

    pub(crate) fn is_complete(&self) -> bool {
        // A message in partial delivery is never whole again: part of it was read.
        if self.next_part.is_some() {
            return false;
        }
        // Complete: it begins with the B bit, ends with the E bit, and every number between
        // is held (the map holds each once, so the span of the first and last numbers is one
        // less than their count). Constant work, so a message of many fragments costs no
        // rescan on every arrival.
        let (Some((_, first)), Some((_, last))) =
            (self.frags.first_key_value(), self.frags.last_key_value())
        else {
            return false;
        };
        if !first.beginning_fragment || !last.ending_fragment {
            return false;
        }
        let n_chunks = self.frags.len();
        if self.by_fsn {
            // RFC 8260 2.2.3: by the Fragment Sequence Numbers, whatever the TSNs are.
            return contiguous_span(first.fsn, last.fsn, n_chunks);
        }

        // 3. Fragments must have contiguous TSN
        // From RFC 4960 Section 3.3.1:
        //   When a user message is fragmented into multiple chunks, the TSNs are
        //   used by the receiver to reassemble the message.  This means that the
        //   TSNs for each fragment of a fragmented user message MUST be strictly
        //   sequential.
        contiguous_span(first.tsn, last.tsn, n_chunks)
    }
}

impl Assembly {
    /// The number that orders this message's fragments: the FSN with I-DATA, the TSN
    /// otherwise.
    fn key(&self, c: &ChunkPayloadData) -> u32 {
        if self.by_fsn { c.fsn } else { c.tsn }
    }

    /// The fragments that can be handed on now, in order: from the first fragment (or the
    /// one after the last part read) through those that follow it without a gap, and no
    /// further than the last fragment. Their count, their bytes, and whether the last of them
    /// ends the message. `None` when the first of them is missing.
    pub(crate) fn leading_run(&self) -> Option<(usize, usize, bool)> {
        let first = self.first()?;
        let starts = match self.next_part {
            Some(next) => self.key(first) == next,
            None => first.beginning_fragment,
        };
        // The chain from the first fragment, kept up to date (`insert_at`, `remove_key`):
        // this is asked after every DATA chunk, and walking a run that only grows made each
        // chunk cost the run (perf-1).
        starts.then_some((self.chain.count, self.chain.bytes, self.chain.ends))
    }

    /// Whether every fragment of a message in partial delivery that is still to be read has
    /// arrived, its last fragment included.
    pub(crate) fn remaining_complete(&self) -> bool {
        self.next_part.is_some() && self.leading_run().is_some_and(|(_, _, ends)| ends)
    }

    /// Takes out the fragments [`leading_run`](Self::leading_run) names and puts the message
    /// in partial delivery from the next one on. Returns them and whether they end it.
    fn take_leading(&mut self) -> Option<(Vec<ChunkPayloadData>, bool)> {
        let (count, _, ends) = self.leading_run()?;
        let taken: Vec<ChunkPayloadData> = (0..count)
            .filter_map(|_| self.frags.pop_first().map(|(_, c)| c))
            .collect();
        let last = taken.last().map(|c| self.key(c)).unwrap_or_default();
        self.next_part = Some(last.wrapping_add(1));
        self.rechain();
        Some((taken, ends))
    }

    /// The next fragment of a message in partial delivery when every one before it is held:
    /// after the last held, or the one after the last part read.
    fn expected_tail(&self) -> Option<u32> {
        let next = self.next_part?;
        match self.leading_run() {
            Some((_, _, true)) => None,
            Some((count, _, false)) => Some(next.wrapping_add(count as u32)),
            None => Some(next),
        }
    }

    /// A part of this message made of `chunks`.
    fn part(&self, chunks: Vec<ChunkPayloadData>) -> Chunks {
        Chunks {
            ssn: self.ssn,
            mid: self.mid,
            ppi: self.ppi,
            ppid: self.ppid,
            chunks,
            offset: 0,
            index: 0,
            arrival: self.arrival,
        }
    }
}

/// Part of a message, read with [`Stream::read_part`](crate::Stream::read_part): the partial
/// delivery API of RFC 9260 section 6.9 (the RECEIVE primitive's "partial flag", section
/// 11.1.7; `MSG_EOR` of RFC 6458 section 3.1.4).
///
/// A message that is complete when it is read is one part with `end_of_record` set. One the
/// receive buffer cannot hold whole is read in several, in order: the first with `first`
/// set, the last with `end_of_record` set, all of them from the same stream with no part of
/// another message of that stream between them (RFC 6458 section 3.1.4: "Only one message at
/// a time can be partially delivered in any stream"). If the sender abandons the message
/// before its last part (RFC 3758, RFC 8260 section 2.3.1), no part with `end_of_record`
/// follows: [`StreamEvent::PartialDeliveryAborted`](crate::StreamEvent::PartialDeliveryAborted)
/// says so instead.
#[derive(Debug)]
pub struct MessagePart {
    /// The bytes of this part, as the fragments that carried them. Its `ssn`, `mid`, `ppi` and
    /// `ppid` are the message's.
    pub chunks: Chunks,
    /// The message was sent unordered.
    pub unordered: bool,
    /// This part starts the message.
    pub first: bool,
    /// This part ends the message ("no more deliveries will be received for this stream
    /// sequence number", RFC 9260 section 11.1.7; RFC 6458 `MSG_EOR`).
    pub end_of_record: bool,
}

/// The message of a stream that is in partial delivery.
#[derive(Debug)]
struct Partial {
    set: Assembly,
    unordered: bool,
}

/// A message whose partial delivery ended without its last part: the sender abandoned it
/// (RFC 3758 section 3.6, RFC 8260 section 2.3.1), or the stream's sequence numbers were
/// reset (RFC 6525).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartialAbort {
    pub(crate) unordered: bool,
    /// The Stream Sequence Number with DATA, the Message Identifier with I-DATA.
    pub(crate) sequence: u32,
}

/// Where the message a stream can start delivering in parts is.
enum PartCandidate {
    /// The ordered message that is due, at the front of `ordered`.
    Ordered,
    /// An unordered I-DATA message, under this key of `unordered_partial`.
    UnorderedInterleaved(u64),
    /// An unordered DATA message whose first fragment has this TSN in `unordered_chunks`.
    UnorderedData(u32),
}

/// Whether `n` distinct TSNs, sorted, running from `first` to `last` are contiguous.
fn contiguous_span(first: u32, last: u32, n: usize) -> bool {
    n > 0 && last.wrapping_sub(first) as usize == n - 1
}

/// Where a chunk held for reordering is in a [`ReassemblyQueue`]: the key of its message, where
/// it has one.
enum HeldAt {
    Ordered { set: u64 },
    Unordered,
    UnorderedInterleaved { set: u64 },
}

/// The messages that can start delivering in parts (RFC 9260 6.9), by key, with the bytes of
/// their leading run: those whose leading fragments come to at least one byte without reaching
/// the last, and among them those with at least `point` bytes (the partial delivery point last
/// asked for; the threshold is that point, or one byte while the receive window is closed). So
/// the first candidate is found without walking every message after every DATA chunk.
#[derive(Debug, Default)]
struct Candidates {
    qualified: BTreeMap<u64, usize>,
    point: Option<usize>,
    at_point: BTreeSet<u64>,
}

impl Candidates {
    /// The message under `key` can start with `bytes` (`None`: it cannot).
    fn set(&mut self, key: u64, bytes: Option<usize>) {
        match bytes.filter(|&bytes| bytes > 0) {
            Some(bytes) => {
                self.qualified.insert(key, bytes);
                if self.point.is_some_and(|point| bytes >= point) {
                    self.at_point.insert(key);
                } else {
                    self.at_point.remove(&key);
                }
            }
            None => {
                self.qualified.remove(&key);
                self.at_point.remove(&key);
            }
        }
    }

    /// The first message (by key) whose leading run comes to `threshold` bytes.
    fn first(&mut self, threshold: usize) -> Option<u64> {
        if threshold <= 1 {
            return self.qualified.keys().next().copied();
        }
        if self.point != Some(threshold) {
            // Another threshold: sorted afresh, once.
            walked(self.qualified.len());
            self.point = Some(threshold);
            self.at_point = self
                .qualified
                .iter()
                .filter(|&(_, &bytes)| bytes >= threshold)
                .map(|(&key, _)| key)
                .collect();
        }
        self.at_point.first().copied()
    }

    fn clear(&mut self) {
        self.qualified.clear();
        self.at_point.clear();
    }
}

/// A segment of the unordered DATA fragments held (`UnorderedData::segments`): consecutive
/// TSNs from `start` to `end` with a beginning fragment only at the start and an ending
/// fragment only at the end.
#[derive(Debug, Clone, Copy)]
struct Segment {
    end: u64,
    bytes: usize,
    begins: bool,
    ends: bool,
}

/// The fragments of unordered DATA messages not complete yet, by TSN, with the TSNs of the
/// beginning and ending fragments among them and the runs of consecutive TSNs held: a fragment
/// is put in its place, and the message it may complete found and checked, without shifting or
/// rescanning what is held (perf-1, review item S1).
#[derive(Debug, Default)]
pub(crate) struct UnorderedData {
    keys: SerialKeys,
    chunks: BTreeMap<u64, ChunkPayloadData>,
    begins: BTreeSet<u64>,
    ends: BTreeSet<u64>,
    /// The runs of consecutive TSNs held: first key -> last key.
    runs: BTreeMap<u64, u64>,
    /// The fragments held cut at every gap, before every beginning fragment and after every
    /// ending one, by first key. One that begins and does not end is what a message can hand
    /// on in parts (its leading run); one that begins and ends is a complete message, taken
    /// out at once.
    segments: BTreeMap<u64, Segment>,
    candidates: Candidates,
}

impl UnorderedData {
    pub(crate) fn len(&self) -> usize {
        self.chunks.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn key(&self, tsn: u32) -> u64 {
        self.keys.key32(tsn)
    }

    fn get(&self, tsn: u32) -> Option<&ChunkPayloadData> {
        self.chunks.get(&self.key(tsn)).filter(|c| c.tsn == tsn)
    }

    fn contains(&self, tsn: u32) -> bool {
        self.get(tsn).is_some()
    }

    /// Holds `chunk`; `false` when its TSN is held already.
    fn insert(&mut self, chunk: ChunkPayloadData) -> bool {
        if self.chunks.is_empty() {
            self.keys.reset();
        }
        let key = self.key(chunk.tsn);
        if self.chunks.contains_key(&key) {
            return false;
        }
        self.keys.note(key);
        if chunk.beginning_fragment {
            self.begins.insert(key);
        }
        if chunk.ending_fragment {
            self.ends.insert(key);
        }
        let (len, begins, ends) = (
            chunk.user_data.len(),
            chunk.beginning_fragment,
            chunk.ending_fragment,
        );
        self.chunks.insert(key, chunk);
        self.segment_insert(key, len, begins, ends);
        let mut first = key;
        let mut last = key;
        if let Some((&start, &end)) = self.runs.range(..key).next_back()
            && end.wrapping_add(1) == key
        {
            first = start;
        }
        if let Some(end) = self.runs.remove(&key.wrapping_add(1)) {
            last = end;
        }
        self.runs.insert(first, last);
        true
    }

    fn put_segment(&mut self, start: u64, segment: Segment) {
        self.segments.insert(start, segment);
        self.candidates.set(
            start,
            (segment.begins && !segment.ends).then_some(segment.bytes),
        );
    }

    fn take_segment(&mut self, start: u64) -> Option<Segment> {
        let segment = self.segments.remove(&start)?;
        self.candidates.set(start, None);
        Some(segment)
    }

    /// The fragment under `key` was put in: it joins the segment before it unless it begins a
    /// message (or that one ends), and the one after it unless it ends a message (or that one
    /// begins).
    fn segment_insert(&mut self, key: u64, len: usize, begins: bool, ends: bool) {
        let left = self
            .segments
            .range(..key)
            .next_back()
            .filter(|(_, s)| s.end + 1 == key && !s.ends && !begins)
            .map(|(&start, &s)| (start, s));
        let right = self
            .segments
            .get(&(key + 1))
            .filter(|s| !ends && !s.begins)
            .copied();
        let mut start = key;
        let mut segment = Segment {
            end: key,
            bytes: len,
            begins,
            ends,
        };
        if let Some((left_start, left)) = left {
            self.take_segment(left_start);
            start = left_start;
            segment.begins = left.begins;
            segment.bytes += left.bytes;
        }
        if let Some(right) = right {
            self.take_segment(key + 1);
            segment.end = right.end;
            segment.ends = right.ends;
            segment.bytes += right.bytes;
        }
        self.put_segment(start, segment);
    }

    /// The fragment under `key`, of `len` bytes, was taken out: its segment loses its first
    /// or last fragment, or is cut in two (the bytes of the shorter side counted).
    fn segment_remove(&mut self, key: u64, len: usize) {
        let Some((&start, &segment)) = self.segments.range(..=key).next_back() else {
            return;
        };
        if segment.end < key {
            return;
        }
        self.take_segment(start);
        if start == segment.end {
            return;
        }
        if key == start {
            self.put_segment(
                key + 1,
                Segment {
                    bytes: segment.bytes - len,
                    begins: false,
                    ..segment
                },
            );
        } else if key == segment.end {
            self.put_segment(
                start,
                Segment {
                    end: key - 1,
                    bytes: segment.bytes - len,
                    ends: false,
                    ..segment
                },
            );
        } else {
            let (before, after) = (key - start, segment.end - key);
            let left_bytes = if before <= after {
                walked(before as usize);
                self.chunks
                    .range(start..key)
                    .map(|(_, c)| c.user_data.len())
                    .sum()
            } else {
                walked(after as usize);
                segment.bytes
                    - len
                    - self
                        .chunks
                        .range(key + 1..=segment.end)
                        .map(|(_, c)| c.user_data.len())
                        .sum::<usize>()
            };
            self.put_segment(
                start,
                Segment {
                    end: key - 1,
                    bytes: left_bytes,
                    begins: segment.begins,
                    ends: false,
                },
            );
            self.put_segment(
                key + 1,
                Segment {
                    end: segment.end,
                    bytes: segment.bytes - len - left_bytes,
                    begins: false,
                    ends: segment.ends,
                },
            );
        }
    }

    /// The TSN of the first beginning fragment (in TSN order) whose leading run, up to a gap,
    /// the next beginning fragment or an ending one, comes to `threshold` bytes.
    fn first_candidate(&mut self, threshold: usize) -> Option<u32> {
        let key = self.candidates.first(threshold)?;
        self.chunks.get(&key).map(|c| c.tsn)
    }

    fn remove_key(&mut self, key: u64) -> Option<ChunkPayloadData> {
        let chunk = self.chunks.remove(&key)?;
        self.segment_remove(key, chunk.user_data.len());
        self.begins.remove(&key);
        self.ends.remove(&key);
        if let Some((&start, &end)) = self.runs.range(..=key).next_back() {
            self.runs.remove(&start);
            if start < key {
                self.runs.insert(start, key - 1);
            }
            if key < end {
                self.runs.insert(key + 1, end);
            }
        }
        Some(chunk)
    }

    /// Takes out the fragment with `tsn`.
    fn remove(&mut self, tsn: u32) -> Option<ChunkPayloadData> {
        self.get(tsn)?;
        self.remove_key(self.key(tsn))
    }

    /// Takes out the fragments with keys `first..=last`, which are one run.
    fn take_run(&mut self, first: u64, last: u64) -> Vec<ChunkPayloadData> {
        let keys: Vec<u64> = self.chunks.range(first..=last).map(|(&k, _)| k).collect();
        keys.into_iter()
            .filter_map(|key| self.remove_key(key))
            .collect()
    }

    /// Takes out every fragment whose TSN is at or before `tsn` in serial order.
    fn take_through(&mut self, tsn: u32) -> Vec<ChunkPayloadData> {
        if self.chunks.is_empty() {
            return vec![];
        }
        let last = self.key(tsn);
        let keys: Vec<u64> = self.chunks.range(..=last).map(|(&k, _)| k).collect();
        keys.into_iter()
            .filter_map(|key| self.remove_key(key))
            .collect()
    }

    fn clear(&mut self) -> Vec<ChunkPayloadData> {
        let taken = std::mem::take(self);
        taken.chunks.into_values().collect()
    }

    /// The fragments, by TSN.
    fn iter(&self) -> impl Iterator<Item = &ChunkPayloadData> {
        self.chunks.values()
    }

    /// The fragments from the one with `tsn` on, by TSN.
    fn iter_from(&self, tsn: u32) -> impl Iterator<Item = &ChunkPayloadData> {
        self.chunks.range(self.key(tsn)..).map(|(_, c)| c)
    }

    /// The message the fragment with `tsn` may complete, if every fragment of it is held: the
    /// keys of its first and last fragments, the nearest beginning fragment at or before `tsn`
    /// and the nearest ending fragment at or after it, in one run.
    fn complete_around(&self, tsn: u32) -> Option<(u64, u64)> {
        let key = self.key(tsn);
        let &begin = self.begins.range(..=key).next_back()?;
        let &end = self.ends.range(key..).next()?;
        let (&start, &run_end) = self.runs.range(..=begin).next_back()?;
        (start <= begin && end <= run_end).then_some((begin, end))
    }
}

#[derive(Default, Debug)]
pub(crate) struct ReassemblyQueue {
    pub(crate) si: StreamId,
    pub(crate) next_ssn: u16,
    /// expected SSN for next ordered chunk
    ///
    /// The ordered messages by Stream Sequence Number (Message Identifier with I-DATA), keyed
    /// by [`SerialKeys`] (`ordered_keys`): one arriving anywhere among them costs no shifting.
    pub(crate) ordered: BTreeMap<u64, Assembly>,
    ordered_keys: SerialKeys,
    /// Complete unordered messages, consumed strictly from the front by `read`.
    pub(crate) unordered: VecDeque<Chunks>,
    /// The fragments of unordered DATA messages not complete yet.
    pub(crate) unordered_chunks: UnorderedData,
    pub(crate) n_bytes: usize,
    /// Monotonic counter stamped onto each reassembled message so `read` can tell which of a
    /// ready ordered and a ready unordered message arrived first.
    next_arrival: u64,
    /// The association uses I-DATA (RFC 8260): messages are told apart by their Message
    /// Identifier and put together by Fragment Sequence Number. `ordered` is then kept in
    /// Message Identifier order.
    pub(crate) interleaved: bool,
    /// The Message Identifier of the next ordered message to deliver.
    pub(crate) next_mid: u32,
    /// The unordered I-DATA messages still incomplete, in Message Identifier order (keyed by
    /// `partial_keys`).
    unordered_partial: BTreeMap<u64, Assembly>,
    partial_keys: SerialKeys,
    /// Which of `unordered_partial` can start delivering in parts.
    partial_candidates: Candidates,
    /// The message of this stream in partial delivery, if one is (RFC 9260 6.9): at most one
    /// per stream, and no other message of the stream is read until it ends (RFC 6458 3.1.4).
    partial: Option<Partial>,
    /// A partial delivery that ended without its last part, until the association reports it.
    partial_aborted: Option<PartialAbort>,
    /// Fragments dropped because they could never be part of a complete message
    /// ([`discard_orphans`](Self::discard_orphans)).
    pub(crate) orphans_dropped: usize,
    /// Passes over the queue for a FORWARD TSN or I-FORWARD-TSN entry
    /// ([`forward_tsn_for_ordered`](Self::forward_tsn_for_ordered),
    /// [`forward_mid`](Self::forward_mid)): the work a chunk costs, one pass per stream.
    pub(crate) forward_passes: usize,
    /// The work of putting received fragments and messages in their place: one for each
    /// insertion into a tree (a sorted vector moved every entry after the insertion point).
    /// What a peer sending fragments out of order costs.
    pub(crate) placement_work: usize,
}

impl ReassemblyQueue {
    /// From RFC 4960 Sec 6.5:
    ///   The Stream Sequence Number in all the streams MUST start from 0 when
    ///   the association is Established.  Also, when the Stream Sequence
    ///   Number reaches the value 65535 the next Stream Sequence Number MUST
    ///   be set to 0.
    pub(crate) fn new(si: StreamId) -> Self {
        ReassemblyQueue {
            si,
            next_ssn: 0, // From RFC 4960 Sec 6.5:
            ordered: BTreeMap::new(),
            ordered_keys: SerialKeys::default(),
            unordered: VecDeque::new(),
            unordered_chunks: UnorderedData::default(),
            n_bytes: 0,
            next_arrival: 0,
            interleaved: false,
            next_mid: 0,
            unordered_partial: BTreeMap::new(),
            partial_keys: SerialKeys::default(),
            partial_candidates: Candidates::default(),
            partial: None,
            partial_aborted: None,
            orphans_dropped: 0,
            forward_passes: 0,
            placement_work: 0,
        }
    }

    /// RFC 8260 2.2.3: an I-DATA chunk goes to the message its stream, U bit and Message
    /// Identifier name, at the place its Fragment Sequence Number gives it. Returns whether
    /// the message is complete with it.
    fn push_interleaved(&mut self, chunk: ChunkPayloadData) -> bool {
        let (mid, len) = (chunk.mid, chunk.user_data.len());
        if chunk.unordered {
            if self.unordered_partial.is_empty() {
                self.partial_keys.reset();
            }
            let key = self.partial_keys.key32(mid);
            if !self.unordered_partial.contains_key(&key) {
                self.placement_work += 1;
                self.partial_keys.note(key);
                self.unordered_partial
                    .insert(key, Assembly::new_interleaved(0, mid));
            }
            let Some(set) = self.unordered_partial.get_mut(&key) else {
                return false;
            };
            self.placement_work += 1;
            if !set.insert_fragment(chunk) {
                return false;
            }
            self.n_bytes += len;
            if !set.is_complete() {
                self.note_partial(key);
                return false;
            }
            let Some(mut set) = self.unordered_partial.remove(&key) else {
                return false;
            };
            self.note_partial(key);
            set.arrival = self.next_arrival;
            self.next_arrival += 1;
            self.unordered.push_back(set.into_chunks());
            return true;
        }

        if sna32lt(mid, self.next_mid) {
            return false;
        }
        if chunk.beginning_fragment {
            self.drop_superseded(chunk.tsn, |set| {
                if set.mid == mid {
                    std::cmp::Ordering::Equal
                } else if sna32gt(set.mid, mid) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            });
        }
        let key = self.ordered_place(0, mid);
        if !self.ordered.contains_key(&key) {
            self.placement_work += 1;
            self.ordered_keys.note(key);
            self.ordered
                .insert(key, Assembly::new_interleaved(self.next_arrival, mid));
            self.next_arrival += 1;
        }
        let Some(set) = self.ordered.get_mut(&key) else {
            return false;
        };
        self.placement_work += 1;
        if !set.insert_fragment(chunk) {
            return false;
        }
        self.n_bytes += len;
        set.is_complete()
    }

    /// The key of the ordered message with Stream Sequence Number `ssn` (Message Identifier
    /// `mid` with I-DATA) in `ordered`.
    fn ordered_key(&self, ssn: u16, mid: u32) -> u64 {
        if self.interleaved {
            self.ordered_keys.key32(mid)
        } else {
            self.ordered_keys.key16(ssn)
        }
    }

    /// As [`ordered_key`](Self::ordered_key), for a message about to be put in (an empty map
    /// starts its keys afresh).
    fn ordered_place(&mut self, ssn: u16, mid: u32) -> u64 {
        if self.ordered.is_empty() {
            self.ordered_keys.reset();
        }
        self.ordered_key(ssn, mid)
    }

    /// Brings what is known of the unordered I-DATA message under `key` (gone, or changed) as a
    /// candidate for partial delivery up to date.
    fn note_partial(&mut self, key: u64) {
        let bytes = self
            .unordered_partial
            .get(&key)
            .and_then(Assembly::leading_run)
            .filter(|&(_, _, ends)| !ends)
            .map(|(_, bytes, _)| bytes);
        self.partial_candidates.set(key, bytes);
    }

    /// As `note_partial`, for every unordered I-DATA message (after a pass over them all).
    fn note_all_partial(&mut self) {
        self.partial_candidates.clear();
        let keys: Vec<u64> = self.unordered_partial.keys().copied().collect();
        for key in keys {
            self.note_partial(key);
        }
    }

    /// The first fragment of an ordered message has arrived, with TSN `tsn`: drops what is held
    /// in front of it that a sender could not have sent. A sender transmits the ordered
    /// messages of a stream in the order of their numbers, each from its first fragment on, so
    /// within one use of a stream a message numbered after this one has TSNs above `tsn`, and
    /// this message has none below it. What is held against that came before a reset of the
    /// stream from a peer that sent queued data after its Sender's Last Assigned TSN with the
    /// stream's old numbers (RFC 6525 5.2.2 E2/E4 make it data of the stream as reset): kept,
    /// a message of it would be delivered in place of the next use's message with the same
    /// number, or be put together with it and never complete. `place` says where a set's
    /// number is against this message's: `Equal` for its own, `Greater` after it.
    fn drop_superseded(&mut self, tsn: u32, place: impl Fn(&Assembly) -> std::cmp::Ordering) {
        use std::cmp::Ordering::{Equal, Greater};
        let lowest = |set: &Assembly| {
            set.frags
                .values()
                .map(|c| c.tsn)
                .reduce(|a, b| if sna32lt(b, a) { b } else { a })
        };
        let (mut dropped, mut dropped_bytes) = (0, 0);
        // A pass over every ordered message for each first fragment: counted, not yet bounded
        // (see the handoff notes of perf-1).
        walked(self.ordered.len());
        for set in self.ordered.values_mut() {
            if set.next_part.is_some() {
                continue;
            }
            match place(set) {
                Greater if lowest(set).is_some_and(|t| sna32lt(t, tsn)) => {
                    dropped += set.frags.len();
                    dropped_bytes += set.len();
                    set.clear_fragments();
                }
                Equal => set.retain_fragments(|c| {
                    let stale = sna32lt(c.tsn, tsn);
                    if stale {
                        dropped += 1;
                        dropped_bytes += c.user_data.len();
                    }
                    !stale
                }),
                _ => {}
            }
        }
        if dropped > 0 {
            self.ordered.retain(|_, s| !s.has_no_fragment());
            self.subtract_num_bytes(dropped_bytes);
            self.orphans_dropped += dropped;
        }
    }

    /// Whether `chunk`, which no message in partial delivery takes, does not begin a message
    /// while the fragment that would come before it in its message has been received (every
    /// TSN up to `cum` has) and is not held with it: the start of its message went somewhere
    /// else, and nothing that can still arrive completes it.
    fn is_orphan(&self, chunk: &ChunkPayloadData, cum: u32) -> bool {
        if chunk.beginning_fragment || !sna32lte(chunk.tsn.wrapping_sub(1), cum) {
            return false;
        }
        let before = chunk.tsn.wrapping_sub(1);
        if self.interleaved {
            // A fragment of a message of which nothing is held: its earlier fragments, the
            // first included, have TSNs below its own, all received, and none is here.
            let mid = chunk.mid;
            return if chunk.unordered {
                !self
                    .unordered_partial
                    .get(&self.partial_keys.key32(mid))
                    .is_some_and(|s| s.mid == mid)
            } else {
                !self
                    .ordered
                    .get(&self.ordered_key(0, mid))
                    .is_some_and(|s| s.mid == mid)
            };
        }
        if chunk.unordered {
            return !self.unordered_chunks.contains(before);
        }
        let ssn = chunk.stream_sequence_number;
        match self.ordered.get(&self.ordered_key(ssn, 0)) {
            Some(s) if s.ssn == ssn => !s.holds_tsn(before),
            _ => true,
        }
    }

    /// Whether an ordered message is the next one to deliver, or one before it.
    fn is_due(&self, set: &Assembly) -> bool {
        if self.interleaved {
            sna32lte(set.mid, self.next_mid)
        } else {
            sna16lte(set.ssn, self.next_ssn)
        }
    }

    /// The ordered message `set` is delivered: the one after it is expected next.
    fn delivered(&mut self, ssn: u16, mid: u32) {
        if self.interleaved {
            if mid == self.next_mid {
                self.next_mid = self.next_mid.wrapping_add(1);
            }
        } else if ssn == self.next_ssn {
            self.next_ssn = self.next_ssn.wrapping_add(1);
        }
    }

    /// RFC 8260 2.3.1: an I-FORWARD-TSN entry. The messages of this stream up to `mid`,
    /// ordered or unordered as the entry says, will not be completed: their fragments are
    /// dropped, and the ordered messages after them are no longer held back.
    pub(crate) fn forward_mid(&mut self, unordered: bool, mid: u32) {
        self.forward_passes += 1;
        if self.partial.as_ref().is_some_and(|p| {
            p.unordered == unordered && sna32lte(p.set.mid, mid) && !p.set.remaining_complete()
        }) {
            self.abort_partial();
        }
        let mut dropped = 0;
        if unordered {
            self.unordered_partial.retain(|_, s| {
                let keep = sna32gt(s.mid, mid);
                if !keep {
                    dropped += s.len();
                }
                keep
            });
            self.note_all_partial();
        } else {
            self.ordered.retain(|_, s| {
                let keep = sna32gt(s.mid, mid) || s.is_complete();
                if !keep {
                    dropped += s.len();
                }
                keep
            });
            if sna32lte(self.next_mid, mid) {
                self.next_mid = mid.wrapping_add(1);
            }
        }
        self.subtract_num_bytes(dropped);
    }

    pub(crate) fn push(&mut self, chunk: ChunkPayloadData) -> bool {
        self.push_received(chunk, None)
    }

    /// As [`push`](Self::push), with the receiver's cumulative TSN before `chunk`: a fragment
    /// that can never be part of a complete message (see
    /// [`discard_orphans`](Self::discard_orphans)) is dropped instead of being held.
    pub(crate) fn push_received(
        &mut self,
        chunk: ChunkPayloadData,
        cumulative_tsn: Option<u32>,
    ) -> bool {
        if chunk.stream_identifier != self.si {
            return false;
        }
        let Some(chunk) = self.push_to_partial(chunk) else {
            return false;
        };
        if let Some(cum) = cumulative_tsn
            && self.is_orphan(&chunk, cum)
        {
            self.orphans_dropped += 1;
            return false;
        }
        if self.interleaved {
            return self.push_interleaved(chunk);
        }

        if chunk.unordered {
            let tsn = chunk.tsn;
            if self.unordered_chunks.contains(tsn) {
                return false;
            }
            self.n_bytes += chunk.user_data.len();
            self.placement_work += 1;
            self.unordered_chunks.insert(chunk);

            // Find the message this chunk completes, if any, and append it to the
            // unordered array.
            if let Some(cset) = self.find_complete_unordered_chunk_set(tsn) {
                self.unordered.push_back(cset);
                return true;
            }

            false
        } else {
            // This is an ordered chunk
            if sna16lt(chunk.stream_sequence_number, self.next_ssn) {
                return false;
            }

            if chunk.beginning_fragment {
                let ssn = chunk.stream_sequence_number;
                self.drop_superseded(chunk.tsn, |set| {
                    if set.ssn == ssn {
                        std::cmp::Ordering::Equal
                    } else if sna16gt(set.ssn, ssn) {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                });
            }

            self.n_bytes += chunk.user_data.len();

            // `ordered` is a map by SSN: the message's set is found, or put in, without
            // scanning or shifting the others.
            let ssn = chunk.stream_sequence_number;
            let key = self.ordered_place(ssn, 0);
            self.placement_work += 1;
            if let Some(s) = self.ordered.get_mut(&key)
                && s.ssn == ssn
            {
                return s.push(chunk);
            }

            // If not found, create a new chunkSet and insert it in SSN order
            // (this branch is only reached for ordered chunks).
            let mut cset = Assembly::new(self.next_arrival, ssn, chunk.payload_type);
            self.next_arrival += 1;
            let ok = cset.push(chunk);
            self.placement_work += 1;
            self.ordered_keys.note(key);
            self.ordered.insert(key, cset);

            ok
        }
    }

    /// A fragment of the message in partial delivery goes to it; any other is given back.
    ///
    /// With I-DATA the message is named by its U bit and Message Identifier, and with DATA an
    /// ordered one by its Stream Sequence Number. An unordered DATA message has no number of
    /// its own, so a fragment belongs to it when it is the next TSN after the fragments it
    /// holds (RFC 9260 6.9: a message's fragments have consecutive TSNs) and does not begin
    /// a message; the fragments after it that are already held join it.
    fn push_to_partial(&mut self, chunk: ChunkPayloadData) -> Option<ChunkPayloadData> {
        let Some(p) = self.partial.as_mut() else {
            return Some(chunk);
        };
        let len = chunk.user_data.len();
        let next = p.set.next_part.unwrap_or_default();
        if self.interleaved {
            if chunk.unordered != p.unordered || chunk.mid != p.set.mid {
                return Some(chunk);
            }
            if sna32gte(chunk.fsn, next) && p.set.insert_fragment(chunk) {
                self.n_bytes += len;
            }
            return None;
        }
        if !p.unordered {
            if chunk.unordered || chunk.stream_sequence_number != p.set.ssn {
                return Some(chunk);
            }
            let before = p.set.fragment_count();
            if sna32gte(chunk.tsn, next) {
                p.set.push(chunk);
            }
            if p.set.fragment_count() > before {
                self.n_bytes += len;
            }
            return None;
        }
        if !chunk.unordered || chunk.beginning_fragment || p.set.expected_tail() != Some(chunk.tsn)
        {
            return Some(chunk);
        }
        p.set.append(chunk);
        self.n_bytes += len;
        // The fragments after it may have come first.
        while let Some(tsn) = p.set.expected_tail() {
            if self
                .unordered_chunks
                .get(tsn)
                .is_none_or(|c| c.beginning_fragment)
            {
                break;
            }
            let Some(c) = self.unordered_chunks.remove(tsn) else {
                break;
            };
            p.set.append(c);
        }
        None
    }

    /// Takes out the complete message that holds the fragment with `tsn`, if there is one.
    ///
    /// Every complete message is taken out as soon as its last fragment arrives, so a new
    /// fragment can complete only the message it belongs to: the one from the nearest
    /// beginning fragment at or before it to the nearest ending fragment at or after it, if
    /// the TSNs between them are all held. Each step is a binary search, so a peer sending
    /// many fragments that never complete costs no rescan of what is already held.
    pub(crate) fn find_complete_unordered_chunk_set(&mut self, tsn: u32) -> Option<Chunks> {
        let (begin, end) = self.unordered_chunks.complete_around(tsn)?;
        let chunks = self.unordered_chunks.take_run(begin, end);
        let arrival = self.next_arrival;
        self.next_arrival += 1;
        Some(Chunks::new(arrival, 0, chunks[0].payload_type, chunks))
    }

    pub(crate) fn is_readable(&self) -> bool {
        // No other message of a stream is read while one is in partial delivery (RFC 6458
        // 3.1.4, 8.1.20).
        if self.partial.is_some() {
            return false;
        }
        // Check unordered first
        if !self.unordered.is_empty() {
            // The chunk sets in self.unordered should all be complete.
            return true;
        }

        // Check ordered sets
        if let Some(cset) = self.ordered.values().next()
            && cset.is_complete()
            && self.is_due(cset)
        {
            return true;
        }
        false
    }

    fn readable_unordered_chunks(&self) -> Option<&Chunks> {
        self.unordered.front()
    }

    fn readable_ordered_chunks(&self) -> Option<&Assembly> {
        let ordered = self.ordered.values().next();
        if let Some(chunks) = ordered {
            if !chunks.is_complete() {
                return None;
            }
            if !self.is_due(chunks) {
                return None;
            }
            Some(chunks)
        } else {
            None
        }
    }

    pub(crate) fn read(&mut self) -> Option<Chunks> {
        if self.partial.is_some() {
            return None;
        }
        let chunks = if let (Some(unordered_chunks), Some(ordered_chunks)) = (
            self.readable_unordered_chunks(),
            self.readable_ordered_chunks(),
        ) {
            if unordered_chunks.arrival < ordered_chunks.arrival {
                self.unordered.pop_front()?
            } else {
                let (ssn, mid) = (ordered_chunks.ssn, ordered_chunks.mid);
                self.delivered(ssn, mid);
                self.ordered.pop_first()?.1.into_chunks()
            }
        } else {
            // Check unordered first
            if !self.unordered.is_empty() {
                self.unordered.pop_front()?
            } else {
                // Now, check ordered
                let chunks = self.ordered.values().next()?;
                if !chunks.is_complete() {
                    return None;
                }
                if !self.is_due(chunks) {
                    return None;
                }
                let (ssn, mid) = (chunks.ssn, chunks.mid);
                self.delivered(ssn, mid);
                self.ordered.pop_first()?.1.into_chunks()
            }
        };

        self.subtract_num_bytes(chunks.len());

        Some(chunks)
    }

    /// Use last_ssn to locate a chunkSet then remove it if the set has
    /// not been complete
    pub(crate) fn forward_tsn_for_ordered(&mut self, last_ssn: u16) {
        self.forward_passes += 1;
        if self.partial.as_ref().is_some_and(|p| {
            !p.unordered && sna16lte(p.set.ssn, last_ssn) && !p.set.remaining_complete()
        }) {
            self.abort_partial();
        }
        let num_bytes = self
            .ordered
            .values()
            .filter(|s| sna16lte(s.ssn, last_ssn) && !s.is_complete())
            .fold(0, |n, s| n + s.len());
        self.subtract_num_bytes(num_bytes);

        self.ordered
            .retain(|_, s| !sna16lte(s.ssn, last_ssn) || s.is_complete());

        // Finally, forward next_ssn
        if sna16lte(self.next_ssn, last_ssn) {
            self.next_ssn = last_ssn.wrapping_add(1);
        }
    }

    /// Remove all fragments in the unordered sets that contains chunks
    /// equal to or older than `new_cumulative_tsn`.
    /// We know all sets in the r.unordered are complete ones.
    /// Just remove chunks that are equal to or older than new_cumulative_tsn
    /// from the unordered_chunks
    pub(crate) fn forward_tsn_for_unordered(&mut self, new_cumulative_tsn: u32) {
        // RFC 3758 3.6: the fragment the unordered message in partial delivery needs next is
        // skipped (were it received, it would be with the message), so it will not be
        // completed.
        if self.partial.as_ref().is_some_and(|p| {
            p.unordered
                && !p.set.by_fsn
                && p.set
                    .expected_tail()
                    .is_some_and(|tsn| sna32lte(tsn, new_cumulative_tsn))
        }) {
            self.abort_partial();
        }
        for c in self.unordered_chunks.take_through(new_cumulative_tsn) {
            self.subtract_num_bytes(c.user_data.len());
        }
    }

    /// RFC 6525 5.2.4 G4, G5 and 5.2.7 H5: the TSNs and Stream Sequence Numbers start over.
    /// As after a FORWARD TSN past everything received, the messages that are complete are
    /// delivered, in their order, and the fragments of the others are dropped; the next
    /// ordered message expected has sequence number 0.
    pub(crate) fn reset_sequence_numbers(&mut self) {
        if self
            .partial
            .as_ref()
            .is_some_and(|p| !p.set.remaining_complete())
        {
            self.abort_partial();
        }
        let mut dropped = 0;
        for set in std::mem::take(&mut self.ordered).into_values() {
            if set.is_complete() {
                // Readable whatever its number: the numbers before it will not come.
                self.unordered.push_back(set.into_chunks());
            } else {
                dropped += set.len();
            }
        }
        dropped += self
            .unordered_chunks
            .clear()
            .iter()
            .map(|c| c.user_data.len())
            .sum::<usize>();
        dropped += std::mem::take(&mut self.unordered_partial)
            .values()
            .map(|s| s.len())
            .sum::<usize>();
        self.partial_candidates.clear();
        self.subtract_num_bytes(dropped);
        self.next_ssn = 0;
        self.next_mid = 0;
    }

    /// Drops the fragments that can never be part of a complete message, `cumulative_tsn`
    /// being the receiver's cumulative TSN, and returns how many fragments were dropped.
    ///
    /// A message's first fragment has the B bit and the lowest TSN of the message: with DATA
    /// its fragments take consecutive TSNs (RFC 9260 6.9, step 2), with I-DATA they are sent in
    /// Fragment Sequence Number order, each with a TSN above the one before (RFC 8260 2.1).
    /// So a fragment that does not begin a message, when every TSN below it has been received
    /// and none of them is held with it, belongs to a message whose start went somewhere else:
    /// nothing that can still arrive completes it. A peer that resets a stream before the
    /// message it is sending on it has all its TSNs sends exactly that: the rest of the message
    /// comes after the reset's Sender's Last Assigned TSN, and RFC 6525 5.2.2 E2/E4 makes it
    /// data of the stream as it is after the reset. Kept, such fragments would sit in front of
    /// the messages of whatever uses the stream next: the next message with the same Stream
    /// Sequence Number (or Message Identifier) would be put together with them and never
    /// complete, and every ordered message after it would wait behind it for good, all of
    /// them acknowledged.
    ///
    /// The message in partial delivery is not looked at: its earlier fragments were read.
    pub(crate) fn discard_orphans(&mut self, cumulative_tsn: u32) -> usize {
        // Every TSN below `tsn` has been received (or skipped by a FORWARD TSN).
        let below_received = |tsn: u32| sna32lte(tsn.wrapping_sub(1), cumulative_tsn);
        let mut dropped_bytes = 0;
        let mut dropped = 0;

        if self.interleaved {
            // One set is one message (one Message Identifier): its fragment with the lowest
            // FSN is the earliest sent of those held. Without the B bit, and with every TSN
            // below it received, the first fragment went elsewhere.
            let orphaned = |s: &Assembly| {
                s.next_part.is_none()
                    && s.first()
                        .is_some_and(|c| !c.beginning_fragment && below_received(c.tsn))
            };
            self.unordered_partial.retain(|_, s| {
                let keep = !orphaned(s);
                if !keep {
                    dropped += s.fragment_count();
                    dropped_bytes += s.len();
                }
                keep
            });
            self.note_all_partial();
            self.ordered.retain(|_, s| {
                let keep = !orphaned(s);
                if !keep {
                    dropped += s.fragment_count();
                    dropped_bytes += s.len();
                }
                keep
            });
        } else {
            // Ordered: a set holds the fragments with one Stream Sequence Number, and may hold
            // the orphaned rest of an earlier message that had the same number in front of a
            // later message's fragments. Its leading fragments up to the first B bit go when
            // the TSN before the first of them has been received: it is not in the set.
            for set in self.ordered.values_mut() {
                if set.next_part.is_some() {
                    continue;
                }
                let Some(first) = set.first() else {
                    continue;
                };
                if first.beginning_fragment || !below_received(first.tsn) {
                    continue;
                }
                for c in set.take_until_beginning() {
                    dropped += 1;
                    dropped_bytes += c.user_data.len();
                }
                if let Some(c) = set.first() {
                    // What is left is another message: its own protocol identifier.
                    let (ppi, ppid) = (c.payload_type, c.ppid());
                    set.ppi = ppi;
                    set.ppid = ppid;
                }
            }
            self.ordered.retain(|_, s| !s.has_no_fragment());

            // Unordered: a fragment without the B bit whose TSN before it was received and is
            // not held here, or was itself dropped as an orphan, and the fragments that follow
            // it without a gap or a B bit.
            let mut prev_kept: Option<u32> = None;
            let mut prev_dropped: Option<u32> = None;
            let mut drop_tsns = vec![];
            for c in self.unordered_chunks.iter() {
                let before = c.tsn.wrapping_sub(1);
                let orphan = !c.beginning_fragment
                    && (prev_dropped == Some(before)
                        || (prev_kept != Some(before) && below_received(c.tsn)));
                if orphan {
                    drop_tsns.push(c.tsn);
                    prev_dropped = Some(c.tsn);
                } else {
                    prev_kept = Some(c.tsn);
                }
            }
            for tsn in drop_tsns {
                if let Some(c) = self.unordered_chunks.remove(tsn) {
                    dropped += 1;
                    dropped_bytes += c.user_data.len();
                }
            }
        }
        self.subtract_num_bytes(dropped_bytes);
        self.orphans_dropped += dropped;
        dropped
    }

    /// Where the chunk with `tsn` is held for reordering, if it is: in a message that is not
    /// readable whole (incomplete, or complete but not the next ordered message) and not in
    /// partial delivery (RFC 9260 6.9). A chunk of a message the application can read now,
    /// or has read part of, is not.
    fn held_for_reordering(&self, tsn: u32) -> Option<HeldAt> {
        for (i, (&set, s)) in self.ordered.iter().enumerate() {
            // With I-DATA the fragments are in FSN order, which is their TSN order too: the
            // sender numbers a message's fragments in sequence (RFC 8260 2.1).
            if s.holds_tsn(tsn) {
                let readable = i == 0 && s.is_complete() && self.is_due(s);
                return (!readable && s.next_part.is_none()).then_some(HeldAt::Ordered { set });
            }
        }
        if self.unordered_chunks.contains(tsn) {
            return Some(HeldAt::Unordered);
        }
        for (&set, s) in &self.unordered_partial {
            if s.holds_tsn(tsn) {
                return Some(HeldAt::UnorderedInterleaved { set });
            }
        }
        None
    }

    /// Whether the chunk with `tsn` is held for reordering (see `held_for_reordering`).
    pub(crate) fn is_held_for_reordering(&self, tsn: u32) -> bool {
        self.held_for_reordering(tsn).is_some()
    }

    /// Drops the chunk with `tsn` if it is held for reordering (see `held_for_reordering`):
    /// RFC 9260 6.2, a receiver whose window is closed dropping "the largest TSN held for
    /// reordering" to take a chunk that fills a gap. Returns its user data's length.
    pub(crate) fn remove_held(&mut self, tsn: u32) -> Option<usize> {
        let chunk = match self.held_for_reordering(tsn)? {
            HeldAt::Ordered { set } => {
                let s = self.ordered.get_mut(&set)?;
                let c = s.remove_tsn(tsn)?;
                if s.has_no_fragment() {
                    self.ordered.remove(&set);
                }
                c
            }
            HeldAt::Unordered => self.unordered_chunks.remove(tsn)?,
            HeldAt::UnorderedInterleaved { set } => {
                let s = self.unordered_partial.get_mut(&set)?;
                let c = s.remove_tsn(tsn)?;
                if s.has_no_fragment() {
                    self.unordered_partial.remove(&set);
                }
                self.note_partial(set);
                c
            }
        };
        let n = chunk.user_data.len();
        self.subtract_num_bytes(n);
        Some(n)
    }

    pub(crate) fn subtract_num_bytes(&mut self, n_bytes: usize) {
        if self.n_bytes >= n_bytes {
            self.n_bytes -= n_bytes;
        } else {
            self.n_bytes = 0;
        }
    }

    pub(crate) fn get_num_bytes(&self) -> usize {
        self.n_bytes
    }

    /// Ends the partial delivery under way without its last part, dropping what is held of it.
    fn abort_partial(&mut self) {
        if let Some(p) = self.partial.take() {
            self.subtract_num_bytes(p.set.len());
            self.partial_aborted = Some(PartialAbort {
                unordered: p.unordered,
                sequence: if p.set.by_fsn {
                    p.set.mid
                } else {
                    u32::from(p.set.ssn)
                },
            });
        }
    }

    /// The partial delivery that ended without its last part since the last call, if one did.
    pub(crate) fn take_partial_abort(&mut self) -> Option<PartialAbort> {
        self.partial_aborted.take()
    }

    /// Whether a message of this stream is in partial delivery.
    pub(crate) fn in_partial_delivery(&self) -> bool {
        self.partial.is_some()
    }

    /// Whether the queue holds a message the application has not read all of and that is all
    /// here: a complete message that is readable, or the rest of the one in partial delivery.
    pub(crate) fn holds_whole_message(&self) -> bool {
        self.is_readable()
            || self
                .partial
                .as_ref()
                .is_some_and(|p| p.set.remaining_complete())
    }

    /// The message that can start delivering in parts: one whose fragments from the first
    /// on, without a gap, come to `threshold` bytes or more. Ordered, only the one that is
    /// due (the next Stream Sequence Number or Message Identifier); unordered, the first such.
    fn part_candidate(&mut self, threshold: usize) -> Option<PartCandidate> {
        // This runs after every DATA chunk (`Association::reindex_stream`), so nothing here
        // walks the fragments or the messages held (perf-1): a candidate's leading fragments
        // come to `threshold` bytes, all of them held, so with fewer held there is none; a
        // message's leading run is kept up to date as fragments come (`Assembly::leading_run`);
        // the unordered messages that can start are indexed by their run's bytes
        // (`Candidates`), the unordered DATA ones by their segment (`UnorderedData`).
        if self.n_bytes < threshold {
            return None;
        }
        if let Some(set) = self.ordered.values().next()
            && self.is_due(set)
            && set
                .leading_run()
                .is_some_and(|(_, bytes, ends)| !ends && bytes >= threshold)
        {
            return Some(PartCandidate::Ordered);
        }
        if let Some(key) = self.partial_candidates.first(threshold) {
            return Some(PartCandidate::UnorderedInterleaved(key));
        }
        let begins: Vec<u32> = self
            .unordered_chunks
            .iter()
            .filter(|c| c.beginning_fragment)
            .map(|c| c.tsn)
            .collect();
        let mut found = None;
        for begin in begins {
            let mut bytes = 0;
            for (i, c) in self.unordered_chunks.iter_from(begin).enumerate() {
                walked(1);
                if c.tsn != begin.wrapping_add(i as u32)
                    || (i > 0 && c.beginning_fragment)
                    || c.ending_fragment
                {
                    break;
                }
                bytes += c.user_data.len();
            }
            if bytes >= threshold && bytes > 0 {
                found = Some(begin);
                break;
            }
        }
        if let Some(tsn) = found {
            return Some(PartCandidate::UnorderedData(tsn));
        }
        None
    }

    /// Whether [`read_part`](Self::read_part) with this `threshold` has something to return.
    pub(crate) fn part_readable(&mut self, threshold: usize) -> bool {
        match &self.partial {
            // Whether the next fragment to read is held: its run, not how long it is.
            Some(p) => p.set.leading_run().is_some(),
            None => self.is_readable() || self.part_candidate(threshold.max(1)).is_some(),
        }
    }

    /// RFC 9260 6.9, the partial delivery API: the next part of a message on this stream.
    ///
    /// While a message is in partial delivery, the fragments of it that follow the last part
    /// read without a gap. Otherwise a complete message, whole, as [`read`](Self::read) gives
    /// it; and failing that the first fragments of a message that come to `threshold` bytes
    /// (the partial delivery point, RFC 6458 8.1.21), which puts it in partial delivery.
    pub(crate) fn read_part(&mut self, threshold: usize) -> Option<MessagePart> {
        if let Some(p) = self.partial.as_mut() {
            let (taken, ends) = p.set.take_leading()?;
            let chunks = p.set.part(taken);
            let unordered = p.unordered;
            if ends {
                self.partial = None;
            }
            self.subtract_num_bytes(chunks.len());
            return Some(MessagePart {
                chunks,
                unordered,
                first: false,
                end_of_record: ends,
            });
        }
        if self.is_readable() {
            let chunks = self.read()?;
            let unordered = chunks.chunks.first().is_some_and(|c| c.unordered);
            return Some(MessagePart {
                chunks,
                unordered,
                first: true,
                end_of_record: true,
            });
        }
        let (mut set, unordered) = match self.part_candidate(threshold.max(1))? {
            PartCandidate::Ordered => {
                let (_, set) = self.ordered.pop_first()?;
                // The messages after it are due once it ends.
                self.delivered(set.ssn, set.mid);
                (set, false)
            }
            PartCandidate::UnorderedInterleaved(key) => {
                let set = self.unordered_partial.remove(&key)?;
                self.note_partial(key);
                (set, true)
            }
            PartCandidate::UnorderedData(begin) => {
                // The first fragment and those after it without a gap, a B bit or an E bit.
                let count = self
                    .unordered_chunks
                    .iter_from(begin)
                    .enumerate()
                    .take_while(|(i, c)| {
                        c.tsn == begin.wrapping_add(*i as u32)
                            && (*i == 0 || (!c.beginning_fragment && !c.ending_fragment))
                    })
                    .count();
                let first = self.unordered_chunks.key(begin);
                let run = self
                    .unordered_chunks
                    .take_run(first, first + count.saturating_sub(1) as u64);
                let arrival = self.next_arrival;
                self.next_arrival += 1;
                (Assembly::from_run(arrival, run), true)
            }
        };
        let (taken, ends) = set.take_leading()?;
        let chunks = set.part(taken);
        self.subtract_num_bytes(chunks.len());
        if !ends {
            self.partial = Some(Partial { set, unordered });
        }
        Some(MessagePart {
            chunks,
            unordered,
            first: true,
            end_of_record: ends,
        })
    }

    /// Whether the queue holds no fragment and no message, and no message is in partial
    /// delivery (one whose next fragment is still to come has to hear of a FORWARD TSN).
    pub(crate) fn is_empty(&self) -> bool {
        self.n_bytes == 0
            && self.partial.is_none()
            && self.ordered.is_empty()
            && self.unordered.is_empty()
            && self.unordered_chunks.is_empty()
            && self.unordered_partial.is_empty()
    }
}
