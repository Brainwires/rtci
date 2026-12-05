//! ECDSA P-384 signing keys imported from PKCS#8 (`import_signing_key` with
//! `SignatureScheme::EcdsaP384Sha384`): what rcgen 0.14.11's `KeyPair::generate()` returns, so an
//! application can hand the engine rcgen's default key. Both built-in providers import it, sign
//! `ecdsa_secp384r1_sha384` (RFC 8446 section 4.2.3: in TLS 1.3 the scheme names the curve and
//! the hash) and verify each other's signatures; the key signs nothing else. The fixture is a
//! throwaway key made with `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384`.

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use rtci_crypto::{CryptoError, PublicKeyEncoding, RTCCryptoProvider, SignatureScheme};

#[allow(clippy::vec_init_then_push)]
fn providers() -> Vec<(&'static str, Box<dyn RTCCryptoProvider>)> {
    let mut providers: Vec<(&'static str, Box<dyn RTCCryptoProvider>)> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push((
        "ring",
        Box::new(rtci_crypto::providers::RingProvider::new()),
    ));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push((
        "aws-lc-rs",
        Box::new(rtci_crypto::providers::AwsLcRsProvider::new()),
    ));
    providers
}

fn pkcs8() -> Vec<u8> {
    pem::parse(include_str!("data/ecdsa-p384.pkcs8.pem"))
        .unwrap()
        .into_contents()
}

#[test]
fn every_provider_imports_and_signs_with_an_ecdsa_p384_key() {
    let pkcs8 = pkcs8();
    let message = b"ECDSA P-384 PKCS#8 import";
    let providers = providers();
    for (name, signer) in &providers {
        let crypto = signer.crypto();
        assert!(
            crypto.supports(rtci_crypto::CryptoAlgorithm::SigningKeyImport(
                SignatureScheme::EcdsaP384Sha384
            )),
            "{name}"
        );
        let key = crypto
            .import_signing_key(SignatureScheme::EcdsaP384Sha384, &pkcs8)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(key.supports(SignatureScheme::EcdsaP384Sha384), "{name}");
        for other in [
            SignatureScheme::EcdsaP256Sha256,
            SignatureScheme::EcdsaP384Sha256,
            SignatureScheme::RsaPkcs1Sha256,
        ] {
            assert!(!key.supports(other), "{name}: {other:?}");
        }
        let public = key.public_key();
        assert_eq!(public.encoding, PublicKeyEncoding::EcUncompressedPoint);
        // SEC1 uncompressed P-384 point: 0x04 || X (48) || Y (48).
        assert_eq!((public.bytes.len(), public.bytes[0]), (97, 0x04), "{name}");
        assert_eq!(
            key.to_pkcs8_der().unwrap().unwrap().as_ref(),
            pkcs8.as_slice()
        );
        let signature = key.sign(SignatureScheme::EcdsaP384Sha384, message).unwrap();
        // Every provider verifies it, and a changed message does not.
        for (verifier_name, verifier) in &providers {
            verifier
                .crypto()
                .verify_signature(
                    SignatureScheme::EcdsaP384Sha384,
                    key.public_key(),
                    message,
                    &signature,
                )
                .unwrap_or_else(|error| panic!("{name} -> {verifier_name}: {error}"));
            assert_eq!(
                verifier.crypto().verify_signature(
                    SignatureScheme::EcdsaP384Sha384,
                    key.public_key(),
                    b"changed",
                    &signature,
                ),
                Err(CryptoError::InvalidSignature),
                "{name} -> {verifier_name}"
            );
        }
        // A P-384 key is not a P-256 key.
        assert_eq!(
            crypto
                .import_signing_key(SignatureScheme::EcdsaP256Sha256, &pkcs8)
                .err(),
            Some(CryptoError::InvalidPrivateKey),
            "{name}"
        );
    }
}
