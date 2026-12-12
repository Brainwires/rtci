//! Opus for calls: 48 kHz mono, 20 ms frames, through `opus-rs` (pure Rust).

use crate::{FRAME_20MS, MediaError, SAMPLE_RATE};

/// The longest Opus frame (120 ms at 48 kHz): the decoder's output never exceeds it.
const MAX_FRAME: usize = 5760;

/// The rate the encoder codes at when the peer states no limit, in bit/s (`opus-rs`'s
/// default, which `parolnet_app::AUDIO_SHARE_BPS` budgets for).
pub const DEFAULT_BITRATE: u32 = 64_000;

/// What the peer's description asks of the Opus we send it: the receiver's parameters of its
/// `a=fmtp` line for Opus (RFC 7587 section 6.1). We send mono whatever `stereo` says, which
/// RFC 7587 section 7.1 allows, so only the two limits matter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpusSendLimits {
    /// `maxaveragebitrate`, in bit/s: the average rate is never above it (RFC 7587 section
    /// 7.1, "MUST NOT"). A value outside 6000 to 510000 is ignored (section 6.1).
    pub max_average_bitrate: Option<u32>,
    /// `maxplaybackrate`, in Hz: no audio bandwidth above what the receiver plays (RFC 7587
    /// section 7.1, "MUST NOT").
    pub max_playback_rate: Option<u32>,
}

impl OpusSendLimits {
    /// The limits of an Opus format's parameters (the part of `a=fmtp:<pt>` after the payload
    /// type, such as `minptime=10;useinbandfec=1`). Unknown and malformed parameters are
    /// ignored; names are case-insensitive (RFC 8866 section 6.15 leaves them to the format,
    /// and RFC 7587 section 6.1's are lower case).
    pub fn from_fmtp(fmtp: &str) -> Self {
        let mut limits = Self::default();
        for parameter in fmtp.split(';') {
            let Some((name, value)) = parameter.split_once('=') else {
                continue;
            };
            let Ok(value) = value.trim().parse::<u32>() else {
                continue;
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "maxaveragebitrate" if (6_000..=510_000).contains(&value) => {
                    limits.max_average_bitrate = Some(value)
                }
                "maxplaybackrate" if value > 0 => limits.max_playback_rate = Some(value),
                _ => {}
            }
        }
        limits
    }

    /// The rate to code at: [`DEFAULT_BITRATE`], or less when the peer says so.
    pub fn bitrate(&self) -> u32 {
        self.max_average_bitrate
            .map_or(DEFAULT_BITRATE, |max| max.min(DEFAULT_BITRATE))
    }

    /// The widest audio bandwidth the receiver plays (libopus's mapping of a playback rate,
    /// as libwebrtc's `GetMaxPlaybackRate` uses it): narrowband up to 8 kHz, mediumband up to
    /// 12, wideband up to 16, super-wideband up to 24, fullband above.
    fn max_bandwidth(&self) -> opus_rs::Bandwidth {
        match self.max_playback_rate {
            Some(..=8_000) => opus_rs::Bandwidth::Narrowband,
            Some(..=12_000) => opus_rs::Bandwidth::Mediumband,
            Some(..=16_000) => opus_rs::Bandwidth::Wideband,
            Some(..=24_000) => opus_rs::Bandwidth::Superwideband,
            _ => opus_rs::Bandwidth::Fullband,
        }
    }
}

