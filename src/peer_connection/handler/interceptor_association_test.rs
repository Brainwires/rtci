//! Which m= section a received RTP stream belongs to (RFC 9143 section 9.2), for an SSRC the
//! remote description does not declare: by the MID header extension, and, for a packet without
//! one, by the payload type when exactly one m= section receives it.

use super::*;
use crate::media_stream::MediaStreamTrack;
use crate::peer_connection::event::RTCTrackEvent;
use crate::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use crate::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use bytes::Bytes;
use interceptor::Registry;
use sansio::Protocol as _;
use shared::TransportContext;

const OPUS: u8 = 111;
const VP8: u8 = 96;
const VP9: u8 = 98;
const MID_ID: u8 = 4;

fn codec(mime_type: &str, payload_type: u8) -> RTCRtpCodecParameters {
    let audio = mime_type.starts_with("audio/");
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: mime_type.to_owned(),
            clock_rate: if audio { 48_000 } else { 90_000 },
            channels: if audio { 2 } else { 0 },
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![],
        },
        payload_type,
    }
}

/// A receive-only transceiver with `mid` whose section negotiated `codecs`, and for which the
/// remote description declared no SSRC.
fn transceiver(
    kind: RtpCodecKind,
    mid: &str,
    codecs: Vec<RTCRtpCodecParameters>,
) -> RTCRtpTransceiverInternal {
    let mut transceiver = RTCRtpTransceiverInternal::new(
        kind,
        None,
        RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            streams: vec![],
            send_encodings: vec![],
        },
    );
    transceiver.set_mid(mid.to_owned()).expect("mid");
    transceiver
        .receiver_mut()
        .as_mut()
        .unwrap()
        .set_codec_preferences(codecs);
    transceiver
}

fn media_engine() -> MediaEngine {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(codec("audio/opus", OPUS), RtpCodecKind::Audio)
        .expect("opus");
    for (mime_type, payload_type) in [("video/VP8", VP8), ("video/VP9", VP9)] {
        media_engine
            .register_codec(codec(mime_type, payload_type), RtpCodecKind::Video)
            .expect("video codec");
    }
    for uri in [
        ::sdp::extmap::SDES_MID_URI,
        ::sdp::extmap::SDES_RTP_STREAM_ID_URI,
    ] {
        for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
            media_engine
                .register_header_extension(
                    RTCRtpHeaderExtensionCapability {
                        uri: uri.to_owned(),
                    },
                    kind,
                    None,
                )
                .expect("extension");
        }
    }
    for kind in [RtpCodecKind::Audio, RtpCodecKind::Video] {
        media_engine
            .update_header_extension(u16::from(MID_ID), ::sdp::extmap::SDES_MID_URI, kind)
            .expect("negotiate the MID extension");
    }
    media_engine
}

struct Arrival {
    ssrc: u32,
    payload_type: u8,
    mid: Option<&'static str>,
}

/// Feeds `arrivals` to the handler and returns, for each track that opened, the index of its
/// transceiver and its SSRC, with the transceivers as the handler left them.
fn opened(
    transceivers: Vec<RTCRtpTransceiverInternal>,
    arrivals: &[Arrival],
) -> (Vec<(usize, u32)>, Vec<RTCRtpTransceiverInternal>) {
    opened_after_sdes(transceivers, &[], arrivals)
}

/// [`opened`], after an RTCP SDES packet with a MID item for each of `sdes_mids` arrived.
fn opened_after_sdes(
    transceivers: Vec<RTCRtpTransceiverInternal>,
    sdes_mids: &[(u32, &str)],
    arrivals: &[Arrival],
) -> (Vec<(usize, u32)>, Vec<RTCRtpTransceiverInternal>) {
    let items: Vec<(u32, Vec<(SdesType, &str)>)> = sdes_mids
        .iter()
        .map(|(source, mid)| (*source, vec![(SdesType::SdesMid, *mid)]))
        .collect();
    opened_after_sdes_items(transceivers, &items, arrivals)
}

/// [`opened`], after an RTCP SDES packet with a chunk of `items` (after a CNAME) for each
/// source arrived.
fn opened_after_sdes_items(
    mut transceivers: Vec<RTCRtpTransceiverInternal>,
    sdes_items: &[(u32, Vec<(SdesType, &str)>)],
    arrivals: &[Arrival],
) -> (Vec<(usize, u32)>, Vec<RTCRtpTransceiverInternal>) {
    let media_engine = media_engine();
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let mut handler = InterceptorHandler::new(
        &mut ctx,
        &mut transceivers,
        &media_engine,
        &mut chain,
        &mut stats,
        None,
    );
    let now = Instant::now();
    if !sdes_items.is_empty() {
        let chunks = sdes_items
            .iter()
            .map(|(source, items)| SourceDescriptionChunk {
                source: *source,
                items: std::iter::once(SourceDescriptionItem {
                    sdes_type: SdesType::SdesCname,
                    text: Bytes::from_static(b"cname"),
                })
                .chain(items.iter().map(|(sdes_type, text)| SourceDescriptionItem {
                    sdes_type: *sdes_type,
                    text: Bytes::copy_from_slice(text.as_bytes()),
                }))
                .collect(),
            })
            .collect();
        handler
            .handle_read(TaggedRTCMessageInternal {
                now,
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtcp(vec![Box::new(
                    SourceDescription { chunks },
                )]))),
            })
            .expect("handle_read");
        while handler.poll_read().is_some() {}
    }
    for (sequence_number, arrival) in arrivals.iter().enumerate() {
        let mut header = rtp::Header {
            version: 2,
            payload_type: arrival.payload_type,
            sequence_number: sequence_number as u16,
            timestamp: 1000,
            ssrc: arrival.ssrc,
            ..Default::default()
        };
        if let Some(mid) = arrival.mid {
            header
                .set_extension(MID_ID, Bytes::from_static(mid.as_bytes()))
                .expect("extension");
        }
        handler
            .handle_read(TaggedRTCMessageInternal {
                now,
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(rtp::Packet {
                    header,
                    payload: Bytes::from_static(&[1, 2, 3]),
                }))),
            })
            .expect("handle_read");
        while handler.poll_read().is_some() {}
    }
    let mut opened = vec![];
    while let Some(event) = handler.poll_event() {
        if let RTCEventInternal::RTCPeerConnectionEvent(RTCPeerConnectionEvent::OnTrack(
            RTCTrackEvent::OnOpen(init),
        )) = event.event
        {
            opened.push((init.receiver_id.0, init.ssrc));
        }
    }
    (opened, transceivers)
}

fn audio_and_two_video() -> Vec<RTCRtpTransceiverInternal> {
    vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP9", VP9)]),
    ]
}

