//! NACK Generator Interceptor - Generates NACK requests for missing packets.

use super::receive_log::ReceiveLog;
use super::{older_than, stream_supports_nack};
use crate::Interceptor;
use crate::stream_info::StreamInfo;
use crate::{Attribute, AttributedPacket, Packet, TaggedPacket};
use sansio::Protocol;
use shared::TransportContext;
use shared::error::Error;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

/// Builder for the NackGeneratorInterceptor.
///
/// # Example
///
/// ```
/// use rtci_interceptor::{Slot, Registry, NackGeneratorBuilder};
/// use std::time::Duration;
///
/// let chain = Registry::new()
///     .with(Slot::NackGenerator, NackGeneratorBuilder::new()
///         .with_size(512)
///         .with_interval(Duration::from_millis(20))
///         .with_skip_last_n(2)
///         .build())
///     .build();
/// ```
pub struct NackGeneratorBuilder {
    /// Size of the receive log (must be power of 2: 64, 128, ..., 32768).
    size: u16,
    /// Interval between NACK generation cycles.
    interval: Duration,
    /// Number of most recent packets to skip when generating NACKs.
    skip_last_n: u16,
    /// Maximum number of NACKs to send per missing packet (0 = unlimited).
    max_nacks_per_packet: u16,
    /// How long a packet is asked for, counted from when it was found missing.
    max_packet_age: Option<Duration>,
    /// How long a packet has to be missing before it is first asked for.
    reorder_delay: Duration,
    /// The round-trip time assumed until one is measured.
    round_trip_time: Option<Duration>,
}

/// How often the generator looks for packets to ask for again, by default: 20 ms, libwebrtc's
/// `NackPeriodicProcessor::kUpdateInterval` (`modules/video_coding/nack_requester.h` at
/// a222406d, lines 44-45). RFC 4585 and RFC 4588 set no interval: a first request leaves when
/// its gap is found (RFC 4585 3.5.2, early feedback), and a request is repeated once a round
/// trip has passed (RFC 4588 6.3), which the look finds within this interval.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(20);
/// The round-trip time assumed until the RTCP session measures one, by default: 100 ms,
/// libwebrtc's `kDefaultRtt` (`modules/video_coding/nack_requester.cc` at a222406d, line 36).
/// RFC 4588 6.3 bases the time between two requests for one packet on the observed round trip
/// and gives no value before one is observed.
pub const DEFAULT_ROUND_TRIP_TIME: Duration = Duration::from_millis(100);

/// A limit for [`NackGeneratorBuilder::with_max_nacks_per_packet`]: ten requests, the
/// generator's default from v0.22.0+brainwires.6 until requests became unlimited. Not
/// libwebrtc's: its `kMaxNackRetries` is 100 (`modules/video_coding/nack_requester.cc` at
/// a222406d, line 39), the limit of the `Chrome` behaviour profile. Not the default (see the
/// method).
pub const SUGGESTED_MAX_NACKS_PER_PACKET: u16 = 10;
/// A limit for [`NackGeneratorBuilder::with_max_packet_age`], for a receiver that plays a
/// packet out within two seconds of its loss. Not the default (see the method).
pub const SUGGESTED_MAX_PACKET_AGE: Duration = Duration::from_secs(2);

/// How far back the reordering a stream showed is remembered for its allowance.
const REORDERING_WINDOW: Duration = Duration::from_secs(10);
/// The most the learned reordering allowance holds a first request back.
const MAX_REORDERING_ALLOWANCE: Duration = Duration::from_millis(500);
/// How many of a stream's newest advances of the highest sequence number are kept, to tell
/// when the gap a late packet fills was opened.
const ADVANCES_KEPT: usize = 512;

/// How far back the least transit time of a stream's packets is looked for, as the delay of
/// its path without a queue.
const TRANSIT_WINDOW: Duration = Duration::from_secs(10);
/// How long a measured repair round trip (request to retransmission, Karn's rule) is kept.
const REPAIR_SAMPLE_WINDOW: Duration = Duration::from_secs(2);

