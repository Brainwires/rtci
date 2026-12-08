//! One continuous outgoing stream out of whatever incoming stream is forwarded at the moment.
//!
//! A subscriber's video sender has one SSRC; behind it the SFU forwards one simulcast layer
//! after another (each its own incoming SSRC, sequence numbers and timestamps), or one SVC
//! stream with some frames left out. The receiver must see one stream: sequence numbers that go
//! up by one per packet with no gap it would ask to have repaired, timestamps that never go
//! back, and (VP8) PictureIDs that count on. [`StreamRewriter`] keeps that:
//!
//! * **At a switch** ([`StreamRewriter::switch`], on the first packet of a key frame of the new
//!   layer) the new layer's sequence number is mapped to the last one sent plus one, its
//!   timestamp to the last one sent plus the time that passed since (in the codec's clock,
//!   at least 1), its PictureID and TL0PICIDX to the last ones plus one.
//! * **Within a layer** every packet keeps its distance from the switch packet: a packet lost
//!   on the way in leaves a gap the receiver asks for (its NACK is answered from the subscriber
//!   leg's own history, the engine's responder; the SFU asks the publisher for the packet on
//!   its leg), and a packet that arrives late (a retransmission) is mapped by the same offset.
//! * **A packet left out on purpose** ([`StreamRewriter::skip`], SVC: a frame of a layer the
//!   subscriber does not get) closes its gap: the packets after it move down by one.
//! * Packets of the previous layer that arrive after the switch, and packets of the new layer
//!   from before the switch point, are not forwarded.

use std::time::Instant;

use rtci::rtp;

use crate::vp8::{Vp8Ids, picture_id_modulus};

/// How far back (in sequence numbers) a late packet is still mapped.
const MAX_LATE: u64 = 1 << 14;

/// The last packet sent on the outgoing stream.
#[derive(Debug, Clone, Copy)]
struct Last {
    sequence_number: u16,
    timestamp: u32,
    at: Instant,
    picture_id: Option<u16>,
    tl0_pic_idx: Option<u8>,
}

/// The incoming stream being forwarded.
#[derive(Debug, Clone)]
struct Source {
    ssrc: u32,
    /// The extended sequence number of the switch packet: nothing older is forwarded.
    first: u64,
    /// The highest extended sequence number seen.
    highest: u64,
    /// From which extended sequence number on which offset applies (out = in - offset),
    /// ascending.
    offsets: Vec<(u64, u16)>,
    timestamp_offset: u32,
    picture_id_offset: u16,
    tl0_offset: u8,
}

impl Source {
    /// The extended sequence number of `sequence_number`, the one nearest the highest seen.
    fn extend(&self, sequence_number: u16) -> u64 {
        let delta = i64::from(sequence_number.wrapping_sub(self.highest as u16) as i16);
        (self.highest as i64 + delta) as u64
    }

    fn offset(&self, extended: u64) -> u16 {
        self.offsets
            .iter()
            .rev()
            .find(|(from, _)| *from <= extended)
            .map_or(0, |(_, offset)| *offset)
    }
}

/// Rewrites what the SFU forwards to one subscriber into one continuous stream (module
/// documentation).
#[derive(Debug, Clone)]
pub struct StreamRewriter {
    clock_rate: u32,
    last: Option<Last>,
    source: Option<Source>,
    vp8: bool,
}

impl StreamRewriter {
    /// A rewriter for a stream whose RTP clock runs at `clock_rate`; `vp8`: the payloads carry
    /// the VP8 payload descriptor, whose PictureID and TL0PICIDX are rewritten too.
    pub fn new(clock_rate: u32, vp8: bool) -> Self {
        Self {
            clock_rate: clock_rate.max(1),
            last: None,
            source: None,
            vp8,
        }
    }

    /// The SSRC of the incoming stream being forwarded.
    pub fn source(&self) -> Option<u32> {
        self.source.as_ref().map(|s| s.ssrc)
    }

