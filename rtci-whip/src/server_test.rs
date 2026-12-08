use bytes::Bytes;
use http::{Method, Request, StatusCode, header};

use crate::etag::{EntityTag, IfMatch};
use crate::link::{IceServer, Link};
use crate::sdpfrag::SdpFrag;
use crate::server::*;
use crate::{APPLICATION_SDP, APPLICATION_TRICKLE_ICE_SDPFRAG, Protocol};

const OFFER: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n";

fn whip() -> Endpoint {
    Endpoint::new(Protocol::Whip, "/whip", "/whip/session/")
}

fn whep() -> Endpoint {
    Endpoint::new(Protocol::Whep, "/whep", "/whep/session/")
}

fn req(method: Method, path: &str, content_type: Option<&str>, body: &str) -> Request<Bytes> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    builder.body(Bytes::from(body.to_owned())).unwrap()
}

fn status(result: Result<ServerRequest, http::Response<Bytes>>) -> StatusCode {
    result.expect_err("answered by the endpoint").status()
}

/// RFC 9725 section 4.2: the offer is a POST of `application/sdp` to the endpoint; the endpoint
/// MUST reject another content type or a malformed SDP with a 4xx (WHEP section 4.3.5: 415 for
/// the content type). Parameters of the media type do not matter.
#[test]
fn an_offer_is_a_post_of_application_sdp_and_anything_else_is_a_4xx() {
    let e = whip();
    let ok = e.parse(&req(Method::POST, "/whip", Some(APPLICATION_SDP), OFFER));
    assert_eq!(
        ok.ok(),
        Some(ServerRequest::Offer {
            offer: OFFER.to_owned()
        })
    );
    let with_params = e.parse(&req(
        Method::POST,
        "/whip",
        Some("Application/SDP; charset=utf-8"),
        OFFER,
    ));
    assert!(matches!(with_params, Ok(ServerRequest::Offer { .. })));
    assert_eq!(
        status(e.parse(&req(Method::POST, "/whip", Some("text/plain"), OFFER))),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        status(e.parse(&req(Method::POST, "/whip", None, OFFER))),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        status(e.parse(&req(Method::POST, "/whip", Some(APPLICATION_SDP), "hello"))),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(e.parse(&req(
            Method::POST,
            "/whip",
            Some(APPLICATION_SDP),
            "v=0\r\ns=-\r\n"
        ))),
        StatusCode::BAD_REQUEST,
        "no m= line"
    );
}

/// RFC 9725 sections 4.2, 4.3.1, 4.6, 4.9: the `201 Created` carries the answer as
/// `application/sdp`, `Location` of the session, the initial `ETag`, one `Link` per ICE server and
/// one per extension.
#[test]
fn created_carries_location_etag_and_links() {
    let e = whip()
        .with_ice_servers(vec![
            IceServer::new("stun:stun.example.net"),
            IceServer::with_credentials(
                "turn:turn.example.net?transport=udp",
                "user",
                "myPassword",
            ),
        ])
        .with_extensions(vec![Link::new(
            "https://whip.example.com/session/id/sse",
            "urn:ietf:params:whip:ext:example:server-sent-events",
        )]);
    let etag = EntityTag::new("xyzzy").unwrap();
    let r = e.created("id", "v=0\r\n", Some(&etag));
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(r.headers()[header::CONTENT_TYPE], APPLICATION_SDP);
    assert_eq!(r.headers()[header::LOCATION], "/whip/session/id");
    assert_eq!(r.headers()[header::ETAG], "\"xyzzy\"");
    let links: Vec<_> = r.headers().get_all(header::LINK).iter().collect();
    assert_eq!(links.len(), 3);
    assert_eq!(links[0], "<stun:stun.example.net>; rel=\"ice-server\"");
    assert_eq!(r.body(), &Bytes::from_static(b"v=0\r\n"));
    // CORS: a cross-origin page reads Location, ETag and Link only when they are exposed.
    let exposed = r.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS]
        .to_str()
        .unwrap();
    for name in ["Location", "ETag", "Link"] {
        assert!(exposed.contains(name), "{exposed}");
    }
}