/// RFC 9143 section 9.2: "If the packet's payload type is in the payload type table, update
/// the ... SSRC mapping table to include an entry that maps the packet's SSRC to the 'm='
/// section for that payload type."
#[test]
fn a_stream_without_a_mid_goes_to_the_one_section_that_receives_its_payload_type() {
    let (opened, transceivers) = opened(
        audio_and_two_video(),
        &[
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP9,
                mid: None,
            },
            Arrival {
                ssrc: 0xbbbb,
                payload_type: OPUS,
                mid: None,
            },
            // Later packets of a stream change nothing.
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP9,
                mid: None,
            },
        ],
    );
    assert_eq!(opened, vec![(2, 0xaaaa), (0, 0xbbbb)]);
    let ssrc_of = |index: usize| {
        transceivers[index]
            .receiver()
            .as_ref()
            .unwrap()
            .get_coding_parameters()
            .first()
            .and_then(|coding| coding.ssrc)
    };
    assert_eq!(ssrc_of(2), Some(0xaaaa));
    assert_eq!(ssrc_of(0), Some(0xbbbb));
    assert_eq!(ssrc_of(1), None, "nothing arrived for the VP8 section");
}

/// The payload type table holds only payload types that identify one m= section: "Otherwise,
/// drop the packet."
#[test]
fn a_payload_type_two_sections_receive_identifies_neither() {
    let transceivers = vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(
            RtpCodecKind::Video,
            "2",
            vec![codec("video/VP8", VP8), codec("video/VP9", VP9)],
        ),
    ];
    let (opened, _) = opened(
        transceivers,
        &[
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP8,
                mid: None,
            },
            // VP9 is the third section's alone.
            Arrival {
                ssrc: 0xbbbb,
                payload_type: VP9,
                mid: None,
            },
        ],
    );
    assert_eq!(opened, vec![(2, 0xbbbb)]);
}

/// A format a section has only because this endpoint's answer added it (RFC 9429 section
/// 5.3.1) is not in the payload type table: the answer may number it as another section of the
/// offer does (RFC 9143 section 9.1.1), and that section keeps the payload type to itself.
#[test]
fn a_format_only_the_answer_added_leaves_the_payload_type_to_the_section_that_negotiated_it() {
    let mut transceivers = vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(
            RtpCodecKind::Video,
            "2",
            vec![codec("video/VP8", VP8), codec("video/VP9", VP9)],
        ),
    ];
    transceivers[1]
        .receiver_mut()
        .as_mut()
        .unwrap()
        .set_answered_formats(vec![codec("video/VP9", VP9)]);
    let (opened, _) = opened(
        transceivers,
        &[Arrival {
            ssrc: 0xbbbb,
            payload_type: VP9,
            mid: None,
        }],
    );
    assert_eq!(opened, vec![(2, 0xbbbb)]);
}

#[test]
fn a_payload_type_no_section_receives_opens_nothing() {
    let (opened, _) = opened(
        audio_and_two_video(),
        &[Arrival {
            ssrc: 0xaaaa,
            payload_type: 100,
            mid: None,
        }],
    );
    assert!(opened.is_empty(), "{opened:?}");
}

/// A stopped transceiver receives nothing, so its payload types are not in the table: the
/// other section that has the payload type is then the only one.
#[test]
fn a_stopped_transceiver_does_not_count() {
    let mut transceivers = vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    let media_engine = media_engine();
    let mut chain = Registry::new().build();
    transceivers[1]
        .stop(&media_engine, &mut chain)
        .expect("stop");
    let (opened, _) = opened(
        transceivers,
        &[Arrival {
            ssrc: 0xaaaa,
            payload_type: VP8,
            mid: None,
        }],
    );
    assert_eq!(opened, vec![(2, 0xaaaa)]);
}

/// RFC 9143 section 9.2 looks at the MID first: a packet that names its m= section goes
/// there, whatever other section has the payload type.
#[test]
fn a_mid_decides_before_the_payload_type() {
    let transceivers = vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    let (opened, _) = opened(
        transceivers,
        &[Arrival {
            ssrc: 0xaaaa,
            payload_type: VP8,
            mid: Some("2"),
        }],
    );
    assert_eq!(opened, vec![(2, 0xaaaa)]);
}

