//! NetEQ behavioral parity test suite (ported from WebRTC NetEQ unit tests).

use std::time::Duration;

use super::delay_manager::{DelayManager, DelayManagerConfig};
use super::packet_buffer::{COMFORT_NOISE_PT, InsertStatus, NetEqPacket, ts_diff, ts_lt};
use super::time_stretch;
use super::{G711Decoder, NetEq, NetEqConfig, Pcm16Decoder, PlayoutDecision};
use crate::g711::{encode_alaw_slice, encode_ulaw_slice};
use crate::source::Tone;
use crate::{FRAME_10MS, FRAME_20MS, SAMPLE_RATE};

#[cfg(feature = "opus")]
use super::OpusNetEqDecoder;
#[cfg(feature = "opus")]
use crate::opus::OpusEncoder;

/// Deterministic LCG PRNG for reproducible network jitter/loss traces (no `rand` dep, WASM-safe).
struct TestRng(u64);

impl TestRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    /// Uniform integer in `0..bound`.
    fn range(&mut self, bound: u64) -> u64 {
        (self.next_u64() >> 16) % bound
    }

    /// Returns `true` with probability `percent / 100.0`.
    fn chance_pct(&mut self, percent: u64) -> bool {
        self.range(100) < percent
    }
}

#[cfg(feature = "opus")]
/// Deterministic speech-like harmonic signal with syllabic amplitude and pitch modulation so
/// Opus SILK's voice activity detector stays active and embeds in-band FEC (LBRR) continuously.
fn generate_speech_frame(frame_idx: u32, out: &mut Vec<f32>) {
    use std::f64::consts::TAU;
    out.clear();
    out.reserve(FRAME_20MS);
    let base_sample = u64::from(frame_idx) * FRAME_20MS as u64;
    let sr = f64::from(SAMPLE_RATE);
    for i in 0..FRAME_20MS {
        let t = (base_sample + i as u64) as f64 / sr;
        // Syllabic envelope (~3.5 Hz) + pitch modulation (~140..220 Hz) + speech harmonics.
        let env = 0.20 + 0.18 * (TAU * 3.5 * t).sin().abs();
        let f0 = 165.0 + 45.0 * (TAU * 1.3 * t).sin();
        let s = 0.55 * (TAU * f0 * t).sin()
            + 0.30 * (TAU * 2.0 * f0 * t).sin()
            + 0.15 * (TAU * 3.0 * f0 * t).sin();
        out.push((env * s) as f32);
    }
}

fn make_pcm_packet(seq: u16, ts: u32, samples: &[f32]) -> NetEqPacket {
    NetEqPacket {
        sequence_number: seq,
        timestamp: ts,
        payload_type: 96,
        marker: seq == 0,
        payload: Pcm16Decoder::encode_f32(samples),
    }
}

#[test]
fn steady_state_in_order_packets_have_zero_concealment_and_low_target_delay() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.35);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; neteq.frame_10ms()];
    assert_eq!(out.len(), FRAME_10MS);

    let mut normal_count = 0usize;
    for i in 0..200u32 {
        let t_pkt = Duration::from_millis(u64::from(i) * 20);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        let pkt = make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src);
        assert_eq!(neteq.push_packet(t_pkt, pkt), InsertStatus::Inserted);

        // Two 10 ms pulls per 20 ms packet.
        for half in 0..2u64 {
            let now = t_pkt + Duration::from_millis(half * 10);
            let decision = neteq.get_audio(now, &mut out);
            assert_eq!(decision, PlayoutDecision::Normal, "pkt {i} half {half}");
            normal_count += 1;
        }
    }

    let stats = neteq.stats();
    assert_eq!(normal_count, 400);
    assert_eq!(stats.concealed_samples, 0);
    assert_eq!(stats.silent_concealed_samples, 0);
    assert_eq!(stats.concealment_events, 0);
    assert_eq!(stats.total_samples_received, 400 * FRAME_10MS as u64);
    assert_eq!(stats.jitter_buffer_emitted_count, 400 * FRAME_10MS as u64);
    assert!(
        neteq.target_delay() <= Duration::from_millis(25),
        "expected low target delay on steady stream, got {:?}",
        neteq.target_delay()
    );
    assert!(stats.audio_level > 0.2 && stats.audio_level < 0.35);
    assert!(stats.total_audio_energy > 0.1);
}

