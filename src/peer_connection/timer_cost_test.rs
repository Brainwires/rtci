//! What a timer costs once a call is up: no timer builds the local description.
//!
//! `local_description()` parses the stored SDP, adds the local candidates and marshals it again
//! (`populate_local_candidates`). `start_turn_links`, which `turn_handle_timeout` runs on every
//! `handle_timeout`, asked it whether there was a local description: once in rtci 0.6.0, twice
//! once the ICE candidate pool came (rtci 0.6.1 before its release). The capacity instrument
//! (`tests/capacity_instrument.rs`), whose virtual-time loop fires both peers' timers at every
//! step, spent most of its time there and no longer finished in the capacity-compare job's time.
//! This counts the descriptions built while a connected call's timers fire as that loop fires
//! them: both peers, every step, no ICE servers (the engine's TURN gathering on, as by default).

use std::time::Duration;

use sansio::Protocol;

use crate::media_stream::MediaStreamTrack;
use crate::peer_connection::configuration::media_engine::{
    MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaEngine,
};
use crate::peer_connection::internal::LOCAL_DESCRIPTION_BUILDS;
use crate::peer_connection::util_test::{Pair, new_pair_with, signal_pair};
use crate::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};

fn opus() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    }
}

fn vp8() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: String::new(),
        rtcp_feedback: vec![],
    }
}

/// Opus and VP8, as the instrument's peers send.
fn media_engine() -> MediaEngine {
    let mut media_engine = MediaEngine::default();
    for (rtp_codec, payload_type, kind) in [
        (opus(), 111, RtpCodecKind::Audio),
        (vp8(), 96, RtpCodecKind::Video),
    ] {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec,
                    payload_type,
                },
                kind,
            )
            .expect("codec registers");
    }
    media_engine
}

fn track(kind: RtpCodecKind, ssrc: u32, codec: RTCRtpCodec) -> MediaStreamTrack {
    let id = format!("track-{ssrc:x}");
    MediaStreamTrack::new(
        "call".to_owned(),
        id.clone(),
        id,
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec,
            ..Default::default()
        }],
    )
}

fn builds() -> u64 {
    LOCAL_DESCRIPTION_BUILDS.with(|builds| builds.get())
}

/// Two seconds of a connected audio and video call, both peers' timers fired every
/// millisecond (4000 wake-ups): not one local description is built. rtci 0.6.0 built one per
/// wake-up, the pool's `start_turn_links` two.
#[test]
fn a_timer_of_a_connected_call_builds_no_local_description() {
    let (mut offerer, mut answerer) = new_pair_with(media_engine(), media_engine()).expect("pair");
    for (pc, base) in [(&mut offerer, 0x1000_0000), (&mut answerer, 0x2000_0000)] {
        pc.add_track(track(RtpCodecKind::Audio, base, opus()))
            .expect("audio track");
        pc.add_track(track(RtpCodecKind::Video, base + 1, vp8()))
            .expect("video track");
    }
    signal_pair(&mut offerer, &mut answerer).expect("signal");
    let mut pair = Pair::new(offerer, answerer);
    pair.connect().expect("connect");
    assert!(
        pair.offerer.local_description().is_some() && pair.answerer.local_description().is_some(),
        "both peers have a local description"
    );

    let before = builds();
    let mut wake_ups = 0u64;
    for _ in 0..2_000 {
        pair.now += Duration::from_millis(1);
        let now = pair.now;
        pair.offerer.handle_timeout(now).expect("offerer timer");
        pair.answerer.handle_timeout(now).expect("answerer timer");
        wake_ups += 2;
        // What the timers sent is delivered, as the instrument's `pump` does.
        pair.run_until(Duration::ZERO, |_| false).expect("deliver");
    }
    let built = builds() - before;
    assert_eq!(
        built,
        0,
        "{built} local description(s) built in {wake_ups} timer wake-ups ({:.2} per wake-up): a \
         timer path asks `local_description()` instead of `has_local_description()`",
        built as f64 / wake_ups as f64
    );
}