/// RFC 9725 section 4.2: the endpoint MUST support OPTIONS for CORS, and the 200 SHOULD carry
/// `Accept-Post: application/sdp`; the preflight needs no token (section 4.7.1).
#[test]
fn options_is_answered_with_accept_post_and_cors_without_a_token() {
    let e = whip().with_bearer_auth(|t| t == "secret");
    let r = e
        .parse(&req(Method::OPTIONS, "/whip", None, ""))
        .unwrap_err();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["accept-post"], APPLICATION_SDP);
    assert_eq!(r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    let allowed = r.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
        .to_str()
        .unwrap();
    assert!(allowed.contains("Authorization") && allowed.contains("If-Match"));
    // A session URL too.
    let r = e
        .parse(&req(Method::OPTIONS, "/whip/session/x", None, ""))
        .unwrap_err();
    assert_eq!(r.status(), StatusCode::OK);
    // No CORS fields when the application turns them off.
    let r = whip().with_cors_origin(None).options_for_test();
    assert!(
        r.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}

impl Endpoint {
    fn options_for_test(&self) -> http::Response<Bytes> {
        self.parse(&req(Method::OPTIONS, "/whip", None, ""))
            .unwrap_err()
    }
}

/// RFC 9725 section 4.7.1 (bearer token, RFC 6750 section 2.1) and RFC 6750 section 3: a
/// request without a token, or with one the endpoint refuses, is a 401 with
/// `WWW-Authenticate: Bearer`; with a good one it goes through, on the endpoint and the session.
#[test]
fn a_bearer_token_is_required_when_the_endpoint_asks_for_one() {
    let e = whip().with_bearer_auth(|t| t == "secret");
    let unauthorized = |auth: Option<&str>| {
        let mut r = req(Method::POST, "/whip", Some(APPLICATION_SDP), OFFER);
        if let Some(a) = auth {
            r.headers_mut()
                .insert(header::AUTHORIZATION, a.parse().unwrap());
        }
        e.parse(&r)
    };
    for bad in [
        None,
        Some("Bearer wrong"),
        Some("Basic c2VjcmV0"),
        Some("Bearer "),
    ] {
        let r = unauthorized(bad).unwrap_err();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{bad:?}");
        assert_eq!(r.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }
    assert!(matches!(
        unauthorized(Some("Bearer secret")),
        Ok(ServerRequest::Offer { .. })
    ));
    assert!(matches!(
        unauthorized(Some("bearer secret")),
        Ok(ServerRequest::Offer { .. })
    ));
    let mut delete = req(Method::DELETE, "/whip/session/x", None, "");
    assert_eq!(status(e.parse(&delete)), StatusCode::UNAUTHORIZED);
    delete
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
    assert_eq!(
        e.parse(&delete).ok(),
        Some(ServerRequest::Delete {
            session: "x".to_owned()
        })
    );
}

/// RFC 9725 section 4.1: the endpoint and sessions "MUST return a 2xx successful response with
/// no content when a GET request is received"; draft-ietf-wish-whep-05 section 4.2: a WHEP
/// endpoint answers HEAD with 200, `Content-Type: application/sdp` and
/// `Link: <urn:ietf:params:whep>; rel="profile"`, no body.
#[test]
fn get_is_204_and_whep_head_is_the_discovery_response() {
    for (e, path) in [
        (whip(), "/whip"),
        (whep(), "/whep"),
        (whip(), "/whip/session/a"),
    ] {
        let r = e.parse(&req(Method::GET, path, None, "")).unwrap_err();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(r.body().is_empty());
    }
    let r = whep()
        .parse(&req(Method::HEAD, "/whep", None, ""))
        .unwrap_err();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], APPLICATION_SDP);
    assert_eq!(
        r.headers()[header::LINK],
        "<urn:ietf:params:whep>; rel=\"profile\""
    );
    assert!(r.body().is_empty());
    // A WHIP endpoint is not a WHEP one.
    let r = whip()
        .parse(&req(Method::HEAD, "/whip", None, ""))
        .unwrap_err();
    assert!(r.headers().get(header::LINK).is_none());
}