#[test]
fn single_and_burst_packet_loss_expand_then_merge_without_clicks() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 250.0, 0.35);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    let mut expand_frames = 0usize;
    let mut merge_frames = 0usize;
    let mut prev_last_sample = 0.0f32;
    let mut prev_decision = PlayoutDecision::Normal;
    let mut max_merge_boundary_jump = 0.0f32;

    // 80 packets (1.6 s): drop packet 20 (single 20 ms loss) and packets 45..48 (60 ms burst).
    for i in 0..80u32 {
        let t_pkt = Duration::from_millis(u64::from(i) * 20);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);

        let lost = i == 20 || (45..48).contains(&i);
        if !lost {
            let pkt = make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src);
            neteq.push_packet(t_pkt, pkt);
        }

        for half in 0..2u64 {
            let now = t_pkt + Duration::from_millis(half * 10);
            let decision = neteq.get_audio(now, &mut out);
            match decision {
                PlayoutDecision::Expand => expand_frames += 1,
                PlayoutDecision::Merge => {
                    merge_frames += 1;
                    if prev_decision == PlayoutDecision::Expand {
                        let jump = (out[0] - prev_last_sample).abs();
                        max_merge_boundary_jump = max_merge_boundary_jump.max(jump);
                    }
                }
                _ => {}
            }
            prev_last_sample = *out.last().unwrap();
            prev_decision = decision;
        }
    }

    let stats = neteq.stats();
    // 1 lost packet (2 x 10ms) + 3 lost packets (6 x 10ms) = 8 expand frames.
    assert_eq!(expand_frames, 8, "expected 8 expand frames (80 ms total)");
    assert_eq!(merge_frames, 2, "expected 2 smooth merge transitions");
    assert_eq!(stats.concealment_events, 2);
    assert_eq!(stats.concealed_samples, 8 * FRAME_10MS as u64);
    // Smooth crossfade must keep the Expand -> Merge boundary free of hard clicks.
    assert!(
        max_merge_boundary_jump < 0.08,
        "Expand -> Merge boundary jump too large (click): {max_merge_boundary_jump}"
    );
}

#[test]
fn long_outage_plc_decays_to_silent_concealment() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 300.0, 0.3);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // Feed 10 packets of tone, then pull 50 frames (500 ms) of outage.
    for i in 0..10u32 {
        let t_pkt = Duration::from_millis(u64::from(i) * 20);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(
            t_pkt,
            make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src),
        );
        for half in 0..2u64 {
            neteq.get_audio(t_pkt + Duration::from_millis(half * 10), &mut out);
        }
    }

    for k in 0..50u64 {
        let now = Duration::from_millis(200 + k * 10);
        assert_eq!(neteq.get_audio(now, &mut out), PlayoutDecision::Expand);
    }

    let stats = neteq.stats();
    assert_eq!(stats.concealment_events, 1);
    assert_eq!(stats.concealed_samples, 50 * FRAME_10MS as u64);
    assert!(
        stats.silent_concealed_samples > 0,
        "expected long PLC outage to decay into silent_concealed_samples"
    );
    assert!(
        stats.audio_level < 0.01,
        "final PLC frame must be near silent"
    );
}

#[test]
fn clock_drift_and_buffer_growth_trigger_accelerate() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 250.0, 0.35);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // Simulate a burst + faster sender: queue 10 packets (200 ms) upfront, then continue pushing
    // packets every 20 ms while pulling every 10 ms.
    let mut seq = 0u16;
    let mut ts = 0u32;
    for _ in 0..10 {
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(Duration::ZERO, make_pcm_packet(seq, ts, &src));
        seq = seq.wrapping_add(1);
        ts = ts.wrapping_add(FRAME_20MS as u32);
    }

    let mut accelerate_count = 0usize;
    for tick in 0..120u64 {
        let now = Duration::from_millis(tick * 10);
        if tick > 0 && tick % 2 == 0 {
            src.clear();
            tone.generate(FRAME_20MS, &mut src);
            neteq.push_packet(now, make_pcm_packet(seq, ts, &src));
            seq = seq.wrapping_add(1);
            ts = ts.wrapping_add(FRAME_20MS as u32);
        }
        let d = neteq.get_audio(now, &mut out);
        if d == PlayoutDecision::Accelerate {
            accelerate_count += 1;
        }
    }

    let stats = neteq.stats();
    assert!(
        accelerate_count > 0,
        "expected Accelerate decisions to drain excess buffer"
    );
    assert!(
        stats.removed_samples_for_acceleration > 0,
        "expected removed_samples_for_acceleration > 0"
    );
    // Buffer must have trimmed back down significantly from the initial 200 ms backlog.
    assert!(
        neteq.buffered_duration() < Duration::from_millis(120),
        "expected Accelerate to trim buffer, still at {:?}",
        neteq.buffered_duration()
    );
}

