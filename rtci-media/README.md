# rtci-media

Media samples and container I/O for WebRTC: a codec-agnostic `Sample` (one encoded frame
with its duration and timestamp), readers and writers for IVF (VP8, VP9, AV1), Ogg (Opus)
and H.264 / H.265 Annex B streams, the frame-level API (`frame`: encoded frames to RTP packets
and back, with simulcast and SVC layer signalling), and the audio and video helpers the examples
use. It does not encode, decode, capture or play media.

## Specifications

- RFC 6184 and RFC 7798, the H.264 and H.265 NAL unit structure the Annex B readers split on
- The IVF and Ogg container formats (not IETF payload formats)
- `frame`: RFC 7741 (VP8), RFC 9628 (VP9), the AV1 RTP payload specification and its Dependency
  Descriptor (appendix A), RFC 6184 (H.264), RFC 7798 (H.265), RFC 7587 (Opus), RFC 3550 and
  RFC 3551 (timestamps, marker bit), W3C webrtc-svc (scalability modes)

Clause-by-clause status, with the test that proves each clause: [rfc6184](../docs/conformance/audit/rfc6184.md), [rfc7798](../docs/conformance/audit/rfc7798.md).

## Use

`Sample` goes to a sample-based track of the root crate (`rtci`), whose packetizers in
`rtci-rtp` make the RTP payloads. `io` has the readers and writers
(`io::ivf_reader::IVFReader`, `io::ogg_reader::OggReader`, `io::h26x_reader::H26xReader`, and
their writers); the root crate's `play-from-disk-*` and `save-to-disk-*` examples use them.

`frame::FramePacketizer` turns one encoded frame into the RTP packets of one stream (payload
descriptor, sequence numbers, timestamp on the codec's clock, marker bit, Dependency
Descriptor); `frame::FrameAssembler` takes a received stream's packets in any order and gives
complete frames back, waiting for retransmissions and asking for key frames after a loss. The
root crate's `rtci::frame` binds both to a peer connection's senders and receivers. Design and
stability: [docs/media.md](../docs/media.md).

## Sans-I/O

The readers and writers work on any `std::io::Read` / `Write` the caller gives them; the crate opens no file or socket itself and reads no clock. The frame API is given the time, the first sequence number and the timestamp offset by its caller.

## Licence

Licensed under either of the [MIT licence](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.

This crate is part of the [`rtci`](../README.md) workspace, which descends from
[webrtc-rs/rtc](https://github.com/webrtc-rs/rtc) and is developed independently;
[FORK.md](../FORK.md) lists what it carries over upstream. Upstream's licence and copyright
notices are retained.
