use crate::sdpfrag::*;

/// RFC 9725 figure 3 (the trickle PATCH body), with the candidate lines unfolded as the RFC
/// notes they are on the wire.
const RFC9725_FIGURE_3: &str = "a=group:BUNDLE 0 1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
a=ice-ufrag:EsAw\r\n\
a=ice-pwd:P2uYro0UCOQ4zxjKXaWCBui1\r\n\
a=candidate:1387637174 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag EsAw network-id 1\r\n\
a=candidate:3471623853 1 udp 2122194687 198.51.100.2 61765 typ host generation 0 ufrag EsAw network-id 2\r\n\
a=candidate:473322822 1 tcp 1518280447 192.0.2.1 9 typ host tcptype active generation 0 ufrag EsAw network-id 1\r\n\
a=candidate:2154773085 1 tcp 1518214911 198.51.100.2 9 typ host tcptype active generation 0 ufrag EsAw network-id 2\r\n\
a=end-of-candidates\r\n";

/// RFC 9725 figure 4, the ICE restart response body.
const RFC9725_FIGURE_4_RESPONSE: &str = "a=ice-lite\r\n\
a=ice-options:trickle ice2\r\n\
a=group:BUNDLE 0 1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
a=ice-ufrag:289b31b754eaa438\r\n\
a=ice-pwd:0b66f472495ef0ccac7bda653ab6be49ea13114472a5d10a\r\n\
a=candidate:1 1 udp 2130706431 198.51.100.1 39132 typ host\r\n\
a=end-of-candidates\r\n";

/// RFC 8840 figure 7: session-level credentials, two pseudo m= lines, each ending its
/// candidates.
const RFC8840_FIGURE_7: &str = "a=ice-pwd:asd88fgpdd777uzjYhagZg\n\
a=ice-ufrag:8hhY\n\
m=audio 9 RTP/AVP 0\n\
a=mid:1\n\
a=candidate:1 1 UDP 2130706432 2001:db8:a0b:12f0::1 5000 typ host\n\
a=candidate:1 1 UDP 2130706431 192.0.2.1 5010 typ host\n\
a=end-of-candidates\n\
m=audio 9 RTP/AVP 0\n\
a=mid:2\n\
a=candidate:1 1 UDP 2130706432 2001:db8:a0b:12f0::1 6000 typ host\n\
a=end-of-candidates\n";

/// RFC 9725 section 4.3.2: the PATCH carries the mid of the bundle's tagged m= line, the
/// current credentials at the level the description had them, and the candidates.
#[test]
fn rfc9725_figure_3_trickle_fragment_parses() {
    let frag = SdpFrag::parse(RFC9725_FIGURE_3.as_bytes()).unwrap();
    assert_eq!(frag.bundle, Some(vec!["0".to_owned(), "1".to_owned()]));
    assert_eq!(frag.media.len(), 1);
    let m = &frag.media[0];
    assert_eq!(m.media_line, "audio 9 UDP/TLS/RTP/SAVPF 111");
    assert_eq!(m.mid.as_deref(), Some("0"));
    assert_eq!(
        frag.credentials(),
        Some(("EsAw", "P2uYro0UCOQ4zxjKXaWCBui1"))
    );
    assert_eq!(m.candidates.len(), 4);
    assert!(m.candidates[0].starts_with("candidate:1387637174 1 udp 2122260223 192.0.2.1 61764"));
    assert!(m.end_of_candidates);
    assert!(!frag.end_of_candidates, "media-level, not session-level");
    assert!(frag.ends_candidates("0"));
    assert!(!frag.ends_candidates("1"));
    // The same credentials as the session: a trickle, not a restart.
    assert!(!frag.is_restart("EsAw", "P2uYro0UCOQ4zxjKXaWCBui1"));
    // RFC 9725 section 4.3.3: other credentials are a restart.
    assert!(frag.is_restart("ysXw", "P2uYro0UCOQ4zxjKXaWCBui1"));
    assert!(frag.is_restart("EsAw", "other"));
    let all: Vec<_> = frag.candidates().collect();
    assert_eq!(all.len(), 4);
    assert!(all.iter().all(|(mid, _)| *mid == Some("0")));
}

/// RFC 9725 section 4.3.3: the restart response repeats ice-lite and ice-options of the answer
/// (both sides "MUST ensure that the HTTP PATCH request and response bodies include the same
/// "ice-options," "ice-pacing," and "ice-lite" attributes"); written back, it is the same body.
#[test]
fn rfc9725_figure_4_restart_response_round_trips_byte_for_byte() {
    let frag = SdpFrag::parse(RFC9725_FIGURE_4_RESPONSE.as_bytes()).unwrap();
    assert!(frag.ice_lite);
    assert_eq!(frag.ice_options.as_deref(), Some("trickle ice2"));
    assert_eq!(
        frag.credentials(),
        Some((
            "289b31b754eaa438",
            "0b66f472495ef0ccac7bda653ab6be49ea13114472a5d10a"
        ))
    );
    assert_eq!(frag.to_body(), RFC9725_FIGURE_4_RESPONSE);
}