#[test]
fn buffer_underrun_threat_triggers_preemptive_expand() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 250.0, 0.35);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // Start steady at 20 ms, then raise minimum delay (W3C jitterBufferTarget) to 100 ms so
    // NetEQ proactively stretches speech via PreemptiveExpand to grow the buffer safely.
    let mut preemptive_count = 0usize;
    for i in 0..60u32 {
        let t_pkt = Duration::from_millis(u64::from(i) * 20);
        if i == 10 {
            neteq.set_minimum_delay(Duration::from_millis(100));
            assert_eq!(neteq.minimum_delay(), Duration::from_millis(100));
        }
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(
            t_pkt,
            make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src),
        );

        for half in 0..2u64 {
            let now = t_pkt + Duration::from_millis(half * 10);
            let d = neteq.get_audio(now, &mut out);
            if d == PlayoutDecision::PreemptiveExpand {
                preemptive_count += 1;
            }
        }
    }

    let stats = neteq.stats();
    assert!(
        preemptive_count > 0,
        "expected PreemptiveExpand when buffer is below target"
    );
    assert!(
        stats.inserted_samples_for_deceleration > 0,
        "expected inserted_samples_for_deceleration > 0"
    );
    assert_eq!(
        stats.concealed_samples, 0,
        "PreemptiveExpand must build buffer without dropping into PLC"
    );
    assert!(
        neteq.buffered_duration() >= Duration::from_millis(60),
        "expected PreemptiveExpand to grow buffer toward 100 ms target, got {:?}",
        neteq.buffered_duration()
    );
}

#[test]
fn wsola_accelerate_and_preemptive_expand_preserve_periodic_tone_phase() {
    // 250 Hz sine wave at 48 kHz -> exact pitch period = 192 samples.
    let mut tone = Tone::new(SAMPLE_RATE, 250.0, 0.5);
    let mut pcm = Vec::new();
    tone.generate(FRAME_20MS + FRAME_10MS, &mut pcm); // 30 ms = 1440 samples

    let acc = time_stretch::accelerate(&pcm, SAMPLE_RATE, 1);
    assert!(acc.samples_changed > 0);
    assert_eq!(acc.output.len(), pcm.len() - acc.samples_changed);
    // Detected pitch should be a multiple of 192 samples (within ±2 samples).
    assert!(
        acc.pitch_period % 192 <= 2 || 192 - (acc.pitch_period % 192) <= 2,
        "unexpected pitch period for 250 Hz tone: {}",
        acc.pitch_period
    );
    let max_step_acc = acc
        .output
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    // Theoretical max step of 0.5 * sin(2*pi*250*t/48000) is ~0.0164.
    assert!(
        max_step_acc < 0.03,
        "WSOLA accelerate introduced discontinuity: max step {max_step_acc}"
    );

    let exp = time_stretch::preemptive_expand(&pcm, SAMPLE_RATE, 1);
    assert!(exp.samples_changed > 0);
    assert_eq!(exp.output.len(), pcm.len() + exp.samples_changed);
    let max_step_exp = exp
        .output
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_step_exp < 0.03,
        "WSOLA preemptive_expand introduced discontinuity: max step {max_step_exp}"
    );

    // Merge crossfade smoothly bridges a step change from -0.4 to +0.4.
    let prev_tail = vec![-0.4f32; 240];
    let decoded = vec![0.4f32; FRAME_20MS];
    let merged = time_stretch::merge(&prev_tail, &decoded, SAMPLE_RATE, 1);
    assert_eq!(merged.len(), decoded.len());
    assert!((merged[0] - (-0.4)).abs() < 0.02);
    assert!((merged[240] - 0.4).abs() < 0.001);
    let max_step_merge = merged
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_step_merge < 0.02,
        "merge introduced click: max step {max_step_merge}"
    );
}

#[test]
fn rfc3389_comfort_noise_and_dtx_enter_cng_and_resume_cleanly() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.3);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // 1. 10 speech packets (200 ms).
    for i in 0..10u32 {
        let t = Duration::from_millis(u64::from(i) * 20);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(t, make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src));
        for half in 0..2u64 {
            assert_eq!(
                neteq.get_audio(t + Duration::from_millis(half * 10), &mut out),
                PlayoutDecision::Normal
            );
        }
    }

    // 2. RFC 3389 SID packet (PT 13) at ts = 10 * 960 with noise level -55 dBov and RC0 = 180.
    let sid_pkt = NetEqPacket {
        sequence_number: 10,
        timestamp: 10 * FRAME_20MS as u32,
        payload_type: COMFORT_NOISE_PT,
        marker: false,
        payload: vec![55, 180],
    };
    neteq.push_packet(Duration::from_millis(200), sid_pkt);

    // Pull 20 frames (200 ms) of DTX silence -> all must be Cng.
    let mut cng_samples_captured = Vec::new();
    for k in 0..20u64 {
        let d = neteq.get_audio(Duration::from_millis(200 + k * 10), &mut out);
        assert_eq!(d, PlayoutDecision::Cng, "tick {k} should be Cng");
        cng_samples_captured.extend_from_slice(&out);
    }
    // Comfort noise at -55 dBov is non-zero low-level noise (~0.0018 RMS).
    let cng_rms = super::cng::frame_rms(&cng_samples_captured);
    assert!(
        cng_rms > 0.0003 && cng_rms < 0.01,
        "unexpected RFC 3389 CNG RMS at -55 dBov: {cng_rms}"
    );

    // 3. Resume speech at ts = 20 * 960 (after 200 ms of CNG).
    src.clear();
    tone.generate(FRAME_20MS, &mut src);
    let resume_pkt = NetEqPacket {
        sequence_number: 11,
        timestamp: 20 * FRAME_20MS as u32,
        payload_type: 96,
        marker: true,
        payload: Pcm16Decoder::encode_f32(&src),
    };
    neteq.push_packet(Duration::from_millis(400), resume_pkt);
    assert_eq!(
        neteq.get_audio(Duration::from_millis(400), &mut out),
        PlayoutDecision::Merge
    );
    assert_eq!(
        neteq.get_audio(Duration::from_millis(410), &mut out),
        PlayoutDecision::Normal
    );

    let stats = neteq.stats();
    assert_eq!(stats.concealment_events, 1);
    assert_eq!(stats.concealed_samples, 20 * FRAME_10MS as u64);
    assert_eq!(stats.silent_concealed_samples, 20 * FRAME_10MS as u64);
}

