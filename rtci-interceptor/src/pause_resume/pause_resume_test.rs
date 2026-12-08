//! RFC 7728: the sender's state machine (section 6), the messages of section 8, the
//! receiver's PauseID tracking and retransmissions, and the `ccm pause` parameter of section 9.
//! Two interceptors, one sending media and one receiving it, pass their RTCP to each other in
//! virtual time.

use super::*;
use crate::stream_info::RTCPFeedback;
use rtp::header::Header;

const MEDIA: u32 = 0x0100;
const RECEIVER: u32 = 0x0B0B;

fn info(ssrc: u32, parameter: &str) -> StreamInfo {
    StreamInfo {
        ssrc,
        rtcp_feedback: vec![RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: parameter.to_owned(),
        }],
        ..Default::default()
    }
}

/// The two ends of one stream, in virtual time.
struct Pair {
    sender: PauseResumeInterceptor,
    sender_handle: PauseResumeHandle,
    receiver: PauseResumeInterceptor,
    receiver_handle: PauseResumeHandle,
    now: Instant,
    next_sequence_number: u16,
    /// The sequence numbers of the RTP the sender let through.
    sent: Vec<u16>,
    /// The PAUSE-RESUME entries each side wrote: (from the sender?, entry).
    messages: Vec<(bool, PauseResumeEntry)>,
    /// The repetitions the sender asked the RTCP session for.
    repeats: Vec<RepeatInRegularReports>,
    /// The repetitions the sender asked the RTCP session to stop, by key.
    stops: Vec<u32>,
}

impl Pair {
    fn new(sender_parameter: &str, receiver_parameter: &str) -> Self {
        Self::with_sender(
            PauseResumeBuilder::new(),
            sender_parameter,
            receiver_parameter,
        )
    }

    fn with_sender(
        sender: PauseResumeBuilder,
        sender_parameter: &str,
        receiver_parameter: &str,
    ) -> Self {
        let (mut sender, sender_handle) = sender.build();
        let (mut receiver, receiver_handle) = PauseResumeBuilder::new()
            .with_report_interval(Duration::from_secs(5))
            .build();
        sender.bind_local_stream(&info(MEDIA, sender_parameter));
        receiver.bind_remote_stream(&info(MEDIA, receiver_parameter));
        receiver.bind_local_stream(&StreamInfo {
            ssrc: RECEIVER,
            ..Default::default()
        });
        Self {
            sender,
            sender_handle,
            receiver,
            receiver_handle,
            now: Instant::now(),
            next_sequence_number: 1000,
            sent: vec![],
            messages: vec![],
            repeats: vec![],
            stops: vec![],
        }
    }

    /// The sender reads what the RTCP session tells the chain.
    fn session_event(&mut self, event: RtcpSessionEvent) {
        self.sender
            .handle_control(crate::Leg::Read, crate::ControlMsg::new(self.now, event));
        while self.sender.poll_read().is_some() {}
    }

    fn rtcp(&self, sender_ssrc: u32, entries: Vec<PauseResumeEntry>) -> TaggedPacket {
        TaggedPacket {
            now: self.now,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(PauseResume {
                sender_ssrc,
                entries,
            })])),
        }
    }

    /// Moves whatever each side wrote to the other, until nothing is left.
    fn exchange(&mut self) {
        loop {
            let mut moved = false;
            loop {
                // What the sender writes, control messages and packets in turn as the chain
                // takes them: the RTCP session's `StopRepeating` is a control message.
                if let Some(control) = self.sender.poll_control(crate::Leg::Write) {
                    moved = true;
                    if let Some(RtcpSessionControl::StopRepeating { key }) =
                        control.get::<RtcpSessionControl>()
                    {
                        self.stops.push(*key);
                    }
                    continue;
                }
                let Some(out) = self.sender.poll_write() else {
                    break;
                };
                moved = true;
                if let Some(repeat) = out.message.custom::<RepeatInRegularReports>() {
                    self.repeats.push(*repeat);
                }
                match &out.message.packet {
                    Packet::Rtp(packet) => {
                        self.sent.push(packet.header.sequence_number);
                    }
                    Packet::Rtcp(packets) => {
                        for p in packets {
                            if let Some(m) = p.as_any().downcast_ref::<PauseResume>() {
                                self.messages
                                    .extend(m.entries.iter().cloned().map(|e| (true, e)));
                            }
                        }
                    }
                }
                let mut out = out;
                out.now = self.now;
                self.receiver.handle_read(out).unwrap();
                while self.receiver.poll_read().is_some() {}
            }
            while let Some(out) = self.receiver.poll_write() {
                moved = true;
                if let Packet::Rtcp(packets) = &out.message.packet {
                    for p in packets {
                        if let Some(m) = p.as_any().downcast_ref::<PauseResume>() {
                            self.messages
                                .extend(m.entries.iter().cloned().map(|e| (false, e)));
                        }
                    }
                }
                let mut out = out;
                out.now = self.now;
                self.sender.handle_read(out).unwrap();
                while self.sender.poll_read().is_some() {}
            }
            if !moved {
                break;
            }
        }
    }

    /// Runs both sides' timers up to `self.now + by`.
    fn advance(&mut self, by: Duration) {
        let until = self.now + by;
        loop {
            self.exchange();
            let next = [self.sender.poll_timeout(), self.receiver.poll_timeout()]
                .into_iter()
                .flatten()
                .min();
            match next {
                Some(at) if at <= until => {
                    self.now = self.now.max(at);
                    self.sender.handle_timeout(self.now).unwrap();
                    self.receiver.handle_timeout(self.now).unwrap();
                }
                _ => break,
            }
        }
        self.now = until;
        self.sender.handle_timeout(self.now).unwrap();
        self.receiver.handle_timeout(self.now).unwrap();
        self.exchange();
    }

    /// The application writes one RTP packet of the stream that is a whole video frame: its
    /// own RTP timestamp and the marker bit (RFC 3550 5.1: the end of a frame), so every
    /// packet ends at a media boundary (RFC 7728 section 6.3).
    fn write_rtp(&mut self) {
        let timestamp = u32::from(self.next_sequence_number) * 3000;
        self.write_packet(timestamp, true);
    }

    /// The application writes one RTP packet of the stream with this RTP timestamp and marker
    /// bit; returns its sequence number as written.
    fn write_packet(&mut self, timestamp: u32, marker: bool) -> u16 {
        let sequence_number = self.next_sequence_number;
        self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        self.sender
            .handle_write(TaggedPacket {
                now: self.now,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
                    header: Header {
                        ssrc: MEDIA,
                        sequence_number,
                        timestamp,
                        marker,
                        ..Default::default()
                    },
                    ..Default::default()
                })),
            })
            .unwrap();
        self.exchange();
        sequence_number
    }

    fn of(&self, from_sender: bool, typ: PauseResumeType) -> Vec<PauseResumeEntry> {
        self.messages
            .iter()
            .filter(|(s, e)| *s == from_sender && e.typ == typ)
            .map(|(_, e)| e.clone())
            .collect()
    }
}

