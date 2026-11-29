use super::*;

#[test]
fn test_sender_report_unmarshal() {
    let tests = vec![
        (
            "nil",
            Bytes::from_static(&[]),
            SenderReport::default(),
            Some(Error::PacketTooShort),
        ),
        (
            "valid",
            Bytes::from_static(&[
                0x81u8, 0xc8, 0x0, 0xc, // v=2, p=0, count=1, SR, len=12
                0x90, 0x2f, 0x9e, 0x2e, // ssrc=0x902f9e2e
                0xda, 0x8b, 0xd1, 0xfc, 0xdd, 0xdd, 0xa0, 0x5a, // ntp=0xda8bd1fcdddda05a
                0xaa, 0xf4, 0xed, 0xd5, // rtp=0xaaf4edd5
                0x00, 0x00, 0x00, 0x01, // packetCount=1
                0x00, 0x00, 0x00, 0x02, // octetCount=2
                0xbc, 0x5e, 0x9a, 0x40, // ssrc=0xbc5e9a40
                0x0, 0x0, 0x0, 0x0, // fracLost=0, totalLost=0
                0x0, 0x0, 0x46, 0xe1, // lastSeq=0x46e1
                0x0, 0x0, 0x1, 0x11, // jitter=273
                0x9, 0xf3, 0x64, 0x32, // lsr=0x9f36432
                0x0, 0x2, 0x4a, 0x79, // delay=150137
            ]),
            SenderReport {
                ssrc: 0x902f9e2e,
                ntp_time: 0xda8bd1fcdddda05a,
                rtp_time: 0xaaf4edd5,
                packet_count: 1,
                octet_count: 2,
                reports: vec![ReceptionReport {
                    ssrc: 0xbc5e9a40,
                    fraction_lost: 0,
                    total_lost: 0,
                    last_sequence_number: 0x46e1,
                    jitter: 273,
                    last_sender_report: 0x9f36432,
                    delay: 150137,
                }],
                profile_extensions: Bytes::from_static(&[]),
            },
            None,
        ),
        (
            "wrong type",
            Bytes::from_static(&[
                0x81, 0xc9, 0x0, 0x7, // v=2, p=0, count=1, RR, len=7
                0x90, 0x2f, 0x9e, 0x2e, // ssrc=0x902f9e2e
                0xda, 0x8b, 0xd1, 0xfc, 0xdd, 0xdd, 0xa0, 0x5a, // ntp=0xda8bd1fcdddda05a
                0xaa, 0xf4, 0xed, 0xd5, // rtp=0xaaf4edd5
                0x00, 0x00, 0x00, 0x01, // packetCount=1
                0x00, 0x00, 0x00, 0x02, // octetCount=2
                0xbc, 0x5e, 0x9a, 0x40, // ssrc=0xbc5e9a40
                0x0, 0x0, 0x0, 0x0, // fracLost=0, totalLost=0
                0x0, 0x0, 0x46, 0xe1, // jitter=273
                0x0, 0x0, 0x1, 0x11, // lastSeq=0x46e1
                0x9, 0xf3, 0x64, 0x32, // lsr=0x9f36432
                0x0, 0x2, 0x4a, 0x79, // delay=150137
            ]),
            SenderReport::default(),
            Some(Error::WrongType),
        ),
        (
            "bad count in header",
            Bytes::from_static(&[
                0x82, 0xc8, 0x0,
                0xc, // v=2, p=0, count=2, SR, len=12: one report block missing
                0x90, 0x2f, 0x9e, 0x2e, // ssrc=0x902f9e2e
                0xda, 0x8b, 0xd1, 0xfc, 0xdd, 0xdd, 0xa0, 0x5a, // ntp=0xda8bd1fcdddda05a
                0xaa, 0xf4, 0xed, 0xd5, // rtp=0xaaf4edd5
                0x00, 0x00, 0x00, 0x01, // packetCount=1
                0x00, 0x00, 0x00, 0x02, // octetCount=2
                0xbc, 0x5e, 0x9a, 0x40, // ssrc=0xbc5e9a40
                0x0, 0x0, 0x0, 0x0, // fracLost=0, totalLost=0
                0x0, 0x0, 0x46, 0xe1, // lastSeq=0x46e1
                0x0, 0x0, 0x1, 0x11, // jitter=273
                0x9, 0xf3, 0x64, 0x32, // lsr=0x9f36432
                0x0, 0x2, 0x4a, 0x79, // delay=150137
            ]),
            SenderReport::default(),
            Some(Error::PacketTooShort),
        ),
        (
            "with extension", // issue #447
            Bytes::from_static(&[
                0x80, 0xc8, 0x0,
                0xd, // v=2, p=0, count=0, SR, len=13: the extension is in the packet
                0x2b, 0x7e, 0xc0, 0xc5, // ssrc=0x2b7ec0c5
                0xe0, 0x20, 0xa2, 0xa9, 0x52, 0xa5, 0x3f, 0xc0, // ntp=0xe020a2a952a53fc0
                0x2e, 0x48, 0xa5, 0x52, // rtp=0x2e48a552
                0x0, 0x0, 0x0, 0x46, // packetCount=70
                0x0, 0x0, 0x12, 0x1d, // octetCount=4637
                0x81, 0xca, 0x0, 0x6, 0x2b, 0x7e, 0xc0, 0xc5, 0x1, 0x10, 0x4c, 0x63, 0x49, 0x66,
                0x7a, 0x58, 0x6f, 0x6e, 0x44, 0x6f, 0x72, 0x64, 0x53, 0x65, 0x57, 0x36, 0x0,
                0x0, // profile-specific extension
            ]),
            SenderReport {
                ssrc: 0x2b7ec0c5,
                ntp_time: 0xe020a2a952a53fc0,
                rtp_time: 0x2e48a552,
                packet_count: 70,
                octet_count: 4637,
                reports: vec![],
                profile_extensions: Bytes::from_static(&[
                    0x81, 0xca, 0x0, 0x6, 0x2b, 0x7e, 0xc0, 0xc5, 0x1, 0x10, 0x4c, 0x63, 0x49,
                    0x66, 0x7a, 0x58, 0x6f, 0x6e, 0x44, 0x6f, 0x72, 0x64, 0x53, 0x65, 0x57, 0x36,
                    0x0, 0x0,
                ]),
            },
            None,
        ),
    ];

    for (name, mut data, want, want_error) in tests {
        let got = SenderReport::unmarshal(&mut data);

        assert_eq!(
            got.is_err(),
            want_error.is_some(),
            "Unmarshal {name}: err = {got:?}, want {want_error:?}"
        );

        if let Some(err) = want_error {
            let got_err = got.err().unwrap();
            assert_eq!(
                err, got_err,
                "Unmarshal {name}: err = {got_err:?}, want {err:?}",
            );
        } else {
            let actual = got.unwrap();
            assert_eq!(
                actual, want,
                "Unmarshal {name}: got {actual:?}, want {want:?}"
            );
        }
    }
}