/// Inspects an RFC 6716 Opus packet header and first frame's SILK/Hybrid header to determine
/// whether the packet carries in-band Forward Error Correction (LBRR) data.
///
/// Matches WebRTC's `WebRtcOpus_PacketHasFec`: CELT-only packets (TOC configs 16..=31) and
/// empty or 1-byte ToC-only DTX packets never carry in-band FEC.
#[must_use]
pub fn opus_packet_has_fec(packet: &[u8]) -> bool {
    if packet.len() <= 1 {
        return false;
    }
    let toc = packet[0];
    let config = toc >> 3;
    // RFC 6716 §3.1: configs 0..=11 are SILK-only, 12..=15 are Hybrid, 16..=31 are CELT-only.
    if config >= 16 {
        return false;
    }
    let stereo = ((toc >> 2) & 1) != 0;
    let code = toc & 3;

    // Locate the first Opus frame's payload slice after TOC and framing bytes (RFC 6716 §3.2).
    let frame_offset = match code {
        0 | 1 => 1usize,
        2 => {
            if packet.len() < 3 {
                return false;
            }
            if packet[1] < 252 { 2 } else { 3 }
        }
        3 => {
            if packet.len() < 3 {
                return false;
            }
            let frame_count_byte = packet[1];
            let vbr = (frame_count_byte & 0x80) != 0;
            let padding = (frame_count_byte & 0x40) != 0;
            let num_frames = (frame_count_byte & 0x3F) as usize;
            if num_frames == 0 {
                return false;
            }
            let mut idx = 2usize;
            if padding {
                loop {
                    if idx >= packet.len() {
                        return false;
                    }
                    let pad = packet[idx];
                    idx += 1;
                    if pad != 255 {
                        break;
                    }
                }
            }
            if vbr {
                for _ in 0..num_frames.saturating_sub(1) {
                    if idx >= packet.len() {
                        return false;
                    }
                    let b = packet[idx];
                    idx += 1;
                    if b >= 252 {
                        idx += 1;
                    }
                }
            }
            idx
        }
        _ => return false,
    };

    if frame_offset >= packet.len() {
        return false;
    }

    // Number of 20 ms SILK frames inside each Opus frame for SILK/Hybrid configs.
    // Configs 0..=11: mod 4 -> 0: 10ms (1), 1: 20ms (1), 2: 40ms (2), 3: 60ms (3).
    // Configs 12..=15 (Hybrid): always 10ms or 20ms (1 SILK frame).
    let silk_frames: usize = if config < 12 {
        match config % 4 {
            0 | 1 => 1,
            2 => 2,
            _ => 3,
        }
    } else {
        1
    };

    // RFC 6716 §4.2.1: Each channel begins with `silk_frames` VAD bits followed by 1 LBRR bit,
    // packed MSB-first into the range-coded first bytes of the frame payload.
    let b0 = u16::from(packet[frame_offset]);
    let b1 = packet
        .get(frame_offset + 1)
        .copied()
        .map_or(0u16, u16::from);
    let bits = (b0 << 8) | b1;

    // Channel 0 LBRR bit is at MSB index `silk_frames` (0-based from bit 15).
    let ch0_lbrr = ((bits >> (15 - silk_frames)) & 1) != 0;
    if ch0_lbrr {
        return true;
    }
    if stereo {
        // Channel 1 LBRR bit follows channel 0's (silk_frames + 1) bits + channel 1's silk_frames VAD bits.
        let ch1_bit = 2 * silk_frames + 1;
        if ch1_bit < 16 && ((bits >> (15 - ch1_bit)) & 1) != 0 {
            return true;
        }
    }
    false
}

/// An Opus encoder for voice: one packet per 20 ms frame.
pub struct OpusEncoder {
    inner: opus_rs::OpusEncoder,
    packet: Vec<u8>,
}

impl OpusEncoder {
    /// A VoIP-tuned encoder at 48 kHz mono.
    pub fn new() -> Result<Self, MediaError> {
        let inner = opus_rs::OpusEncoder::new(SAMPLE_RATE as i32, 1, opus_rs::Application::Voip)
            .map_err(|e| MediaError::Codec(format!("Opus encoder: {e}")))?;
        Ok(Self {
            inner,
            packet: vec![0; 1500],
        })
    }

    /// Code within what the peer's description asks ([`OpusSendLimits::from_fmtp`] of its
    /// Opus parameters): applied from the next frame on, and again whenever a renegotiation
    /// changes them.
    pub fn apply_limits(&mut self, limits: OpusSendLimits) {
        self.inner.bitrate_bps = limits.bitrate() as i32;
        self.inner.set_max_bandwidth(limits.max_bandwidth());
    }

    /// Enables or disables Opus in-band Forward Error Correction (LBRR, RFC 6716 §2.1.7).
    ///
    /// When enabled and [`Self::packet_loss_perc`] is currently `0`, initializes the expected
    /// packet-loss hint to `10%` so the encoder immediately emits LBRR redundancy frames; call
    /// [`Self::set_packet_loss_perc`] to tune the loss hint explicitly.
    pub fn set_inband_fec(&mut self, enabled: bool) {
        self.inner.use_inband_fec = enabled;
        if enabled && self.inner.packet_loss_perc == 0 {
            self.inner.packet_loss_perc = 10;
        }
    }

    /// Returns whether in-band FEC (LBRR) is enabled on this encoder.
    #[must_use]
    pub fn inband_fec(&self) -> bool {
        self.inner.use_inband_fec
    }