/// Sections 6.2, 6.3 and 8.2: a PAUSE with the current PauseID (0 at first) starts the
/// hold-off period of `2 * RTT + T_dither_max` (1 s with the default 500 ms round trip),
/// during which the stream still plays; then it is paused, nothing is sent, and PAUSED carries
/// the PauseID and the extended sequence number of the last packet sent.
#[test]
fn a_pause_pauses_the_stream_after_the_hold_off_period() {
    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    pair.write_rtp();
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Pause).len(), 1);
    assert_eq!(pair.of(false, PauseResumeType::Pause)[0].pause_id, 0);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.write_rtp();
    assert_eq!(pair.sent.len(), 3, "still playing during the hold-off");

    pair.advance(Duration::from_millis(1000));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 1);
    assert_eq!(paused[0].pause_id, 0);
    assert_eq!(paused[0].paused_extended_sequence_number(), Some(1002));
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Paused)
    );
    pair.write_rtp();
    pair.write_rtp();
    assert_eq!(pair.sent.len(), 3, "nothing is sent while paused");
}

/// Section 6.2 with `nowait` on both lines: the hold-off period is 0.
#[test]
fn with_nowait_the_stream_pauses_at_once() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);
}

/// Sections 6.3 and 8.2: "PAUSED MUST also be included in (at least) the next two regular
/// RTCP reports". The interceptor writes PAUSED once and asks the RTCP session, which knows
/// when a regular report leaves, to carry it in the next two; when the stream plays again the
/// repetitions still owed stop ("as long as it is then still in paused state").
#[test]
fn paused_is_repeated_twice() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL * 4);
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);
    assert_eq!(
        pair.repeats,
        vec![RepeatInRegularReports {
            key: MEDIA,
            count: PAUSED_REPETITIONS
        }]
    );
    assert!(pair.stops.is_empty());
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert_eq!(pair.stops, vec![MEDIA]);
}

/// [`PauseResumeBuilder::with_repeats_in_regular_reports`] `false`, for a chain without the
/// RTCP session: the interceptor repeats PAUSED itself, twice, one report interval apart.
#[test]
fn without_the_rtcp_session_paused_is_repeated_on_the_report_interval() {
    let mut pair = Pair::with_sender(
        PauseResumeBuilder::new().with_repeats_in_regular_reports(false),
        "pause nowait",
        "pause nowait",
    );
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL * 4);
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 3);
    assert!(pair.repeats.is_empty());
}

/// Section 6.2: the hold-off period is `2 * RTT + T_dither_max` with "RTT the longest round
/// trip known to the RTP stream sender": once the RTCP session measured round trips, the
/// longest one, not the configured 500 ms.
#[test]
fn the_hold_off_period_takes_the_longest_measured_round_trip() {
    let mut pair = Pair::new("pause", "pause");
    pair.session_event(RtcpSessionEvent::RoundTripTime {
        ssrc: MEDIA,
        rtt: Duration::from_millis(300),
    });
    pair.session_event(RtcpSessionEvent::RoundTripTime {
        ssrc: 0x0200,
        rtt: Duration::from_millis(1500),
    });
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.advance(Duration::from_millis(2900));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::Pausing),
        "2 * 1.5 s have not passed"
    );
    pair.advance(Duration::from_millis(200));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
}

/// Section 6.2: a hold-off period set to 0 (`nowait`) is "an incorrect decision" once the
/// sender learns there are several receivers, judged by "observing only a single CNAME across
/// all received SSRCs": with two CNAMEs the formula applies again; several SSRCs of one CNAME
/// are still a single receiver.
#[test]
fn nowait_with_several_receivers_waits_the_hold_off_period() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    for ssrc in [RECEIVER, 0x0C0C] {
        pair.session_event(RtcpSessionEvent::RemoteCname {
            ssrc,
            cname: "one".to_owned(),
        });
    }
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));

    let mut pair = Pair::new("pause nowait", "pause nowait");
    for (ssrc, cname) in [(RECEIVER, "one"), (0x0C0C, "two")] {
        pair.session_event(RtcpSessionEvent::RemoteCname {
            ssrc,
            cname: cname.to_owned(),
        });
    }
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.advance(Duration::from_millis(1000));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
}