/// What a stream shows of the round trip a repair takes now (RFC 4588 6.3: the time before a
/// packet is asked for again "shall be based on the observed round-trip time"): how much
/// longer than its least its packets take to arrive (RFC 3550 A.8's relative transit time, a
/// queue the RTCP session's round trip may predate), and how long the repairs of packets asked
/// for once took to come (Karn's rule, RFC 6298 3: a packet asked for twice gives no sample).
struct RepairTiming {
    clock_rate: u32,
    /// The arrival and RTP timestamp transit times are measured from.
    anchor: Option<(Instant, u32)>,
    /// The least transit times of the window, in arrival order, increasing (seconds).
    least: VecDeque<(Instant, f64)>,
    /// The transit time of the newest original packet (seconds).
    latest: Option<f64>,
    /// When each repair came and how long after its request.
    repairs: VecDeque<(Instant, Duration)>,
}

impl RepairTiming {
    fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate,
            anchor: None,
            least: VecDeque::new(),
            latest: None,
            repairs: VecDeque::new(),
        }
    }

    /// An original packet with RTP timestamp `timestamp` arrived at `now`.
    fn on_original(&mut self, now: Instant, timestamp: u32) {
        if self.clock_rate == 0 {
            return;
        }
        let (at, base) = *self.anchor.get_or_insert((now, timestamp));
        let elapsed = timestamp.wrapping_sub(base) as i32;
        if elapsed.unsigned_abs() > 1 << 30 {
            // Far from the anchor (a jump, or hours of media): measured afresh.
            *self = Self::new(self.clock_rate);
            self.anchor = Some((now, timestamp));
            return self.on_original(now, timestamp);
        }
        let transit = now.saturating_duration_since(at).as_secs_f64()
            - f64::from(elapsed) / f64::from(self.clock_rate);
        while self
            .least
            .back()
            .is_some_and(|(_, least)| *least >= transit)
        {
            self.least.pop_back();
        }
        self.least.push_back((now, transit));
        while self
            .least
            .front()
            .is_some_and(|(seen, _)| now.saturating_duration_since(*seen) > TRANSIT_WINDOW)
        {
            self.least.pop_front();
        }
        self.latest = Some(transit);
    }

    /// The repair of a packet asked for once came at `now`, `took` after the request.
    fn on_repair(&mut self, now: Instant, took: Duration) {
        self.repairs.push_back((now, took));
        while self
            .repairs
            .front()
            .is_some_and(|(came, _)| now.saturating_duration_since(*came) > REPAIR_SAMPLE_WINDOW)
        {
            self.repairs.pop_front();
        }
    }

    /// How much longer the newest packet took than the least of the window.
    fn queue(&self) -> Duration {
        match (self.latest, self.least.front()) {
            (Some(latest), Some((_, least))) if latest > *least => {
                Duration::from_secs_f64(latest - least)
            }
            _ => Duration::ZERO,
        }
    }

    /// The longest a repair took within the sample window.
    fn repair_round_trip(&self, now: Instant) -> Option<Duration> {
        self.repairs
            .iter()
            .filter(|(came, _)| now.saturating_duration_since(*came) <= REPAIR_SAMPLE_WINDOW)
            .map(|(_, took)| *took)
            .max()
    }
}

/// The reordering a stream has shown: how late its out-of-order packets came, against when
/// the first packet that overtook each arrived (RFC 4588 6.3: the first request waits for
/// reordering to be ruled out).
#[derive(Default)]
struct Reordering {
    /// The highest sequence number received, and when each newer one first arrived.
    highest: Option<u16>,
    advances: VecDeque<(u16, Instant)>,
    /// When each late packet arrived and how long after its gap opened.
    late: VecDeque<(Instant, Duration)>,
}