    /// Sets the encoder's expected packet loss percentage (`0..=100`), used to decide whether
    /// and at what rate to embed in-band FEC (LBRR) frames.
    pub fn set_packet_loss_perc(&mut self, percent: u8) {
        self.inner.packet_loss_perc = i32::from(percent.min(100));
    }

    /// Returns the encoder's configured expected packet loss percentage (`0..=100`).
    #[must_use]
    pub fn packet_loss_perc(&self) -> u8 {
        self.inner.packet_loss_perc.clamp(0, 100) as u8
    }

    /// Enables or disables Opus Discontinuous Transmission (DTX, `OPUS_SET_DTX`).
    ///
    /// When enabled, periods of silence produce 1-byte ToC-only packets with periodic comfort
    /// noise refreshes.
    pub fn set_dtx(&mut self, enabled: bool) {
        self.inner.set_dtx(enabled);
    }

    /// Returns whether DTX is enabled (`OPUS_GET_DTX`).
    #[must_use]
    pub fn dtx(&self) -> bool {
        self.inner.dtx()
    }

    /// Returns whether the encoder is currently in DTX (`OPUS_GET_IN_DTX`), meaning the most
    /// recent encoded packet was (or would be) a 1-byte ToC-only silence packet.
    #[must_use]
    pub fn in_dtx(&self) -> bool {
        self.inner.in_dtx()
    }

    /// Encode one 20 ms frame ([`FRAME_20MS`] samples). The packet is valid until the next
    /// call.
    pub fn encode(&mut self, frame: &[f32]) -> Result<&[u8], MediaError> {
        if frame.len() != FRAME_20MS {
            return Err(MediaError::Format(format!(
                "Opus takes {FRAME_20MS} samples, got {}",
                frame.len()
            )));
        }
        let n = self
            .inner
            .encode(frame, FRAME_20MS, &mut self.packet)
            .map_err(|e| MediaError::Codec(format!("Opus encode: {e}")))?;
        Ok(&self.packet[..n])
    }
}

/// An Opus decoder: packets of any frame length to 48 kHz mono.
pub struct OpusDecoder {
    inner: opus_rs::OpusDecoder,
    pcm: Vec<f32>,
}

impl OpusDecoder {
    /// Creates a mono 48 kHz Opus decoder.
    pub fn new() -> Result<Self, MediaError> {
        let inner = opus_rs::OpusDecoder::new(SAMPLE_RATE as i32, 1)
            .map_err(|e| MediaError::Codec(format!("Opus decoder: {e}")))?;
        Ok(Self {
            inner,
            pcm: vec![0.0; MAX_FRAME],
        })
    }