/// Section 6.4: the local-pause PAUSED "SHALL be repeated a sufficient number of times to
/// reach a high probability that the message is correctly delivered": three repetitions
/// without loss, more as the receivers report loss on the stream, so that every copy is lost
/// with a probability of at most 0.1 %.
#[test]
fn local_pause_repetitions_follow_the_reported_loss() {
    assert_eq!(local_pause_repetitions(0), 3);
    assert_eq!(
        local_pause_repetitions(26),
        3,
        "10 %: 10^-4 with four copies"
    );
    assert_eq!(
        local_pause_repetitions(77),
        5,
        "30 %: 0.3^6 < 10^-3 < 0.3^5"
    );
    assert_eq!(local_pause_repetitions(128), 9, "50 %: ten copies");
    assert_eq!(local_pause_repetitions(255), LOCAL_PAUSED_MAX_REPETITIONS);

    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    let report = TaggedPacket {
        now: pair.now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(ReceiverReport {
            ssrc: RECEIVER,
            reports: vec![ReceptionReport {
                ssrc: MEDIA,
                fraction_lost: 128,
                ..Default::default()
            }],
            ..Default::default()
        })])),
    };
    pair.sender.handle_read(report).unwrap();
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.repeats,
        vec![RepeatInRegularReports {
            key: MEDIA,
            count: 9
        }]
    );
    pair.sender_handle.local_resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.stops, vec![MEDIA], "leaving the state stops them");
}

/// Sections 6.1 and 8.3: a RESUME with the current PauseID plays the stream again with the
/// next PauseID, and its first packet follows the last one sent before the pause, whatever
/// the application wrote meanwhile.
#[test]
fn a_resume_plays_the_stream_on_from_the_next_sequence_number() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.write_rtp();
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    for _ in 0..5 {
        pair.write_rtp();
    }
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    let resume = pair.of(false, PauseResumeType::Resume);
    assert_eq!(resume.len(), 1);
    assert_eq!(resume[0].pause_id, 0);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    pair.write_rtp();
    assert_eq!(pair.sent, vec![1000, 1001]);
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Playing)
    );
    assert_eq!(pair.receiver_handle.remote_pause_id(MEDIA), Some(1));

    // The next PAUSE uses the next PauseID.
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Pause)[1].pause_id, 1);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
}

/// Section 8.4: a PAUSE or RESUME whose PauseID is not the current one is answered with one
/// REFUSED carrying the current PauseID, however many such requests the compound packet
/// had; a RESUME with a past PauseID to a playing stream is ignored.
#[test]
fn a_request_with_another_pause_id_is_refused_once() {
    let mut pair = Pair::new("pause", "pause");
    let packet = pair.rtcp(
        RECEIVER,
        vec![
            PauseResumeEntry::pause(MEDIA, 5),
            PauseResumeEntry::pause(MEDIA, 6),
            PauseResumeEntry::resume(MEDIA, 9),
        ],
    );
    pair.sender.handle_read(packet).unwrap();
    pair.exchange();
    let refused = pair.of(true, PauseResumeType::Refused);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].pause_id, 0);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));

    let past = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, 0xffff)]);
    pair.sender.handle_read(past).unwrap();
    pair.exchange();
    assert_eq!(pair.of(true, PauseResumeType::Refused).len(), 1, "ignored");
}

/// Section 6.4: a local pause sends PAUSED unasked; a RESUME cannot end it ("RESUME messages
/// alone cannot resume a paused RTP stream as long as the local decision still applies") and
/// is refused; the local resume plays the stream with the next PauseID.
#[test]
fn a_local_pause_is_announced_and_only_the_sender_ends_it() {
    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Paused)
    );
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(true, PauseResumeType::Refused).len(), 1);
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );

    pair.sender_handle.local_resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    pair.write_rtp();
    assert_eq!(pair.sent, vec![1000, 1001]);
}

/// Section 6.3.1: when the receiver that paused the stream sends BYE, the stream resumes.
#[test]
fn the_requesters_bye_resumes_the_stream() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    let bye = TaggedPacket {
        now: pair.now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(Goodbye {
            sources: vec![RECEIVER],
            reason: Default::default(),
        })])),
    };
    pair.sender.handle_read(bye).unwrap();
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
}

/// Section 6.3.2: a requester silent for five report intervals has timed out; the stream it
/// paused resumes.
#[test]
fn the_requesters_time_out_resumes_the_stream() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL * 5 + Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
}

/// The sender reads RTP from `count` SSRCs it has never seen, starting at `first`.
fn rtp_from_unknown_sources(pair: &mut Pair, first: u32, count: u32) {
    for ssrc in first..first + count {
        pair.sender
            .handle_read(TaggedPacket {
                now: pair.now,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
                    header: Header {
                        ssrc,
                        ..Default::default()
                    },
                    ..Default::default()
                })),
            })
            .unwrap();
        while pair.sender.poll_read().is_some() {}
    }
}

/// Security review I-3: the SSRCs whose last word the interceptor keeps come from the peer's
/// RTP and RTCP, so a peer that sends from ever new SSRCs must not grow the map without bound.
#[test]
fn rtp_from_ever_new_ssrcs_keeps_the_heard_map_bounded() {
    let mut pair = Pair::new("pause", "pause");
    rtp_from_unknown_sources(&mut pair, 0x1000_0000, 4 * MAX_HEARD_SOURCES as u32);
    assert!(
        pair.sender.last_heard.len() <= MAX_HEARD_SOURCES,
        "{} remote SSRCs remembered, at most {MAX_HEARD_SOURCES} allowed",
        pair.sender.last_heard.len()
    );
}

/// Section 6.3.2 under the bound of I-3: the requester of a paused stream is kept when the map
/// overflows, so its time-out still resumes the stream.
#[test]
fn a_requester_outlives_an_overflow_of_the_heard_map() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    rtp_from_unknown_sources(&mut pair, 0x1000_0000, 2 * MAX_HEARD_SOURCES as u32);
    assert!(pair.sender.last_heard.contains_key(&RECEIVER));
    assert!(pair.sender.last_heard.len() <= MAX_HEARD_SOURCES);
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL * 5 + Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
}