/// RFC 9143 section 9.2: the MID extension of a later packet re-associates an SSRC already
/// bound: a stream placed in section 1 whose packets then name section 2 moves there, and
/// section 1's receiver no longer has it.
#[test]
fn a_later_mid_moves_an_ssrc_to_its_section() {
    let transceivers = vec![
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    let (opened, transceivers) = opened(
        transceivers,
        &[
            Arrival {
                ssrc: 0xbbbb,
                payload_type: VP8,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xbbbb,
                payload_type: VP8,
                mid: Some("2"),
            },
        ],
    );
    assert_eq!(opened, vec![(0, 0xbbbb), (1, 0xbbbb)]);
    let ssrcs = |t: &RTCRtpTransceiverInternal| -> Vec<Option<u32>> {
        t.receiver()
            .as_ref()
            .map(|r| {
                r.track()
                    .codings()
                    .iter()
                    .map(|c| c.rtp_coding_parameters.ssrc)
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(ssrcs(&transceivers[0]), vec![]);
    assert_eq!(ssrcs(&transceivers[1]), vec![Some(0xbbbb)]);
}

/// RFC 9143 section 9.2 and RFC 7941 section 4.2.6: a stream the remote description
/// declares for section 1 moves to section 2 when its packets name mid 2; a reordered packet
/// still naming mid 1, older than the one that moved it, does not move it back; a newer one
/// naming mid 1 again does.
#[test]
fn a_declared_ssrc_follows_its_newest_mid() {
    let mut transceivers = vec![
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    declare(&mut transceivers[0], 0xcccc);
    let arrival = |mid: &'static str| Arrival {
        ssrc: 0xcccc,
        payload_type: VP8,
        mid: Some(mid),
    };
    let holder = |transceivers: &[RTCRtpTransceiverInternal]| -> Vec<usize> {
        (0..transceivers.len())
            .filter(|&i| receive_codings(transceivers, i).contains(&(Some(0xcccc), None)))
            .collect()
    };
    let (_, after) = opened_in_order(
        transceivers,
        &[(arrival("1"), 10), (arrival("2"), 12), (arrival("1"), 11)],
    );
    assert_eq!(
        holder(&after),
        vec![1],
        "moved to mid 2; the older packet did not move it back"
    );

    let mut transceivers = vec![
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    declare(&mut transceivers[0], 0xcccc);
    let (_, after) = opened_in_order(
        transceivers,
        &[(arrival("1"), 10), (arrival("2"), 12), (arrival("1"), 13)],
    );
    assert_eq!(
        holder(&after),
        vec![0],
        "a newer packet naming mid 1 moves it back"
    );
}

/// What a remote description declaring `ssrc` for the section leaves on its receiver: the
/// coding and the track's encoding, the codec still unknown.
fn declare(transceiver: &mut RTCRtpTransceiverInternal, ssrc: u32) {
    let coding = RTCRtpCodingParameters {
        ssrc: Some(ssrc),
        ..Default::default()
    };
    let receiver = transceiver.receiver_mut().as_mut().unwrap();
    receiver.set_coding_parameters(vec![coding.clone()]);
    receiver.set_track(MediaStreamTrack::new(
        "stream".to_string(),
        "declared".to_string(),
        "label".to_string(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: coding,
            active: true,
            ..Default::default()
        }],
    ));
}

/// [`opened`] with the sequence number of each arrival given.
fn opened_in_order(
    mut transceivers: Vec<RTCRtpTransceiverInternal>,
    arrivals: &[(Arrival, u16)],
) -> (Vec<(usize, u32)>, Vec<RTCRtpTransceiverInternal>) {
    let media_engine = media_engine();
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let mut handler = InterceptorHandler::new(
        &mut ctx,
        &mut transceivers,
        &media_engine,
        &mut chain,
        &mut stats,
        None,
    );
    let now = Instant::now();
    for (arrival, sequence_number) in arrivals {
        let mut header = rtp::Header {
            version: 2,
            payload_type: arrival.payload_type,
            sequence_number: *sequence_number,
            timestamp: 1000,
            ssrc: arrival.ssrc,
            ..Default::default()
        };
        if let Some(mid) = arrival.mid {
            header
                .set_extension(MID_ID, Bytes::from_static(mid.as_bytes()))
                .expect("extension");
        }
        handler
            .handle_read(TaggedRTCMessageInternal {
                now,
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(rtp::Packet {
                    header,
                    payload: Bytes::from_static(&[1, 2, 3]),
                }))),
            })
            .expect("handle_read");
        while handler.poll_read().is_some() {}
    }
    let mut opened = vec![];
    while let Some(event) = handler.poll_event() {
        if let RTCEventInternal::RTCPeerConnectionEvent(RTCPeerConnectionEvent::OnTrack(
            RTCTrackEvent::OnOpen(init),
        )) = event.event
        {
            opened.push((init.receiver_id.0, init.ssrc));
        }
    }
    (opened, transceivers)
}

/// RFC 9143 section 9.2: an RTCP SDES packet with a MID item maps the chunk's SSRC to the m=
/// section the MID names. A stream of that SSRC whose packets carry no MID, and whose payload
/// type two sections receive, then has its section. A MID that names no section maps nothing.
#[test]
fn an_sdes_mid_item_places_a_stream_whose_packets_carry_no_mid() {
    let two_vp8 = || {
        vec![
            transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
            transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
            transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
        ]
    };
    let arrival = [Arrival {
        ssrc: 0xaaaa,
        payload_type: VP8,
        mid: None,
    }];
    let (opened, _) = opened_after_sdes(two_vp8(), &[(0xaaaa, "1")], &arrival);
    assert_eq!(opened, vec![(1, 0xaaaa)]);

    // Another SSRC's MID, or a MID no section has, places nothing.
    let (opened, _) = opened_after_sdes(two_vp8(), &[(0xbbbb, "1"), (0xaaaa, "9")], &arrival);
    assert!(opened.is_empty(), "{opened:?}");
}

/// A receive-only video transceiver with `mid` that expects the simulcast layer `rid`, whose
/// SSRC the first packet of the layer gives.
fn simulcast_layer(mid: &str, rid: &str) -> RTCRtpTransceiverInternal {
    let mut transceiver = transceiver(RtpCodecKind::Video, mid, vec![codec("video/VP8", VP8)]);
    let receiver = transceiver.receiver_mut().as_mut().unwrap();
    let coding = RTCRtpCodingParameters {
        rid: rid.to_owned(),
        ..Default::default()
    };
    receiver.set_coding_parameters(vec![coding.clone()]);
    receiver.set_track(MediaStreamTrack::new(
        "stream".to_owned(),
        "track".to_owned(),
        "remote video".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: coding,
            ..Default::default()
        }],
    ));
    transceiver
}

/// RFC 8852 section 3.1: the RtpStreamId SDES item names a stream's rid as the header
/// extension does. A layer whose packets carry the MID but no RID opens once an SDES chunk of
/// its SSRC names the rid, and not without it.
#[test]
fn an_sdes_rtp_stream_id_item_places_a_layer_whose_packets_carry_no_rid() {
    let transceivers = || vec![simulcast_layer("0", "h"), simulcast_layer("1", "h")];
    let arrival = || Arrival {
        ssrc: 7000,
        payload_type: VP8,
        mid: Some("1"),
    };

    let (opened, _) = opened(transceivers(), &[arrival()]);
    assert!(opened.is_empty(), "no rid, no layer: {opened:?}");

    let (opened, _) = opened_after_sdes_items(
        transceivers(),
        &[(7000, vec![(SdesType::SdesRtpStreamId, "h")])],
        &[arrival()],
    );
    assert_eq!(opened, vec![(1, 7000)]);

    // A value that is not an RtpStreamId (RFC 8852 section 3: alphanumerics) is not taken.
    let (opened, _) = opened_after_sdes_items(
        transceivers(),
        &[(7000, vec![(SdesType::SdesRtpStreamId, "h-1")])],
        &[arrival()],
    );
    assert!(opened.is_empty(), "{opened:?}");
}

/// The transceivers a single video packet with the MID `mid` and the RtpStreamId header
/// extension element `rid` opened a track on.
fn opened_by_rid(
    mut transceivers: Vec<RTCRtpTransceiverInternal>,
    mid: &'static str,
    rid: &'static str,
) -> Vec<(usize, u32)> {
    const RID_ID: u8 = 10;
    let mut media_engine = media_engine();
    media_engine
        .update_header_extension(
            u16::from(RID_ID),
            ::sdp::extmap::SDES_RTP_STREAM_ID_URI,
            RtpCodecKind::Video,
        )
        .expect("negotiate the RtpStreamId extension");
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let mut handler = InterceptorHandler::new(
        &mut ctx,
        &mut transceivers,
        &media_engine,
        &mut chain,
        &mut stats,
        None,
    );
    let mut header = rtp::Header {
        version: 2,
        payload_type: VP8,
        sequence_number: 1,
        timestamp: 1000,
        ssrc: 7000,
        ..Default::default()
    };
    header
        .set_extension(MID_ID, Bytes::from_static(mid.as_bytes()))
        .expect("extension");
    header
        .set_extension(RID_ID, Bytes::from_static(rid.as_bytes()))
        .expect("extension");
    handler
        .handle_read(TaggedRTCMessageInternal {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(rtp::Packet {
                header,
                payload: Bytes::from_static(&[1, 2, 3]),
            }))),
        })
        .expect("handle_read");
    while handler.poll_read().is_some() {}
    let mut opened = vec![];
    while let Some(event) = handler.poll_event() {
        if let RTCEventInternal::RTCPeerConnectionEvent(RTCPeerConnectionEvent::OnTrack(
            RTCTrackEvent::OnOpen(init),
        )) = event.event
        {
            opened.push((init.receiver_id.0, init.ssrc));
        }
    }
    opened
}