impl Reordering {
    /// Takes the arrival of `seq` at `now`. `repair` is a packet that says nothing about the
    /// path's reordering: a retransmission, a packet rebuilt from FEC, or one that was asked
    /// for (it may be the retransmission). Returns, when `seq` is the newest packet yet,
    /// whether it left a gap behind it (packets between the previous newest and it missing).
    fn on_packet(&mut self, now: Instant, seq: u16, repair: bool) -> Option<bool> {
        let newer = |a: u16, b: u16| (1..0x8000).contains(&a.wrapping_sub(b));
        let advanced = match self.highest {
            Some(highest) if !newer(seq, highest) => {
                // Out of order: late by how long ago the first packet after it arrived.
                if seq != highest
                    && !repair
                    && let Some((_, opened)) = self
                        .advances
                        .iter()
                        .find(|(advanced, _)| newer(*advanced, seq))
                {
                    self.late
                        .push_back((now, now.saturating_duration_since(*opened)));
                }
                None
            }
            previous => {
                self.highest = Some(seq);
                self.advances.push_back((seq, now));
                while self.advances.len() > ADVANCES_KEPT {
                    self.advances.pop_front();
                }
                Some(previous.is_some_and(|highest| seq != highest.wrapping_add(1)))
            }
        };
        while let Some((at, _)) = self.late.front() {
            if now.saturating_duration_since(*at) <= REORDERING_WINDOW {
                break;
            }
            self.late.pop_front();
        }
        advanced
    }

    /// How long a missing packet of this stream may still be on its way: the latest a
    /// reordered packet came in the last ten seconds, with a quarter on top, at most
    /// [`MAX_REORDERING_ALLOWANCE`].
    fn allowance(&self, now: Instant) -> Duration {
        self.late
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= REORDERING_WINDOW)
            .map(|(_, late)| *late)
            .max()
            .map_or(Duration::ZERO, |late| {
                late.mul_f64(1.25).min(MAX_REORDERING_ALLOWANCE)
            })
    }
}

impl Default for NackGeneratorBuilder {
    fn default() -> Self {
        Self {
            size: 512,
            interval: DEFAULT_INTERVAL,
            skip_last_n: 0,
            max_nacks_per_packet: 0,
            max_packet_age: None,
            reorder_delay: Duration::ZERO,
            round_trip_time: Some(DEFAULT_ROUND_TRIP_TIME),
        }
    }
}

impl NackGeneratorBuilder {
    /// Create a new builder with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the size of the receive log.
    ///
    /// Size must be a power of 2 between 64 and 32768 (inclusive).
    pub fn with_size(mut self, size: u16) -> Self {
        self.size = size;
        self
    }

    /// Set the interval between NACK generation cycles: how often the generator looks for
    /// packets to ask for again (a round trip after the last request, RFC 4588 6.3).
    ///
    /// A gap is asked for when it is found, on the packet that reveals it (RFC 4585 3.5.2:
    /// feedback for an event is sent early; libwebrtc's `NackRequester::OnReceivedPacket`), or
    /// the moment the stream's reordering allowance has passed when it has one; the cycles only
    /// repeat requests. Default: [`DEFAULT_INTERVAL`], 20 ms, libwebrtc's (neither RFC sets one).
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Set the number of most recent packets to skip when generating NACKs.
    ///
    /// This helps avoid generating NACKs for packets that are simply delayed
    /// and haven't arrived yet.
    pub fn with_skip_last_n(mut self, skip_last_n: u16) -> Self {
        self.skip_last_n = skip_last_n;
        self
    }

