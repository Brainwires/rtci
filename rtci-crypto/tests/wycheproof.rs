//! Project Wycheproof (C2SP/wycheproof, `testvectors_v1/`, Apache-2.0) through the provider
//! trait, for every built-in provider this build has (`crypto-ring`, `crypto-aws-lc-rs`).
//!
//! The vectors are the upstream files, unmodified, under `tests/vectors/wycheproof/` (commit,
//! licence and how to refresh them in its README). Each case goes through the same
//! [`RTCCrypto`] calls the engine makes; nothing reaches a backend directly. Every case of a
//! file is accounted for in exactly one of four ways, and the four numbers are declared per
//! file in [`FILES`], so a case that stops being run (or a file that grows) fails the test:
//!
//! * `run`: every parameter of the case is one the trait can express, and its `result` is
//!   checked (see the per-flag policy for `acceptable` below);
//! * `refused`: an `invalid` case whose parameters the trait cannot select (an IV or tag size
//!   the algorithm does not have): the call must fail, which it does for that reason first;
//! * `verdict`: a key-agreement case. [`RTCCrypto::start_key_exchange`] draws its own ephemeral
//!   private key and the trait has no way to import one, so the shared secret of the vector
//!   cannot be compared; what is checked is the verdict on the peer's public key (accepted with
//!   a secret of the curve's length, or refused), through both `complete` and
//!   [`RTCCrypto::key_exchange_respond`];
//! * `not expressible`: a `valid` or `acceptable` case with a parameter the trait does not
//!   have (an AES-192 key, a 128-bit GCM IV, a CCM tag of 12 bytes, PKCS#7 padding, which the
//!   DTLS record layer checks and not the provider). Listed on stderr, never silently skipped.
//!
//! Policy for `acceptable` (and for `valid` cases whose flag says a library may refuse):
//!
//! * ECDH `CompressedPoint` / `CompressedPublic`: MUST be refused. The share on the wire is the
//!   uncompressed point (RFC 8446 section 4.2.8.2, `legacy_form = 4`; RFC 8422 section 5.4.1),
//!   and `ActiveKeyExchange::complete` takes that wire encoding.
//! * X25519 (`Twist`, `NonCanonicalPublic`, `SmallPublicKey`, `LowOrderPublic`,
//!   `SpecialPublicKey`, `ZeroSharedSecret`, ...): refused exactly when the vector's shared
//!   secret is all zeros. RFC 7748 section 5 requires accepting every 32-byte input (twist
//!   points and non-canonical encodings included), and RFC 8446 section 7.4.2 (with RFC 7748
//!   section 6.1) requires refusing an all-zero result. With a clamped scalar the result is
//!   zero for a point of small order whatever the private key, so the verdict does not depend
//!   on the ephemeral key the provider drew.
//! * Ed25519 `SmallOrderPublicKey`, `MixedOrderPublicKey`: either outcome (counted and
//!   printed). RFC 8032 section 5.1.7 allows the cofactored and the cofactorless equation, and
//!   neither TLS 1.3 nor DTLS asks for a stricter public-key policy.
//! * RSA PKCS#1 `MissingNull`: either outcome from the provider alone; MUST be accepted by the
//!   engine's verification (the provider, then
//!   [`rtci_crypto::verify_rsa_pkcs1_without_digest_parameters`], as `rtci-dtls` composes
//!   them), because RFC 5246 section 4.7 says "implementations MUST accept both without
//!   parameters and with NULL parameters".
//! * RSA PKCS#1 `SmallPublicKey` (`valid`, e = 3): either outcome; Wycheproof's own note says
//!   libraries may refuse such keys (NIST SP 800-56B asks for e > 2^16).
//!
//! Any other `acceptable` flag fails the test, so a refreshed file with a new flag forces a
//! decision here.

#![cfg(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs"))]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use rtci_crypto::{
    AeadAlgorithm, CbcAlgorithm, CryptoAlgorithm, HashAlgorithm, HmacAlgorithm,
    KeyExchangeAlgorithm, PublicKey, PublicKeyEncoding, RTCCrypto, RTCCryptoProvider,
    SignatureScheme, hkdf_expand, hkdf_extract, rsa_pkcs1_hash,
    verify_rsa_pkcs1_without_digest_parameters,
};
use serde_json::Value;

