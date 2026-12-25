//! ITU-T G.722 wideband (7 kHz audio bandwidth, 16 kHz PCM, 64 kbps) SB-ADPCM audio codec.
//!
//! Pure-Rust implementation of the ITU-T G.722 64 kbps (Mode 1) Sub-Band Adaptive Differential
//! Pulse Code Modulation codec:
//! - 24-tap symmetric Quadrature Mirror Filter (QMF) analysis/synthesis filter bank splitting
//!   16 kHz PCM into 0–4 kHz lower and 4–8 kHz upper 8 kHz sub-bands.
//! - Lower sub-band 6-bit embedded ADPCM quantizer (with 4-bit core feedback for bit-exact
//!   predictor lock) and 2-pole / 6-zero adaptive predictor.
//! - Upper sub-band 2-bit ADPCM quantizer and 2-pole / 6-zero adaptive predictor.
//!
//! # RFC 3551 RTP Clock Rate Quirk
//!
//! Although G.722 samples audio at **16,000 Hz** ([`G722_SAMPLE_RATE`]), [RFC 3551 §4.5.2]
//! mandates an **8,000 Hz** RTP timestamp clock rate ([`G722_RTP_CLOCK_RATE`]) for historical
//! compatibility with RFC 1890 (`a=rtpmap:9 G722/8000`). A 20 ms frame therefore contains
//! **320 PCM16 samples**, encodes to **160 bytes** (1 byte per 2 PCM samples), and advances
//! the RTP timestamp by **160** ticks — NOT 320. Use [`rtp_timestamp_increment`] when
//! packetizing G.722 into RTP.
//!
//! [RFC 3551 §4.5.2]: https://datatracker.ietf.org/doc/html/rfc3551#section-4.5.2

/// Static RTP payload type for ITU-T G.722 (RFC 3551 Table 4).
pub const G722_PAYLOAD_TYPE: u8 = 9;
/// True PCM audio sample rate in Hz (16 kHz wideband).
pub const G722_SAMPLE_RATE: u32 = 16_000;
/// Historical RFC 3551 §4.5.2 RTP timestamp clock rate in Hz (`a=rtpmap:9 G722/8000`).
pub const G722_RTP_CLOCK_RATE: u32 = 8_000;
/// PCM samples per 20 ms wideband frame at 16 kHz.
pub const G722_FRAME_20MS_SAMPLES: usize = 320;
/// Encoded G.722 bytes per 20 ms frame at 64 kbps.
pub const G722_FRAME_20MS_BYTES: usize = 160;

/// Returns the RFC 3551 §4.5.2 RTP timestamp increment for `pcm_samples` 16 kHz samples
/// (half the PCM sample count, matching the 8 kHz RTP clock quirk).
#[must_use]
pub const fn rtp_timestamp_increment(pcm_samples: usize) -> u32 {
    (pcm_samples / 2) as u32
}

/// 12 even-index coefficients of the ITU-T G.722 Table 11 24-tap symmetric QMF filter.
/// Odd-index coefficients are the exact reverse (`QMF_COEFFS[11 - i]`).
const QMF_COEFFS: [i32; 12] = [3, -11, 12, 32, -210, 951, 3876, -805, 362, -156, 53, -11];

/// Inverse log-base-2 table `2048 * 2^(k/32)` (ITU-T G.722 Table 7).
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834,
    2896, 2960, 3025, 3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];

/// Lower sub-band 6-bit quantizer positive decision thresholds (ITU-T G.722 Table 5).
const Q6: [i32; 30] = [
    0, 35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940,
    1023, 1121, 1219, 1339, 1458, 1612, 1765, 1980, 2195, 2557, 2919,
];

/// Lower sub-band 4-bit core inverse quantizer table (ITU-T G.722 Table 6).
const QQ4: [i32; 16] = [
    0, -20456, -12896, -8968, -6288, -4240, -2584, -1200, 20456, 12896, 8968, 6288, 4240, 2584,
    1200, 0,
];