    /// The sequence number of the last packet sent.
    pub fn last_sequence_number(&self) -> Option<u16> {
        self.last.map(|l| l.sequence_number)
    }

    /// Forgets the incoming stream (its publisher left); the outgoing stream goes on from its
    /// last packet at the next [`switch`](Self::switch).
    pub fn reset_source(&mut self) {
        self.source = None;
    }

    /// Starts forwarding `packet`'s stream from `packet` on (the first packet of a key frame),
    /// arrived at `now`, and rewrites `packet`.
    pub fn switch(&mut self, now: Instant, packet: &mut rtp::Packet) {
        let header = &packet.header;
        let (out_sequence, out_timestamp) = match self.last {
            Some(last) => {
                let elapsed = now.saturating_duration_since(last.at);
                let ticks = (elapsed.as_secs_f64() * f64::from(self.clock_rate)).round();
                let ticks = (ticks as u64).clamp(1, u64::from(u32::MAX / 2)) as u32;
                (
                    last.sequence_number.wrapping_add(1),
                    last.timestamp.wrapping_add(ticks),
                )
            }
            None => (header.sequence_number, header.timestamp),
        };
        let first = (1u64 << 32) + u64::from(header.sequence_number);
        let mut source = Source {
            ssrc: header.ssrc,
            first,
            highest: first,
            offsets: vec![(first, header.sequence_number.wrapping_sub(out_sequence))],
            timestamp_offset: header.timestamp.wrapping_sub(out_timestamp),
            picture_id_offset: 0,
            tl0_offset: 0,
        };
        if self.vp8
            && let Some(ids) = Vp8Ids::read(&packet.payload)
        {
            if let Some((picture_id, fifteen)) = ids.picture_id {
                let modulus = picture_id_modulus(fifteen);
                let out = self
                    .last
                    .and_then(|l| l.picture_id)
                    .map_or(picture_id, |p| (p + 1) % modulus);
                // In the field's width: out = (in - offset) mod width.
                source.picture_id_offset = (picture_id + modulus - out) % modulus;
            }
            if let Some(tl0) = ids.tl0_pic_idx {
                let out = self
                    .last
                    .and_then(|l| l.tl0_pic_idx)
                    .map_or(tl0, |t| t.wrapping_add(1));
                source.tl0_offset = tl0.wrapping_sub(out);
            }
        }
        self.source = Some(source);
        let forwarded = self.rewrite(now, packet);
        debug_assert!(forwarded, "the switch packet is forwarded");
    }

    /// Rewrites a packet of the stream being forwarded. `false` (and the packet untouched)
    /// when it is not that stream's, or is older than the switch point.
    pub fn rewrite(&mut self, now: Instant, packet: &mut rtp::Packet) -> bool {
        let Some(source) = self.source.as_mut() else {
            return false;
        };
        if packet.header.ssrc != source.ssrc {
            return false;
        }
        let extended = source.extend(packet.header.sequence_number);
        if extended < source.first || extended + MAX_LATE < source.highest {
            return false;
        }
        if extended > source.highest {
            source.highest = extended;
            // Offsets of packets too old to be mapped are dropped, the one in force kept.
            let keep_from = source.highest.saturating_sub(MAX_LATE);
            while source.offsets.len() > 1 && source.offsets[1].0 <= keep_from {
                source.offsets.remove(0);
            }
        }
        let sequence_number = (extended as u16).wrapping_sub(source.offset(extended));
        let timestamp = packet
            .header
            .timestamp
            .wrapping_sub(source.timestamp_offset);
        let mut picture_id = None;
        let mut tl0_pic_idx = None;
        if self.vp8
            && let Some(ids) = Vp8Ids::read(&packet.payload)
        {
            let pid = ids.picture_id.map(|(p, fifteen)| {
                let modulus = picture_id_modulus(fifteen);
                (p + modulus - source.picture_id_offset % modulus) % modulus
            });
            let tl0 = ids.tl0_pic_idx.map(|t| t.wrapping_sub(source.tl0_offset));
            if pid.is_some() || tl0.is_some() {
                let mut payload = packet.payload.to_vec();
                ids.write(&mut payload, pid.unwrap_or(0), tl0.unwrap_or(0));
                packet.payload = payload.into();
            }
            picture_id = pid;
            tl0_pic_idx = tl0;
        }
        packet.header.sequence_number = sequence_number;
        packet.header.timestamp = timestamp;
        let newer = self
            .last
            .is_none_or(|l| sequence_number.wrapping_sub(l.sequence_number) as i16 > 0);
        if newer {
            self.last = Some(Last {
                sequence_number,
                timestamp,
                at: now,
                picture_id: picture_id.or(self.last.and_then(|l| l.picture_id)),
                tl0_pic_idx: tl0_pic_idx.or(self.last.and_then(|l| l.tl0_pic_idx)),
            });
        }
        true
    }

