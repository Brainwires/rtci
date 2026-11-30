//! The `a=fmtp` parameters of a generated description are this endpoint's own, not the ones
//! the peer stated (RFC 3264 section 6.1), by each codec's offer/answer rules: Opus (RFC 7587
//! section 7.1, declarative), H.264 (RFC 6184 section 8.2.2: profile and packetization mode
//! symmetric, level per `level-asymmetry-allowed`), AV1 (AV1 RTP section 7.2.3) and VP9
//! (RFC 9628 section 6). A format whose configuration this endpoint does not have is removed,
//! not negotiated by its name alone.

mod jsep_common;

use std::time::Instant;

use jsep_common::{SESSION, TRANSPORT, TestResult, crlf, default_peer, media_sections, port_of};
use rtci::peer_connection::RTCPeerConnection;
use rtci::peer_connection::sdp::RTCSessionDescription;

fn offer(media: &str, formats: &str, lines: &str) -> String {
    crlf(&format!(
        "{SESSION}a=group:BUNDLE 0
m={media} 9 UDP/TLS/RTP/SAVPF {formats}
{TRANSPORT}a=mid:0
a=sendrecv
{lines}"
    ))
}

fn answer(pc: &mut RTCPeerConnection, offer: String) -> Result<String, Box<dyn std::error::Error>> {
    pc.set_remote_description(Instant::now(), RTCSessionDescription::offer(offer)?)?;
    let answer = pc.create_answer(None)?;
    pc.set_local_description(Instant::now(), answer.clone())?;
    Ok(answer.sdp)
}

/// The fmtp parameters of payload type `pt` in `sdp`, sorted.
fn fmtp(sdp: &str, pt: &str) -> Vec<String> {
    let mut parameters: Vec<String> = sdp
        .lines()
        .find_map(|l| l.strip_prefix(&format!("a=fmtp:{pt} ")))
        .map(|line| line.split(';').map(|p| p.trim().to_owned()).collect())
        .unwrap_or_default();
    parameters.sort();
    parameters
}

#[test]
fn an_opus_answer_states_this_endpoints_parameters() -> TestResult {
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "audio",
            "111",
            "a=rtpmap:111 opus/48000/2\na=fmtp:111 minptime=20;useinbandfec=0;stereo=1;maxaveragebitrate=64000\n",
        ),
    )?;
    assert_eq!(
        fmtp(&sdp, "111"),
        vec!["minptime=10", "useinbandfec=1"],
        "{sdp}"
    );

    // And so does its next offer: the peer's parameters are not this endpoint's.
    let offer = pc.create_offer(None)?;
    assert_eq!(
        fmtp(&offer.sdp, "111"),
        vec!["minptime=10", "useinbandfec=1"],
        "{}",
        offer.sdp
    );
    Ok(())
}

#[test]
fn an_h264_answer_keeps_the_profile_and_states_the_level_the_rfc_allows() -> TestResult {
    // Both sides allow level asymmetry: this endpoint's own level (3.1), not the offered 5.2.
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "100",
            "a=rtpmap:100 H264/90000\na=fmtp:100 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e034;max-fs=9999\n",
        ),
    )?;
    assert_eq!(
        fmtp(&sdp, "100"),
        vec![
            "level-asymmetry-allowed=1",
            "packetization-mode=1",
            "profile-level-id=42e01f"
        ],
        "{sdp}"
    );

    // The offer does not allow it: the answered level is not above the offered one (1.3).
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "100",
            "a=rtpmap:100 H264/90000\na=fmtp:100 packetization-mode=1;profile-level-id=42e00d\n",
        ),
    )?;
    assert!(
        fmtp(&sdp, "100").contains(&"profile-level-id=42e00d".to_owned()),
        "{sdp}"
    );

    // Nor is a lower level of this endpoint raised to the offered one.
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "100",
            "a=rtpmap:100 H264/90000\na=fmtp:100 packetization-mode=1;profile-level-id=42e034\n",
        ),
    )?;
    assert!(
        fmtp(&sdp, "100").contains(&"profile-level-id=42e01f".to_owned()),
        "{sdp}"
    );
    Ok(())
}

