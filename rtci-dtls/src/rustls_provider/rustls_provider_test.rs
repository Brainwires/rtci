use super::*;

/// SecP384r1MLKEM1024 (RFC 10024, 0x11ED): rustls 0.23.48 has no name for it.
const SECP384R1MLKEM1024_CODE: u16 = 0x11ed;

fn secp384r1mlkem1024() -> NamedGroup {
    NamedGroup::from(SECP384R1MLKEM1024_CODE)
}

/// The hybrids are offered first (X25519MLKEM768, then SecP384r1MLKEM1024), then X25519 and
/// the NIST curves, and only for TLS 1.3; the suites, signature algorithms and key loader are
/// ring's. Preferring SecP384r1MLKEM1024 puts it first, X25519MLKEM768 second.
#[test]
fn the_ring_provider_offers_the_hybrid_group_first() {
    let provider = ring_crypto_provider();
    let groups: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        groups,
        vec![
            NamedGroup::X25519MLKEM768,
            secp384r1mlkem1024(),
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ]
    );
    let preferring = ring_crypto_provider_prefer_post_quantum_1024();
    let groups: Vec<NamedGroup> = preferring.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        groups,
        vec![
            secp384r1mlkem1024(),
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ]
    );
    assert_eq!(preferring.cipher_suites, provider.cipher_suites);
    for group in [
        X25519MLKEM768,
        SECP384R1MLKEM1024,
        SECP384R1MLKEM1024_WITH_X25519MLKEM768,
    ] {
        assert!(group.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!group.usable_for_version(ProtocolVersion::TLSv1_2));
    }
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
    tls_client_on(ring_crypto_provider(), roots)
}

/// A rustls client on `provider`, trusting `roots`.
fn tls_client_on(
    provider: CryptoProvider,
    roots: rustls::RootCertStore,
) -> rustls::ClientConnection {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.kx_selector = &HybridKeyShareSelector;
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

/// The engine's ring provider without the hybrids: a classical-only server.
fn classical_only() -> CryptoProvider {
    let mut provider = ring_crypto_provider();
    provider.kx_groups.retain(|group| {
        group.name() != NamedGroup::X25519MLKEM768 && group.name() != secp384r1mlkem1024()
    });
    provider
}

/// Classical-only server offering X25519 and P-256 (without P-384, which rustls 0.23.49 servers
/// rank ahead of X25519 regardless of client key-share preference).
fn classical_x25519() -> CryptoProvider {
    let mut provider = classical_only();
    provider
        .kx_groups
        .retain(|group| group.name() != NamedGroup::secp384r1);
    provider
}

/// The engine's ring provider with one hybrid and no other: X25519MLKEM768 or
/// SecP384r1MLKEM1024 and the curves.
fn without(group: NamedGroup) -> CryptoProvider {
    let mut provider = ring_crypto_provider();
    provider.kx_groups.retain(|g| g.name() != group);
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
            classical_x25519(),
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
    let data = client_hello_extension(record, 51);
    let u16_at = |b: &[u8], at: usize| u16::from_be_bytes([b[at], b[at + 1]]) as usize;
    let mut shares = Vec::new();
    let mut i = 2;
    while i < data.len() {
        let (group, len) = (u16_at(&data, i) as u16, u16_at(&data, i + 2));
        shares.push((group, data[i + 4..i + 4 + len].to_vec()));
        i += 4 + len;
    }
    shares
}

/// The supported_groups of a ClientHello in a TLS record, in order.
fn supported_groups(record: &[u8]) -> Vec<u16> {
    let data = client_hello_extension(record, 10);
    data[2..]
        .chunks(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect()
}

/// The body of extension `wanted` of the ClientHello in a TLS record.
fn client_hello_extension(record: &[u8], wanted: usize) -> Vec<u8> {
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
        if kind == wanted {
            return data.to_vec();
        }
        at += 4 + len;
    }
    panic!("no extension {wanted}");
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
    // SecP384r1MLKEM1024 is listed, second, without a share.
    assert_eq!(
        supported_groups(&wire),
        vec![0x11ec, 0x11ed, 0x001d, 0x0017, 0x0018]
    );
}

/// SecP384r1MLKEM1024 through rustls's trait: a client share of 1665 bytes starting with an
/// uncompressed P-384 point, a server answer of 1665 (`start_and_complete` encapsulates), both
/// ends agreeing on 80 bytes; a malformed peer share is `InvalidKeyShare`. Its classical
/// component is secp384r1, the first 97 bytes, and completing it alone agrees with a P-384
/// server (draft-ietf-tls-hybrid-design section 3.2).
#[test]
fn the_secp384r1mlkem1024_group_agrees_through_the_rustls_trait() {
    let client = SECP384R1MLKEM1024.start().expect("a client share");
    assert_eq!(client.group(), secp384r1mlkem1024());
    assert_eq!(client.pub_key().len(), 97 + 1568);
    assert_eq!(client.pub_key()[0], 0x04);
    let server = SECP384R1MLKEM1024
        .start_and_complete(client.pub_key())
        .expect("the server's answer");
    assert_eq!(server.group, secp384r1mlkem1024());
    assert_eq!(server.pub_key.len(), 97 + 1568);
    let client_secret = client
        .complete(&server.pub_key)
        .expect("the client's secret");
    assert_eq!(client_secret.secret_bytes().len(), 80);
    assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());

    assert!(matches!(
        SECP384R1MLKEM1024.start_and_complete(&[1; 1664]),
        Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
    ));
    let client = SECP384R1MLKEM1024.start().expect("a client share");
    assert!(matches!(
        client.complete(&[1; 1666]),
        Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
    ));

    let client = SECP384R1MLKEM1024.start().expect("a client share");
    let (group, share) = client.hybrid_component().expect("a classical component");
    assert_eq!(group, NamedGroup::secp384r1);
    assert_eq!(share, &client.pub_key()[..97]);
    let server = rustls::crypto::ring::kx_group::SECP384R1
        .start_and_complete(share)
        .expect("a P-384 server");
    let secret = client
        .complete_hybrid_component(&server.pub_key)
        .expect("the client's P-384 secret");
    assert_eq!(secret.secret_bytes().len(), 48);
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
}

