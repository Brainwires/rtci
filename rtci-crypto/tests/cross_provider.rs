#![cfg(all(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use rtci_crypto::providers::{AwsLcRsProvider, RingProvider};
use rtci_crypto::{
    AeadAlgorithm, CbcAlgorithm, KeyExchangeAlgorithm, RTCCrypto, RTCCryptoProvider,
    SignatureScheme, StreamCipherAlgorithm,
};

fn providers() -> (RingProvider, AwsLcRsProvider) {
    (RingProvider::new(), AwsLcRsProvider::new())
}

#[test]
fn symmetric_ciphertext_is_interoperable() {
    let (ring, aws) = providers();
    cross_symmetric(ring.crypto(), aws.crypto());
    cross_symmetric(aws.crypto(), ring.crypto());
}

fn cross_symmetric(sealer: &dyn RTCCrypto, opener: &dyn RTCCrypto) {
    for (algorithm, key_len) in [
        (AeadAlgorithm::Aes128Gcm, 16),
        (AeadAlgorithm::Aes256Gcm, 32),
        (AeadAlgorithm::Aes128Ccm, 16),
        (AeadAlgorithm::Aes128Ccm8, 16),
        (AeadAlgorithm::ChaCha20Poly1305, 32),
    ] {
        let key = vec![0x23; key_len];
        let plaintext = b"cross-provider authenticated encryption".to_vec();
        let mut buffer = plaintext.clone();
        let mut sealer = sealer.new_aead(algorithm, &key).unwrap();
        let mut tag = vec![0; sealer.tag_len()];
        sealer
            .seal_in_place(&[0x45; 12], b"rtc", &mut buffer, &mut tag)
            .unwrap();
        opener
            .new_aead(algorithm, &key)
            .unwrap()
            .open_in_place(&[0x45; 12], b"rtc", &mut buffer, &tag)
            .unwrap();
        assert_eq!(buffer, plaintext);
    }

    for (algorithm, key_len) in [
        (StreamCipherAlgorithm::Aes128Ctr, 16),
        (StreamCipherAlgorithm::Aes256Ctr, 32),
        (StreamCipherAlgorithm::Aes192Ctr, 24),
    ] {
        let key = vec![0x34; key_len];
        let plaintext = b"cross-provider stream cipher".to_vec();
        let mut buffer = plaintext.clone();
        sealer
            .new_stream_cipher(algorithm, &key)
            .unwrap()
            .apply_keystream(&[0x56; 16], &mut buffer)
            .unwrap();
        opener
            .new_stream_cipher(algorithm, &key)
            .unwrap()
            .apply_keystream(&[0x56; 16], &mut buffer)
            .unwrap();
        assert_eq!(buffer, plaintext);
    }

    let key = [0x67; 32];
    let iv = [0x78; 16];
    let plaintext = [0x89; 32];
    let mut blocks = plaintext;
    sealer
        .new_cbc(CbcAlgorithm::Aes256Cbc, &key)
        .unwrap()
        .encrypt_blocks(&iv, &mut blocks)
        .unwrap();
    opener
        .new_cbc(CbcAlgorithm::Aes256Cbc, &key)
        .unwrap()
        .decrypt_blocks(&iv, &mut blocks)
        .unwrap();
    assert_eq!(blocks, plaintext);
}

#[test]
fn key_exchange_is_interoperable() {
    let (ring, aws) = providers();
    for algorithm in [
        KeyExchangeAlgorithm::P256,
        KeyExchangeAlgorithm::P384,
        KeyExchangeAlgorithm::X25519,
    ] {
        let left = ring.crypto().start_key_exchange(algorithm).unwrap();
        let right = aws.crypto().start_key_exchange(algorithm).unwrap();
        let left_public = left.public_key().to_vec();
        let right_public = right.public_key().to_vec();
        let left_secret = left.complete(&right_public).unwrap();
        let right_secret = right.complete(&left_public).unwrap();
        assert_eq!(left_secret.as_ref(), right_secret.as_ref());
    }
}

