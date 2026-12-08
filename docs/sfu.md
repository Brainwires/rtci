# Building an SFU on rtci

A selective forwarding unit receives each publisher's media once and forwards it to every
subscriber, choosing per subscriber which layer of the publisher's video to send. rtci is a
sans-I/O engine: it owns no socket and reads no clock, which is what an SFU wants (one event loop,
one port, thousands of connections, deterministic tests). This page lists the pieces rtci gives an
SFU and how `examples/sfu` puts them together. The example is a reference, not a product: one
room, one publisher, no recording.

## The pieces

| Piece | Where | What it does |
|---|---|---|
| Peer connection per client | `rtci::peer_connection::RTCPeerConnection` | ICE, DTLS-SRTP, RTP/RTCP, simulcast receive (RIDs), NACK/RTX, GCC, per leg |
| One UDP port | `rtci-stream-driver`'s `sockets::UfragMux` | routes a datagram to its connection by the ICE ufrag of the first check from its address, then by address |
| Sockets and timers | `rtci-stream-driver`'s `runtime::Runtime` | tokio, smol, your own, or `MockRuntime` (virtual clock, in-memory network) |
| WHIP / WHEP | `rtci-whip` | offer/answer over HTTP, trickle ICE and restarts (`application/trickle-ice-sdpfrag`), ETags, ICE server Links, bearer tokens; over `http::Request` / `http::Response`, any HTTP stack |
| Layer allocation | `rtci_rtp::extension::video_layers_allocation_extension` | libwebrtc's `video-layers-allocation00`: the publisher's target bitrate per simulcast stream and spatial/temporal layer |
| SVC forwarding | `rtci_rtp::codec::dependency_descriptor` (`DependencyDescriptorReader`, `DecodeTargetSelector`) | which frames of one SVC stream a receiver needs for its decode target (AV1 RTP specification appendix A) |
| Key frame detection | `rtci_rtp::packetizer::Depacketizer::is_key_frame_start` | VP8, VP9, H.264, H.265, AV1 |
| Estimate | `RTCRtpSender::target_bitrates` | the congestion controller's target for a subscriber's sender (GCC on transport-wide feedback, or REMB) |

## One port for every connection

Every connection's answer carries the same host candidate, the SFU's one UDP port. What arrives
there is routed by [RFC 8445 section 7.2.2](https://www.rfc-editor.org/rfc/rfc8445#section-7.2.2):
the USERNAME of a connectivity check is `<receiver's ufrag>:<sender's ufrag>`, so the first check
from a remote address names the connection; everything later from that address (DTLS, SRTP, more
checks) follows it.

```rust,ignore
let mut mux = UfragMux::new();
// After each local description (an ICE restart's new ufrags too):
for ufrag in pc.ice_username_fragments() {
    mux.register(&ufrag, session_id.clone());
}
// For each datagram:
if let Some(id) = mux.route(from, &datagram) {
    sessions[&id].pc.handle_read(/* local_addr: the shared port, peer_addr: from */);
}
```

A datagram from an address no check has come from yet (the answer to the SFU's own check can
arrive first) is matched to the connection that sent to that address (`Sfu::poll_transmit`
records it). Every datagram is handed in with the shared port as its local address, which is the
candidate the connection announced.

## Layers and switching

A publisher's layers are its simulcast streams (by RID; one stream without RID when it does not
simulcast). Their bitrates come from the video layers allocation when the publisher sends it
(Chrome does when the extension is negotiated, which the example does), else from what arrived
over the last second. A layer silent for a second is gone (a publisher short of bandwidth stops
its top layers).

For each subscriber, every 200 ms:

1. **Target.** The layer pinned by hand (`POST /layer/<session>?rid=h`), or the highest layer whose
   bitrate is at most 90 % of the subscriber's estimate (its video sender's `target_bitrates`),
   the lowest when none fits or there is no estimate yet. Going down is immediate; going up waits
   until the estimate has allowed it for 2 s, so a passing peak does not cost two key frames.
2. **Key frame.** While the target is not what is forwarded, the SFU sends the publisher a PLI for
   the target layer's SSRC (at most one per 500 ms per stream).
3. **Switch.** At the first packet of a key frame of the target layer
   (`Depacketizer::is_key_frame_start`) the subscriber moves to it; until then the old layer goes
   on, so the picture never freezes waiting for the key frame.

A subscriber's own PLI or FIR (`OnKeyFrameRequest`) becomes a PLI for the layer it is getting.
NACKs stay on their leg: the publisher leg's receiver asks the publisher for what it lost, a
subscriber leg's sender answers from its own history (RTX when negotiated).

