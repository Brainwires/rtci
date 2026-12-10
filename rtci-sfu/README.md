# rtci-sfu

A sans-I/O Selective Forwarding Unit (SFU) library built on [`rtci`](https://crates.io/crates/rtci).

## Features

- **Pure sans-I/O core (`#![forbid(unsafe_code)]`)**: drive rooms, forwarding, layer selection, and RTP rewriting from any runtime or event loop.
- **Multi-room, multi-publisher rooms (`room`)**: independent rooms, multiple simultaneous publishers per room, selective track subscriptions, mute/pause controls.
- **Simulcast + SVC layer routing (`layers`)**: bitrate-based target selection with immediate downgrade, hysteresis-gated upgrade, manual pinning, and SVC spatial/temporal target selection.
- **Continuous stream rewriting (`rewrite`, `vp8`, `vp9`, `dd`)**: seamless RTP sequence number, timestamp, VP8 PictureID/TL0PICIDX, VP9 PictureID/TL0PICIDX, and AV1 Dependency Descriptor `frame_number` rewriting across layer switches and skipped SVC frames.
- **Active speaker detection (`speaker`)**: RFC 6464 `AudioLevelExtension` EMA smoothing with VAD gating, hold-time hysteresis, and top-N speaker ranking.
- **Multi-track GCC BWE allocation (`bwe`)**: priority-weighted bandwidth allocation across subscribed video tracks with audio reservation and graceful pause/resume.
- **Zero-SDP cross-node cascading (`cascade`)**: SFU-to-SFU encrypted DTLS/SRTP/SCTP trunk built on `RTCPeerConnection::direct_api()` with RTP/PLI forwarding and control DataChannel messaging.
- **Optional adapters**:
  - `whip` (default): framework-free WHIP/WHEP HTTP handler (`http::SfuHttp`) over `rtci-whip`.
  - `driver`: single-port UDP driver (`driver::SfuDriver`) over any `rtci-stream-driver::runtime::Runtime`.
  - `shard`: multi-core `ShardPool` shared-socket (`UfragMux`) SFU host (`shard::ShardSfuHost`).

## License

Dual-licensed under MIT or Apache-2.0, at your option.