#[test]
fn test_sender_report_roundtrip() {
    let mut too_many_reports = vec![];
    for _i in 0..(1 << 5) {
        too_many_reports.push(ReceptionReport {
            ssrc: 2,
            fraction_lost: 2,
            total_lost: 3,
            last_sequence_number: 4,
            jitter: 5,
            last_sender_report: 6,
            delay: 7,
        });
    }

    let tests = vec![
        (
            "valid",
            SenderReport {
                ssrc: 1,
                ntp_time: 999,
                rtp_time: 555,
                packet_count: 32,
                octet_count: 11,
                reports: vec![
                    ReceptionReport {
                        ssrc: 2,
                        fraction_lost: 2,
                        total_lost: 3,
                        last_sequence_number: 4,
                        jitter: 5,
                        last_sender_report: 6,
                        delay: 7,
                    },
                    ReceptionReport::default(),
                ],
                profile_extensions: Bytes::from_static(&[]),
            },
            None,
        ),
        (
            "also valid",
            SenderReport {
                ssrc: 2,
                reports: vec![ReceptionReport {
                    ssrc: 999,
                    fraction_lost: 30,
                    total_lost: 12345,
                    last_sequence_number: 99,
                    jitter: 22,
                    last_sender_report: 92,
                    delay: 46,
                }],
                ..Default::default()
            },
            None,
        ),
        (
            "extension",
            SenderReport {
                ssrc: 2,
                reports: vec![ReceptionReport {
                    ssrc: 999,
                    fraction_lost: 30,
                    total_lost: 12345,
                    last_sequence_number: 99,
                    jitter: 22,
                    last_sender_report: 92,
                    delay: 46,
                }],
                profile_extensions: Bytes::from_static(&[1, 2, 3, 4]),
                ..Default::default()
            },
            None,
        ),
        (
            "count overflow",
            SenderReport {
                ssrc: 1,
                reports: too_many_reports,
                ..Default::default()
            },
            Some(Error::TooManyReports),
        ),
    ];

    // RFC 3550 6.4.1: the SR as it is on the wire, written out for the cases that marshal, so
    // that the encoding is checked against the RFC's layout and not only against the decoder.
    let wire: [&[u8]; 3] = [
        &[
            0x82, 0xc8, 0x00, 0x12, // v=2, p=0, RC=2, SR, length = 19 words - 1
            0x00, 0x00, 0x00, 0x01, // SSRC of sender
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xe7, // NTP 999
            0x00, 0x00, 0x02, 0x2b, // RTP timestamp 555
            0x00, 0x00, 0x00, 0x20, // sender's packet count 32
            0x00, 0x00, 0x00, 0x0b, // sender's octet count 11
            0x00, 0x00, 0x00, 0x02, // SSRC_1
            0x02, 0x00, 0x00, 0x03, // fraction lost 2, cumulative lost 3
            0x00, 0x00, 0x00, 0x04, // extended highest sequence number
            0x00, 0x00, 0x00, 0x05, // jitter
            0x00, 0x00, 0x00, 0x06, // LSR
            0x00, 0x00, 0x00, 0x07, // DLSR
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // report block 2: all zero
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
        &[
            0x81, 0xc8, 0x00, 0x0c, // RC=1, length = 13 words - 1
            0x00, 0x00, 0x00, 0x02, // SSRC of sender
            0, 0, 0, 0, 0, 0, 0, 0, // NTP
            0, 0, 0, 0, // RTP timestamp
            0, 0, 0, 0, // packet count
            0, 0, 0, 0, // octet count
            0x00, 0x00, 0x03, 0xe7, // SSRC_1 999
            0x1e, 0x00, 0x30, 0x39, // fraction lost 30, cumulative lost 12345
            0x00, 0x00, 0x00, 0x63, // 99
            0x00, 0x00, 0x00, 0x16, // 22
            0x00, 0x00, 0x00, 0x5c, // 92
            0x00, 0x00, 0x00, 0x2e, // 46
        ],
        &[
            0x81, 0xc8, 0x00, 0x0d, // RC=1, length = 14 words - 1
            0x00, 0x00, 0x00, 0x02, // SSRC of sender
            0, 0, 0, 0, 0, 0, 0, 0, // NTP
            0, 0, 0, 0, // RTP timestamp
            0, 0, 0, 0, // packet count
            0, 0, 0, 0, // octet count
            0x00, 0x00, 0x03, 0xe7, // SSRC_1 999
            0x1e, 0x00, 0x30, 0x39, // fraction lost 30, cumulative lost 12345
            0x00, 0x00, 0x00, 0x63, // 99
            0x00, 0x00, 0x00, 0x16, // 22
            0x00, 0x00, 0x00, 0x5c, // 92
            0x00, 0x00, 0x00, 0x2e, // 46
            0x01, 0x02, 0x03, 0x04, // profile-specific extension
        ],
    ];

    let mut checked = 0;
    for (name, want, want_error) in tests {
        let got = want.marshal();

        assert_eq!(
            got.is_ok(),
            want_error.is_none(),
            "Marshal {name}: err = {got:?}, want {want_error:?}"
        );
        if let Ok(bytes) = &got {
            assert_eq!(&bytes[..], wire[checked], "{name}: the bytes on the wire");
            checked += 1;
        }

        if let Some(err) = want_error {
            let got_err = got.err().unwrap();
            assert_eq!(
                err, got_err,
                "Unmarshal {name} rr: err = {got_err:?}, want {err:?}",
            );
        } else {
            let mut data = got.ok().unwrap();
            let actual =
                SenderReport::unmarshal(&mut data).unwrap_or_else(|_| panic!("Unmarshal {name}"));

            assert_eq!(
                actual, want,
                "{name} round trip: got {actual:?}, want {want:?}"
            )
        }
    }
    assert_eq!(checked, wire.len());
}

/// A sender report with no report block.
const BARE_SENDER_REPORT: [u8; 28] = [
    0x80, 0xc8, 0x00, 0x06, // v=2, p=0, count=0, SR, len=6
    0x90, 0x2f, 0x9e, 0x2e, // ssrc
    0xda, 0x8b, 0xd1, 0xfc, 0xdd, 0xdd, 0xa0, 0x5a, // ntp
    0xaa, 0xf4, 0xed, 0xd5, // rtp
    0x00, 0x00, 0x00, 0x01, // packet count
    0x00, 0x00, 0x00, 0x02, // octet count
];

// RFC 3550 6.4.1: with the P bit set the packet "contains some additional padding octets at
// the end which are not part of the control information but are included in the length
// field". They are not a profile-specific extension.
#[test]
fn rtcp_padding_of_a_sender_report_is_cut_off() {
    let mut raw = BARE_SENDER_REPORT.to_vec();
    raw[0] |= 0x20;
    raw[3] += 2;
    raw.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 8]);

    let sr = SenderReport::unmarshal(&mut Bytes::from(raw)).unwrap();
    assert!(sr.profile_extensions.is_empty());
    assert_eq!(2, sr.octet_count);
    assert_eq!(&BARE_SENDER_REPORT[..], &sr.marshal().unwrap()[..]);

    // An extension and padding after it: the extension is kept, the padding cut.
    let mut raw = BARE_SENDER_REPORT.to_vec();
    raw[0] |= 0x20;
    raw[3] += 2;
    raw.extend_from_slice(&[1, 2, 3, 4, 0, 0, 0, 4]);
    let sr = SenderReport::unmarshal(&mut Bytes::from(raw)).unwrap();
    assert_eq!(&[1, 2, 3, 4][..], &sr.profile_extensions[..]);
}