/// Per vendored file: (name, cases, run, refused, verdict, not expressible). The registry
/// (`docs/conformance/vectors.tsv`) holds the same case counts and
/// `scripts/check-vector-registry.py` compares the two.
const FILES: &[(&str, usize, usize, usize, usize, usize)] = &[
    vectors("aes_gcm_test.json", 316, 133, 4, 0, 179),
    vectors("chacha20_poly1305_test.json", 325, 316, 9, 0, 0),
    vectors("aes_ccm_test.json", 552, 86, 22, 0, 444),
    vectors("aes_cbc_pkcs5_test.json", 216, 24, 0, 0, 192),
    vectors("hmac_sha1_test.json", 170, 170, 0, 0, 0),
    vectors("hmac_sha256_test.json", 174, 174, 0, 0, 0),
    vectors("hmac_sha384_test.json", 174, 174, 0, 0, 0),
    vectors("hmac_sha512_test.json", 174, 174, 0, 0, 0),
    vectors("hkdf_sha256_test.json", 86, 86, 0, 0, 0),
    vectors("hkdf_sha384_test.json", 83, 83, 0, 0, 0),
    vectors("hkdf_sha512_test.json", 83, 83, 0, 0, 0),
    vectors("ecdh_secp256r1_ecpoint_test.json", 355, 0, 0, 355, 0),
    vectors("ecdh_secp384r1_ecpoint_test.json", 790, 0, 0, 790, 0),
    vectors("x25519_test.json", 518, 0, 0, 518, 0),
    vectors("ecdsa_secp256r1_sha256_test.json", 484, 484, 0, 0, 0),
    vectors("ecdsa_secp384r1_sha384_test.json", 504, 504, 0, 0, 0),
    vectors("ecdsa_secp384r1_sha256_test.json", 472, 472, 0, 0, 0),
    vectors("ed25519_test.json", 210, 210, 0, 0, 0),
    vectors("rsa_signature_2048_sha256_test.json", 259, 259, 0, 0, 0),
    vectors("rsa_signature_2048_sha384_test.json", 258, 258, 0, 0, 0),
    vectors("rsa_signature_2048_sha512_test.json", 259, 259, 0, 0, 0),
    vectors("rsa_pss_2048_sha256_mgf1_32_test.json", 108, 108, 0, 0, 0),
    vectors("rsa_pss_2048_sha384_mgf1_48_test.json", 141, 141, 0, 0, 0),
    vectors("rsa_pss_3072_sha256_mgf1_32_test.json", 108, 108, 0, 0, 0),
    vectors("rsa_pss_4096_sha512_mgf1_64_test.json", 179, 179, 0, 0, 0),
];

/// The total of the case counts above (6,998), so the table cannot lose a row unnoticed.
const TOTAL_CASES: usize = 6998;

const fn vectors(
    name: &'static str,
    cases: usize,
    run: usize,
    refused: usize,
    verdict: usize,
    not_expressible: usize,
) -> (&'static str, usize, usize, usize, usize, usize) {
    (name, cases, run, refused, verdict, not_expressible)
}

#[allow(clippy::vec_init_then_push)]
fn providers() -> Vec<Arc<dyn RTCCryptoProvider>> {
    let mut providers: Vec<Arc<dyn RTCCryptoProvider>> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push(Arc::new(rtci_crypto::providers::RingProvider::new()));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push(Arc::new(rtci_crypto::providers::AwsLcRsProvider::new()));
    assert!(!providers.is_empty(), "no built-in provider in this build");
    providers
}

fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd-length hex {s:?}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn load(name: &str) -> Value {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "tests",
        "vectors",
        "wycheproof",
        name,
    ]
    .iter()
    .collect();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {key:?}"))
}

fn hex_field(value: &Value, key: &str) -> Vec<u8> {
    hex(str_field(value, key))
}