/// The group that prefers SecP384r1MLKEM1024: its client share is SecP384r1MLKEM1024's and its
/// second share (`hybrid_component`) a whole X25519MLKEM768 share of an independent key pair,
/// either of which completes against a server of that group; as a server it is
/// SecP384r1MLKEM1024.
#[test]
fn the_preferring_group_carries_both_hybrid_shares() {
    let client = SECP384R1MLKEM1024_WITH_X25519MLKEM768
        .start()
        .expect("a client share");
    assert_eq!(client.group(), secp384r1mlkem1024());
    assert_eq!(client.pub_key().len(), 1665);
    let (group, second) = client.hybrid_component().expect("a second share");
    assert_eq!((group, second.len()), (NamedGroup::X25519MLKEM768, 1216));
    let server = X25519MLKEM768
        .start_and_complete(second)
        .expect("an X25519MLKEM768 server");
    let secret = client
        .complete_hybrid_component(&server.pub_key)
        .expect("the X25519MLKEM768 secret");
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());

    let client = SECP384R1MLKEM1024_WITH_X25519MLKEM768
        .start()
        .expect("a client share");
    let server = SECP384R1MLKEM1024_WITH_X25519MLKEM768
        .start_and_complete(client.pub_key())
        .expect("a SecP384r1MLKEM1024 server");
    assert_eq!(
        (server.group, server.pub_key.len()),
        (secp384r1mlkem1024(), 1665)
    );
    let secret = client.complete(&server.pub_key).expect("the secret");
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
}

/// The ClientHello of the provider that prefers SecP384r1MLKEM1024: supported_groups
/// `[SecP384r1MLKEM1024, X25519MLKEM768, X25519, secp256r1, secp384r1]` and two key shares,
/// SecP384r1MLKEM1024's (1665 bytes) then X25519MLKEM768's (1216), in that order (RFC 8446
/// section 4.2.8), and no X25519 share (rustls sends at most two).
#[test]
fn the_client_hello_preferring_1024_carries_both_hybrid_shares() {
    let (_, roots) = tls_server(ring_crypto_provider());
    let mut client = tls_client_on(ring_crypto_provider_prefer_post_quantum_1024(), roots);
    let mut wire = Vec::new();
    client.write_tls(&mut wire).expect("a ClientHello");
    let groups: Vec<(u16, usize)> = key_shares(&wire)
        .iter()
        .map(|(g, s)| (*g, s.len()))
        .collect();
    assert_eq!(groups, vec![(0x11ed, 1665), (0x11ec, 1216)]);
    assert_eq!(
        supported_groups(&wire),
        vec![0x11ed, 0x11ec, 0x001d, 0x0017, 0x0018]
    );
}

