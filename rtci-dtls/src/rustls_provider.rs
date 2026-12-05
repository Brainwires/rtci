//! The engine's rustls [`CryptoProvider`](rustls::crypto::CryptoProvider) on the ring backend.
//!
//! rustls 0.23.48 deprecates its own ring provider (`rustls::crypto::ring::default_provider`,
//! "no support for post-quantum algorithms"). The engine's TLS on ring (TURN over TLS, `stuns:`
//! reflexive discovery) and its WebPKI certificate verifiers take this provider instead: ring's
//! cipher suites, signature verification algorithms (the table rustls builds from
//! `webpki::ring`), random source and key loader, which rustls does export, and the key exchange
//! groups `[X25519MLKEM768, X25519, secp256r1, secp384r1]`, the first being the hybrid
//! post-quantum group of [`rtci-crypto`'s ring provider](crate::crypto_provider::providers::RingCrypto)
//! (ML-KEM-768 from RustCrypto's `ml-kem` beside ring's X25519: draft-ietf-tls-ecdhe-mlkem,
//! code point 0x11EC) as a rustls [`SupportedKxGroup`](rustls::crypto::SupportedKxGroup). So the
//! default build's TLS 1.3 offers a
//! key exchange whose confidentiality does not rest on X25519 alone, as its DTLS 1.3 does.
//!
//! The ClientHello carries two key shares: the hybrid's, and an X25519 share that is the X25519
//! half of the hybrid's (rustls's `ActiveKeyExchange::hybrid_component`, as its own aws-lc-rs
//! group does; the key reuse draft-ietf-tls-hybrid-design section 3.2 permits). A server without
//! the hybrid takes the X25519 share at once, with no HelloRetryRequest (RFC 8446 section
//! 4.1.4); one that has neither group asks for another with a HelloRetryRequest.

use crate::crypto_provider::{self as crypto, KeyExchangeAlgorithm, RTCCrypto, RTCRandom};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, GetRandomFailed, KeyProvider,
    SecureRandom, SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::pki_types::PrivateKeyDer;
use rustls::sign::SigningKey;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion, SignatureScheme};
use std::sync::{Arc, Mutex};
use webpki::ring as webpki_algs;
use zeroize::Zeroizing;

#[cfg(test)]
mod rustls_provider_test;

/// The engine's rustls provider on ring: ring's cipher suites and signature verification
/// algorithms, and the key exchange groups `[X25519MLKEM768, X25519, secp256r1, secp384r1]`.
#[must_use]
pub fn ring_crypto_provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: rustls::crypto::ring::DEFAULT_CIPHER_SUITES.to_vec(),
        kx_groups: RING_KX_GROUPS.to_vec(),
        signature_verification_algorithms: SUPPORTED_SIG_ALGS,
        secure_random: &Ring,
        key_provider: &Ring,
    }
}

/// The key exchange groups the engine's rustls provider on ring offers, in order: the hybrid
/// post-quantum group first, then rustls's ring groups.
pub static RING_KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    X25519MLKEM768,
    rustls::crypto::ring::kx_group::X25519,
    rustls::crypto::ring::kx_group::SECP256R1,
    rustls::crypto::ring::kx_group::SECP384R1,
];

/// X25519MLKEM768 (draft-ietf-tls-ecdhe-mlkem, 0x11EC) for rustls, on `rtci-crypto`'s ring
/// provider: the client share is the ML-KEM-768 encapsulation key followed by the X25519
/// public key (1216 bytes), the server share the ciphertext followed by an X25519 public key
/// (1120), the secret the ML-KEM shared secret followed by the X25519 one (64), as rustls's
/// own aws-lc-rs group lays them out. TLS 1.3 only.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &RingX25519MlKem768;

#[derive(Debug)]
struct RingX25519MlKem768;

fn kx_error(error: crypto::CryptoError) -> Error {
    match error {
        crypto::CryptoError::InvalidPublicKey => PeerMisbehaved::InvalidKeyShare.into(),
        crypto::CryptoError::RandomnessFailed => GetRandomFailed.into(),
        other => Error::General(format!("X25519MLKEM768: {other}")),
    }
}

impl SupportedKxGroup for RingX25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let exchange = crypto::providers::RingCrypto
            .start_key_exchange(KeyExchangeAlgorithm::X25519MlKem768)
            .map_err(kx_error)?;
        let share = exchange.public_key().to_vec();
        // The X25519 half, which rustls offers as a key share of its own.
        let classical = match exchange.classical_component() {
            Some((KeyExchangeAlgorithm::X25519, share)) => Some(share.to_vec()),
            _ => None,
        };
        Ok(Box::new(ActiveRingX25519MlKem768 {
            exchange: Mutex::new(Some(exchange)),
            share,
            classical,
        }))
    }

    /// The server's side: a KEM, so the share depends on the client's (an encapsulation),
    /// which the default of this method (start, then complete) cannot do.
    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (share, secret) = crypto::providers::RingCrypto
            .key_exchange_respond(KeyExchangeAlgorithm::X25519MlKem768, client_share)
            .map_err(kx_error)?;
        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key: share,
            secret: SharedSecret::from(secret.into_bytes()),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// The client's half under way. rustls wants it `Sync`; `rtci-crypto`'s is `Send` only, so it
