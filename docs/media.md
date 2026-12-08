# The frame-level media API

rtci is a transport: it never encodes, decodes, captures or plays media. Until this API an
application wrote RTP packets (`RTCRtpSender::write_rtp`) and read RTP packets
(`RTCMessage::RtpPacket`), and had to packetize, reassemble and recover from loss itself. The
frame-level API takes whole **encoded frames** and gives whole encoded frames back. The encoder
and decoder stay the application's (bring your own: a hardware encoder, libvpx, an Opus
encoder, an end-to-end encrypted payload); `rtci-video` adds codecs, rate control and a full
video receiver on top of the engine, and is not needed for this.

| Layer | Where | What |
|---|---|---|
| Frame types, packetizer, assembler | `rtci_media::frame` (re-exported as `rtci::frame`) | sans-I/O, no engine: frames to RTP packets of one stream and back |
| Engine binding | `rtci::frame::FrameSender`, `rtci::frame::FrameReceiver` | bound to a negotiated `RTCRtpSender` / `RTCRtpReceiver`: payload types, SSRCs, RIDs, extension ids and RTCP feedback read from the negotiation |
| Full video pipeline | `rtci-video` (`ReceivePipeline`, `SendPipeline`, `engine::VideoReceiver` / `VideoSender`) | reference finder, playout timing, decode queue, statistics, rate control, degradation, opt-in codecs |

## Sending

```rust,ignore
use rtci::frame::{EncodedFrame, FrameCodec, FrameSender};

// After the answer is applied (the negotiated codec, payload type and encodings are known):
let mut video = FrameSender::new(&mut pc, sender_id)?;
assert_eq!(video.codec(), FrameCodec::Vp8);

// Each encoded frame, with its media time on the codec's clock (90 kHz for video):
let ts = FrameCodec::Vp8.ticks(capture_time - first_capture);
video.write_frame(&mut pc, now, 0, &EncodedFrame::new(bitstream, ts).with_keyframe(key))?;

// Every peer-connection event: a PLI / FIR from the peer, or the engine's own request (a
// pacer discard) names the encodings that want a key frame next.
for encoding in video.key_frames_requested(&event) { encoder[encoding].force_key_frame(); }

// What each encoder aims for (the congestion controller's target, divided by priority and
// maxBitrate; 0 is a pause):
for (encoding, bps) in video.target_bitrates(&mut pc) { encoder[encoding].set_bitrate(bps); }
```

`FrameSender::new` reads the sender's first negotiated codec the API handles, its payload
type, each encoding's SSRC and RID, the Dependency Descriptor's extension id when negotiated,
and each encoding's `scalabilityMode`. It sizes packets to `DEFAULT_RTP_MTU` (1200) less what
the engine may add (`RTCRtpSender::max_packet_expansion`: MID, RID, transport-wide sequence
number, abs-send-time, ...), and less the Dependency Descriptor it writes itself. Sequence
numbers, timestamp offsets and the descriptor's frame numbers start random (RFC 3550 section
5.1). H.264, H.265 and Opus are packetized with the connection's payloader (H.264's negotiated
`packetization-mode`), VP8 as the connection's behaviour profile cuts it (partitions by
default, libwebrtc's form under `Chrome`).

Without the engine, `FramePacketizer::new(codec, PacketizerConfig::new(ssrc, payload_type))`
does the same for one stream; its `packetize(&frame)` returns the packets to send however the
application sends them.

### What each codec gets

| Codec | Frame given | Payload format | Timestamp | Marker | Key frame |
|---|---|---|---|---|---|
| Opus | one Opus packet | RFC 7587: one packet, never fragmented | 48 kHz | first packet after a silence (`with_talkspurt_start`, RFC 3551 4.1) | n/a |
| VP8 | one frame from its frame tag | RFC 7741: descriptor with PictureID; `TID`/`Y`/`TL0PICIDX` with temporal layers; `N` for discardable frames | 90 kHz | last packet of the frame | frame tag `P` = 0 |
| VP9 | one layer frame | RFC 9628: descriptor; layer indices, `P_DIFF`s and, on key pictures, the scalability structure (flexible mode) with SVC | 90 kHz | last packet of the picture's last layer frame | `P` = 0 on the base layer |
| AV1 | one temporal unit, or one layer's frame of it, OBUs with size fields | AV1 RTP specification: aggregation header (`Z`, `Y`, `W`, `N`), no layer mixing in a packet; the Dependency Descriptor whenever it is negotiated | 90 kHz | last packet of the temporal unit | `N` (new coded video sequence) |
| H.264 | one access unit, Annex B | RFC 6184: single NAL unit, STAP-A, FU-A (mode 1; mode 0 and 2 from the negotiation) | 90 kHz | last packet of the access unit | IDR slice |
| H.265 | one access unit, Annex B | RFC 7798: single NAL unit, AP, FU | 90 kHz | last packet of the access unit | IRAP slice |

