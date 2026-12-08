//! Long-run soak: round trip times across the wrap of the middle 32 bits of the NTP timestamp
//! (RFC 3550 sections 4 and 6.4.1). LSR is those 32 bits of the last sender report's NTP
//! timestamp, which wrap every 65536 s (18.2 hours); DLSR is the delay since it in 1/65536 s.
//! A sender whose wall clock passes the wrap mid-call keeps measuring the round trip from the
//! receiver's reports on both sides of it. Deterministic, virtual time, no sleeping.

mod rtcp_session_common;

use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{RtcpBandwidth, RtcpSessionControl, RtcpSessionEvent};
use rtcp::receiver_report::ReceiverReport;
use rtcp::sender_report::SenderReport;
use rtcp_session_common::*;
use sansio::Protocol;
use shared::time::SystemInstant;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 2026-03-02 12:24:32 UTC: NTP second 0xED50_0000, a multiple of 65536, where the middle
/// 32 bits of the NTP timestamp wrap to 0. Not at the end of a month, so no leap second is
/// assumed near it (RFC 7164 section 5).
const WRAP_UNIX_SECONDS: u64 = 1_772_454_272;

const ONE_WAY: Duration = Duration::from_millis(25);

fn busy_session() -> RtcpBandwidth {
    RtcpBandwidth {
        session: Some(2_000_000),
        ..Default::default()
    }
}

/// RTCP datagrams on their way, with the instant each arrives.
type Wire = VecDeque<(Instant, Vec<Box<dyn rtcp::Packet>>)>;

/// The sender's clock starts 29.863 s before the wrap (the odd milliseconds keep its reports
/// off the instant whose middle 32 bits are 0, which RFC 3550 6.4.1 reserves for "no SR"), and
/// the call runs a minute over a path of 25 ms each way. Its reports straddle the wrap, the
/// receiver echoes LSRs from both sides of it (some within four seconds after it), and every
/// report block that names one of the sender's reports gives a round trip of 50 ms.
#[test]
fn round_trips_are_measured_on_both_sides_of_the_ntp_middle_32_wrap() {
    let base = Instant::now();
    let anchor = SystemInstant::at(
        base,
        Duration::from_secs(WRAP_UNIX_SECONDS) - Duration::from_millis(29_863),
    );
    let mut sender = chain(
        builder()
            .with_wall_clock(anchor)
            .with_bandwidth(busy_session()),
    );
    sender.bind_local_stream(&video(100));
    control(&mut sender, base, RtcpSessionControl::Start);
    let mut receiver = chain(builder().with_bandwidth(busy_session()));
    receiver.bind_remote_stream(&video(100));
    control(&mut receiver, base, RtcpSessionControl::Start);

    let mut to_receiver: Wire = VecDeque::new();
    let mut to_sender: Wire = VecDeque::new();
    let mut media: VecDeque<(Instant, u16, u32)> = VecDeque::new();
    let mut sent_lsrs: VecDeque<u32> = VecDeque::new();
    let mut all_sent_lsrs = vec![];
    let mut echoed = vec![];
    let mut expected_samples = 0usize;
    let mut round_trips = vec![];

    for ms in 0..60_000u32 {
        let now = base + Duration::from_millis(u64::from(ms));
        if ms % 20 == 0 {
            let (sequence_number, timestamp) = ((ms / 20) as u16, ms * 90);
            sender
                .handle_write(rtp(now, 100, sequence_number, timestamp))
                .unwrap();
            media.push_back((now + ONE_WAY, sequence_number, timestamp));
        }

        // What reaches the receiver by now, each at its own instant.
        loop {
            let media_at = media.front().map(|(at, ..)| *at);
            let rtcp_at = to_receiver.front().map(|(at, _)| *at);
            let next = match (media_at, rtcp_at) {
                (Some(m), Some(r)) => m.min(r),
                (Some(m), None) => m,
                (None, Some(r)) => r,
                (None, None) => break,
            };
            if next > now {
                break;
            }
            for sent in run(&mut receiver, next) {
                to_sender.push_back((sent.at + ONE_WAY, sent.packets));
            }
            if media_at == Some(next) {
                let (at, sequence_number, timestamp) = media.pop_front().unwrap();
                receiver
                    .handle_read(rtp(at, 100, sequence_number, timestamp))
                    .unwrap();
            } else {
                let (at, packets) = to_receiver.pop_front().unwrap();
                receiver.handle_read(rtcp(at, packets)).unwrap();
            }
            read(&mut receiver);
        }
        for sent in run(&mut receiver, now) {
            to_sender.push_back((sent.at + ONE_WAY, sent.packets));
        }

        // What reaches the sender by now.
        while to_sender.front().is_some_and(|(at, _)| *at <= now) {
            let (at, packets) = to_sender.pop_front().unwrap();
            for sent in run(&mut sender, at) {
                for sr in sent.get::<SenderReport>() {
                    sent_lsrs.push_back((sr.ntp_time >> 16) as u32);
                    all_sent_lsrs.push((sr.ntp_time >> 16) as u32);
                }
                to_receiver.push_back((sent.at + ONE_WAY, sent.packets));
            }
            for packet in &packets {
                if let Some(rr) = packet.as_any().downcast_ref::<ReceiverReport>() {
                    for block in rr.reports.iter().filter(|block| block.ssrc == 100) {
                        echoed.push(block.last_sender_report);
                        // The session keeps its last eight reports to match an LSR with.
                        if block.last_sender_report != 0
                            && sent_lsrs
                                .iter()
                                .rev()
                                .take(8)
                                .any(|&lsr| lsr == block.last_sender_report)
                        {
                            expected_samples += 1;
                        }
                    }
                }
            }
            sender.handle_read(rtcp(at, packets)).unwrap();
            let (_, events) = read(&mut sender);
            round_trips.extend(events.into_iter().filter_map(|event| match event {
                RtcpSessionEvent::RoundTripTime { ssrc: 100, rtt, .. } => Some(rtt),
                _ => None,
            }));
        }
        for sent in run(&mut sender, now) {
            for sr in sent.get::<SenderReport>() {
                sent_lsrs.push_back((sr.ntp_time >> 16) as u32);
                all_sent_lsrs.push((sr.ntp_time >> 16) as u32);
            }
            to_receiver.push_back((sent.at + ONE_WAY, sent.packets));
        }
        while sent_lsrs.len() > 64 {
            sent_lsrs.pop_front();
        }
        read(&mut sender);
    }

    assert!(
        all_sent_lsrs.iter().any(|&lsr| lsr >= 0xFFF0_0000)
            && all_sent_lsrs.iter().any(|&lsr| lsr < 0x0010_0000),
        "sender reports on both sides of the wrap: {all_sent_lsrs:x?}"
    );
    assert!(
        echoed.iter().any(|&lsr| lsr >= 0xFFF0_0000)
            && echoed.iter().any(|&lsr| lsr != 0 && lsr < 0x0004_0000),
        "LSRs echoed from both sides, some within 4 s after it: {echoed:x?}"
    );
    assert!(expected_samples >= 20, "{expected_samples} report blocks");
    assert_eq!(
        expected_samples,
        round_trips.len(),
        "one round trip per report block naming a recent sender report"
    );
    for rtt in &round_trips {
        assert!(
            rtt.abs_diff(2 * ONE_WAY) < Duration::from_micros(100),
            "{rtt:?}"
        );
    }
}