    /// Set the maximum number of NACKs to send per missing packet (RFC 4588 Appendix A: a
    /// receiver limits how often it asks again).
    ///
    /// Default: 0, unlimited: a missing packet is asked for again a round trip after each
    /// request (RFC 4588 6.3) for as long as it is missing and the receive log holds it. RFC
    /// 4588 gives no number ("the absolute minimum should be one", Appendix A). A limit makes a
    /// packet that the limit's requests did not bring lost for good, and a receiver that holds
    /// later frames back for it (a sample builder, a jitter buffer) freezes until it gives the
    /// packet up as well: in `tests/capacity_cap_video_rtc2rtc.rs`, with retransmissions not held
    /// to the target, ten requests (and no age limit) left the picture frozen for 4.8 to 5.4 s on
    /// every seed, against 1.0 to 1.6 s without a limit. [`SUGGESTED_MAX_NACKS_PER_PACKET`] is
    /// those ten; libwebrtc gives a packet up after 100 requests (`kMaxNackRetries`,
    /// `modules/video_coding/nack_requester.cc` at a222406d, line 39), a request at most every
    /// round trip, and counts its other limits in packets: a packet more than 10,000 sequence
    /// numbers behind the newest is not asked for (`kMaxPacketAge`), and a NACK list that would
    /// pass 1000 entries is cleared and a key frame requested instead (`kMaxNackPackets`).
    pub fn with_max_nacks_per_packet(mut self, max: u16) -> Self {
        self.max_nacks_per_packet = max;
        self
    }

    /// Set how long a missing packet is asked for (RFC 4588 6.3: a retransmission is only
    /// requested while it can still be of use). Give the sender's `rtx-time` (RFC 4588 8.1)
    /// when it signals one: past it the sender no longer has the packet.
    ///
    /// Default: `None`, unlimited, unless the sender signals `rtx-time`. How long a packet stays
    /// useful is the receiving application's playout (RFC 4588 6.3), which this interceptor
    /// does not know: a fixed two seconds left a call frozen for 5.9 to 6.8 s after a capacity
    /// drop in `tests/capacity_cap_video_rtc2rtc.rs`, packets whose requests stopped at two
    /// seconds staying lost while the receiver still waited for them. An application that plays
    /// out within a known time gives that time here ([`SUGGESTED_MAX_PACKET_AGE`] is two
    /// seconds).
    pub fn with_max_packet_age(mut self, max_packet_age: Option<Duration>) -> Self {
        self.max_packet_age = max_packet_age;
        self
    }

    /// Set how long a packet has to be missing before the first NACK for it (RFC 4588 6.3:
    /// the request is delayed to allow for reordering). Default: zero.
    ///
    /// On top of it the generator learns each stream's reordering: a first request also
    /// waits for as long as the stream's out-of-order packets arrived late in the last ten
    /// seconds (a quarter more, at most 500 ms), so a path that reorders does not have every
    /// overtaken packet asked for and retransmitted. Only the path's reordering counts (RFC
    /// 4588 6.3 delays the request "to allow for reordering"): a retransmission (on the RTX
    /// payload type, or rewritten from RTX, [`Attribute::Retransmitted`]), a packet rebuilt
    /// from FEC, and a packet that was asked for (even one the generator has since stopped
    /// asking for, while the receive log still covers it) are never counted as late.
    pub fn with_reorder_delay(mut self, reorder_delay: Duration) -> Self {
        self.reorder_delay = reorder_delay;
        self
    }

    /// Set the round-trip time assumed until the RTCP session measures one
    /// ([`RtcpSessionEvent::RoundTripTime`](crate::RtcpSessionEvent::RoundTripTime)). A
    /// packet is not asked for again before a round trip has passed since the last request
    /// (RFC 4588 6.3: "the timer value shall be based on the observed round-trip time"): the
    /// retransmission could not have arrived sooner. Default: [`DEFAULT_ROUND_TRIP_TIME`],
    /// 100 ms, libwebrtc's.
    pub fn with_round_trip_time(mut self, round_trip_time: Duration) -> Self {
        self.round_trip_time = Some(round_trip_time);
        self
    }

    /// Build the interceptor.
    pub fn build(self) -> NackGeneratorInterceptor {
        let mut interceptor = NackGeneratorInterceptor::new(
            self.size,
            self.interval,
            self.skip_last_n,
            self.max_nacks_per_packet,
        );
        interceptor.max_packet_age = self.max_packet_age;
        interceptor.reorder_delay = self.reorder_delay;
        interceptor.round_trip_time = self.round_trip_time;
        interceptor
    }
}

