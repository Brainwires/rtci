# Crypto provider migration decisions

These decisions freeze the boundaries needed to start G3 implementation. Reopening one requires an explicit design change because provider implementations and protocol migrations depend on them.

## SRTP OpenSSL features

Upstream removed the `openssl` and `vendored-openssl` features when SRTP migrated to
`rtci-crypto` (`fd81f68f`): they were partial SRTP implementation choices, not complete RTC
crypto providers. This fork keeps them (FORK.md, "Upstream changes not taken"): with
`rtci-srtp`'s `openssl` feature (the root crate's `openssl`) the AES-CM profiles' keystream
comes from OpenSSL's AES-CTR (`rtci_crypto::openssl_aes_ctr`, `rtci-crypto/src/openssl_ctr.rs`),
and everything else (key derivation, HMAC-SHA1, the AEAD profiles, DTLS) stays on the selected
provider. The OpenSSL code lives in `rtci-crypto`, so it remains the only crate that names a
crypto implementation. `vendored-openssl` builds OpenSSL from source (`openssl/vendored`).

The features are not a provider: OpenSSL does not provide the algorithm surface the RTC stack
needs. A full OpenSSL provider is possible only as a downstream implementation of the public
provider traits that passes the same conformance suite as the built-in providers.

## Crypto errors and protocol boundaries

`rtci-crypto` owns a backend-neutral, non-exhaustive `CryptoError`. The initial variants are `NoDefaultProvider`, `UnsupportedAlgorithm(CryptoAlgorithm)`, `InvalidKeyLength { expected, actual }`, `InvalidNonceLength { expected, actual }`, `InvalidTagLength { expected, actual }`, `InvalidPublicKey`, `InvalidPrivateKey`, `AuthenticationFailed`, `InvalidSignature`, `RandomnessFailed`, `OutputTooSmall { required, actual }`, and `Provider(String)`. Authentication, tag, and padding failures from decryption converge on `AuthenticationFailed`; signature verification uses `InvalidSignature`. These failures must not expose backend-specific distinctions that could become an oracle.

Protocol crates convert `CryptoError` at their own boundary. `rtci-shared` must not depend on `rtci-crypto`, and G3 will not introduce that dependency merely to obtain an automatic `From` conversion. During migration, each call site maps a provider failure to the protocol's existing semantic error where one exists; otherwise it maps to a backend-neutral shared crypto error without retaining the backend error type. This mapping is explicit rather than a blanket conversion.

The string in `Provider(String)` is sanitized local diagnostic context, is not a stable matching surface, and may be logged at trace level. It must not be serialized into packets, alerts, or peer-visible protocol messages. All other variants use stable provider-neutral wording. Secret material, keys, plaintext, nonces, tags, and complete signatures are never included in `Debug`, `Display`, or error sources.

The existing shared public error type remains available during G3 to avoid mixing a workspace-wide error redesign into provider migration. Backend-specific shared variants are removed in P7-01. Moving protocols to crate-local error types can be considered separately and is not required to finish G3.

## Public keys and certificate adapters

The initial non-exhaustive `PublicKeyEncoding` distinguishes these encodings:

| Variant | Encoding |
|---|---|
| `SubjectPublicKeyInfoDer` | Complete DER-encoded SubjectPublicKeyInfo |
| `EcUncompressedPoint` | SEC1 uncompressed P-256 or P-384 point; the signature scheme determines the curve |
| `Ed25519Raw` | Raw 32-byte Ed25519 public key |
| `RsaPkcs1Der` | PKCS#1 DER `RSAPublicKey` |

The canonical certificate-facing public-key boundary is complete DER-encoded SubjectPublicKeyInfo. Certificate parsing and policy remain outside `RTCCrypto`; adapters parse SPKI and construct the operation-specific `PublicKey` passed to signature verification. This preserves an unambiguous public boundary while matching the encodings accepted by current providers.