/// RFC 6184 section 8.1: Level 1b "is a level higher than Level 1.0 but lower than Level
/// 1.1", "indicated by level_idc equal to 11 (i.e., same as Level 1.1) and
/// constraint_set3_flag equal to 1" for Baseline, Main and Extended, "by level_idc equal to 9"
/// for other profiles; "offerers and answerers must check the value of bit 4
/// (constraint_set3_flag)". Without level asymmetry the answer's level is the lower one:
/// - an offer at Baseline 1.1 (`42e00b`) to an endpoint at 1b is answered at 1b, with the
///   flag set (`42f00b`, as the section 8.2.2 example answers `42A00B` with `42B00B`), not
///   at the offer's 1.1;
/// - an offer at Baseline 1b (`42f00b`) to an endpoint at 1.1 is answered at 1b;
/// - an offer at High 1b (`640009`) to an endpoint at High 1.0 (`64000a`) is answered at 1.0,
///   level_idc 9 being above 10 in level order.
#[test]
fn level_1b_is_ordered_and_answered_as_the_profile_signals_it() -> TestResult {
    for (registered, offered, answered) in [
        ("42f00b", "42e00b", "42f00b"),
        ("42e00b", "42f00b", "42f00b"),
        ("64000a", "640009", "64000a"),
    ] {
        let mut pc = h264_peer(&format!(
            "packetization-mode=1;profile-level-id={registered}"
        ))?;
        let sdp = answer(
            &mut pc,
            offer_with_h264(&format!("packetization-mode=1;profile-level-id={offered}")),
        )?;
        assert!(
            fmtp(&sdp, "100").contains(&format!("profile-level-id={answered}")),
            "{registered} answering {offered}: {sdp}"
        );
    }
    Ok(())
}

/// RFC 6184 section 8.2.2: "the answerer MUST either maintain all configuration parameters or
/// remove the media format (payload type) completely". A profile this endpoint did not
/// register (Extended, 58) is not negotiated because its name is H264.
#[test]
fn a_format_whose_configuration_is_not_supported_is_removed() -> TestResult {
    let h264 = "a=rtpmap:100 H264/90000\na=fmtp:100 packetization-mode=1;profile-level-id=58001f\na=rtpmap:101 rtx/90000\na=fmtp:101 apt=100\n";

    // The only format: the section is rejected.
    let mut pc = default_peer()?;
    let sdp = answer(&mut pc, offer("video", "100 101", h264))?;
    assert_eq!(port_of(&media_sections(&sdp)[0]), 0, "{sdp}");

    // With VP8 beside it: VP8 is answered, the H.264 format and its RTX are not.
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "100 101 96",
            &format!("{h264}a=rtpmap:96 VP8/90000\n"),
        ),
    )?;
    let section = &media_sections(&sdp)[0];
    // VP8 first; the formats the offer lacked may follow (RFC 9429 section 5.3.1), but not
    // the offered H.264 format with its unsupported profile, nor its RTX.
    assert!(
        section[0].starts_with("m=video 9 UDP/TLS/RTP/SAVPF 96"),
        "{sdp}"
    );
    assert!(
        !section.iter().any(|l| l.starts_with("a=rtpmap:100 ")
            || l.starts_with("a=rtpmap:101 ")
            || l.contains("profile-level-id=58")),
        "{sdp}"
    );
    Ok(())
}

#[test]
fn av1_and_vp9_answers_state_this_endpoints_parameters() -> TestResult {
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "45 98",
            "a=rtpmap:45 AV1/90000\na=fmtp:45 level-idx=8;profile=0;tier=1\na=rtpmap:98 VP9/90000\na=fmtp:98 profile-id=0;max-fs=3600\n",
        ),
    )?;
    assert_eq!(fmtp(&sdp, "45"), vec!["profile=0"], "{sdp}");
    // The offer's `max-fs` is the offerer's receiver limit, not this endpoint's; the
    // default VP9 formats state none of their own (`set_vp9_receiver_limits`).
    assert_eq!(fmtp(&sdp, "98"), vec!["profile-id=0"], "{sdp}");
    Ok(())
}