/// One rustls handshake in memory: the group both ends report and whether it took a
/// HelloRetryRequest.
fn negotiate(
    client: CryptoProvider,
    server: CryptoProvider,
) -> (NamedGroup, rustls::HandshakeKind) {
    let (server_config, roots) = tls_server(server);
    let mut server = rustls::ServerConnection::new(server_config).expect("a server");
    let mut client = tls_client_on(client, roots);
    handshake(&mut client, &mut server);
    assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    let group = client
        .negotiated_key_exchange_group()
        .expect("a group")
        .name();
    assert_eq!(
        server.negotiated_key_exchange_group().map(|g| g.name()),
        Some(group)
    );
    let kind = client.handshake_kind().expect("a handshake kind");
    assert_eq!(server.handshake_kind(), Some(kind));
    (group, kind)
}

/// What a client preferring SecP384r1MLKEM1024 negotiates (a rustls server takes the first of
/// the client's groups it has, and asks for its share with a HelloRetryRequest if there is
/// none): SecP384r1MLKEM1024 with a server that has it (the engine's default provider lists it,
/// so a default server too), X25519MLKEM768 with no HelloRetryRequest with one that has only
/// that hybrid (the second share), and X25519 after a HelloRetryRequest with a classical-only
/// server (rustls sends two shares at most, both hybrid). A default client takes
/// X25519MLKEM768 against a server that prefers SecP384r1MLKEM1024 (the client's first group),
/// and SecP384r1MLKEM1024 after a HelloRetryRequest against one that has it and not
/// X25519MLKEM768.
#[test]
fn a_client_preferring_1024_gets_1024_where_the_server_has_it_and_768_without_a_retry() {
    use rustls::HandshakeKind::{Full, FullWithHelloRetryRequest};
    let prefer = ring_crypto_provider_prefer_post_quantum_1024;
    let only_768 = || {
        let mut provider = ring_crypto_provider();
        provider.kx_groups = vec![X25519MLKEM768];
        provider
    };
    for (what, client, server, expected) in [
        (
            "prefer / prefer",
            prefer(),
            prefer(),
            (secp384r1mlkem1024(), Full),
        ),
        (
            "prefer / default",
            prefer(),
            ring_crypto_provider(),
            (secp384r1mlkem1024(), Full),
        ),
        (
            "prefer / X25519MLKEM768 and curves",
            prefer(),
            without(secp384r1mlkem1024()),
            (NamedGroup::X25519MLKEM768, Full),
        ),
        (
            "prefer / X25519MLKEM768 only",
            prefer(),
            only_768(),
            (NamedGroup::X25519MLKEM768, Full),
        ),
        (
            "prefer / classical only",
            prefer(),
            classical_only(),
            (NamedGroup::secp384r1, FullWithHelloRetryRequest),
        ),
        (
            "default / prefer",
            ring_crypto_provider(),
            prefer(),
            (NamedGroup::X25519MLKEM768, Full),
        ),
        (
            "default / SecP384r1MLKEM1024 and curves",
            ring_crypto_provider(),
            without(NamedGroup::X25519MLKEM768),
            (secp384r1mlkem1024(), FullWithHelloRetryRequest),
        ),
        (
            "default / default",
            ring_crypto_provider(),
            ring_crypto_provider(),
            (NamedGroup::X25519MLKEM768, Full),
        ),
    ] {
        assert_eq!(negotiate(client, server), expected, "{what}");
    }
}