/// Section 8.1: a PAUSE that gets neither PAUSED nor REFUSED is retransmitted with the same
/// PauseID after `2 * RTT + T_dither_max`.
#[test]
fn an_unanswered_pause_is_retransmitted_with_the_same_pause_id() {
    let (mut receiver, handle) = PauseResumeBuilder::new().build();
    receiver.bind_remote_stream(&info(MEDIA, "pause"));
    let start = Instant::now();
    receiver.handle_timeout(start).unwrap();
    handle.pause(MEDIA);
    receiver.handle_timeout(start).unwrap();
    let mut written = 0;
    let mut now = start;
    while let Some(at) = receiver.poll_timeout() {
        if at > start + Duration::from_millis(2500) {
            break;
        }
        now = now.max(at);
        receiver.handle_timeout(now).unwrap();
        while let Some(out) = receiver.poll_write() {
            if let Packet::Rtcp(packets) = out.message.packet {
                for p in packets {
                    let m = p.as_any().downcast_ref::<PauseResume>().expect("PAUSE");
                    assert_eq!(m.entries[0].typ, PauseResumeType::Pause);
                    assert_eq!(m.entries[0].pause_id, 0);
                    written += 1;
                }
            }
        }
    }
    // At 0 ms, 1000 ms and 2000 ms.
    assert_eq!(written, 3);
}

/// Section 8.4: "An RTP stream receiver that sent a PAUSE or RESUME request and receives a
/// REFUSED containing a PauseID different from the request MAY schedule another request
/// using the PauseID from the REFUSED notification": after a local pause and its end the
/// sender is at PauseID 1, the receiver still at 0; its PAUSE is refused with 1 and repeated
/// with 1, which pauses the stream.
#[test]
fn a_pause_refused_with_another_pause_id_is_asked_again_with_it() {
    let mut pair = Pair::new("pause", "pause");
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.sender_handle.local_resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    let pauses: Vec<u16> = pair
        .of(false, PauseResumeType::Pause)
        .iter()
        .map(|p| p.pause_id)
        .collect();
    assert_eq!(pauses, vec![0, 1]);
    assert_eq!(pair.of(true, PauseResumeType::Refused)[0].pause_id, 1);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
}

/// Section 8.4: after a REFUSED with its own PauseID the receiver "SHOULD refrain from
/// sending an identical request for some appropriate time" (one report interval for RESUME):
/// a RESUME to a locally paused stream is refused, and asking again at once sends nothing.
#[test]
fn after_a_refused_resume_the_receiver_refrains() {
    let mut pair = Pair::new("pause", "pause");
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(true, PauseResumeType::Refused).len(), 1);
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Resume).len(), 1);
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL);
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Resume).len(), 2);
}

/// Section 9: the parameter, its defaults and its offer/answer rules (Figure 9).
#[test]
fn the_pause_parameter_parses_and_negotiates_as_section_9_says() {
    assert_eq!(
        PauseCapability::parse("pause"),
        Some(PauseCapability {
            nowait: false,
            config: 1
        })
    );
    assert_eq!(
        PauseCapability::parse("pause config=3 nowait"),
        Some(PauseCapability {
            nowait: true,
            config: 3
        })
    );
    assert_eq!(
        PauseCapability::parse("pause future-thing"),
        PauseCapability::parse("pause")
    );
    assert_eq!(PauseCapability::parse("pause nowait nowait"), None);
    assert_eq!(PauseCapability::parse("pause config=1 config=2"), None);
    assert_eq!(PauseCapability::parse("tmmbr"), None);
    for (offer, answer) in [
        (1, 1),
        (2, 3),
        (3, 2),
        (4, 5),
        (5, 4),
        (6, 6),
        (7, 8),
        (8, 7),
    ] {
        assert_eq!(pause_config_answer(offer), Some(answer));
    }
    assert_eq!(pause_config_answer(9), None);
    let full = PauseCapability::parse("pause").unwrap();
    let offer = PauseCapability::parse("pause nowait config=2").unwrap();
    let answer = PauseCapability::negotiate(&full, &offer).unwrap();
    assert_eq!(
        answer.parameter(),
        "pause config=3",
        "no nowait unless both"
    );
    let both = PauseCapability::negotiate(&PauseCapability::parse("pause nowait").unwrap(), &offer)
        .unwrap();
    assert_eq!(both.parameter(), "pause nowait config=3");
    assert!(
        PauseCapability::negotiate(&full, &PauseCapability::parse("pause config=12").unwrap())
            .is_none()
    );
}

/// Section 9: "SHOULD omit sending messages not supported by the remote peer": a sender whose
/// peer only receives PAUSED (config 7) sends no REFUSED; one that does not receive PAUSE
/// (config 8 for this side: it only sends PAUSED) ignores a PAUSE.
#[test]
fn messages_follow_the_negotiated_config() {
    // This side is 8 (sends PAUSED only), the peer 7 (receives PAUSED only).
    let mut pair = Pair::new("pause config=8", "pause config=7");
    let packet = pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 0)]);
    pair.sender.handle_read(packet).unwrap();
    pair.exchange();
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    let wrong = pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 4)]);
    pair.sender.handle_read(wrong).unwrap();
    pair.exchange();
    assert!(pair.of(true, PauseResumeType::Refused).is_empty());
    // A local pause is still announced: the peer receives PAUSED.
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);
}

/// The BYE `from` sends for `ssrc`, as an incoming RTCP packet.
fn bye(now: Instant, ssrc: u32) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(Goodbye {
            sources: vec![ssrc],
            reason: Default::default(),
        })])),
    }
}

