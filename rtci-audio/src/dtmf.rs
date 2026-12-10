//! RFC 4733 `telephone-event` (DTMF) RTP payload encoding and decoding.

/// A standard DTMF keypad event code (RFC 4733 section 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DtmfDigit {
    /// Digit `0` (event 0).
    Zero = 0,
    /// Digit `1` (event 1).
    One = 1,
    /// Digit `2` (event 2).
    Two = 2,
    /// Digit `3` (event 3).
    Three = 3,
    /// Digit `4` (event 4).
    Four = 4,
    /// Digit `5` (event 5).
    Five = 5,
    /// Digit `6` (event 6).
    Six = 6,
    /// Digit `7` (event 7).
    Seven = 7,
    /// Digit `8` (event 8).
    Eight = 8,
    /// Digit `9` (event 9).
    Nine = 9,
    /// Star `*` (event 10).
    Star = 10,
    /// Hash `#` (event 11).
    Pound = 11,
    /// Tone `A` (event 12).
    A = 12,
    /// Tone `B` (event 13).
    B = 13,
    /// Tone `C` (event 14).
    C = 14,
    /// Tone `D` (event 15).
    D = 15,
}

impl DtmfDigit {
    /// Parses a keypad character (`'0'..='9'`, `'*'`, `'#'`, `'A'..='D'`/`'a'..='d'`).
    #[must_use]
    pub fn from_char(c: char) -> Option<Self> {
        match c {
            '0' => Some(Self::Zero),
            '1' => Some(Self::One),
            '2' => Some(Self::Two),
            '3' => Some(Self::Three),
            '4' => Some(Self::Four),
            '5' => Some(Self::Five),
            '6' => Some(Self::Six),
            '7' => Some(Self::Seven),
            '8' => Some(Self::Eight),
            '9' => Some(Self::Nine),
            '*' => Some(Self::Star),
            '#' => Some(Self::Pound),
            'A' | 'a' => Some(Self::A),
            'B' | 'b' => Some(Self::B),
            'C' | 'c' => Some(Self::C),
            'D' | 'd' => Some(Self::D),
            _ => None,
        }
    }

    /// Converts an RFC 4733 event code (`0..=15`) into a [`DtmfDigit`].
    #[must_use]
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Zero),
            1 => Some(Self::One),
            2 => Some(Self::Two),
            3 => Some(Self::Three),
            4 => Some(Self::Four),
            5 => Some(Self::Five),
            6 => Some(Self::Six),
            7 => Some(Self::Seven),
            8 => Some(Self::Eight),
            9 => Some(Self::Nine),
            10 => Some(Self::Star),
            11 => Some(Self::Pound),
            12 => Some(Self::A),
            13 => Some(Self::B),
            14 => Some(Self::C),
            15 => Some(Self::D),
            _ => None,
        }
    }
}

/// Decoded 4-byte RFC 4733 `telephone-event` RTP payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfEvent {
    /// Event code (`0..=15` for standard DTMF digits).
    pub event: u8,
    /// End-of-event (`E`) bit (RFC 4733 requires 3 retransmitted packets with `end = true`).
    pub end: bool,
    /// Power level in -dBm0 (`0..=63`; typical default `10` = -10 dBm0).
    pub volume: u8,
    /// Cumulative event duration in RTP timestamp units.
    pub duration: u16,
}

impl DtmfEvent {
    /// Encodes this event into its 4-byte RFC 4733 RTP payload.
    #[must_use]
    pub fn encode(self) -> [u8; 4] {
        let flags = (u8::from(self.end) << 7) | (self.volume & 0x3F);
        let [d_hi, d_lo] = self.duration.to_be_bytes();
        [self.event, flags, d_hi, d_lo]
    }

    /// Decodes a 4-byte RFC 4733 RTP payload. Returns `None` if `payload.len() < 4`.
    #[must_use]
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 4 {
            return None;
        }
        Some(Self {
            event: payload[0],
            end: payload[1] & 0x80 != 0,
            volume: payload[1] & 0x3F,
            duration: u16::from_be_bytes([payload[2], payload[3]]),
        })
    }

    /// Returns the [`DtmfDigit`] if `event` is a standard DTMF keypad code (`0..=15`).
    #[must_use]
    pub fn digit(self) -> Option<DtmfDigit> {
        DtmfDigit::from_code(self.event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4733_encode_decode_roundtrip() {
        let ev = DtmfEvent {
            event: DtmfDigit::from_char('#').unwrap() as u8,
            end: true,
            volume: 10,
            duration: 1600,
        };
        let wire = ev.encode();
        assert_eq!(wire, [11, 0x80 | 10, 0x06, 0x40]);
        let decoded = DtmfEvent::decode(&wire).unwrap();
        assert_eq!(decoded, ev);
        assert_eq!(decoded.digit(), Some(DtmfDigit::Pound));
    }
}