    /// Decode one packet. The samples are valid until the next call.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[f32], MediaError> {
        let n = self
            .inner
            .decode(packet, MAX_FRAME, &mut self.pcm)
            .map_err(|e| MediaError::Codec(format!("Opus decode: {e}")))?;
        Ok(&self.pcm[..n.min(MAX_FRAME)])
    }

    /// Generates `frame_samples` of Packet Loss Concealment (PLC) audio in `f32` PCM
    /// (`-1.0..=1.0`).
    ///
    /// `frame_samples` must be a valid Opus frame duration (a multiple of 2.5 ms = 120 samples
    /// at 48 kHz, up to 120 ms = 5760 samples).
    pub fn decode_plc_f32(&mut self, frame_samples: usize) -> Result<&[f32], MediaError> {
        if frame_samples == 0 || frame_samples > MAX_FRAME {
            return Err(MediaError::Format(format!(
                "Opus PLC frame_samples must be in 1..={MAX_FRAME}, got {frame_samples}"
            )));
        }
        let n = self
            .inner
            .decode(&[], frame_samples, &mut self.pcm)
            .map_err(|e| MediaError::Codec(format!("Opus PLC decode: {e}")))?;
        Ok(&self.pcm[..n.min(MAX_FRAME)])
    }

    /// Generates `frame_samples` of Packet Loss Concealment (PLC) audio as signed 16-bit PCM.
    pub fn decode_plc(&mut self, frame_samples: usize) -> Result<Vec<i16>, MediaError> {
        let samples = self.decode_plc_f32(frame_samples)?;
        Ok(samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect())
    }

    /// Recovers a lost frame of `frame_samples` using the in-band FEC (LBRR) carried in
    /// `next_packet`, returning `f32` PCM (`-1.0..=1.0`).
    ///
    /// `next_packet` itself is not consumed and should still be passed to [`Self::decode`]
    /// for its own playout slot.
    pub fn decode_fec_f32(
        &mut self,
        next_packet: &[u8],
        frame_samples: usize,
    ) -> Result<&[f32], MediaError> {
        if frame_samples == 0 || frame_samples > MAX_FRAME {
            return Err(MediaError::Format(format!(
                "Opus FEC frame_samples must be in 1..={MAX_FRAME}, got {frame_samples}"
            )));
        }
        let n = self
            .inner
            .decode_fec(next_packet, frame_samples, &mut self.pcm)
            .map_err(|e| MediaError::Codec(format!("Opus FEC decode: {e}")))?;
        Ok(&self.pcm[..n.min(MAX_FRAME)])
    }

    /// Recovers a lost frame of `frame_samples` using the in-band FEC (LBRR) carried in
    /// `next_packet`, returning signed 16-bit PCM.
    ///
    /// `next_packet` itself is not consumed and should still be passed to [`Self::decode`]
    /// for its own playout slot.
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        frame_samples: usize,
    ) -> Result<Vec<i16>, MediaError> {
        let samples = self.decode_fec_f32(next_packet, frame_samples)?;
        Ok(samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Tone;

    #[test]
    fn a_tone_survives_the_round_trip() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.3);
        let mut decoded = Vec::new();
        let mut frame = Vec::new();
        for _ in 0..50 {
            frame.clear();
            tone.generate(FRAME_20MS, &mut frame);
            let packet = enc.encode(&frame).unwrap().to_vec();
            assert!(!packet.is_empty() && packet.len() < 400);
            decoded.extend_from_slice(dec.decode(&packet).unwrap());
        }
        assert_eq!(decoded.len(), 50 * FRAME_20MS);
        // The second half (past the codec's start-up) carries the tone's power (0.3^2 / 2).
        let tail = &decoded[decoded.len() / 2..];
        let power = tail.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / tail.len() as f64;
        assert!((0.02..=0.07).contains(&power), "{power}");
    }

    #[test]
    fn the_limits_are_read_from_the_peers_parameters() {
        assert_eq!(
            OpusSendLimits::from_fmtp("minptime=10;useinbandfec=1"),
            OpusSendLimits::default()
        );
        assert_eq!(
            OpusSendLimits::from_fmtp("minptime=10; maxaveragebitrate=20000;MaxPlaybackRate=16000"),
            OpusSendLimits {
                max_average_bitrate: Some(20_000),
                max_playback_rate: Some(16_000),
            }
        );
        // RFC 7587 section 6.1: a maxaveragebitrate outside 6000 to 510000 is ignored.
        for out_of_range in ["maxaveragebitrate=5999", "maxaveragebitrate=510001"] {
            assert_eq!(
                OpusSendLimits::from_fmtp(out_of_range).max_average_bitrate,
                None
            );
        }
        assert_eq!(
            OpusSendLimits::from_fmtp("maxaveragebitrate=6000").max_average_bitrate,
            Some(6_000)
        );
        // Malformed values are ignored, not an error.
        assert_eq!(
            OpusSendLimits::from_fmtp("maxaveragebitrate=lots;maxplaybackrate=;=;x"),
            OpusSendLimits::default()
        );
        // The rate is the peer's limit, never more than the default.
        assert_eq!(OpusSendLimits::default().bitrate(), DEFAULT_BITRATE);
        assert_eq!(
            OpusSendLimits::from_fmtp("maxaveragebitrate=510000").bitrate(),
            DEFAULT_BITRATE
        );
        assert_eq!(
            OpusSendLimits::from_fmtp("maxaveragebitrate=16000").bitrate(),
            16_000
        );
    }

    /// The average rate of what is sent, in bit/s, over the second half of `frames` 20 ms
    /// frames of a tone (past the codec's start-up).
    fn average_rate(enc: &mut OpusEncoder, frames: usize) -> f64 {
        let mut tone = Tone::new(SAMPLE_RATE, 440.0, 0.3);
        let mut frame = Vec::new();
        let mut bytes = 0usize;
        for i in 0..frames {
            frame.clear();
            tone.generate(FRAME_20MS, &mut frame);
            let n = enc.encode(&frame).unwrap().len();
            if i >= frames / 2 {
                bytes += n;
            }
        }
        (bytes * 8) as f64 / ((frames - frames / 2) as f64 * 0.02)
    }

    /// RFC 7587 section 7.1: the sender "MUST NOT exceed the receiver's maxaveragebitrate"
    /// and "MUST NOT use an audio bandwidth higher than necessary" for its maxplaybackrate.
    #[test]
    fn the_encoder_keeps_within_the_peers_limits() {
        let mut capped = OpusEncoder::new().unwrap();
        capped.apply_limits(OpusSendLimits::from_fmtp("maxaveragebitrate=12000"));
        let rate = average_rate(&mut capped, 100);
        assert!(
            rate <= 12_000.0 * 1.1,
            "{rate} bit/s against a limit of 12000"
        );

        let mut narrow = OpusEncoder::new().unwrap();
        narrow.apply_limits(OpusSendLimits::from_fmtp("maxplaybackrate=8000"));
        let _ = average_rate(&mut narrow, 20);
        assert_eq!(narrow.inner.bandwidth(), opus_rs::Bandwidth::Narrowband);
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        let mut enc = OpusEncoder::new().unwrap();
        assert!(enc.encode(&[0.0; 100]).is_err());
        let mut dec = OpusDecoder::new().unwrap();
        // Garbage either decodes to something or fails; it must not panic.
        let _ = dec.decode(&[0xff, 0xff, 0xff]);
        let _ = dec.decode(&[]);
        assert!(dec.decode_plc(0).is_err());
        assert!(dec.decode_fec(&[], 0).is_err());
    }

    #[test]
    fn inband_fec_and_plc_recover_lost_frames() {
        let mut enc = OpusEncoder::new().unwrap();
        enc.set_inband_fec(true);
        enc.set_packet_loss_perc(15);
        assert!(enc.inband_fec());
        assert_eq!(enc.packet_loss_perc(), 15);

        let mut dec = OpusDecoder::new().unwrap();
        let mut tone = Tone::new(SAMPLE_RATE, 300.0, 0.35);
        let mut frame = Vec::new();
        let mut packets = Vec::new();
        for _ in 0..30 {
            frame.clear();
            tone.generate(FRAME_20MS, &mut frame);
            packets.push(enc.encode(&frame).unwrap().to_vec());
        }

        // After SILK/LBRR warmup, packets must carry in-band FEC.
        let fec_count = packets
            .iter()
            .skip(5)
            .filter(|p| opus_packet_has_fec(p))
            .count();
        assert!(
            fec_count >= 15,
            "expected in-band FEC on encoded VoIP packets, got {fec_count}/25"
        );

        // Decode up to packet 15, drop packet 16, recover 16 using packet 17's FEC, then decode 17.
        for pkt in &packets[..16] {
            let pcm = dec.decode(pkt).unwrap();
            assert_eq!(pcm.len(), FRAME_20MS);
        }
        let fec_i16 = dec.decode_fec(&packets[17], FRAME_20MS).unwrap();
        assert_eq!(fec_i16.len(), FRAME_20MS);
        let fec_energy: f64 = fec_i16
            .iter()
            .map(|&s| (f64::from(s) / 32_768.0).powi(2))
            .sum::<f64>()
            / fec_i16.len() as f64;
        assert!(
            fec_energy > 0.01,
            "expected non-silent FEC recovery, got energy {fec_energy}"
        );
        let next_pcm = dec.decode(&packets[17]).unwrap();
        assert_eq!(next_pcm.len(), FRAME_20MS);

        // PLC also generates valid non-empty concealed audio.
        let plc_i16 = dec.decode_plc(FRAME_20MS).unwrap();
        assert_eq!(plc_i16.len(), FRAME_20MS);
    }

    #[test]
    fn dtx_enters_inactive_mode_on_silence() {
        let mut enc = OpusEncoder::new().unwrap();
        enc.set_dtx(true);
        assert!(enc.dtx());

        let mut tone = Tone::new(SAMPLE_RATE, 300.0, 0.3);
        let mut frame = Vec::new();
        // Start with active speech, then feed digital silence so DTX engages.
        for _ in 0..10 {
            frame.clear();
            tone.generate(FRAME_20MS, &mut frame);
            let _ = enc.encode(&frame).unwrap();
        }
        let silence = vec![0.0f32; FRAME_20MS];
        let mut saw_dtx = false;
        let mut saw_one_byte_toc = false;
        for _ in 0..40 {
            let pkt_len = enc.encode(&silence).unwrap().len();
            if enc.in_dtx() {
                saw_dtx = true;
            }
            if pkt_len == 1 {
                saw_one_byte_toc = true;
            }
        }
        assert!(saw_dtx, "expected encoder to enter DTX during silence");
        assert!(
            saw_one_byte_toc,
            "expected 1-byte ToC-only DTX packets during silence"
        );
    }
}
