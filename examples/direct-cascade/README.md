# Zero-SDP Direct Cascade (`direct-cascade`)

Demonstrates connecting two `RTCPeerConnection` instances for server-to-server / SFU cascading using **`RTCPeerConnection::direct_api()`** with **zero SDP**:

- Exchanges ICE credentials and DTLS fingerprints directly in Rust.
- Declares matching outbound/inbound Opus RTP streams (`DirectSendStream` / `DirectReceiveStream`) and an SCTP DataChannel (`enable_sctp`).
- Verifies bidirectional SRTP media and DataChannel control delivery.

## Run

```sh
cargo run --example direct-cascade
```