/// A peer whose only video format is the H.264 format `fmtp` registers.
fn h264_peer(fmtp: &str) -> Result<RTCPeerConnection, Box<dyn std::error::Error>> {
    use rtci::peer_connection::RTCPeerConnectionBuilder;
    use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MediaEngine};
    use rtci::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 102,
        },
        RtpCodecKind::Video,
    )?;
    let mut pc = RTCPeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .build(Instant::now())?;
    pc.add_transceiver_from_kind(RtpCodecKind::Video, None)?;
    Ok(pc)
}

/// RFC 7742 section 6.2: "Implementations MUST include this parameter [profile-level-id]
/// within SDP". An H.264 format the application registers without fmtp parameters is the
/// RFC 6184 section 8.1 default (Baseline, Level 1), and the offer states it explicitly.
#[test]
fn an_h264_format_registered_without_profile_level_id_is_offered_with_its_default() -> TestResult {
    let mut pc = h264_peer("")?;
    let offer = pc.create_offer(None)?;
    assert_eq!(
        fmtp(&offer.sdp, "102"),
        vec!["profile-level-id=42000a"],
        "{}",
        offer.sdp
    );
    Ok(())
}

/// RFC 7742 section 6.2: parameter sets travel in-band, "WebRTC implementations MUST NOT
/// include this parameter [sprop-parameter-sets] in the SDP they generate": not from a format
/// the application registered with it, nor in an answer to an offer that has it.
#[test]
fn sprop_parameter_sets_is_never_written() -> TestResult {
    let mut pc = h264_peer(
        "packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets=Z0IACpZTBYmI,aMljiA==",
    )?;
    let offer = pc.create_offer(None)?;
    assert_eq!(
        fmtp(&offer.sdp, "102"),
        vec!["packetization-mode=1", "profile-level-id=42e01f"],
        "{}",
        offer.sdp
    );

    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer_with_h264(
            "packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets=Z0IACpZTBYmI,aMljiA==",
        ),
    )?;
    let parameters = fmtp(&sdp, "100");
    assert!(
        parameters.contains(&"profile-level-id=42e01f".to_owned()),
        "{sdp}"
    );
    assert!(!sdp.contains("sprop-parameter-sets"), "{sdp}");
    Ok(())
}

/// RFC 6184 section 8.2.2: "If the offer includes in-band-parameter-sets equal to 1, the
/// answerer MUST NOT include sprop-parameter-sets or sprop-level-parameter-sets in the answer".
/// The application registered level parameter sets: an answer to an offer without the
/// parameter states them, one to an offer with it does not.
#[test]
fn an_offer_asking_for_in_band_parameter_sets_is_answered_without_any() -> TestResult {
    let level_sets = "sprop-level-parameter-sets=42e016:Z0LgFg==";
    let registered = format!("packetization-mode=1;profile-level-id=42e01f;{level_sets}");
    let answered = |offered: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut pc = h264_peer(&registered)?;
        let sdp = answer(&mut pc, offer_with_h264(offered))?;
        Ok(fmtp(&sdp, "100"))
    };
    let plain = answered("packetization-mode=1;profile-level-id=42e01f")?;
    assert!(plain.contains(&level_sets.to_owned()), "{plain:?}");
    let in_band =
        answered("packetization-mode=1;profile-level-id=42e01f;in-band-parameter-sets=1")?;
    assert!(
        in_band.iter().all(|p| !p.starts_with("sprop-")),
        "{in_band:?}"
    );
    assert!(
        in_band.contains(&"profile-level-id=42e01f".to_owned()),
        "{in_band:?}"
    );
    Ok(())
}