fn int_field(value: &Value, key: &str) -> usize {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("missing integer field {key:?}")) as usize
}

/// What the vector says about a case.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    Valid,
    Invalid,
    Acceptable,
}

struct Case<'a> {
    group: &'a Value,
    test: &'a Value,
    id: u64,
    expect: Expect,
    flags: Vec<&'a str>,
}

impl Case<'_> {
    fn has_flag(&self, flag: &str) -> bool {
        self.flags.contains(&flag)
    }
}

/// How one case was accounted for.
enum Outcome {
    Run,
    Refused,
    Verdict,
    NotExpressible(String),
}

/// The tally of one file under one provider.
#[derive(Default)]
struct Tally {
    cases: usize,
    run: usize,
    refused: usize,
    verdict: usize,
    not_expressible: Vec<(u64, String)>,
    /// Cases whose policy allows either outcome: flag -> (accepted, refused).
    either: BTreeMap<String, (usize, usize)>,
    failures: Vec<String>,
}

impl Tally {
    fn fail(&mut self, case: &Case<'_>, what: impl std::fmt::Display) {
        self.failures.push(format!(
            "tcId {} ({:?}, flags {:?}): {what}",
            case.id, case.expect, case.flags
        ));
    }

    /// A result checked against `expect`: `accepted` is whether the operation succeeded.
    fn check(&mut self, case: &Case<'_>, expect: Expect, accepted: bool, what: &str) {
        match (expect, accepted) {
            (Expect::Valid, false) => self.fail(case, format!("{what}: a valid case was refused")),
            (Expect::Invalid, true) => {
                self.fail(case, format!("{what}: an invalid case was accepted"))
            }
            (Expect::Acceptable, _) => {
                self.fail(case, format!("{what}: no policy for this acceptable case"))
            }
            _ => {}
        }
    }

