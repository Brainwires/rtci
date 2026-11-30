//! HMAC-SHA-256, HMAC-SHA-384 and HMAC-SHA-512 of every built-in provider against all seven
//! test cases of RFC 4231 section 4 (HMAC-SHA-224 is not a provider operation). Test case 5
//! gives the first 128 bits of the tag only (section 4.6), which is how SRTP and SFrame use a
//! truncated tag: the comparison is over that prefix. A keyed object is used twice, and a
//! full tag must also pass `verify` and a changed one fail it.

use std::sync::Arc;

use rtci_crypto::{HmacAlgorithm, RTCCryptoProvider};

#[allow(clippy::vec_init_then_push)]
fn providers() -> Vec<Arc<dyn RTCCryptoProvider>> {
    let mut providers: Vec<Arc<dyn RTCCryptoProvider>> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push(Arc::new(rtci_crypto::providers::RingProvider::new()));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push(Arc::new(rtci_crypto::providers::AwsLcRsProvider::new()));
    providers
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// The number of RFC 4231 test cases: seven, each with three hashes here.
const RFC4231_CASES: usize = 7;

/// (key, data, HMAC-SHA-256, HMAC-SHA-384, HMAC-SHA-512), hex, as RFC 4231 section 4 prints
/// them.
const CASES: [(&str, &str, &str, &str, &str); RFC4231_CASES] = [
    (
        "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
        "4869205468657265",
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        concat!(
            "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59c",
            "faea9ea9076ede7f4af152e8b2fa9cb6",
        ),
        concat!(
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cde",
            "daa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854",
        ),
    ),
    (
        "4a656665",
        "7768617420646f2079612077616e7420666f72206e6f7468696e673f",
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        concat!(
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e",
            "8e2240ca5e69e2c78b3239ecfab21649",
        ),
        concat!(
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554",
            "9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737",
        ),
    ),
    (
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        concat!(
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "dddddddddddddddddddddddddddddddddddd",
        ),
        "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
        concat!(
            "88062608d3e6ad8a0aa2ace014c8a86f0aa635d947ac9febe83ef4e55966144b",
            "2a5ab39dc13814b94e3ab6e101a34f27",
        ),
        concat!(
            "fa73b0089d56a284efb0f0756c890be9b1b5dbdd8ee81a3655f83e33b2279d39",
            "bf3e848279a722c806b485a47e67c807b946a337bee8942674278859e13292fb",
        ),
    ),
    (
        "0102030405060708090a0b0c0d0e0f10111213141516171819",
        concat!(
            "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
            "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
        ),
        "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
        concat!(
            "3e8a69b7783c25851933ab6290af6ca77a9981480850009cc5577c6e1f573b4e",
            "6801dd23c4a7d679ccf8a386c674cffb",
        ),
        concat!(
            "b0ba465637458c6990e5a8c5f61d4af7e576d97ff94b872de76f8050361ee3db",
            "a91ca5c11aa25eb4d679275cc5788063a5f19741120c4f2de2adebeb10a298dd",
        ),
    ),
    (
        "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c",
        "546573742057697468205472756e636174696f6e",
        "a3b6167473100ee06e0c796c2955552b",
        "3abf34c3503b2a23a46efc619baef897",
        "415fad6271580a531d4179bc891d87a6",
    ),
    (
        concat!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaa",
        ),
        concat!(
            "54657374205573696e67204c6172676572205468616e20426c6f636b2d53697a",
            "65204b6579202d2048617368204b6579204669727374",
        ),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        concat!(
            "4ece084485813e9088d2c63a041bc5b44f9ef1012a2b588f3cd11f05033ac4c6",
            "0c2ef6ab4030fe8296248df163f44952",
        ),
        concat!(
            "80b24263c7c1a3ebb71493c1dd7be8b49b46d1f41b4aeec1121b013783f8f352",
            "6b56d037e05f2598bd0fd2215d6a1e5295e64f73f63f0aec8b915a985d786598",
        ),
    ),
    (
        concat!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaa",
        ),
        concat!(
            "5468697320697320612074657374207573696e672061206c6172676572207468",
            "616e20626c6f636b2d73697a65206b657920616e642061206c61726765722074",
            "68616e20626c6f636b2d73697a6520646174612e20546865206b6579206e6565",
            "647320746f20626520686173686564206265666f7265206265696e6720757365",
            "642062792074686520484d414320616c676f726974686d2e",
        ),
        "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
        concat!(
            "6617178e941f020d351e2f254e8fd32c602420feb0b8fb9adccebb82461e99c5",
            "a678cc31e799176d3860e6110c46523e",
        ),
        concat!(
            "e37b6a775dc87dbaa4dfa9f96e5e3ffddebd71f8867289865df5a32d20cdc944",
            "b6022cac3c4982b10d5eeb55c3e4de15134676fb6de0446065c97440fa8c6a58",
        ),
    ),
];

#[test]
fn hmac_sha2_matches_every_test_case_of_rfc_4231_with_every_provider() {
    let providers = providers();
    if cfg!(any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")) {
        assert!(!providers.is_empty());
    }
    let mut checked = 0;
    for provider in &providers {
        for (n, (key, data, sha256, sha384, sha512)) in CASES.iter().enumerate() {
            let (key, data) = (hex(key), hex(data));
            for (algorithm, expected) in [
                (HmacAlgorithm::Sha256, sha256),
                (HmacAlgorithm::Sha384, sha384),
                (HmacAlgorithm::Sha512, sha512),
            ] {
                let expected = hex(expected);
                let label = format!("{} test case {} {algorithm:?}", provider.name(), n + 1);
                let mut mac = provider
                    .crypto()
                    .new_hmac(algorithm, &key)
                    .expect("a keyed HMAC");
                assert_eq!(mac.output_len(), algorithm.output_len(), "{label}");
                for use_number in 0..2 {
                    let mut tag = vec![0u8; mac.output_len()];
                    mac.sign(&[&data], &mut tag).expect("a tag");
                    assert_eq!(
                        tag[..expected.len()],
                        expected[..],
                        "{label}, use {use_number} of the object"
                    );
                }
                if expected.len() == mac.output_len() {
                    mac.verify(&[&data], &expected).expect("the tag verifies");
                    let mut wrong = expected.clone();
                    wrong[expected.len() - 1] ^= 1;
                    assert!(mac.verify(&[&data], &wrong).is_err(), "{label}");
                } else {
                    // Test case 5: truncated to 128 bits.
                    assert_eq!((n + 1, expected.len()), (5, 16), "{label}");
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, providers.len() * RFC4231_CASES * 3);
}
