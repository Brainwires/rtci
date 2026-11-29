//! The limits of the two status chunks (draft-holmer-rmcat-transport-wide-cc-extensions-01
//! sections 3.1.3 and 3.1.4): a run of at most 8191 packets, one-bit symbols that are only
//! "not received" or "received, small delta". What a chunk cannot hold is refused when it is
//! marshalled; it used to be cut to the bits of its field, which wrote a different packet
//! (a run of 8192 as a run of 0, a large delta as "not received" with its two delta octets
//! still following).

use super::*;
use bytes::Bytes;

fn run(packet_status_symbol: SymbolTypeTcc, run_length: u16) -> RunLengthChunk {
    RunLengthChunk {
        type_tcc: StatusChunkTypeTcc::RunLengthChunk,
        packet_status_symbol,
        run_length,
    }
}

fn vector(symbol_size: SymbolSizeTypeTcc, symbol_list: Vec<SymbolTypeTcc>) -> StatusVectorChunk {
    StatusVectorChunk {
        type_tcc: StatusChunkTypeTcc::StatusVectorChunk,
        symbol_size,
        symbol_list,
    }
}

/// Section 3.1.3: T=0, two bits of symbol, 13 bits of run length. The longest run, 8191, reads
/// back for each symbol; 8192 does not fit and is refused, alone and in a feedback packet.
#[test]
fn a_run_length_chunk_holds_at_most_8191_packets() -> Result<()> {
    for (symbol, wire) in [
        (SymbolTypeTcc::PacketNotReceived, [0x1F, 0xFF]),
        (SymbolTypeTcc::PacketReceivedSmallDelta, [0x3F, 0xFF]),
        (SymbolTypeTcc::PacketReceivedLargeDelta, [0x5F, 0xFF]),
    ] {
        let chunk = run(symbol, 8191);
        let raw = chunk.marshal()?;
        assert_eq!(&wire[..], &raw[..], "{symbol:?}");
        assert_eq!(
            chunk,
            RunLengthChunk::unmarshal(&mut Bytes::from(raw.to_vec()))?
        );
    }

    assert_eq!(
        Err(Error::InvalidSizeOrStartIndex),
        run(SymbolTypeTcc::PacketNotReceived, 8192)
            .marshal()
            .map(|_| ())
    );
    let feedback = TransportLayerCc {
        packet_status_count: 8192,
        packet_chunks: vec![PacketStatusChunk::RunLengthChunk(run(
            SymbolTypeTcc::PacketNotReceived,
            8192,
        ))],
        ..Default::default()
    };
    assert!(feedback.marshal().is_err(), "a feedback packet with it too");
    Ok(())
}

/// Section 3.1.4: a one-bit vector holds 14 symbols, each "not received" (0) or "received,
/// small delta" (1); a large delta needs a two-bit vector of 7. The one-bit form refuses it.
#[test]
fn a_one_bit_vector_carries_no_large_delta() -> Result<()> {
    let mut symbols = vec![SymbolTypeTcc::PacketNotReceived; 14];
    symbols[0] = SymbolTypeTcc::PacketReceivedSmallDelta;
    symbols[13] = SymbolTypeTcc::PacketReceivedSmallDelta;
    // T=1, S=0, then 1, twelve 0s, 1.
    let one_bit = vector(SymbolSizeTypeTcc::OneBit, symbols.clone());
    let raw = one_bit.marshal()?;
    assert_eq!(&[0xA0, 0x01][..], &raw[..]);
    assert_eq!(
        one_bit,
        StatusVectorChunk::unmarshal(&mut Bytes::from(raw.to_vec()))?
    );

    symbols[5] = SymbolTypeTcc::PacketReceivedLargeDelta;
    assert_eq!(
        Err(Error::InvalidSizeOrStartIndex),
        vector(SymbolSizeTypeTcc::OneBit, symbols)
            .marshal()
            .map(|_| ())
    );

    // T=1, S=1, then 01 10 00 01 10 00 01.
    let two_bit = vector(
        SymbolSizeTypeTcc::TwoBit,
        vec![
            SymbolTypeTcc::PacketReceivedSmallDelta,
            SymbolTypeTcc::PacketReceivedLargeDelta,
            SymbolTypeTcc::PacketNotReceived,
            SymbolTypeTcc::PacketReceivedSmallDelta,
            SymbolTypeTcc::PacketReceivedLargeDelta,
            SymbolTypeTcc::PacketNotReceived,
            SymbolTypeTcc::PacketReceivedSmallDelta,
        ],
    );
    let raw = two_bit.marshal()?;
    assert_eq!(&[0xD8, 0x61][..], &raw[..]);
    assert_eq!(
        two_bit,
        StatusVectorChunk::unmarshal(&mut Bytes::from(raw.to_vec()))?
    );
    Ok(())
}

/// libwebrtc `TransportFeedbackPaddingBackwardsCompatibility`: old senders padded with up to
/// three zero octets without setting the P bit. The packet still reads as the same feedback:
/// the chunks and deltas the status count calls for, and nothing from the padding.
#[test]
fn zero_padding_without_the_p_bit_reads_as_the_same_feedback() -> Result<()> {
    let feedback = TransportLayerCc {
        sender_ssrc: 1,
        media_ssrc: 2,
        base_sequence_number: 7,
        packet_status_count: 1,
        reference_time: 3,
        fb_pkt_count: 4,
        packet_chunks: vec![PacketStatusChunk::RunLengthChunk(run(
            SymbolTypeTcc::PacketReceivedSmallDelta,
            1,
        ))],
        recv_deltas: vec![RecvDelta {
            type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
            delta: 1_000,
        }],
    };
    let mut raw = feedback.marshal()?.to_vec();
    // 20 octets, one chunk, one delta: 23, padded to 24 with the P bit and a count of 1.
    assert_eq!(24, raw.len());
    assert_eq!(0x20, raw[0] & 0x20);
    assert_eq!(1, raw[23]);
    raw[0] &= !0x20;
    raw[23] = 0;
    assert_eq!(
        feedback,
        TransportLayerCc::unmarshal(&mut Bytes::from(raw))?
    );
    Ok(())
}