A `SigningKey` may be non-exportable. Public-key access and signing are mandatory; `to_pkcs8_der()` returns `Ok(None)` for a non-exportable key. PEM/private-key serialization built on that operation returns an explicit adapter error rather than fabricating bytes. Key equality or certificate identity must use public material or a stable provider-neutral identifier, never private-key export.

The current `rcgen::KeyPair`, `CryptoPrivateKeyKind`, and `CustomSigner` APIs remain only as migration adapters. Provider-neutral key generation/import and signing land first; the old adapters are then deprecated and removed before 1.0 in P7-02. Internal DTLS named-curve private-key types are replaced by provider-owned active key-exchange objects and do not become public compatibility APIs.

rustls/webpki certificate-chain verification remains an explicitly separate adapter and policy layer. `RTCCrypto` performs cryptographic primitives and signing-key operations; it does not own trust stores, certificate path building, hostname validation, revocation policy, or application identity policy.

## Feature and provider selection invariants

`ring` remains the default built-in provider. `ring` and `aws-lc-rs` become additive in P1-09: enabling both compiles both and does not silently select AWS-LC-RS. Construction resolves the chosen provider once and protocol objects store an `Arc<dyn RTCCryptoProvider>`; packet paths do not read a mutable global or repeatedly resolve defaults.

The protocol crates still intentionally reject both built-ins together and cannot yet build the full RTC stack without one while their direct backend calls remain. P1-09 makes these configurations pass for `rtci-crypto`; P2 through P6 migrate the consumers, and P7 adds the corresponding full-workspace matrix. This sequencing keeps the new provider contract independently testable without claiming that unmigrated protocol crates are already additive.

## TLS 1.3 primitives (DTLS 1.3)

DTLS 1.3 reaches its cryptography through the same boundary; nothing in `rtci-dtls` names a
backend. What it added to the provider contract, and why each piece sits where it does:

