# rtci-video

The video pipeline of the `rtci` WebRTC engine: sans-I/O, pure Rust by default.

Phase one, here, is the receive side, codec-agnostic: RTP packets in; frames assembled per
payload format (VP8, VP9, AV1, H.264, H.265), their references found (VP8 temporal layers,
VP9 flexible and non-flexible modes, the Dependency Descriptor, sequence numbers), held until
decodable and released at their render time (libwebrtc's jitter estimator, timestamp
extrapolator and timing model); key frames asked for (PLI) when the picture is lost; the W3C
video statistics (`framesDecoded`, `freezeCount`, `jitterBufferDelay`, ...) measured and handed
to the engine's `getStats()`. Decoding is the application's, behind the `VideoDecoder` trait.

The send side (phase three, `send::SendPipeline`, `engine::VideoSender`): pictures in, RTP
packets out. It follows the engine's target (`RTCRtpSender::target_bitrates`: the estimate less
the retransmission reserve) with the encoder's own minimum respected, stops encoding while the
target is 0 (the pacer's pause) and starts again with a key frame, serves key-frame requests
(PLI, FIR, the pacer's discards) at most once per two round trips of the last key frame (RFC
5104 3.5.1), and lowers resolution or frame rate when the target falls under what the format
needs, as the W3C `degradationPreference` says (default `balanced`), never above the size the
peer's `a=imageattr` permits (RFC 7742 section 6). `SendConfig::chrome()`
has libwebrtc's choices where they differ. Encoder-driven simulcast, SVC and the rate allocators
are not built yet: an application with its own encoder sends simulcast and SVC through the
engine's frame-level API (`rtci::frame`, `docs/media.md`), which this crate does not need.

Codecs (phase two), all opt-in; the default build decodes no video:

- `vp8`: VP8 decode and encode in pure Rust (`vp8-decoder` / `vp8-encoder`, pinned to `=0.1.3`;
  checked bit-exact on the WebM test vectors and against libvpx, real time to 720p, fuzzed).
  Opt-in until the owner decides on these weeks-old crates (docs/video-pipeline.md 4.7). An
  application that ships a binary built with `vp8` must include, with its licence notices, the
  BSD-3-Clause notice of the RFC 6386 reference decoder (Google) found in the crates' `NOTICE`
  files.
- `av1`: AV1 (`rav1d` / `rav1e` without assembly): decode real time to 720p30, encode not real
  time. **With rav1d 1.1.0 a malformed AV1 frame aborts the whole process** (a panic inside
  rav1d's C API that nothing can catch; rav1d issue 1497, fixed upstream but unreleased), and it
  leaks about 50 to 100 bytes a frame (rav1d issue 1522). Use it only for trusted senders, or
  with `isolation`.
- `libvpx` (VP8, VP9), `dav1d` (AV1) and `openh264` (H.264 with Cisco's binary): C libraries
  loaded at run time, so the build needs none of them; the application installs libvpx or
  libdav1d, or obtains Cisco's OpenH264 binary under Cisco's conditions (see `codec::openh264`).
  libvpx 1.12.0 to 1.17.0 (the releases the binding was checked against; any other is refused
  by name).
  For AV1 from untrusted peers, `dav1d` is the robust decoder.
- `isolation`: runs a decoder in a child process, so a decoder that aborts, crashes or hangs
  costs one frame instead of the application.

## Feature flags

| Feature | Default | What it adds | What it needs |
|---|---|---|---|
| `engine` | yes | `engine::VideoReceiver` / `engine::VideoSender`, the glue to an `rtci` peer connection | `rtci` (pure Rust apart from its default crypto provider, ring) |
| `vp8` | no | `codec::vp8`: VP8 decode and encode in pure Rust (`vp8-decoder` / `vp8-encoder`, `=0.1.3`) | nothing |
| `av1` | no | `codec::av1`: AV1 decode (`rav1d`) and encode (`rav1e`), no assembly | nothing; see the warning above |
| `isolation` | no | `codec::isolated`: a decoder in a child process | nothing (starts a process when asked) |
| `libvpx` | no | `codec::libvpx`: VP8 / VP9 with libvpx, loaded at run time | libvpx 1.12 to 1.17 installed, at run time only |
| `dav1d` | no | `codec::dav1d`: AV1 decode with libdav1d, loaded at run time | libdav1d installed, at run time only |
| `openh264` | no | `codec::openh264`: H.264 with Cisco's OpenH264 binary, loaded at run time | Cisco's binary (checked against Cisco's SHA-256 list), at run time only |

No feature of this crate compiles C or links a system library, so docs.rs documents every
feature; the only C in the build is what `rtci` itself brings with `engine` (its default crypto
provider, ring, builds its own C and assembly and needs no system library). Without `engine` the crate does not depend on
`rtci` at all (the pipelines take and give plain RTP packets).

See `docs/video-pipeline.md` in the repository for the design, the phases and what was
measured.

Licence: MIT OR Apache-2.0.