/// The same across the backends: the aws-lc-rs providers (rustls's aws-lc-rs X25519MLKEM768,
/// `rtci-crypto`'s aws-lc-rs SecP384r1MLKEM1024) list the groups in the same order, carry the
/// same shares, and negotiate SecP384r1MLKEM1024 with the ring providers when both prefer it
/// (AWS-LC's ML-KEM-1024 and P-384 against RustCrypto's and ring's).
#[cfg(feature = "crypto-aws-lc-rs")]
#[test]
fn the_aws_lc_rs_providers_offer_and_negotiate_secp384r1mlkem1024() {
    use rustls::HandshakeKind::Full;
    let default: Vec<NamedGroup> = aws_lc_rs_crypto_provider()
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect();
    assert_eq!(
        default,
        vec![
            NamedGroup::X25519MLKEM768,
            secp384r1mlkem1024(),
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ]
    );
    let (_, roots) = tls_server(ring_crypto_provider());
    let mut client = tls_client_on(aws_lc_rs_crypto_provider_prefer_post_quantum_1024(), roots);
    let mut wire = Vec::new();
    client.write_tls(&mut wire).expect("a ClientHello");
    let shares: Vec<(u16, usize)> = key_shares(&wire)
        .iter()
        .map(|(g, s)| (*g, s.len()))
        .collect();
    assert_eq!(shares, vec![(0x11ed, 1665), (0x11ec, 1216)]);

    for (what, client, server) in [
        (
            "aws-lc-rs client, ring server",
            aws_lc_rs_crypto_provider_prefer_post_quantum_1024(),
            ring_crypto_provider_prefer_post_quantum_1024(),
        ),
        (
            "ring client, aws-lc-rs server",
            ring_crypto_provider_prefer_post_quantum_1024(),
            aws_lc_rs_crypto_provider_prefer_post_quantum_1024(),
        ),
        (
            "aws-lc-rs both",
            aws_lc_rs_crypto_provider_prefer_post_quantum_1024(),
            aws_lc_rs_crypto_provider(),
        ),
    ] {
        assert_eq!(
            negotiate(client, server),
            (secp384r1mlkem1024(), Full),
            "{what}"
        );
    }
    // A client preferring 1024 against rustls's own aws-lc-rs provider (no SecP384r1MLKEM1024):
    // X25519MLKEM768, its second share, with no HelloRetryRequest.
    assert_eq!(
        negotiate(
            aws_lc_rs_crypto_provider_prefer_post_quantum_1024(),
            rustls::crypto::aws_lc_rs::default_provider(),
        ),
        (NamedGroup::X25519MLKEM768, Full)
    );
}

/// RFC 10024 section 4.2 on the rustls path: a client share whose encapsulation key fails the
/// FIPS 203 section 7.2 check, or whose ECDHE part is invalid (an all-zero X25519 key, a P-384
/// point off the curve), and a server share of the wrong length, are refused by the engine's
/// groups with `PeerMisbehaved::InvalidKeyShare`. rustls answers any error of a key exchange
/// with illegal_parameter (rustls 0.23.48 `server/tls13.rs` at `start_and_complete`,
/// `client/tls13.rs` at `complete`), the alert the RFC asks for here; a decapsulation that
/// fails for another reason gets the same alert from rustls, not internal_error
/// (`docs/conformance/audit/rfc10024.md`, RFC10024-4.2-6).
#[test]
fn the_hybrid_groups_refuse_bad_shares_as_invalid_key_shares() {
    for (group, ek, ecdh, server_share_len) in [
        (X25519MLKEM768, 0..1184, 1184..1216, 1120),
        (SECP384R1MLKEM1024, 97..1665, 0..97, 1665),
    ] {
        let name = group.name();
        let valid = group.start().expect("a client share").pub_key().to_vec();
        let mut failing_key_check = valid.clone();
        failing_key_check[ek.start] = 0xff;
        failing_key_check[ek.start + 1] |= 0x0f;
        let mut bad_ecdh = valid.clone();
        if ecdh.len() == 32 {
            bad_ecdh[ecdh].fill(0);
        } else {
            bad_ecdh[ecdh.end - 1] ^= 0x01;
        }
        for (what, share) in [("key check", failing_key_check), ("ECDHE part", bad_ecdh)] {
            assert!(
                matches!(
                    group.start_and_complete(&share),
                    Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
                ),
                "{name:?}: {what}"
            );
        }
        assert!(group.start_and_complete(&valid).is_ok(), "{name:?}");
        for len in [server_share_len - 1, server_share_len + 1] {
            let client = group.start().expect("a client share");
            assert!(
                matches!(
                    client.complete(&vec![4; len]),
                    Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
                ),
                "{name:?}: a server share of {len} bytes"
            );
        }
    }
}