/// Interceptor that generates NACK requests for missing RTP packets.
///
/// This interceptor monitors incoming RTP packets on remote streams,
/// tracks which sequence numbers have been received, and periodically
/// generates RTCP TransportLayerNack packets for missing sequences.
pub struct NackGeneratorInterceptor {
    /// Configuration
    size: u16,
    interval: Duration,
    skip_last_n: u16,
    max_nacks_per_packet: u16,

    /// Next timeout for NACK generation
    next_timeout: Option<Instant>,

    /// Sender SSRC for NACK packets
    sender_ssrc: u32,

    /// Receive logs per remote stream SSRC
    receive_logs: BTreeMap<u32, ReceiveLog>,

    max_packet_age: Option<Duration>,
    /// The retransmission payload type of each bound stream that has one, by SSRC.
    rtx_payload_types: BTreeMap<u32, u8>,
    /// The `rtx-time` the remote endpoint announced, by retransmission payload type
    /// ([`NackControl::RemoteRtxTime`](super::NackControl::RemoteRtxTime)).
    remote_rtx_times: BTreeMap<u8, Duration>,
    reorder_delay: Duration,
    /// The round-trip time to the senders, measured by the RTCP session when there is one.
    round_trip_time: Option<Duration>,
    /// The oldest sequence number the application can still use, per SSRC
    /// ([`NackControl::Horizon`](super::NackControl::Horizon)).
    horizons: BTreeMap<u32, u16>,

    /// What has been asked for, per SSRC and missing sequence number.
    requests: BTreeMap<u32, BTreeMap<u16, Request>>,
    /// Every missing sequence number asked for at least once, per SSRC, until it arrives or
    /// the receive log no longer covers it: also those whose requests ended (the horizon
    /// passed them, the limits gave them up), so that their retransmission, arriving late, is
    /// not taken for the path's reordering.
    asked_for: BTreeMap<u32, BTreeSet<u16>>,
    /// When the earliest first request held back by a reordering allowance falls due.
    first_due: Option<Instant>,
    /// The reordering each stream showed.
    reordering: BTreeMap<u32, Reordering>,
    /// What each stream shows of the round trip a repair takes now.
    timing: BTreeMap<u32, RepairTiming>,

    /// Queue for outgoing NACK packets
    write_queue: VecDeque<TaggedPacket>,
    /// Inbound packets ready for the next interceptor.
    read_queue: VecDeque<TaggedPacket>,
}

impl NackGeneratorInterceptor {
    fn new(size: u16, interval: Duration, skip_last_n: u16, max_nacks_per_packet: u16) -> Self {
        Self {
            read_queue: VecDeque::new(),
            size,
            interval,
            skip_last_n,
            max_nacks_per_packet,
            next_timeout: None,
            sender_ssrc: shared::random::random(),
            receive_logs: BTreeMap::new(),
            max_packet_age: None,
            rtx_payload_types: BTreeMap::new(),
            remote_rtx_times: BTreeMap::new(),
            reorder_delay: Duration::ZERO,
            round_trip_time: None,
            horizons: BTreeMap::new(),
            requests: BTreeMap::new(),
            asked_for: BTreeMap::new(),
            first_due: None,
            reordering: BTreeMap::new(),
            timing: BTreeMap::new(),
            write_queue: VecDeque::new(),
        }
    }

