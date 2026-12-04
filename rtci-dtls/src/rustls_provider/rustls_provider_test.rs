use super::*;

/// The hybrid is offered first, then X25519 and the NIST curves, and only for TLS 1.3; the
/// suites, signature algorithms and key loader are ring's.
#[test]
fn the_ring_provider_offers_the_hybrid_group_first() {
    let provider = ring_crypto_provider();
    let groups: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        groups,
        vec![
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ]
    );
    assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
    assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
    assert_eq!(
        provider.cipher_suites,
        rustls::crypto::ring::DEFAULT_CIPHER_SUITES.to_vec()
    );
    assert_eq!(provider.signature_verification_algorithms.all.len(), 14);
    assert!(
        provider
            .signature_verification_algorithms
            .supported_schemes()
            .contains(&SignatureScheme::ED25519)
    );
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
    provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(key.serialize_der().into()))
        .expect("ring loads the key");
    let mut random = [0u8; 32];
    provider.secure_random.fill(&mut random).expect("random");
    assert_ne!(random, [0u8; 32]);
}

/// The group through rustls's trait: a client share of 1216 bytes, a server answer of 1120
/// (`start_and_complete` encapsulates, it does not start a key pair of its own), both ends
/// agreeing on 64 bytes; a malformed peer share is `InvalidKeyShare`.
#[test]
fn the_hybrid_group_agrees_through_the_rustls_trait() {
    let client = X25519MLKEM768.start().expect("a client share");
    assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
    assert_eq!(client.pub_key().len(), 1216);
    let server = X25519MLKEM768
        .start_and_complete(client.pub_key())
        .expect("the server's answer");
    assert_eq!(server.group, NamedGroup::X25519MLKEM768);
    assert_eq!(server.pub_key.len(), 1120);
    let client_secret = client
        .complete(&server.pub_key)
        .expect("the client's secret");
    assert_eq!(client_secret.secret_bytes().len(), 64);
    assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());

    assert!(matches!(
        X25519MLKEM768.start_and_complete(&[1; 1215]),
        Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
    ));
    let client = X25519MLKEM768.start().expect("a client share");
    assert!(matches!(
        client.complete(&[1; 1121]),
        Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
    ));
}
