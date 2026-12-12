# NetEQ-Class Audio Jitter Buffer (`rtci_audio::neteq`)

`rtci-audio` provides a pure-Rust, `#![forbid(unsafe_code)]`, 100% sans-I/O NetEQ-class audio
jitter buffer and playout controller in `rtci_audio::neteq`. Every time-dependent decision takes a
caller-supplied monotonic `Duration` — no ambient wall-clock reads (`Instant::now()`,
`SystemTime::now()`, or `.elapsed()`) occur anywhere in the module.

The legacy [`AudioJitterBuffer`](../rtci-audio/src/jitter.rs) packet-release buffer remains
unchanged for 100% backwards compatibility; applications wanting full playout DSP (adaptive
delay, WSOLA time-stretching, PLC, in-band FEC recovery, RFC 3389 / Opus DTX comfort noise, and
W3C `RTCInboundRtpStreamStats` audio counters) use `rtci_audio::neteq::NetEq<D>`.

---

## Architecture

```
                         push_packet(now, pkt) / push_rtp(now, rtp)
                                             │
                       ┌─────────────────────┴─────────────────────┐
                       ▼                                           ▼
               ┌───────────────┐                           ┌───────────────┐
               │ PacketBuffer  │                           │ DelayManager  │
               │ • 32-bit wrap │                           │ • 2 s sliding │
               │ • dedup/late  │                           │   min-transit │
               │ • CN/DTX flag │                           │ • 97% IAT     │
               │ • FEC peek    │                           │   histogram   │
               └───────┬───────┘                           │ • reorder/    │
                       │                                   │   rebase()    │
                       ▼                                   └───────┬───────┘
         ┌─────────────────────────────────────────────────────────┴───────┐
         │                    NetEq Decision Controller                    │
         │   Normal | Accelerate | PreemptiveExpand | Fec | Expand |       │
         │                       Cng | Merge                               │
         └──────┬──────────────────────┬──────────────────────────┬────────┘
                ▼                      ▼                          ▼
        ┌───────────────┐      ┌───────────────┐         ┌────────────────┐
        │ AudioDecoder  │      │  time_stretch │         │ ComfortNoise   │
        │ • Pcm16       │      │  (WSOLA f32)  │         │ Generator      │
        │ • G711 (u/A)  │      │ • accelerate  │         │ • RFC 3389 SID │
        │ • Opus (opt)  │      │ • preemptive  │         │ • 1B Opus DTX  │
        │   PLC + FEC   │      │ • merge fade  │         │ • seeded PRNG  │
        └───────┬───────┘      └───────┬───────┘         └────────┬───────┘
                └──────────────────────┼──────────────────────────┘
                                       ▼
                        SyncBuffer (10 ms pull ticks)
                                       │
                  ┌────────────────────┴────────────────────┐
                  ▼                                         ▼
     get_audio(now, out: &mut [f32])                  NetEqStats
                                              to_stats_update() -> rtci
                                              AudioReceiverStatsUpdate
```

### Core Components

| Module | File | Responsibilities |
|---|---|---|
| Controller | `rtci-audio/src/neteq/mod.rs` | `NetEq<D>`, `NetEqConfig`, `PlayoutDecision`, 10 ms `get_audio`, sync buffer, `rebase(now)`, W3C `set_minimum_delay` (`jitterBufferTarget`). |
| Packet Buffer | `rtci-audio/src/neteq/packet_buffer.rs` | Wrap-safe 32-bit RTP timestamp unwrapping (`BTreeMap<u64, BufferedPacket>`), duplicate/late discard, RFC 3389 CN (`PT 13`) + 1-byte Opus DTX classification, in-band FEC lookahead (`peek_next_for_fec`). |
| Delay Manager | `rtci-audio/src/neteq/delay_manager.rs` | Sliding-window relative arrival delay tracker (`2 s` window), exponentially-forgotten delay histogram (`forget_factor = 0.983`, `start_forget_weight = 2.0`), 97th-percentile quantile estimator, reorder margin, bounded `[min_delay, max_delay]`, ICE path `rebase()`. |
| Time Stretch | `rtci-audio/src/neteq/time_stretch.rs` | Pitch-synchronous WSOLA on interleaved `f32` PCM: normalized cross-correlation pitch search (`50–500 Hz`), Hanning overlap-add `accelerate` (removes 1 pitch period) and `preemptive_expand` (inserts 1 pitch period), plus 5 ms raised-cosine `merge` crossfade. |
| Comfort Noise | `rtci-audio/src/neteq/cng.rs` | Deterministic XorShift64 PRNG, RFC 3389 SID level (`-dBov`) and reflection-coefficient AR(1) spectral shaping, quiet background floor tracking for 1-byte Opus DTX, silent concealment classification (`SILENT_RMS_THRESHOLD = 1e-3`). |
| Decoders | `rtci-audio/src/neteq/decoder.rs` | `AudioDecoder` trait + `Pcm16Decoder` (pitch-repeating decaying PLC), `G711Decoder` (PCMU/PCMA 8 kHz), and `OpusNetEqDecoder` (`feature = "opus"`, wrapping `opus-rs` native decode, `decode_fec`, `decode_plc`, and RFC 6716 LBRR inspection). |
| Statistics | `rtci-audio/src/neteq/stats.rs` | `NetEqStats` tracking all W3C `RTCInboundRtpStreamStats` audio/jitter-buffer/FEC counters plus `to_stats_update()` (`feature = "engine"`) and `AudioReceiver::report_neteq_stats` / `NetEqAudioReceiver` in `rtci-audio/src/engine.rs`. |

