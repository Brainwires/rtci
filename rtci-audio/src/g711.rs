//! ITU-T G.711 PCMU (μ-law) and PCMA (A-law) 8 kHz audio codecs (RFC 3551).

/// Encodes one signed 16-bit linear PCM sample into ITU-T G.711 μ-law (PCMU).
#[must_use]
pub fn encode_ulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;

    let mut s = i32::from(sample);
    let sign = if s < 0 {
        s = -s;
        0x80u8
    } else {
        0x00u8
    };
    if s > CLIP {
        s = CLIP;
    }
    s += BIAS;

    let mut exponent = 7u8;
    let mut mask = 0x4000;
    while exponent > 0 && (s & mask) == 0 {
        exponent -= 1;
        mask >>= 1;
    }
    let mantissa = ((s >> (exponent + 3)) & 0x0F) as u8;
    !(sign | (exponent << 4) | mantissa)
}

/// Decodes one ITU-T G.711 μ-law (PCMU) byte into a signed 16-bit linear PCM sample.
#[must_use]
pub fn decode_ulaw(byte: u8) -> i16 {
    let u = !byte;
    let sign = u & 0x80;
    let exponent = (u >> 4) & 0x07;
    let mantissa = i32::from(u & 0x0F);
    let mut sample = ((mantissa << 3) + 0x84) << exponent;
    sample -= 0x84;
    if sign != 0 {
        -sample as i16
    } else {
        sample as i16
    }
}

/// Encodes one signed 16-bit linear PCM sample into ITU-T G.711 A-law (PCMA).
#[must_use]
pub fn encode_alaw(sample: i16) -> u8 {
    const CLIP: i32 = 32_635;
    let mut s = i32::from(sample);
    let sign = if s >= 0 {
        0x80u8
    } else {
        s = -s;
        0x00u8
    };
    if s > CLIP {
        s = CLIP;
    }
    let encoded = if s >= 256 {
        let mut exponent = 7u8;
        let mut mask = 0x4000;
        while exponent > 1 && (s & mask) == 0 {
            exponent -= 1;
            mask >>= 1;
        }
        let mantissa = ((s >> (exponent + 3)) & 0x0F) as u8;
        (exponent << 4) | mantissa
    } else {
        (s >> 4) as u8
    };
    (encoded | sign) ^ 0x55
}

/// Decodes one ITU-T G.711 A-law (PCMA) byte into a signed 16-bit linear PCM sample.
#[must_use]
pub fn decode_alaw(byte: u8) -> i16 {
    let a = byte ^ 0x55;
    let sign = a & 0x80;
    let exponent = (a >> 4) & 0x07;
    let mantissa = i32::from(a & 0x0F);
    let sample = if exponent == 0 {
        (mantissa << 4) + 8
    } else {
        ((mantissa << 4) + 0x108) << (exponent - 1)
    };
    if sign != 0 {
        sample as i16
    } else {
        -sample as i16
    }
}

/// Encodes a slice of `i16` PCM samples to PCMU (μ-law).
#[must_use]
pub fn encode_ulaw_slice(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().copied().map(encode_ulaw).collect()
}

/// Decodes a slice of PCMU (μ-law) bytes to `i16` PCM samples.
#[must_use]
pub fn decode_ulaw_slice(encoded: &[u8]) -> Vec<i16> {
    encoded.iter().copied().map(decode_ulaw).collect()
}

/// Encodes a slice of `i16` PCM samples to PCMA (A-law).
#[must_use]
pub fn encode_alaw_slice(pcm: &[i16]) -> Vec<u8> {
    pcm.iter().copied().map(encode_alaw).collect()
}

/// Decodes a slice of PCMA (A-law) bytes to `i16` PCM samples.
#[must_use]
pub fn decode_alaw_slice(encoded: &[u8]) -> Vec<i16> {
    encoded.iter().copied().map(decode_alaw).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulaw_and_alaw_roundtrip_quantization_bounds() {
        for &s in &[0i16, 128, -128, 1024, -1024, 8192, -8192, 24_000, -24_000] {
            let u_dec = decode_ulaw(encode_ulaw(s));
            let a_dec = decode_alaw(encode_alaw(s));
            let tol = (i32::from(s).abs() / 16).max(64);
            assert!(
                (i32::from(u_dec) - i32::from(s)).abs() <= tol,
                "ulaw {s} -> {u_dec}"
            );
            assert!(
                (i32::from(a_dec) - i32::from(s)).abs() <= tol,
                "alaw {s} -> {a_dec}"
            );
        }
    }
}