/// RFC 8840 section 4.4: lines before the first pseudo m= line are session level ("ice-pwd" and
/// "ice-ufrag" "MUST appear at the same level as the ones in the Offer/Answer"), the others
/// belong to the m= line above them; LF line endings are read too.
#[test]
fn rfc8840_figure_7_session_level_credentials_and_two_sections() {
    let frag = SdpFrag::parse(RFC8840_FIGURE_7.as_bytes()).unwrap();
    assert_eq!(frag.ice_ufrag.as_deref(), Some("8hhY"));
    assert_eq!(frag.credentials(), Some(("8hhY", "asd88fgpdd777uzjYhagZg")));
    assert_eq!(frag.media.len(), 2);
    assert_eq!(frag.media[0].mid.as_deref(), Some("1"));
    assert_eq!(frag.media[0].candidates.len(), 2);
    assert_eq!(frag.media[1].mid.as_deref(), Some("2"));
    assert_eq!(frag.media[1].candidates.len(), 1);
    let mids: Vec<_> = frag.candidates().map(|(mid, _)| mid).collect();
    assert_eq!(mids, vec![Some("1"), Some("1"), Some("2")]);
    // Written back with CRLF and read again: the same fragment.
    let again = SdpFrag::parse(frag.to_body().as_bytes()).unwrap();
    assert_eq!(again, frag);
}

/// RFC 8840 section 9.2: "An Agent MUST ignore any received unknown extension-attribute-fields",
/// a receiver "MUST treat them [attribute names of the earlier grammar] as case insensitive",
/// and the content of a pseudo m= line is ignored (section 4.4).
#[test]
fn unknown_attributes_are_ignored_and_names_are_case_insensitive() {
    let body = "a=ICE-UFRAG:abcd\r\na=Ice-Pwd:secretsecretsecretsecret\r\na=x-future:1\r\n\
m=video 0 whatever\r\na=MID:v\r\na=x-other\r\na=Candidate:1 1 udp 1 192.0.2.9 4000 typ host\r\n";
    let frag = SdpFrag::parse(body.as_bytes()).unwrap();
    assert_eq!(
        frag.credentials(),
        Some(("abcd", "secretsecretsecretsecret"))
    );
    assert_eq!(frag.media[0].mid.as_deref(), Some("v"));
    assert_eq!(
        frag.media[0].candidates,
        vec!["candidate:1 1 udp 1 192.0.2.9 4000 typ host".to_owned()]
    );
}

/// The grammar (RFC 8840 section 9.2) has a= and m= lines only, candidates and mid at media
/// level only, and every pseudo m= line that updates candidates names its section with a=mid
/// (section 4.4: "Agents MUST include a pseudo "m=" line and an identification tag in a "mid"
/// attribute for every "m=" line whose candidate list they intend to update").
#[test]
fn malformed_fragments_are_refused() {
    let cases: [(&str, SdpFragError); 5] = [
        ("v=0\r\n", SdpFragError::UnexpectedLine(1)),
        ("not sdp\r\n", SdpFragError::NotAnSdpLine(1)),
        (
            "a=candidate:1 1 udp 1 192.0.2.1 1 typ host\r\n",
            SdpFragError::MediaAttributeAtSessionLevel(1),
        ),
        (
            "a=ice-ufrag:x\r\na=mid:0\r\n",
            SdpFragError::MediaAttributeAtSessionLevel(2),
        ),
        (
            "m=audio 9 RTP/AVP 0\r\na=candidate:1 1 udp 1 192.0.2.1 1 typ host\r\n",
            SdpFragError::MissingMid(0),
        ),
    ];
    for (body, error) in cases {
        assert_eq!(SdpFrag::parse(body.as_bytes()), Err(error), "{body:?}");
    }
    assert_eq!(SdpFrag::parse(&[0xff, 0xfe]), Err(SdpFragError::NotUtf8));
}

/// What a client builds for one BUNDLE group (RFC 9725 section 4.3.2: "the SDP fragment will
/// contain only the offerer-tagged "m=" line of the bundle group"), the RFC 8840 default pseudo
/// m= line when the real one is not given, candidates given with or without "a=" / "candidate:".
#[test]
fn a_fragment_for_one_section_is_written_in_rfc8840_order() {
    let frag = SdpFrag::for_section(
        "0",
        "",
        "EsAw",
        "P2uYro0UCOQ4zxjKXaWCBui1",
        vec![
            "candidate:1 1 udp 2122260223 192.0.2.1 61764 typ host".to_owned(),
            "a=candidate:2 1 udp 2122194687 198.51.100.2 61765 typ host".to_owned(),
            "3 1 udp 1 192.0.2.3 5 typ host".to_owned(),
        ],
        true,
    );
    assert_eq!(
        frag.to_body(),
        "m=audio 9 RTP/AVP 0\r\n\
a=mid:0\r\n\
a=ice-ufrag:EsAw\r\n\
a=ice-pwd:P2uYro0UCOQ4zxjKXaWCBui1\r\n\
a=candidate:1 1 udp 2122260223 192.0.2.1 61764 typ host\r\n\
a=candidate:2 1 udp 2122194687 198.51.100.2 61765 typ host\r\n\
a=candidate:3 1 udp 1 192.0.2.3 5 typ host\r\n\
a=end-of-candidates\r\n"
    );
    assert_eq!(SdpFrag::parse(frag.to_body().as_bytes()).unwrap(), frag);
}