/// RFC 8852 section 3: RtpStreamId values "MUST be restricted to" ASCII letters and digits.
/// A header extension element that is one names the layer; an element that is not (here
/// with a hyphen) is not used, even where a layer was given that very name.
#[test]
fn an_rtp_stream_id_element_that_is_not_alphanumeric_names_no_layer() {
    assert_eq!(
        opened_by_rid(vec![simulcast_layer("1", "h")], "1", "h"),
        vec![(0, 7000)]
    );
    let opened = opened_by_rid(vec![simulcast_layer("1", "h-1")], "1", "h-1");
    assert!(opened.is_empty(), "{opened:?}");
}

/// A DTMF event (RFC 4733 section 2.1: on the audio stream's SSRC) that arrives before any
/// audio does not make `telephone-event` the stream's codec: the track opens on the first
/// audio packet, with the audio codec.
#[test]
fn a_dtmf_packet_that_comes_first_does_not_set_the_tracks_codec() {
    const DTMF: u8 = 101;
    let transceivers = vec![
        transceiver(
            RtpCodecKind::Audio,
            "0",
            vec![
                codec("audio/opus", OPUS),
                codec("audio/telephone-event", DTMF),
            ],
        ),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
    ];
    let (opened, transceivers) = opened(
        transceivers,
        &[
            Arrival {
                ssrc: 5000,
                payload_type: DTMF,
                mid: Some("0"),
            },
            Arrival {
                ssrc: 5000,
                payload_type: OPUS,
                mid: Some("0"),
            },
        ],
    );
    assert_eq!(opened, vec![(0, 5000)]);
    let receiver = transceivers[0].receiver().as_ref().expect("a receiver");
    assert_eq!(
        receiver
            .track()
            .get_codec_by_ssrc(5000)
            .map(|codec| codec.mime_type.as_str()),
        Some("audio/opus")
    );
}

/// The receive codings (SSRC, RTX SSRC) of transceiver `index`'s receiver.
fn receive_codings(
    transceivers: &[RTCRtpTransceiverInternal],
    index: usize,
) -> Vec<(Option<u32>, Option<u32>)> {
    transceivers[index]
        .receiver()
        .as_ref()
        .map(|receiver| {
            receiver
                .get_coding_parameters()
                .iter()
                .map(|coding| (coding.ssrc, coding.rtx.as_ref().map(|rtx| rtx.ssrc)))
                .collect()
        })
        .unwrap_or_default()
}

/// RFC 7160 section 4.1 (an SSRC per clock rate) and RFC 8834 section 4.3 (every negotiated
/// format accepted at any time): the source of a single-stream section moves to a new SSRC,
/// and the receiver's track follows it there. It is the same track: no second announcement.
#[test]
fn a_new_ssrc_takes_over_the_stream_of_a_single_stream_receiver() {
    let transceivers = vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
    ];
    let (opened, transceivers) = opened(
        transceivers,
        &[
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP8,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xbbbb,
                payload_type: VP8,
                mid: Some("1"),
            },
        ],
    );
    assert_eq!(opened, vec![(1, 0xaaaa)], "one track, announced once");
    assert_eq!(
        receive_codings(&transceivers, 1),
        vec![(Some(0xbbbb), None)]
    );
}

/// RFC 4588 section 5.3: "Upon reception of original RTP packets with a new SSRC, the
/// receiver MUST perform the SSRC association again". An RTX stream from an SSRC nothing
/// declared is associated, by its payload type (its `apt`) and its section, with the one
/// original stream of the section; after the original moved to a new SSRC, the RTX stream
/// from another new SSRC is associated with the new original. An RTX packet before any
/// original is not a stream of its own.
#[test]
fn a_retransmission_stream_is_associated_again_after_the_original_moved() {
    let rtx = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: "video/rtx".to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: format!("apt={VP8}"),
            rtcp_feedback: vec![],
        },
        payload_type: 97,
    };
    let video = || {
        vec![
            transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
            transceiver(
                RtpCodecKind::Video,
                "1",
                vec![codec("video/VP8", VP8), rtx.clone()],
            ),
        ]
    };
    let (announced, transceivers) = opened(
        video(),
        &[Arrival {
            ssrc: 0xcccc,
            payload_type: 97,
            mid: Some("1"),
        }],
    );
    assert!(announced.is_empty(), "{announced:?}");
    assert_eq!(receive_codings(&transceivers, 1), vec![]);

    let (announced, transceivers) = opened(
        video(),
        &[
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP8,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xa0a0,
                payload_type: 97,
                mid: Some("1"),
            },
        ],
    );
    assert_eq!(announced, vec![(1, 0xaaaa)]);
    assert_eq!(
        receive_codings(&transceivers, 1),
        vec![(Some(0xaaaa), Some(0xa0a0))]
    );

    let (_, transceivers) = opened(
        video(),
        &[
            Arrival {
                ssrc: 0xaaaa,
                payload_type: VP8,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xa0a0,
                payload_type: 97,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xbbbb,
                payload_type: VP8,
                mid: Some("1"),
            },
            Arrival {
                ssrc: 0xb0b0,
                payload_type: 97,
                mid: Some("1"),
            },
        ],
    );
    assert_eq!(
        receive_codings(&transceivers, 1),
        vec![(Some(0xbbbb), Some(0xb0b0))],
        "the new RTX stream repairs the new original"
    );
}

/// The receiver of a track whose remote description declared the simulcast streams `ssrcs`
/// (RFC 5576 `a=ssrc-group:SIM`): one coding per stream.
fn declare_layers(transceiver: &mut RTCRtpTransceiverInternal, ssrcs: &[u32]) {
    let codings: Vec<RTCRtpCodingParameters> = ssrcs
        .iter()
        .map(|ssrc| RTCRtpCodingParameters {
            ssrc: Some(*ssrc),
            ..Default::default()
        })
        .collect();
    let receiver = transceiver.receiver_mut().as_mut().unwrap();
    receiver.set_coding_parameters(codings.clone());
    receiver.set_track(MediaStreamTrack::new(
        "stream".to_string(),
        "declared".to_string(),
        "label".to_string(),
        RtpCodecKind::Video,
        codings
            .into_iter()
            .map(|rtp_coding_parameters| RTCRtpEncodingParameters {
                rtp_coding_parameters,
                active: true,
                ..Default::default()
            })
            .collect(),
    ));
}

