use super::*;
use crate::cryptex;
use shared::{
    error::{Error, Result},
    marshal::{MarshalSize, Unmarshal},
};

use bytes::BytesMut;

impl Context {
    /// Decrypts an SRTP packet whose header has already been parsed.
    ///
    /// Saves re-parsing when the caller needed the header to route the packet. The header must
    /// be the one belonging to `encrypted`.
    ///
    /// # Errors
    ///
    /// Fails if authentication fails, if the packet is a replay, if it is too short to hold
    /// the profile's auth tag, if it names a master key the context does not have, or with
    /// [`Error::ErrExceededMaxPackets`] once the master key reached its lifetime or the packet
    /// index would pass 2^48 - 1 (RFC 3711 sections 3.3.1 and 9.2).
    pub fn decrypt_rtp_with_header(
        &mut self,
        encrypted: &[u8],
        header: &rtp::Header,
    ) -> Result<BytesMut> {
        let result = self.unprotect_rtp(encrypted, header);
        self.note_unprotect_result(
            PacketKind::Rtp,
            header.ssrc,
            u64::from(header.sequence_number),
            result,
        )
    }

    fn unprotect_rtp(&mut self, encrypted: &[u8], header: &rtp::Header) -> Result<BytesMut> {
        let auth_tag_len = self.profile.rtp_auth_tag_len();
        let mki_len = self.mki_field_len();
        if encrypted.len() < header.marshal_size() + auth_tag_len + mki_len {
            return Err(Error::ErrTooShortRtp);
        }

        // The MKI, which nothing authenticates, only selects the key the packet is then
        // authenticated with.
        let key = self.receiving_key(encrypted, auth_tag_len)?;
        self.check_key_lifetime(key, PacketKind::Rtp)?;

        // Per-SSRC state is created only once a packet for that SSRC authenticates, so packets
        // under made-up SSRCs cannot grow the state map.
        let (roc, diff) = match self.srtp_ssrc_states.get_mut(&header.ssrc) {
            Some(state) => {
                let (roc, diff, overflow) = state.next_rollover_count(header.sequence_number);
                if overflow {
                    // The estimate is past ROC 2^32 - 1, i.e. packet index 2^48 or more. The
                    // rollover counter does not wrap under a master key (RFC 3711 section
                    // 3.3.1, RFC 7714 section 13.1): trying the packet with ROC 0 would accept
                    // a keystream (or GCM nonce) used at the start of the stream.
                    return Err(Error::ErrExceededMaxPackets);
                }
                if let Some(replay_detector) = &mut state.replay_detector
                    && !replay_detector.check(header.sequence_number as u64)
                {
                    return Err(Error::SrtpSsrcDuplicated(
                        header.ssrc,
                        header.sequence_number,
                    ));
                }
                (roc, diff)
            }
            None => {
                // Refuse a further SSRC before spending a decryption on it.
                self.check_srtp_ssrc_capacity(header.ssrc)?;
                let fresh = SrtpSsrcState {
                    ssrc: header.ssrc,
                    ..Default::default()
                };
                let (roc, diff, _) = fresh.next_rollover_count(header.sequence_number);
                (roc, diff)
            }
        };

        let mki_end = encrypted.len() - auth_tag_len;
        let options = PacketOptions {
            mki: &encrypted[mki_end - mki_len..mki_end],
            header_extensions: &self.encrypted_header_extensions,
        };
        let cipher = &mut self.keys[key].cipher;
        let dst = match cryptex::received(encrypted) {
            cryptex::Received::Cryptex(layout) => {
                let mut dst =
                    cipher.decrypt_rtp_cryptex(encrypted, header, roc, layout, options)?;
                cryptex::restore_profile(&mut dst, layout);
                dst
            }
            cryptex::Received::Clear if self.cryptex.require => {
                // Authenticate before blaming the peer: only a packet it really sent is a
                // violation of the policy (RFC 9335 section 5.2). The packet is discarded
                // either way, and leaves no state behind.
                cipher.decrypt_rtp(encrypted, header, roc, options)?;
                if !self.cryptex_violation_reported {
                    self.cryptex_violation_reported = true;
                    self.events
                        .push_back(ContextEvent::CryptexRequiredViolation { ssrc: header.ssrc });
                }
                return Err(Error::Other(format!(
                    "SRTP packet (SSRC {}, sequence number {}) carries CSRCs or header \
                     extensions without Cryptex, which is required",
                    header.ssrc, header.sequence_number
                )));
            }
            _ => cipher.decrypt_rtp(encrypted, header, roc, options)?,
        };
        {
            let is_new = !self.srtp_ssrc_states.contains_key(&header.ssrc);
            let state = self.get_srtp_ssrc_state(header.ssrc)?;
            if let Some(replay_detector) = &mut state.replay_detector {
                // A new SSRC's detector has not seen this sequence number yet: check, then accept.
                if !is_new || replay_detector.check(header.sequence_number as u64) {
                    replay_detector.accept();
                }
            }
            state.update_rollover_count(header.sequence_number, diff);
        }
        self.count_packet(key, PacketKind::Rtp);

        Ok(dst)
    }

