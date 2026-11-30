//! RFC 6184 section 7.2.2: "Let PDON be a variable that is initialized to 0 at the beginning
//! of the RTP session", and a NAL unit whose DON is not larger than PDON is at DON distance
//! 65535 - PDON + DON + 1. A NAL unit whose DON is 0 is then at distance 65536, the largest,
//! so a stream numbered from DON 0 has its first NAL unit passed on last.
//!
//! This default does not follow RFC 6184 section 7.2 (a choice of rtci's default profile:
//! `docs/conformance.md`, "Standing departures from a MUST"): until a NAL unit has been passed
//! on, PDON is the DON just before the earliest one buffered, so such a stream leaves in
//! decoding order. The `StrictRfc` behaviour profile, and `MediaEngine::set_h264_literal_pdon`,
//! select the RFC's literal form for the H.264 depacketizers a connection builds.

use anyhow::Result;
use bytes::Bytes;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::BehaviourProfile;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MediaEngine};
use rtci::rtp::codec::h264::{H264Packet, stap_b};
use rtci::rtp::packetizer::Depacketizer;
use rtci::rtp_transceiver::rtp_sender::{RTCRtpCodec, RtpCodecKind};
use std::time::Instant;

/// An interleaved H.264 stream (`packetization-mode=2`) whose receiver buffers three VCL NAL
/// units (`sprop-interleaving-depth=2`).
fn interleaved_h264() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90_000,
        sdp_fmtp_line: "packetization-mode=2;sprop-interleaving-depth=2".to_owned(),
        ..Default::default()
    }
}

/// Six slices numbered from DON 0, sent in the order 1, 0, 3, 2, 5, 4, one per STAP-B: the
/// tags of the NAL units in the order the depacketizer passes them on.
fn order(mut depacketizer: H264Packet) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut take = |annex_b: Bytes| {
        // Each NAL unit is a start code, the slice header octet 0x41 and its tag.
        for unit in annex_b.chunks(6) {
            assert_eq!(&unit[..5], &[0, 0, 0, 1, 0x41]);
            out.push(unit[5]);
        }
    };
    for don in [1u16, 0, 3, 2, 5, 4] {
        let packet = stap_b(don, &[Bytes::from(vec![0x41, don as u8])])?;
        take(depacketizer.depacketize(&packet)?);
    }
    take(depacketizer.flush_deinterleaving());
    Ok(out)
}

/// RFC 6184 section 7.2.2 as written, PDON 0: DON 0 is at distance 65536, after every other
/// NAL unit of the six.
const LITERAL_ORDER: [u8; 6] = [1, 2, 3, 4, 5, 0];
const DECODING_ORDER: [u8; 6] = [0, 1, 2, 3, 4, 5];

fn depacketizer_of(profile: BehaviourProfile) -> Result<H264Packet> {
    Ok(MediaEngine::for_profile(profile).h264_depacketizer(&interleaved_h264())?)
}

#[test]
fn by_default_a_stream_numbered_from_don_0_leaves_in_decoding_order() -> Result<()> {
    assert_eq!(
        order(interleaved_h264().h264_depacketizer()?)?,
        DECODING_ORDER
    );
    for profile in [
        BehaviourProfile::Rfc,
        BehaviourProfile::Chrome,
        BehaviourProfile::Performance,
    ] {
        assert_eq!(
            order(depacketizer_of(profile)?)?,
            DECODING_ORDER,
            "{profile:?}"
        );
    }
    Ok(())
}

#[test]
fn the_strict_rfc_profile_starts_pdon_at_0_as_rfc_6184_does() -> Result<()> {
    assert_eq!(
        order(depacketizer_of(BehaviourProfile::StrictRfc)?)?,
        LITERAL_ORDER
    );
    let mut media_engine = MediaEngine::for_profile(BehaviourProfile::Rfc);
    media_engine.set_h264_literal_pdon(true);
    assert_eq!(
        order(media_engine.h264_depacketizer(&interleaved_h264())?)?,
        LITERAL_ORDER
    );
    Ok(())
}

/// The receiver of a connection builds its H.264 depacketizer with the connection's media
/// engine settings.
#[test]
fn a_receiver_builds_its_h264_depacketizer_with_the_connections_profile() -> Result<()> {
    for (profile, expected) in [
        (BehaviourProfile::Rfc, DECODING_ORDER),
        (BehaviourProfile::StrictRfc, LITERAL_ORDER),
    ] {
        let mut media_engine = MediaEngine::for_profile(profile);
        media_engine.register_default_codecs()?;
        let mut pc = RTCPeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .build(Instant::now())?;
        let transceiver = pc.add_transceiver_from_kind(RtpCodecKind::Video, None)?;
        let receiver = pc
            .rtp_transceiver(transceiver)
            .and_then(|t| t.receiver())
            .expect("a video transceiver has a receiver");
        let depacketizer = pc
            .rtp_receiver(receiver)
            .expect("receiver")
            .h264_depacketizer(&interleaved_h264())?;
        assert_eq!(order(depacketizer)?, expected, "{profile:?}");
    }
    Ok(())
}