/// RFC 5576 section 4.2 (`a=ssrc-group:SIM`): the declared simulcast streams of a track are
/// received as its layers. Each stream's packets, without a MID, stay with the track's
/// receiver, and none takes over another's coding (RFC 7160 4.1's single-stream rule is for a
/// receiver of one stream).
#[test]
fn the_declared_streams_of_a_sim_group_are_layers_of_one_receiver() {
    let mut transceivers = vec![
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    declare_layers(&mut transceivers[0], &[0x5101, 0x5102, 0x5103]);
    let arrival = |ssrc: u32| Arrival {
        ssrc,
        payload_type: VP8,
        mid: None,
    };
    let (_, after) = opened(
        transceivers,
        &[
            arrival(0x5101),
            arrival(0x5102),
            arrival(0x5103),
            arrival(0x5102),
        ],
    );
    assert_eq!(
        receive_codings(&after, 0),
        vec![
            (Some(0x5101), None),
            (Some(0x5102), None),
            (Some(0x5103), None)
        ]
    );
    assert_eq!(receive_codings(&after, 1), vec![]);
}

/// RFC 9143 section 9.2: a packet's MID re-associates its SSRC with the m= section it names,
/// for one simulcast layer of a receiver too: the layer whose later packet names mid 2 moves
/// to that section's free receiver, and the other layers stay where they were.
#[test]
fn a_later_mid_moves_one_simulcast_layer_to_its_section() {
    let mut transceivers = vec![
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8)]),
        transceiver(RtpCodecKind::Video, "2", vec![codec("video/VP8", VP8)]),
    ];
    declare_layers(&mut transceivers[0], &[0x6101, 0x6102, 0x6103]);
    let arrival = |ssrc: u32, mid: &'static str| Arrival {
        ssrc,
        payload_type: VP8,
        mid: Some(mid),
    };
    let (_, after) = opened_in_order(
        transceivers,
        &[
            (arrival(0x6101, "1"), 10),
            (arrival(0x6102, "1"), 10),
            (arrival(0x6103, "1"), 10),
            (arrival(0x6102, "2"), 11),
        ],
    );
    assert_eq!(
        receive_codings(&after, 0),
        vec![(Some(0x6101), None), (Some(0x6103), None)],
        "the other layers stay"
    );
    assert_eq!(receive_codings(&after, 1), vec![(Some(0x6102), None)]);
}

/// RFC 4588 section 5.3, association by request: a step of [`requests_and_retransmissions`].
#[derive(Clone, Copy)]
enum Step {
    /// A VP8 packet of `ssrc` with sequence number `.1`.
    Media(u32, u16),
    /// An RTX packet (payload type [`RTX`]) of `ssrc` with sequence number `.1` carrying the
    /// original sequence number `.2`.
    Rtx(u32, u16, u16),
    /// A padding-only RTX packet (no original sequence number) of `ssrc`.
    RtxProbe(u32, u16),
    /// A Generic NACK asking `ssrc` for the sequence numbers given, written to the chain as the
    /// NACK generator or the application writes one.
    Nack(u32, &'static [u16]),
    /// The RTCP session reporting the SDES CNAME of `ssrc`.
    Cname(u32, &'static str),
    /// An RTCP BYE for `ssrc` (RFC 3550 6.6).
    Bye(u32),
    /// The RTCP session reporting that `ssrc` timed out (RFC 3550 6.3.5).
    TimedOut(u32),
    /// Time passes.
    After(Duration),
}

/// The RTX format of the video section of [`video_with_rtx`]: `apt` VP8.
const RTX: u8 = 97;

/// An audio section and a video section with VP8 and its RTX format, as a remote description
/// with neither `a=ssrc-group:FID` nor RIDs negotiates them.
fn video_with_rtx() -> Vec<RTCRtpTransceiverInternal> {
    let rtx = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: "video/rtx".to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: format!("apt={VP8}"),
            rtcp_feedback: vec![],
        },
        payload_type: RTX,
    };
    vec![
        transceiver(RtpCodecKind::Audio, "0", vec![codec("audio/opus", OPUS)]),
        transceiver(RtpCodecKind::Video, "1", vec![codec("video/VP8", VP8), rtx]),
    ]
}

/// The three simulcast streams of [`sim_section`].
const L1: u32 = 0x5101;
const L2: u32 = 0x5102;
const L3: u32 = 0x5103;

/// [`video_with_rtx`] whose video section declares the streams `L1`, `L2`, `L3` in an
/// `a=ssrc-group:SIM` and no retransmission stream for any of them.
fn sim_section() -> Vec<RTCRtpTransceiverInternal> {
    let mut transceivers = video_with_rtx();
    declare_layers(&mut transceivers[1], &[L1, L2, L3]);
    transceivers
}

/// Runs `steps` through a handler over `transceivers`. Returns the transceivers as the handler
/// left them and, for each [`Step::Nack`], the sequence numbers that left the handler for the
/// wire in a NACK to that SSRC (empty when no NACK left).
fn requests_and_retransmissions(
    mut transceivers: Vec<RTCRtpTransceiverInternal>,
    steps: &[Step],
) -> (Vec<RTCRtpTransceiverInternal>, Vec<(u32, Vec<u16>)>) {
    use rtcp::transport_feedbacks::transport_layer_nack::{
        TransportLayerNack, nack_pairs_from_sequence_numbers,
    };
    let media_engine = media_engine();
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let mut handler = InterceptorHandler::new(
        &mut ctx,
        &mut transceivers,
        &media_engine,
        &mut chain,
        &mut stats,
        None,
    );
    let mut now = Instant::now();
    let mut sent = vec![];
    let read = |handler: &mut InterceptorHandler<'_>, now: Instant, packet: Packet| {
        handler
            .handle_read(TaggedRTCMessageInternal {
                now,
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(packet)),
            })
            .expect("handle_read");
        while handler.poll_read().is_some() {}
    };
    let rtp = |ssrc: u32, payload_type: u8, sequence_number: u16, payload: Vec<u8>| {
        Packet::Rtp(rtp::Packet {
            header: rtp::Header {
                version: 2,
                payload_type,
                sequence_number,
                timestamp: 1000,
                ssrc,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        })
    };
    for step in steps {
        match step {
            Step::Media(ssrc, sequence_number) => read(
                &mut handler,
                now,
                rtp(*ssrc, VP8, *sequence_number, vec![1, 2, 3]),
            ),
            Step::Rtx(ssrc, sequence_number, osn) => {
                let mut payload = osn.to_be_bytes().to_vec();
                payload.extend_from_slice(&[1, 2, 3]);
                read(
                    &mut handler,
                    now,
                    rtp(*ssrc, RTX, *sequence_number, payload),
                );
            }
            Step::RtxProbe(ssrc, sequence_number) => {
                read(&mut handler, now, rtp(*ssrc, RTX, *sequence_number, vec![]))
            }
            // As the RTCP session reports an SDES CNAME it read.
            Step::Cname(ssrc, cname) => handler.process_session_event(
                now,
                &RtcpSessionEvent::RemoteCname {
                    ssrc: *ssrc,
                    cname: (*cname).to_owned(),
                },
            ),
            Step::Nack(ssrc, sequence_numbers) => {
                handler
                    .handle_write(TaggedRTCMessageInternal {
                        now,
                        transport: TransportContext::default(),
                        message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtcp(vec![
                            Box::new(TransportLayerNack {
                                sender_ssrc: 1,
                                media_ssrc: *ssrc,
                                nacks: nack_pairs_from_sequence_numbers(sequence_numbers),
                            }),
                        ]))),
                    })
                    .expect("handle_write");
                let mut asked = vec![];
                while let Some(out) = handler.poll_write() {
                    if let RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtcp(packets))) =
                        out.message
                    {
                        for packet in &packets {
                            if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>()
                            {
                                assert_eq!(nack.media_ssrc, *ssrc);
                                asked.extend(nack.nacks.iter().flat_map(|pair| pair.packet_list()));
                            }
                        }
                    }
                }
                sent.push((*ssrc, asked));
            }
            Step::Bye(ssrc) => read(
                &mut handler,
                now,
                Packet::Rtcp(vec![Box::new(Goodbye {
                    sources: vec![*ssrc],
                    reason: Bytes::new(),
                })]),
            ),
            Step::TimedOut(ssrc) => handler
                .process_session_event(now, &RtcpSessionEvent::SourceTimedOut { ssrc: *ssrc }),
            Step::After(duration) => now += *duration,
        }
    }
    (transceivers, sent)
}

