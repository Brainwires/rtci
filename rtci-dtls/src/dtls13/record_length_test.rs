//! The length of the last record of a datagram (RFC 9147 section 4: "The length field MAY be
//! omitted by clearing the L bit, which means that the record consumes the entire rest of the
//! datagram in the lower level transport"), `ConfigBuilder::with_length_omitted_from_last_record`:
//! the bytes on the wire, and that an endpoint with the default form reads them.

use super::handshake_test::*;
use bytes::BytesMut;
use shared::error::Result;

/// The first byte of a protected record of epoch 3 (the first application epoch) with a
/// 16-bit sequence number and no connection id: 0b001_0_1_L_11.
const APPLICATION_WITH_LENGTH: u8 = 0x2f;
const APPLICATION_WITHOUT_LENGTH: u8 = 0x2b;

/// The client's datagrams while the handshake runs to completion, and the pair.
fn handshake(omitted: bool) -> (Pair, Vec<BytesMut>) {
    let mut pair = Pair::new(
        client_builder().with_length_omitted_from_last_record(omitted),
        server_builder(),
    )
    .expect("a pair");
    let mut sent = vec![];
    for _ in 0..32 {
        let (up, down) = pair.round();
        if up.is_empty() && down.is_empty() {
            break;
        }
        sent.extend(up);
    }
    assert!(
        pair.client_complete && pair.server_complete,
        "the handshake completes"
    );
    (pair, sent)
}

/// With the option on, an application data record is sealed without its length and ends its
/// datagram: one record of `content.len()` bytes is the record overhead less two bytes long,
/// its first byte has the L bit clear and the S bit set, and the peer, which writes the length
/// itself, reads it.
#[test]
fn an_application_data_record_leaves_its_length_out_and_is_read() -> Result<()> {
    let (mut pair, _) = handshake(true);
    let overhead = pair
        .client_conn()
        .protected_record_overhead()
        .expect("a suite");
    let content = b"one record, one datagram";
    pair.client.write(pair.now, server_addr(), content)?;
    let datagrams = take(&mut pair.client);
    assert_eq!(datagrams.len(), 1);
    assert_eq!(
        record_first_bytes(&datagrams[0]),
        [APPLICATION_WITHOUT_LENGTH]
    );
    assert_eq!(
        datagrams[0].len(),
        content.len() + overhead - 2,
        "two bytes fewer than with the length"
    );
    pair.to_server.clear();
    pair.deliver_to_server(datagrams);
    assert_eq!(application_data(&pair.to_server), vec![content.to_vec()]);

    // The server keeps the default: its record carries the length, and the client reads it.
    pair.server.write(pair.now, client_addr(), content)?;
    let datagrams = take(&mut pair.server);
    assert_eq!(record_first_bytes(&datagrams[0]), [APPLICATION_WITH_LENGTH]);
    assert_eq!(datagrams[0].len(), content.len() + overhead);
    pair.to_client.clear();
    pair.deliver_to_client(datagrams);
    assert_eq!(application_data(&pair.to_client), vec![content.to_vec()]);
    Ok(())
}

/// Two writes once the handshake is complete, each taken as it is written (the endpoint makes
/// the datagrams of every write at once): each is a datagram of its own either way, with its
/// length by default and without it with the option on. Both arrive, in order.
#[test]
fn records_written_one_by_one_are_datagrams_of_their_own_either_way() -> Result<()> {
    for (omitted, first_byte) in [
        (false, APPLICATION_WITH_LENGTH),
        (true, APPLICATION_WITHOUT_LENGTH),
    ] {
        let (mut pair, _) = handshake(omitted);
        pair.client.write(pair.now, server_addr(), b"first")?;
        pair.client.write(pair.now, server_addr(), b"second")?;
        let datagrams = take(&mut pair.client);
        let first_bytes: Vec<Vec<u8>> = datagrams.iter().map(|d| record_first_bytes(d)).collect();
        assert_eq!(
            first_bytes,
            vec![vec![first_byte], vec![first_byte]],
            "omitted {omitted}"
        );
        pair.to_server.clear();
        pair.deliver_to_server(datagrams);
        assert_eq!(
            application_data(&pair.to_server),
            vec![b"first".to_vec(), b"second".to_vec()],
            "omitted {omitted}"
        );
    }
    Ok(())
}

/// RFC 9147 section 4: omitting the length "MUST only be used for the last record in a
/// datagram". Two writes queued before the handshake completes go out in one flush with the
/// client's last flight: by default both application data records share a datagram, with
/// their lengths; with the option on each one, without its length, ends its datagram. Both
/// arrive, in order.
#[test]
fn records_written_together_share_a_datagram_only_with_their_lengths() -> Result<()> {
    for omitted in [false, true] {
        let mut pair = Pair::new(
            client_builder().with_length_omitted_from_last_record(omitted),
            server_builder(),
        )?;
        pair.client.write(pair.now, server_addr(), b"first")?;
        pair.client.write(pair.now, server_addr(), b"second")?;
        let mut sent = vec![];
        for _ in 0..32 {
            let (up, down) = pair.round();
            if up.is_empty() && down.is_empty() {
                break;
            }
            sent.extend(up);
        }
        assert!(
            pair.client_complete && pair.server_complete,
            "the handshake completes"
        );
        let all: Vec<Vec<u8>> = sent.iter().map(|d| record_first_bytes(d)).collect();
        println!("omitted {omitted}: the client's datagrams' record first bytes {all:x?}");
        let application =
            |b: &u8| *b == APPLICATION_WITH_LENGTH || *b == APPLICATION_WITHOUT_LENGTH;
        let carrying: Vec<Vec<u8>> = sent
            .iter()
            .map(|d| record_first_bytes(d))
            .filter(|bytes| bytes.iter().any(application))
            .collect();
        if omitted {
            assert_eq!(carrying.len(), 2, "omitted: {carrying:?} of {all:x?}");
            for bytes in &carrying {
                assert_eq!(
                    bytes.last(),
                    Some(&APPLICATION_WITHOUT_LENGTH),
                    "the record without its length ends its datagram: {carrying:?}"
                );
                assert_eq!(
                    bytes.iter().filter(|b| application(b)).count(),
                    1,
                    "{carrying:?}"
                );
            }
        } else {
            assert_eq!(
                carrying.len(),
                1,
                "both in one datagram: {carrying:?} of {all:x?}"
            );
            assert_eq!(
                carrying[0]
                    .iter()
                    .filter(|b| **b == APPLICATION_WITH_LENGTH)
                    .count(),
                2,
                "{carrying:?}"
            );
        }
        assert_eq!(
            application_data(&pair.to_server),
            vec![b"first".to_vec(), b"second".to_vec()],
            "omitted {omitted}"
        );
    }
    Ok(())
}

/// Handshake, alert and ACK records keep their length with the option on: every protected
/// record the client sends during the handshake has the L bit set.
#[test]
fn the_handshake_records_keep_their_length() {
    let (_, sent) = handshake(true);
    let protected: Vec<u8> = sent
        .iter()
        .flat_map(|datagram| record_first_bytes(datagram))
        .filter(|first| first & 0b1110_0000 == 0b0010_0000)
        .collect();
    assert!(!protected.is_empty(), "the client protected its Finished");
    assert!(
        protected.iter().all(|first| first & 0b0000_0100 != 0),
        "{protected:02x?}"
    );
}