#[test]
fn one_byte_dtx_packet_enters_cng_and_resumes_speech() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 350.0, 0.25);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // 5 speech packets.
    for i in 0..5u32 {
        let t = Duration::from_millis(u64::from(i) * 20);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(t, make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src));
        for half in 0..2u64 {
            assert_eq!(
                neteq.get_audio(t + Duration::from_millis(half * 10), &mut out),
                PlayoutDecision::Normal
            );
        }
    }

    // 1-byte Opus-style ToC-only DTX packet at ts = 5 * 960.
    let dtx_pkt = NetEqPacket {
        sequence_number: 5,
        timestamp: 5 * FRAME_20MS as u32,
        payload_type: 111,
        marker: false,
        payload: vec![0x78],
    };
    neteq.push_packet(Duration::from_millis(100), dtx_pkt);

    for k in 0..6u64 {
        assert_eq!(
            neteq.get_audio(Duration::from_millis(100 + k * 10), &mut out),
            PlayoutDecision::Cng
        );
    }

    // Speech resumes at ts = 8 * 960 (60 ms later).
    src.clear();
    tone.generate(FRAME_20MS, &mut src);
    neteq.push_packet(
        Duration::from_millis(160),
        make_pcm_packet(6, 8 * FRAME_20MS as u32, &src),
    );
    assert_eq!(
        neteq.get_audio(Duration::from_millis(160), &mut out),
        PlayoutDecision::Merge
    );
    assert_eq!(
        neteq.stats().silent_concealed_samples,
        6 * FRAME_10MS as u64
    );
}

#[test]
fn delay_manager_adapts_to_jitter_reordering_and_calms_down() {
    let mut dm = DelayManager::new(SAMPLE_RATE, FRAME_20MS, DelayManagerConfig::default());

    // 1. Steady stream -> stays at minimum 20 ms.
    for i in 0..50u64 {
        dm.update(Duration::from_millis(i * 20 + 30), i * FRAME_20MS as u64);
    }
    assert_eq!(dm.target_delay(), Duration::from_millis(20));

    // 2. 100 ms random jitter with packet overtaking (reordering).
    let mut rng = TestRng::new(42);
    let mut arrivals: Vec<(u64, u64)> = (50..250u64)
        .map(|i| (i * 20 + 30 + rng.range(101), i * FRAME_20MS as u64))
        .collect();
    arrivals.sort_by_key(|&(arr, _)| arr);
    for (arr, ts) in arrivals {
        dm.update(Duration::from_millis(arr), ts);
    }
    assert!(
        dm.target_delay() >= Duration::from_millis(80)
            && dm.target_delay() <= Duration::from_millis(180),
        "expected target delay to cover ~100 ms jitter, got {:?}",
        dm.target_delay()
    );
    assert!(dm.reordered_packets() > 0, "expected reordering detection");

    // 3. Path calms back down -> forgetting factor decays target delay back toward 20 ms.
    for i in 250..650u64 {
        dm.update(Duration::from_millis(i * 20 + 30), i * FRAME_20MS as u64);
    }
    assert!(
        dm.target_delay() <= Duration::from_millis(40),
        "expected target delay to calm down, got {:?}",
        dm.target_delay()
    );

    // 4. W3C jitterBufferTarget clamping.
    dm.set_minimum_delay(Duration::from_millis(150));
    assert_eq!(dm.minimum_delay(), Duration::from_millis(150));
    assert!(dm.target_delay() >= Duration::from_millis(150));
    dm.set_minimum_delay(Duration::from_secs(5));
    assert_eq!(dm.minimum_delay(), Duration::from_millis(400));
    assert_eq!(dm.target_delay(), Duration::from_millis(400));
}

