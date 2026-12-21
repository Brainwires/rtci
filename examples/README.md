<h1 align="center">
  Examples
</h1>

The examples of the `rtci` engine. Most are ports of [Pion's](https://github.com/pion/webrtc/tree/master/examples#readme)
(their READMEs say so and describe the browser side); the ones under "The driver and the engine's
own" are this repository's. Each example is a `[[example]]` target of the root `Cargo.toml` or a
workspace member: run one with `cargo run --example <name>` (or `cargo run -p <package>` where a
package is named).

### Data Channel API

- ✅ [Data Channels](data-channels): The data-channels example shows how you can send/recv DataChannel messages from a
  web browser.
- ✅ [Data Channels Create](data-channels-create): Example data-channels-create shows how you can send/recv DataChannel
  messages from a web browser. The difference with the data-channels example is that the data channel is initialized
  from the server side in this example.
- ✅ [Data Channels Close](data-channels-close): Example data-channels-close is a variant of data-channels that allow
  playing with the life cycle of data channels.
- ✅ [Data Channels Flow Control](data-channels-flow-control): Example data-channels-flow-control shows how to use flow
  control.
- ✅ [Data Channels Offer Answer](data-channels-offer-answer): Example offer-answer is an example of two rtci
  instances communicating directly (`data-channels-offer` and `data-channels-answer`).
- ✅ [Data Channels Simple](data-channels-simple): Simple example of a WebRTC DataChannel using it as the signaling
  server.

### Media API

- ✅ [Reflect](reflect): The reflect example demonstrates how to have rtci send back to the user exactly what it
  receives using the same PeerConnection.
- ✅ [Play from Disk VPx](play-from-disk-vpx): The play-from-disk-vpx example demonstrates how to send VP8/VP9 video to
  your browser from a file saved to disk.
- ✅ [Stream File](stream-file): Minimal ~15-line `main()` example streaming a VP8 IVF file over WebRTC with
  `rtci::frame::FrameSender`, `FrameReceiver`, and `IVFReader` (`cargo run --example stream-file`).
- ✅ [Play from Disk H26x](play-from-disk-h26x): The play-from-disk-h26x example demonstrates how to send H264/H265 video
  to your browser from a file saved to disk.
- ✅ [Play from Disk Renegotiation](play-from-disk-renegotiation): The play-from-disk-renegotiation example is an
  extension of the play-from-disk example, but demonstrates how you can add/remove video tracks from an already
  negotiated PeerConnection.
- ✅ [Save to Disk VPx](save-to-disk-vpx): The save-to-disk-vpx example shows how to record your webcam and save the
  footage (VP8/VP9 for video, Opus for audio) to disk on the server side.
- ✅ [Save to Disk H26x](save-to-disk-h26x): The save-to-disk-h26x example shows how to record your webcam and save the
  footage (H264/H265 for video, Opus for audio) to disk on the server side.
- ✅ [Insertable Streams](insertable-streams): The insertable-streams example demonstrates how rtci can be used to
  send E2E encrypted video and decrypt via insertable streams in the browser.
- ✅ [Broadcast](broadcast): The broadcast example demonstrates how to broadcast a video to multiple peers. A
  broadcaster uploads the video once and the server forwards it to all other peers.
- ✅ [RTP Forwarder](rtp-forwarder): The rtp-forwarder example demonstrates how to forward your audio/video streams
  using RTP.
- ✅ [RTP to WebRTC](rtp-to-webrtc): The rtp-to-webrtc example demonstrates how to take RTP packets sent to an rtci
  process into your browser.
- ✅ [Simulcast](simulcast): The simulcast example demonstrates how to accept and demux 1 Track that contains 3
  Simulcast streams. It then returns the media as 3 independent Tracks back to the sender.
- ✅ [Simulcast Bidirection](simulcast_bidirection): Simulcast in both directions: the three incoming simulcast
  streams are shown back to the browser.
- ✅ [Swap Tracks](swap-tracks): The swap-tracks demonstrates how to swap multiple incoming tracks on a single outgoing
  track.
- ✅ [RTCP Processing](rtcp-processing): The rtcp-processing example demonstrates how to create a custom
  RTCP forwarder to delivery to application. This allows access to media statistics and control information.
- ✅ [Save to Disk AV1](save-to-disk-av1): The save-to-disk-av1 is a simple application that shows how to save a video to
  disk using AV1.
- ✅ [Play from Disk Playlist Control](play-from-disk-playlist-control): Streams Opus pages from multi or single track
  Ogg containers, exposes the playlist over an SCTP DataChannel, and lets the browser hop between tracks while showing
  artist/title metadata parsed from OpusTags.
- ✅ [Play from Disk FEC](play-from-disk-fec): The play-from-disk-fec demonstrates how to use FlexFEC-03 while sending
  video to your Chrome-based browser from a file saved to disk. A custom interceptor stands at the wire and drops media
  packets after they have been protected, so the browser recovers them from the repair stream.
- ✅ [Save to Disk FEC](save-to-disk-fec): The save-to-disk-fec demonstrates how to use the FlexFEC-03 decoder while
  receiving video from the play-from-disk-fec example, rebuilding the packets that example dropped and saving the
  result to disk.
- ✅ [Bandwidth Estimation From Disk](bandwidth-estimation-from-disk): bandwidth-estimation-from-disk demonstrates how to
  use Bandwidth Estimation APIs.

### Miscellaneous

- ✅ [mDNS Query and Gather](mdns-query-and-gather): Example mdns-query-and-gather demonstrates rtci hides local ip
  with mDNS.
- ✅ [ICE Restart](ice-restart): The ice-restart demonstrates rtci ICE Restart abilities.
- ✅ [Trickle ICE Host](trickle-ice-host) Example demonstrates WebRTC's Trickle ICE APIs to add Host type local
  candidate.
- ✅ [Trickle ICE ServerReflexive](trickle-ice-srflx): Example demonstrates how to add ServerReflexive (STUN)
  type local candidate.
- ✅ [Trickle ICE Relay](trickle-ice-relay): Example demonstrates how to add Relay (TURN)
  type local candidate.
- ✅ [Trickle ICE](trickle-ice): Example trickle-ice demonstrates the comprehensive Trickle ICE APIs with all three types
  of ICE candidates. This is important to use since it allows ICE Gathering and Connecting to happen concurrently.
- ✅ [ICE TCP](ice-tcp): Example ice-tcp demonstrates a WebRTC connection over TCP instead of UDP. The engine gathers
  ICE-TCP candidates (active, passive and simultaneous-open, RFC 6544) itself once the application serves its stream
  interface (`poll_stream_command`, `poll_stream_transmit`; the root README's "Streams"); this example shows the
  passive side.
- ✅ [ICE TCP Active-Passive](ice-tcp-active-passive): Example ice-tcp-active-passive demonstrates the engine's ICE-TCP
  active mode (`ice-tcp-active-offer` and `ice-tcp-passive-answer`).
- ✅ [Stats](stats): Stats demonstrates how to use the WebRTC statistics implementation provided by rtci.
- ✅ [Event Log Dump](event-log-dump): Prints an event log written from `RTCPeerConnection::poll_event_log`
  (`cargo run --example event-log-dump -- call.rtcievlog`); the format is in `docs/observability.md`.
- ✅ [Perfect Negotiation](perfect-negotiation): Glare-free renegotiation with rollback (W3C "perfect negotiation"),
  two engines against each other; its README analyses the pattern.
- ✅ [SFrame E2EE](sframe-e2ee): Real RFC 9605 end-to-end encrypted media (`rtci::sframe`) with key ratcheting
  and tamper rejection over a live WebRTC connection (`cargo run --example sframe-e2ee`).
- ✅ [File Transfer](file-transfer): Chunked, back-pressured binary file transfer over an SCTP DataChannel with
  SHA-256 verification (`cargo run --example file-transfer`).
- ✅ [Direct Cascade](direct-cascade): Zero-SDP server-to-server SRTP media + DataChannel link using
  `RTCPeerConnection::direct_api()` (`cargo run --example direct-cascade`).

### The driver and the engine's own

- ✅ [Stream Driver](stream-driver): The reference tokio driver for the engine's stream transports, published as the
  `rtci-stream-driver` crate (its [README](stream-driver/README.md)): sockets, ICE-TCP listeners and connections,
  TURN over TCP and TLS, mDNS, DNS, timers and back-pressure, driven by the engine's commands.
- ✅ [Stream Driver Loopback](stream-driver-loopback): Two peer connections over loopback TCP through the driver, with a
  data channel: the smallest complete program that runs the engine's stream half
  (`cargo run --example stream-driver-loopback`).
- ✅ [SFU](sfu): A layer-switching selective forwarding unit: WHIP ingest, WHEP playback, every peer connection on one
  UDP port (`sockets::UfragMux`), simulcast layers chosen per subscriber from its estimate or by hand, sequence
  numbers, timestamps and VP8 PictureIDs rewritten into one stream (`cargo run -p rtci-sfu-example`; docs/sfu.md).
- ✅ [STUN Server](stun-server): A STUN Binding server on UDP and TCP (IPv4 and IPv6) with a per-source rate limit,
  built on `rtci_stun::server` (`cargo run --example stun-server`): the `stun:` server for your clients' `iceServers`.
  For quick testing without running your own host, two free public community STUN servers powered by `rtci-turn` are
  operated by [reachmy.dev](https://reachmy.dev): `stun:turn-us.reachmy.dev:3478` (Kansas City, USA) and
  `stun:turn-eu.reachmy.dev:3478` (Helsinki, Finland) — STUN Binding is open and free for everyone; TURN relay on
  those hosts remains HMAC-authenticated for reachmy.dev subscribers.
- ✅ [Custom Runtime](custom-runtime): Bring your own async runtime: the driver built without tokio or smol, on a
  `Runtime` this program implements over `async-executor` and `async-io` (`cargo run -p rtci-custom-runtime-example`).
  CI checks that its dependency tree holds no built-in runtime.
- ✅ [ShardPool Server](shard-pool-server): Multi-core `ShardPool` (`mio` + shared-port `UfragMux`) WebRTC DataChannel
  echo server with zero async runtime (`cargo run -p rtci-shard-pool-server-example`).
- ✅ [SVC AV1 SFU](svc-av1-sfu): AV1 L2T2 SVC publisher (`SvcRateAllocator` + `DependencyDescriptorWriter`) feeding
  `rtci-sfu` (`SvcLayerRouter` + `DdRewriter`) across bandwidth drops and upgrades
  (`cargo run -p rtci-svc-av1-sfu-example`).
- ✅ [Video & Audio Frame Pipeline](video-frame-browser): Pure-Rust `rtci-capture` (`PatternSource`), `rtci-audio`
  (`ToneSource`, `AudioJitterBuffer`, G.711 PCMU, RFC 6464 VAD/level), and `rtci-video` (`StreamSynchronization` A/V
  lip-sync) (`cargo run -p rtci-video-frame-browser-example`).
- ✅ [Interop Peer](interop-peer): The Rust side of the browser and peer interop tests (`scripts/test-env/interop`): a
  WebSocket-signalled peer the Chromium, Firefox, WebKit, Pion, str0m and aiortc scenarios drive.
- [Signal](signal): The signaling helpers (an HTTP exchange of session descriptions) the browser-facing examples share;
  a library, not a program.

### Not ported

- Quick Switch (quickly switching between several videos on one track, as short-video sites do) and the SCTP
  Interleaving Inspector (rtci-ice, rtci-dtls, rtci-sctp and rtci-datachannel used directly to read raw SCTP
  messages) have no port yet.
- ICE Single Port: the engine creates no sockets, so port multiplexing is the driver's; `rtci-stream-driver` ships it
  (`sockets::UfragMux`, one UDP port for every peer connection, demultiplexed by ICE ufrag; the root README's
  "Streams"), and the SFU example above serves every session on one port with it.
- ICE Proxy: the engine creates no network connections; a driver that dials through a proxy would do it in its
  `Runtime`, as `custom-runtime` shows for the runtime itself.
- Data Channels WHIP/WHEP: not ported. WHIP and WHEP themselves are in `rtci-whip` (framework-free, with an axum
  ingest server and a hyper player as its examples) and the SFU example.
