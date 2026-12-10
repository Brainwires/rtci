# ShardPool Shared-Port Server Example

Demonstrates driving WebRTC peers on a multi-core `rtci-stream-driver` `ShardPool` (`mio` +
`recvmmsg`/`sendmmsg` + Linux GSO/GRO) with **zero async runtime** (no `tokio`, no `smol`) and
single-port `UfragMux` demultiplexing (`bind_shared_socket` + `add_shared_peer`).

## Run

```sh
cargo run -p rtci-shard-pool-server-example
```