#[test]
fn timestamp_wraparound_out_of_order_reassembly_and_duplicate_discard() {
    // Sanity check wrap-safe modular 32-bit helpers.
    assert!(ts_lt(u32::MAX - 100, 100));
    assert_eq!(ts_diff(100, u32::MAX - 99), 200);

    let cfg = NetEqConfig {
        enable_time_stretch: false,
        ..Default::default()
    };
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), cfg);
    let base_ts = u32::MAX.wrapping_sub(2 * FRAME_20MS as u32);
    let mut out = vec![0.0f32; FRAME_10MS];

    // Push 6 packets spanning across u32::MAX -> 0 wraparound, with packets 2 & 3 swapped
    // and a duplicate of packet 1.
    let order = [0u32, 1, 1, 3, 2, 4, 5];
    for &idx in &order {
        let level = 0.05 * (idx + 1) as f32;
        let samples = vec![level; FRAME_20MS];
        let ts = base_ts.wrapping_add(idx * FRAME_20MS as u32);
        let pkt = make_pcm_packet(65_533u16.wrapping_add(idx as u16), ts, &samples);
        neteq.push_packet(Duration::from_millis(u64::from(idx) * 20), pkt);
    }

    assert_eq!(neteq.stats().duplicate_packets_discarded, 1);

    // Pull all 6 packets (12 x 10 ms frames) and verify monotonically increasing amplitude order.
    let mut prev_amp = 0.0f32;
    for i in 0..6u64 {
        for half in 0..2u64 {
            let d = neteq.get_audio(Duration::from_millis(i * 20 + half * 10), &mut out);
            assert_eq!(d, PlayoutDecision::Normal);
            let amp = out[FRAME_10MS / 2];
            assert!(
                amp >= prev_amp - 1e-3,
                "out-of-order playout across wraparound: {amp} < {prev_amp}"
            );
            prev_amp = amp;
        }
    }

    // Push a late packet (timestamp 0 already played) -> discarded as Late.
    let late_pkt = make_pcm_packet(65_533, base_ts, &vec![0.1f32; FRAME_20MS]);
    assert_eq!(
        neteq.push_packet(Duration::from_millis(200), late_pkt),
        InsertStatus::Late
    );
    assert_eq!(neteq.stats().late_packets_discarded, 1);
}

#[test]
fn ice_path_change_rebase_prevents_false_jitter_spike() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.3);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    // Phase 1: 40 packets over a 30 ms path (steady).
    for i in 0..40u32 {
        let arr = Duration::from_millis(u64::from(i) * 20 + 30);
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        neteq.push_packet(arr, make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src));
        for half in 0..2u64 {
            neteq.get_audio(arr + Duration::from_millis(half * 10), &mut out);
        }
    }
    assert_eq!(neteq.target_delay(), Duration::from_millis(20));

    // Phase 2: ICE candidate pair switches to a 630 ms path (+600 ms latency shift, 0..30 ms jitter).
    let rebase_time = Duration::from_millis(40 * 20 + 630);
    neteq.rebase(rebase_time);

    let mut rng = TestRng::new(99);
    let mut arrivals: Vec<(u64, u32, Vec<f32>)> = Vec::new();
    for i in 40..140u32 {
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        let jitter = rng.range(31);
        let arr_ms = u64::from(i) * 20 + 630 + jitter;
        arrivals.push((arr_ms, i, src.clone()));
    }
    arrivals.sort_by_key(|a| a.0);

    let mut idx = 0usize;
    let start_ms = 40 * 20 + 30;
    let end_ms = 140 * 20 + 700;
    let mut t_ms = start_ms;
    while t_ms <= end_ms {
        let now = Duration::from_millis(t_ms);
        while idx < arrivals.len() && arrivals[idx].0 <= t_ms {
            let (_, seq, ref pcm) = arrivals[idx];
            neteq.push_packet(
                Duration::from_millis(arrivals[idx].0),
                make_pcm_packet(seq as u16, seq * FRAME_20MS as u32, pcm),
            );
            idx += 1;
        }
        let _ = neteq.get_audio(now, &mut out);
        t_ms += 10;
    }

    // After rebase, target delay reflects only the new path's ~30 ms jitter, NOT the 600 ms jump!
    assert!(
        neteq.target_delay() <= Duration::from_millis(90),
        "expected rebase to prevent 600 ms jump from inflating target delay, got {:?}",
        neteq.target_delay()
    );
    assert!(
        neteq.stats().jitter_buffer_emitted_count > 100 * FRAME_20MS as u64,
        "expected stream to recover and emit packets on the new path"
    );
}