/// RFC 4588 section 5.3 (RFC4588-5.3-1), and RFC 5576 section 5 (RFC5576-5-6) for a section
/// whose description declares several streams (`a=ssrc-group:SIM`) and no retransmission
/// stream: an RTX stream from an SSRC nothing declares is associated with the original stream
/// whose outstanding request its original sequence number answers ("Upon reception of a
/// retransmission packet whose original sequence number has been previously requested, the
/// receiver can derive that the SSRC of the retransmission packet is associated to the sender
/// SSRC from which the packet was requested"), and its packets are then that stream's.
#[test]
fn a_retransmission_stream_is_associated_with_the_stream_whose_request_it_answers() {
    let originals = [
        Step::Media(L1, 100),
        Step::Media(L2, 500),
        Step::Media(L3, 900),
    ];

    // Precondition: without a request, the RTX stream is not associated (several originals,
    // no `apt` shortcut), and the streams are the declared ones.
    let (after, _) = requests_and_retransmissions(
        sim_section(),
        &[
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Media(L3, 900),
            Step::Rtx(0x7102, 1, 501),
        ],
    );
    assert_eq!(
        receive_codings(&after, 1),
        vec![(Some(L1), None), (Some(L2), None), (Some(L3), None)]
    );

    let (after, sent) = requests_and_retransmissions(
        sim_section(),
        &[
            originals.to_vec(),
            vec![Step::Nack(L2, &[501, 502]), Step::Rtx(0x7102, 1, 501)],
        ]
        .concat(),
    );
    assert_eq!(
        sent,
        vec![(L2, vec![501, 502])],
        "the request left as written"
    );
    assert_eq!(
        receive_codings(&after, 1),
        vec![(Some(L1), None), (Some(L2), Some(0x7102)), (Some(L3), None)]
    );

    // Each RTX stream goes with the stream it answered, whatever order they come in.
    let (after, _) = requests_and_retransmissions(
        sim_section(),
        &[
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Media(L3, 900),
            Step::Nack(L3, &[901]),
            Step::Nack(L1, &[101]),
            Step::Rtx(0x7101, 1, 101),
            Step::Rtx(0x7103, 1, 901),
        ],
    );
    assert_eq!(
        receive_codings(&after, 1),
        vec![
            (Some(L1), Some(0x7101)),
            (Some(L2), None),
            (Some(L3), Some(0x7103))
        ]
    );
}

/// RFC 4588 section 5.3: the association is derived only from a retransmission that answers
/// an outstanding request of one stream; nothing is associated on a guess. Not associated: an
/// original sequence number no stream asked for; one whose request was answered by the
/// original packet coming late; one whose request lapsed; a padding-only probe (no original
/// sequence number); an RTX stream whose CNAME is not the asked stream's ("look for two
/// streams that have the same CNAME"); and a number two streams have outstanding (which this
/// endpoint's own requests never produce, see the next test: the state is set up directly).
#[test]
fn a_retransmission_that_answers_no_one_request_is_not_associated() {
    let none = vec![(Some(L1), None), (Some(L2), None), (Some(L3), None)];
    let cases: Vec<(&str, Vec<Step>)> = vec![
        (
            "no stream asked for it",
            vec![Step::Nack(L2, &[501]), Step::Rtx(0x7102, 1, 777)],
        ),
        (
            "the original came late",
            vec![
                Step::Nack(L2, &[501]),
                Step::Media(L2, 501),
                Step::Rtx(0x7102, 1, 501),
            ],
        ),
        (
            "the request lapsed",
            vec![
                Step::Nack(L2, &[501]),
                Step::After(RTX_REQUEST_LIFETIME),
                Step::Rtx(0x7102, 1, 501),
            ],
        ),
        (
            "a probe",
            vec![Step::Nack(L2, &[501]), Step::RtxProbe(0x7102, 1)],
        ),
        (
            "another CNAME",
            vec![
                Step::Cname(L2, "alice"),
                Step::Cname(0x7102, "mallory"),
                Step::Nack(L2, &[501]),
                Step::Rtx(0x7102, 1, 501),
            ],
        ),
    ];
    for (case, steps) in cases {
        let mut all = vec![
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Media(L3, 900),
        ];
        all.extend(steps);
        let (after, sent) = requests_and_retransmissions(sim_section(), &all);
        // Precondition: the request did leave, so it was outstanding.
        assert_eq!(sent, vec![(L2, vec![501])], "{case}");
        assert_eq!(receive_codings(&after, 1), none, "{case}");
    }

    // The same CNAME on both does not stand in the way.
    let (after, _) = requests_and_retransmissions(
        sim_section(),
        &[
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Media(L3, 900),
            Step::Cname(L2, "alice"),
            Step::Cname(0x7102, "alice"),
            Step::Nack(L2, &[501]),
            Step::Rtx(0x7102, 1, 501),
        ],
    );
    assert_eq!(receive_codings(&after, 1)[1], (Some(L2), Some(0x7102)));

    // Two streams with the number outstanding: neither is chosen.
    let mut transceivers = sim_section();
    let media_engine = media_engine();
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let now = Instant::now();
    {
        let mut handler = InterceptorHandler::new(
            &mut ctx,
            &mut transceivers,
            &media_engine,
            &mut chain,
            &mut stats,
            None,
        );
        for (ssrc, sequence_number) in [(L1, 100), (L2, 500), (L3, 900)] {
            handler
                .handle_read(TaggedRTCMessageInternal {
                    now,
                    transport: TransportContext::default(),
                    message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(
                        rtp::Packet {
                            header: rtp::Header {
                                version: 2,
                                payload_type: VP8,
                                sequence_number,
                                timestamp: 1000,
                                ssrc,
                                ..Default::default()
                            },
                            payload: Bytes::from_static(&[1, 2, 3]),
                        },
                    ))),
                })
                .expect("handle_read");
            while handler.poll_read().is_some() {}
        }
    }
    for ssrc in [L1, L3] {
        ctx.cold_mut()
            .rtx_requests
            .entry(ssrc)
            .or_default()
            .insert(1234, now);
    }
    let mut handler = InterceptorHandler::new(
        &mut ctx,
        &mut transceivers,
        &media_engine,
        &mut chain,
        &mut stats,
        None,
    );
    handler
        .handle_read(TaggedRTCMessageInternal {
            now,
            transport: TransportContext::default(),
            message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtp(rtp::Packet {
                header: rtp::Header {
                    version: 2,
                    payload_type: RTX,
                    sequence_number: 1,
                    timestamp: 1000,
                    ssrc: 0x7100,
                    ..Default::default()
                },
                payload: Bytes::from_static(&[0x04, 0xd2, 1, 2, 3]),
            }))),
        })
        .expect("handle_read");
    while handler.poll_read().is_some() {}
    assert_eq!(receive_codings(&transceivers, 1), none, "ambiguous");
}

