# Migrating from C++ `libwebrtc` to `rtci-c` + `rtci-video` + `rtci-audio`

Embedding Google's C++ `libwebrtc` typically pulls in a 12+ MiB C++ binary, `depot_tools` / GN /
Ninja build scripts, internal thread pools (`network_thread`, `worker_thread`, `signaling_thread`),
and a large C++ memory-safety attack surface.

`rtci` replaces that stack with:

- **`rtci-c`** ([`rtci-c/README.md`](../../rtci-c/README.md)): a panic-safe, opaque-handle C11 /
  C++17 static or shared library (`RTCI_ABI_VERSION 1`) with standard CMake `find_package(rtci)` and
  `pkg-config` integration, zero hidden threads, and a `#![forbid(unsafe_code)]` Rust protocol core.
- **`rtci-video`** ([`rtci-video/README.md`](../../rtci-video/README.md)): optional native video
  jitter buffer, playout timing, simulcast/SVC rate allocators, A/V lip-sync, and runtime-probed
  hardware codecs (VideoToolbox, VA-API, NVENC/NVDEC, Media Foundation).
- **`rtci-audio`** ([`rtci-audio/README.md`](../../rtci-audio/README.md)): optional pure-Rust Opus,
  WebRTC AEC3/NS/AGC2, adaptive NetEQ jitter buffer, and G.711/DTMF.

## Why Teams Switch from `libwebrtc`

| Dimension | C++ `libwebrtc` | `rtci-c` + `rtci` 1.4+ |
|---|---|---|
| Build system | `depot_tools`, `gclient`, GN, Ninja, custom Clang/libstdc++ | `cargo build -p rtci-c --release` + standard CMake / `pkg-config` |
| Memory safety | Manual C++ memory management across SDP/ICE/DTLS/SRTP/SCTP | `#![forbid(unsafe_code)]` across all protocol crates; thin audited FFI boundary ([memory-safety.md](../memory-safety.md)) |
| Threading & I/O | 3+ mandatory internal threads + hidden sockets | Pure sans-I/O: bring your own `epoll` / `kqueue` / IOCP / `io_uring` loop |
| Security | DTLS 1.2/1.3 (BoringSSL) | DTLS 1.3 + **post-quantum `X25519MLKEM768` / `SecP384r1MLKEM1024`**, RFC 9266 `rtci_pc_channel_binding()`, verified heap+stack key erasure |
| Idle footprint | Multi-MB per process + thread stacks | `27.1 KiB/peer` idle RSS at 5,000 concurrent peers |

## API Mapping: `libwebrtc` C++ -> `rtci-c` C11/C++17

| `libwebrtc` (`webrtc::PeerConnectionInterface`) | `rtci-c` (`rtci.h`) |
|---|---|
| `CreatePeerConnectionOrError(config, deps)` | `rtci_config_new()` + `rtci_config_add_ice_server(...)` + `rtci_pc_new(cfg, now_us)` |
| `AddTrack(track, stream_ids)` | `rtci_pc_add_track(pc, kind, mime, clock_rate, channels, ssrc, track_id, stream_id, &sender_id)` |
| `CreateDataChannelOrError(label, init)` | `rtci_pc_create_data_channel(pc, label, ordered, max_retransmits, &dc_id)` |
| `CreateOffer` / `CreateAnswer` | `rtci_pc_create_offer` / `rtci_pc_create_answer` (two-call buffer sizing) |
| `SetLocalDescription` / `SetRemoteDescription` | `rtci_pc_set_local_description` / `rtci_pc_set_remote_description` |
| `AddIceCandidate` | `rtci_pc_add_remote_candidate` (and `rtci_pc_add_local_host_candidate` for local sockets) |
| `RestartIce()` | `rtci_pc_restart_ice(pc)` |
| `GetStats(callback)` | `rtci_pc_get_stats_json(pc, buf, cap, &len)` (W3C `RTCStatsReport` JSON) |
| Custom `RtpTransport` / `PacketTransport` | `rtci_pc_write_rtp`, `rtci_pc_send_pli`, `RTCI_EVENT_RTP_PACKET`, `RTCI_EVENT_KEY_FRAME_REQUEST` |
| DTLS exporter binding (not exposed directly) | `rtci_pc_channel_binding(pc, out_buf_32)` (32-byte RFC 9266 `tls-exporter`) |

## C11 Full-Media Snippet (`rtci.h`)

See the complete runnable C11 media loopback test in
[`rtci-c/examples/c_media_loopback.c`](../../rtci-c/examples/c_media_loopback.c) and C++17 RAII
example in
[`rtci-c/examples/cpp_datachannel_loopback.cpp`](../../rtci-c/examples/cpp_datachannel_loopback.cpp).

```c
#include "rtci.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

// 1. Configure STUN + TURN + TURNS with shared REST credentials
RtciConfig *cfg = rtci_config_new();
rtci_config_add_ice_server(
    cfg,
    "stun:turn-us.reachmy.dev:3478,turn:turn.example.org:3478?transport=udp,turns:turn.example.org:5349?transport=tcp",
    "1893456000:alice",
    "base64-hmac-token");

RtciPeerConnection *pc = rtci_pc_new(cfg, now_us);
rtci_config_free(cfg);

// 2. Attach a VP8 video track (ssrc=0 auto-generates an unused SSRC)
uint64_t video_sender = 0;
rtci_pc_add_track(
    pc, RTCI_MEDIA_VIDEO, "video/VP8", 90000, 0, 0x22334455U,
    "camera-0", "main-stream", &video_sender);

// 3. Send marshaled RTP packets & request key frames with PLI
rtci_pc_write_rtp(pc, video_sender, rtp_bytes, rtp_len);
rtci_pc_send_pli(pc, remote_video_ssrc);

// 4. Poll inbound RTP packets, tracks, DataChannels, and key-frame requests
RtciEvent ev;
while (rtci_pc_poll_event(pc, &ev) == RTCI_OK) {
    if (ev.kind == RTCI_EVENT_RTP_PACKET) {
        uint32_t ssrc = (uint32_t)ev.channel_id;
        feed_decoder(ssrc, ev.data, ev.len);
    } else if (ev.kind == RTCI_EVENT_KEY_FRAME_REQUEST) {
        force_encoder_keyframe(ev.channel_id);
    }
    rtci_event_free_payload(&ev);
}

// 5. Export RFC 9266 DTLS channel binding & W3C getStats() JSON
uint8_t binding[32];
if (rtci_pc_channel_binding(pc, binding) == RTCI_OK) {
    verify_device_pairing(binding, sizeof(binding));
}

size_t stats_len = 0;
rtci_pc_get_stats_json(pc, NULL, 0, &stats_len);
char *stats_json = malloc(stats_len + 1);
rtci_pc_get_stats_json(pc, stats_json, stats_len + 1, &stats_len);
puts(stats_json);
free(stats_json);
```

## CMake Integration

```cmake
find_package(rtci CONFIG REQUIRED)
target_link_libraries(my_app PRIVATE rtci::rtci)
```

For FIPS 140-3 builds, compile `rtci-c` with
`cargo build -p rtci-c --release --no-default-features --features crypto-aws-lc-fips` — the C ABI
(`rtci.h`) stays 100% identical.