/// sits behind a mutex and is taken out once, to complete.
struct ActiveRingX25519MlKem768 {
    exchange: Mutex<Option<Box<dyn crypto::ActiveKeyExchange>>>,
    share: Vec<u8>,
    /// The X25519 public key inside `share`: the classical component.
    classical: Option<Vec<u8>>,
}

impl ActiveRingX25519MlKem768 {
    fn take(&self) -> Result<Box<dyn crypto::ActiveKeyExchange>, Error> {
        self.exchange
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or_else(|| Error::General("X25519MLKEM768 completed twice".into()))
    }
}

impl ActiveKeyExchange for ActiveRingX25519MlKem768 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let secret = self.take()?.complete(peer_pub_key).map_err(kx_error)?;
        Ok(SharedSecret::from(secret.into_bytes()))
    }

    /// The X25519 half of the share, which rustls sends as the client's X25519 key share
    /// when X25519 is one of the provider's groups (it is: `RING_KX_GROUPS`), so a server
    /// without the hybrid needs no HelloRetryRequest.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        // MUTANT: the classical component is not offered.
        let _ = &self.classical;
        None
    }

    /// The server chose X25519: the agreement with the X25519 half alone.
    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        let secret = self
            .take()?
            .complete_classical_component(peer_pub_key)
            .map_err(kx_error)?;
        Ok(SharedSecret::from(secret.into_bytes()))
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// ring's random source and key loader, through what rustls exports (`rtci-crypto`'s ring
/// provider draws from ring's `SystemRandom`, as rustls's own did).
#[derive(Debug)]
struct Ring;

impl SecureRandom for Ring {
    fn fill(&self, buf: &mut [u8]) -> Result<(), GetRandomFailed> {
        crypto::providers::RingRandom
            .fill_secret(buf)
            .map_err(|_| GetRandomFailed)
    }
}

impl KeyProvider for Ring {
    fn load_private_key(
        &self,
        key_der: PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn SigningKey>, Error> {
        rustls::crypto::ring::sign::any_supported_type(&Zeroizing::new(key_der))
    }
}

/// The signature verification algorithms of rustls's ring provider (rustls 0.23.48,
/// `src/crypto/ring/mod.rs` `SUPPORTED_SIG_ALGS`, which rustls does not export): webpki's
/// ring algorithms, and the TLS signature schemes each verifies.
static SUPPORTED_SIG_ALGS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        webpki_algs::ECDSA_P256_SHA256,
        webpki_algs::ECDSA_P256_SHA384,
        webpki_algs::ECDSA_P384_SHA256,
        webpki_algs::ECDSA_P384_SHA384,
        webpki_algs::ED25519,
        webpki_algs::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
        webpki_algs::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
        webpki_algs::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
        webpki_algs::RSA_PKCS1_2048_8192_SHA256,
        webpki_algs::RSA_PKCS1_2048_8192_SHA384,
        webpki_algs::RSA_PKCS1_2048_8192_SHA512,
        webpki_algs::RSA_PKCS1_2048_8192_SHA256_ABSENT_PARAMS,
        webpki_algs::RSA_PKCS1_2048_8192_SHA384_ABSENT_PARAMS,
        webpki_algs::RSA_PKCS1_2048_8192_SHA512_ABSENT_PARAMS,
    ],
    mapping: &[
        // In TLS 1.2 the curve is not fixed by the scheme; in TLS 1.3 it is.
        (
            SignatureScheme::ECDSA_NISTP384_SHA384,
            &[
                webpki_algs::ECDSA_P384_SHA384,
                webpki_algs::ECDSA_P256_SHA384,
            ],
        ),
        (
            SignatureScheme::ECDSA_NISTP256_SHA256,
            &[
                webpki_algs::ECDSA_P256_SHA256,
                webpki_algs::ECDSA_P384_SHA256,
            ],
        ),
        (SignatureScheme::ED25519, &[webpki_algs::ED25519]),
        (
            SignatureScheme::RSA_PSS_SHA512,
            &[webpki_algs::RSA_PSS_2048_8192_SHA512_LEGACY_KEY],
        ),
        (
            SignatureScheme::RSA_PSS_SHA384,
            &[webpki_algs::RSA_PSS_2048_8192_SHA384_LEGACY_KEY],
        ),
        (
            SignatureScheme::RSA_PSS_SHA256,
            &[webpki_algs::RSA_PSS_2048_8192_SHA256_LEGACY_KEY],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA512,
            &[webpki_algs::RSA_PKCS1_2048_8192_SHA512],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA384,
            &[webpki_algs::RSA_PKCS1_2048_8192_SHA384],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA256,
            &[webpki_algs::RSA_PKCS1_2048_8192_SHA256],
        ),
    ],
};
