//! Reading and writing the VP9 payload descriptor fields (RFC 9628) that an SFU rewrites
//! across layer switches and SVC temporal drops: PictureID (7 or 15 bits) and TL0PICIDX,
//! plus spatial/temporal layer indices (`SID`, `TID`) and keyframe detection.

/// Fields read from a VP9 RTP payload descriptor (RFC 9628 section 4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vp9Ids {
    /// Whether this packet begins a VP9 frame (`B` bit).
    pub start_of_frame: bool,
    /// Whether this packet ends a VP9 frame (`E` bit).
    pub end_of_frame: bool,
    /// Inter-picture predicted frame (`P` bit; `false` on a keyframe).
    pub inter_picture_predicted: bool,
    /// Flexible mode (`F` bit).
    pub flexible_mode: bool,
    /// `(picture_id, is_15_bit)` when the `I` bit is set, plus its byte offset in the payload.
    pub picture_id: Option<(u16, bool)>,
    picture_id_at: usize,
    /// Spatial layer ID (`SID`, 0..=7) and temporal layer ID (`TID`, 0..=7) when `L` is set.
    pub layer_indices: Option<(u8, u8)>,
    /// Temporal-layer-0 picture index (`TL0PICIDX`) when `L=1` and `F=0`, plus its byte offset.
    pub tl0_pic_idx: Option<u8>,
    tl0_at: usize,
    /// Switching up point (`U` bit when `L=1`).
    pub switching_up_point: bool,
    /// Inter-layer dependency used (`D` bit when `L=1`).
    pub inter_layer_dependency: bool,
}

impl Vp9Ids {
    /// Parses the VP9 payload descriptor prefix from `payload`. Returns `None` if truncated.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let first = *payload.first()?;
        let has_picture_id = first & 0x80 != 0;
        let inter_picture_predicted = first & 0x40 != 0;
        let has_layer_indices = first & 0x20 != 0;
        let flexible_mode = first & 0x10 != 0;
        let start_of_frame = first & 0x08 != 0;
        let end_of_frame = first & 0x04 != 0;

        let mut at = 1usize;
        let mut picture_id = None;
        let mut picture_id_at = 0;
        if has_picture_id {
            let hi = *payload.get(at)?;
            picture_id_at = at;
            if hi & 0x80 != 0 {
                let lo = *payload.get(at + 1)?;
                picture_id = Some((((u16::from(hi & 0x7f)) << 8) | u16::from(lo), true));
                at += 2;
            } else {
                picture_id = Some((u16::from(hi & 0x7f), false));
                at += 1;
            }
        }

        let mut layer_indices = None;
        let mut tl0_pic_idx = None;
        let mut tl0_at = 0;
        let mut switching_up_point = false;
        let mut inter_layer_dependency = false;
        if has_layer_indices {
            let l = *payload.get(at)?;
            let tid = (l >> 5) & 0x07;
            switching_up_point = l & 0x10 != 0;
            let sid = (l >> 1) & 0x07;
            inter_layer_dependency = l & 0x01 != 0;
            layer_indices = Some((sid, tid));
            at += 1;
            if !flexible_mode {
                tl0_at = at;
                tl0_pic_idx = Some(*payload.get(at)?);
            }
        }

        Some(Self {
            start_of_frame,
            end_of_frame,
            inter_picture_predicted,
            flexible_mode,
            picture_id,
            picture_id_at,
            layer_indices,
            tl0_pic_idx,
            tl0_at,
            switching_up_point,
            inter_layer_dependency,
        })
    }

    /// Returns `true` if this packet is the start of a VP9 keyframe (`B=1`, `P=0`, and
    /// either no layer indices or `SID == 0`).
    #[must_use]
    pub fn is_keyframe_start(&self) -> bool {
        self.start_of_frame
            && !self.inter_picture_predicted
            && self.layer_indices.is_none_or(|(sid, _)| sid == 0)
    }

    /// Rewrites `picture_id` and `tl0_pic_idx` in place inside `payload` when those fields are
    /// present.
    pub fn write(&self, payload: &mut [u8], picture_id: u16, tl0_pic_idx: u8) {
        if let Some((_, fifteen)) = self.picture_id {
            if fifteen {
                if self.picture_id_at + 1 < payload.len() {
                    payload[self.picture_id_at] = 0x80 | ((picture_id >> 8) as u8 & 0x7f);
                    payload[self.picture_id_at + 1] = picture_id as u8;
                }
            } else if self.picture_id_at < payload.len() {
                payload[self.picture_id_at] = (picture_id as u8) & 0x7f;
            }
        }
        if self.tl0_pic_idx.is_some() && self.tl0_at < payload.len() {
            payload[self.tl0_at] = tl0_pic_idx;
        }
    }
}

/// Modulus of a 7-bit or 15-bit VP9 PictureID.
#[must_use]
pub fn picture_id_modulus(fifteen_bit: bool) -> u16 {
    if fifteen_bit { 1 << 15 } else { 1 << 7 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vp9_roundtrip_15bit_picture_id_and_tl0() {
        // I=1, P=0 (keyframe), L=1, F=0, B=1, E=1 => 0x80 | 0x20 | 0x08 | 0x04 = 0xAC
        // PictureID = 0x1234 (15-bit => 0x92, 0x34)
        // Layer byte: TID=2 (0x40), U=1 (0x10), SID=0 (0x00), D=0 => 0x50
        // TL0PICIDX = 42
        let mut buf = vec![0xAC, 0x92, 0x34, 0x50, 42, 0xAA, 0xBB];
        let ids = Vp9Ids::read(&buf).unwrap();
        assert!(ids.is_keyframe_start());
        assert_eq!(ids.picture_id, Some((0x1234, true)));
        assert_eq!(ids.layer_indices, Some((0, 2)));
        assert_eq!(ids.tl0_pic_idx, Some(42));
        assert!(ids.switching_up_point);
        assert!(!ids.inter_layer_dependency);

        ids.write(&mut buf, 0x5678, 99);
        let after = Vp9Ids::read(&buf).unwrap();
        assert_eq!(after.picture_id, Some((0x5678, true)));
        assert_eq!(after.tl0_pic_idx, Some(99));
        assert_eq!(&buf[5..], &[0xAA, 0xBB]);
    }

    #[test]
    fn vp9_7bit_and_flexible_mode() {
        // I=1, P=1, L=1, F=1, B=1, E=0 => 0x80 | 0x40 | 0x20 | 0x10 | 0x08 = 0xF8
        let mut buf = vec![0xF8, 0x2A, 0x03, 0x00];
        let ids = Vp9Ids::read(&buf).unwrap();
        assert!(!ids.is_keyframe_start());
        assert!(ids.flexible_mode);
        assert_eq!(ids.picture_id, Some((0x2A, false)));
        assert_eq!(ids.layer_indices, Some((1, 0)));
        assert!(ids.inter_layer_dependency);
        assert_eq!(ids.tl0_pic_idx, None);

        ids.write(&mut buf, 0x55, 11);
        let after = Vp9Ids::read(&buf).unwrap();
        assert_eq!(after.picture_id, Some((0x55, false)));
        assert_eq!(buf[2], 0x03);
    }
}
