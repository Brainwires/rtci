# SFrame E2EE (`sframe-e2ee`)

Demonstrates real end-to-end media encryption using **RFC 9605 SFrame** (`rtci::sframe`) over a live WebRTC SRTP connection:

- Derives ratcheted epoch keys via `rtci::sframe::ratchet_base_key`.
- Encrypts each media frame with `CipherSuite::Aes128CtrHmacSha256_80` and authenticates the SSRC as associated data.
- Rotates sender keys mid-stream (`KID 1 -> KID 2`) without dropping a frame.
- Verifies that any single-bit modification to ciphertext fails authentication.

## Run

```sh
cargo run --example sframe-e2ee
```