    /// The stream being forwarded leaves `packet` out (SVC: a frame of a layer this subscriber
    /// does not get). A packet in order closes its gap: the packets after it move down by one.
    /// A late one changes nothing (its place was kept, the receiver may ask for it).
    pub fn skip(&mut self, packet: &rtp::Packet) {
        let Some(source) = self.source.as_mut() else {
            return;
        };
        if packet.header.ssrc != source.ssrc {
            return;
        }
        let extended = source.extend(packet.header.sequence_number);
        if extended < source.first || extended < source.highest {
            return;
        }
        source.highest = extended;
        let offset = source.offset(extended).wrapping_add(1);
        source.offsets.push((extended + 1, offset));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::time::Duration;

    fn packet(ssrc: u32, sequence_number: u16, timestamp: u32) -> rtp::Packet {
        rtp::Packet {
            header: rtp::header::Header {
                ssrc,
                sequence_number,
                timestamp,
                ..Default::default()
            },
            payload: Bytes::from_static(&[0x10, 0x00]),
        }
    }

    /// A VP8 packet with a 15-bit PictureID and a TL0PICIDX.
    fn vp8(ssrc: u32, sequence_number: u16, timestamp: u32, pid: u16, tl0: u8) -> rtp::Packet {
        let mut p = packet(ssrc, sequence_number, timestamp);
        p.payload = Bytes::from(vec![
            0x90,
            0xc0,
            0x80 | (pid >> 8) as u8,
            pid as u8,
            tl0,
            0x00,
        ]);
        p
    }

    fn ids(p: &rtp::Packet) -> (u16, u8) {
        let ids = Vp8Ids::read(&p.payload).unwrap();
        (ids.picture_id.unwrap().0, ids.tl0_pic_idx.unwrap())
    }

    /// Two layers with unrelated sequence numbers, timestamps and PictureIDs: across the
    /// switch the sequence number goes on by one, the timestamp by the time that passed, the
    /// PictureID and TL0PICIDX by one; the previous layer is no longer forwarded, nor the new
    /// layer's packets from before the switch.
    #[test]
    fn a_switch_continues_sequence_timestamp_and_picture_id() {
        let t0 = Instant::now();
        let mut r = StreamRewriter::new(90_000, true);
        let mut first = vp8(1, 1000, 50_000, 100, 7);
        r.switch(t0, &mut first);
        assert_eq!(
            first.header.sequence_number, 1000,
            "the first stream keeps its numbers"
        );
        assert_eq!(first.header.timestamp, 50_000);
        for i in 1..=3u16 {
            let mut p = vp8(
                1,
                1000 + i,
                50_000 + 3000 * u32::from(i),
                100 + i,
                7 + i as u8,
            );
            assert!(r.rewrite(t0 + Duration::from_millis(33 * u64::from(i)), &mut p));
            assert_eq!(p.header.sequence_number, 1000 + i);
            assert_eq!(ids(&p), (100 + i, 7 + i as u8));
        }
        // 40 ms after the last packet, a key frame of the other layer.
        let at = t0 + Duration::from_millis(99 + 40);
        let mut key = vp8(2, 60_000, 9_000_000, 30_000, 200);
        let mut old_of_new = vp8(2, 59_999, 8_997_000, 29_999, 199);
        r.switch(at, &mut key);
        assert_eq!(key.header.sequence_number, 1004);
        assert_eq!(key.header.timestamp, 50_000 + 9000 + 3600);
        assert_eq!(ids(&key), (104, 11));
        let mut next = vp8(2, 60_001, 9_003_000, 30_001, 200);
        assert!(r.rewrite(at, &mut next));
        assert_eq!(next.header.sequence_number, 1005);
        assert_eq!(next.header.timestamp, 50_000 + 9000 + 3600 + 3000);
        assert_eq!(ids(&next), (105, 11));
        // The previous layer and the new one's earlier packets are not forwarded.
        let mut stale = vp8(1, 1004, 62_000, 104, 11);
        assert!(!r.rewrite(at, &mut stale));
        assert!(!r.rewrite(at, &mut old_of_new));
        assert_eq!(r.source(), Some(2));
    }

    /// Sequence numbers wrap; a packet lost on the way in leaves its gap, and arriving late (a
    /// retransmission) it is mapped into that gap.
    #[test]
    fn wraps_and_late_packets_keep_their_place() {
        let t = Instant::now();
        let mut r = StreamRewriter::new(90_000, false);
        let mut a = packet(7, 65_534, 0);
        r.switch(t, &mut a);
        let mut b = packet(7, 65_535, 0);
        assert!(r.rewrite(t, &mut b));
        let mut d = packet(7, 1, 0);
        assert!(r.rewrite(t, &mut d));
        assert_eq!(d.header.sequence_number, 1, "65534 -> 65534, so 1 -> 1");
        let mut c = packet(7, 0, 0);
        assert!(r.rewrite(t, &mut c), "late");
        assert_eq!(c.header.sequence_number, 0);
        assert_eq!(
            r.last_sequence_number(),
            Some(1),
            "a late packet is not the last"
        );
    }

    /// A frame left out on purpose closes its gap: the packets after it move down; a late
    /// packet from before it keeps its number.
    #[test]
    fn skipped_packets_close_their_gap() {
        let t = Instant::now();
        let mut r = StreamRewriter::new(90_000, false);
        let mut p = packet(3, 10, 0);
        r.switch(t, &mut p);
        // 11 is lost on the way in; 12 and 13 are skipped; 14 and 15 forwarded.
        r.skip(&packet(3, 12, 0));
        r.skip(&packet(3, 13, 0));
        let mut p14 = packet(3, 14, 0);
        assert!(r.rewrite(t, &mut p14));
        assert_eq!(p14.header.sequence_number, 12);
        let mut p15 = packet(3, 15, 0);
        assert!(r.rewrite(t, &mut p15));
        assert_eq!(p15.header.sequence_number, 13);
        // 11 arrives late (a retransmission): its place was kept.
        let mut p11 = packet(3, 11, 0);
        assert!(r.rewrite(t, &mut p11));
        assert_eq!(p11.header.sequence_number, 11);
    }

    /// The first switch keeps the incoming numbers; at the next one the time base is the
    /// arrival time of the last packet, and at least one tick passes.
    #[test]
    fn at_least_one_tick_between_layers() {
        let t = Instant::now();
        let mut r = StreamRewriter::new(48_000, false);
        let mut a = packet(1, 5, 1000);
        r.switch(t, &mut a);
        let mut b = packet(2, 900, 77);
        r.switch(t, &mut b);
        assert_eq!(b.header.sequence_number, 6);
        assert_eq!(b.header.timestamp, 1001);
        r.reset_source();
        assert_eq!(r.source(), None);
        let mut c = packet(3, 1, 1);
        assert!(!r.rewrite(t, &mut c), "no source");
        r.switch(t + Duration::from_millis(20), &mut c);
        assert_eq!(c.header.sequence_number, 7);
        assert_eq!(c.header.timestamp, 1001 + 960);
    }
}