#[test]
fn g711_pcmu_and_pcma_8khz_pipeline() {
    for (codec_name, decoder, is_ulaw) in [
        ("PCMU", G711Decoder::pcmu(), true),
        ("PCMA", G711Decoder::pcma(), false),
    ] {
        let mut neteq = NetEq::new(decoder, NetEqConfig::default());
        assert_eq!(neteq.sample_rate(), 8_000);
        assert_eq!(neteq.frame_10ms(), 80);

        let mut tone = Tone::new(8_000, 400.0, 0.35);
        let mut f32_buf = Vec::new();
        let mut out = vec![0.0f32; 80];

        let mut saw_expand = false;
        let mut saw_merge = false;
        for i in 0..30u32 {
            let t = Duration::from_millis(u64::from(i) * 20);
            f32_buf.clear();
            tone.generate(160, &mut f32_buf);
            let i16_pcm: Vec<i16> = f32_buf
                .iter()
                .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
                .collect();
            let payload = if is_ulaw {
                encode_ulaw_slice(&i16_pcm)
            } else {
                encode_alaw_slice(&i16_pcm)
            };

            if i != 12 {
                neteq.push_packet(
                    t,
                    NetEqPacket {
                        sequence_number: i as u16,
                        timestamp: i * 160,
                        payload_type: if is_ulaw { 0 } else { 8 },
                        marker: i == 0,
                        payload,
                    },
                );
            }

            for half in 0..2u64 {
                let d = neteq.get_audio(t + Duration::from_millis(half * 10), &mut out);
                if d == PlayoutDecision::Expand {
                    saw_expand = true;
                }
                if d == PlayoutDecision::Merge {
                    saw_merge = true;
                }
            }
        }
        assert!(saw_expand, "{codec_name}: expected Expand on lost packet");
        assert!(saw_merge, "{codec_name}: expected Merge on recovery");
        assert_eq!(neteq.stats().concealment_events, 1);
        assert!(neteq.stats().audio_level > 0.15);
    }
}

/// Issue #104 acceptance trace: 100 ms uniform network jitter + 5% packet loss over 10 seconds
/// (500 packets of 20 ms at 48 kHz).
#[test]
fn jitter_100ms_and_5pct_loss_trace_bounded_delay_and_concealment() {
    let mut neteq = NetEq::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let mut tone = Tone::new(SAMPLE_RATE, 320.0, 0.3);
    let mut src = Vec::new();
    let mut rng = TestRng::new(0x104_2026);

    let total_packets = 500u32;
    let mut events: Vec<(u64, NetEqPacket)> = Vec::new();
    let mut dropped = 0u32;
    for i in 0..total_packets {
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        // 5% packet loss (skip dropping packet 0 so stream starts cleanly at t=0).
        if i > 0 && rng.chance_pct(5) {
            dropped += 1;
            continue;
        }
        let jitter_ms = rng.range(101); // 0..=100 ms jitter
        let arr_ms = u64::from(i) * 20 + 20 + jitter_ms;
        events.push((
            arr_ms,
            make_pcm_packet(i as u16, i * FRAME_20MS as u32, &src),
        ));
    }
    events.sort_by_key(|e| e.0);

    let mut out = vec![0.0f32; FRAME_10MS];
    let mut ev_idx = 0usize;
    let first_arr = events[0].0;
    let last_arr = events.last().unwrap().0;
    let mut t_ms = first_arr;

    while t_ms <= last_arr {
        while ev_idx < events.len() && events[ev_idx].0 <= t_ms {
            let (arr_ms, ref pkt) = events[ev_idx];
            neteq.push_packet(Duration::from_millis(arr_ms), pkt.clone());
            ev_idx += 1;
        }
        let _ = neteq.get_audio(Duration::from_millis(t_ms), &mut out);
        t_ms += 10;
    }

    let stats = neteq.stats();
    let target_delay = neteq.target_delay();
    let mean_delay = stats.mean_jitter_buffer_delay();
    let concealment_ratio = stats.concealment_ratio();

    assert!(
        (15..=40).contains(&dropped),
        "unexpected 5% drop count: {dropped}"
    );
    assert!(
        target_delay >= Duration::from_millis(80) && target_delay <= Duration::from_millis(160),
        "target delay out of bounds for 100 ms jitter: {target_delay:?}"
    );
    assert!(
        mean_delay <= Duration::from_millis(180),
        "mean jitter buffer delay too high: {mean_delay:?}"
    );
    assert!(
        concealment_ratio <= 0.12,
        "concealment ratio too high under 5% loss + 100 ms jitter: {concealment_ratio:.4}"
    );
    assert!(stats.concealment_events > 0);
    assert!(stats.jitter_buffer_emitted_count > 0);
    assert!(stats.total_audio_energy > 0.0);

    #[cfg(feature = "engine")]
    {
        let update = stats.to_stats_update();
        assert_eq!(
            update.total_samples_received,
            Some(stats.total_samples_received)
        );
        assert_eq!(update.concealed_samples, Some(stats.concealed_samples));
        assert_eq!(
            update.silent_concealed_samples,
            Some(stats.silent_concealed_samples)
        );
        assert_eq!(update.concealment_events, Some(stats.concealment_events));
        assert_eq!(
            update.inserted_samples_for_deceleration,
            Some(stats.inserted_samples_for_deceleration)
        );
        assert_eq!(
            update.removed_samples_for_acceleration,
            Some(stats.removed_samples_for_acceleration)
        );
        assert_eq!(update.audio_level, Some(stats.audio_level));
        assert_eq!(update.total_audio_energy, Some(stats.total_audio_energy));
        assert_eq!(
            update.total_samples_duration,
            Some(stats.total_samples_duration)
        );
        assert_eq!(update.jitter_buffer_delay, Some(stats.jitter_buffer_delay));
        assert_eq!(
            update.jitter_buffer_target_delay,
            Some(stats.jitter_buffer_target_delay)
        );
        assert_eq!(
            update.jitter_buffer_minimum_delay,
            Some(stats.jitter_buffer_minimum_delay)
        );
        assert_eq!(
            update.jitter_buffer_emitted_count,
            Some(stats.jitter_buffer_emitted_count)
        );
        assert_eq!(
            update.fec_packets_discarded,
            Some(stats.fec_packets_discarded)
        );
        assert_eq!(
            update.in_band_fec_packets_received,
            Some(stats.in_band_fec_packets_received)
        );
        assert_eq!(
            update.in_band_fec_bytes_received,
            Some(stats.in_band_fec_bytes_received)
        );
    }
}