/// X25519MLKEM768 across the providers, both ways: ring's ML-KEM-768 is RustCrypto's `ml-kem`,
/// aws-lc-rs's is AWS-LC's, so a share made by one and answered by the other (the whole
/// encapsulation key read and encapsulated to, the whole ciphertext decapsulated) agreeing on
/// the 64-byte secret checks each against an independent implementation of FIPS 203, and the
/// share layout of draft-ietf-tls-ecdhe-mlkem between them.
#[test]
fn the_hybrid_key_exchange_is_interoperable() {
    let (ring, aws) = providers();
    let hybrid = KeyExchangeAlgorithm::X25519MlKem768;
    for (name, initiator, responder) in [
        (
            "ring initiates, aws-lc-rs answers",
            ring.crypto(),
            aws.crypto(),
        ),
        (
            "aws-lc-rs initiates, ring answers",
            aws.crypto(),
            ring.crypto(),
        ),
    ] {
        for _ in 0..4 {
            let exchange = initiator.start_key_exchange(hybrid).unwrap();
            assert_eq!(exchange.public_key().len(), 1216, "{name}");
            let (share, responder_secret) = responder
                .key_exchange_respond(hybrid, exchange.public_key())
                .unwrap();
            assert_eq!(share.len(), 1120, "{name}");
            let initiator_secret = exchange.complete(&share).unwrap();
            assert_eq!(initiator_secret.len(), 64, "{name}");
            assert_eq!(
                initiator_secret.as_ref(),
                responder_secret.as_ref(),
                "{name}"
            );
        }
        // An altered ciphertext is rejected implicitly by both (FIPS 203 algorithm 18): the
        // ends disagree, with no error.
        let exchange = initiator.start_key_exchange(hybrid).unwrap();
        let (mut share, responder_secret) = responder
            .key_exchange_respond(hybrid, exchange.public_key())
            .unwrap();
        share[100] ^= 0x80;
        let initiator_secret = exchange.complete(&share).unwrap();
        assert_ne!(
            initiator_secret.as_ref(),
            responder_secret.as_ref(),
            "{name}"
        );
    }
}

/// SecP384r1MLKEM1024 (RFC 10024) across the providers, both ways: ring's is RustCrypto's
/// ML-KEM-1024 beside ring's P-384, aws-lc-rs's AWS-LC's of both, so a share made by one and
/// answered by the other agreeing on the whole 80-byte secret checks each against an
/// independent implementation and the share layout between them (P-384 point first in both
/// shares). The order of the secret is checked against plain P-384 exchanges with the same
/// keys: the hybrid's first 48 bytes are the P-384 secret of its classical components (the
/// ring initiator's P-384 key, reused by `complete_classical_component`, with the responder's
/// P-384 point), so neither provider can put the ML-KEM secret first unnoticed.
#[test]
fn the_secp384r1mlkem1024_key_exchange_is_interoperable() {
    let (ring, aws) = providers();
    let hybrid = KeyExchangeAlgorithm::SecP384r1MlKem1024;
    for (name, initiator, responder) in [
        (
            "ring initiates, aws-lc-rs answers",
            ring.crypto(),
            aws.crypto(),
        ),
        (
            "aws-lc-rs initiates, ring answers",
            aws.crypto(),
            ring.crypto(),
        ),
    ] {
        for _ in 0..4 {
            let exchange = initiator.start_key_exchange(hybrid).unwrap();
            assert_eq!(exchange.public_key().len(), 97 + 1568, "{name}");
            assert_eq!(
                exchange.public_key()[0],
                0x04,
                "{name}: an uncompressed point first"
            );
            let (share, responder_secret) = responder
                .key_exchange_respond(hybrid, exchange.public_key())
                .unwrap();
            assert_eq!(share.len(), 97 + 1568, "{name}");
            assert_eq!(share[0], 0x04, "{name}: an uncompressed point first");
            let initiator_secret = exchange.complete(&share).unwrap();
            assert_eq!(initiator_secret.len(), 80, "{name}");
            assert_eq!(
                initiator_secret.as_ref(),
                responder_secret.as_ref(),
                "{name}"
            );
        }
        // An altered ciphertext is rejected implicitly by both (FIPS 203 algorithm 18): the
        // ends disagree on the ML-KEM half, with no error, and agree on the P-384 half.
        let exchange = initiator.start_key_exchange(hybrid).unwrap();
        let (mut share, responder_secret) = responder
            .key_exchange_respond(hybrid, exchange.public_key())
            .unwrap();
        share[97 + 100] ^= 0x80;
        let initiator_secret = exchange.complete(&share).unwrap();
        assert_eq!(
            initiator_secret.as_ref()[..48],
            responder_secret.as_ref()[..48],
            "{name}"
        );
        assert_ne!(
            initiator_secret.as_ref()[48..],
            responder_secret.as_ref()[48..],
            "{name}"
        );
    }

    // The order: ring's initiator (whose classical component exposes its P-384 key for a
    // plain agreement) against aws-lc-rs's answer, and the same answer's P-384 point agreed
    // with that key alone.
    for responder in [aws.crypto(), ring.crypto()] {
        let exchange = ring.crypto().start_key_exchange(hybrid).unwrap();
        let client_share = exchange.public_key().to_vec();
        let (share, secret) = responder
            .key_exchange_respond(hybrid, &client_share)
            .unwrap();
        let p384_secret = exchange.complete_classical_component(&share[..97]).unwrap();
        assert_eq!(p384_secret.len(), 48);
        assert_eq!(
            &secret.as_ref()[..48],
            p384_secret.as_ref(),
            "the P-384 secret first (RFC 10024 section 4.3)"
        );
    }
}

