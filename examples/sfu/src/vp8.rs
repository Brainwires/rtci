//! The VP8 payload descriptor fields a forwarder rewrites (RFC 7741 section 4.2): the PictureID
//! and the TL0PICIDX. A receiver tracks both across frames (libwebrtc's VP8 reference finder
//! takes a jump in PictureID for missing frames), so a stream that switches from one simulcast
//! layer to another keeps them counting on from where the previous layer left off.
//!
//! ```text
//!       0 1 2 3 4 5 6 7
//!      +-+-+-+-+-+-+-+-+
//!      |X|R|N|S|R| PID | (REQUIRED)
//!      +-+-+-+-+-+-+-+-+
//! X:   |I|L|T|K| RSV   | (OPTIONAL)
//!      +-+-+-+-+-+-+-+-+
//! I:   |M| PictureID   | (OPTIONAL)
//!      +-+-+-+-+-+-+-+-+
//!      |   PictureID   | (when M = 1)
//!      +-+-+-+-+-+-+-+-+
//! L:   |   TL0PICIDX   | (OPTIONAL)
//!      +-+-+-+-+-+-+-+-+
//! T/K: |TID|Y| KEYIDX  | (OPTIONAL)
//!      +-+-+-+-+-+-+-+-+
//! ```

/// Where a descriptor's PictureID and TL0PICIDX are, and their values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vp8Ids {
    /// The PictureID and whether it is 15 bits (`M` = 1) rather than 7.
    pub picture_id: Option<(u16, bool)>,
    /// The TL0PICIDX.
    pub tl0_pic_idx: Option<u8>,
    picture_id_at: usize,
    tl0_at: usize,
}

impl Vp8Ids {
    /// Reads the descriptor at the start of `payload`. `None` when it is cut short.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let first = *payload.first()?;
        let mut ids = Self {
            picture_id: None,
            tl0_pic_idx: None,
            picture_id_at: 0,
            tl0_at: 0,
        };
        if first & 0x80 == 0 {
            return Some(ids);
        }
        let extension = *payload.get(1)?;
        let mut at = 2;
        if extension & 0x80 != 0 {
            let m = *payload.get(at)?;
            ids.picture_id_at = at;
            if m & 0x80 != 0 {
                let low = *payload.get(at + 1)?;
                ids.picture_id = Some(((u16::from(m & 0x7f) << 8) | u16::from(low), true));
                at += 2;
            } else {
                ids.picture_id = Some((u16::from(m), false));
                at += 1;
            }
        }
        if extension & 0x40 != 0 {
            ids.tl0_pic_idx = Some(*payload.get(at)?);
            ids.tl0_at = at;
        }
        Some(ids)
    }

    /// Writes `picture_id` (in the width the descriptor has) and `tl0_pic_idx` where this
    /// descriptor has them; a field it lacks is left alone.
    pub fn write(&self, payload: &mut [u8], picture_id: u16, tl0_pic_idx: u8) {
        if let Some((_, fifteen)) = self.picture_id {
            if fifteen {
                payload[self.picture_id_at] = 0x80 | ((picture_id >> 8) as u8 & 0x7f);
                payload[self.picture_id_at + 1] = picture_id as u8;
            } else {
                payload[self.picture_id_at] = picture_id as u8 & 0x7f;
            }
        }
        if self.tl0_pic_idx.is_some() {
            payload[self.tl0_at] = tl0_pic_idx;
        }
    }
}

/// The modulus of a PictureID of this width.
pub fn picture_id_modulus(fifteen_bits: bool) -> u16 {
    if fifteen_bits { 1 << 15 } else { 1 << 7 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7741 section 4.2: X, then I and L, a 15-bit PictureID (M = 1), TL0PICIDX, TID.
    #[test]
    fn fifteen_bit_picture_id_and_tl0_are_read_and_rewritten_in_place() {
        let mut payload = vec![0x90, 0xe0, 0x80 | 0x12, 0x34, 0x56, 0x20, 0xaa];
        let ids = Vp8Ids::read(&payload).unwrap();
        assert_eq!(ids.picture_id, Some((0x1234, true)));
        assert_eq!(ids.tl0_pic_idx, Some(0x56));
        ids.write(&mut payload, 0x7ffe, 0x01);
        assert_eq!(payload, vec![0x90, 0xe0, 0xff, 0xfe, 0x01, 0x20, 0xaa]);
        assert_eq!(
            Vp8Ids::read(&payload).unwrap().picture_id,
            Some((0x7ffe, true))
        );
    }

    /// A 7-bit PictureID keeps its width; no X: nothing to rewrite; cut short: `None`.
    #[test]
    fn seven_bit_picture_id_no_extension_and_short_descriptors() {
        let mut payload = vec![0x90, 0x80, 0x05, 0x9d];
        let ids = Vp8Ids::read(&payload).unwrap();
        assert_eq!(ids.picture_id, Some((5, false)));
        assert_eq!(ids.tl0_pic_idx, None);
        ids.write(&mut payload, 0x1ff, 9);
        assert_eq!(payload, vec![0x90, 0x80, 0x7f, 0x9d], "masked to 7 bits");
        let plain = Vp8Ids::read(&[0x10, 0x9d]).unwrap();
        assert_eq!((plain.picture_id, plain.tl0_pic_idx), (None, None));
        assert!(Vp8Ids::read(&[0x90]).is_none());
        assert!(Vp8Ids::read(&[0x90, 0x80, 0x81]).is_none());
        assert_eq!(picture_id_modulus(true), 32768);
        assert_eq!(picture_id_modulus(false), 128);
    }
}
