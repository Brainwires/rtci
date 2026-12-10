# Video & Audio Frame Pipeline Example

Demonstrates composing `rtci-capture` (`PatternSource`), `rtci-audio` (`ToneSource`,
`AudioJitterBuffer`, G.711 PCMU, RFC 6464 VAD/level), and `rtci-video`
(`StreamSynchronization` A/V lip-sync) in pure Rust with zero OS device or C dependencies.

## Run

```sh
cargo run -p rtci-video-frame-browser-example
```