fn offer_with_h264(fmtp: &str) -> String {
    let fmtp = if fmtp.is_empty() {
        String::new()
    } else {
        format!("a=fmtp:100 {fmtp}\n")
    };
    offer("video", "100", &format!("a=rtpmap:100 H264/90000\n{fmtp}"))
}

/// RFC 7742 section 6.2: `profile-level-id` is interpreted when received. An offer without
/// it is RFC 6184 section 8.1's Baseline at Level 1 in single NAL mode; the answer keeps the
/// profile and answers no higher level than that (this endpoint's own is 3.1), stating it.
#[test]
fn an_h264_offer_without_profile_level_id_is_answered_at_level_1() -> TestResult {
    let mut pc = default_peer()?;
    let sdp = answer(&mut pc, offer_with_h264(""))?;
    let parameters = fmtp(&sdp, "100");
    assert!(
        parameters.contains(&"profile-level-id=42000a".to_owned()),
        "{sdp}"
    );
    assert!(
        parameters.contains(&"packetization-mode=0".to_owned()),
        "{sdp}"
    );
    Ok(())
}

/// RFC 6184 section 8.2.2: "To enable the offerer and answerer to inform each other about
/// their capabilities for de-interleaving buffering in receiving streams, both parties are
/// RECOMMENDED to include deint-buf-cap." An interleaved format (`packetization-mode=2`) the
/// application registers is offered and answered with this endpoint's buffer in bytes
/// (`MAX_DEINTERLEAVING_BYTES`, 32 MiB); a value the application gives is kept; formats of
/// the other modes get none.
#[test]
fn an_interleaved_h264_format_states_the_deinterleaving_buffer_capability() -> TestResult {
    let cap = format!(
        "deint-buf-cap={}",
        rtci::rtp::codec::h264::MAX_DEINTERLEAVING_BYTES
    );
    let mut pc = h264_peer("packetization-mode=2;profile-level-id=42e01f")?;
    let offer = pc.create_offer(None)?;
    assert_eq!(
        fmtp(&offer.sdp, "102"),
        vec![
            cap.clone(),
            "packetization-mode=2".to_owned(),
            "profile-level-id=42e01f".to_owned()
        ],
        "{}",
        offer.sdp
    );

    let mut pc = h264_peer("packetization-mode=2;profile-level-id=42e01f")?;
    let sdp = answer(
        &mut pc,
        offer_with_h264(
            "packetization-mode=2;profile-level-id=42e01f;sprop-deint-buf-req=64000;\
             sprop-interleaving-depth=45;deint-buf-cap=128000",
        ),
    )?;
    let parameters = fmtp(&sdp, "100");
    assert!(parameters.contains(&cap), "{sdp}");
    assert!(
        parameters.contains(&"packetization-mode=2".to_owned()),
        "{sdp}"
    );

    let mut pc = h264_peer("packetization-mode=2;profile-level-id=42e01f;deint-buf-cap=1000")?;
    let offer = pc.create_offer(None)?;
    assert!(
        fmtp(&offer.sdp, "102").contains(&"deint-buf-cap=1000".to_owned()),
        "{}",
        offer.sdp
    );
    assert!(!offer.sdp.contains(&cap), "{}", offer.sdp);

    let mut pc = h264_peer("packetization-mode=1;profile-level-id=42e01f")?;
    let offer = pc.create_offer(None)?;
    assert!(!offer.sdp.contains("deint-buf-cap"), "{}", offer.sdp);
    Ok(())
}