/// RFC 4588 section 5.3 (RFC4588-5.3-2): "in order to avoid ambiguity in the unicast case, the
/// receiver MUST NOT have two outstanding requests for the same packet sequence number in two
/// different original streams before the association is resolved." A request for a number
/// another stream awaiting association has outstanding is held back; the rest of the NACK
/// goes, and a NACK left with nothing does not. The held request goes once the other is
/// answered, lapsed, or resolved.
#[test]
fn no_two_streams_awaiting_association_have_one_sequence_number_outstanding() {
    let originals = || {
        vec![
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Media(L3, 900),
        ]
    };
    let run = |steps: Vec<Step>| {
        let mut all = originals();
        all.extend(steps);
        requests_and_retransmissions(sim_section(), &all).1
    };

    assert_eq!(
        run(vec![
            Step::Nack(L1, &[501]),
            Step::Nack(L2, &[501, 502]),
            Step::Nack(L3, &[501]),
        ]),
        vec![(L1, vec![501]), (L2, vec![502]), (L3, vec![])],
        "only the first stream's request for 501 goes"
    );
    assert_eq!(
        run(vec![
            Step::Nack(L1, &[501]),
            Step::Media(L1, 501),
            Step::Nack(L2, &[501]),
        ]),
        vec![(L1, vec![501]), (L2, vec![501])],
        "answered by the original"
    );
    assert_eq!(
        run(vec![
            Step::Nack(L1, &[501]),
            Step::Nack(L2, &[501]),
            Step::After(RTX_REQUEST_LIFETIME),
            Step::Nack(L2, &[501]),
        ]),
        vec![(L1, vec![501]), (L2, vec![]), (L2, vec![501])],
        "lapsed"
    );
    assert_eq!(
        run(vec![
            Step::Nack(L1, &[501]),
            Step::Nack(L1, &[102]),
            Step::Rtx(0x7101, 1, 102),
            Step::Nack(L2, &[501]),
        ]),
        vec![(L1, vec![501]), (L1, vec![102]), (L2, vec![501])],
        "the first stream's association resolved"
    );
}

/// The outstanding requests are bounded (`MAX_RTX_REQUESTS`), so what no longer needs
/// remembering has to go: a stream that stops awaiting association by request because a later
/// description declares its retransmission stream (`a=ssrc-group:FID`) takes its outstanding
/// requests with it, and the requests of a stream still awaiting association go out.
#[test]
fn requests_of_a_stream_that_no_longer_awaits_association_do_not_fill_the_bound() {
    use rtcp::transport_feedbacks::transport_layer_nack::{
        TransportLayerNack, nack_pairs_from_sequence_numbers,
    };
    let mut transceivers = sim_section();
    let media_engine = media_engine();
    let mut stats = RTCStatsAccumulator::new();
    let mut ctx = InterceptorHandlerContext {
        is_dtls_handshake_complete: true,
        ..Default::default()
    };
    let mut chain = Registry::new().build();
    let now = Instant::now();
    // The sequence numbers of a NACK to `ssrc` that left the handler.
    let nack = |handler: &mut InterceptorHandler<'_>, ssrc: u32, sequence_numbers: &[u16]| {
        handler
            .handle_write(TaggedRTCMessageInternal {
                now,
                transport: TransportContext::default(),
                message: RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtcp(vec![Box::new(
                    TransportLayerNack {
                        sender_ssrc: 1,
                        media_ssrc: ssrc,
                        nacks: nack_pairs_from_sequence_numbers(sequence_numbers),
                    },
                )]))),
            })
            .expect("handle_write");
        let mut asked = vec![];
        while let Some(out) = handler.poll_write() {
            if let RTCMessageInternal::Rtp(RTPMessage::Packet(Packet::Rtcp(packets))) = out.message
            {
                for packet in &packets {
                    if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                        asked.extend(nack.nacks.iter().flat_map(|pair| pair.packet_list()));
                    }
                }
            }
        }
        asked
    };
    let fill: Vec<u16> = (0..MAX_RTX_REQUESTS as u16).collect();
    {
        let mut handler = InterceptorHandler::new(
            &mut ctx,
            &mut transceivers,
            &media_engine,
            &mut chain,
            &mut stats,
            None,
        );
        assert_eq!(nack(&mut handler, L1, &fill).len(), MAX_RTX_REQUESTS);
        assert_eq!(
            nack(&mut handler, L2, &[60_000]),
            Vec::<u16>::new(),
            "precondition: the bound is reached"
        );
    }
    assert_eq!(
        ctx.cold.as_ref().unwrap().rtx_requests[&L1].len(),
        MAX_RTX_REQUESTS
    );

    // A renegotiation declares L1's retransmission stream.
    let receiver = transceivers[1].receiver_mut().as_mut().unwrap();
    let mut codings = receiver.get_coding_parameters().to_vec();
    assert_eq!(codings[0].ssrc, Some(L1));
    codings[0].rtx = Some(RTCRtpRtxParameters { ssrc: 0x7101 });
    receiver.set_coding_parameters(codings);

    {
        let mut handler = InterceptorHandler::new(
            &mut ctx,
            &mut transceivers,
            &media_engine,
            &mut chain,
            &mut stats,
            None,
        );
        assert_eq!(
            nack(&mut handler, L2, &[60_000]),
            vec![60_000],
            "L2 still awaits association and its request goes"
        );
    }
    assert!(
        !ctx.cold
            .as_ref()
            .is_some_and(|c| c.rtx_requests.contains_key(&L1)),
        "L1's requests are forgotten"
    );
}