/// Section 6.3.1: "receivers observing this SHALL NOT send further PAUSE or RESUME requests
/// to it". After the paused sender's BYE for its stream, the receiver neither retransmits a
/// pending request nor sends one the application asks for afterwards.
#[test]
fn no_request_goes_to_a_sender_that_said_bye() {
    let mut pair = Pair::new("pause", "pause");
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Pause).len(), 1);
    pair.advance(Duration::from_millis(1000));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));

    let now = pair.now;
    pair.receiver.handle_read(bye(now, MEDIA)).unwrap();
    while pair.receiver.poll_read().is_some() {}
    let before = pair.messages.len();
    pair.receiver_handle.resume(MEDIA);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_secs(10));
    let after: Vec<_> = pair.messages[before..]
        .iter()
        .filter(|(from_sender, _)| !from_sender)
        .collect();
    assert!(after.is_empty(), "requests after the BYE: {after:?}");
}

/// Section 7: "the target SSRC ... MUST NOT be a CSRC": requests go to the SSRCs of the
/// streams the receiver has, never to a contributing source of their packets. A pause asked
/// for an SSRC that is only a CSRC of the received stream sends nothing.
#[test]
fn a_csrc_is_not_a_target() {
    const CSRC: u32 = 0x0C0C;
    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    let packet = TaggedPacket {
        now: pair.now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: Header {
                ssrc: MEDIA,
                sequence_number: 2000,
                csrc: vec![CSRC],
                ..Default::default()
            },
            ..Default::default()
        })),
    };
    pair.receiver.handle_read(packet).unwrap();
    while pair.receiver.poll_read().is_some() {}
    pair.receiver_handle.pause(CSRC);
    pair.advance(Duration::from_secs(5));
    assert!(pair.messages.is_empty(), "{:?}", pair.messages);
    // The stream itself can be paused.
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Pause)[0].target_ssrc, MEDIA);
}

/// Section 8.1: "If a PAUSE with the current PauseID is received ... in pausing, paused, or
/// local paused state, it SHALL be ignored": no REFUSED, no state change, and (pausing) the
/// hold-off period is not restarted.
#[test]
fn a_pause_with_the_current_pause_id_is_ignored_unless_playing() {
    let mut pair = Pair::new("pause", "pause");
    let pause = |pair: &Pair| pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 0)]);
    pair.sender.handle_read(pause(&pair)).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.advance(Duration::from_millis(600));
    // Pausing: ignored, and the hold-off still ends 1 s after the first PAUSE.
    pair.sender.handle_read(pause(&pair)).unwrap();
    pair.advance(Duration::from_millis(500));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    // Paused: ignored.
    pair.sender.handle_read(pause(&pair)).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    // Local paused: ignored.
    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    pair.sender.handle_read(pause(&pair)).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    assert!(pair.of(true, PauseResumeType::Refused).is_empty());
}

/// RFC 8853 section 5.2: a stream the session description starts paused (`~`) is "an
/// unsolicited locally paused stream": bound with `initially_paused`, it sends nothing from
/// its first packet on and announces PAUSED; unlike a local pause, the receiver's RESUME
/// (with the current PauseID) plays it ("resumed as described by the RTP pause/resume
/// specification"). Bound again after a renegotiation, it is not paused again (section 5.3.4:
/// RFC 7728 signalling decides from then on).
#[test]
fn an_initially_paused_stream_starts_paused_and_a_resume_plays_it() {
    let mut pair = Pair::new("pause", "pause");
    let paused_info = StreamInfo {
        initially_paused: true,
        ..info(MEDIA, "pause")
    };
    pair.sender.unbind_local_stream(&info(MEDIA, "pause"));
    pair.sender.bind_local_stream(&paused_info);
    pair.write_rtp();
    pair.write_rtp();
    pair.advance(Duration::from_millis(1));
    assert!(pair.sent.is_empty(), "{:?}", pair.sent);
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 1);
    assert_eq!(paused[0].pause_id, 0);

    let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert!(pair.of(true, PauseResumeType::Refused).is_empty());
    pair.write_rtp();
    assert_eq!(pair.sent.len(), 1);

    pair.sender.unbind_local_stream(&paused_info);
    pair.sender.bind_local_stream(&paused_info);
    pair.write_rtp();
    assert_eq!(pair.sent.len(), 2, "bound again: not paused again");
}

/// Section 7, Target SSRC: "For PAUSED, it MUST be the SSRC being paused ... For REFUSED, it
/// MUST be the Target SSRC of the PAUSE or RESUME request that cannot change state." The
/// sender has two streams; the second is paused and a request for it refused: PAUSED and
/// REFUSED name the second stream, not the first (nor the requester), and the first plays on.
#[test]
fn paused_and_refused_target_the_stream_they_are_about() {
    const OTHER: u32 = 0x0200;
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.sender.bind_local_stream(&info(OTHER, "pause nowait"));
    pair.receiver
        .bind_remote_stream(&info(OTHER, "pause nowait"));
    pair.receiver_handle.pause(OTHER);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(OTHER), Some(PauseState::Paused));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 1, "{paused:?}");
    assert_eq!(paused[0].target_ssrc, OTHER);
    assert_eq!(
        pair.receiver_handle.remote_state(OTHER),
        Some(RemotePauseState::Paused)
    );

    // A RESUME for the paused stream with another PauseID (section 8.3): refused.
    let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(OTHER, 7)]);
    pair.sender.handle_read(resume).unwrap();
    pair.exchange();
    let refused = pair.of(true, PauseResumeType::Refused);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].target_ssrc, OTHER);
    assert_eq!(refused[0].pause_id, 0, "the current PauseID");
    // A PAUSE for the playing first stream with another PauseID: refused, naming it.
    let pause = pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 9)]);
    pair.sender.handle_read(pause).unwrap();
    pair.exchange();
    let refused = pair.of(true, PauseResumeType::Refused);
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert_eq!(refused[1].target_ssrc, MEDIA);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert_eq!(pair.sender_handle.state(OTHER), Some(PauseState::Paused));
}

