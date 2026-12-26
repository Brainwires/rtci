#![no_main]
//! Parser + state-machine target: RFC 3261 SIP message parsing (`SipMessage::parse`),
//! HTTP/SIP Digest challenge & authorization parsing (`SipDigestChallenge::parse`,
//! `SipDigestAuth::parse`), and driving both UAC and UAS `SipCallSession` state machines
//! with arbitrary untrusted SIP messages.

use libfuzzer_sys::fuzz_target;
use rtci_sdp::sip::{
    SipCallConfig, SipCallSession, SipCredentials, SipDigestAuth, SipDigestChallenge, SipMessage,
    SipUri,
};

fn test_config(tag: &str, call_id: &str) -> SipCallConfig {
    SipCallConfig {
        local_uri: SipUri::new(Some("alice"), "example.com", None),
        local_contact: SipUri::new(Some("alice"), "192.0.2.10", Some(5060))
            .with_param("transport", Some("udp")),
        via_host: "192.0.2.10".to_owned(),
        via_port: Some(5060),
        transport: "UDP".to_owned(),
        local_tag: tag.to_owned(),
        call_id: call_id.to_owned(),
        branch_prefix: "z9hG4bKfuzz".to_owned(),
        credentials: Some(SipCredentials {
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        }),
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. Single SIP message parsing + round-trip check + typed header getters.
    if let Ok(msg) = SipMessage::parse(data) {
        let encoded = msg.to_bytes();
        let _ = SipMessage::parse(&encoded);
        let _ = msg.from();
        let _ = msg.to();
        let _ = msg.cseq();
        let _ = msg.call_id();
        let _ = msg.vias();
        let _ = msg.sdp_body();

        // Feed the parsed message into fresh UAC and UAS sessions.
        let mut uac = SipCallSession::new_uac(
            test_config("uac-tag", "fuzz-call-id"),
            SipUri::new(Some("bob"), "example.org", None),
        );
        let _ = uac.start_invite(None);
        let _ = uac.handle_message(&msg);

        let mut uas = SipCallSession::new_uas(test_config("uas-tag", "fuzz-call-id"));
        let _ = uas.handle_message(&msg);
    }

    // 2. Digest challenge / auth header parsers on UTF-8 inputs.
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = SipDigestChallenge::parse(text);
        let _ = SipDigestAuth::parse(text);
        let _ = SipUri::parse(text);
    }

    // 3. Multi-message sequence fed to UAC and UAS sessions, delimited by `\x00`.
    let mut uac = SipCallSession::new_uac(
        test_config("uac-seq", "fuzz-seq-call"),
        SipUri::new(Some("bob"), "example.org", None),
    );
    let _ = uac.start_invite(None);
    let mut uas = SipCallSession::new_uas(test_config("uas-seq", "fuzz-seq-call"));

    for chunk in data.split(|&b| b == 0).take(16) {
        if let Ok(msg) = SipMessage::parse(chunk) {
            let _ = uac.handle_message(&msg);
            let _ = uas.handle_message(&msg);
        }
    }
});