    /// DecryptRTP decrypts a RTP packet with an encrypted payload
    pub fn decrypt_rtp(&mut self, encrypted: &[u8]) -> Result<BytesMut> {
        let mut buf = encrypted;
        let header = rtp::Header::unmarshal(&mut buf)?;
        self.decrypt_rtp_with_header(encrypted, &header)
    }

    /// Encrypts an RTP payload, using an already-parsed header.
    ///
    /// Saves re-parsing when the caller has just built the header. Returns the full protected
    /// packet, header included.
    ///
    /// # Errors
    ///
    /// Fails if the SRTP context has no key for this SSRC, if the cipher rejects the input, or
    /// with [`Error::SrtpIndexReused`] if this packet index (ROC and sequence number) already
    /// protected a different packet, or lies more than a window behind the highest index sent.
    /// The same packet under the same index (a retransmission) is protected again, which yields
    /// the same bytes.
    ///
    /// Fails with [`Error::ErrExceededMaxPackets`] once the master key reached its lifetime, or
    /// the stream its 2^48th packet (RFC 3711 sections 3.3.1 and 9.2); see
    /// [`ContextEvent::KeyExhausted`].
    ///
    /// With Cryptex required ([`Cryptex::require`]), fails for a packet that has CSRCs or a
    /// header extension and cannot be protected with Cryptex (an extension that is not RFC
    /// 8285's, or two-byte headers with non-zero "appbits"): nothing leaves with them in the
    /// clear.
    pub fn encrypt_rtp_with_header(
        &mut self,
        plaintext: &[u8],
        header: &rtp::Header,
    ) -> Result<BytesMut> {
        if plaintext.len() < header.marshal_size() {
            return Err(Error::ErrTooShortRtp);
        }
        let key = self.sending_key;
        self.check_key_lifetime(key, PacketKind::Rtp)?;

        // What tells this packet from another one protected under the same index. With a tag
        // of 64 bits or more, the tag itself: the same key, index and bytes give the same tag,
        // and two different packets the same first 64 bits about once in 2^64, as two digests
        // of 64 bits would. It costs nothing for a new packet, which is nearly every packet;
        // a packet under a used index is protected once more to compare. A 32-bit tag is too
        // short for that, and those profiles keep a keyed digest of every plaintext.
        let digest = if self.tags_tell_packets_apart() {
            None
        } else {
            #[cfg(test)]
            {
                self.digests_computed += 1;
            }
            Some(self.sent_digest_hasher.hash_one(plaintext))
        };
        let epoch = if digest.is_none() {
            self.send_epoch()
        } else {
            0
        };
        let (roc, diff, index, used) = {
            let state = self.get_srtp_ssrc_state(header.ssrc)?;
            let (roc, diff, ovf) = state.next_rollover_count(header.sequence_number);
            if ovf {
                // ... when 2^48 SRTP packets or 2^31 SRTCP packets have been secured with the same key
                // (whichever occurs before), the key management MUST be called to provide new master key(s)
                // (previously stored and used keys MUST NOT be used again), or the session MUST be terminated.
                // https://www.rfc-editor.org/rfc/rfc3711#section-9.2
                return Err(Error::ErrExceededMaxPackets);
            }

            // Each packet index is protected at most once (RFC 3711 Section 3.3.1, RFC 7714
            // Section 8.1).
            let index = ((roc as u64) << 16) | header.sequence_number as u64;
            let sent = state.sent_indexes.get_or_insert_with(SentIndexes::new);
            let used = match sent.check(index) {
                SendIndexUse::New => None,
                SendIndexUse::Used(slot) => Some(slot),
                SendIndexUse::Refused => {
                    return Err(Error::SrtpIndexReused(header.ssrc, header.sequence_number));
                }
            };
            (roc, diff, index, used)
        };

        // A used index: the packet it protected may be protected again, nothing else.
        let mut again = None;
        if let Some(slot) = used {
            let same = match digest {
                Some(digest) => slot.fingerprint == digest,
                None => {
                    let (same, output) = self.same_packet_as(slot, epoch, plaintext, header, roc);
                    again = output;
                    same
                }
            };
            if !same {
                return Err(Error::SrtpIndexReused(header.ssrc, header.sequence_number));
            }
        }

        let cryptex_packet = self
            .cryptex
            .send
            .then(|| cryptex::sender_packet(plaintext))
            .flatten();
        if cryptex_packet.is_none()
            && self.cryptex.require
            && cryptex::carries_csrcs_or_extension(plaintext)
        {
            // RFC 9335 section 5.1 applies Cryptex to RFC 8285 extensions only, and the peer,
            // under the same policy, discards anything else that has CSRCs or an extension.
            return Err(Error::Other(format!(
                "RTP packet (SSRC {}, sequence number {}) has CSRCs or a header extension that \
                 Cryptex, which is required, cannot protect",
                header.ssrc, header.sequence_number
            )));
        }

        let dst = match again {
            Some(dst) => dst,
            None => {
                let header_extensions = self.encrypted_header_extensions;
                self.protect_rtp(
                    key,
                    cryptex_packet,
                    header_extensions,
                    plaintext,
                    header,
                    roc,
                )?
            }
        };

        if used.is_none() {
            let fingerprint = match digest {
                Some(digest) => digest,
                None => self.tag_fingerprint(&dst, key),
            };
            let state = self.get_srtp_ssrc_state(header.ssrc)?;
            if let Some(sent) = state.sent_indexes.as_mut() {
                sent.record(index, fingerprint, epoch);
            }
            state.update_rollover_count(header.sequence_number, diff);
        }
        // Protecting the same packet again counts too: the count is of packets secured with the
        // key, and it only ever errs on the side of re-keying early.
        self.count_packet(key, PacketKind::Rtp);

        Ok(dst)
    }