    fn either(&mut self, label: &str, accepted: bool) {
        let entry = self.either.entry(label.to_owned()).or_default();
        if accepted {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
    }
}

/// Runs every case of `name` under every provider through `check` and asserts the declared
/// counts and that no case failed.
fn run_file(name: &str, mut check: impl FnMut(&dyn RTCCrypto, &Case<'_>, &mut Tally) -> Outcome) {
    let &(_, cases, run, refused, verdict, not_expressible) = FILES
        .iter()
        .find(|row| row.0 == name)
        .unwrap_or_else(|| panic!("{name} is not declared in FILES"));
    let json = load(name);
    assert_eq!(
        int_field(&json, "numberOfTests"),
        cases,
        "{name}: numberOfTests differs from the declared count"
    );
    for provider in providers() {
        let crypto = provider.crypto();
        let mut tally = Tally::default();
        for group in json["testGroups"].as_array().expect("testGroups") {
            for test in group["tests"].as_array().expect("tests") {
                let case = Case {
                    group,
                    test,
                    id: test["tcId"].as_u64().expect("tcId"),
                    expect: match str_field(test, "result") {
                        "valid" => Expect::Valid,
                        "invalid" => Expect::Invalid,
                        "acceptable" => Expect::Acceptable,
                        other => panic!("{name}: unknown result {other:?}"),
                    },
                    flags: test["flags"]
                        .as_array()
                        .expect("flags")
                        .iter()
                        .map(|f| f.as_str().expect("flag"))
                        .collect(),
                };
                tally.cases += 1;
                match check(crypto, &case, &mut tally) {
                    Outcome::Run => tally.run += 1,
                    Outcome::Refused => tally.refused += 1,
                    Outcome::Verdict => tally.verdict += 1,
                    Outcome::NotExpressible(why) => tally.not_expressible.push((case.id, why)),
                }
            }
        }
        let label = format!("{name} under {}", provider.name());
        eprintln!(
            "{label}: {} cases: {} run, {} refused, {} verdict only, {} not expressible",
            tally.cases,
            tally.run,
            tally.refused,
            tally.verdict,
            tally.not_expressible.len()
        );
        let mut reasons: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
        for (id, why) in &tally.not_expressible {
            reasons.entry(why.as_str()).or_default().push(*id);
        }
        for (why, ids) in reasons {
            eprintln!("  not expressible ({why}): tcId {ids:?}");
        }
        for (flag, (accepted, refused)) in &tally.either {
            eprintln!("  either outcome allowed, {flag}: {accepted} accepted, {refused} refused");
        }
        assert!(
            tally.failures.is_empty(),
            "{label}: {} of {} cases failed:\n{}",
            tally.failures.len(),
            tally.cases,
            tally.failures.join("\n")
        );
        assert_eq!(
            (
                tally.cases,
                tally.run,
                tally.refused,
                tally.verdict,
                tally.not_expressible.len()
            ),
            (cases, run, refused, verdict, not_expressible),
            "{label}: (cases, run, refused, verdict, not expressible) differ from the declaration"
        );
    }
}

#[test]
fn the_declared_files_add_up_and_are_all_vendored() {
    assert_eq!(FILES.len(), 25);
    let mut total = 0;
    for &(name, cases, run, refused, verdict, not_expressible) in FILES {
        assert_eq!(
            run + refused + verdict + not_expressible,
            cases,
            "{name}: the four counts must add up to the cases"
        );
        assert_eq!(int_field(&load(name), "numberOfTests"), cases, "{name}");
        total += cases;
    }
    assert_eq!(total, TOTAL_CASES);
}

// ---- AEAD ----------------------------------------------------------------------------------

/// The AEAD of a group, or why its key cannot be expressed, and whether the group's IV and tag
/// sizes are the algorithm's.
fn aead_case(
    crypto: &dyn RTCCrypto,
    case: &Case<'_>,
    tally: &mut Tally,
    pick: impl Fn(usize, usize) -> Option<(AeadAlgorithm, usize)>,
) -> Outcome {
    let key_bits = int_field(case.group, "keySize");
    let iv_bits = int_field(case.group, "ivSize");
    let tag_bits = int_field(case.group, "tagSize");
    let Some((algorithm, native_tag_bits)) = pick(key_bits, tag_bits) else {
        return Outcome::NotExpressible(format!("{key_bits}-bit key"));
    };
    assert!(
        crypto.supports(CryptoAlgorithm::Aead(algorithm)),
        "the provider must support {algorithm:?}"
    );
    let key = hex_field(case.test, "key");
    let iv = hex_field(case.test, "iv");
    let aad = hex_field(case.test, "aad");
    let msg = hex_field(case.test, "msg");
    let ct = hex_field(case.test, "ct");
    let tag = hex_field(case.test, "tag");
    let expressible = iv_bits == 96 && tag_bits == native_tag_bits;
    if !expressible && case.expect != Expect::Invalid {
        return Outcome::NotExpressible(format!("{iv_bits}-bit IV, {tag_bits}-bit tag"));
    }

    let open = |ct: &[u8], tag: &[u8]| -> Option<Vec<u8>> {
        let mut cipher = crypto.new_aead(algorithm, &key).ok()?;
        let mut buffer = ct.to_vec();
        cipher
            .open_in_place(&iv, &aad, &mut buffer, tag)
            .ok()
            .map(|()| buffer)
    };
    if !expressible {
        if open(&ct, &tag).is_some() {
            tally.fail(case, "an invalid case was accepted");
        }
        return Outcome::Refused;
    }

    match case.expect {
        Expect::Valid => {
            let mut cipher = crypto.new_aead(algorithm, &key).expect("a keyed AEAD");
            assert_eq!(cipher.tag_len() * 8, native_tag_bits);
            let mut buffer = msg.clone();
            let mut out_tag = vec![0; cipher.tag_len()];
            match cipher.seal_in_place(&iv, &aad, &mut buffer, &mut out_tag) {
                Ok(()) if buffer == ct && out_tag == tag => {}
                Ok(()) => tally.fail(case, "seal: wrong ciphertext or tag"),
                Err(e) => tally.fail(case, format!("seal refused: {e}")),
            }
            match open(&ct, &tag) {
                Some(plain) if plain == msg => {}
                Some(_) => tally.fail(case, "open: wrong plaintext"),
                None => tally.fail(case, "open: a valid case was refused"),
            }
        }
        expect => tally.check(case, expect, open(&ct, &tag).is_some(), "open"),
    }
    Outcome::Run
}

#[test]
fn wycheproof_aes_gcm() {
    run_file("aes_gcm_test.json", |crypto, case, tally| {
        aead_case(crypto, case, tally, |key, _| match key {
            128 => Some((AeadAlgorithm::Aes128Gcm, 128)),
            256 => Some((AeadAlgorithm::Aes256Gcm, 128)),
            _ => None,
        })
    });
}

#[test]
fn wycheproof_chacha20_poly1305() {
    run_file("chacha20_poly1305_test.json", |crypto, case, tally| {
        aead_case(crypto, case, tally, |key, _| {
            (key == 256).then_some((AeadAlgorithm::ChaCha20Poly1305, 128))
        })
    });
}

#[test]
fn wycheproof_aes_ccm() {
    run_file("aes_ccm_test.json", |crypto, case, tally| {
        aead_case(crypto, case, tally, |key, tag| match (key, tag) {
            (128, 64) => Some((AeadAlgorithm::Aes128Ccm8, 64)),
            (128, _) => Some((AeadAlgorithm::Aes128Ccm, 128)),
            _ => None,
        })
    });
}

// ---- AES-CBC -------------------------------------------------------------------------------

#[test]
fn wycheproof_aes_cbc() {
    run_file("aes_cbc_pkcs5_test.json", |crypto, case, tally| {
        let key_bits = int_field(case.group, "keySize");
        if key_bits != 256 {
            return Outcome::NotExpressible(format!("{key_bits}-bit key"));
        }
        if case.expect != Expect::Valid {
            return Outcome::NotExpressible(
                "PKCS#7 padding: the record layer checks it, not the provider".into(),
            );
        }
        assert!(crypto.supports(CryptoAlgorithm::Cbc(CbcAlgorithm::Aes256Cbc)));
        let key = hex_field(case.test, "key");
        let iv = hex_field(case.test, "iv");
        let msg = hex_field(case.test, "msg");
        let ct = hex_field(case.test, "ct");
        let pad = 16 - msg.len() % 16;
        let mut padded = msg.clone();
        padded.resize(msg.len() + pad, pad as u8);
        let mut cipher = crypto
            .new_cbc(CbcAlgorithm::Aes256Cbc, &key)
            .expect("a keyed CBC cipher");
        let mut buffer = padded.clone();
        match cipher.encrypt_blocks(&iv, &mut buffer) {
            Ok(()) if buffer == ct => {}
            Ok(()) => tally.fail(case, "encrypt: wrong ciphertext"),
            Err(e) => tally.fail(case, format!("encrypt refused: {e}")),
        }
        let mut buffer = ct.clone();
        match cipher.decrypt_blocks(&iv, &mut buffer) {
            Ok(()) if buffer == padded => {}
            Ok(()) => tally.fail(case, "decrypt: wrong plaintext"),
            Err(e) => tally.fail(case, format!("decrypt refused: {e}")),
        }
        Outcome::Run
    });
}

// ---- HMAC and HKDF -------------------------------------------------------------------------

fn hmac_file(name: &str, algorithm: HmacAlgorithm) {
    run_file(name, |crypto, case, tally| {
        assert!(crypto.supports(CryptoAlgorithm::Hmac(algorithm)));
        let tag_len = int_field(case.group, "tagSize") / 8;
        let key = hex_field(case.test, "key");
        let msg = hex_field(case.test, "msg");
        let tag = hex_field(case.test, "tag");
        assert_eq!(tag.len(), tag_len, "tcId {}", case.id);
        let mut mac = crypto.new_hmac(algorithm, &key).expect("a keyed HMAC");
        let mut full = vec![0; mac.output_len()];
        assert_eq!(full.len(), algorithm.output_len());
        mac.sign(&[&msg], &mut full).expect("a tag");
        // Truncated tags (SRTP's 80 and 32 bits) are a prefix of the full tag.
        tally.check(case, case.expect, full[..tag_len] == tag[..], "sign");
        if tag_len == full.len() {
            tally.check(
                case,
                case.expect,
                mac.verify(&[&msg], &tag).is_ok(),
                "verify",
            );
        }
        Outcome::Run
    });
}

#[test]
fn wycheproof_hmac_sha1() {
    hmac_file("hmac_sha1_test.json", HmacAlgorithm::Sha1);
}

#[test]
fn wycheproof_hmac_sha256() {
    hmac_file("hmac_sha256_test.json", HmacAlgorithm::Sha256);
}

#[test]
fn wycheproof_hmac_sha384() {
    hmac_file("hmac_sha384_test.json", HmacAlgorithm::Sha384);
}

#[test]
fn wycheproof_hmac_sha512() {
    hmac_file("hmac_sha512_test.json", HmacAlgorithm::Sha512);
}

/// HKDF is the crate's own code over the provider's HMAC ([`hkdf_extract`], [`hkdf_expand`]).
fn hkdf_file(name: &str, algorithm: HmacAlgorithm) {
    run_file(name, |crypto, case, tally| {
        let ikm = hex_field(case.test, "ikm");
        let salt = hex_field(case.test, "salt");
        let info = hex_field(case.test, "info");
        let okm = hex_field(case.test, "okm");
        let size = int_field(case.test, "size");
        let derived = hkdf_extract(crypto, algorithm, &salt, &ikm)
            .and_then(|prk| hkdf_expand(crypto, algorithm, prk.as_ref(), &[&info], size));
        match (case.expect, derived) {
            (Expect::Valid, Ok(out)) if out.as_ref() == okm.as_slice() => {}
            (Expect::Valid, Ok(_)) => tally.fail(case, "wrong output keying material"),
            (expect, derived) => tally.check(case, expect, derived.is_ok(), "hkdf"),
        }
        Outcome::Run
    });
}

#[test]
fn wycheproof_hkdf_sha256() {
    hkdf_file("hkdf_sha256_test.json", HmacAlgorithm::Sha256);
}

#[test]
fn wycheproof_hkdf_sha384() {
    hkdf_file("hkdf_sha384_test.json", HmacAlgorithm::Sha384);
}

#[test]
fn wycheproof_hkdf_sha512() {
    hkdf_file("hkdf_sha512_test.json", HmacAlgorithm::Sha512);
}

// ---- Key agreement -------------------------------------------------------------------------

/// The verdict on the peer key `public`, through `complete` and through
/// `key_exchange_respond`: `Some(true)` accepted by both with a secret of `secret_len`
/// bytes, `Some(false)` refused by both, `None` (a failure is recorded) otherwise.
fn agreement_verdict(
    crypto: &dyn RTCCrypto,
    algorithm: KeyExchangeAlgorithm,
    public: &[u8],
    secret_len: usize,
    case: &Case<'_>,
    tally: &mut Tally,
) -> Option<bool> {
    let exchange = crypto
        .start_key_exchange(algorithm)
        .expect("an ephemeral key");
    let completed = exchange.complete(public);
    let responded = crypto.key_exchange_respond(algorithm, public);
    for (path, secret) in [
        ("complete", completed.as_ref().ok().map(|s| s.len())),
        ("respond", responded.as_ref().ok().map(|(_, s)| s.len())),
    ] {
        if let Some(len) = secret
            && len != secret_len
        {
            tally.fail(case, format!("{path}: a {len}-byte secret"));
            return None;
        }
    }
    if completed.is_ok() != responded.is_ok() {
        tally.fail(
            case,
            format!(
                "complete accepted: {}, respond accepted: {}",
                completed.is_ok(),
                responded.is_ok()
            ),
        );
        return None;
    }
    Some(completed.is_ok())
}

fn ecdh_file(name: &str, algorithm: KeyExchangeAlgorithm, secret_len: usize) {
    run_file(name, |crypto, case, tally| {
        assert!(crypto.supports(CryptoAlgorithm::KeyExchange(algorithm)));
        let public = hex_field(case.test, "public");
        let Some(accepted) = agreement_verdict(crypto, algorithm, &public, secret_len, case, tally)
        else {
            return Outcome::Verdict;
        };
        let expect = if case.expect == Expect::Acceptable && case.has_flag("CompressedPoint") {
            // The wire form is the uncompressed point (see the module documentation).
            Expect::Invalid
        } else {
            case.expect
        };
        tally.check(case, expect, accepted, "ecdh");
        Outcome::Verdict
    });
}

#[test]
fn wycheproof_ecdh_p256() {
    ecdh_file(
        "ecdh_secp256r1_ecpoint_test.json",
        KeyExchangeAlgorithm::P256,
        32,
    );
}

#[test]
fn wycheproof_ecdh_p384() {
    ecdh_file(
        "ecdh_secp384r1_ecpoint_test.json",
        KeyExchangeAlgorithm::P384,
        48,
    );
}

#[test]
fn wycheproof_x25519() {
    run_file("x25519_test.json", |crypto, case, tally| {
        let algorithm = KeyExchangeAlgorithm::X25519;
        assert!(crypto.supports(CryptoAlgorithm::KeyExchange(algorithm)));
        let public = hex_field(case.test, "public");
        let shared = hex_field(case.test, "shared");
        assert_eq!((public.len(), shared.len()), (32, 32), "tcId {}", case.id);
        let Some(accepted) = agreement_verdict(crypto, algorithm, &public, 32, case, tally) else {
            return Outcome::Verdict;
        };
        // Refused exactly when the result is all zeros (see the module documentation).
        let expect = if shared.iter().all(|&b| b == 0) {
            Expect::Invalid
        } else {
            Expect::Valid
        };
        tally.check(case, expect, accepted, "x25519");
        Outcome::Verdict
    });
}

// ---- Signatures ----------------------------------------------------------------------------

fn verify(
    crypto: &dyn RTCCrypto,
    scheme: SignatureScheme,
    encoding: PublicKeyEncoding,
    key: &[u8],
    case: &Case<'_>,
) -> bool {
    let msg = hex_field(case.test, "msg");
    let sig = hex_field(case.test, "sig");
    crypto
        .verify_signature(
            scheme,
            PublicKey {
                encoding,
                bytes: key,
            },
            &msg,
            &sig,
        )
        .is_ok()
}

fn ecdsa_file(name: &str, scheme: SignatureScheme) {
    run_file(name, |crypto, case, tally| {
        assert!(crypto.supports(CryptoAlgorithm::Signature(scheme)));
        let key = hex(str_field(&case.group["publicKey"], "uncompressed"));
        let accepted = verify(
            crypto,
            scheme,
            PublicKeyEncoding::EcUncompressedPoint,
            &key,
            case,
        );
        tally.check(case, case.expect, accepted, "ecdsa");
        Outcome::Run
    });
}

#[test]
fn wycheproof_ecdsa_p256_sha256() {
    ecdsa_file(
        "ecdsa_secp256r1_sha256_test.json",
        SignatureScheme::EcdsaP256Sha256,
    );
}

#[test]
fn wycheproof_ecdsa_p384_sha384() {
    ecdsa_file(
        "ecdsa_secp384r1_sha384_test.json",
        SignatureScheme::EcdsaP384Sha384,
    );
}

#[test]
fn wycheproof_ecdsa_p384_sha256() {
    ecdsa_file(
        "ecdsa_secp384r1_sha256_test.json",
        SignatureScheme::EcdsaP384Sha256,
    );
}

#[test]
fn wycheproof_ed25519() {
    run_file("ed25519_test.json", |crypto, case, tally| {
        let scheme = SignatureScheme::Ed25519;
        assert!(crypto.supports(CryptoAlgorithm::Signature(scheme)));
        let key = hex(str_field(&case.group["publicKey"], "pk"));
        let accepted = verify(crypto, scheme, PublicKeyEncoding::Ed25519Raw, &key, case);
        if case.expect == Expect::Acceptable {
            match case
                .flags
                .iter()
                .find(|f| matches!(*f, &"SmallOrderPublicKey" | &"MixedOrderPublicKey"))
            {
                Some(flag) => tally.either(flag, accepted),
                None => tally.check(case, case.expect, accepted, "ed25519"),
            }
        } else {
            tally.check(case, case.expect, accepted, "ed25519");
        }
        Outcome::Run
    });
}

fn rsa_pkcs1_file(name: &str, scheme: SignatureScheme, hash: HashAlgorithm) {
    run_file(name, |crypto, case, tally| {
        assert!(crypto.supports(CryptoAlgorithm::Signature(scheme)));
        assert_eq!(rsa_pkcs1_hash(scheme), Some(hash));
        let key = hex_field(case.group, "publicKeyAsn");
        let provider = verify(crypto, scheme, PublicKeyEncoding::RsaPkcs1Der, &key, case);
        // The engine's verification (rtci-dtls `verify_signature`): the provider, then the
        // DigestInfo without parameters.
        let engine = provider || {
            let digest = crypto
                .hash(hash, &hex_field(case.test, "msg"))
                .expect("a digest");
            verify_rsa_pkcs1_without_digest_parameters(
                scheme,
                &key,
                &digest,
                &hex_field(case.test, "sig"),
            )
            .is_ok()
        };
        if case.has_flag("SmallPublicKey") && case.expect == Expect::Valid {
            tally.either("SmallPublicKey (provider)", provider);
            tally.either("SmallPublicKey (engine)", engine);
        } else if case.expect == Expect::Acceptable && case.flags == ["MissingNull"] {
            tally.either("MissingNull (provider)", provider);
            tally.check(case, Expect::Valid, engine, "engine (RFC 5246 section 4.7)");
        } else {
            tally.check(case, case.expect, provider, "provider");
            tally.check(case, case.expect, engine, "engine");
        }
        Outcome::Run
    });
}

#[test]
fn wycheproof_rsa_pkcs1_2048_sha256() {
    rsa_pkcs1_file(
        "rsa_signature_2048_sha256_test.json",
        SignatureScheme::RsaPkcs1Sha256,
        HashAlgorithm::Sha256,
    );
}

#[test]
fn wycheproof_rsa_pkcs1_2048_sha384() {
    rsa_pkcs1_file(
        "rsa_signature_2048_sha384_test.json",
        SignatureScheme::RsaPkcs1Sha384,
        HashAlgorithm::Sha384,
    );
}

#[test]
fn wycheproof_rsa_pkcs1_2048_sha512() {
    rsa_pkcs1_file(
        "rsa_signature_2048_sha512_test.json",
        SignatureScheme::RsaPkcs1Sha512,
        HashAlgorithm::Sha512,
    );
}

fn rsa_pss_file(name: &str, scheme: SignatureScheme) {
    run_file(name, |crypto, case, tally| {
        assert!(crypto.supports(CryptoAlgorithm::Signature(scheme)));
        let key = hex_field(case.group, "publicKeyAsn");
        let accepted = verify(crypto, scheme, PublicKeyEncoding::RsaPkcs1Der, &key, case);
        tally.check(case, case.expect, accepted, "rsa-pss");
        Outcome::Run
    });
}

#[test]
fn wycheproof_rsa_pss_2048_sha256() {
    rsa_pss_file(
        "rsa_pss_2048_sha256_mgf1_32_test.json",
        SignatureScheme::RsaPssSha256,
    );
}

#[test]
fn wycheproof_rsa_pss_2048_sha384() {
    rsa_pss_file(
        "rsa_pss_2048_sha384_mgf1_48_test.json",
        SignatureScheme::RsaPssSha384,
    );
}

#[test]
fn wycheproof_rsa_pss_3072_sha256() {
    rsa_pss_file(
        "rsa_pss_3072_sha256_mgf1_32_test.json",
        SignatureScheme::RsaPssSha256,
    );
}

#[test]
fn wycheproof_rsa_pss_4096_sha512() {
    rsa_pss_file(
        "rsa_pss_4096_sha512_mgf1_64_test.json",
        SignatureScheme::RsaPssSha512,
    );
}
