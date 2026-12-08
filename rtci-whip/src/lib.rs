#![warn(rust_2018_idioms)]
#![warn(missing_docs)]
#![forbid(unsafe_code)]

//! WHIP and WHEP for any HTTP stack.
//!
//! WHIP, the WebRTC-HTTP Ingestion Protocol ([RFC 9725]), and WHEP, the WebRTC-HTTP Egress
//! Protocol ([draft-ietf-wish-whep-05]), carry a WebRTC offer/answer over HTTP: the client POSTs
//! an SDP offer to an *endpoint* and gets an SDP answer back with the URL of the *session*
//! (`Location`); it PATCHes that session with ICE candidates (trickle ICE) or new ICE
//! credentials (an ICE restart) in `application/trickle-ice-sdpfrag` bodies ([RFC 8840]),
//! guarded by entity-tags, and DELETEs it to hang up.
//!
//! This crate is the HTTP half and nothing else. It runs no server and makes no request: its
//! types read an [`http::Request`] or [`http::Response`] and build the other, so any server
//! framework (axum, hyper, actix, ...) or client (hyper, reqwest, ...) can carry them, and the
//! WebRTC side is whichever engine the application uses.
//!
//! * [`server::Endpoint`]: reads what a WHIP / WHEP endpoint or session receives
//!   ([`server::ServerRequest`]), answers what it can answer alone (CORS preflight, `HEAD`
//!   discovery, `GET`, wrong methods, wrong media types, a missing or refused bearer token) and
//!   builds the responses the protocol defines (`201 Created` with `Location`, `ETag` and the ICE
//!   server `Link`s; `204` for trickle; `200` with a new `ETag` for an ICE restart; `406` with a
//!   WHEP counter-offer; `409` with `Retry-After`; `428` / `412` for the preconditions).
//! * [`client::Client`] and [`client::Session`]: the requests a WHIP client or WHEP player
//!   sends and what it reads from the responses (the session URL, its entity-tag, the ICE
//!   servers, the extensions, a counter-offer, a redirect).
//! * [`sdpfrag::SdpFrag`]: the `application/trickle-ice-sdpfrag` body, parsed and written.
//! * [`link::IceServer`]: the `Link: <stun:...>; rel="ice-server"` header (RFC 9725 section 4.6).
//! * [`etag`]: strong entity-tags and `If-Match` (RFC 9110 section 13.1.1).
//!
//! [RFC 9725]: https://www.rfc-editor.org/rfc/rfc9725
//! [draft-ietf-wish-whep-05]: https://datatracker.ietf.org/doc/draft-ietf-wish-whep/05/
//! [RFC 8840]: https://www.rfc-editor.org/rfc/rfc8840

pub mod client;
pub mod etag;
pub mod link;
pub mod sdpfrag;
pub mod server;

#[cfg(test)]
mod client_test;
#[cfg(test)]
mod etag_test;
#[cfg(test)]
mod link_test;
#[cfg(test)]
mod sdpfrag_test;
#[cfg(test)]
mod server_test;

/// The media type of an SDP offer or answer (RFC 9725 section 4.2).
pub const APPLICATION_SDP: &str = "application/sdp";
/// The media type of a trickle ICE or ICE restart body (RFC 8840 section 9, RFC 9725
/// section 4.3.1).
pub const APPLICATION_TRICKLE_ICE_SDPFRAG: &str = "application/trickle-ice-sdpfrag";
/// The URN a WHEP endpoint names in its `HEAD` response's `Link: <...>; rel="profile"`
/// (draft-ietf-wish-whep-05 section 4.2).
pub const WHEP_PROFILE_URN: &str = "urn:ietf:params:whep";
/// The `rel` of an ICE server `Link` (RFC 9725 sections 4.6 and 6.1).
pub const ICE_SERVER_REL: &str = "ice-server";

/// Which of the two protocols an endpoint or client speaks. They share the session model;
/// they differ in direction and in what WHEP adds (the `HEAD` discovery, the server
/// counter-offer, `409 Conflict` before the stream is live).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// Ingestion: the client sends media (RFC 9725).
    Whip,
    /// Egress: the client, a player, receives media (draft-ietf-wish-whep-05).
    Whep,
}

/// The media type of a `Content-Type` value, without parameters, in lower case.
pub fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Whether the request or response headers say the body is of `expected` media type
/// (parameters ignored, case-insensitive: RFC 9110 section 8.3.1).
pub fn has_content_type(headers: &http::HeaderMap, expected: &str) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| media_type(v) == expected)
}

/// A light check that `body` is an SDP description: UTF-8 with a `v=` line first and at least
/// one `m=` line. What the engine's own parser refuses is still the application's to answer
/// with a 4xx (RFC 9725 section 4.2: "If ... the SDP is malformed, the WHIP endpoint MUST
/// reject the HTTP POST request with an appropriate 4xx error response").
pub fn looks_like_sdp(body: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(body).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next()?.starts_with("v=") {
        return None;
    }
    lines.any(|l| l.starts_with("m=")).then_some(text)
}
