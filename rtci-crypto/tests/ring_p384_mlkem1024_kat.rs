//! Known-answer tests of SecP384r1MLKEM1024 (RFC 10024; code point 0x11ED): the ring provider's
//! (RustCrypto's `ml-kem` beside ring's P-384, `rtci-crypto/src/providers/ring.rs`
//! `RingP384MlKem1024KeyExchange`) through the test-support seams, whole outputs compared, and
//! the encapsulation key check of both providers.
//!
//! The vectors are in `tests/vectors/acvp/ml_kem_1024.rs`, written by
//! `scripts/acvp-ml-kem-1024.py` from the raw published files (never typed in):
//!
//! * NIST's ACVP vectors for ML-KEM-1024 under FIPS 203, the final standard (`ML-KEM.KeyGen`
//!   derives `(rho, sigma)` from `G(d || k)`; the initial public draft's `G(d)` does not apply):
//!   `ML-KEM-keyGen-FIPS203` test group 3 (every case: the seed `d || z` gives the whole
//!   encapsulation key), `ML-KEM-encapDecap-FIPS203` test group 3 (every case: encapsulation
//!   to `ek` with `m` gives the whole ciphertext `c` and the shared key `K`) and test group 12
//!   (every case: an encapsulation key that fails or passes the FIPS 203 section 7.2 check).
//!   Decapsulation is checked by the round trip from the seeded keys (the ACVP decapsulation
//!   vectors give only the expanded decapsulation key, which no provider imports) and against
//!   AWS-LC in `cross_provider.rs`.
//! * RFC 5903 section 8.2 for the P-384 half: the initiator's key `i` and its public key, the
//!   responder's `r` and its public key, and their shared secret `girx`.
//!
//! RFC 10024 sections 4.1 to 4.3: the client share is the uncompressed P-384 point followed by
//! the ML-KEM-1024 encapsulation key (97 + 1568 = 1665 bytes), the server share a P-384 point
//! followed by the ciphertext (97 + 1568 = 1665), the shared secret the P-384 secret followed by
//! the ML-KEM one (48 + 32 = 80): the ECDH part first, the reverse of X25519MLKEM768.
//!
//! The randomness goes in through the seams: the initiator's 48-byte P-384 scalar and 64-byte
//! ML-KEM seed, the responder's 48-byte P-384 scalar and 32 bytes `m`.

#![cfg(all(feature = "crypto-ring", feature = "test-support"))]

use rtci_crypto::providers::{
    RingProvider, ring_key_exchange_respond_with_seed, ring_key_exchange_with_seed,
};
use rtci_crypto::{CryptoError, KeyExchangeAlgorithm, RTCCryptoProvider};

#[allow(dead_code)]
mod acvp {
    include!("vectors/acvp/ml_kem_1024.rs");
}

const HYBRID: KeyExchangeAlgorithm = KeyExchangeAlgorithm::SecP384r1MlKem1024;

fn hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// The uncompressed P-384 point `0x04 || x || y` (RFC 8446 section 4.2.8.2).
fn point(x: &str, y: &str) -> Vec<u8> {
    [vec![0x04], hex(x), hex(y)].concat()
}

/// Every ACVP ML-KEM-1024 keyGen case: the initiator seeded with RFC 5903's `i` and the case's
/// `d || z` sends exactly `g^i || ek`, the whole 1665 bytes.
#[test]
fn the_ring_secp384r1mlkem1024_share_matches_acvp_keygen_and_rfc_5903() {
    assert_eq!(acvp::KEYGEN.len(), 25);
    let g_i = point(acvp::P384_GIX, acvp::P384_GIY);
    for case in &acvp::KEYGEN {
        let seed = [hex(acvp::P384_I), hex(case.d), hex(case.z)].concat();
        let initiator = ring_key_exchange_with_seed(HYBRID, &seed).expect("the initiator");
        assert_eq!(initiator.algorithm(), HYBRID);
        let expected = [g_i.clone(), hex(case.ek)].concat();
        assert_eq!(expected.len(), 97 + 1568);
        assert_eq!(
            initiator.public_key(),
            &expected[..],
            "tcId {}: g^i (RFC 5903 8.2) || ek (FIPS 203 ML-KEM-1024, ACVP keyGen)",
            case.tc_id
        );
    }
}