#[test]
fn generated_and_imported_signatures_are_interoperable() {
    let (ring, aws) = providers();
    cross_signatures(ring.crypto(), aws.crypto());
    cross_signatures(aws.crypto(), ring.crypto());

    let rsa_der = pem::parse(include_str!("data/rsa-2048.pkcs8.pem"))
        .unwrap()
        .into_contents();
    let ring_key = ring
        .crypto()
        .import_signing_key(SignatureScheme::RsaPkcs1Sha256, &rsa_der)
        .unwrap();
    let aws_key = aws
        .crypto()
        .import_signing_key(SignatureScheme::RsaPkcs1Sha256, &rsa_der)
        .unwrap();
    let message = b"cross-provider RSA";
    let ring_signature = ring_key
        .sign(SignatureScheme::RsaPkcs1Sha256, message)
        .unwrap();
    aws.crypto()
        .verify_signature(
            SignatureScheme::RsaPkcs1Sha256,
            ring_key.public_key(),
            message,
            &ring_signature,
        )
        .unwrap();
    let aws_signature = aws_key
        .sign(SignatureScheme::RsaPkcs1Sha256, message)
        .unwrap();
    ring.crypto()
        .verify_signature(
            SignatureScheme::RsaPkcs1Sha256,
            aws_key.public_key(),
            message,
            &aws_signature,
        )
        .unwrap();
}

fn cross_signatures(generator: &dyn RTCCrypto, verifier: &dyn RTCCrypto) {
    for scheme in [SignatureScheme::Ed25519, SignatureScheme::EcdsaP256Sha256] {
        let generated = generator.generate_signing_key(scheme).unwrap();
        let message = b"cross-provider signature";
        let signature = generated.sign(scheme, message).unwrap();
        verifier
            .verify_signature(scheme, generated.public_key(), message, &signature)
            .unwrap();

        let exported = generated.to_pkcs8_der().unwrap().unwrap();
        let imported = verifier
            .import_signing_key(scheme, exported.as_ref())
            .unwrap();
        let signature = imported.sign(scheme, message).unwrap();
        generator
            .verify_signature(scheme, imported.public_key(), message, &signature)
            .unwrap();
    }
}

#[test]
fn ring_remains_the_default_when_both_backends_are_enabled() {
    assert_eq!(rtci_crypto::default_provider().unwrap().name(), "ring");

    let providers: Vec<Box<dyn RTCCryptoProvider>> = vec![
        Box::new(RingProvider::new()),
        Box::new(AwsLcRsProvider::new()),
    ];
    assert_eq!(providers[0].name(), "ring");
    assert_eq!(providers[1].name(), "aws-lc-rs");
}
