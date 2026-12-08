# SFU

A selective forwarding unit on rtci: one publisher over WHIP, any number of subscribers over
WHEP, every peer connection on one UDP port, and the simulcast layer (or SVC layers) each
subscriber gets chosen from its bandwidth estimate or set by hand. An example, not a product;
[docs/sfu.md](../../docs/sfu.md) explains how it is built.

```text
cargo run -p rtci-sfu-example -- --http 127.0.0.1:8080 --udp 127.0.0.1:5000
```

- `http://127.0.0.1:8080/` publishes the camera with three simulcast layers (q, h, f) and plays
  it back; the layer buttons pin the player to a layer, "auto" hands it back to its estimate.
- WHIP ingest at `/whip`: OBS (Settings, Stream, Service "WHIP"), GStreamer `whipclientsink`.
- WHEP playback at `/whep`: the page, `cargo run -p rtci-whip --example whep-client`, any WHEP
  player.
- `POST /layer/<session>?rid=<rid>` is the knob; `GET /layers` lists the publisher's layers and
  what each subscriber gets.
- `--udp` is the one host candidate of every answer: an address the clients reach. `--token`
  asks for a bearer token, `--ice-server` gives clients STUN / TURN servers.

Tests: `cargo test -p rtci-sfu-example --features virtual-time` (the virtual-time tests run the
publisher, two subscribers and the SFU on `rtci-stream-driver`'s `MockRuntime`).