**SVC** (one stream, the dependency descriptor negotiated on both legs): the
`DecodeTargetSelector` of each subscriber sees every descriptor in order and says which frames it
gets; its target (spatial, temporal) is set by hand or from the allocation's per-layer bitrates.
The descriptor is forwarded under the subscriber leg's extension id.

## One continuous stream

A subscriber's video sender has one SSRC; behind it the layers have their own SSRCs, sequence
numbers, timestamps and (VP8) PictureIDs. `StreamRewriter` makes one stream out of them:

| Field | Rule |
|---|---|
| SSRC, payload type | the subscriber sender's SSRC and negotiated payload type |
| Sequence number | at a switch, the last sent plus one; within a layer, each packet keeps its distance from the switch packet, so a packet lost on the way in leaves a gap the receiver NACKs, and a late (retransmitted) packet is mapped into its gap; a packet left out on purpose (SVC) closes its gap |
| Timestamp | at a switch, the last sent plus the time since it arrived, in the codec's clock (at least one tick); then the layer's own timestamps, shifted |
| VP8 PictureID, TL0PICIDX | at a switch, the last sent plus one (in the field's width); then shifted |
| Header extensions | the publisher leg's are dropped (their ids are that leg's); the engine stamps the subscriber leg's (MID, transport-wide sequence number, ...); the dependency descriptor is re-added under the subscriber leg's id |

Packets of the previous layer that arrive after a switch, and packets of the new layer from before
it, are not forwarded.

## WHIP and WHEP

`rtci-whip` is the HTTP half, as pure functions over `http::Request` / `http::Response`:
`server::Endpoint::parse` reads a request and answers what it can alone (CORS `OPTIONS` with
`Accept-Post`, WHEP `HEAD` discovery, `GET`, a wrong method or media type, a missing bearer token);
the rest comes back as `ServerRequest::{Offer, Patch, Answer, Delete}` for the application, which
answers with the endpoint's builders (`created`, `trickled`, `restarted`, `not_live`, ...). The
SFU's `http::SfuHttp` maps them onto the SFU:

| Request | SFU |
|---|---|
| `POST /whip` (`application/sdp`) | `Sfu::publish`: `201` with the answer, `Location`, `ETag`; `409` while a publisher is live |
| `POST /whep` | `Sfu::subscribe`: `201`; `409` with `Retry-After: 1` until the publisher's media has arrived (draft-ietf-wish-whep-05 section 4.3.9) |
| `PATCH <session>` (`application/trickle-ice-sdpfrag`) | trickle: the candidates to the connection, `204`; `428` without `If-Match`, `412` with a stale one; an ICE restart is `422` (RFC 9725 section 4.3.1 lets a session support one of the two) |
| `DELETE <session>` | `Sfu::delete`, `200` |

Each answer carries the shared port's candidate and `a=end-of-candidates` (RFC 9725 section 4.3.2:
the answer "SHALL contain the full list of ICE candidates of the media server"); the SFU is the
DTLS server (`a=setup:passive`). A session also ends when its connection fails or closes (ICE
consent expiry, RFC 7675), without a DELETE.

## Running and testing

```text
cargo run -p rtci-sfu-example -- --http 127.0.0.1:8080 --udp 127.0.0.1:5000
```

`http://127.0.0.1:8080/` publishes the camera with three simulcast layers and plays it back; OBS
and GStreamer `whipclientsink` publish to `/whip`; `cargo run -p rtci-whip --example whep-client`
plays from `/whep`.

`cargo test -p rtci-sfu-example --features virtual-time` runs the SFU, a publisher sending three
VP8 layers and two subscribers on `MockRuntime`: a subscriber switched from the top layer to the
bottom one receives one continuous stream (sequence numbers, timestamps and PictureIDs across the
switch, the switch on a key frame), and a subscriber behind an 80 kbit/s link is moved off the top
layer by its estimate while one on an open link stays on it.

## Not done yet

- Browser and OBS interop cells (Chromium publishing simulcast to the SFU, two subscribers on
  differently capped links; OBS / `whipclientsink` ingest, WHEP playback in Chromium): the
  acceptance criteria of roadmap #107, for the test environment.
- ICE restarts in the SFU (`rtci-whip` builds and reads them; the SFU answers `422`).
- Temporal layer dropping within a simulcast layer (VP8 TID), RED/FEC forwarding, audio level
  based forwarding, several publishers or rooms, a fan-out benchmark (roadmap G2).
