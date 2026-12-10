# rtci-audio

Device-independent, sans-I/O WebRTC audio pipeline for [`rtci`](https://crates.io/crates/rtci).

## Modules

- **`frame`**: `AudioFrame` (mono 48 kHz `f32`/`i16` PCM) and multi-channel `downmix`.
- **`source`**: `AudioSource` / `AudioSink` / `DeviceInfo` traits plus synthetic `ToneSource`, `NullSink`, and simulated acoustic `SimRoom`.
- **`resample`**: arbitrary sample-rate conversion to/from 48 kHz.
- **`processing`**: `AudioProcessor`, `Passthrough`, `ProcessingConfig`, and opt-in `aec3` (`Aec3` via pure-Rust `sonora` AEC3/NS/AGC2).
- **`duplex`**: full-duplex call audio path (`AudioDuplex`, `PlayoutBuffer`, `DuplexStats`).
- **`selftest`**: synthetic echo-return-loss enhancement (ERLE) self-test (`echo_test`, `duplex_echo_test`, `EchoReport`).
- **`jitter`**: adaptive `AudioJitterBuffer` with sequence-order playout, `rebase()` on ICE path change (RFC 8445 §12.2), and `next_release()`.
- **`g711`**: ITU-T G.711 PCMU (μ-law) and PCMA (A-law) codecs.
- **`dtmf`**: RFC 4733 `telephone-event` encoding, decoding, and sender helper.
- **`vad`**: RFC 6464 `AudioLevelExtension` dBov level computation and energy VAD.
- **`opus`** (opt-in feature `opus`): pure-Rust Opus encode/decode (`opus-rs`).
- **`audio_io`** (opt-in feature `audio-io`): OS microphone/speaker I/O (`cpal` + lock-free `rtrb`).
- **`engine`** (opt-in feature `engine`): `AudioSender` / `AudioReceiver` glue over `rtci`.

## License

Dual-licensed under MIT or Apache-2.0, at your option.
