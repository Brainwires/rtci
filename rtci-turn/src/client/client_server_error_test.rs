//! RFC 8489 §6.3.4: "If the error code is 500 through 599, the client MAY resend the request;
//! clients that do so MUST limit the number of times they do this. Unless a specific error
//! code specifies a different value, the number of retransmissions SHOULD be limited to 4."
//!
//! The client resends, at most four times by default (`Client::set_server_error_resends`):
//! each resend is a new transaction under a new transaction id, made again with the current
//! credential, after RTO, 2 RTO, 4 RTO and 8 RTO; the error event comes only after the last
//! one; the count belongs to one request. A 508 is not resent (RFC 8656 §7.4, §19; the
//! ChannelBind case is `client_channel_test.rs::test_a_refused_channel_bind_is_reported_and_not_repeated_per_packet`).
use super::test_server::*;
use super::*;
use sansio::Protocol;
use std::collections::HashSet;
use stun::error_code::{CODE_FORBIDDEN, CODE_INSUFFICIENT_CAPACITY, CODE_SERVER_ERROR};

/// The default RTO (no round trip measured above it: the test server answers at once).
const RTO: Duration = Duration::from_millis(500);

fn refresh_errors(events: &[Event]) -> Vec<Option<u16>> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::RefreshError(_, err) => Some(err.code().map(|c| c.0)),
            _ => None,
        })
        .collect()
}

/// The requests of `method` the client queued; asserts nothing else of interest was sent.
fn requests_of(server: &TestServer, client: &mut Client, method: Method) -> Vec<Message> {
    server
        .requests(client)
        .into_iter()
        .filter(|r| r.typ.method == method)
        .collect()
}

/// Lets time run to `at` and returns the requests of `method` sent meanwhile.
fn advance(
    server: &TestServer,
    client: &mut Client,
    at: Instant,
    method: Method,
) -> Result<Vec<Message>> {
    client.handle_timeout(at)?;
    Ok(requests_of(server, client, method))
}

fn signed_with_the_allocation_key(server: &TestServer, request: &Message) -> bool {
    let mut copy = request.clone();
    MessageIntegrity::check(&mut copy, &server.key, test_crypto_provider().crypto()).is_ok()
}

/// A Refresh answered with 500 every time is sent five times in all, each under a new id,
/// the resends after 0.5, 1, 2 and 4 s, and its error is reported once, after the fifth
/// answer, with the server's code.
#[test]
fn test_a_server_error_is_resent_four_times_backing_off_then_reported() -> Result<()> {
    let start = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let relayed = server.allocate(&mut client, start)?;

    client.refresh_allocations(start)?;
    let mut request = server.next_request(&mut client);
    assert_eq!(request.typ.method, METHOD_REFRESH);
    let lifetime = request.get(ATTR_LIFETIME)?;
    let mut ids = HashSet::from([request.transaction_id]);
    let mut now = start;
    let mut events = vec![];
    for resend in 1..=4u32 {
        server.reject(&mut client, now, &request, CODE_SERVER_ERROR)?;
        while let Some(event) = client.poll_event() {
            events.push(event);
        }
        assert!(
            refresh_errors(&events).is_empty(),
            "resend {resend}: no error while resends are left: {events:?}"
        );
        let wait = RTO * (1 << (resend - 1));
        assert_eq!(
            client.poll_timeout(),
            Some(now + wait),
            "resend {resend} is due {wait:?} after the server error"
        );
        assert!(
            advance(
                &server,
                &mut client,
                now + wait - Duration::from_millis(1),
                METHOD_REFRESH
            )?
            .is_empty(),
            "resend {resend}: nothing is sent before its wait is over"
        );
        now += wait;
        let sent = advance(&server, &mut client, now, METHOD_REFRESH)?;
        assert_eq!(sent.len(), 1, "resend {resend}: one Refresh");
        request = sent.into_iter().next().unwrap();
        assert!(
            ids.insert(request.transaction_id),
            "resend {resend} has a transaction id of its own"
        );
        assert_eq!(request.get(ATTR_LIFETIME)?, lifetime, "the same Refresh");
        assert!(
            signed_with_the_allocation_key(&server, &request),
            "resend {resend} is signed again"
        );
    }

    server.reject(&mut client, now, &request, CODE_SERVER_ERROR)?;
    while let Some(event) = client.poll_event() {
        events.push(event);
    }
    assert_eq!(
        refresh_errors(&events),
        vec![Some(500)],
        "reported once, after the fourth resend: {events:?}"
    );
    let (later, _) = drive_until(&server, &mut client, now + Duration::from_secs(60))?;
    assert!(
        !later.iter().any(|r| r.typ.method == METHOD_REFRESH),
        "no fifth resend"
    );
    assert!(client.relay(relayed).is_ok(), "the allocation is kept");
    client.close()
}

