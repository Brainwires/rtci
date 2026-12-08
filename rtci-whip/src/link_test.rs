use crate::link::*;
use http::HeaderMap;
use http::header::LINK;

/// RFC 9725 figure 5, four `Link` fields: a STUN server and three TURN servers with credentials.
#[test]
fn rfc9725_figure_5_ice_servers_are_read() {
    let mut headers = HeaderMap::new();
    for value in [
        "<stun:stun.example.net>; rel=\"ice-server\"",
        "<turn:turn.example.net?transport=udp>; rel=\"ice-server\"; username=\"user\"; credential=\"myPassword\"",
        "<turn:turn.example.net?transport=tcp>; rel=\"ice-server\"; username=\"user\"; credential=\"myPassword\"",
        "<turns:turn.example.net?transport=tcp>; rel=\"ice-server\"; username=\"user\"; credential=\"myPassword\"",
    ] {
        headers.append(LINK, value.parse().unwrap());
    }
    let servers = IceServer::from_links(&Link::from_headers(&headers));
    assert_eq!(servers.len(), 4);
    assert_eq!(servers[0], IceServer::new("stun:stun.example.net"));
    assert_eq!(
        servers[3],
        IceServer::with_credentials("turns:turn.example.net?transport=tcp", "user", "myPassword")
    );
}

/// Written as RFC 9725 figure 5 writes it, and read back the same.
#[test]
fn ice_server_links_are_written_in_the_rfc9725_form() {
    assert_eq!(
        IceServer::new("stun:stun.example.net").link_value(),
        "<stun:stun.example.net>; rel=\"ice-server\""
    );
    let turn =
        IceServer::with_credentials("turn:turn.example.net?transport=udp", "user", "my\"Pass");
    let value = turn.link_value();
    assert_eq!(
        value,
        "<turn:turn.example.net?transport=udp>; rel=\"ice-server\"; username=\"user\"; credential=\"my\\\"Pass\""
    );
    assert_eq!(
        IceServer::from_links(&Link::parse_field(&value)),
        vec![turn]
    );
}

/// RFC 8288 section 3: several links in one field are separated by commas; a comma inside the
/// target or a quoted value does not separate; unknown relations are kept apart from the ICE
/// servers (RFC 9725 section 4.9: clients "MUST ignore any Link target attribute with an unknown
/// "rel"").
#[test]
fn one_field_with_several_links_and_extension_relations() {
    let field = "<turn:a.example?transport=udp>; rel=\"ice-server\"; username=\"u,v\"; credential=p, \
<https://whip.example.com/session/id/sse>; rel=\"urn:ietf:params:whip:ext:example:server-sent-events\", \
<https://x.example/a,b>; rel=\"next\"";
    let links = Link::parse_field(field);
    assert_eq!(links.len(), 3);
    assert_eq!(links[0].param("username"), Some("u,v"));
    assert_eq!(links[0].param("credential"), Some("p"), "a token value");
    assert!(links[1].has_rel("urn:ietf:params:whip:ext:example:server-sent-events"));
    assert_eq!(links[2].target, "https://x.example/a,b");
    let servers = IceServer::from_links(&links);
    assert_eq!(servers.len(), 1);
    // A relation list, compared without case.
    assert!(
        Link::parse("<x:y>; REL=\"profile ICE-SERVER\"")
            .unwrap()
            .has_rel("ice-server")
    );
    // Not a link: no angle brackets, an unterminated quote.
    assert!(Link::parse("stun:x; rel=ice-server").is_none());
    assert!(Link::parse("<stun:x>; rel=\"ice-server").is_none());
}