/// RFC 7798 section 7.2.2: with decoding order numbers in play (`sprop-max-don-diff` above
/// 0) "both parties are RECOMMENDED to include depack-buf-cap". An answer to an H.265 offer
/// that announces reordering states this endpoint's de-packetization buffer in bytes
/// (`MAX_DEPACKETIZATION_BYTES`, 32 MiB: absent, the offerer would take 4294967295); an
/// answer to one without it, and this endpoint's default offer, carry none.
#[test]
fn an_h265_answer_to_a_reordering_stream_states_the_depacketization_buffer() -> TestResult {
    let cap = format!(
        "depack-buf-cap={}",
        rtci::rtp::codec::h265::MAX_DEPACKETIZATION_BYTES
    );
    let h265 = |extra: &str| {
        offer(
            "video",
            "110",
            &format!(
                "a=rtpmap:110 H265/90000\n\
                 a=fmtp:110 level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST{extra}\n"
            ),
        )
    };
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        h265(";sprop-max-don-diff=2;sprop-depack-buf-nalus=4;sprop-depack-buf-bytes=40000"),
    )?;
    assert!(fmtp(&sdp, "110").contains(&cap), "{sdp}");

    let mut pc = default_peer()?;
    let sdp = answer(&mut pc, h265(""))?;
    assert!(!fmtp(&sdp, "110").is_empty(), "H.265 answered: {sdp}");
    assert!(!sdp.contains("depack-buf-cap"), "{sdp}");

    let mut pc = default_peer()?;
    pc.add_transceiver_from_kind(rtci::rtp_transceiver::rtp_sender::RtpCodecKind::Video, None)?;
    let offer = pc.create_offer(None)?;
    assert!(!offer.sdp.contains("depack-buf-cap"), "{}", offer.sdp);
    Ok(())
}

/// A peer whose only video format is `mime_type` with `fmtp` (payload type 102), with one
/// video transceiver of `direction` (none for `None`: an answerer whose transceiver the offer
/// creates).
fn peer_with(
    mime_type: &str,
    fmtp: &str,
    direction: Option<rtci::rtp_transceiver::RTCRtpTransceiverDirection>,
) -> Result<RTCPeerConnection, Box<dyn std::error::Error>> {
    use rtci::peer_connection::RTCPeerConnectionBuilder;
    use rtci::peer_connection::configuration::media_engine::MediaEngine;
    use rtci::rtp_transceiver::RTCRtpTransceiverInit;
    use rtci::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: mime_type.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 102,
        },
        RtpCodecKind::Video,
    )?;
    let mut pc = RTCPeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .build(Instant::now())?;
    if let Some(direction) = direction {
        pc.add_transceiver_from_kind(
            RtpCodecKind::Video,
            Some(RTCRtpTransceiverInit::with_direction(direction)),
        )?;
    }
    Ok(pc)
}

/// The fmtp parameters of payload type 102 in the offer of a peer whose format is
/// `mime_type` with `line` and whose transceiver is `direction`.
fn offered_parameters(
    mime_type: &str,
    line: &str,
    direction: rtci::rtp_transceiver::RTCRtpTransceiverDirection,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut pc = peer_with(mime_type, line, Some(direction))?;
    let offer = pc.create_offer(None)?;
    Ok(fmtp(&offer.sdp, "102"))
}

fn sorted(parameters: &[&str]) -> Vec<String> {
    let mut parameters: Vec<String> = parameters.iter().map(|p| (*p).to_owned()).collect();
    parameters.sort();
    parameters
}