/// An Allocate whose authenticated request is answered with 500 is sent again under a new id,
/// signed, with what it asked for; its success is reported under the id allocate() returned.
#[test]
fn test_an_allocate_answered_500_is_resent_and_its_success_reported_under_its_id() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let (tid, _, authenticated) =
        server.begin_allocate(&mut client, now, AllocateOptions::default())?;
    server.reject(&mut client, now, &authenticated, CODE_SERVER_ERROR)?;
    assert!(
        client.poll_event().is_none(),
        "no event while resends are left"
    );
    let resent = advance(&server, &mut client, now + RTO, METHOD_ALLOCATE)?;
    assert_eq!(resent.len(), 1);
    let resent = &resent[0];
    assert_ne!(resent.transaction_id, authenticated.transaction_id);
    assert_eq!(
        resent.get(ATTR_REQUESTED_TRANSPORT)?,
        authenticated.get(ATTR_REQUESTED_TRANSPORT)?
    );
    assert!(signed_with_the_allocation_key(&server, resent));

    server.answer(
        &mut client,
        now + RTO,
        resent,
        CLASS_SUCCESS_RESPONSE,
        vec![relayed(relayed_addr()), lifetime(600)],
        Some(&server.key),
    )?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert!(
        matches!(events.as_slice(), [Event::AllocateResponse(id, addr)]
            if *id == tid && *addr == relayed_addr()),
        "{events:?}"
    );
    client.close()
}

/// The first Allocate, without a credential, answered with an unsigned 500: sent again
/// without one, and the exchange goes on to the allocation under allocate()'s id.
#[test]
fn test_the_first_allocate_answered_500_is_resent_without_a_credential() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let tid = client.allocate(now)?;
    let first = server.next_request(&mut client);
    server.answer(
        &mut client,
        now,
        &first,
        CLASS_ERROR_RESPONSE,
        vec![Box::new(ErrorCodeAttribute {
            code: CODE_SERVER_ERROR,
            reason: b"Server Error".to_vec(),
        })],
        None,
    )?;
    let resent = advance(&server, &mut client, now + RTO, METHOD_ALLOCATE)?;
    assert_eq!(resent.len(), 1);
    assert_ne!(resent[0].transaction_id, first.transaction_id);
    assert!(!resent[0].contains(ATTR_MESSAGE_INTEGRITY));
    server.challenge(&mut client, now + RTO, &resent[0])?;
    let authenticated = server.next_request(&mut client);
    assert_eq!(
        authenticated.transaction_id, tid,
        "the authenticated request still goes out under the id allocate() returned"
    );
    client.close()
}

/// RFC 8656 §7.4: an Allocate answered with 508 (Insufficient Capacity) has failed, and the
/// client waits a minute before asking for an allocation: it is not resent.
#[test]
fn test_an_allocate_answered_508_is_not_resent() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let (tid, _, authenticated) =
        server.begin_allocate(&mut client, now, AllocateOptions::default())?;
    server.reject(&mut client, now, &authenticated, CODE_INSUFFICIENT_CAPACITY)?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert!(
        matches!(events.as_slice(), [Event::AllocateError(id, err)]
            if *id == tid && err.is(CODE_INSUFFICIENT_CAPACITY)),
        "{events:?}"
    );
    let (later, _) = drive_until(&server, &mut client, now + Duration::from_secs(30))?;
    assert!(later.is_empty(), "nothing is sent again: {later:?}");
    client.close()
}

/// A 4xx is not a server error: reported at once, nothing resent.
#[test]
fn test_a_4xx_is_not_resent() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    server.allocate(&mut client, now)?;
    client.refresh_allocations(now)?;
    let request = server.next_request(&mut client);
    server.reject(&mut client, now, &request, CODE_FORBIDDEN)?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert_eq!(refresh_errors(&events), vec![Some(403)]);
    let (later, _) = drive_until(&server, &mut client, now + Duration::from_secs(10))?;
    assert!(!later.iter().any(|r| r.typ.method == METHOD_REFRESH));
    client.close()
}

/// The count belongs to one request: a Refresh that succeeds on its fourth resend leaves
/// the next Refresh all four.
#[test]
fn test_the_resend_count_starts_over_with_each_request() -> Result<()> {
    let start = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    server.allocate(&mut client, start)?;
    let mut now = start;
    for round in 0..2 {
        client.refresh_allocations(now)?;
        let mut request = server.next_request(&mut client);
        for resend in 1..=4u32 {
            server.reject(&mut client, now, &request, CODE_SERVER_ERROR)?;
            now += RTO * (1 << (resend - 1));
            let sent = advance(&server, &mut client, now, METHOD_REFRESH)?;
            assert_eq!(sent.len(), 1, "round {round}, resend {resend}");
            request = sent.into_iter().next().unwrap();
        }
        server.accept(&mut client, now, &request)?;
        let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
        assert!(
            refresh_errors(&events).is_empty(),
            "round {round}: {events:?}"
        );
    }
    client.close()
}