/// Every ACVP ML-KEM-1024 encapsulation case: answering `g^i || ek` with RFC 5903's `r` and
/// the case's `m` gives exactly `g^r || c` and the 80-byte secret `girx || K`, the P-384
/// secret first (RFC 10024 section 4.3).
#[test]
fn the_ring_secp384r1mlkem1024_answer_and_secret_match_acvp_encapsulation_and_rfc_5903() {
    assert_eq!(acvp::ENCAPSULATION.len(), 25);
    let g_i = point(acvp::P384_GIX, acvp::P384_GIY);
    let g_r = point(acvp::P384_GRX, acvp::P384_GRY);
    for case in &acvp::ENCAPSULATION {
        let peer_share = [g_i.clone(), hex(case.ek)].concat();
        let seed = [hex(acvp::P384_R), hex(case.m)].concat();
        let (answer, secret) =
            ring_key_exchange_respond_with_seed(HYBRID, &peer_share, &seed).expect("the answer");
        let expected_answer = [g_r.clone(), hex(case.c)].concat();
        assert_eq!(expected_answer.len(), 97 + 1568);
        assert_eq!(
            answer, expected_answer,
            "tcId {}: g^r (RFC 5903 8.2) || c (FIPS 203 ML-KEM-1024, ACVP encapsulation)",
            case.tc_id
        );
        let expected_secret = [hex(acvp::P384_GIRX), hex(case.k)].concat();
        assert_eq!(expected_secret.len(), 48 + 32);
        assert_eq!(
            secret.as_ref(),
            &expected_secret[..],
            "tcId {}: girx (RFC 5903 8.2) || K (FIPS 203), in that order (RFC 10024 4.3)",
            case.tc_id
        );
    }
}

/// Decapsulation: each keyGen case's seeded initiator completes an answer to its own share
/// (made with RFC 5903's `r` and an ACVP `m`) to the responder's secret, whose P-384 half is
/// RFC 5903's `girx`. A tampered ciphertext gives another ML-KEM secret (implicit rejection,
/// FIPS 203 algorithm 18) and the same P-384 half.
#[test]
fn the_ring_secp384r1mlkem1024_initiator_decapsulates_to_the_responders_secret() {
    let m = hex(acvp::ENCAPSULATION[0].m);
    let responder_seed = [hex(acvp::P384_R), m].concat();
    for case in &acvp::KEYGEN {
        let seed = [hex(acvp::P384_I), hex(case.d), hex(case.z)].concat();
        let initiator = ring_key_exchange_with_seed(HYBRID, &seed).expect("the initiator");
        let (answer, responder_secret) =
            ring_key_exchange_respond_with_seed(HYBRID, initiator.public_key(), &responder_seed)
                .expect("the answer");
        let initiator_secret = initiator.complete(&answer).expect("the secret");
        assert_eq!(
            initiator_secret.as_ref(),
            responder_secret.as_ref(),
            "tcId {}",
            case.tc_id
        );
        assert_eq!(&initiator_secret.as_ref()[..48], &hex(acvp::P384_GIRX)[..]);

        let initiator = ring_key_exchange_with_seed(HYBRID, &seed).expect("the initiator");
        let mut tampered = answer.clone();
        tampered[97 + 100] ^= 0x01;
        let rejected = initiator.complete(&tampered).expect("implicit rejection");
        assert_eq!(&rejected.as_ref()[..48], &hex(acvp::P384_GIRX)[..]);
        assert_ne!(&rejected.as_ref()[48..], &responder_secret.as_ref()[48..]);
    }
}