/// The hold is for streams awaiting association by request only. Where the description
/// declares each stream's retransmission stream (`a=ssrc-group:FID`, as browsers write it),
/// or the receiver has one stream (associated by `apt`), every request goes as written.
#[test]
fn requests_of_streams_with_a_declared_retransmission_stream_go_as_written() {
    let mut transceivers = video_with_rtx();
    declare_layers(&mut transceivers[1], &[L1, L2]);
    let receiver = transceivers[1].receiver_mut().as_mut().unwrap();
    let mut codings = receiver.get_coding_parameters().to_vec();
    for (coding, rtx) in codings.iter_mut().zip([0x7101, 0x7102]) {
        coding.rtx = Some(RTCRtpRtxParameters { ssrc: rtx });
    }
    receiver.set_coding_parameters(codings);
    let (_, sent) = requests_and_retransmissions(
        transceivers,
        &[
            Step::Media(L1, 100),
            Step::Media(L2, 500),
            Step::Nack(L1, &[501]),
            Step::Nack(L2, &[501]),
        ],
    );
    assert_eq!(sent, vec![(L1, vec![501]), (L2, vec![501])]);

    let (after, sent) = requests_and_retransmissions(
        video_with_rtx(),
        &[
            Step::Media(0xaaaa, 500),
            Step::Nack(0xaaaa, &[501]),
            Step::Nack(0xaaaa, &[501]),
            Step::Rtx(0xa0a0, 1, 501),
        ],
    );
    assert_eq!(sent, vec![(0xaaaa, vec![501]), (0xaaaa, vec![501])]);
    assert_eq!(
        receive_codings(&after, 1),
        vec![(Some(0xaaaa), Some(0xa0a0))]
    );
}

/// A media SSRC no description declares, in [`sim_section`] after `before`: the receive codings
/// of the video section the handler leaves.
fn after_new_media_source(before: &[Step]) -> Vec<(Option<u32>, Option<u32>)> {
    let mut steps = vec![
        Step::Media(L1, 100),
        Step::Media(L2, 500),
        Step::Media(L3, 900),
    ];
    steps.extend_from_slice(before);
    steps.push(Step::Media(0x5104, 7000));
    let (after, _) = requests_and_retransmissions(sim_section(), &steps);
    receive_codings(&after, 1)
}

const UNCHANGED: [(Option<u32>, Option<u32>); 3] =
    [(Some(L1), None), (Some(L2), None), (Some(L3), None)];

/// RFC 5576 section 5 (RFC5576-5-6): "If only a single source with a given CNAME has collided,
/// the other RTP session members can infer a correspondence between the source's old and new
/// SSRC IDs without requiring an updated session description." In a section that declares
/// several sources (`a=ssrc-group:SIM`), an undeclared media SSRC takes the place of the one
/// declared source that left: by an RTCP BYE (RFC 3550 8.2 sends one for the old SSRC of a
/// collision) or by the RTCP session's member timeout (RFC 3550 6.3.5). Its packets are then
/// that source's, and a later one changes nothing.
#[test]
fn a_new_source_takes_the_place_of_the_one_declared_source_that_left() {
    let replaced = vec![(Some(L1), None), (Some(0x5104), None), (Some(L3), None)];
    assert_eq!(after_new_media_source(&[Step::Bye(L2)]), replaced, "BYE");
    assert_eq!(
        after_new_media_source(&[Step::TimedOut(L2)]),
        replaced,
        "timeout"
    );
    // Where CNAMEs are known, those of the source that left and the new one agree.
    assert_eq!(
        after_new_media_source(&[
            Step::Cname(L2, "alice"),
            Step::Bye(L2),
            Step::Cname(0x5104, "alice"),
        ]),
        replaced,
        "same CNAME"
    );
    // "a single source with a given CNAME": of two that left, the one with the new source's.
    assert_eq!(
        after_new_media_source(&[
            Step::Cname(L1, "bob"),
            Step::Cname(L2, "alice"),
            Step::Bye(L1),
            Step::Bye(L2),
            Step::Cname(0x5104, "alice"),
        ]),
        vec![(Some(L1), None), (Some(0x5104), None), (Some(L3), None)],
        "the one with the given CNAME"
    );
}

/// RFC 5576 section 5: "However, if more than one source collides at once, or if sources are
/// leaving and re-joining, this inference is not possible." Nothing is replaced, and the
/// packet is dropped: when no declared source left; when two did (with no CNAME telling them
/// apart); when the one that left came back; when the one that left has another CNAME than
/// the new source. Each case is the positive one of the test above with one condition
/// broken, which that test shows replaces.
#[test]
fn a_new_source_replaces_nothing_unless_exactly_one_declared_source_left() {
    // Preconditions: the new source's packet is media of the section, which one BYE, or one
    // with the same CNAME, would let replace.
    let replaced = vec![(Some(L1), None), (Some(0x5104), None), (Some(L3), None)];
    assert_eq!(after_new_media_source(&[Step::Bye(L2)]), replaced);
    assert_eq!(
        after_new_media_source(&[
            Step::Cname(L2, "alice"),
            Step::Bye(L2),
            Step::Cname(0x5104, "alice"),
        ]),
        replaced
    );

    assert_eq!(after_new_media_source(&[]), UNCHANGED, "none left");
    assert_eq!(
        after_new_media_source(&[Step::Bye(L1), Step::Bye(L2)]),
        UNCHANGED,
        "two left"
    );
    assert_eq!(
        after_new_media_source(&[Step::Bye(L1), Step::TimedOut(L2)]),
        UNCHANGED,
        "two left, one by timeout"
    );
    assert_eq!(
        after_new_media_source(&[Step::Bye(L2), Step::Media(L2, 501)]),
        UNCHANGED,
        "left and came back"
    );
    assert_eq!(
        after_new_media_source(&[
            Step::Cname(L2, "alice"),
            Step::Bye(L2),
            Step::Cname(0x5104, "mallory"),
        ]),
        UNCHANGED,
        "another CNAME"
    );
}
