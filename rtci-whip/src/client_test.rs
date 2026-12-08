use std::time::Duration;

use bytes::Bytes;
use http::{Method, Response, StatusCode, header};
use url::Url;

use crate::client::*;
use crate::etag::{EntityTag, IfMatch};
use crate::link::IceServer;
use crate::sdpfrag::SdpFrag;
use crate::server::{Endpoint, PatchKind, ServerRequest};
use crate::{APPLICATION_SDP, APPLICATION_TRICKLE_ICE_SDPFRAG, Protocol};

const OFFER: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n";
const ANSWER: &str = "v=0\r\no=- 3 4 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n";

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

/// The whole WHIP exchange between this crate's client and server types, the way RFC 9725
/// lays it out: POST (section 4.2) -> 201 with Location, ETag and ICE servers; a trickle PATCH
/// carrying the ETag (section 4.3.2) -> 204; a restart PATCH with `If-Match: "*"` (section
/// 4.3.3) -> 200 and a new ETag the client keeps; DELETE without If-Match (section 4.3.1).
#[test]
fn a_whip_client_and_endpoint_go_through_a_whole_session() {
    let endpoint = Endpoint::new(Protocol::Whip, "/whip", "/whip/session/")
        .with_ice_servers(vec![IceServer::new("stun:stun.example.net")])
        .with_bearer_auth(|t| t == "token");
    let client = Client::new(
        Protocol::Whip,
        url("https://whip.example.com/whip"),
        Some("token".to_owned()),
    );

    let post = client.offer_request(OFFER).unwrap();
    assert_eq!(post.method(), Method::POST);
    assert_eq!(post.headers()[header::CONTENT_TYPE], APPLICATION_SDP);
    assert_eq!(post.headers()[header::AUTHORIZATION], "Bearer token");
    assert!(post.headers().get(header::IF_MATCH).is_none());
    let Ok(ServerRequest::Offer { offer }) = endpoint.parse(&post) else {
        panic!("an offer");
    };
    assert_eq!(offer, OFFER);
    let etag = EntityTag::new("ice-1").unwrap();
    let created = endpoint.created("s1", ANSWER, Some(&etag));
    let OfferOutcome::Created(mut session) = client.read_offer_response(&created).unwrap() else {
        panic!("created");
    };
    // The relative Location resolves against the endpoint URL.
    assert_eq!(
        session.url.as_str(),
        "https://whip.example.com/whip/session/s1"
    );
    assert_eq!(session.etag, Some(etag.clone()));
    assert_eq!(session.answer.as_deref(), Some(ANSWER));
    assert_eq!(
        session.ice_servers,
        vec![IceServer::new("stun:stun.example.net")]
    );

    // Trickle: the current ICE credentials, If-Match the ETag.
    let (ufrag, pwd) = ("EsAw", "P2uYro0UCOQ4zxjKXaWCBui1");
    let trickle = SdpFrag::for_section(
        "0",
        "",
        ufrag,
        pwd,
        vec!["candidate:1 1 udp 2122260223 192.0.2.1 61764 typ host".to_owned()],
        false,
    );
    let patch = session.trickle_request(&trickle).unwrap();
    assert_eq!(patch.method(), Method::PATCH);
    assert_eq!(patch.uri(), "https://whip.example.com/whip/session/s1");
    assert_eq!(
        patch.headers()[header::CONTENT_TYPE],
        APPLICATION_TRICKLE_ICE_SDPFRAG
    );
    assert_eq!(patch.headers()[header::IF_MATCH], "\"ice-1\"");
    // The server sees the path of the URL.
    let patch = with_path(patch);
    let Ok(ServerRequest::Patch {
        session: id,
        if_match,
        fragment,
    }) = endpoint.parse(&patch)
    else {
        panic!("a patch");
    };
    assert_eq!(id, "s1");
    assert_eq!(fragment, trickle);
    assert_eq!(
        endpoint
            .patch_kind(&fragment, &if_match, ufrag, pwd, &etag)
            .ok(),
        Some(PatchKind::Trickle)
    );
    session.read_trickle_response(&endpoint.trickled()).unwrap();

    // Restart: new credentials, If-Match "*".
    let restart = SdpFrag::for_section("0", "", "ysXw", "vw5LmwG4y/e6dPP/zAP9Gp5k", vec![], false);
    let patch = with_path(session.restart_request(&restart).unwrap());
    assert_eq!(patch.headers()[header::IF_MATCH], "\"*\"");
    let Ok(ServerRequest::Patch {
        if_match, fragment, ..
    }) = endpoint.parse(&patch)
    else {
        panic!("a patch");
    };
    assert_eq!(if_match, IfMatch::Any);
    assert_eq!(
        endpoint
            .patch_kind(&fragment, &if_match, ufrag, pwd, &etag)
            .ok(),
        Some(PatchKind::Restart)
    );
    let new_etag = EntityTag::new("ice-2").unwrap();
    let server_frag = SdpFrag::for_section(
        "0",
        "",
        "289b31b754eaa438",
        "0b66f472495ef0ccac7bda653ab6be49ea13114472a5d10a",
        vec!["candidate:1 1 udp 2130706431 198.51.100.1 39132 typ host".to_owned()],
        true,
    );
    let got = session
        .read_restart_response(&endpoint.restarted(&server_frag, &new_etag))
        .unwrap();
    assert_eq!(got, server_frag);
    assert_eq!(
        session.etag,
        Some(new_etag),
        "later trickles carry the new tag"
    );
    assert_eq!(
        session.trickle_request(&restart).unwrap().headers()[header::IF_MATCH],
        "\"ice-2\""
    );

    // A stale tag is refused with 412 and the client reports the status.
    let stale = endpoint
        .patch_kind(
            &trickle,
            &IfMatch::Tags(vec![etag]),
            ufrag,
            pwd,
            &EntityTag::new("ice-2").unwrap(),
        )
        .unwrap_err();
    assert!(matches!(
        session.read_trickle_response(&stale),
        Err(ClientError::Status(StatusCode::PRECONDITION_FAILED))
    ));

    let delete = with_path(session.delete_request().unwrap());
    assert_eq!(delete.method(), Method::DELETE);
    assert!(delete.headers().get(header::IF_MATCH).is_none());
    assert_eq!(delete.headers()[header::AUTHORIZATION], "Bearer token");
    assert_eq!(
        endpoint.parse(&delete).ok(),
        Some(ServerRequest::Delete {
            session: "s1".to_owned()
        })
    );
}

