# rtci-whip

WHIP ([RFC 9725](https://www.rfc-editor.org/rfc/rfc9725)) and WHEP
([draft-ietf-wish-whep-05](https://datatracker.ietf.org/doc/draft-ietf-wish-whep/05/)) for any HTTP
stack: pure functions and types over `http::Request` / `http::Response`, no server or client
framework, no WebRTC engine.

- `server::Endpoint` reads what an endpoint or session receives and answers what it can alone
  (CORS `OPTIONS` with `Accept-Post`, WHEP `HEAD` discovery, `GET`, wrong methods and media types,
  bearer tokens); it builds `201 Created` (`Location`, `ETag`, ICE server and extension `Link`s),
  `204` for trickle ICE, `200` with a new `ETag` for an ICE restart, `428` / `412` for the
  `If-Match` preconditions, `422` with problem details, the WHEP `406` counter-offer and `409`
  with `Retry-After`.
- `client::Client` / `client::Session` build the POST, PATCH and DELETE requests and read the
  responses: the session URL, the entity-tag (kept current across restarts), the ICE servers,
  extensions, redirects, counter-offers and retries.
- `sdpfrag::SdpFrag` parses and writes `application/trickle-ice-sdpfrag` bodies
  ([RFC 8840](https://www.rfc-editor.org/rfc/rfc8840) section 9).

## Examples

- `cargo run -p rtci-whip --example whip-server`: a WHIP ingest server on axum and rtci (OBS,
  GStreamer `whipclientsink`).
- `cargo run -p rtci-whip --example whep-client -- --url http://127.0.0.1:8080/whep`: a WHEP
  player on hyper and rtci.
- `examples/sfu` in the repository: WHIP ingest and WHEP egress on one UDP port, with simulcast
  layer switching ([docs/sfu.md](https://github.com/Brainwires/rtci/blob/master/docs/sfu.md)).

## Licence

MIT or Apache-2.0.