/// Section 7, Type: "4-15: Reserved for future use. FCI fields with these Type values SHALL be
/// ignored on reception by receivers and MUST NOT be used by senders implementing this
/// specification." Entries of types 4, 9 and 15 for the stream, alone and around a PAUSE in
/// one message, at the sender and at the receiver: no state changes, nothing is answered
/// (no REFUSED), and the PAUSE beside them still acts. Through all of it neither side writes
/// an entry of a reserved type.
#[test]
fn reserved_types_are_ignored_on_reception_and_never_sent() {
    let reserved = |typ: u8| PauseResumeEntry {
        typ: PauseResumeType::Reserved(typ),
        ..PauseResumeEntry::pause(MEDIA, 0)
    };
    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    let alone = pair.rtcp(RECEIVER, vec![reserved(4), reserved(9), reserved(15)]);
    pair.sender.handle_read(alone).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert!(pair.messages.is_empty(), "{:?}", pair.messages);
    pair.write_rtp();
    assert_eq!(pair.sent.len(), 2, "still playing");

    // Around a PAUSE with the current PauseID: the PAUSE is taken, the rest ignored.
    let around = pair.rtcp(
        RECEIVER,
        vec![reserved(9), PauseResumeEntry::pause(MEDIA, 0), reserved(15)],
    );
    pair.sender.handle_read(around).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.advance(Duration::from_millis(1000));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert!(pair.of(true, PauseResumeType::Refused).is_empty());

    // At the receiver: a reserved type from the sender changes nothing it knows.
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Paused)
    );
    let to_receiver = pair.rtcp(MEDIA, vec![reserved(4), reserved(9)]);
    pair.receiver.handle_read(to_receiver).unwrap();
    while pair.receiver.poll_read().is_some() {}
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Paused)
    );
    assert_eq!(pair.receiver_handle.remote_pause_id(MEDIA), Some(0));

    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert!(
        pair.messages
            .iter()
            .all(|(_, entry)| !matches!(entry.typ, PauseResumeType::Reserved(_))),
        "{:?}",
        pair.messages
    );
}

/// Section 8.3: "if it receives a RESUME request with a PauseID that is not the current
/// PauseID while in paused or pausing state, the RTP stream sender SHALL schedule a REFUSED
/// message". In pausing and in paused state, a RESUME with a later and with a past PauseID:
/// one REFUSED each, with the current PauseID; the state does not change (pausing still
/// pauses at the end of its hold-off period).
#[test]
fn a_resume_with_another_pause_id_is_refused_while_pausing_or_paused() {
    let mut pair = Pair::new("pause", "pause");
    let pause = pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 0)]);
    pair.sender.handle_read(pause).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));

    let mut expected = 0;
    for (state, other) in [
        (PauseState::Pausing, 5u16),
        (PauseState::Pausing, 0xffff),
        (PauseState::Paused, 3),
        (PauseState::Paused, 0x8000),
    ] {
        if state == PauseState::Paused
            && pair.sender_handle.state(MEDIA) == Some(PauseState::Pausing)
        {
            pair.advance(Duration::from_millis(1000));
        }
        assert_eq!(pair.sender_handle.state(MEDIA), Some(state));
        let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, other)]);
        pair.sender.handle_read(resume).unwrap();
        pair.exchange();
        expected += 1;
        let refused = pair.of(true, PauseResumeType::Refused);
        assert_eq!(refused.len(), expected, "{state:?}, PauseID {other}");
        assert_eq!(
            refused[expected - 1].pause_id,
            0,
            "{state:?}, PauseID {other}"
        );
        assert_eq!(refused[expected - 1].target_ssrc, MEDIA);
        assert_eq!(
            pair.sender_handle.state(MEDIA),
            Some(state),
            "PauseID {other}"
        );
    }
    // The current one still plays it.
    let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    pair.exchange();
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert_eq!(pair.of(true, PauseResumeType::Refused).len(), expected);
}

/// Section 8.3: "If an RTP stream sender in playing state receives a RESUME containing either
/// the current PauseID or a past PauseID, the received RESUME SHALL be ignored." Playing with
/// current PauseID 0, then (after a pause and a resume) 1: a RESUME with the current one and
/// with past ones is ignored: no REFUSED, still playing, and the PauseID is not moved (a PAUSE
/// with the current one still pauses).
#[test]
fn a_resume_with_the_current_or_a_past_pause_id_to_a_playing_stream_is_ignored() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.write_rtp();
    let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert!(pair.messages.is_empty(), "{:?}", pair.messages);

    // PauseID 1 after a pause and a resume.
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    let from_sender = |pair: &Pair| pair.messages.iter().filter(|(sender, _)| *sender).count();
    let before = from_sender(&pair);
    for pause_id in [1u16, 0, 0x8001] {
        let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, pause_id)]);
        pair.sender.handle_read(resume).unwrap();
        pair.advance(Duration::from_millis(1));
        assert_eq!(
            from_sender(&pair),
            before,
            "PauseID {pause_id}: nothing answered"
        );
        assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    }
    pair.write_rtp();
    assert_eq!(pair.sent, vec![1000, 1001]);
    let pause = pair.rtcp(RECEIVER, vec![PauseResumeEntry::pause(MEDIA, 1)]);
    pair.sender.handle_read(pause).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
}

