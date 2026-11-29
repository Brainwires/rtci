# Project Wycheproof test vectors

Unmodified copies of 25 files of `testvectors_v1/` from
[C2SP/wycheproof](https://github.com/C2SP/wycheproof) at commit
`65ca494727a52944c204441c860b039e6786b99b` (2026-11-11), under the Apache License 2.0
(`LICENSE` in this directory is the upstream licence file). `SHA256SUMS` holds the digest of each
file as fetched.

`rtci-crypto/tests/wycheproof.rs` runs every case of every file through the provider trait for
each built-in provider (ring, aws-lc-rs), and `docs/conformance/vectors.tsv` registers each file
with its case count. The files are test data only: they are excluded from the published
`rtci-crypto` package (`exclude` in its `Cargo.toml`, with the test that reads them), since they
are about 4.7 MB.

Which files, and why: the primitives the engine reaches through `RTCCrypto`. AES-GCM,
ChaCha20-Poly1305 and AES-CCM (DTLS and SRTP records), AES-256-CBC (the provider's CBC),
HMAC-SHA1/256/384/512 (SRTP, STUN, the TLS PRF, SFrame), HKDF-SHA256/384/512 (the DTLS 1.3 key
schedule, SFrame), ECDH P-256 / P-384 in the wire encoding (`*_ecpoint_*`) and X25519, ECDSA
P-256/SHA-256, P-384/SHA-384 and P-384/SHA-256, Ed25519, RSASSA-PKCS1-v1_5 with SHA-256/384/512
and RSASSA-PSS with a salt as long as the digest (the TLS 1.3 `rsa_pss_rsae_*` schemes). Not
here, because the trait has no such operation or upstream has no such file: AES-CTR (no
Wycheproof file), RSASSA-PKCS1-v1_5 with SHA-1 (no `testvectors_v1` file), the ChaCha20 and AES
record-number masks, X25519MLKEM768 (the ML-KEM files test key generation and decapsulation
with given keys, which the trait does not take).

## Refreshing

```sh
git clone --depth 1 https://github.com/C2SP/wycheproof /tmp/wycheproof
cd /tmp/wycheproof && git rev-parse HEAD
for f in $(awk '{print $2}' "$OLDPWD/SHA256SUMS"); do cp "testvectors_v1/$f" "$OLDPWD/"; done
cp LICENSE "$OLDPWD/LICENSE"
cd "$OLDPWD" && shasum -a 256 $(awk '{print $2}' SHA256SUMS) > SHA256SUMS.new && mv SHA256SUMS.new SHA256SUMS
```

Then update the commit above, the case counts in `FILES` of `tests/wycheproof.rs` and in
`docs/conformance/vectors.tsv` (`python3 scripts/check-vector-registry.py --check` compares the
registry with the files and the test), and decide a policy for any new `acceptable` flag: the
test fails on an `acceptable` case it has no policy for.
