//! webrtc-stats `RTCTransportStats.tlsVersion`: the uppercase hex of the two ServerHello version
//! bytes, "FEFD" for DTLS 1.2 (RFC 6347 section 4.1), not "DTLS 1.2" (commit 0833d736).

use super::*;
use crate::peer_connection::transport::{RTCTransportId, TransportKind};

#[test]
fn handshake_completion_reports_the_tls_version_as_server_hello_hex() -> Result<()> {
    let provider =
        crypto::default_provider().expect("a built-in crypto provider is enabled for tests");
    let transport = DtlsTransport::new(
        crate::peer_connection::transport::dtls::RTCDtlsTransportConfig {
            id: RTCTransportId::new(0x0123_4567_89ab_cdef, TransportKind::Dtls),
            ice_transport_id: RTCTransportId::new(0x0123_4567_89ab_cdef, TransportKind::Ice),
            certificates: vec![],
            answering_dtls_role: Default::default(),
            srtp_protection_profiles: vec![],
            use_srtp_always: true,
            dtls_cipher_suites: vec![],
            allow_insecure_verification_algorithm: false,
            disable_certificate_fingerprint_verification: false,
            replay_protection: Default::default(),
            crypto_provider: provider,
        },
    )
    .expect("transport");
    let mut context = DtlsHandlerContext::new(transport);
    let mut stats = RTCStatsAccumulator::default();

    DtlsHandler::new(&mut context, &mut stats).update_dtls_stats_from_profile(
        SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
        &[vec![0x30u8, 0x82, 0x01, 0x0a]],
        Some("TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256".to_owned()),
        Some(dtls::config::DtlsVersion::Dtls1_2),
        Some(dtls::curve::named_curve::NamedCurve::P256),
    )?;

    assert_eq!(stats.transport.tls_version, "FEFD");
    // webrtc-provisional-stats `tlsGroup`: the IANA TLS Supported Groups description.
    assert_eq!(stats.transport.tls_group, "secp256r1");
    assert_ne!(stats.transport.tls_version, "DTLS 1.2");

    // DTLS 1.3 is {254, 252}, the value of supported_versions (RFC 9147 section 5.3).
    let mut handler = DtlsHandler::new(&mut context, &mut stats);
    handler.update_dtls_stats_from_profile(
        SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
        &[vec![0x30u8, 0x82, 0x01, 0x0a]],
        Some("TLS_AES_128_GCM_SHA256".to_owned()),
        Some(dtls::config::DtlsVersion::Dtls1_3),
        Some(dtls::curve::named_curve::NamedCurve::X25519MlKem768),
    )?;
    assert_eq!(stats.transport.tls_version, "FEFC");
    assert_eq!(stats.transport.tls_group, "X25519MLKEM768");

    // SecP384r1MLKEM1024 (RFC 10024, 0x11ED) by its IANA description.
    let mut handler = DtlsHandler::new(&mut context, &mut stats);
    handler.update_dtls_stats_from_profile(
        SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
        &[vec![0x30u8, 0x82, 0x01, 0x0a]],
        Some("TLS_AES_128_GCM_SHA256".to_owned()),
        Some(dtls::config::DtlsVersion::Dtls1_3),
        Some(dtls::curve::named_curve::NamedCurve::SecP384r1MlKem1024),
    )?;
    assert_eq!(stats.transport.tls_group, "SecP384r1MLKEM1024");

    // A handshake without an (EC)DHE exchange (a PSK without one, a resumed DTLS 1.2
    // session): no group, so the member is absent.
    let mut handler = DtlsHandler::new(&mut context, &mut stats);
    handler.update_dtls_stats_from_profile(
        SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
        &[vec![0x30u8, 0x82, 0x01, 0x0a]],
        Some("TLS_AES_128_GCM_SHA256".to_owned()),
        Some(dtls::config::DtlsVersion::Dtls1_3),
        None,
    )?;
    assert_eq!(stats.transport.tls_group, "");
    Ok(())
}
