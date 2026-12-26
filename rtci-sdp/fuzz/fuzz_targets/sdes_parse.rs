#![no_main]
//! Parser target: RFC 4568 SDES `a=crypto:` attribute parsing (`SdesCryptoAttribute::parse`
//! and `parse_line`), round-trip serialization, and offer/answer suite negotiation
//! (`negotiate_sdes`).

use libfuzzer_sys::fuzz_target;
use rtci_sdp::attribute::TypedAttribute;
use rtci_sdp::sdes::{SdesCryptoAttribute, SdesCryptoSuite, negotiate_sdes};

const PREFERRED_SUITES: &[SdesCryptoSuite] = &[
    SdesCryptoSuite::AeadAes256Gcm,
    SdesCryptoSuite::AeadAes128Gcm,
    SdesCryptoSuite::AesCm128HmacSha1_80,
    SdesCryptoSuite::AesCm128HmacSha1_32,
    SdesCryptoSuite::F8128HmacSha1_80,
];

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // Single attribute parse + canonical Display -> re-parse round-trip.
    if let Ok(attr) = SdesCryptoAttribute::parse_line(text) {
        assert_eq!(attr.master_key().len(), attr.suite.master_key_len());
        assert_eq!(attr.master_salt().len(), attr.suite.master_salt_len());
        let line = attr.to_sdp_line();
        let reparsed = SdesCryptoAttribute::parse_line(&line)
            .expect("serialized SdesCryptoAttribute must re-parse");
        assert_eq!(reparsed, attr);
    }
    let _ = <SdesCryptoAttribute as TypedAttribute>::parse(text);

    // Multi-line offer list -> negotiate_sdes -> answer_with_key.
    let mut offered = Vec::new();
    for line in text.lines().take(32) {
        if let Ok(attr) = SdesCryptoAttribute::parse_line(line.trim()) {
            offered.push(attr);
        }
    }
    if let Some(selected) = negotiate_sdes(&offered, PREFERRED_SUITES) {
        let local_key = vec![0xA5u8; selected.suite.master_key_len()];
        let local_salt = vec![0x5Au8; selected.suite.master_salt_len()];
        let answer = selected
            .answer_with_key(local_key, local_salt)
            .expect("answer_with_key with exact lengths must succeed");
        let answer_line = answer.to_sdp_line();
        let reparsed = SdesCryptoAttribute::parse_line(&answer_line)
            .expect("answer SdesCryptoAttribute must re-parse");
        assert_eq!(reparsed, answer);
    }
});