/// Lower sub-band 6-bit inverse quantizer table (ITU-T G.722 Table 5 / Mode 1 64 kbps).
const QQ6: [i32; 64] = [
    -136, -136, -424, -136, -28008, -21896, -19008, -16696, -14976, -13504, -12280, -11184, -10232,
    -9360, -8576, -7848, -7192, -6576, -6000, -5456, -4944, -4464, -4008, -3576, -3168, -2768,
    -2392, -2032, -1688, -1360, -1040, -728, 28008, 21896, 19008, 16696, 14976, 13504, 12280,
    11184, 10232, 9360, 8576, 7848, 7192, 6576, 6000, 5456, 4944, 4464, 4008, 3576, 3168, 2768,
    2392, 2032, 1688, 1360, 1040, 728, 424, 136, 136, 136,
];

/// Lower sub-band log scale factor multiplier table (ITU-T G.722 Table 8, indexed by `il >> 2`).
const WL: [i32; 16] = [
    -60, 3042, 1198, 538, 334, 172, 58, -30, 3042, 1198, 538, 334, 172, 58, -30, -60,
];

/// Upper sub-band 2-bit inverse quantizer table (ITU-T G.722 Table 9).
const QQ2: [i32; 4] = [-7408, -1616, 7408, 1616];

/// Upper sub-band log scale factor multiplier table (ITU-T G.722 Table 10).
const WH: [i32; 4] = [798, -214, 798, -214];

/// Shared 2-pole / 6-zero adaptive ADPCM predictor state for one sub-band.
#[derive(Debug, Clone)]
struct BandState {
    /// Current step size (`detl` or `deth`).
    det: i32,
    /// Log scale factor (`nbl` or `nbh`).
    nb: i32,
    /// Reconstructed signal estimate (`s = sp + sz`).
    s: i32,
    /// Pole predictor output (`sp`).
    sp: i32,
    /// Zero predictor output (`sz`).
    sz: i32,
    /// Pole predictor coefficients `[0, a1, a2]`.
    a: [i32; 3],
    /// Zero predictor coefficients `b[0..6]`.
    b: [i32; 6],
    /// Quantized difference history `d[0..7]` (`d[0]` is newest).
    d: [i32; 7],
    /// Partial reconstructed signal history `p[0..3]` (`p[0]` is newest).
    p: [i32; 3],
    /// Reconstructed signal history `r[0..3]` (`r[0]` is newest).
    r: [i32; 3],
}

impl BandState {
    fn new(initial_det: i32) -> Self {
        Self {
            det: initial_det,
            nb: 0,
            s: 0,
            sp: 0,
            sz: 0,
            a: [0; 3],
            b: [0; 6],
            d: [0; 7],
            p: [0; 3],
            r: [0; 3],
        }
    }

    /// Updates adaptive predictor coefficients and computes the next prediction `self.s`
    /// given the newly quantized difference `dq` (4-bit core for low band, 2-bit for high band).
    fn update_predictor(&mut self, dq: i32) {
        // Reconstructed signal and partial reconstructed signal.
        let r0 = clamp_15(self.s + dq);
        let p0 = clamp_15(dq + self.sz);

        // Update 2nd-order pole predictor a2 (ITU-T G.722 uppol2).
        let sgn_p0_p1 = same_sign(p0, self.p[0]);
        let sgn_p0_p2 = same_sign(p0, self.p[1]);
        let mut wd1 = (self.a[1] << 2).clamp(-32_768, 32_767);
        if sgn_p0_p1 {
            wd1 = -wd1;
        }
        wd1 >>= 7;
        let wd2 = if sgn_p0_p2 { 128 } else { -128 };
        let wd3 = ((self.a[2] * 32512) >> 15) + wd1 + wd2;
        self.a[2] = wd3.clamp(-12288, 12288);

        // Update 1st-order pole predictor a1 (ITU-T G.722 uppol1).
        let wd4 = ((self.a[1] * 32640) >> 15) + if sgn_p0_p1 { 192 } else { -192 };
        let lim_a1 = 15360 - self.a[2];
        self.a[1] = wd4.clamp(-lim_a1, lim_a1);

        // Update 6th-order zero predictor b[0..6] (ITU-T G.722 upzero).
        if dq == 0 {
            for bi in &mut self.b {
                *bi = (*bi * 32640) >> 15;
            }
        } else {
            for i in 0..6 {
                let delta = if same_sign(dq, self.d[i]) { 128 } else { -128 };
                self.b[i] = ((*self.b.get(i).unwrap_or(&0) * 32640) >> 15) + delta;
            }
        }

        // Shift delay lines.
        for i in (1..7).rev() {
            self.d[i] = self.d[i - 1];
        }
        self.d[0] = dq;

        self.p[2] = self.p[1];
        self.p[1] = self.p[0];
        self.p[0] = p0;

        self.r[2] = self.r[1];
        self.r[1] = self.r[0];
        self.r[0] = r0;

        // Compute next zero and pole predictor outputs (filtez + filtep).
        let mut sz = 0i32;
        for i in 0..6 {
            sz += (self.b[i] * self.d[i]) >> 14;
        }
        let sp = ((self.a[1] * self.r[0]) >> 14) + ((self.a[2] * self.r[1]) >> 14);
        self.sz = clamp_15(sz);
        self.sp = clamp_15(sp);
        self.s = clamp_15(self.sp + self.sz);
    }

