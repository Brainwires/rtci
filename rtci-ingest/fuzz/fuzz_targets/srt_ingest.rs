#![no_main]
//! State-machine + parser target: SRT packet framing (`SrtPacket::parse`), handshake CIF
//! (`SrtHandshake::parse`), Stream ID codec (`decode_srt_stream_id`), NAK loss-list codec
//! (`decode_nak_loss_list` / `encode_nak_loss_list`), KMREQ encryption message parsing
//! (`SrtCipherContext::from_km_message`, `aes_key_unwrap`), and the full `SrtIngest` state
//! machine (both encrypted and unencrypted).

use libfuzzer_sys::fuzz_target;
use rtci_ingest::srt::{
    SrtHandshake, SrtIngest, SrtPacket, decode_nak_loss_list, decode_srt_stream_id,
    encode_nak_loss_list, parse_stream_id_resource,
};
use rtci_ingest::srt_crypto::{SrtCipherContext, SrtKeyLength, aes_key_unwrap};

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. Direct SRT packet, handshake, stream-ID, and NAK loss-list parsing.
    if let Ok(pkt) = SrtPacket::parse(data) {
        let reencoded = pkt.serialize();
        let reparsed =
            SrtPacket::parse(&reencoded).expect("serialized SrtPacket must re-parse cleanly");
        assert_eq!(reparsed, pkt);
    }
    if let Ok(hs) = SrtHandshake::parse(data) {
        let reencoded = hs.serialize();
        let _ = SrtHandshake::parse(&reencoded);
    }
    if let Ok(sid) = decode_srt_stream_id(data) {
        let _ = parse_stream_id_resource(&sid);
    }
    if let Ok(seqs) = decode_nak_loss_list(data)
        && seqs.len() <= 2048
    {
        let encoded = encode_nak_loss_list(&seqs);
        let _ = decode_nak_loss_list(&encoded);
    }

    // 2. KMREQ key-material message parsing + AES Key Unwrap (RFC 3394).
    let _ = SrtCipherContext::from_km_message(data, "fuzz-passphrase-1234");
    let kek = [0x42u8; 16];
    let _ = aes_key_unwrap(&kek, data);

    // 3. Drive unencrypted & encrypted SrtIngest with length-prefixed datagrams from `data`.
    let mut plain = SrtIngest::new()
        .with_nak_on_gap(true)
        .with_tsbpd_latency_ms(120);
    let mut encrypted = SrtIngest::new()
        .with_passphrase("fuzz-passphrase-1234", Some(SrtKeyLength::Aes128))
        .with_nak_on_gap(true);

    let mut rest = data;
    let mut now_us: u64 = 1_000_000;
    let mut packets = 0usize;
    while rest.len() >= 2 && packets < 64 {
        let len = usize::from(u16::from_be_bytes([rest[0], rest[1]])) % 2048;
        rest = &rest[2..];
        let take = len.min(rest.len());
        let datagram = &rest[..take];
        rest = &rest[take..];

        let _ = plain.feed_datagram_at(datagram, now_us);
        let _ = encrypted.feed_datagram_at(datagram, now_us);
        if packets % 4 == 3 {
            let _ = plain.handle_timeout(now_us);
            let _ = encrypted.handle_timeout(now_us);
        }
        while plain.poll_transmit().is_some() {}
        while plain.poll_event().is_some() {}
        while encrypted.poll_transmit().is_some() {}
        while encrypted.poll_event().is_some() {}

        now_us = now_us.saturating_add(10_000);
        packets += 1;
    }

    let _ = plain.flush();
    let _ = encrypted.flush();
});
