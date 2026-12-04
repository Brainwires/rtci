//! Known-answer test of the ring provider's X25519MLKEM768 (RustCrypto's `ml-kem` beside ring's
//! X25519; `rtci-crypto/src/providers/ring.rs`).
//!
//! The ML-KEM-768 half against the intermediate values NIST publishes for FIPS 203, as
//! reproduced by C2SP/CCTV (`ML-KEM/intermediate/ML-KEM-768.txt`): the key pair expanded from
//! the seed `d || z` has the encapsulation key `ek` (its first and last 32 bytes checked
//! directly; its whole value is bound by `K`, which is the first half of `G(m || H(ek))`,
//! FIPS 203 algorithm 17), encapsulation with the randomness `m` gives the ciphertext `c` (its
//! first and last 32 bytes checked directly; the cross-provider test decapsulates whole
//! ciphertexts with AWS-LC) and the shared key `K`, and decapsulation of `c` gives `K` again.
//!
//! The X25519 half against RFC 7748 section 6.1 (Alice's and Bob's keys and their shared
//! secret). The hybrid share is `ek || X25519 public key`, the answer `c || X25519 public key`,
//! and the secret `K || X25519 secret` (draft-ietf-tls-ecdhe-mlkem section 3.1).
//!
//! The randomness goes in through the test-support seams: the initiator's 64-byte ML-KEM seed
//! and 32-byte X25519 seed, the responder's 32 bytes `m` and 32-byte X25519 seed.

#![cfg(all(feature = "crypto-ring", feature = "test-support"))]

use rtci_crypto::providers::{ring_key_exchange_respond_with_seed, ring_key_exchange_with_seed};
use rtci_crypto::{CryptoError, KeyExchangeAlgorithm, RTCCryptoProvider};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// FIPS 203 intermediate values, ML-KEM-768 (C2SP/CCTV `ML-KEM/intermediate/ML-KEM-768.txt`).
const D: &str = "f688563f7c66a5da2d8bdb5a5f3e07bd8dce6f7efcec7f41298d79863459f7cd";
const Z: &str = "d1d49a515250dbceb9f6e3fcc1c7d5306918964b21ddb22207e03e57f0600da8";
const M: &str = "3dc27ca0a6594b0e56320457c45a0f76bb8a213ea4a76d442186a0aefadbcdb9";
const K: &str = "4b4eba37eff0315dc6009dcffb4dfbbb680f8f2ebde8715fa3d6daf70256a2d9";
const EK_FIRST_32: &str = "d0f1a25721155a28143a355f99c582c2d258a270b9f78941af004116e94f2f98";
/// The last 32 bytes of `ek` are `rho` (FIPS 203 algorithm 13, `ek = ByteEncode(t) || rho`).
const EK_LAST_32: &str = "26ffff11b531b1800f4e1fa75c4d008c4f9a112932c669d543551204405da8b4";
const C_FIRST_32: &str = "afb72488670b7d47769ee04d7479303a40b8b9d395eccdae13519e11f68df029";
const C_LAST_32: &str = "68b6ae5eff71a1ff5ecf5769870c182b31c0f79e31e044eec7f9feea416e410b";

/// RFC 7748 section 6.1.
const ALICE_PRIVATE: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const ALICE_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const BOB_PRIVATE: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const BOB_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";
const X25519_SHARED: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";

const HYBRID: KeyExchangeAlgorithm = KeyExchangeAlgorithm::X25519MlKem768;

#[test]
fn the_ring_hybrid_key_exchange_matches_the_fips_203_and_rfc_7748_vectors() {
    let initiator_seed = [hex(D), hex(Z), hex(ALICE_PRIVATE)].concat();
    let initiator = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    let share = initiator.public_key().to_vec();
    assert_eq!(share.len(), 1184 + 32);
    let (ek, x25519) = share.split_at(1184);
    assert_eq!(ek[..32], hex(EK_FIRST_32)[..], "ek, FIPS 203 ML-KEM-768");
    assert_eq!(ek[1152..], hex(EK_LAST_32)[..], "rho, FIPS 203 ML-KEM-768");
    assert_eq!(x25519, &hex(ALICE_PUBLIC)[..], "RFC 7748 section 6.1");

    let responder_seed = [hex(M), hex(BOB_PRIVATE)].concat();
    let (answer, responder_secret) =
        ring_key_exchange_respond_with_seed(HYBRID, &share, &responder_seed).expect("the answer");
    assert_eq!(answer.len(), 1088 + 32);
    let (c, x25519) = answer.split_at(1088);
    assert_eq!(c[..32], hex(C_FIRST_32)[..], "c, FIPS 203 ML-KEM-768");
    assert_eq!(c[1056..], hex(C_LAST_32)[..], "c, FIPS 203 ML-KEM-768");
    assert_eq!(x25519, &hex(BOB_PUBLIC)[..], "RFC 7748 section 6.1");
    let expected_secret = [hex(K), hex(X25519_SHARED)].concat();
    assert_eq!(
        responder_secret.as_ref(),
        &expected_secret[..],
        "K (FIPS 203) || the X25519 secret (RFC 7748)"
    );

    let initiator_secret = initiator.complete(&answer).expect("the initiator's secret");
    assert_eq!(initiator_secret.as_ref(), &expected_secret[..]);

    // The same seeds give the same shares: the seams are deterministic, so the vectors above
    // test the computation and not the randomness.
    let again = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    assert_eq!(again.public_key(), share);
}

/// FIPS 203 section 7.2, the encapsulation key check: a coefficient at or above q (3329) in the
/// encoded `t` is refused (the first coefficient is the low 12 bits of the first two bytes;
/// 0xfff is above q), before anything is encapsulated to it. A seed of the wrong length is
/// refused by the seams.
#[test]
fn the_ring_hybrid_responder_refuses_an_encapsulation_key_that_fails_the_modulus_check() {
    let initiator_seed = [hex(D), hex(Z), hex(ALICE_PRIVATE)].concat();
    let initiator = ring_key_exchange_with_seed(HYBRID, &initiator_seed).expect("the initiator");
    let mut share = initiator.public_key().to_vec();
    share[0] = 0xff;
    share[1] = 0xff;
    // Through the provider (the seams' fixed randomness must be used up, and nothing is drawn
    // for a share refused by the check).
    let provider = rtci_crypto::providers::RingProvider::new();
    assert!(matches!(
        provider.crypto().key_exchange_respond(HYBRID, &share),
        Err(CryptoError::InvalidPublicKey)
    ));
    assert!(matches!(
        ring_key_exchange_with_seed(HYBRID, &initiator_seed[..95]),
        Err(CryptoError::InvalidPrivateKey)
    ));
    assert!(matches!(
        ring_key_exchange_respond_with_seed(HYBRID, initiator.public_key(), &[0; 63]),
        Err(CryptoError::InvalidPrivateKey)
    ));
}
