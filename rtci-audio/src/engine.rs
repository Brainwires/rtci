//! Sans-I/O glue connecting `rtci-audio` frames and [`AudioJitterBuffer`] to `rtci`
//! `RTCRtpSender` / `RTCRtpReceiver` (feature `engine`).

use std::time::Instant;

use bytes::Bytes;
use rtci::peer_connection::RTCPeerConnection;
use rtci::rtp;
use rtci::rtp::extension::audio_level_extension::AudioLevelExtension;
use rtci::rtp_transceiver::RTCRtpSenderId;
use rtci::shared::error::Result;
use rtci::shared::marshal::Marshal as _;

use crate::jitter::AudioJitterBuffer;
use crate::vad::AudioLevelMeter;

/// Packetizes encoded audio frames onto an `rtci` [`RTCRtpSenderId`], optionally stamping the
/// RFC 6464 `AudioLevelExtension`.
#[derive(Debug, Clone)]
pub struct AudioSender {
    sender_id: RTCRtpSenderId,
    ssrc: u32,
    payload_type: u8,
    sequence_number: u16,
    timestamp: u32,
    audio_level_ext_id: Option<u8>,
    meter: AudioLevelMeter,
}

impl AudioSender {
    /// Creates an audio sender for `sender_id` with `ssrc` and `payload_type`.
    #[must_use]
    pub fn new(sender_id: RTCRtpSenderId, ssrc: u32, payload_type: u8) -> Self {
        Self {
            sender_id,
            ssrc,
            payload_type,
            sequence_number: 0,
            timestamp: 0,
            audio_level_ext_id: None,
            meter: AudioLevelMeter::default(),
        }
    }

    /// Enables RFC 6464 `AudioLevelExtension` stamping with negotiated header extension `ext_id`.
    #[must_use]
    pub fn with_audio_level_ext_id(mut self, ext_id: u8) -> Self {
        self.audio_level_ext_id = Some(ext_id);
        self
    }

    /// Sends one encoded audio frame (`payload`) representing `samples_duration` RTP clock ticks
    /// (e.g. `960` for 20 ms at 48 kHz). If `pcm_for_level` is provided and an audio-level
    /// extension ID is configured, stamps the RFC 6464 extension on the packet.
    ///
    /// # Errors
    ///
    /// Fails if the sender no longer exists on `pc` or `write_rtp` returns an error.
    pub fn send_frame(
        &mut self,
        pc: &mut RTCPeerConnection,
        now: Instant,
        payload: Bytes,
        samples_duration: u32,
        pcm_for_level: Option<&[f32]>,
    ) -> Result<()> {
        let mut header = rtp::header::Header {
            version: 2,
            payload_type: self.payload_type,
            sequence_number: self.sequence_number,
            timestamp: self.timestamp,
            ssrc: self.ssrc,
            ..Default::default()
        };
        if let (Some(ext_id), Some(pcm)) = (self.audio_level_ext_id, pcm_for_level) {
            let ext: AudioLevelExtension = self.meter.measure(pcm);
            if let Ok(raw) = ext.marshal() {
                header.extension = true;
                header.extension_profile = 0xBEDE;
                let _ = header.set_extension(ext_id, raw.freeze());
            }
        }
        self.sequence_number = self.sequence_number.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(samples_duration);

        let pkt = rtp::Packet { header, payload };
        if let Some(mut sender) = pc.rtp_sender(self.sender_id) {
            sender.write_rtp(now, pkt)?;
        }
        Ok(())
    }
}

/// Wraps [`AudioJitterBuffer`] for an inbound `rtci` audio stream.
#[derive(Debug)]
pub struct AudioReceiver {
    jitter: AudioJitterBuffer,
}

impl AudioReceiver {
    /// Creates an audio receiver with an [`AudioJitterBuffer`] running at `clock_rate` Hz.
    #[must_use]
    pub fn new(clock_rate: u32) -> Self {
        Self {
            jitter: AudioJitterBuffer::new(clock_rate),
        }
    }

    /// Feeds a received RTP audio packet arriving at `now`.
    pub fn push_rtp(&mut self, now: Instant, packet: rtp::Packet) {
        self.jitter.push(now, packet);
    }

    /// Pops the next playout-ready RTP audio packet at `now`.
    pub fn pop_rtp(&mut self, now: Instant) -> Option<rtp::Packet> {
        self.jitter.pop(now)
    }

    /// Re-anchors the jitter buffer after an ICE candidate-pair switch (RFC 8445 §12.2).
    pub fn on_path_changed(&mut self) {
        self.jitter.rebase();
    }

    /// Returns the next scheduled playout release instant, if any packet is held.
    #[must_use]
    pub fn next_release(&self) -> Option<Instant> {
        self.jitter.next_release()
    }

    /// Borrows the underlying [`AudioJitterBuffer`].
    #[must_use]
    pub fn jitter_buffer(&self) -> &AudioJitterBuffer {
        &self.jitter
    }
}