/// Every ACVP ML-KEM-1024 encapsulationKeyCheck case, on every built-in provider: a key that
/// fails the FIPS 203 section 7.2 check is refused before anything is encapsulated to it
/// (RFC 10024 section 4.2: the server aborts with illegal_parameter), one that passes is
/// answered.
#[test]
fn the_secp384r1mlkem1024_responder_checks_the_encapsulation_key() {
    assert_eq!(acvp::KEY_CHECK.len(), 10);
    let g_i = point(acvp::P384_GIX, acvp::P384_GIY);
    // Without aws-lc-rs nothing is pushed.
    #[allow(unused_mut)]
    let mut providers: Vec<(&str, Box<dyn RTCCryptoProvider>)> =
        vec![("ring", Box::new(RingProvider::new()))];
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push((
        "aws-lc-rs",
        Box::new(rtci_crypto::providers::AwsLcRsProvider::new()),
    ));
    let mut refused = 0;
    for (name, provider) in &providers {
        for case in &acvp::KEY_CHECK {
            let share = [g_i.clone(), hex(case.ek)].concat();
            let answer = provider.crypto().key_exchange_respond(HYBRID, &share);
            if case.passes {
                let (answer, secret) = answer.expect("a valid key is answered");
                assert_eq!((answer.len(), secret.len()), (1665, 80), "{name}");
            } else {
                assert!(
                    matches!(answer, Err(CryptoError::InvalidPublicKey)),
                    "{name}: tcId {} must be refused",
                    case.tc_id
                );
                refused += 1;
            }
        }
    }
    assert!(refused > 0);
}

/// The P-384 half and the seams' lengths: the hybrid's classical component
/// (`ActiveKeyExchange::classical_component`, which a TLS 1.3 client may offer as a secp384r1
/// share of its own with the same key, draft-ietf-tls-hybrid-design section 3.2) is P-384 and
/// the first 97 bytes of the share, `g^i`; completing it alone with `g^r` gives RFC 5903's
/// `girx`. A P-384 point that is not on the curve, or not in the uncompressed form, is refused
/// either way.
#[test]
fn the_ring_secp384r1mlkem1024_classical_component_is_its_p384_half() {
    let keygen = &acvp::KEYGEN[0];
    let seed = [hex(acvp::P384_I), hex(keygen.d), hex(keygen.z)].concat();
    let initiator = ring_key_exchange_with_seed(HYBRID, &seed).expect("the initiator");
    let (algorithm, share) = initiator
        .classical_component()
        .expect("a classical component");
    assert_eq!(algorithm, KeyExchangeAlgorithm::P384);
    assert_eq!(share, &point(acvp::P384_GIX, acvp::P384_GIY)[..]);
    let secret = initiator
        .complete_classical_component(&point(acvp::P384_GRX, acvp::P384_GRY))
        .expect("the P-384 secret");
    assert_eq!(secret.as_ref(), &hex(acvp::P384_GIRX)[..], "RFC 5903 8.2");

    // A point off the curve (y changed) in the answer and the share, and one tagged as
    // compressed (0x02) at the uncompressed length in the share.
    let mut off_curve = point(acvp::P384_GRX, acvp::P384_GRY);
    off_curve[96] ^= 0x01;
    let ciphertext = hex(acvp::ENCAPSULATION[0].c);
    let initiator = ring_key_exchange_with_seed(HYBRID, &seed).expect("the initiator");
    assert!(matches!(
        initiator.complete(&[off_curve.clone(), ciphertext.clone()].concat()),
        Err(CryptoError::InvalidPublicKey)
    ));
    let provider = RingProvider::new();
    let ek = hex(acvp::ENCAPSULATION[0].ek);
    let mut compressed = vec![0x02]; // not the uncompressed form
    compressed.extend_from_slice(&hex(acvp::P384_GIX));
    compressed.resize(97, 0);
    for bad in [off_curve, compressed] {
        assert!(matches!(
            provider
                .crypto()
                .key_exchange_respond(HYBRID, &[bad, ek.clone()].concat()),
            Err(CryptoError::InvalidPublicKey)
        ));
    }

    // Seeds of the wrong length are refused by the seams.
    assert!(matches!(
        ring_key_exchange_with_seed(HYBRID, &seed[..seed.len() - 1]),
        Err(CryptoError::InvalidPrivateKey)
    ));
    let valid = [point(acvp::P384_GIX, acvp::P384_GIY), ek].concat();
    assert!(matches!(
        ring_key_exchange_respond_with_seed(HYBRID, &valid, &[0; 79]),
        Err(CryptoError::InvalidPrivateKey)
    ));
}