    fn update_scale_low(&mut self, il4: usize) {
        let nb = ((self.nb * 127) >> 7) + WL[il4];
        self.nb = nb.clamp(0, 18432);
        let wd1 = ((self.nb >> 6) & 31) as usize;
        let wd2 = self.nb >> 11;
        let wd3 = if wd2 <= 8 {
            ILB[wd1] >> (8 - wd2)
        } else {
            ILB[wd1] << (wd2 - 8)
        };
        self.det = wd3 << 2;
    }

    fn update_scale_high(&mut self, ih: usize) {
        let nb = ((self.nb * 127) >> 7) + WH[ih];
        self.nb = nb.clamp(0, 22528);
        let wd1 = ((self.nb >> 6) & 31) as usize;
        let wd2 = self.nb >> 11;
        let wd3 = if wd2 <= 10 {
            ILB[wd1] >> (10 - wd2)
        } else {
            ILB[wd1] << (wd2 - 10)
        };
        self.det = wd3 << 2;
    }
}

#[inline]
const fn clamp_15(v: i32) -> i32 {
    if v > 16383 {
        16383
    } else if v < -16384 {
        -16384
    } else {
        v
    }
}

#[inline]
const fn clamp_i16(v: i32) -> i16 {
    if v > 32767 {
        32767
    } else if v < -32768 {
        -32768
    } else {
        v as i16
    }
}

#[inline]
const fn same_sign(a: i32, b: i32) -> bool {
    (a ^ b) >= 0
}

/// Pure-Rust ITU-T G.722 (64 kbps, 16 kHz wideband) encoder.
#[derive(Debug, Clone)]
pub struct G722Encoder {
    /// 24-sample analysis QMF delay line (`x[0]` is newest).
    qmf_x: [i32; 24],
    low: BandState,
    high: BandState,
}

impl Default for G722Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl G722Encoder {
    /// Creates a new G.722 encoder initialized per ITU-T G.722 §3.5.
    #[must_use]
    pub fn new() -> Self {
        Self {
            qmf_x: [0; 24],
            low: BandState::new(32),
            high: BandState::new(8),
        }
    }

    /// Resets the QMF and ADPCM predictor states to silence.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Encodes one pair of 16 kHz signed 16-bit PCM samples `(x0, x1)` into one 64 kbps G.722
    /// wire byte (`(ih << 6) | il`).
    pub fn encode_pair(&mut self, x0: i16, x1: i16) -> u8 {
        // Shift 24-sample QMF delay line by 2 samples.
        for i in (2..24).rev() {
            self.qmf_x[i] = self.qmf_x[i - 2];
        }
        self.qmf_x[1] = i32::from(x0);
        self.qmf_x[0] = i32::from(x1);

        // 24-tap symmetric QMF analysis filter bank.
        let mut sum_even = 0i32;
        let mut sum_odd = 0i32;
        for i in 0..12 {
            sum_even += QMF_COEFFS[i] * self.qmf_x[2 * i];
            sum_odd += QMF_COEFFS[11 - i] * self.qmf_x[2 * i + 1];
        }
        // Scale 16-bit PCM sum (gain 8192 = 2^13) into 15-bit signed internal range [-16384, 16383].
        let xlow = clamp_15((sum_even + sum_odd) >> 14);
        let xhigh = clamp_15((sum_even - sum_odd) >> 14);

        // --- Lower sub-band 6-bit ADPCM encoder ---
        let dlow = xlow - self.low.s;
        let il = quantize_low(dlow, self.low.det);
        let il4 = (il >> 2) as usize;
        let dlt = (QQ4[il4] * self.low.det) >> 15;
        self.low.update_scale_low(il4);
        self.low.update_predictor(dlt);

        // --- Upper sub-band 2-bit ADPCM encoder ---
        let dhigh = xhigh - self.high.s;
        let ih = quantize_high(dhigh, self.high.det);
        let dhi = (QQ2[ih as usize] * self.high.det) >> 15;
        self.high.update_scale_high(ih as usize);
        self.high.update_predictor(dhi);

        ((ih & 0x03) << 6) | (il & 0x3F)
    }

