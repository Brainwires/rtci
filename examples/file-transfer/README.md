# DataChannel File Transfer (`file-transfer`)

Demonstrates chunked, back-pressured binary file transfer over an ordered SCTP DataChannel with end-to-end SHA-256 verification:

- Splits a 512 KiB payload into 16 KiB chunks while respecting a 128 KiB `buffered_amount` high-water mark.
- Verifies the reassembled payload SHA-256 digest via `rtci::crypto`.

## Run

```sh
cargo run --example file-transfer
```
