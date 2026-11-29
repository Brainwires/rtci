//! A key share is taken only in its wire form (RFC 8446 section 4.2.8.2; RFC 8422 section
//! 5.4.1): the uncompressed point for P-256 and P-384, the 32-byte u-coordinate for X25519.
//! The same point compressed, in the hybrid form, or wrapped in a SubjectPublicKeyInfo is
//! refused by every built-in provider, through `complete` and `key_exchange_respond` alike
//! (aws-lc-rs parses all three; Wycheproof `ecdh_secp256r1_ecpoint_test.json` tcId 2).

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use std::sync::Arc;

use rtci_crypto::{KeyExchangeAlgorithm, RTCCryptoProvider};

#[allow(clippy::vec_init_then_push)]
fn providers() -> Vec<Arc<dyn RTCCryptoProvider>> {
    let mut providers: Vec<Arc<dyn RTCCryptoProvider>> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push(Arc::new(rtci_crypto::providers::RingProvider::new()));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push(Arc::new(rtci_crypto::providers::AwsLcRsProvider::new()));
    assert!(!providers.is_empty());
    providers
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn a_key_share_is_taken_only_in_its_wire_form() {
    for provider in providers() {
        let crypto = provider.crypto();
        for (algorithm, spki_prefix) in [
            (
                KeyExchangeAlgorithm::P256,
                "3059301306072a8648ce3d020106082a8648ce3d030107034200",
            ),
            (
                KeyExchangeAlgorithm::P384,
                "3076301006072a8648ce3d020106052b81040022036200",
            ),
        ] {
            let peer = crypto.start_key_exchange(algorithm).unwrap();
            let point = peer.public_key().to_vec();
            let coordinate = (point.len() - 1) / 2;
            assert_eq!(point[0], 0x04, "the share is the uncompressed point");
            let x = &point[1..=coordinate];
            let odd = point[point.len() - 1] & 1;
            let compressed = [&[0x02 | odd][..], x].concat();
            let hybrid = [&[0x06 | odd][..], &point[1..]].concat();
            let spki = [hex(spki_prefix), point.clone()].concat();
            for (form, share) in [
                ("compressed", &compressed),
                ("hybrid", &hybrid),
                ("SubjectPublicKeyInfo", &spki),
            ] {
                let exchange = crypto.start_key_exchange(algorithm).unwrap();
                assert!(
                    exchange.complete(share).is_err(),
                    "{} {algorithm:?}: a {form} share is refused",
                    provider.name()
                );
                assert!(
                    crypto.key_exchange_respond(algorithm, share).is_err(),
                    "{} {algorithm:?}: a {form} share is refused when responding",
                    provider.name()
                );
            }
            // The positive control: the same point in its wire form is taken.
            let exchange = crypto.start_key_exchange(algorithm).unwrap();
            assert!(exchange.complete(&point).is_ok());
        }

        let peer = crypto
            .start_key_exchange(KeyExchangeAlgorithm::X25519)
            .unwrap();
        let key = peer.public_key().to_vec();
        assert_eq!(key.len(), 32);
        let spki = [hex("302a300506032b656e032100"), key.clone()].concat();
        let exchange = crypto
            .start_key_exchange(KeyExchangeAlgorithm::X25519)
            .unwrap();
        assert!(
            exchange.complete(&spki).is_err(),
            "{}: an X25519 SubjectPublicKeyInfo is refused",
            provider.name()
        );
        let exchange = crypto
            .start_key_exchange(KeyExchangeAlgorithm::X25519)
            .unwrap();
        assert!(exchange.complete(&key).is_ok());
    }
}
