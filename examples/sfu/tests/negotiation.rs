//! What the SFU answers a Chromium simulcast publisher (a recorded WHIP offer: three RIDs, the
//! dependency descriptor and the video layers allocation offered): every layer is taken, and
//! the two extensions an SFU routes by are kept under the offer's ids.

use std::net::SocketAddr;
use std::time::Instant;

use bytes::Bytes;
use rtci_sfu_example::http::SfuHttp;
use rtci_sfu_example::sfu::{Role, Sfu, SfuConfig};
use rtci_whip::Protocol;
use rtci_whip::client::{Client, OfferOutcome};

const CHROMIUM_SIMULCAST_OFFER: &str = include_str!(
    "../../../tests/fixtures/browser-sdp/chromium--simulcast-three-rids-reach-rust--1-offer.sdp"
);

fn sfu() -> Sfu {
    let local: SocketAddr = "192.0.2.1:5000".parse().unwrap();
    Sfu::new(SfuConfig::new(local))
}

/// RFC 8853 section 5.3.2 (the answer receives the offered simulcast streams), RFC 9725 sections
/// 4.2 and 4.4.4 (`recvonly`, the server's candidate in the answer, the DTLS server role), and the
/// layer allocation (libwebrtc's video-layers-allocation00) negotiated so the SFU can read it.
#[test]
fn a_chromium_simulcast_offer_is_answered_with_every_layer_and_the_layer_extensions() {
    let mut sfu = sfu();
    let now = Instant::now();
    let created = sfu
        .publish(now, CHROMIUM_SIMULCAST_OFFER)
        .expect("answered");
    let answer = created.answer.replace("\r\n", "\n");
    assert!(answer.contains("a=recvonly"), "{answer}");
    assert!(answer.contains("a=simulcast:recv q;h;f"), "{answer}");
    for rid in ["q", "h", "f"] {
        assert!(answer.contains(&format!("a=rid:{rid} recv")), "{answer}");
    }
    assert!(
        answer.contains(
            "a=extmap:14 http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00"
        ),
        "{answer}"
    );
    assert!(
        answer.contains(
            "a=extmap:13 https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension"
        ),
        "{answer}"
    );
    assert!(answer.contains("a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id"));
    assert!(
        answer.contains("a=setup:passive"),
        "the SFU is the DTLS server"
    );
    assert!(
        answer.contains("192.0.2.1 5000 typ host"),
        "the shared port: {answer}"
    );
    assert!(answer.contains("a=end-of-candidates"), "{answer}");
    assert_eq!(sfu.role(&created.id), Some(Role::Publisher));
    assert_eq!(sfu.publisher(), Some(created.id.as_str()));
    // The remote ICE credentials are the offer's, for telling trickle from restart.
    let (ufrag, pwd, _) = sfu.ice_session(&created.id).unwrap();
    assert_eq!((ufrag, pwd), ("dUVr", "d0uG5exuN2LqwarTgj5EC7Gs"));
}

/// Over HTTP: the WHIP POST is a 201 with Location and ETag; a second publisher is a 409; a WHEP
/// player before any media is a 409 with Retry-After (draft-ietf-wish-whep-05 section 4.3.9); a
/// restart PATCH is a 422 (RFC 9725 section 4.3.1: trickle is supported, restarts are not); a
/// trickle PATCH without If-Match is a 428; a session of the other protocol is not found; a
/// DELETE ends the publisher.
#[test]
fn the_whip_and_whep_endpoints_answer_as_the_protocols_say() {
    let mut sfu = sfu();
    let front = SfuHttp::new(vec![], None);
    let now = Instant::now();
    let whip = Client::new(
        Protocol::Whip,
        "http://sfu.test/whip".parse().unwrap(),
        None,
    );
    let response = front.handle(
        &mut sfu,
        now,
        &whip.offer_request(CHROMIUM_SIMULCAST_OFFER).unwrap(),
    );
    assert_eq!(response.status(), http::StatusCode::CREATED);
    let OfferOutcome::Created(session) = whip.read_offer_response(&response).unwrap() else {
        panic!("created");
    };
    assert!(session.url.path().starts_with("/whip/session/"));
    assert!(session.etag.is_some());

    let again = front.handle(
        &mut sfu,
        now,
        &whip.offer_request(CHROMIUM_SIMULCAST_OFFER).unwrap(),
    );
    assert_eq!(again.status(), http::StatusCode::CONFLICT);

    let whep = Client::new(
        Protocol::Whep,
        "http://sfu.test/whep".parse().unwrap(),
        None,
    );
    let early = front.handle(
        &mut sfu,
        now,
        &whep.offer_request(CHROMIUM_SIMULCAST_OFFER).unwrap(),
    );
    assert_eq!(early.status(), http::StatusCode::CONFLICT);
    assert_eq!(early.headers()[http::header::RETRY_AFTER], "1");

    let restart = rtci_whip::sdpfrag::SdpFrag::for_section(
        "0",
        "",
        "newu",
        "newpasswordnewpassword",
        vec![],
        false,
    );
    let response = front.handle(&mut sfu, now, &session.restart_request(&restart).unwrap());
    assert_eq!(response.status(), http::StatusCode::UNPROCESSABLE_ENTITY);

    let trickle = rtci_whip::sdpfrag::SdpFrag::for_section(
        "0",
        "",
        "dUVr",
        "d0uG5exuN2LqwarTgj5EC7Gs",
        vec!["candidate:1 1 udp 2130706431 192.0.2.9 40000 typ host".to_owned()],
        true,
    );
    let mut no_if_match = session.trickle_request(&trickle).unwrap();
    no_if_match.headers_mut().remove(http::header::IF_MATCH);
    let response = front.handle(&mut sfu, now, &no_if_match);
    assert_eq!(response.status(), http::StatusCode::PRECONDITION_REQUIRED);
    let response = front.handle(&mut sfu, now, &session.trickle_request(&trickle).unwrap());
    assert_eq!(response.status(), http::StatusCode::NO_CONTENT);

    // The publisher's session is not a WHEP session.
    let id = session.url.path().rsplit('/').next().unwrap().to_owned();
    let wrong = http::Request::delete(format!("/whep/session/{id}"))
        .body(Bytes::new())
        .unwrap();
    assert_eq!(
        front.handle(&mut sfu, now, &wrong).status(),
        http::StatusCode::NOT_FOUND
    );

    let delete = front.handle(&mut sfu, now, &session.delete_request().unwrap());
    assert_eq!(delete.status(), http::StatusCode::OK);
    assert_eq!(sfu.publisher(), None);
    assert_eq!(sfu.role(&id), None);
    // The endpoint takes SDP only.
    let mut text = whip.offer_request(CHROMIUM_SIMULCAST_OFFER).unwrap();
    text.headers_mut()
        .insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
    assert_eq!(
        front.handle(&mut sfu, now, &text).status(),
        http::StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}