/// Section 6.3: "Pausing transmission SHOULD only be done when reaching an appropriate place
/// to pause in the stream, like a media boundary that avoids a media receiver to trigger
/// repair or concealment actions." A video frame ends with the packet that has the marker bit
/// (RFC 3550 5.1); a packet with a new RTP timestamp starts the next frame. When the hold-off
/// period ends in the middle of a frame the stream goes on to the end of that frame and
/// pauses there, and PAUSED names that packet; a packet of the next frame is the boundary too
/// (the end of the frame was not written), and so is the end of the hold-off when the last
/// packet sent ended a frame.
#[test]
fn pausing_waits_for_the_end_of_the_frame() {
    // The frame ends with its marker bit.
    let mut pair = Pair::new("pause", "pause");
    pair.write_packet(3000, true);
    pair.write_packet(6000, false);
    pair.receiver_handle.pause(MEDIA);
    let asked = pair.now;
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.advance(Duration::from_millis(1000));
    assert!(
        pair.now - asked > PAUSE_DEFAULT_ROUND_TRIP_TIME * 2,
        "the hold-off period (2 * 500 ms) has passed"
    );
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::Pausing),
        "the frame of timestamp 6000 is not finished"
    );
    assert!(pair.of(true, PauseResumeType::Paused).is_empty());
    pair.write_packet(6000, false);
    let last = pair.write_packet(6000, true);
    assert_eq!(
        pair.sent,
        vec![1000, 1001, 1002, 1003],
        "the frame is sent whole"
    );
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 1);
    assert_eq!(
        paused[0].paused_extended_sequence_number(),
        Some(u32::from(last))
    );
    pair.write_packet(9000, true);
    assert_eq!(pair.sent.len(), 4, "nothing is sent while paused");

    // The next frame starts without the end of this one: the boundary is before it.
    let mut pair = Pair::new("pause", "pause");
    let last = pair.write_packet(3000, false);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1001));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.write_packet(6000, false);
    assert_eq!(pair.sent, vec![last], "the next frame is not started");
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert_eq!(
        pair.of(true, PauseResumeType::Paused)[0].paused_extended_sequence_number(),
        Some(u32::from(last))
    );

    // The last packet sent ended a frame: the stream pauses when the hold-off ends.
    let mut pair = Pair::new("pause", "pause");
    pair.write_packet(3000, true);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1001));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);
}

/// Section 6.3, the bound on the wait: an application that stops writing in the middle of a
/// frame does not hold the pause (and its PAUSED) back for ever; a RESUME while the stream
/// waits for the boundary plays it, as in pausing state (section 8.3).
#[test]
fn the_wait_for_a_media_boundary_is_bounded() {
    let mut pair = Pair::new("pause", "pause");
    pair.write_packet(3000, false);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1001));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    pair.advance(PAUSE_MEDIA_BOUNDARY_MAX_WAIT);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 1);

    let mut pair = Pair::new("pause", "pause");
    pair.write_packet(3000, false);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1001));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
    let resume = pair.rtcp(0x0C0C, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    pair.advance(PAUSE_MEDIA_BOUNDARY_MAX_WAIT);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert!(pair.of(true, PauseResumeType::Paused).is_empty());
}

/// Section 6.3 for audio: the marker bit marks the start of a talkspurt, not the end of a
/// frame (RFC 3551 4.1), and every audio packet is a whole frame, so an audio stream pauses
/// when the hold-off period ends.
#[test]
fn an_audio_stream_pauses_when_the_hold_off_period_ends() {
    let mut pair = Pair::new("pause", "pause");
    pair.sender.bind_local_stream(&StreamInfo {
        mime_type: "audio/opus".to_owned(),
        ..info(MEDIA, "pause")
    });
    pair.write_packet(960, true);
    pair.write_packet(1920, false);
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1001));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    assert_eq!(
        pair.of(true, PauseResumeType::Paused)[0].paused_extended_sequence_number(),
        Some(1001)
    );
}

/// Section 8.1: "If an RTP stream receiver that sent a PAUSE with a certain PauseID for a
/// Target SSRC receives a RESUME or a REFUSED with the same PauseID for the same Target SSRC,
/// it is RECOMMENDED that it refrains from scheduling further PAUSE requests for some
/// appropriate time ... 2-5 regular RTCP intervals". Another receiver's RESUME with the
/// PAUSE's PauseID stops the PAUSE's retransmissions and the receiver sends no new PAUSE for
/// two report intervals; afterwards it may again.
#[test]
fn another_receivers_resume_keeps_the_receiver_from_pausing_again() {
    const OTHER: u32 = 0x0C0C;
    let mut pair = Pair::new("pause", "pause");
    pair.write_rtp();
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    let pauses = pair.of(false, PauseResumeType::Pause);
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].pause_id, 0);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));

    // The other receiver's RESUME reaches the sender and this receiver (one RTP session).
    let resume = pair.rtcp(OTHER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    let resume = pair.rtcp(OTHER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.receiver.handle_read(resume).unwrap();
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    assert_eq!(
        pair.receiver_handle.remote_state(MEDIA),
        Some(RemotePauseState::Playing)
    );

    // No retransmission (due after 2 * RTT = 1 s) and no new PAUSE.
    pair.advance(Duration::from_millis(1500));
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.of(false, PauseResumeType::Pause).len(), 1);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));

    // Two report intervals (5 s each at the receiver) after the RESUME it may: the PAUSE
    // with PauseID 0 is refused with 1 (the RESUME played the stream on) and asked again
    // with 1 (section 8.4), which the sender takes.
    pair.advance(Duration::from_secs(9));
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    let pauses: Vec<u16> = pair
        .of(false, PauseResumeType::Pause)
        .iter()
        .map(|pause| pause.pause_id)
        .collect();
    assert_eq!(pauses, vec![0, 0, 1]);
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Pausing));
}