    /// Encodes a slice of 16 kHz mono `i16` PCM samples into 64 kbps G.722 bytes.
    ///
    /// Processes `pcm.len() / 2` pairs (1 byte per 2 samples; a trailing odd sample, if any,
    /// is paired with `0`).
    pub fn encode(&mut self, pcm: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pcm.len().div_ceil(2));
        let (pairs, remainder) = pcm.as_chunks::<2>();
        for pair in pairs {
            out.push(self.encode_pair(pair[0], pair[1]));
        }
        if let [last] = remainder {
            out.push(self.encode_pair(*last, 0));
        }
        out
    }
}

/// Pure-Rust ITU-T G.722 (64 kbps, 16 kHz wideband) decoder.
#[derive(Debug, Clone)]
pub struct G722Decoder {
    /// Synthesis QMF even-branch delay line (`xd = rlow - rhigh`, index 0 newest).
    qmf_xd: [i32; 12],
    /// Synthesis QMF odd-branch delay line (`xs = rlow + rhigh`, index 0 newest).
    qmf_xs: [i32; 12],
    low: BandState,
    high: BandState,
}

impl Default for G722Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl G722Decoder {
    /// Creates a new G.722 decoder initialized per ITU-T G.722 §3.5.
    #[must_use]
    pub fn new() -> Self {
        Self {
            qmf_xd: [0; 12],
            qmf_xs: [0; 12],
            low: BandState::new(32),
            high: BandState::new(8),
        }
    }

    /// Resets the synthesis QMF and ADPCM predictor states to silence.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Decodes one 64 kbps G.722 wire byte into two 16 kHz signed 16-bit PCM samples.
    pub fn decode_byte(&mut self, code: u8) -> [i16; 2] {
        let il = (code & 0x3F) as usize;
        let ih = ((code >> 6) & 0x03) as usize;

        // --- Lower sub-band 6-bit reconstruction + 4-bit core predictor update ---
        let dlow_6 = (QQ6[il] * self.low.det) >> 15;
        let rlow = clamp_15(self.low.s + dlow_6);

        let il4 = il >> 2;
        let dlt = (QQ4[il4] * self.low.det) >> 15;
        self.low.update_scale_low(il4);
        self.low.update_predictor(dlt);

        // --- Upper sub-band 2-bit reconstruction + predictor update ---
        let dhi = (QQ2[ih] * self.high.det) >> 15;
        let rhigh = clamp_15(self.high.s + dhi);
        self.high.update_scale_high(ih);
        self.high.update_predictor(dhi);

        // --- 24-tap symmetric QMF synthesis filter bank ---
        for i in (1..12).rev() {
            self.qmf_xd[i] = self.qmf_xd[i - 1];
            self.qmf_xs[i] = self.qmf_xs[i - 1];
        }
        self.qmf_xd[0] = rlow - rhigh;
        self.qmf_xs[0] = rlow + rhigh;

        let mut acc0 = 0i32;
        let mut acc1 = 0i32;
        for i in 0..12 {
            acc0 += QMF_COEFFS[i] * self.qmf_xd[i];
            acc1 += QMF_COEFFS[11 - i] * self.qmf_xs[i];
        }

        // Synthesis QMF restores 15-bit sub-band samples back to full 16-bit PCM range.
        // `acc0` is the even-time (older) output sample `y[2n]`; `acc1` is `y[2n+1]`.
        [clamp_i16(acc0 >> 11), clamp_i16(acc1 >> 11)]
    }