/// RFC 6184 section 8.2.2: the receiver capability parameters "MUST NOT be present when the
/// direction attribute is "sendonly""; RFC 7798 section 7.2.2 says the same of `max-lsr` ..
/// `max-fps`, and its Table 1 marks every receiver capability "-" (not usable) for sendonly
/// ("A receiver SHOULD understand all media type parameters": which ones declare what the
/// endpoint receives). A sendonly offer and a sendonly answer leave them out; a sendrecv offer
/// of the same format states them.
#[test]
fn a_sendonly_description_states_no_receiver_capability() -> TestResult {
    use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC};
    use rtci::rtp_transceiver::RTCRtpTransceiverDirection::{Sendonly, Sendrecv};
    let h264 = "packetization-mode=1;profile-level-id=42e01f;max-fs=8160;max-mbps=245760;\
                max-br=20000;max-smbps=245760;sar-understood=16;in-band-parameter-sets=1";
    let h265 = "level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST;max-lsr=133693440;\
                max-fps=3000;max-recv-level-id=120;depack-buf-cap=1000;include-dph=01";

    // The parameters reach a description that receives: the format carries them.
    let sendrecv = offered_parameters(MIME_TYPE_H264, h264, Sendrecv)?;
    assert!(sendrecv.contains(&"max-fs=8160".to_owned()), "{sendrecv:?}");
    let sendrecv = offered_parameters(MIME_TYPE_HEVC, h265, Sendrecv)?;
    assert!(
        sendrecv.contains(&"max-lsr=133693440".to_owned()),
        "{sendrecv:?}"
    );

    assert_eq!(
        offered_parameters(MIME_TYPE_H264, h264, Sendonly)?,
        sorted(&["packetization-mode=1", "profile-level-id=42e01f"])
    );
    assert_eq!(
        offered_parameters(MIME_TYPE_HEVC, h265, Sendonly)?,
        sorted(&["level-id=93", "profile-id=1", "tier-flag=0", "tx-mode=SRST"])
    );

    // A sendonly answer: to a recvonly offer, from the transceiver it creates, allowed to send.
    let mut pc = peer_with(MIME_TYPE_H264, h264, None)?;
    let offer = crlf(&format!(
        "{SESSION}a=group:BUNDLE 0
m=video 9 UDP/TLS/RTP/SAVPF 100
{TRANSPORT}a=mid:0
a=recvonly
a=rtpmap:100 H264/90000
a=fmtp:100 packetization-mode=1;profile-level-id=42e01f;max-fs=3600
"
    ));
    pc.set_remote_description(Instant::now(), RTCSessionDescription::offer(offer)?)?;
    let id = pc.get_transceivers().next().expect("a transceiver");
    pc.rtp_transceiver(id)
        .expect("transceiver")
        .set_direction(Sendrecv)?;
    let answer = pc.create_answer(None)?;
    assert!(answer.sdp.contains("a=sendonly"), "{}", answer.sdp);
    assert_eq!(
        fmtp(&answer.sdp, "100"),
        sorted(&["packetization-mode=1", "profile-level-id=42e01f"]),
        "{}",
        answer.sdp
    );
    Ok(())
}

/// RFC 6184 section 8.2.2 Table 6 and RFC 7798 section 7.2.2 Table 1: the properties of the
/// stream an endpoint sends (`sprop-*`: decoding order, buffering, parameter sets) are "-"
/// (not usable) in a recvonly description: it sends no stream. A recvonly offer leaves them
/// out and keeps the receiver capabilities (`deint-buf-cap`, `depack-buf-cap`) and H.265's
/// `sprop-segmentation-id`, which Table 1 marks P in every direction; a sendrecv offer states
/// them.
#[test]
fn a_recvonly_description_states_no_property_of_a_sent_stream() -> TestResult {
    use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC};
    use rtci::rtp_transceiver::RTCRtpTransceiverDirection::{Recvonly, Sendrecv};
    let h264 = "packetization-mode=2;profile-level-id=42e01f;deint-buf-cap=128000;\
                sprop-interleaving-depth=4;sprop-deint-buf-req=64000;sprop-init-buf-time=9000;\
                sprop-max-don-diff=10;sprop-level-parameter-sets=Z0IACpZTBYmI";
    let h265 = "level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST;depack-buf-cap=1000;\
                sprop-max-don-diff=2;sprop-depack-buf-nalus=4;sprop-depack-buf-bytes=40000;\
                sprop-vps=QAEMAf//;sprop-sub-layer-id=1;sprop-segmentation-id=0";

    let sendrecv = offered_parameters(MIME_TYPE_H264, h264, Sendrecv)?;
    assert!(
        sendrecv.contains(&"sprop-interleaving-depth=4".to_owned()),
        "{sendrecv:?}"
    );
    let sendrecv = offered_parameters(MIME_TYPE_HEVC, h265, Sendrecv)?;
    assert!(
        sendrecv.contains(&"sprop-vps=QAEMAf//".to_owned()),
        "{sendrecv:?}"
    );

    assert_eq!(
        offered_parameters(MIME_TYPE_H264, h264, Recvonly)?,
        sorted(&[
            "deint-buf-cap=128000",
            "packetization-mode=2",
            "profile-level-id=42e01f"
        ])
    );
    assert_eq!(
        offered_parameters(MIME_TYPE_HEVC, h265, Recvonly)?,
        sorted(&[
            "depack-buf-cap=1000",
            "level-id=93",
            "profile-id=1",
            "sprop-segmentation-id=0",
            "tier-flag=0",
            "tx-mode=SRST"
        ])
    );
    Ok(())
}