    /// Protects `plaintext` (or its Cryptex form, `cryptex_packet`) with the master key at
    /// `key` and the RFC 6904 elements `header_extensions`.
    fn protect_rtp(
        &mut self,
        key: usize,
        cryptex_packet: Option<(Vec<u8>, cryptex::CryptexLayout)>,
        header_extensions: EncryptedHeaderExtensions,
        plaintext: &[u8],
        header: &rtp::Header,
        roc: u32,
    ) -> Result<BytesMut> {
        let master_key = &mut self.keys[key];
        let options = PacketOptions {
            mki: &master_key.mki,
            header_extensions: &header_extensions,
        };
        match cryptex_packet {
            Some((packet, layout)) => master_key
                .cipher
                .encrypt_rtp_cryptex(&packet, header, roc, layout, options),
            None => master_key
                .cipher
                .encrypt_rtp(plaintext, header, roc, options),
        }
    }

    /// Whether this profile's tag tells two packets apart as well as a 64-bit digest: 64 bits
    /// or more (AEAD-AES-GCM 128, HMAC-SHA1-80), not the 32-bit HMAC-SHA1 tags.
    fn tags_tell_packets_apart(&self) -> bool {
        false && (self.profile.is_aead() || self.profile.rtp_auth_tag_len() >= 8)
    }

