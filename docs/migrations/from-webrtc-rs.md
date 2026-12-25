# Migrating from `webrtc-rs` 0.17 to `rtci` 1.4+

`rtci` descends from the sans-I/O `rtc` lineage of `webrtc-rs`, so concepts like `MediaEngine`,
`SettingEngine`, `RTCPeerConnection`, and interceptors feel immediately familiar — while removing
background tokio tasks, hidden `Arc<Mutex<_>>` locks, and ambient clock calls from the protocol
core.

## Architectural Mapping

| `webrtc-rs` 0.17 | `rtci` 1.4+ (Sans-I/O Core) | `rtci` + `rtci-stream-driver` (`PeerDriver`) |
|---|---|---|
| `APIBuilder::new().with_media_engine(m).build().new_peer_connection(cfg).await` | `RTCPeerConnectionBuilder::new().with_configuration(cfg).with_media_engine(m).build(now)?` | `PeerDriver::new(pc, PeerDriverConfig::default())` |
| `pc.on_ice_candidate(Box::new(\|_\| ...))` | `while let Some(ev) = pc.poll_event() { match ev { RTCPeerConnectionEvent::OnIceCandidateEvent(_) => ... } }` | Same `poll_event()` driven by `driver.step().await` |
| `pc.on_data_channel(Box::new(\|dc\| ...))` | `RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id))` + `pc.poll_read()` | Same unified event/message loop |
| `TrackLocalStaticRTP::write_rtp(&pkt).await` | `pc.rtp_sender(sender_id).unwrap().write_rtp(now, pkt)?` (or `rtci::frame::FrameSender`) | Same synchronous call before `driver.poll_write()` |
| `pc.on_track(\|track, _, _\| ...)` | `RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init))` + `RTCMessage::RtpPacket(track_id, pkt)` | Same |
| Hidden tokio tasks per ICE/DTLS/SCTP leg | Zero spawned tasks; caller drives `poll_write` / `handle_read` / `poll_timeout` / `handle_timeout` | One task per peer or `ShardPool` (`SO_REUSEPORT`) |

## Side-by-Side: DataChannel & Media Peer

### Before (`webrtc-rs` 0.17)

```rust,ignore
use webrtc::api::APIBuilder;
use webrtc::api::media_engine::MediaEngine;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;

let mut m = MediaEngine::default();
m.register_default_codecs()?;
let api = APIBuilder::new().with_media_engine(m).build();

let pc = api.new_peer_connection(RTCConfiguration {
    ice_servers: vec![RTCIceServer {
        urls: vec!["stun:turn-us.reachmy.dev:3478".to_owned()],
        ..Default::default()
    }],
    ..Default::default()
}).await?;

let dc = pc.create_data_channel("chat", None).await?;
dc.on_open(Box::new(|| Box::pin(async { println!("open"); })));
```

### After (`rtci` 1.4+ with `PeerDriver`)

Use `BehaviourProfile::Chrome` when interoperating with browsers
([behaviour-profiles.md](../behaviour-profiles.md)), and `PeerDriver` when you want automatic UDP
socket management and ICE candidate gathering without writing the socket loop by hand:

```rust,ignore
use std::time::Instant;
use rtci::interceptor::Registry;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::configuration::{BehaviourProfile, RTCConfigurationBuilder};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::transport::RTCIceServer;
use rtci::sansio::Protocol;
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};

let profile = BehaviourProfile::Chrome;
let mut media_engine = MediaEngine::for_profile(profile);
media_engine.register_default_codecs()?;
let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;

let pc = RTCPeerConnectionBuilder::new()
    .with_configuration(
        RTCConfigurationBuilder::new()
            .with_ice_servers(vec![RTCIceServer {
                urls: vec!["stun:turn-us.reachmy.dev:3478".to_owned()],
                ..Default::default()
            }])
            .build(),
    )
    .with_setting_engine(SettingEngineBuilder::for_profile(profile).build())
    .with_media_engine(media_engine)
    .with_interceptor_registry(registry)
    .build(Instant::now())?;

let mut driver = PeerDriver::new(pc, PeerDriverConfig::default());
let dc_id = driver.pc_mut().create_data_channel("chat", None)?.id();
```

### After (Pure Sans-I/O Loop for Custom Runtimes & Deterministic Simulation)

When building a server, SFU, or deterministic simulation test (`rtci-simnet`), drive
`RTCPeerConnection` directly with zero async runtime coupling:

```rust,ignore
use rtci::sansio::Protocol;

// 1. Flush outbound UDP datagrams
while let Some(tx) = pc.poll_write() {
    socket.send_to(&tx.message, tx.transport.peer_addr)?;
}
// 2. Process state changes, ICE candidates, tracks, and DC lifecycle
while let Some(ev) = pc.poll_event() { /* ... */ }
// 3. Process inbound RTP, RTCP, and DataChannel messages
while let Some(msg) = pc.poll_read() { /* ... */ }
// 4. Arm timer for pc.poll_timeout() and feed inbound datagrams via pc.handle_read(...)
```

## Key Gotchas to Check During Migration

1. **Concrete local address in `handle_read`**: When driving raw sockets yourself (without
   `PeerDriver`), bind sockets to a concrete interface IP rather than `0.0.0.0`, and pass that exact
   `local_addr` in `TransportContext`.
2. **End-of-candidates**: After registering local host candidates, call
   `pc.add_local_candidate(RTCIceCandidateInit::default())?` so answers emit `a=end-of-candidates`
   (required for RFC 8445 / W3C ICE completion).
3. **Browser interop**: Always construct `MediaEngine::for_profile(BehaviourProfile::Chrome)` and
   `SettingEngineBuilder::for_profile(BehaviourProfile::Chrome)` when talking to Chromium, Firefox,
   or Safari.
4. **Frame-level media**: Replace manual `SampleBuilder` + payloader boilerplate with
   `rtci::frame::FrameSender` and `rtci::frame::FrameReceiver` ([media.md](../media.md)).
