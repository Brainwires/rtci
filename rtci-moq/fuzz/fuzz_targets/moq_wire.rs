#![no_main]
//! Parser + relay state-machine target: RFC 9000 varints (`decode_varint` / `encode_varint`),
//! IETF MoQ Transport draft-07..12 control messages (`ControlMessage::decode`), subgroup and
//! object headers (`SubgroupHeader::decode`, `ObjectHeader::decode`), datagram and subgroup
//! stream codecs (`MoqObject::decode_datagram`, `MoqObject::decode_subgroup_stream`), and the
//! sans-I/O `MoqRelay` control-stream state machine.

use libfuzzer_sys::fuzz_target;
use rtci_moq::{
    ClientSetup, ControlMessage, MoqObject, MoqRelay, ObjectHeader, RelayConfig, Role, SessionId,
    SetupVersion, SubgroupHeader, decode_varint, encode_varint, encoded_len,
};

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. QUIC variable-length integer decode + canonical round-trip.
    if let Ok((val, consumed)) = decode_varint(data) {
        assert!(consumed <= data.len());
        let mut buf = Vec::with_capacity(8);
        let written = encode_varint(val, &mut buf).expect("decoded varint must re-encode");
        assert_eq!(written, encoded_len(val).expect("valid varint length"));
        let (val2, consumed2) = decode_varint(&buf).expect("re-encoded varint must decode");
        assert_eq!(val2, val);
        assert_eq!(consumed2, written);
    }

    // 2. MoQ Transport control message decode + canonical round-trip.
    if let Ok((msg, consumed)) = ControlMessage::decode(data) {
        assert!(consumed <= data.len());
        if let Ok(reencoded) = msg.to_bytes() {
            let (reparsed, consumed2) =
                ControlMessage::decode(&reencoded).expect("re-encoded ControlMessage must decode");
            assert_eq!(consumed2, reencoded.len());
            assert_eq!(reparsed, msg);
        }
    }

    // 3. Subgroup & object headers + datagram / subgroup stream framing.
    let _ = SubgroupHeader::decode(data);
    let _ = ObjectHeader::decode(data);

    if let Ok((obj, consumed)) = MoqObject::decode_datagram(data) {
        assert!(consumed <= data.len());
        let mut buf = Vec::new();
        if obj.encode_datagram(&mut buf).is_ok() {
            let (reparsed, consumed2) = MoqObject::decode_datagram(&buf)
                .expect("re-encoded MoqObject datagram must decode");
            assert_eq!(consumed2, buf.len());
            assert_eq!(reparsed, obj);
        }
    }

    if let Ok(objs) = MoqObject::decode_subgroup_stream(data)
        && !objs.is_empty()
        && objs.len() <= 128
    {
        let mut buf = Vec::new();
        let _ = MoqObject::encode_subgroup_stream(&objs, &mut buf);
    }

    // 4. Drive MoqRelay with raw control bytes (both pre-setup and post-setup sessions).
    if let Ok(mut relay) = MoqRelay::new(RelayConfig::new()) {
        let s1 = SessionId(1);
        let s2 = SessionId(2);
        let _ = relay.add_session(s1);
        let _ = relay.add_session(s2);

        // Pre-negotiate s2 so post-handshake Announce/Subscribe/Fetch paths are also reached.
        let setup = ControlMessage::ClientSetup(ClientSetup::new(
            vec![SetupVersion::DRAFT_11],
            Role::PubSub,
        ));
        let _ = relay.handle_control(s2, setup);
        while relay.poll_outbound_control(s2).is_some() {}

        let _ = relay.handle_control_bytes(s1, data);
        let _ = relay.handle_control_bytes(s2, data);
        for s in [s1, s2] {
            while relay.poll_outbound_control(s).is_some() {}
            while relay.poll_outbound_object(s).is_some() {}
        }
    }
});