/// An interleaved H.264 codec with this fmtp line after `packetization-mode=2`.
fn interleaved_h264_with(parameters: &str) -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90_000,
        sdp_fmtp_line: format!("packetization-mode=2;{parameters}"),
        ..Default::default()
    }
}

/// RFC 6184 section 7.2.2: initial buffering lasts until N VCL NAL units are buffered, or two
/// are more than `sprop-max-don-diff` apart, or it "has lasted for the duration equal to or
/// greater than the value of the OPTIONAL sprop-init-buf-time media type parameter"; and
/// "all NAL units m for which don_diff(m,n) is greater than sprop-max-don-diff are removed".
/// The depacketizer a codec builds takes both parameters from the sender's fmtp line.
#[test]
fn the_depacketizer_takes_sprop_init_buf_time_and_sprop_max_don_diff_from_the_fmtp_line()
-> Result<()> {
    let slice = |don: u16| stap_b(don, &[Bytes::from(vec![0x41, 0xA0 + don as u8])]);
    let t0 = Instant::now();
    let ms = std::time::Duration::from_millis;

    // sprop-init-buf-time=9000: 100 ms of the 90 kHz clock. A depth of 4 is not reached.
    let mut timed = interleaved_h264_with("sprop-interleaving-depth=4;sprop-init-buf-time=9000")
        .h264_depacketizer()?;
    assert!(timed.is_initial_buffering(t0), "nothing received yet");
    assert!(timed.depacketize_at(t0, &slice(0)?)?.is_empty());
    assert!(timed.is_initial_buffering(t0 + ms(99)));
    assert!(
        !timed.is_initial_buffering(t0 + ms(100)),
        "initial buffering ends once sprop-init-buf-time has passed since the first NAL unit"
    );
    // Without the parameter only the depth or the DON spread ends it.
    let mut untimed = interleaved_h264_with("sprop-interleaving-depth=4").h264_depacketizer()?;
    assert!(untimed.depacketize_at(t0, &slice(0)?)?.is_empty());
    assert!(untimed.is_initial_buffering(t0 + ms(10_000)));
    // Modes 0 and 1 have no de-interleaving buffer, so no initial buffering of their own.
    let non_interleaved = RTCRtpCodec {
        sdp_fmtp_line: "packetization-mode=1".to_owned(),
        ..interleaved_h264()
    };
    assert!(
        !non_interleaved
            .h264_depacketizer()?
            .is_initial_buffering(t0)
    );

    // sprop-max-don-diff=2 with a depth (10) that is not reached: DON 0 leaves once DON 3,
    // three DONs ahead of it, arrives, and initial buffering is over.
    let mut spread = interleaved_h264_with("sprop-interleaving-depth=10;sprop-max-don-diff=2")
        .h264_depacketizer()?;
    for don in 0..3 {
        assert!(
            spread.depacketize_at(t0, &slice(don)?)?.is_empty(),
            "DON {don}"
        );
    }
    assert!(spread.is_initial_buffering(t0));
    assert_eq!(
        &spread.depacketize_at(t0, &slice(3)?)?[..],
        &[0, 0, 0, 1, 0x41, 0xA0][..]
    );
    assert!(!spread.is_initial_buffering(t0));
    // Without it DON 0 stays.
    let mut unbounded = interleaved_h264_with("sprop-interleaving-depth=10").h264_depacketizer()?;
    for don in 0..4 {
        assert!(
            unbounded.depacketize_at(t0, &slice(don)?)?.is_empty(),
            "DON {don}"
        );
    }
    Ok(())
}

/// The NAL units of one group of pictures in decoding order: a sequence parameter set, a
/// picture parameter set, an IDR slice and 29 non-IDR slices, each tagged with its index in
/// decoding order (no zero byte, so no start code can be read into them).
fn group_of_pictures() -> Vec<Vec<u8>> {
    let mut units = vec![
        vec![0x67, 0xA0, 0x10],
        vec![0x68, 0xA0, 0x11],
        vec![0x65, 0xA0, 0x12],
    ];
    for index in 3..32u8 {
        units.push(vec![0x41, 0xA0, 0x10 + index]);
    }
    units
}