/// Section 8.2: "When in paused or local paused states, whenever the RTP stream sender learns
/// that there are endpoints that did not previously receive the stream, for example, by RTCP
/// reports with an SSRC and a CNAME that were not previously seen in the RTP session, it is
/// RECOMMENDED to send PAUSED at the earliest opportunity and also to include it in (at least)
/// the next two regular RTCP reports". A new CNAME (the RTCP session's `RemoteCname`) while
/// paused sends PAUSED at once with the same PauseID and sequence number and asks the session
/// for two more; a new SSRC of a known CNAME is no new endpoint, and nothing is sent while
/// playing. In local paused state the repetitions are the local-pause ones (section 6.4).
#[test]
fn paused_goes_at_once_to_a_receiver_learned_during_the_pause() {
    let mut pair = Pair::new("pause nowait", "pause nowait");
    pair.session_event(RtcpSessionEvent::RemoteCname {
        ssrc: RECEIVER,
        cname: "one".to_owned(),
    });
    pair.write_rtp();
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    let first = pair.of(true, PauseResumeType::Paused);
    assert_eq!(first.len(), 1);
    assert_eq!(pair.repeats.len(), 1);

    pair.session_event(RtcpSessionEvent::RemoteCname {
        ssrc: 0x0C0C,
        cname: "two".to_owned(),
    });
    pair.exchange();
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 2, "PAUSED at once to the new endpoint");
    assert_eq!(paused[1].pause_id, first[0].pause_id);
    assert_eq!(
        paused[1].paused_extended_sequence_number(),
        first[0].paused_extended_sequence_number()
    );
    assert_eq!(
        pair.repeats.last(),
        Some(&RepeatInRegularReports {
            key: MEDIA,
            count: PAUSED_REPETITIONS
        })
    );

    pair.session_event(RtcpSessionEvent::RemoteCname {
        ssrc: 0x0D0D,
        cname: "one".to_owned(),
    });
    pair.exchange();
    assert_eq!(
        pair.of(true, PauseResumeType::Paused).len(),
        2,
        "a known CNAME is no new endpoint"
    );

    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    pair.session_event(RtcpSessionEvent::RemoteCname {
        ssrc: 0x0E0E,
        cname: "three".to_owned(),
    });
    pair.exchange();
    assert_eq!(
        pair.of(true, PauseResumeType::Paused).len(),
        2,
        "nothing while playing"
    );

    pair.sender_handle.local_pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 3);
    pair.session_event(RtcpSessionEvent::RemoteCname {
        ssrc: 0x0F0F,
        cname: "four".to_owned(),
    });
    pair.exchange();
    assert_eq!(pair.of(true, PauseResumeType::Paused).len(), 4);
    assert_eq!(
        pair.repeats.last(),
        Some(&RepeatInRegularReports {
            key: MEDIA,
            count: LOCAL_PAUSED_MIN_REPETITIONS
        })
    );
}

/// Section 8.2 as corrected by erratum 5540 (Verified, 2018-11-05): PAUSED carries the
/// extended sequence number of the last packet sent "or, if no packet has been sent, the value
/// one less than the sequence number that will be chosen for the next packet sent (modulo
/// 2^32)". The interceptor chooses that number (it renumbers what it sends, section 6.1):
/// paused before anything is sent, PAUSED names N - 1, every repetition the same, and the
/// first packet sent after the resume carries N, whatever number the application wrote. Also
/// for a stream bound initially paused (RFC 8853 section 5.2, a local pause).
#[test]
fn paused_before_anything_is_sent_names_one_less_than_the_next_packet() {
    let mut pair = Pair::with_sender(
        PauseResumeBuilder::new().with_repeats_in_regular_reports(false),
        "pause nowait",
        "pause nowait",
    );
    assert!(pair.sent.is_empty());
    pair.receiver_handle.pause(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Paused));
    pair.write_rtp();
    assert!(pair.sent.is_empty(), "nothing sent while paused");
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 1);
    let announced = paused[0]
        .paused_extended_sequence_number()
        .expect("a parameter");
    // The repetition one report interval later names the same number.
    pair.advance(PAUSE_DEFAULT_REPORT_INTERVAL);
    let paused = pair.of(true, PauseResumeType::Paused);
    assert_eq!(paused.len(), 2);
    assert_eq!(paused[1].paused_extended_sequence_number(), Some(announced));

    pair.receiver_handle.resume(MEDIA);
    pair.advance(Duration::from_millis(1));
    assert_eq!(pair.sender_handle.state(MEDIA), Some(PauseState::Playing));
    pair.write_rtp();
    pair.write_rtp();
    let next = announced.wrapping_add(1) as u16;
    assert_eq!(pair.sent, vec![next, next.wrapping_add(1)]);

    // Initially paused: the PAUSED of the bind names the first packet sent after the resume.
    let mut pair = Pair::new("pause", "pause");
    let paused_info = StreamInfo {
        initially_paused: true,
        ..info(MEDIA, "pause")
    };
    pair.sender.unbind_local_stream(&info(MEDIA, "pause"));
    pair.sender.bind_local_stream(&paused_info);
    pair.advance(Duration::from_millis(1));
    assert_eq!(
        pair.sender_handle.state(MEDIA),
        Some(PauseState::LocalPaused)
    );
    let announced = pair.of(true, PauseResumeType::Paused)[0]
        .paused_extended_sequence_number()
        .expect("a parameter");
    let resume = pair.rtcp(RECEIVER, vec![PauseResumeEntry::resume(MEDIA, 0)]);
    pair.sender.handle_read(resume).unwrap();
    pair.advance(Duration::from_millis(1));
    pair.write_rtp();
    assert_eq!(pair.sent, vec![announced.wrapping_add(1) as u16]);
}