#[cfg(feature = "opus")]
#[test]
fn opus_inband_fec_recovers_5pct_and_10pct_loss() {
    for loss_pct in [5u64, 10u64] {
        let mut enc = OpusEncoder::new().unwrap();
        enc.set_inband_fec(true);
        enc.set_packet_loss_perc(15);

        let mut cfg = NetEqConfig::default();
        // Hold 1 extra packet so N+1 is buffered in time for in-band FEC lookahead even on a
        // zero-jitter link.
        cfg.delay.base_minimum_delay = Duration::from_millis(40);
        let mut neteq = NetEq::new(OpusNetEqDecoder::new().unwrap(), cfg);

        let mut src = Vec::new();
        let mut rng = TestRng::new(0xFEC0 + loss_pct);

        let total_packets = 300u32; // 6 seconds
        let mut packets: Vec<(u32, Vec<u8>, bool)> = Vec::with_capacity(total_packets as usize);
        let mut dropped = 0u32;
        for i in 0..total_packets {
            generate_speech_frame(i, &mut src);
            let encoded = enc.encode(&src).unwrap().to_vec();
            let lost = i >= 10 && rng.chance_pct(loss_pct);
            if lost {
                dropped += 1;
            }
            packets.push((i, encoded, lost));
        }

        let mut out = vec![0.0f32; FRAME_10MS];
        let mut fec_decisions = 0usize;
        for &(i, ref payload, lost) in &packets {
            let t_pkt = Duration::from_millis(u64::from(i) * 20);
            if !lost {
                neteq.push_packet(
                    t_pkt,
                    NetEqPacket {
                        sequence_number: i as u16,
                        timestamp: i * FRAME_20MS as u32,
                        payload_type: 111,
                        marker: i == 0,
                        payload: payload.clone(),
                    },
                );
            }
            for half in 0..2u64 {
                let d = neteq.get_audio(t_pkt + Duration::from_millis(half * 10), &mut out);
                if d == PlayoutDecision::Fec {
                    fec_decisions += 1;
                }
            }
        }

        let stats = neteq.stats();
        let raw_loss_rate = f64::from(dropped) / f64::from(total_packets);
        let concealment_ratio = stats.concealment_ratio();

        assert!(
            stats.in_band_fec_packets_received > 200,
            "loss={loss_pct}%: expected in-band FEC packets counted, got {}",
            stats.in_band_fec_packets_received
        );
        assert!(stats.in_band_fec_bytes_received > 0);
        assert!(
            stats.fec_packets_recovered > 0 && fec_decisions > 0,
            "loss={loss_pct}%: expected FEC recovery decisions"
        );
        assert!(
            concealment_ratio < raw_loss_rate * 0.5,
            "loss={loss_pct}%: expected FEC to cut concealment ratio ({concealment_ratio:.4}) well below raw loss ({raw_loss_rate:.4})"
        );
    }
}