    /// Generate NACKs for the streams with missing packets: every stream, or `only` that one.
    /// [`Pass::FirstRequests`] asks only for packets not asked for yet.
    fn generate_nacks(&mut self, now: Instant, pass: Pass, only: Option<u32>) {
        // A pass over every stream finds every pending first request; one over a single
        // stream adds that stream's to what is pending.
        let mut first_due = only.and(self.first_due);
        for (&ssrc, receive_log) in &self.receive_logs {
            if only.is_some_and(|only| only != ssrc) {
                continue;
            }
            let asked_for = self.asked_for.entry(ssrc).or_default();
            asked_for.retain(|&sequence_number| receive_log.covers(sequence_number));

            let mut missing = receive_log.missing_seq_numbers(self.skip_last_n);
            // RFC 4588 6.3: a packet older than what the application can still use is not
            // asked for (and its request is forgotten below).
            if let Some(&horizon) = self.horizons.get(&ssrc) {
                missing.retain(|&sequence_number| !older_than(sequence_number, horizon));
            }
            if missing.is_empty() {
                self.requests.remove(&ssrc);
                continue;
            }

            // RFC 4588 8.1: past the sender's `rtx-time` it no longer has the packet. The
            // shorter of that and the configured age is how long a packet is asked for.
            let rtx_time = self
                .rtx_payload_types
                .get(&ssrc)
                .and_then(|payload_type_rtx| self.remote_rtx_times.get(payload_type_rtx))
                .copied();
            let max_packet_age = match (self.max_packet_age, rtx_time) {
                (Some(age), Some(rtx_time)) => Some(age.min(rtx_time)),
                (age, rtx_time) => age.or(rtx_time),
            };

            let reorder_delay = self.reorder_delay.max(
                self.reordering
                    .get(&ssrc)
                    .map_or(Duration::ZERO, |reordering| reordering.allowance(now)),
            );
            // RFC 4588 6.3: a packet is asked for again once a repair could have come: the RTCP
            // session's round trip with the queue the stream's packets show on top (a queue
            // that built up since the round trip was measured delays the repair as well), or
            // the longest a repair of this stream took lately, whichever is longer.
            let timing = self.timing.get(&ssrc);
            let repaired_in = timing.and_then(|timing| timing.repair_round_trip(now));
            let repeat_after = match (self.round_trip_time, repaired_in) {
                (None, None) => None,
                (rtt, repaired_in) => Some(
                    rtt.map_or(Duration::ZERO, |rtt| {
                        rtt + timing.map_or(Duration::ZERO, |_| Duration::ZERO) // MUTANT
                    })
                    .max(repaired_in.unwrap_or_default()),
                ),
            };
            let requests = self.requests.entry(ssrc).or_default();
            // A packet that arrived, or that the log no longer covers, is forgotten.
            requests.retain(|sequence_number, _| missing.contains(sequence_number));

            let due: Vec<u16> = missing
                .iter()
                .copied()
                .filter(|sequence_number| {
                    let request = requests.entry(*sequence_number).or_insert(Request {
                        missing_since: now,
                        last_asked: None,
                        asked: 0,
                    });
                    // Give up: asked often enough, or too old to be of use.
                    if self.max_nacks_per_packet > 0 && request.asked >= self.max_nacks_per_packet {
                        return false;
                    }
                    let missing_for = now.saturating_duration_since(request.missing_since);
                    if max_packet_age.is_some_and(|max| missing_for > max) {
                        return false;
                    }
                    let due = match request.last_asked {
                        // The first request waits out the reordering allowance.
                        None => missing_for >= reorder_delay,
                        // The next waits for the retransmission to have had a round trip.
                        Some(last_asked) => {
                            pass == Pass::Every
                                && repeat_after.is_none_or(|after| {
                                    now.saturating_duration_since(last_asked) >= after
                                })
                        }
                    };
                    if due {
                        request.last_asked = Some(now);
                        request.asked = request.asked.saturating_add(1);
                        asked_for.insert(*sequence_number);
                    } else if request.last_asked.is_none() {
                        // Asked for the moment the allowance has passed, not at the next cycle.
                        let at = request.missing_since + reorder_delay;
                        first_due = Some(first_due.map_or(at, |due: Instant| due.min(at)));
                    }
                    due
                })
                .collect();

            if due.is_empty() {
                continue;
            }

            // Create NACK packet
            let nack = rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack {
                sender_ssrc: self.sender_ssrc,
                media_ssrc: ssrc,
                nacks: rtcp::transport_feedbacks::transport_layer_nack::nack_pairs_from_sequence_numbers(
                    &due,
                ),
            };

            self.write_queue.push_back(TaggedPacket {
                now,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(nack)])),
            });
        }
        self.first_due = first_due;
    }
}