/// The engine's own interleaved sender (`H264Payloader`, mode 2, its DONs counting from
/// `initial_don`) sends `group_of_pictures` one access unit per call (the parameter sets with
/// the IDR slice); the receiver's depacketizer (the media engine's, with the RFC's PDON or
/// the default) passes the NAL units on. The indexes in the order they were passed on.
fn passed_on(initial_don: u16, literal_pdon: bool) -> Result<Vec<u8>> {
    use rtci::rtp::codec::h264::H264Payloader;
    use rtci::rtp::packetizer::Payloader;

    let units = group_of_pictures();
    let mut access_units: Vec<Vec<&Vec<u8>>> = vec![units[..3].iter().collect()];
    access_units.extend(units[3..].iter().map(|unit| vec![unit]));

    let mut payloader = H264Payloader::with_packetization_mode(2).with_initial_don(initial_don);
    let mut media_engine = MediaEngine::default();
    media_engine.set_h264_literal_pdon(literal_pdon);
    let mut depacketizer = media_engine.h264_depacketizer(&interleaved_h264())?;

    let mut out = Vec::new();
    let mut take = |annex_b: Bytes| {
        for unit in annex_b.chunks(7) {
            assert_eq!(&unit[..4], &[0, 0, 0, 1], "{annex_b:?}");
            assert_eq!(unit[5], 0xA0, "{annex_b:?}");
            out.push(unit[6] - 0x10);
        }
    };
    for access_unit in access_units {
        let mut annex_b = Vec::new();
        for unit in access_unit {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(unit);
        }
        for packet in payloader.payload(1200, &Bytes::from(annex_b))? {
            take(depacketizer.depacketize(&packet)?);
        }
    }
    take(depacketizer.flush_deinterleaving());
    // Every NAL unit came out once.
    let mut sorted = out.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..32).collect::<Vec<u8>>(), "{out:?}");
    Ok(out)
}

/// NAL units passed on before a NAL unit that precedes them in decoding order (one the
/// decoder needs first: the parameter sets, the IDR slice, a reference picture).
fn passed_on_too_early(order: &[u8]) -> usize {
    order
        .iter()
        .enumerate()
        .filter(|&(position, &index)| order[position + 1..].iter().any(|&later| later < index))
        .count()
}

/// The measurement behind the default (`h264.literal-pdon`, audit row RFC6184-7.2.2-1). RFC
/// 6184 section 7.2.2's PDON starts at 0, and a NAL unit whose DON is not larger than PDON is
/// at distance 65535 - PDON + DON + 1. The engine's own interleaved sender numbers from DON 0
/// unless told otherwise (section 5.5 lets the first DON be any value): a receiver with the
/// RFC's PDON then passes the sequence parameter set on last, after the 31 NAL units that
/// need it, and a stream whose first buffered DONs wrap through 0 loses its first NAL units
/// the same way. With the default PDON every start comes out in decoding order.
#[test]
fn the_rfc_pdon_passes_the_engines_own_interleaved_stream_on_out_of_decoding_order() -> Result<()> {
    let decoding_order: Vec<u8> = (0..32).collect();
    // (first DON, NAL units passed on too early with the RFC's PDON). Worked by the procedure
    // of section 7.2.2 with sprop-interleaving-depth=2 (N = 3), the stream in decoding order:
    // - 0: DON 0 (the SPS) is at distance 65536 from PDON 0 and stays the farthest as PDON
    //   moves on; everything else leaves before it at the end: 31.
    // - 65533: at the first removal (DONs 65533 to 1 buffered) DON 1 is at distance 1 and the
    //   SPS, PPS, IDR slice and DON 0 at 65533 to 65536; they stay the farthest and leave at
    //   the end, after the 28 slices from DON 1 on: 28.
    // - 65535: the SPS (65535) and the PPS (DON 0) stay behind the IDR slice (DON 1) and the
    //   29 slices after it: 30.
    // - 1, 32768, 65530: no DON of the first removal's window is at or past 0, so PDON 0 gives
    //   decoding order: 0.
    let expected = [
        (0u16, 31usize),
        (1, 0),
        (32768, 0),
        (65530, 0),
        (65533, 28),
        (65535, 30),
    ];
    let mut measured = Vec::new();
    for (initial_don, _) in expected {
        let default = passed_on(initial_don, false)?;
        let rfc = passed_on(initial_don, true)?;
        println!(
            "first DON {initial_don}: default {} NAL units too early, RFC PDON {} ({rfc:?})",
            passed_on_too_early(&default),
            passed_on_too_early(&rfc)
        );
        assert_eq!(default, decoding_order, "default, first DON {initial_don}");
        measured.push((initial_don, passed_on_too_early(&rfc)));
        if initial_don == 0 {
            assert_eq!(
                rfc.last(),
                Some(&0),
                "the SPS last with the RFC's PDON: {rfc:?}"
            );
        }
    }
    assert_eq!(measured, expected);
    Ok(())
}