/// RFC 7798 section 7.2.2 Table 1: `recv-sub-layer-id`, the operation point an answer
/// selects, is "X: MUST NOT be present" in an offer. A format the application registered with
/// one is offered without it; the answer, where Table 1 allows it, keeps it.
#[test]
fn recv_sub_layer_id_is_never_offered() -> TestResult {
    use rtci::peer_connection::configuration::media_engine::MIME_TYPE_HEVC;
    use rtci::rtp_transceiver::RTCRtpTransceiverDirection::Sendrecv;
    let h265 = "level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST;recv-sub-layer-id=1";
    assert_eq!(
        offered_parameters(MIME_TYPE_HEVC, h265, Sendrecv)?,
        sorted(&["level-id=93", "profile-id=1", "tier-flag=0", "tx-mode=SRST"])
    );

    let mut pc = peer_with(MIME_TYPE_HEVC, h265, None)?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "110",
            "a=rtpmap:110 H265/90000\n\
             a=fmtp:110 level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST;sprop-sub-layer-id=2\n",
        ),
    )?;
    assert!(
        fmtp(&sdp, "110").contains(&"recv-sub-layer-id=1".to_owned()),
        "{sdp}"
    );
    Ok(())
}

/// RFC 6184 section 8.2.2 and RFC 7798 section 7.2.2 ("A receiver SHOULD understand all media
/// type parameters"): the offerer's receiver capabilities and the properties of the stream it
/// sends are the offerer's, so neither the answer nor this endpoint's next offer (where "a
/// second offer is required ... to provide the stream property parameters that the media
/// sender will use") states them as its own.
#[test]
fn neither_the_answer_nor_a_later_offer_states_the_peers_h26x_parameters() -> TestResult {
    let mut pc = default_peer()?;
    let sdp = answer(
        &mut pc,
        offer(
            "video",
            "100 110",
            "a=rtpmap:100 H264/90000\n\
             a=fmtp:100 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f;\
             max-fs=9999;max-mbps=99999;max-rcmd-nalu-size=1400;sprop-parameter-sets=Z0IACpZTBYmI\n\
             a=rtpmap:110 H265/90000\n\
             a=fmtp:110 level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST;max-lsr=99999999;\
             max-fps=2400;sprop-vps=QAEMAf//;sprop-sps=QgEB\n",
        ),
    )?;
    let later = pc.create_offer(None)?.sdp;
    for description in [&sdp, &later] {
        assert!(
            description.contains("profile-level-id=42e01f"),
            "H.264 described: {description}"
        );
        assert!(
            description.contains("H265/90000"),
            "H.265 described: {description}"
        );
        for peer_parameter in [
            "max-fs=9999",
            "max-mbps",
            "max-rcmd-nalu-size",
            "sprop-parameter-sets",
            "max-lsr",
            "max-fps",
            "sprop-vps",
            "sprop-sps",
        ] {
            assert!(
                !description.contains(peer_parameter),
                "{peer_parameter} is the peer's: {description}"
            );
        }
    }
    Ok(())
}
