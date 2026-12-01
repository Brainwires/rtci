//! An SRTP packet index protects one packet only (RFC 3711 sections 3.3.1 and 9.1, RFC 7714
//! section 8.1): the same packet sent again is protected again, and a different packet under a
//! used index is refused. What tells the two apart is the packet's authentication tag (64 bits
//! or more of it), or a keyed digest of the plaintext with the 32-bit tag profiles: a new
//! packet, nearly every packet, costs no digest (perf-1, review item H1: a SipHash over every
//! plaintext made AES-GCM protection about 1.5x slower).

use super::test_support::*;
use super::*;
use shared::marshal::Marshal;

const SSRC: u32 = 0x5EED_0001;
const MKI_A: [u8; 4] = [0xA0, 0, 0, 1];
const MKI_B: [u8; 4] = [0xB0, 0, 0, 2];
const EXTENSION_ID: u8 = 5;

/// A packet with an RFC 8285 one-byte extension (which Cryptex and RFC 6904 encrypt) and
/// `payload`.
fn packet(sequence_number: u16, payload: &'static [u8]) -> Vec<u8> {
    let mut header = rtp::Header {
        version: 2,
        payload_type: 96,
        sequence_number,
        timestamp: 3000,
        ssrc: SSRC,
        ..Default::default()
    };
    header
        .set_extension(EXTENSION_ID, bytes::Bytes::from_static(&[0x11, 0x22]))
        .unwrap();
    rtp::Packet {
        header,
        payload: bytes::Bytes::from_static(payload),
    }
    .marshal()
    .unwrap()
    .to_vec()
}

/// A change of the sending key or settings.
type Change = Box<dyn Fn(&mut Context)>;

fn refused(context: &mut Context, raw: &[u8]) -> bool {
    matches!(
        context.encrypt_rtp(raw),
        Err(Error::SrtpIndexReused(SSRC, _))
    )
}

/// A packet first protected under one sending key, Cryptex setting and set of encrypted header
/// extensions is recognised under each other one: protected again (the same bytes once the
/// settings are back), while a different packet under its index is refused throughout.
#[test]
fn a_packet_sent_again_after_the_key_or_the_settings_changed_is_protected_again_and_no_other() {
    for profile in ProtectionProfile::ALL {
        let mut sender = keyed_context(
            profile,
            Keying {
                mki: Some(MKI_A.to_vec()),
                ..Default::default()
            },
        );
        let (key, salt) = key_material(profile);
        let key_b: Vec<u8> = key.iter().map(|b| b ^ 0x5A).collect();
        let salt_b: Vec<u8> = salt.iter().map(|b| b ^ 0x5A).collect();
        sender.add_master_key(&MKI_B, &key_b, &salt_b).unwrap();

        let original = packet(100, b"the original");
        let other = packet(100, b"another one!");
        let first = sender.encrypt_rtp(&original).unwrap();
        sender.encrypt_rtp(&packet(101, b"next")).unwrap();
        assert!(refused(&mut sender, &other), "{profile:?}");

        let mut changes: Vec<(&str, Change)> = vec![
            (
                "another sending key",
                Box::new(|c: &mut Context| c.set_sending_mki(&MKI_B).unwrap()),
            ),
            (
                "Cryptex on",
                Box::new(|c: &mut Context| {
                    c.set_cryptex(Cryptex {
                        send: true,
                        require: false,
                    })
                }),
            ),
            (
                "the extension encrypted",
                Box::new(|c: &mut Context| {
                    c.set_encrypted_header_extensions(
                        EncryptedHeaderExtensions::new(&[EXTENSION_ID]).unwrap(),
                    )
                }),
            ),
        ];
        changes.push((
            "everything back",
            Box::new(|c: &mut Context| {
                c.set_sending_mki(&MKI_A).unwrap();
                c.set_cryptex(Cryptex::default());
                c.set_encrypted_header_extensions(EncryptedHeaderExtensions::NONE);
            }),
        ));
        for (step, (what, change)) in changes.iter().enumerate() {
            change(&mut sender);
            let again = sender.encrypt_rtp(&original);
            assert!(again.is_ok(), "{profile:?}, {what}: {again:?}");
            assert!(refused(&mut sender, &other), "{profile:?}, {what}");
            // New indexes go on as ever.
            sender
                .encrypt_rtp(&packet(102 + step as u16, b"new"))
                .unwrap();
        }
        assert_eq!(
            sender.encrypt_rtp(&original).unwrap(),
            first,
            "{profile:?}: under the first settings again, the very same bytes"
        );
    }
}

/// A packet sent again once the master key it was first protected with is removed cannot be
/// shown to be the same packet (that key's tag is the only record of it) and is refused, as a
/// different one is. This is the one case a plaintext digest kept for every packet accepted.
#[test]
fn a_packet_sent_again_after_its_key_was_removed_is_refused() {
    for profile in ProtectionProfile::ALL {
        if profile.rtp_auth_tag_len() == 4 {
            continue; // these keep a digest
        }
        let mut sender = keyed_context(
            profile,
            Keying {
                mki: Some(MKI_A.to_vec()),
                ..Default::default()
            },
        );
        let (key, salt) = key_material(profile);
        let key_b: Vec<u8> = key.iter().map(|b| b ^ 0x5A).collect();
        let salt_b: Vec<u8> = salt.iter().map(|b| b ^ 0x5A).collect();
        sender.add_master_key(&MKI_B, &key_b, &salt_b).unwrap();
        let original = packet(100, b"the original");
        sender.encrypt_rtp(&original).unwrap();
        sender.set_sending_mki(&MKI_B).unwrap();
        assert!(sender.encrypt_rtp(&original).is_ok(), "{profile:?}");
        sender.remove_master_key(&MKI_A).unwrap();
        assert!(refused(&mut sender, &original), "{profile:?}");
        sender.encrypt_rtp(&packet(101, b"new")).unwrap();
    }
}

/// Protecting new packets computes no digest of the plaintext, with every profile whose tag has
/// 64 bits or more; neither does protecting one again. The 32-bit tag profiles compute one per
/// packet.
#[test]
fn a_new_packet_costs_no_plaintext_digest_unless_the_tag_has_32_bits() {
    for profile in ProtectionProfile::ALL {
        let mut sender = context(profile);
        for seq in 0..10 {
            sender.encrypt_rtp(&packet(seq, b"payload")).unwrap();
        }
        sender.encrypt_rtp(&packet(3, b"payload")).unwrap();
        assert!(refused(&mut sender, &packet(3, b"another")), "{profile:?}");
        let expected = if profile.rtp_auth_tag_len() == 4 {
            12
        } else {
            0
        };
        assert_eq!(sender.digests_computed, expected, "{profile:?}");
    }
}