#[cfg(feature = "opus")]
#[test]
fn opus_100ms_jitter_and_5pct_loss_with_fec_reduces_concealment() {
    let mut enc = OpusEncoder::new().unwrap();
    enc.set_inband_fec(true);
    enc.set_packet_loss_perc(15);

    let mut neteq = NetEq::new(OpusNetEqDecoder::new().unwrap(), NetEqConfig::default());
    let mut src = Vec::new();
    let mut rng = TestRng::new(0x104_FEC);

    let total_packets = 500u32; // 10 seconds
    let mut events: Vec<(u64, NetEqPacket)> = Vec::new();
    let mut dropped = 0u32;
    for i in 0..total_packets {
        generate_speech_frame(i, &mut src);
        let payload = enc.encode(&src).unwrap().to_vec();
        if i > 0 && rng.chance_pct(5) {
            dropped += 1;
            continue;
        }
        let jitter_ms = rng.range(101);
        let arr_ms = u64::from(i) * 20 + 20 + jitter_ms;
        events.push((
            arr_ms,
            NetEqPacket {
                sequence_number: i as u16,
                timestamp: i * FRAME_20MS as u32,
                payload_type: 111,
                marker: i == 0,
                payload,
            },
        ));
    }
    events.sort_by_key(|e| e.0);

    let mut out = vec![0.0f32; FRAME_10MS];
    let mut ev_idx = 0usize;
    let first_arr = events[0].0;
    let last_arr = events.last().unwrap().0;
    let mut t_ms = first_arr;
    while t_ms <= last_arr {
        while ev_idx < events.len() && events[ev_idx].0 <= t_ms {
            let (arr_ms, ref pkt) = events[ev_idx];
            neteq.push_packet(Duration::from_millis(arr_ms), pkt.clone());
            ev_idx += 1;
        }
        let _ = neteq.get_audio(Duration::from_millis(t_ms), &mut out);
        t_ms += 10;
    }

    let stats = neteq.stats();
    assert!(dropped >= 15);
    assert!(
        stats.fec_packets_recovered > 0,
        "expected Opus FEC to recover lost packets under 100 ms jitter + 5% loss"
    );
    assert!(
        stats.concealment_ratio() < 0.05,
        "expected Opus FEC + NetEQ concealment ratio < 5%, got {:.4}",
        stats.concealment_ratio()
    );
    assert!(
        stats.mean_jitter_buffer_delay() <= Duration::from_millis(180),
        "mean delay too high: {:?}",
        stats.mean_jitter_buffer_delay()
    );
}

#[cfg(feature = "opus")]
#[test]
fn opus_dtx_end_to_end_enters_cng_and_resumes_speech() {
    let mut enc = OpusEncoder::new().unwrap();
    enc.set_dtx(true);
    let mut neteq = NetEq::new(OpusNetEqDecoder::new().unwrap(), NetEqConfig::default());

    let mut tone = Tone::new(SAMPLE_RATE, 320.0, 0.3);
    let mut src = Vec::new();
    let silence = vec![0.0f32; FRAME_20MS];
    let mut out = vec![0.0f32; FRAME_10MS];

    let mut cng_frames = 0usize;
    let mut saw_resume_merge = false;

    // 15 speech packets -> 35 silence packets (triggers Opus 1-byte DTX) -> 15 speech packets.
    for i in 0..65u32 {
        let t_pkt = Duration::from_millis(u64::from(i) * 20);
        let payload = if (15..50).contains(&i) {
            enc.encode(&silence).unwrap().to_vec()
        } else {
            src.clear();
            tone.generate(FRAME_20MS, &mut src);
            enc.encode(&src).unwrap().to_vec()
        };

        neteq.push_packet(
            t_pkt,
            NetEqPacket {
                sequence_number: i as u16,
                timestamp: i * FRAME_20MS as u32,
                payload_type: 111,
                marker: i == 0 || i == 50,
                payload,
            },
        );

        for half in 0..2u64 {
            let d = neteq.get_audio(t_pkt + Duration::from_millis(half * 10), &mut out);
            if d == PlayoutDecision::Cng {
                cng_frames += 1;
            }
            if i >= 50 && d == PlayoutDecision::Merge {
                saw_resume_merge = true;
            }
        }
    }

    assert!(
        cng_frames >= 20,
        "expected Opus DTX silence to trigger Cng frames, got {cng_frames}"
    );
    assert!(
        saw_resume_merge,
        "expected smooth Merge when speech resumes after Opus DTX"
    );
    assert!(neteq.stats().silent_concealed_samples > 0);
}

#[cfg(feature = "engine")]
#[test]
fn engine_neteq_audio_receiver_and_rtp_packet_push() {
    use crate::engine::NetEqAudioReceiver;
    use bytes::Bytes;
    use rtci::rtp;
    use std::time::Instant;

    let mut rx = NetEqAudioReceiver::new(Pcm16Decoder::mono_48khz(), NetEqConfig::default());
    let t0 = Instant::now();
    let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.3);
    let mut src = Vec::new();
    let mut out = vec![0.0f32; FRAME_10MS];

    for i in 0..10u32 {
        src.clear();
        tone.generate(FRAME_20MS, &mut src);
        let pkt = rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 96,
                sequence_number: i as u16,
                timestamp: i * FRAME_20MS as u32,
                ssrc: 0xDEAD_BEEF,
                marker: i == 0,
                ..Default::default()
            },
            payload: Bytes::from(Pcm16Decoder::encode_f32(&src)),
        };
        let now = t0 + Duration::from_millis(u64::from(i) * 20);
        assert_eq!(rx.push_rtp(now, &pkt), InsertStatus::Inserted);
        assert_eq!(rx.get_audio(now, &mut out), PlayoutDecision::Normal);
        assert_eq!(
            rx.get_audio(now + Duration::from_millis(10), &mut out),
            PlayoutDecision::Normal
        );
    }

    let update = rx.stats().to_stats_update();
    assert_eq!(update.total_samples_received, Some(20 * FRAME_10MS as u64));
    assert_eq!(update.concealed_samples, Some(0));
}
