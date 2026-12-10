#![forbid(unsafe_code)]

//! Synthetic audio + video capture, jitter buffer, and A/V lip-sync showcase.
//!
//! Wires together three `rtci` 0.8.0 pipeline crates in pure Rust (zero OS devices or C
//! libraries required):
//!
//! 1. [`rtci_capture::PatternSource`] generating 320x180 I420 video test-pattern frames,
//! 2. [`rtci_audio::source::ToneSource`] + [`rtci_audio::AudioJitterBuffer`] +
//!    [`rtci_audio::g711`] (PCMU) + [`rtci_audio::vad::AudioLevelMeter`] (RFC 6464 audio level),
//! 3. [`rtci_video::sync::StreamSynchronization`] computing smooth bounded playout delays from
//!    RTCP Sender Report NTP↔RTP anchors.

use bytes::Bytes;
use rtci::rtp;
use rtci_audio::g711::{decode_ulaw, encode_ulaw};
use rtci_audio::source::ToneSource;
use rtci_audio::vad::AudioLevelMeter;
use rtci_audio::{AudioJitterBuffer, AudioSource, FRAME_10MS, SAMPLE_RATE};
use rtci_capture::{PatternSource, VideoFormat, VideoSource};
use rtci_video::sync::StreamSynchronization;
use std::time::{Duration, Instant};

fn main() {
    let base = Instant::now();

    // 1. Synthetic 320x180 @ 30 fps video source.
    let mut video_src = PatternSource::new(VideoFormat {
        width: 320,
        height: 180,
        fps: 30,
    });
    // 2. Synthetic 440 Hz tone @ 48 kHz mono audio source (10 ms chunks).
    let mut audio_src = ToneSource::with(SAMPLE_RATE, 440.0, 0.25);
    let mut meter = AudioLevelMeter::default();
    let mut jitter = AudioJitterBuffer::new(SAMPLE_RATE);

    // 3. A/V lip-sync controller anchored on matching RTCP Sender Reports (NTP = 1000.0 s).
    let mut av_sync = StreamSynchronization::new(SAMPLE_RATE, 90_000);
    let sr_ntp = 1000u64 << 32;
    av_sync.update_audio_sr(sr_ntp, 0);
    av_sync.update_video_sr(sr_ntp, 0);

    let mut video_frames = 0u32;
    let mut audio_packets = 0u32;
    let mut audio_released = 0u32;
    let mut pcm_buf = Vec::new();

    for tick in 0u32..20 {
        let now = base + Duration::from_millis(u64::from(tick) * 10);

        // Capture one 10 ms audio chunk, measure RFC 6464 audio level, and encode G.711 PCMU.
        pcm_buf.clear();
        audio_src.read(&mut pcm_buf).expect("tone chunk");
        assert_eq!(pcm_buf.len(), FRAME_10MS);
        let level_ext = meter.measure(&pcm_buf);
        let encoded: Vec<u8> = pcm_buf
            .iter()
            .map(|&s| encode_ulaw((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16))
            .collect();

        let rtp_ts = tick * (FRAME_10MS as u32);
        let pkt = rtp::Packet {
            header: rtp::Header {
                version: 2,
                payload_type: 0,
                sequence_number: tick as u16,
                timestamp: rtp_ts,
                ssrc: 0xAABB_CCDD,
                ..Default::default()
            },
            payload: Bytes::from(encoded),
        };
        jitter.push(now, pkt);
        audio_packets += 1;

        // Release any ready audio packet from the adaptive jitter buffer.
        if let Some(released) = jitter.pop(now) {
            let decoded: Vec<i16> = released.payload.iter().map(|&b| decode_ulaw(b)).collect();
            assert_eq!(decoded.len(), FRAME_10MS);
            audio_released += 1;
        }

        // Capture video every ~30 ms (every 3rd 10 ms tick).
        if tick % 3 == 0 {
            let frame = video_src
                .next_frame(Duration::from_millis(50))
                .expect("video pattern frame")
                .expect("pattern always produces a frame");
            let i420 = frame.into_i420().expect("convert to i420");
            assert_eq!((i420.width, i420.height), (320, 180));
            video_frames += 1;

            let video_rtp = video_frames * 3_000;
            if let Some(delays) = av_sync.compute_delays(
                rtp_ts,
                Duration::from_millis(20),
                video_rtp,
                Duration::from_millis(85),
            ) {
                println!(
                    "tick={tick:02} audio_dbov=-{} voice={} sync_skew={}ms extra_audio={}ms extra_video={}ms",
                    level_ext.level,
                    level_ext.voice,
                    delays.relative_skew_ms,
                    delays.extra_audio_delay.as_millis(),
                    delays.extra_video_delay.as_millis(),
                );
            }
        }
    }

    println!(
        "Pipeline verified: {video_frames} I420 video frames, {audio_packets} audio packets pushed ({audio_released} released)."
    );
}
