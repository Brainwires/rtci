//! ECDSA with a hash that is not the curve's, as TLS 1.2 allows (RFC 5246 section 7.4.1.4.1:
//! the signature_algorithms pair names the hash and the signature algorithm, and the curve is
//! the certificate's; RFC 8422 section 5.10). Both built-in providers verify P-256 with SHA-384
//! (`EcdsaP256Sha384`) and P-384 with SHA-256 (`EcdsaP384Sha256`) against RFC 6979's published
//! signatures (appendix A.2.5 and A.2.6, message "sample"), and refuse each under the other hash.
//! The constants are taken from the RFC text by a script (r, s, and the public key U).

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use rtci_crypto::{
    CryptoAlgorithm, CryptoError, PublicKey, PublicKeyEncoding, RTCCryptoProvider, SignatureScheme,
};

/// RFC 6979 A.2.5 public key U = (Ux, Uy), uncompressed.
const P256_SHA384_PUBLIC: &str = "0460FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB67903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299";
/// RFC 6979 A.2.5, SHA-384, message "sample": r and s.
const P256_SHA384_R: &str = "0EAFEA039B20E9B42309FB1D89E213057CBF973DC0CFC8F129EDDDC800EF7719";
const P256_SHA384_S: &str = "4861F0491E6998B9455193E34E7B0D284DDD7149A74B95B9261F13ABDE940954";
/// RFC 6979 A.2.6 public key U = (Ux, Uy), uncompressed.
const P384_SHA256_PUBLIC: &str = "04EC3A4E415B4E19A4568618029F427FA5DA9A8BC4AE92E02E06AAE5286B300C64DEF8F0EA9055866064A254515480BC138015D9B72D7D57244EA8EF9AC0C621896708A59367F9DFB9F54CA84B3F1C9DB1288B231C3AE0D4FE7344FD2533264720";
/// RFC 6979 A.2.6, SHA-256, message "sample": r and s.
const P384_SHA256_R: &str = "21B13D1E013C7FA1392D03C5F99AF8B30C570C6F98D4EA8E354B63A21D3DAA33BDE1E888E63355D92FA2B3C36D8FB2CD";
const P384_SHA256_S: &str = "F3AA443FB107745BF4BD77CB3891674632068A10CA67E3D45DB2266FA7D1FEEBEFDC63ECCD1AC42EC0CB8668A4FA0AB0";

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// `Ecdsa-Sig-Value ::= SEQUENCE { r INTEGER, s INTEGER }` (RFC 3279 section 2.2.3).
fn der_signature(r: &str, s: &str) -> Vec<u8> {
    let integer = |value: Vec<u8>| {
        let mut value: Vec<u8> = value.into_iter().skip_while(|b| *b == 0).collect();
        if value.first().is_some_and(|b| b & 0x80 != 0) {
            value.insert(0, 0);
        }
        let mut out = vec![0x02, value.len() as u8];
        out.extend(value);
        out
    };
    let body = [integer(hex(r)), integer(hex(s))].concat();
    let mut out = vec![0x30];
    if body.len() >= 0x80 {
        out.push(0x81);
    }
    out.push(body.len() as u8);
    out.extend(body);
    out
}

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

#[test]
fn every_provider_verifies_ecdsa_with_the_other_curves_hash() {
    let cases = [
        (
            SignatureScheme::EcdsaP256Sha384,
            SignatureScheme::EcdsaP256Sha256,
            P256_SHA384_PUBLIC,
            der_signature(P256_SHA384_R, P256_SHA384_S),
        ),
        (
            SignatureScheme::EcdsaP384Sha256,
            SignatureScheme::EcdsaP384Sha384,
            P384_SHA256_PUBLIC,
            der_signature(P384_SHA256_R, P384_SHA256_S),
        ),
    ];
    for (name, provider) in providers() {
        let crypto = provider.crypto();
        for (scheme, other_hash, public, signature) in &cases {
            assert!(
                crypto.supports(CryptoAlgorithm::Signature(*scheme)),
                "{name}: {scheme:?}"
            );
            let public = hex(public);
            let key = PublicKey {
                encoding: PublicKeyEncoding::EcUncompressedPoint,
                bytes: &public,
            };
            crypto
                .verify_signature(*scheme, key, b"sample", signature)
                .unwrap_or_else(|error| panic!("{name}: {scheme:?}: {error}"));
            let key = PublicKey {
                encoding: PublicKeyEncoding::EcUncompressedPoint,
                bytes: &public,
            };
            assert_eq!(
                crypto.verify_signature(*scheme, key, b"test", signature),
                Err(CryptoError::InvalidSignature),
                "{name}: {scheme:?}"
            );
            let key = PublicKey {
                encoding: PublicKeyEncoding::EcUncompressedPoint,
                bytes: &public,
            };
            assert_eq!(
                crypto.verify_signature(*other_hash, key, b"sample", signature),
                Err(CryptoError::InvalidSignature),
                "{name}: the same signature under {other_hash:?}"
            );
        }
    }
}