### Opus FEC / PLC / DTX Extensions (`rtci-audio/src/opus.rs`)

Under `feature = "opus"` (pure-Rust `opus-rs`):

- `OpusEncoder::set_inband_fec(bool)` / `inband_fec()` / `set_packet_loss_perc(u8)` / `packet_loss_perc()`
- `OpusEncoder::set_dtx(bool)` / `dtx()` / `in_dtx()`
- `OpusDecoder::decode_plc(frame_samples) -> Result<Vec<i16>, MediaError>` (and `decode_plc_f32`)
- `OpusDecoder::decode_fec(next_packet, frame_samples) -> Result<Vec<i16>, MediaError>` (and `decode_fec_f32`)
- `opus_packet_has_fec(packet: &[u8]) -> bool` (RFC 6716 §4.2.1 SILK/Hybrid LBRR inspection, matching WebRTC's `WebRtcOpus_PacketHasFec`).

---

## WebRTC NetEQ Parity Ledger

Each behavioral area in WebRTC's `modules/audio_coding/neteq/` test suite is mapped to an
executable, deterministic, WASM-compatible test in `rtci-audio/src/neteq/neteq_test.rs` (and
`rtci-audio/src/opus.rs`):

| WebRTC NetEQ Reference Suite | Behavior Verified | `rtci-audio` Test Case |
|---|---|---|
| `neteq_unittest.cc` (`InsertPacketAndGetAudio`) | Steady-state 20 ms in-order playout, zero concealment, low target delay, accurate RMS & energy stats | `steady_state_in_order_packets_have_zero_concealment_and_low_target_delay` |
| `neteq_unittest.cc` (`ExpandAndMerge`) | Single-packet and 60 ms burst loss -> `Expand` PLC followed by smooth click-free `Merge` crossfade, exact `concealment_events` & `concealed_samples` | `single_and_burst_packet_loss_expand_then_merge_without_clicks` |
| `neteq_unittest.cc` (`LongExpand`) | Prolonged outage PLC decays exponentially to silence and increments `silent_concealed_samples` | `long_outage_plc_decays_to_silent_concealment` |
| `accelerate_unittest.cc` (`Process`) | Pitch-synchronous WSOLA `accelerate` preserves phase continuity on periodic tones; `NetEq` drains excess backlog (`removed_samples_for_acceleration > 0`) | `wsola_accelerate_and_preemptive_expand_preserve_periodic_tone_phase`, `clock_drift_and_buffer_growth_trigger_accelerate` |
| `preemptive_expand_unittest.cc` (`Process`) | Pitch-synchronous WSOLA `preemptive_expand` stretches audio smoothly; raising `jitterBufferTarget` grows buffer without PLC (`inserted_samples_for_deceleration > 0`) | `wsola_accelerate_and_preemptive_expand_preserve_periodic_tone_phase`, `buffer_underrun_threat_triggers_preemptive_expand` |
| `merge_unittest.cc` | Raised-cosine crossfade eliminates step clicks across `Expand`/`Cng` -> `Normal` boundaries | `wsola_accelerate_and_preemptive_expand_preserve_periodic_tone_phase`, `single_and_burst_packet_loss_expand_then_merge_without_clicks` |
| `delay_manager_unittest.cc` (`Histogram`, `Quantile`, `BaseMinimumDelay`) | 97th-percentile histogram adaptation under 100 ms jitter, reordering detection, forgetting-factor decay when calm, `[min_delay, max_delay]` clamping | `delay_manager_adapts_to_jitter_reordering_and_calms_down` |
| `packet_buffer_unittest.cc` (`TimestampWraparound`, `Duplicates`, `Late`) | 32-bit RTP timestamp wraparound across `u32::MAX -> 0`, out-of-order reassembly, duplicate & late packet discard | `timestamp_wraparound_out_of_order_reassembly_and_duplicate_discard` |
| RFC 8445 §12.2 (`rebase`) | ICE candidate-pair switch (+600 ms latency shift) re-anchors delay tracking without inflating target delay to `max_delay` or dropping packets | `ice_path_change_rebase_prevents_false_jitter_spike` |
| `neteq_unittest.cc` (`ComfortNoise`, `Dtx`) | RFC 3389 `PT 13` SID parsing (`-dBov` + reflection coefficient), 1-byte Opus DTX entry into `Cng`, `silent_concealed_samples`, smooth `Merge` resume | `rfc3389_comfort_noise_and_dtx_enter_cng_and_resume_cleanly`, `one_byte_dtx_packet_enters_cng_and_resumes_speech`, `opus_dtx_end_to_end_enters_cng_and_resumes_speech` |
| `neteq_unittest.cc` (`OpusFec`) | Opus in-band LBRR FEC lookahead recovers 5% and 10% packet loss (`PlayoutDecision::Fec`), tracks `in_band_fec_packets_received`, `in_band_fec_bytes_received`, `fec_packets_discarded` | `opus_inband_fec_recovers_5pct_and_10pct_loss`, `opus_100ms_jitter_and_5pct_loss_with_fec_reduces_concealment`, `opus::tests::inband_fec_and_plc_recover_lost_frames` |
| G.711 narrowband pipeline | 8 kHz PCMU (`PT 0`) and PCMA (`PT 8`) 10 ms / 20 ms playout with PLC + `Merge` | `g711_pcmu_and_pcma_8khz_pipeline` |
| W3C `RTCInboundRtpStreamStats` wiring | All 16 NetEQ W3C fields populated in `AudioReceiverStatsUpdate` and `NetEqAudioReceiver` | `jitter_100ms_and_5pct_loss_trace_bounded_delay_and_concealment`, `engine_neteq_audio_receiver_and_rtp_packet_push` |
| Browser interop cell (5% loss + 100 ms jitter) | Real browser Opus stream over `tc netem delay 60ms 50ms loss 5%` (`open-a` `1:5`) decoded through `NetEq<OpusNetEqDecoder>`, W3C stats fed to `RTCPeerConnection`, concealment & delay annotated | `scripts/test-env/interop/scenarios.spec.mjs` (`audio NetEQ: Opus at 5% loss and 100 ms jitter with concealment measured`) |

---

## Measured Metrics on Deterministic Impairment Traces

All traces run deterministically at 48 kHz mono (20 ms packets, 10 ms playout ticks) using the
built-in reproducible traces in `rtci-audio/src/neteq/neteq_test.rs`:

| Scenario | Raw Packet Loss | Target Delay (Final / Mean) | Mean Jitter Buffer Delay | In-Band FEC Recovered | Concealment Ratio | Concealment Events | WSOLA Samples (Accel / Decel) |
|---|---:|---:|---:|---:|---:|---:|---:|
| **100 ms uniform jitter + 5% loss (PCM16, no FEC, 10 s / 500 pkts)** | 3.60% (18/500) | 139.5 ms / 141.2 ms | 159.6 ms | N/A | **4.42%** | 21 | 5,850 / 10,050 |
| **100 ms uniform jitter + 5% loss (Opus + in-band FEC, 10 s / 500 pkts)** | 4.40% (22/500) | 138.8 ms / 140.7 ms | 154.6 ms | **18 / 22 (81.8%)** | **2.10%** | 8 | 6,784 / 11,985 |
| **5% loss, 0 ms jitter (Opus + in-band FEC, 40 ms min delay, 6 s / 300 pkts)** | 5.33% (16/300) | 40.0 ms / 40.0 ms | 38.8 ms | **14 / 16 (87.5%)** | **1.00%** | — | — |
| **10% loss, 0 ms jitter (Opus + in-band FEC, 40 ms min delay, 6 s / 300 pkts)** | 9.00% (27/300) | 40.0 ms / 40.0 ms | 34.7 ms | **24 / 27 (88.9%)** | **1.33%** | — | — |

Key observations:

- Under **100 ms uniform jitter + 5% loss**, the 97th-percentile delay estimator converges cleanly
  to `~139 ms` target delay (`~155–160 ms` mean residency delay, well within the `400 ms` cap)
  while holding late drops to 2–4 packets during initial warmup.
- Enabling **Opus in-band FEC (LBRR)** recovers **81.8%–88.9%** of lost packets, cutting the
  concealment ratio by **>2x** under 100 ms jitter + 5% loss (`4.40% -> 2.10%`) and by **5–7x**
  on steady links under 5%–10% loss (`5.33% -> 1.00%`, `9.00% -> 1.33%`).