/// A server routes on the path; the client builds absolute URIs.
fn with_path(mut request: http::Request<Bytes>) -> http::Request<Bytes> {
    let path = request.uri().path().to_owned();
    *request.uri_mut() = path.parse().unwrap();
    request
}

/// RFC 9725 section 4.7.1: without a configured token "the HTTP Authorization header field MUST
/// NOT be sent in any request".
#[test]
fn no_token_no_authorization_field() {
    let client = Client::new(Protocol::Whip, url("http://h/whip"), None);
    assert!(
        client
            .offer_request(OFFER)
            .unwrap()
            .headers()
            .get(header::AUTHORIZATION)
            .is_none()
    );
}

/// RFC 9725 section 4.5 (307 redirects, 503 with Retry-After) and draft-ietf-wish-whep-05
/// sections 4.3.2, 4.3.3 and 4.3.9 (406 counter-offer only with an SDP body; 409 Retry-After);
/// any other status falls back to its generic meaning (RFC 9725 section 4.1).
#[test]
fn redirects_counter_offers_retries_and_other_statuses() {
    let whep = Client::new(Protocol::Whep, url("https://e.example/whep/live"), None);
    let endpoint = Endpoint::new(Protocol::Whep, "/whep/live", "/whep/session/");

    let r = endpoint.redirect("/whep/elsewhere");
    let Ok(OfferOutcome::Redirect(to)) = whep.read_offer_response(&r) else {
        panic!("redirect");
    };
    assert_eq!(to.as_str(), "https://e.example/whep/elsewhere");
    assert_eq!(whep.redirected(to.clone()).endpoint(), &to);

    let r = endpoint.counter_offer("c1", OFFER, None);
    let Ok(OfferOutcome::CounterOffer(session)) = whep.read_offer_response(&r) else {
        panic!("counter-offer");
    };
    assert_eq!(session.counter_offer.as_deref(), Some(OFFER));
    assert!(session.answer.is_none());
    let answer = session.answer_request(ANSWER).unwrap();
    assert_eq!(answer.method(), Method::PATCH);
    assert_eq!(answer.headers()[header::CONTENT_TYPE], APPLICATION_SDP);

    // A 406 without an SDP offer is not a counter-offer.
    let plain_406 = endpoint.status(StatusCode::NOT_ACCEPTABLE);
    assert!(matches!(
        whep.read_offer_response(&plain_406),
        Err(ClientError::Status(StatusCode::NOT_ACCEPTABLE))
    ));
    // WHIP has no counter-offer.
    let whip = Client::new(Protocol::Whip, url("https://e.example/whip"), None);
    assert!(whip.read_offer_response(&r).is_err());

    let Ok(OfferOutcome::RetryAfter(wait)) = whep.read_offer_response(&endpoint.not_live(7)) else {
        panic!("retry");
    };
    assert_eq!(wait, Some(Duration::from_secs(7)));
    let Ok(OfferOutcome::RetryAfter(wait)) = whep.read_offer_response(&endpoint.unavailable(2))
    else {
        panic!("retry");
    };
    assert_eq!(wait, Some(Duration::from_secs(2)));

    let forbidden = endpoint.status(StatusCode::FORBIDDEN);
    assert!(matches!(
        whep.read_offer_response(&forbidden),
        Err(ClientError::Status(StatusCode::FORBIDDEN))
    ));
}

/// A `201` must carry `Location` and an SDP body.
#[test]
fn a_created_response_without_location_or_sdp_is_refused() {
    let client = Client::new(Protocol::Whip, url("https://e.example/whip"), None);
    let mut no_location = Response::new(Bytes::from_static(ANSWER.as_bytes()));
    *no_location.status_mut() = StatusCode::CREATED;
    no_location
        .headers_mut()
        .insert(header::CONTENT_TYPE, APPLICATION_SDP.parse().unwrap());
    assert!(matches!(
        client.read_offer_response(&no_location),
        Err(ClientError::MissingLocation)
    ));
    let mut not_sdp = Response::new(Bytes::from_static(b"oops"));
    *not_sdp.status_mut() = StatusCode::CREATED;
    not_sdp
        .headers_mut()
        .insert(header::CONTENT_TYPE, APPLICATION_SDP.parse().unwrap());
    not_sdp
        .headers_mut()
        .insert(header::LOCATION, "/whip/session/x".parse().unwrap());
    assert!(matches!(
        client.read_offer_response(&not_sdp),
        Err(ClientError::BadBody(_))
    ));
}