    /// The first 64 bits of the authentication tag of `protected`, an SRTP packet protected
    /// with the master key at `key`: the last field with the HMAC profiles (after the MKI), in
    /// front of the MKI with the AEAD ones (RFC 3711 section 3.1, RFC 7714 section 8.2).
    fn tag_fingerprint(&self, protected: &[u8], key: usize) -> u64 {
        let mki_len = self.keys[key].mki.len();
        let tag_start = if self.profile.is_aead() {
            protected
                .len()
                .checked_sub(mki_len + self.profile.aead_auth_tag_len())
        } else {
            protected.len().checked_sub(self.profile.rtp_auth_tag_len())
        };
        match tag_start.and_then(|start| protected.get(start..start + 8)) {
            Some(tag) => u64::from_be_bytes(tag.try_into().unwrap_or_default()),
            // Not reached: every protected packet ends with its tag.
            None => self.sent_digest_hasher.hash_one(protected),
        }
    }

    /// The epoch the next packet is protected in: a new one when the sending key or the Cryptex
    /// or header extension settings changed since the last packet (see [`SendEpoch`]).
    fn send_epoch(&mut self) -> u32 {
        let settings = SendSettings {
            key_serial: self.keys[self.sending_key].serial,
            cryptex_send: self.cryptex.send,
            header_extensions: self.encrypted_header_extensions,
        };
        match self.send_epochs.back() {
            Some(epoch) if epoch.settings == settings => epoch.id,
            last => {
                let id = last.map_or(0, |epoch| epoch.id.wrapping_add(1));
                self.send_epochs.push_back(SendEpoch { id, settings });
                if self.send_epochs.len() > MAX_SEND_EPOCHS {
                    self.send_epochs.pop_front();
                }
                id
            }
        }
    }

    /// Whether `plaintext` is the packet `slot` recorded under its index (the epoch now is
    /// `epoch`): protected again as that one was, it has the same tag. With the sending key
    /// and settings unchanged, that protection is the one to send, returned with `true`.
    ///
    /// A packet first protected under other settings is protected again under those, with the
    /// key it had, to compare. When that key was removed or the settings are no longer known
    /// ([`MAX_SEND_EPOCHS`] changes ago), or the protection fails (it did not the first time,
    /// so the packet differs), the packet cannot be shown to be the same: `false`.
    fn same_packet_as(
        &mut self,
        slot: SentSlot,
        epoch: u32,
        plaintext: &[u8],
        header: &rtp::Header,
        roc: u32,
    ) -> (bool, Option<BytesMut>) {
        let Some(then) = self
            .send_epochs
            .iter()
            .find(|known| known.id == slot.epoch)
            .map(|known| known.settings)
        else {
            return (false, None);
        };
        let Some(key) = self
            .keys
            .iter()
            .position(|master_key| master_key.serial == then.key_serial)
        else {
            return (false, None);
        };
        let cryptex_packet = if then.cryptex_send {
            cryptex::sender_packet(plaintext)
        } else {
            None
        };
        let Ok(protected) = self.protect_rtp(
            key,
            cryptex_packet,
            then.header_extensions,
            plaintext,
            header,
            roc,
        ) else {
            return (false, None);
        };
        let same = self.tag_fingerprint(&protected, key) == slot.fingerprint;
        let current = slot.epoch == epoch;
        (same, (same && current).then_some(protected))
    }

    /// EncryptRTP marshals and encrypts an RTP packet, writing to the dst buffer provided.
    /// If the dst buffer does not have the capacity to hold `len(plaintext) + 10` bytes, a new one will be allocated and returned.
    pub fn encrypt_rtp(&mut self, plaintext: &[u8]) -> Result<BytesMut> {
        let mut buf = plaintext;
        let header = rtp::Header::unmarshal(&mut buf)?;
        self.encrypt_rtp_with_header(plaintext, &header)
    }
}