    /// Decodes a slice of 64 kbps G.722 bytes into 16 kHz mono `i16` PCM samples
    /// (2 samples per byte).
    pub fn decode(&mut self, encoded: &[u8]) -> Vec<i16> {
        let mut out = Vec::with_capacity(encoded.len() * 2);
        for &b in encoded {
            let [s0, s1] = self.decode_byte(b);
            out.push(s0);
            out.push(s1);
        }
        out
    }
}

fn quantize_low(d: i32, det: i32) -> u8 {
    let abs_d = if d < 0 { -d } else { d };
    let mut mis = 0usize;
    while mis < 29 {
        let thresh = (Q6[mis + 1] * det) >> 12;
        if abs_d < thresh {
            break;
        }
        mis += 1;
    }
    if d >= 0 {
        (61 - mis) as u8
    } else if mis == 0 {
        3
    } else if mis == 1 {
        2
    } else {
        (33 - mis) as u8
    }
}

fn quantize_high(d: i32, det: i32) -> u8 {
    let abs_d = if d < 0 { -d } else { d };
    let thresh = (564 * det) >> 12;
    if d >= 0 {
        if abs_d < thresh { 3 } else { 2 }
    } else if abs_d < thresh {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave_16k(freq_hz: f64, amplitude: f64, samples: usize) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                let phase =
                    std::f64::consts::TAU * freq_hz * (i as f64) / f64::from(G722_SAMPLE_RATE);
                (phase.sin() * amplitude * 32_767.0).round() as i16
            })
            .collect()
    }

    /// Finds the best integer lag around the 22-sample QMF group delay and computes SNR in dB.
    fn aligned_snr_db(reference: &[i16], decoded: &[i16], skip: usize) -> (usize, f64) {
        let mut best_lag = 0usize;
        let mut best_snr = f64::NEG_INFINITY;
        for lag in 18..=26 {
            let end = reference.len().min(decoded.len().saturating_sub(lag));
            if end <= skip {
                continue;
            }
            let mut sig_pow = 0.0f64;
            let mut err_pow = 0.0f64;
            for i in skip..end {
                let r = f64::from(reference[i]);
                let d = f64::from(decoded[i + lag]);
                sig_pow += r * r;
                err_pow += (r - d) * (r - d);
            }
            let snr = 10.0 * (sig_pow / err_pow.max(1e-9)).log10();
            if snr > best_snr {
                best_snr = snr;
                best_lag = lag;
            }
        }
        (best_lag, best_snr)
    }

    #[test]
    fn rfc3551_rtp_clock_quirk_constants() {
        assert_eq!(G722_PAYLOAD_TYPE, 9);
        assert_eq!(G722_SAMPLE_RATE, 16_000);
        assert_eq!(G722_RTP_CLOCK_RATE, 8_000);
        assert_eq!(rtp_timestamp_increment(G722_FRAME_20MS_SAMPLES), 160);
    }

    #[test]
    fn wideband_sine_wave_snr_across_low_mid_and_high_bands() {
        // Test 1 kHz (lower sub-band), 2.5 kHz (upper speech formants), and 5.5 kHz (high sub-band).
        for (freq_hz, min_snr_db) in [(1_000.0, 28.0), (2_500.0, 24.0), (5_500.0, 14.0)] {
            let mut enc = G722Encoder::new();
            let mut dec = G722Decoder::new();

            // 100 ms = 1600 samples -> 800 bytes.
            let input = sine_wave_16k(freq_hz, 0.5, 1_600);
            let wire = enc.encode(&input);
            assert_eq!(wire.len(), 800);
            let output = dec.decode(&wire);
            assert_eq!(output.len(), input.len());

            let (lag, snr_db) = aligned_snr_db(&input, &output, 320);
            assert!(
                snr_db >= min_snr_db,
                "G.722 {freq_hz} Hz expected SNR >= {min_snr_db} dB, got {snr_db:.2} dB (lag={lag})"
            );
        }
    }

    #[test]
    fn silence_encodes_and_decodes_cleanly() {
        let mut enc = G722Encoder::new();
        let mut dec = G722Decoder::new();
        let silence = vec![0i16; G722_FRAME_20MS_SAMPLES];
        let encoded = enc.encode(&silence);
        assert_eq!(encoded.len(), G722_FRAME_20MS_BYTES);
        let decoded = dec.decode(&encoded);
        let peak = decoded.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak <= 32, "silence decoded peak too loud: {peak}");
    }
}