| Need | Where | Decision |
|---|---|---|
| SHA-384, HMAC-SHA-384 | `HashAlgorithm::Sha384`, `HmacAlgorithm::Sha384` | Provider operations, for `TLS_AES_256_GCM_SHA384`. |
| HKDF-Extract, HKDF-Expand, HKDF-Expand-Label | `rtci_crypto::{hkdf_extract, hkdf_expand, hkdf_expand_label}` | Not provider operations. HKDF (RFC 5869) is HMAC and nothing else, so it is written once on `RTCCrypto::new_hmac`; a provider that has HMAC for a hash has HKDF for it, a downstream one included, and the built-ins cannot disagree. Outputs are `SecretVec`. The label prefix is a parameter: `"dtls13"` (RFC 9147 section 5.9), and `"tls13 "` for the RFC 8448 trace the conformance suite checks. |
| Record AEADs | `AeadAlgorithm` (unchanged) | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305, AES-128-CCM and AES-128-CCM-8 were all there for DTLS 1.2 and SRTP. |
| Record sequence number encryption (RFC 9147 section 4.2.3) | `RTCCrypto::new_header_mask`, `HeaderMask`, `HeaderMaskAlgorithm::{Aes128, Aes256, ChaCha20}` | A provider operation of its own: the mask is AES-ECB of a 16-byte sample or the ChaCha20 block function keyed by it, which is QUIC header protection (RFC 9001 section 5.4). Both built-ins implement it on their `aead::quic::HeaderProtectionKey`, so the key is expanded once and AES uses the hardware. `block_encrypt` would have re-expanded the key per record and has no ChaCha20. |
| Key shares | `KeyExchangeAlgorithm::{X25519, P256, P384, X25519MlKem768}`, `RTCCrypto::key_exchange_respond` | X25519, P-256, P-384, and the hybrid `X25519MLKEM768` (0x11EC, draft-ietf-tls-ecdhe-mlkem): offered first in DTLS 1.3 where the provider has ML-KEM, which both built-in providers do (aws-lc-rs: AWS-LC's ML-KEM; ring: see the design change below); `ConfigBuilder::with_post_quantum_key_share` (on by default) switches it off. Its `ActiveKeyExchange` concatenates the two shares; `key_exchange_respond` is the server side of the KEM (the default is a Diffie-Hellman key pair and agreement). The group is offered only where one exchange through the provider gives both ends the same secret. **Design change (0.6.5): the ring provider's ML-KEM-768 is RustCrypto's `ml-kem`.** ring has no ML-KEM and will not get one, and rustls 0.23.48 deprecated its ring provider for that. Until 0.6.4 the default build therefore had no post-quantum key exchange in DTLS 1.3 or in TURN over TLS: a recording of either handshake could be decrypted once a quantum computer breaks X25519 (store now, decrypt later). The ring provider now does the ML-KEM-768 half with `ml-kem` (pure Rust, FIPS 203, Apache-2.0 OR MIT; its only crypto dependency beside ring; pinned in `scripts/check-provider-versions.py`) and the X25519 half with ring, in the share layout and secret order of the draft and of rustls's aws-lc-rs group (`rtci-crypto/src/providers/ring.rs` `RingHybridKeyExchange`). Why a younger library is acceptable inside the hybrid: the hybrid's security is never below X25519's. draft-ietf-tls-hybrid-design's combiner (the two secrets concatenated into the TLS 1.3 key schedule, which is HKDF-Extract with the secret as the keying material) is secure as long as either component is, so a weakness in the ML-KEM implementation (short of one that leaks the X25519 half, which it never sees) leaves the classical guarantee the default build had, and a sound one adds confidentiality against a quantum adversary. What the engine's TLS (TURN over TLS, `stuns:`) offers is the same hybrid, first, on both backends (and, since 0.6.6, its X25519 half as a second share on both: next row), with the groups set by the engine in one order (`turn_tls::rustls_provider`: `[X25519MLKEM768, X25519, secp256r1, secp384r1]`): on ring as a rustls `SupportedKxGroup` over the ring provider (`rtci_dtls::rustls_provider`), on aws-lc-rs rustls's own group, the order set explicitly rather than through a rustls feature that would change every rustls user of the process. `ml-kem` is checked against NIST's ACVP vectors for FIPS 203 (`rtci-crypto/tests/ring_hybrid_kat.rs`: whole encapsulation key from the seed, whole ciphertext and shared key from `m`, an invalid key refused) and against AWS-LC's ML-KEM in both directions (`tests/cross_provider.rs`), and refuses an encapsulation key that fails the section 7.2 modulus check. Its decapsulation key erases itself on drop (`zeroize` feature; `docs/key-erasure.md`). |
| The classical share beside the hybrid (0.6.6) | `ActiveKeyExchange::{classical_component, complete_classical_component}` (provided methods: `None` and a refusal by default) | rustls's TLS 1.3 client sends one presumptive key share, the first group's, unless the hybrid's `ActiveKeyExchange::hybrid_component` names its classical half, which rustls then sends as a share of its own (draft-ietf-tls-hybrid-design section 3.2 permits the reuse of the key; rustls's own aws-lc-rs X25519MLKEM768 does it). Until 0.6.5 the engine's ring group did not, so on the default build TURN over TLS, and any application using `ring_crypto_provider()` (ReachMyDevice, ParolNet), sent the hybrid share alone and a classical-only TLS 1.3 server answered with a HelloRetryRequest: a round trip and a wasted key exchange on every such connection. The X25519 key is inside `rtci-crypto`'s hybrid, so the provider contract gains the two methods: the ring hybrid gives X25519 and the last 32 bytes of its share, and completes the X25519 agreement alone with the same key (the ML-KEM key dropped unused, erased). `rtci-dtls`'s rustls group answers `hybrid_component` / `complete_hybrid_component` from them. Defaulted methods: a downstream provider compiles unchanged and keeps the earlier behaviour (one share). The aws-lc-rs provider's hybrid keeps the defaults: the engine's TLS on aws-lc-rs uses rustls's own group, which already does this, and DTLS 1.3 (whose ClientHello offers the next curve's share anyway, `KEY_SHARES_OFFERED`) has no use for it. Tests: `ring_hybrid_kat.rs::the_ring_hybrid_classical_component_is_its_x25519_half` (RFC 7748 section 6.1), `rtci-dtls/src/rustls_provider/rustls_provider_test.rs` (`the_hybrid_offers_its_x25519_half_as_a_share_of_its_own`, `a_classical_only_server_needs_no_hello_retry_request`, `the_client_hello_carries_the_hybrid_and_the_x25519_share`). |
| RSASSA-PSS | `SignatureScheme::{RsaPssSha256, RsaPssSha384, RsaPssSha512}` | The `rsa_pss_rsae_*` schemes of RFC 8446 section 4.2.3: MGF1 with the same hash, salt as long as the digest, key with the rsaEncryption OID. Verified from `RsaPkcs1Der` like PKCS#1 v1.5. An imported RSA key signs both paddings: `SigningKey::supports` is true for the PSS schemes on a key imported as `RsaPkcs1Sha256`. `rsa_pss_pss_*` (keys with the RSASSA-PSS OID) is not implemented: neither backend imports such keys. |
| Ed25519, ECDSA P-256 / P-384 | `SignatureScheme` (unchanged) | In TLS 1.3 an ECDSA scheme names its curve; the handshake asks for `EcdsaP256Sha256` or `EcdsaP384Sha384` and never for the P-384 / SHA-256 pairing DTLS 1.2 allows. |
| ECDSA with the other curve's hash in DTLS 1.2 (0.6.6) | `SignatureScheme::EcdsaP256Sha384` (new, verification; `EcdsaP384Sha256` existed) | In TLS 1.2 a signature_algorithms pair names the hash and the signature algorithm, and the curve is the certificate's (RFC 5246 section 7.4.1.4.1, RFC 8422 section 5.10), so `(ECDSA, SHA-384)` may come from a P-256 key and `(ECDSA, SHA-256)` from a P-384 key. Until 0.6.5 the DTLS 1.2 verifier took `(ECDSA, SHA-384)` to mean P-384 (the TLS 1.3 meaning) and refused a P-256 key's SHA-384 signature; it guessed P-384 / SHA-256 from the key's length. Now the scheme is the curve of the certificate's SubjectPublicKeyInfo parameters (RFC 5480 section 2.1.1.1: P-256 or P-384, anything else refused) with the pair's hash. Both built-in providers verify all four combinations (ring and AWS-LC have `ECDSA_P256_SHA384_ASN1` and `ECDSA_P384_SHA256_ASN1`); a pair is listed in signature_algorithms only if the provider verifies its hash on every curve it verifies ECDSA on at all (with DTLS 1.2 in the configured range; a DTLS 1.3-only configuration keeps the TLS 1.3 meaning), so with a provider that lacks a combination the peer is never offered it, rather than the handshake failing at the signature. ECDSA with SHA-512 stays unlisted: the contract has no ECDSA scheme with SHA-512 (in DTLS 1.3 its code point names P-521, which neither provider has). Signing: a DTLS 1.2 key signs a pair with the scheme of its own curve and the pair's hash when the key supports it; the built-in providers' keys sign their curve's hash only (neither backend signs the cross pairs), so what they sign is unchanged. DTLS 1.3 is unchanged: its schemes bind curve and hash (RFC 8446 section 4.2.3), and a CertificateVerify whose scheme does not match the certificate's curve is refused with decrypt_error. Tests: `rtci-crypto/tests/ecdsa_cross_hash.rs` (RFC 6979 A.2.5 / A.2.6 signatures), `rtci-dtls/src/signature_hash_algorithm/tls12_ecdsa_test.rs`, `handshake_test.rs::{a_dtls12_ecdsa_key_may_sign_with_the_other_curves_hash, a_dtls13_ecdsa_scheme_that_does_not_match_the_certificates_curve_is_refused}`, `tests/dtls12_ecdsa_hash_rtc2rtc.rs`. |
| ECDSA P-384 signing keys (0.6.6) | `CryptoAlgorithm::SigningKeyImport(EcdsaP384Sha384)` on both built-in providers | rcgen 0.14.11 (2026-12-04) made `KeyPair::generate()` return a P-384 key, and the engine imported Ed25519, P-256 and RSA keys only, so an application that handed `CryptoPrivateKey::from_key_pair` or `RTCCertificate::from_key_pair` rcgen's default key got "Unsupported key_pair". Both providers verified P-384 already; now both import a P-384 PKCS#8 key and sign `EcdsaP384Sha384` with it (ring's and AWS-LC's `ECDSA_P384_SHA384_ASN1_SIGNING`), and the two `from_key_pair` accept it. A P-384 key signs that scheme only (in TLS 1.3 the scheme fixes the curve; in DTLS 1.2 the ECDSA / SHA-384 pair, RFC 5246 section 7.4.1.4.1), which the DTLS signature lists already offered right after ECDSA / SHA-256 (the order of RFC 8446 section 4.2.3; RFC 8422 section 5.1.1), so nothing is added to the wire. Key generation stays on P-256 (`SigningKeyGeneration` is unchanged, and the engine's self-signed certificates name P-256): P-256 is the curve every WebRTC endpoint must take (RFC 8827 section 6.5). The fingerprint is the certificate's SHA-256 hash as for every key, with a SHA-384 one after it because the certificate is signed with SHA-384 (RFC 8122 section 5). Erasure: the key is ring's / AWS-LC's `EcdsaKeyPair`, held as the P-256 one is (ring: in `ErasedOnDrop`). Tests: `rtci-crypto/tests/ecdsa_p384_import.rs`, `rtci-dtls/src/dtls13/handshake_test.rs::a_p384_certificate_signs_dtls_1_3_and_1_2`, `tests/dtls_p384_certificate_rtc2rtc.rs`. Browsers: not checked here; the test environment's browser cells use the engine's own P-256 certificate, so whether a browser takes a P-384 certificate from rtci is untested. |