/// What a NACK generation pass asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Every packet due: first requests and repeated ones (the periodic look).
    Every,
    /// Only packets not asked for yet whose reordering allowance has passed (a gap just found,
    /// an allowance just over).
    FirstRequests,
}

/// A missing packet and what has been done about it.
struct Request {
    /// When the generator first found it missing.
    missing_since: Instant,
    /// When it was last asked for.
    last_asked: Option<Instant>,
    /// How often it has been asked for.
    asked: u16,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for NackGeneratorInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        // RFC 4588 5.3: "a receiver MUST stop requesting retransmissions for an SSRC on
        // receiving its BYE" (RFC 3550 6.6: the source has left). Its receive log goes, and
        // with it every gap still open; packets arriving later under that SSRC are not tracked.
        if let Packet::Rtcp(ref rtcp_packets) = msg.message.packet {
            for rtcp_packet in rtcp_packets {
                if let Some(goodbye) = rtcp_packet
                    .as_any()
                    .downcast_ref::<rtcp::goodbye::Goodbye>()
                {
                    for source in &goodbye.sources {
                        self.receive_logs.remove(source);
                        self.horizons.remove(source);
                        self.requests.remove(source);
                        self.asked_for.remove(source);
                        self.reordering.remove(source);
                        self.timing.remove(source);
                    }
                }
            }
        }

        // The round-trip time the RTCP session measured, for the pace of repeated requests.
        if let Some(crate::RtcpSessionEvent::RoundTripTime { rtt, .. }) =
            msg.message.custom::<crate::RtcpSessionEvent>()
        {
            self.round_trip_time = Some(*rtt);
        }

        // Track incoming RTP packets
        let mut gap_found = None;
        if let Packet::Rtp(ref rtp_packet) = msg.message.packet
            && let Some(receive_log) = self.receive_logs.get_mut(&rtp_packet.header.ssrc)
        {
            receive_log.add(rtp_packet.header.sequence_number);
            let ssrc = rtp_packet.header.ssrc;
            let seq = rtp_packet.header.sequence_number;
            // RFC 4588 6.3: the first request waits "to allow for reordering", the path's.
            // A repair is no evidence of it: a retransmission (rewritten from RTX before the
            // chain, `Attribute::Retransmitted`, or still on the RTX payload type), a packet
            // rebuilt from FEC, and, on a stream without RTX, where a retransmission is the
            // original packet again, a packet that was asked for, even one whose requests have
            // ended since. Arriving after its gap was given up, a retransmission otherwise
            // reads as reordering of the whole wait, and the allowance it earns (up to
            // 500 ms) holds every first request back for ten seconds. On a stream with RTX an
            // original that was asked for is still the path's: it came late, unrepaired.
            let was_asked_for = self
                .asked_for
                .get_mut(&ssrc)
                .is_some_and(|asked_for| asked_for.remove(&seq));
            let rtx_payload_type = self.rtx_payload_types.get(&ssrc).copied();
            let repair = (was_asked_for && rtx_payload_type.is_none())
                || rtx_payload_type == Some(rtp_packet.header.payload_type)
                || msg.message.attributes.iter().any(|attribute| {
                    matches!(
                        attribute,
                        Attribute::Retransmitted { .. } | Attribute::RecoveredByFec
                    )
                });
            if let Some(timing) = self.timing.get_mut(&ssrc) {
                let retransmission = (was_asked_for && rtx_payload_type.is_none())
                    || rtx_payload_type == Some(rtp_packet.header.payload_type)
                    || msg
                        .message
                        .attributes
                        .iter()
                        .any(|attribute| matches!(attribute, Attribute::Retransmitted { .. }));
                if !repair {
                    timing.on_original(msg.now, rtp_packet.header.timestamp);
                } else if retransmission
                    && let Some(Request {
                        last_asked: Some(asked),
                        asked: 1,
                        ..
                    }) = self
                        .requests
                        .get(&ssrc)
                        .and_then(|requests| requests.get(&seq))
                {
                    timing.on_repair(msg.now, msg.now.saturating_duration_since(*asked));
                }
            }
            let advanced = self
                .reordering
                .entry(ssrc)
                .or_default()
                .on_packet(msg.now, seq, repair);
            // A packet that left packets missing behind it (or, skipping the newest, may have
            // brought older ones into reach): asked for at once.
            if advanced.is_some_and(|gap| gap || self.skip_last_n > 0) {
                gap_found = Some(ssrc);
            }

            // Arm the NACK timer from the first tracked packet's instant. `None` means nothing is
            // scheduled, so the interceptor asks for no wake-up until a stream is actually flowing.
            if self.next_timeout.is_none() {
                self.next_timeout = Some(msg.now + self.interval);
            }
        }