/// With `set_server_error_resends(0)` the first server error is reported.
#[test]
fn test_no_resends_reports_the_first_server_error() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    server.allocate(&mut client, now)?;
    client.set_server_error_resends(0);
    client.refresh_allocations(now)?;
    let request = server.next_request(&mut client);
    server.reject(&mut client, now, &request, CODE_SERVER_ERROR)?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert_eq!(refresh_errors(&events), vec![Some(500)]);
    client.close()
}

/// A CreatePermission answered with 503 is resent for the same peer, and its success is
/// reported under the id the application was handed.
#[test]
fn test_a_create_permission_answered_503_is_resent_for_the_same_peer() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let relayed = server.allocate(&mut client, now)?;
    let peer: SocketAddr = "198.51.100.7:4000".parse().unwrap();
    let tid = client
        .relay(relayed)?
        .create_permission(now, peer)?
        .expect("a new permission is requested");
    let request = server.next_request(&mut client);
    server.reject(&mut client, now, &request, stun::error_code::ErrorCode(503))?;
    let resent = advance(&server, &mut client, now + RTO, METHOD_CREATE_PERMISSION)?;
    assert_eq!(resent.len(), 1);
    assert_ne!(resent[0].transaction_id, request.transaction_id);
    assert_eq!(peers_of(&resent[0]), vec![peer]);
    server.succeed(&mut client, now + RTO, &resent[0])?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert!(
        matches!(events.as_slice(), [Event::CreatePermissionResponse(id, p)]
            if *id == tid && *p == peer),
        "{events:?}"
    );
    client.close()
}

/// A Binding request answered with 500 is resent; the address is reported under the id
/// `send_binding_request` returned.
#[test]
fn test_a_binding_request_answered_500_is_resent() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = Client::new(
        ClientConfig {
            stun_serv_addr: server_addr().to_string(),
            local_addr: local_addr(),
            ..Default::default()
        },
        test_crypto_provider(),
    )?;
    let tid = client.send_binding_request(now)?;
    let request = server.next_request(&mut client);
    server.answer(
        &mut client,
        now,
        &request,
        CLASS_ERROR_RESPONSE,
        vec![Box::new(ErrorCodeAttribute {
            code: CODE_SERVER_ERROR,
            reason: b"Server Error".to_vec(),
        })],
        None,
    )?;
    assert!(client.poll_event().is_none());
    let resent = advance(&server, &mut client, now + RTO, METHOD_BINDING)?;
    assert_eq!(resent.len(), 1);
    assert_ne!(resent[0].transaction_id, request.transaction_id);
    let mapped: SocketAddr = "203.0.113.9:6000".parse().unwrap();
    server.answer(
        &mut client,
        now + RTO,
        &resent[0],
        CLASS_SUCCESS_RESPONSE,
        vec![Box::new(XorMappedAddress {
            ip: mapped.ip(),
            port: mapped.port(),
        })],
        None,
    )?;
    let events: Vec<Event> = std::iter::from_fn(|| client.poll_event()).collect();
    assert!(
        matches!(events.as_slice(), [Event::BindingResponse(id, addr)]
            if *id == tid && *addr == mapped),
        "{events:?}"
    );
    client.close()
}

/// A Refresh waiting to be resent is dropped when the application releases the allocation:
/// only the release goes out.
#[test]
fn test_a_resend_waiting_for_a_released_allocation_is_dropped() -> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let relayed = server.allocate(&mut client, now)?;
    client.refresh_allocations(now)?;
    let request = server.next_request(&mut client);
    assert_ne!(request.get(ATTR_LIFETIME)?, vec![0, 0, 0, 0]);
    server.reject(&mut client, now, &request, CODE_SERVER_ERROR)?;
    client.relay(relayed)?.close(now)?;
    let release = requests_of(&server, &mut client, METHOD_REFRESH);
    assert_eq!(release.len(), 1);
    assert_eq!(release[0].get(ATTR_LIFETIME)?, vec![0, 0, 0, 0]);
    let later = advance(&server, &mut client, now + RTO, METHOD_REFRESH)?;
    assert!(
        later
            .iter()
            .all(|r| r.get(ATTR_LIFETIME).ok() == Some(vec![0, 0, 0, 0])),
        "the refresh is not resent after the release: {later:?}"
    );
    client.close()
}