The conformance suite (`rtci_crypto::conformance`) checks each against published values:
FIPS 180-4 and RFC 4231 (SHA-384, HMAC-SHA-384), RFC 5869 appendix A (HKDF), the RFC 8448
section 3 trace (the TLS 1.3 key schedule down to a traffic key and IV), RFC 9001 appendix A
(the AES-128 and ChaCha20 masks) and RSASSA-PSS signatures made with OpenSSL. RFC 9147 itself
publishes no test vectors; what is specific to DTLS 1.3 is checked against handshakes
recorded with OpenSSL in `rtci-dtls`.

## RSA PKCS#1 v1.5 DigestInfo without parameters

RFC 5246 section 4.7 (and RFC 8017 section 9.2, note 1) has a verifier of an RSASSA-PKCS1-v1_5
signature accept the DigestInfo whose AlgorithmIdentifier parameters are NULL and the one
where they are absent. Both providers accept the NULL form only, and neither exposes the raw
public operation. Since audit-6 `rtci-crypto` checks the other form itself
(`verify_rsa_pkcs1_without_digest_parameters`, called by the DTLS 1.2 verifier when the
provider refuses an RSASSA-PKCS1-v1_5 signature): `s^e mod n` with `num-bigint` (public values
only, so no constant-time arithmetic is needed; the crate was already in the graph through
`der-parser`), then a byte-for-byte comparison with the EMSA-PKCS1-v1_5 encoding of the
DigestInfo without parameters. RFC5246-4.7-1 is `tested`. The `rsa` crate stays out
(RUSTSEC-2023-0071, Marvin). The upstream request below would let the provider do it instead
(ring, and aws-lc-rs / AWS-LC):

> RSA PKCS#1 v1.5 verification accepts only the DigestInfo encoding with NULL parameters.
> RFC 8017 section 9.2 note 1 and RFC 5246 section 4.7 ask verifiers to accept the encoding
> with the parameters absent as well (`SEQUENCE { SEQUENCE { OID } , OCTET STRING }`). Could
> the PKCS#1 v1.5 verification algorithms (`RSA_PKCS1_2048_8192_SHA256` and the others) accept
> both encodings, or a separate verification algorithm be offered that does? A raw RSA public
> operation (`s^e mod n`) in the public API would serve as well.