#[test]
fn a_sender_report_with_impossible_padding_is_refused() {
    for count in [0u8, 29, 255] {
        let mut raw = BARE_SENDER_REPORT.to_vec();
        raw[0] |= 0x20;
        raw[3] += 1;
        raw.extend_from_slice(&[0, 0, 0, count]);
        assert_eq!(
            Err(Error::WrongPadding),
            SenderReport::unmarshal(&mut Bytes::from(raw)),
            "padding count {count}"
        );
    }
    // Padding that eats into the sender information.
    let mut raw = BARE_SENDER_REPORT.to_vec();
    raw[0] |= 0x20;
    raw[27] = 8;
    assert_eq!(
        Err(Error::PacketTooShort),
        SenderReport::unmarshal(&mut Bytes::from(raw))
    );
}

// RFC 3550 6.4.1: a profile-specific extension is a whole number of 32-bit words. It is not
// filled up with RTCP padding: an SR opens a compound packet, where the P bit is clear.
#[test]
fn a_profile_extension_that_is_not_whole_words_is_not_marshalled() {
    let sr = SenderReport {
        ssrc: 1,
        profile_extensions: Bytes::from_static(&[1, 2, 3]),
        ..Default::default()
    };
    assert_eq!(Err(Error::WrongMarshalSize), sr.marshal());

    let sr = SenderReport {
        ssrc: 1,
        profile_extensions: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]),
        ..Default::default()
    };
    let raw = sr.marshal().unwrap();
    assert_eq!(0x80, raw[0], "P is clear");
    assert_eq!(sr, SenderReport::unmarshal(&mut raw.freeze()).unwrap());
}

// The length field ends the packet: what follows it in the datagram is the next packet, not
// this report's extension.
#[test]
fn a_sender_report_ends_where_its_length_says() {
    let mut datagram = BARE_SENDER_REPORT.to_vec();
    datagram.extend_from_slice(&[0x81, 0xcb, 0x00, 0x01, 0, 0, 0, 1]); // BYE
    let mut datagram = Bytes::from(datagram);

    let sr = SenderReport::unmarshal(&mut datagram).unwrap();
    assert!(sr.profile_extensions.is_empty());
    assert_eq!(8, datagram.len(), "the BYE is still there");
}
