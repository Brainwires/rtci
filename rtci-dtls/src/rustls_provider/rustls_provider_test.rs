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

/// The hybrid's classical component (rustls `ActiveKeyExchange::hybrid_component`): X25519,
/// with the last 32 bytes of the hybrid share as its public key (draft-ietf-tls-ecdhe-mlkem
/// section 3.1: the client share is the ML-KEM-768 encapsulation key followed by the X25519
/// key), and completing it alone agrees with an X25519 server on 32 bytes
/// (draft-ietf-tls-hybrid-design section 3.2: the X25519 key is the hybrid's, reused).
#[test]
fn the_hybrid_offers_its_x25519_half_as_a_share_of_its_own() {
    let client = X25519MLKEM768.start().expect("a client share");
    let (group, share) = client.hybrid_component().expect("a classical component");
    assert_eq!(group, NamedGroup::X25519);
    assert_eq!(share, &client.pub_key()[1184..]);
    let server = rustls::crypto::ring::kx_group::X25519
        .start_and_complete(share)
        .expect("an X25519 server");
    let secret = client
        .complete_hybrid_component(&server.pub_key)
        .expect("the client's X25519 secret");
    assert_eq!(secret.secret_bytes().len(), 32);
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());

    let client = X25519MLKEM768.start().expect("a client share");
    assert!(matches!(
        client.complete_hybrid_component(&[1; 31]),
        Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
    ));
}

/// A rustls server on `provider` with a self-signed P-256 certificate for `localhost`, and the
/// root store that trusts it.
fn tls_server(provider: CryptoProvider) -> (Arc<rustls::ServerConfig>, rustls::RootCertStore) {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("a key");
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .expect("params")
        .self_signed(&key)
        .expect("a certificate");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate.der().clone()).expect("a root");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .expect("the server's certificate");
    (Arc::new(config), roots)
}

/// A rustls client on the engine's ring provider, trusting `roots`.
fn tls_client(roots: rustls::RootCertStore) -> rustls::ClientConnection {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    rustls::ClientConnection::new(Arc::new(config), "localhost".try_into().expect("a name"))
        .expect("a client")
}

/// Runs the handshake in memory to the end.
fn handshake(client: &mut rustls::ClientConnection, server: &mut rustls::ServerConnection) {
    for _ in 0..10 {
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).expect("client writes");
        }
        let mut reader = wire.as_slice();
        while !reader.is_empty() {
            server.read_tls(&mut reader).expect("server reads");
        }
        server.process_new_packets().expect("the server accepts");
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).expect("server writes");
        }
        let mut reader = wire.as_slice();
        while !reader.is_empty() {
            client.read_tls(&mut reader).expect("client reads");
        }
        client.process_new_packets().expect("the client accepts");
        if !client.is_handshaking() && !server.is_handshaking() {
            return;
        }
    }
    panic!("the handshake did not complete");
}

/// The engine's ring provider without the hybrid: a classical-only server.
fn classical_only() -> CryptoProvider {
    let mut provider = ring_crypto_provider();
    provider
        .kx_groups
        .retain(|group| group.name() != NamedGroup::X25519MLKEM768);
    provider
}

/// A client on the engine's ring provider against a server that has no X25519MLKEM768 (the
/// same provider's curves alone) gets TLS 1.3 on X25519 in one round trip: the server takes the
/// X25519 share the ClientHello carries beside the hybrid (RFC 8446 section 4.2.8; rustls's
/// `hybrid_component`), so there is no HelloRetryRequest (section 4.1.4). Against a server
/// that has the hybrid, X25519MLKEM768, also without one.
#[test]
fn a_classical_only_server_needs_no_hello_retry_request() {
    for (what, server_provider, group) in [
        (
            "classical-only server",
            classical_only(),
            NamedGroup::X25519,
        ),
        (
            "hybrid server",
            ring_crypto_provider(),
            NamedGroup::X25519MLKEM768,
        ),
    ] {
        let (server_config, roots) = tls_server(server_provider);
        let mut server = rustls::ServerConnection::new(server_config).expect("a server");
        let mut client = tls_client(roots);
        handshake(&mut client, &mut server);
        assert_eq!(
            server.protocol_version(),
            Some(ProtocolVersion::TLSv1_3),
            "{what}"
        );
        for kx in [
            client.negotiated_key_exchange_group(),
            server.negotiated_key_exchange_group(),
        ] {
            assert_eq!(kx.map(|g| g.name()), Some(group), "{what}");
        }
        assert_eq!(
            client.handshake_kind(),
            Some(rustls::HandshakeKind::Full),
            "{what}: no HelloRetryRequest"
        );
        assert_eq!(
            server.handshake_kind(),
            Some(rustls::HandshakeKind::Full),
            "{what}"
        );
    }
}

/// The key_share entries of a ClientHello in a TLS record: (group, share).
fn key_shares(record: &[u8]) -> Vec<(u16, Vec<u8>)> {
    let u16_at = |b: &[u8], at: usize| u16::from_be_bytes([b[at], b[at + 1]]) as usize;
    // Record header (5), handshake header (4), then the ClientHello (RFC 8446 section 4.1.2).
    assert_eq!((record[0], record[5]), (22, 1), "a ClientHello record");
    let hello = &record[9..];
    let mut at = 2 + 32;
    at += 1 + hello[at] as usize; // legacy_session_id
    at += 2 + u16_at(hello, at); // cipher_suites
    at += 1 + hello[at] as usize; // legacy_compression_methods
    let end = at + 2 + u16_at(hello, at);
    at += 2;
    while at < end {
        let (kind, len) = (u16_at(hello, at), u16_at(hello, at + 2));
        let data = &hello[at + 4..at + 4 + len];
        if kind == 51 {
            let mut shares = Vec::new();
            let mut i = 2;
            while i < data.len() {
                let (group, len) = (u16_at(data, i) as u16, u16_at(data, i + 2));
                shares.push((group, data[i + 4..i + 4 + len].to_vec()));
                i += 4 + len;
            }
            return shares;
        }
        at += 4 + len;
    }
    panic!("no key_share");
}

/// The ClientHello on the engine's ring provider carries two key shares, X25519MLKEM768's
/// (1216 bytes) then X25519's (32 bytes), and the X25519 share is the X25519 half of the
/// hybrid's: one X25519 key, offered twice (draft-ietf-tls-hybrid-design section 3.2; RFC 8446
/// section 4.2.8: shares in the order of supported_groups).
#[test]
fn the_client_hello_carries_the_hybrid_and_the_x25519_share() {
    let (_, roots) = tls_server(ring_crypto_provider());
    let mut client = tls_client(roots);
    let mut wire = Vec::new();
    client.write_tls(&mut wire).expect("a ClientHello");
    let shares = key_shares(&wire);
    let groups: Vec<(u16, usize)> = shares.iter().map(|(g, s)| (*g, s.len())).collect();
    assert_eq!(groups, vec![(0x11ec, 1216), (0x001d, 32)]);
    assert_eq!(shares[1].1, shares[0].1[1184..]);
}