/// Unknown paths are 404; a method a path does not take is 405 with `Allow`.
#[test]
fn unknown_paths_and_wrong_methods() {
    let e = whip();
    assert_eq!(
        status(e.parse(&req(Method::POST, "/other", None, ""))),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(e.parse(&req(Method::POST, "/whip/session/", None, ""))),
        StatusCode::NOT_FOUND,
        "no id"
    );
    assert_eq!(
        status(e.parse(&req(Method::POST, "/whip/session/a/b", None, ""))),
        StatusCode::NOT_FOUND
    );
    let r = e.parse(&req(Method::PATCH, "/whip", None, "")).unwrap_err();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        r.headers()[header::ALLOW]
            .to_str()
            .unwrap()
            .contains("POST")
    );
    let r = e
        .parse(&req(
            Method::POST,
            "/whip/session/a",
            Some(APPLICATION_SDP),
            OFFER,
        ))
        .unwrap_err();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
}

const TRICKLE: &str = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=ice-ufrag:EsAw\r\n\
a=ice-pwd:P2uYro0UCOQ4zxjKXaWCBui1\r\na=candidate:1 1 udp 2122260223 192.0.2.1 61764 typ host\r\n";

/// RFC 9725 section 4.3.1: a PATCH MUST be `application/trickle-ice-sdpfrag` (else a 4xx; WHEP
/// 415), a malformed fragment is a 4xx; the If-Match is handed on.
#[test]
fn a_patch_is_a_trickle_ice_sdpfrag_or_a_4xx() {
    let e = whip();
    let mut r = req(
        Method::PATCH,
        "/whip/session/s1",
        Some(APPLICATION_TRICKLE_ICE_SDPFRAG),
        TRICKLE,
    );
    r.headers_mut()
        .insert(header::IF_MATCH, "\"xyzzy\"".parse().unwrap());
    let Ok(ServerRequest::Patch {
        session,
        if_match,
        fragment,
    }) = e.parse(&r)
    else {
        panic!("a patch");
    };
    assert_eq!(session, "s1");
    assert_eq!(
        if_match,
        IfMatch::Tags(vec![EntityTag::new("xyzzy").unwrap()])
    );
    assert_eq!(fragment.media[0].candidates.len(), 1);
    assert_eq!(
        status(e.parse(&req(
            Method::PATCH,
            "/whip/session/s1",
            Some("text/plain"),
            TRICKLE
        ))),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        status(e.parse(&req(
            Method::PATCH,
            "/whip/session/s1",
            Some(APPLICATION_TRICKLE_ICE_SDPFRAG),
            "v=0\r\n"
        ))),
        StatusCode::BAD_REQUEST
    );
    // WHIP takes no SDP in a PATCH: only WHEP's counter-offer answer is one.
    assert_eq!(
        status(e.parse(&req(
            Method::PATCH,
            "/whip/session/s1",
            Some(APPLICATION_SDP),
            OFFER
        ))),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}

/// RFC 9725 sections 4.3.1 and 4.3.3: a missing entity-tag is 428, a non-matching one 412; the
/// session's own tag or `*` passes; the same credentials are a trickle, new ones a restart. A
/// trickle is answered 204 without body or ETag (section 4.3.2), a restart 200 with the new
/// fragment and the new ETag (section 4.3.3).
#[test]
fn preconditions_and_trickle_versus_restart() {
    let e = whip();
    let current = EntityTag::new("xyzzy").unwrap();
    let frag = SdpFrag::parse(TRICKLE.as_bytes()).unwrap();
    let (u, p) = ("EsAw", "P2uYro0UCOQ4zxjKXaWCBui1");
    let kind = |m: IfMatch, u: &str| e.patch_kind(&frag, &m, u, p, &current);
    let ok = |m: IfMatch, u: &str| kind(m, u).ok();
    assert_eq!(
        kind(IfMatch::Missing, u).unwrap_err().status(),
        StatusCode::PRECONDITION_REQUIRED
    );
    assert_eq!(
        kind(IfMatch::Tags(vec![EntityTag::new("old").unwrap()]), u)
            .unwrap_err()
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        kind(IfMatch::Invalid, u).unwrap_err().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        ok(IfMatch::Tags(vec![current.clone()]), u),
        Some(PatchKind::Trickle)
    );
    assert_eq!(ok(IfMatch::Any, u), Some(PatchKind::Trickle));
    assert_eq!(ok(IfMatch::Any, "previous-ufrag"), Some(PatchKind::Restart));

    let trickled = e.trickled();
    assert_eq!(trickled.status(), StatusCode::NO_CONTENT);
    assert!(trickled.body().is_empty());
    assert!(trickled.headers().get(header::ETAG).is_none());

    let new_tag = EntityTag::new("abccd").unwrap();
    let mut answer =
        SdpFrag::for_section("0", "", "289b", "0b66f472495ef0ccac7bda65", vec![], true);
    answer.ice_options = Some("trickle ice2".to_owned());
    let restarted = e.restarted(&answer, &new_tag);
    assert_eq!(restarted.status(), StatusCode::OK);
    assert_eq!(
        restarted.headers()[header::CONTENT_TYPE],
        APPLICATION_TRICKLE_ICE_SDPFRAG
    );
    assert_eq!(restarted.headers()[header::ETAG], "\"abccd\"");
    assert_eq!(SdpFrag::parse(restarted.body()).unwrap(), answer);
}

/// RFC 9725 section 4.3.1: a session that does not support one of the two PATCH kinds MUST
/// answer it 422; the body is a problem details object (section 4.1, RFC 9457).
#[test]
fn unsupported_patch_kinds_are_422_with_problem_details() {
    let r = whip().unprocessable("ICE restarts are not supported");
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let body = std::str::from_utf8(r.body()).unwrap();
    assert!(
        body.contains("\"detail\":\"ICE restarts are not supported\""),
        "{body}"
    );
    assert!(
        body.contains("\"title\":\"Unprocessable Entity\""),
        "{body}"
    );
}

/// RFC 9725 sections 4.2 and 4.3.1: DELETE ends the session and any entity-tag it carries is
/// ignored.
#[test]
fn delete_ignores_if_match() {
    let mut r = req(Method::DELETE, "/whip/session/abc", None, "");
    r.headers_mut()
        .insert(header::IF_MATCH, "\"stale\"".parse().unwrap());
    assert_eq!(
        whip().parse(&r).ok(),
        Some(ServerRequest::Delete {
            session: "abc".to_owned()
        })
    );
    assert_eq!(whip().deleted().status(), StatusCode::OK);
}

/// draft-ietf-wish-whep-05 sections 4.3.2, 4.3.9 and 4.5.1: the counter-offer is a 406 with the
/// offer as `application/sdp` and `Location`; the player's answer is a PATCH of
/// `application/sdp` (answered 204); a stream that is not live is a 409 with `Retry-After`.
#[test]
fn whep_counter_offer_answer_and_not_live() {
    let e = whep();
    let r = e.counter_offer("p1", OFFER, None);
    assert_eq!(r.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(r.headers()[header::CONTENT_TYPE], APPLICATION_SDP);
    assert_eq!(r.headers()[header::LOCATION], "/whep/session/p1");
    let answer = e.parse(&req(
        Method::PATCH,
        "/whep/session/p1",
        Some(APPLICATION_SDP),
        OFFER,
    ));
    assert_eq!(
        answer.ok(),
        Some(ServerRequest::Answer {
            session: "p1".to_owned(),
            answer: OFFER.to_owned()
        })
    );
    assert_eq!(e.answered().status(), StatusCode::NO_CONTENT);
    let r = e.not_live(5);
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(r.headers()[header::RETRY_AFTER], "5");
    // WHEP 415 for a PATCH that is neither form.
    assert_eq!(
        status(e.parse(&req(
            Method::PATCH,
            "/whep/session/p1",
            Some("text/plain"),
            OFFER
        ))),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}

/// RFC 9725 section 4.5: load balancing by `307 Temporary Redirect`, overload by `503` with
/// `Retry-After`.
#[test]
fn redirect_and_unavailable() {
    let r = whip().redirect("https://other.example/whip");
    assert_eq!(r.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(r.headers()[header::LOCATION], "https://other.example/whip");
    let r = whip().unavailable(30);
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "30");
}

#[test]
fn bearer_tokens_are_read_case_insensitively() {
    assert_eq!(bearer_token("Bearer abc"), Some("abc"));
    assert_eq!(bearer_token("BEARER  abc "), Some("abc"));
    assert_eq!(bearer_token("Basic abc"), None);
    assert_eq!(bearer_token("Bearer"), None);
}