`EncodedFrame::timestamp` is the frame's media time from any origin; the packetizer adds its
stream's random offset. All frames of one picture (every spatial layer, every simulcast
encoding) carry the same value.

## Simulcast

Simulcast is one RTP stream per encoding (RFC 8853): the sender's `getParameters().encodings`
with their RIDs and SSRCs. The application encodes each picture once per encoding (at that
encoding's `scaleResolutionDownBy` / `maxBitrate` / `maxFramerate`) and writes each frame to its
encoding: `write_frame(&mut pc, now, index, &frame)` or `write_frame_to_rid(.., "h", ..)`. The
engine stamps the MID and RtpStreamId header extensions on every packet from the SSRC (RFC
8852 section 3.3, RFC 9143 section 15), pauses an inactive encoding (RFC 8853 section 5.2, RFC
7728) and divides the congestion controller's target among the encodings by priority and
`maxBitrate` (`target_bitrates`). Key-frame requests name the RID (`OnKeyFrameRequest`'s
`rid`), so only that encoding's encoder is asked.

The `S` modes of webrtc-svc (simulcast in one RTP stream, VP9 and AV1) are SVC below.

## SVC

`FrameSender::set_scalability_mode(&mut pc, encoding, Some(mode), Some((width, height)))` (or
`FramePacketizer::set_scalability_mode`) sets an encoding's W3C webrtc-svc `scalabilityMode`
and reports it to the sender, so `getParameters()` returns the mode configured (webrtc-svc
3.2.3). An encoding whose `scalabilityMode` was set by `setParameters` or `addTransceiver` before
binding is configured by `FrameSender::new`. Then every frame given carries its layer:

```rust,ignore
use rtci::rtp::codec::svc::{ScalabilityMode, ScalabilityPattern};

let mode = ScalabilityMode::L3T3;
video.set_scalability_mode(&mut pc, 0, Some(mode), Some((1280, 720)))?;
let mut pattern = ScalabilityPattern::new(mode);
// For each picture, one frame per spatial layer, lowest first:
for layer in pattern.next_picture(key_requested) {
    let bitstream = encoder.encode_layer(&picture, &layer); // the application's encoder
    video.write_frame(&mut pc, now, 0, &EncodedFrame::new(bitstream, ts).with_layer(layer))?;
}
```

`ScalabilityPattern` (in `rtci-rtp`) gives each frame's spatial and temporal layer, what it
predicts from and its decode target indications for every mode of the webrtc-svc table; an
encoder with a structure of its own fills the same `LayerFrame` itself. What goes on the wire:

| Codec | Modes | Signalling |
|---|---|---|
| VP8 | temporal only (`L1T2`, `L1T3`) | RFC 7741 `TID`, `Y`, `TL0PICIDX`, `N` |
| VP9 | every mode | RFC 9628 flexible mode: `SID`, `TID`, `U`, `D`, `Z`, `P_DIFF`; the scalability structure with the layers' resolutions on each key picture; one marker per picture |
| AV1 | every mode | the Dependency Descriptor: its structure (templates, decode targets, chains, resolutions) on the first packet of each key picture, three bytes per packet otherwise; active decode targets with `set_active_decode_targets` |
| H.264, H.265 | temporal only | the Dependency Descriptor, when negotiated (no layer fields in the payload formats here) |

The Dependency Descriptor is written when its extension is negotiated (it is in the engine's
default header extensions) on AV1 streams and on streams with a scalability mode; a forwarder
that cannot read the payload (SFrame, webrtc-svc section 4) routes layers by it.

What is not here: the per-layer **rate allocation** inside one encoding (libwebrtc's
`SvcRateAllocator`, `SimulcastRateAllocator`) is the encoder's: the API gives each encoding's
target, and an SVC encoder splits it among its layers. `rtci-video`'s `SendPipeline` drives one
encoder for one encoding; encoder-driven simulcast and SVC there are later work (#103). The RTP
header extension `video-layers-allocation` (what an SFU announces) is not written by this API.

## Receiving

```rust,ignore
use rtci::frame::{AssemblerConfig, FrameReceiver};

let mut remote = FrameReceiver::new(&mut pc, receiver_id, AssemblerConfig::default())?;
// Every RTCMessage::RtpPacket(track, packet) of its track:
remote.handle_rtp(now, &packet);
while let Some(frame) = remote.poll_frame() {
    decoder.decode(&frame.data, frame.keyframe, frame.follows_loss);
}
// After each input and when remote.poll_timeout() is due: give gaps up, send PLI / FIR.
remote.poll(&mut pc, now)?;
```

One `FrameAssembler` per SSRC (each simulcast stream is its own). It is deliberately small, a
"jitter buffer lite":

- **Order and completeness.** Frames leave in sequence-number order, each complete: from the
  packet that starts it (payload descriptor `S` / `B`, Dependency Descriptor `start_of_frame`,
  for H.264 / H.265 / AV1 without the descriptor the packet after another frame's last) to the
  packet that ends it (marker, VP9 `E`, `end_of_frame`), with every sequence number between.
  Packets may arrive in any order; duplicates and late packets are dropped and counted;
  padding-only packets fill sequence numbers.
- **NACK interplay.** A gap is waited for: two round trips plus 20 ms once the round trip is
  known (`set_rtt`), 200 ms before, at most 1 s (audio: 40 ms). Meanwhile the engine's NACK
  generator (default interceptors, `nack` negotiated) asks for the missing packets and folds
  each retransmission (RTX, RFC 4588) back into the stream, which fills the gap. A full buffer
  (`max_packets`, 1024) gives the oldest gap up at once.
- **Loss.** A gap given up drops the frames it broke. For video, frames are delivered again from
  the next key frame on, and a key-frame request goes out at once and then every two round trips
  (500 ms before one is known) until it arrives: a PLI where the peer negotiated `nack pli`,
  otherwise a FIR where it negotiated `ccm fir` (RFC 4585 section 6.3.1, RFC 5104 section
  4.3.1). A stream that starts on a delta frame is asked for a key frame the same way. Audio
  frames after a gap are delivered at once with `follows_loss` set, for concealment.
- **Metadata.** Each `ReceivedFrame` has its RTP timestamp, sequence numbers, arrival, key-frame
  flag, spatial and temporal layer (VP8 / VP9 descriptor or Dependency Descriptor), the marker
  (end of picture) and the Dependency Descriptor read with the stream's structure.

Not here, on purpose: a reference finder (a lost frame of a discardable temporal layer still
waits for a key frame), playout timing and a decode queue. `rtci-video`'s `ReceivePipeline` has
them, with libwebrtc's timing model and the W3C video statistics.

## Moving from `write_rtp` and `SampleBuilder`

| Before | With the frame API |
|---|---|
| `new_packetizer(now, mtu, pt, ssrc, codec.payloader()?, new_random_sequencer(), clock_rate)` then `packetize(now, &data, samples)` and `write_rtp` per packet | `FrameSender::new(&mut pc, sender)` once, `write_frame(&mut pc, now, 0, &EncodedFrame::new(data, ts))` per frame |
| `SampleBuilder::new(max_late, H264Packet::default(), 90_000)` with `push` / `pop` | `FrameReceiver::new(&mut pc, receiver, AssemblerConfig::default())`, `handle_rtp` / `poll_frame`, `poll` for PLI |
| PLI / FIR handled by hand (match `PictureLossIndication` in `RTCMessage::RtcpPacket`) | `key_frames_requested(&event)` (sender), `poll` (receiver) |

The old calls stay: the frame API is built on them.

## Stability

This is a 1.0 API (issue 119). The guarantees:

- `EncodedFrame`, `FrameInfo`, `ReceivedFrame`, `PacketizerConfig`, `AssemblerConfig`,
  `AssemblerStats`, `KeyFrameRequest`, `KeyFrameReason` and `FrameCodec` are `#[non_exhaustive]`:
  fields and codecs can be added without a breaking change. Build them with their constructors
  and `with_*` methods.
- The behaviour each method documents (frame boundaries, marker, timestamps, the waits and the
  key-frame policy) is the contract; a change to it is a breaking change in the CHANGELOG.
- The defaults (waits, intervals, buffer size, MTU) may be tuned in a minor release, with a
  CHANGELOG entry and the reason; set them explicitly to pin them.

## Tests

- `rtci-media/src/frame/frame_test.rs`: packetize, marshal, unmarshal, assemble for every codec
  (VP8, VP9, AV1 with and without the Dependency Descriptor, H.264, H.265, Opus), with sequence
  number and timestamp wrap; MTU, marker and timestamp checks on every packet.
- `rtci-media/src/frame/layers_test.rs`: VP8 L1T3, VP9 L3T3 and AV1 L3T3 frames leave with their
  layers and come back with them (descriptor fields, the Dependency Descriptor and its structure
  with the layers' resolutions, one marker per picture); active decode targets; three simulcast
  streams; refusals.
- `rtci-media/src/frame/assembler_test.rs`: in virtual time, reordering, a gap filled by a
  retransmission within the wait, a gap given up (frames dropped until a key frame, requests
  repeated at the interval), a stream starting on a delta frame, duplicates and late packets,
  audio gaps, padding, H.264 resynchronisation after losing a frame's first packet, a full
  buffer.
- `tests/frame_api_rtc2rtc.rs`: two peer connections in virtual time; three simulcast encodings
  of frames written with `FrameSender` arrive whole through `FrameReceiver`; a loss on one layer
  without RTX brings a PLI whose `OnKeyFrameRequest` names that layer only, and the stream
  resumes from the key frame written next.

Browser cells (rtci sending 3-layer simulcast and L3T3 SVC that Chromium decodes and switches
between) belong to the test environment's matrix and are not built yet (#103's acceptance).