        // RFC 4585 3.5.2: feedback for an event (here a loss) is sent early, not at the next
        // look; the RTCP session decides when it may leave (an Early packet, or the next
        // Regular one). As libwebrtc's `NackRequester::OnReceivedPacket`.
        if let Some(ssrc) = gap_found {
            self.generate_nacks(msg.now, Pass::FirstRequests, Some(ssrc));
        }

        self.read_queue.push_back(msg);

        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Some(super::NackControl::RemoteRtxTime {
            payload_type_rtx,
            rtx_time,
        }) = msg.message.custom::<super::NackControl>()
        {
            match rtx_time {
                Some(rtx_time) => self.remote_rtx_times.insert(*payload_type_rtx, *rtx_time),
                None => self.remote_rtx_times.remove(payload_type_rtx),
            };
        }
        if let Some(super::NackControl::Horizon {
            media_ssrc,
            oldest_useful,
        }) = msg.message.custom::<super::NackControl>()
        {
            match oldest_useful {
                Some(oldest_useful) => self.horizons.insert(*media_ssrc, *oldest_useful),
                None => self.horizons.remove(media_ssrc),
            };
        }
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        // First drain generated NACK packets
        if let Some(pkt) = self.write_queue.pop_front() {
            return Some(pkt);
        }
        None
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        if let Some(next_timeout) = self.next_timeout
            && now >= next_timeout
        {
            self.next_timeout = Some(now + self.interval);
            self.generate_nacks(now, Pass::Every, None);
        } else if self.first_due.is_some_and(|due| now >= due) {
            self.generate_nacks(now, Pass::FirstRequests, None);
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        // A NACK written on the read leg is due at once (a driver reads, then sleeps until
        // this).
        let queued = self.write_queue.front().map(|packet| packet.now);
        [self.next_timeout, self.first_due, queued]
            .into_iter()
            .flatten()
            .min()
    }
}

impl Interceptor for NackGeneratorInterceptor {
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        if stream_supports_nack(info)
            && let Some(receive_log) = ReceiveLog::new(self.size)
        {
            self.receive_logs.insert(info.ssrc, receive_log);
            self.timing
                .insert(info.ssrc, RepairTiming::new(info.clock_rate));
            match info.payload_type_rtx {
                Some(payload_type_rtx) => {
                    self.rtx_payload_types.insert(info.ssrc, payload_type_rtx)
                }
                None => self.rtx_payload_types.remove(&info.ssrc),
            };
        }
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.receive_logs.remove(&info.ssrc);
        self.requests.remove(&info.ssrc);
        self.asked_for.remove(&info.ssrc);
        self.reordering.remove(&info.ssrc);
        self.timing.remove(&info.ssrc);
        self.rtx_payload_types.remove(&info.ssrc);
        self.horizons.remove(&info.ssrc);
    }

    fn bind_local_stream(&mut self, _info: &StreamInfo) {}

    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
}
