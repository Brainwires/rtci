//! What the client refuses to believe: a success nothing signs when it holds a credential
//! (RFC 8489 §9.2.5, RFC 8656 §21.1.5).
use super::test_server::*;
use super::*;
use sansio::Protocol;

/// An Allocate success naming [`relayed_addr`] with a 600 s lifetime.
fn allocation() -> Vec<Box<dyn Setter>> {
    vec![relayed(relayed_addr()), lifetime(600)]
}

/// A client of [`server_addr`] over UDP without a credential.
fn client_without_credential() -> Result<Client> {
    Client::new(
        ClientConfig {
            turn_serv_addr: server_addr().to_string(),
            local_addr: local_addr(),
            transport_protocol: TransportProtocol::UDP,
            ..Default::default()
        },
        test_crypto_provider(),
    )
}

/// RFC 8489 §9.2.5: "If all the responses received are discarded, then instead of signaling a
/// timeout after ending the transaction, the layer MUST signal that the integrity protection
/// was violated." A first Allocate answered by nothing but an unsigned success, from a client
/// with a credential, is retransmitted and then fails as an integrity violation, under the id
/// `allocate` returned.
#[test]
fn test_a_first_allocate_answered_only_by_unsigned_successes_fails_as_an_integrity_violation()
-> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::UDP)?;
    let tid = client.allocate(now)?;
    let first = server.next_request(&mut client);
    server.answer(
        &mut client,
        now,
        &first,
        CLASS_SUCCESS_RESPONSE,
        allocation(),
        None,
    )?;
    assert!(client.poll_event().is_none());

    let (requests, events) = drive_until(&server, &mut client, now + Duration::from_secs(60))?;
    assert!(
        !requests.is_empty()
            && requests
                .iter()
                .all(|r| r.transaction_id == first.transaction_id),
        "the same Allocate is retransmitted after the discarded success: {requests:?}"
    );
    assert!(
        matches!(
            events.as_slice(),
            [Event::AllocateError(
                id,
                RequestError::Failed(Error::ErrIntegrityMismatch)
            )] if *id == tid
        ),
        "expected the integrity violation alone, got {events:?}"
    );
    assert!(client.relay(relayed_addr()).is_err());
    client.close()
}

/// RFC 8489 §9.2.5: over a reliable transport the response "MUST be discarded, and the layer
/// MUST immediately end the transaction and signal that the integrity protection was
/// violated".
#[test]
fn test_over_tcp_an_unsigned_success_to_the_first_allocate_ends_it_as_an_integrity_violation()
-> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut client = new_client(TransportProtocol::TCP)?;
    let tid = client.allocate(now)?;
    let first = server.next_request(&mut client);
    server.answer(
        &mut client,
        now,
        &first,
        CLASS_SUCCESS_RESPONSE,
        allocation(),
        None,
    )?;
    assert!(
        matches!(
            client.poll_event(),
            Some(Event::AllocateError(
                id,
                RequestError::Failed(Error::ErrIntegrityMismatch)
            )) if id == tid
        ),
        "the violation is reported at once"
    );
    assert!(!client.has_transaction(&first.transaction_id));
    assert!(client.relay(relayed_addr()).is_err());
    client.close()
}

/// RFC 8656 §7.2 step 1: a server "MAY allow an unauthenticated request". A client without a
/// credential has no key to check a response with and takes the unsigned success; a client
/// with one takes it when the application set `set_unauthenticated_allocations`.
#[test]
fn test_an_unsigned_success_to_the_first_allocate_is_an_allocation_without_a_credential_or_by_setting()
-> Result<()> {
    let now = Instant::now();
    let server = TestServer::new()?;
    let mut lax = new_client(TransportProtocol::UDP)?;
    lax.set_unauthenticated_allocations(true);
    for (name, mut client) in [
        ("no credential", client_without_credential()?),
        ("the setting", lax),
    ] {
        let tid = client.allocate(now)?;
        let first = server.next_request(&mut client);
        assert!(!first.contains(ATTR_MESSAGE_INTEGRITY));
        server.answer(
            &mut client,
            now,
            &first,
            CLASS_SUCCESS_RESPONSE,
            allocation(),
            None,
        )?;
        match client.poll_event() {
            Some(Event::AllocateResponse(id, addr)) => {
                assert_eq!(id, tid, "{name}");
                assert_eq!(addr, relayed_addr(), "{name}");
            }
            other => panic!("{name}: expected AllocateResponse, got {other:?}"),
        }
        assert!(client.relay(relayed_addr()).is_ok(), "{name}");
        client.close()?;
    }
    Ok(())
}
