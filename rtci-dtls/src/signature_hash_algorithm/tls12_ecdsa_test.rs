//! DTLS 1.2 ECDSA: the signature_algorithms pair names the hash, the certificate the curve (RFC
//! 5246 section 7.4.1.4.1: "the hash and signature algorithms that may be used in digital
//! signatures"; RFC 8422 section 5.10: ECDSA signatures in TLS 1.2 are computed with the hash the
//! pair names, on the key of the certificate). A P-256 key may sign with SHA-384 and a P-384 key
//! with SHA-256; this side verifies either, and lists a pair only where its provider verifies it
//! on every curve it verifies at all. In DTLS 1.3 an ECDSA scheme names curve and hash together
//! (RFC 8446 section 4.2.3), and a signature that does not match it is refused.

use super::*;
use crate::crypto::{Certificate, verify_certificate_verify, verify_key_signature};
use crypto::{RTCCryptoProvider, SignatureScheme as Scheme};
use std::sync::Arc;

#[allow(clippy::vec_init_then_push)]
pub(crate) fn built_in_providers() -> Vec<(&'static str, Arc<dyn RTCCryptoProvider>)> {
    let mut providers: Vec<(&'static str, Arc<dyn RTCCryptoProvider>)> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push(("ring", Arc::new(crypto::providers::RingProvider::new())));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push((
        "aws-lc-rs",
        Arc::new(crypto::providers::AwsLcRsProvider::new()),
    ));
    providers
}

/// A self-signed certificate on a fresh key of `alg`'s curve (rcgen, P-256 or P-384), whose
/// handshakes are signed by `rtci-crypto`'s test signer, which signs the schemes in `claims`
/// each with its own hash (the built-in providers' keys sign their curve's hash only).
pub(crate) fn certificate_signing(
    alg: &'static rcgen::SignatureAlgorithm,
    claims: Vec<Scheme>,
    provider: &Arc<dyn RTCCryptoProvider>,
) -> Certificate {
    let key_pair = rcgen::KeyPair::generate_for(alg).expect("a key");
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .expect("params")
        .self_signed(&key_pair)
        .expect("a certificate");
    let signing_key = crypto::test_support::EcdsaTestSigner::from_pkcs8(
        &key_pair.serialize_der(),
        claims,
        provider.clone(),
    )
    .expect("a test signer");
    Certificate {
        certificate: vec![certificate.der().clone()],
        private_key: crate::crypto::CryptoPrivateKey::from_signing_key(signing_key),
    }
}

fn ecdsa(hash: HashAlgorithm) -> SignatureHashAlgorithm {
    SignatureHashAlgorithm {
        hash,
        signature: SignatureAlgorithm::Ecdsa,
    }
}

/// The schemes a TLS 1.2 ECDSA pair stands for: its hash on each curve; SHA-512 none (the
/// provider contract has no ECDSA scheme with it).
#[test]
fn a_tls12_ecdsa_pair_stands_for_its_hash_on_every_curve() {
    assert_eq!(
        ecdsa(HashAlgorithm::Sha256).tls12_schemes(),
        vec![Scheme::EcdsaP256Sha256, Scheme::EcdsaP384Sha256]
    );
    assert_eq!(
        ecdsa(HashAlgorithm::Sha384).tls12_schemes(),
        vec![Scheme::EcdsaP256Sha384, Scheme::EcdsaP384Sha384]
    );
    assert!(ecdsa(HashAlgorithm::Sha512).tls12_schemes().is_empty());
    // The TLS 1.3 meaning is unchanged: the scheme names the curve.
    assert_eq!(
        ecdsa(HashAlgorithm::Sha384).crypto_scheme().ok(),
        Some(Scheme::EcdsaP384Sha384)
    );
    assert_eq!(
        EcdsaCurve::from_oid("1.2.840.10045.3.1.7"),
        Some(EcdsaCurve::P256)
    );
    assert_eq!(EcdsaCurve::from_oid("1.3.132.0.34"), Some(EcdsaCurve::P384));
    assert_eq!(EcdsaCurve::from_oid("1.3.132.0.35"), None);
}

/// Each built-in provider verifies ECDSA with SHA-256 and SHA-384 on P-256 and P-384, so
/// both pairs are listed; ECDSA with SHA-512 is not.
#[test]
fn the_built_in_providers_list_the_ecdsa_pairs_they_verify_on_every_curve() {
    for (name, provider) in built_in_providers() {
        for dtls12 in [true, false] {
            assert!(
                ecdsa(HashAlgorithm::Sha256).listed_with(provider.crypto(), dtls12),
                "{name}"
            );
            assert!(
                ecdsa(HashAlgorithm::Sha384).listed_with(provider.crypto(), dtls12),
                "{name}"
            );
            assert!(
                !ecdsa(HashAlgorithm::Sha512).listed_with(provider.crypto(), dtls12),
                "{name}"
            );
        }
    }
}

/// A provider that verifies everything the default one does but ECDSA P-256 with SHA-384.
struct WithoutP256Sha384(Arc<dyn RTCCryptoProvider>);

impl crypto::RTCCrypto for WithoutP256Sha384 {
    fn supports(&self, algorithm: crypto::CryptoAlgorithm) -> bool {
        algorithm != crypto::CryptoAlgorithm::Signature(Scheme::EcdsaP256Sha384)
            && self.0.crypto().supports(algorithm)
    }
}

/// A provider that cannot verify one curve with one hash: with DTLS 1.2 possible, the pair is
/// not listed (a P-256 certificate would choose that combination and the signature would fail);
/// in a DTLS 1.3-only configuration, where `(ECDSA, SHA-384)` means P-384 alone, it is.
#[test]
fn a_pair_the_provider_cannot_verify_on_every_curve_is_not_listed_for_dtls_1_2() {
    let provider = WithoutP256Sha384(crypto::default_provider().expect("a provider"));
    assert!(!ecdsa(HashAlgorithm::Sha384).listed_with(&provider, true));
    assert!(ecdsa(HashAlgorithm::Sha384).listed_with(&provider, false));
    assert!(ecdsa(HashAlgorithm::Sha256).listed_with(&provider, true));
}

/// RFC 5246 section 7.4.1.4.1 / RFC 8422 section 5.10: a P-256 certificate's key signs a
/// ServerKeyExchange and a CertificateVerify with SHA-384, a P-384 key with SHA-256, and this
/// side verifies them under the pair the signer named, with each built-in provider; under the
/// other hash, or with another key's certificate, they do not verify.
#[test]
fn a_dtls12_ecdsa_signature_is_verified_with_the_certificates_curve_and_the_pairs_hash()
-> Result<()> {
    for (name, provider) in built_in_providers() {
        for (alg, scheme, hash, other) in [
            (
                &rcgen::PKCS_ECDSA_P256_SHA256,
                Scheme::EcdsaP256Sha384,
                HashAlgorithm::Sha384,
                HashAlgorithm::Sha256,
            ),
            (
                &rcgen::PKCS_ECDSA_P384_SHA384,
                Scheme::EcdsaP384Sha256,
                HashAlgorithm::Sha256,
                HashAlgorithm::Sha384,
            ),
        ] {
            let what = format!("{name}: {scheme:?}");
            let certificate = certificate_signing(alg, vec![scheme], &provider);
            let chain = vec![certificate.certificate[0].as_ref().to_vec()];
            let pair = ecdsa(hash);
            assert_eq!(
                pair.tls12_signing_scheme(&certificate.private_key),
                Some(scheme)
            );
            let message = b"server key exchange params";
            let signature = certificate
                .private_key
                .signing_key
                .sign(scheme, message)
                .unwrap();
            verify_key_signature(provider.crypto(), message, &pair, &signature, &chain, false)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            verify_certificate_verify(provider.crypto(), message, &pair, &signature, &chain, false)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            assert!(
                verify_key_signature(
                    provider.crypto(),
                    b"changed",
                    &pair,
                    &signature,
                    &chain,
                    false
                )
                .is_err(),
                "{what}"
            );
            assert!(
                verify_key_signature(
                    provider.crypto(),
                    message,
                    &ecdsa(other),
                    &signature,
                    &chain,
                    false
                )
                .is_err(),
                "{what}: under the other hash"
            );
            let stranger = certificate_signing(alg, vec![scheme], &provider);
            let stranger_chain = vec![stranger.certificate[0].as_ref().to_vec()];
            assert!(
                verify_key_signature(
                    provider.crypto(),
                    message,
                    &pair,
                    &signature,
                    &stranger_chain,
                    false
                )
                .is_err(),
                "{what}: another key"
            );
        }
    }
    Ok(())
}
