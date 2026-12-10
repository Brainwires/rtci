//! AV1 / generic AOM Dependency Descriptor RTP header extension rewriter.
//!
//! When an SFU switches simulcast streams or drops SVC frames, the outgoing
//! `DependencyDescriptor` extension's `frame_number` must stay continuous across switches
//! and reflect any intentionally skipped frames so downstream receivers do not mistake
//! dropped non-target layers for packet loss.

use bytes::Bytes;
use rtci::rtp;
use rtci::rtp::codec::dependency_descriptor::{
    DependencyDescriptor, DependencyDescriptorReader, FrameDependencyStructure,
};

/// Rewrites the AOM Dependency Descriptor RTP header extension (`frame_number` and
/// optional `active_decode_targets_bitmask`) for one forwarded stream.
#[derive(Debug, Clone, Default)]
pub struct DdRewriter {
    reader: DependencyDescriptorReader,
    /// Offset applied to incoming `frame_number`: `out = in.wrapping_sub(frame_number_offset)`.
    frame_number_offset: u16,
    /// Last outgoing `frame_number` emitted, if any.
    last_out_frame_number: Option<u16>,
    /// Last incoming `frame_number` seen on the active source (multi-packet frames share one).
    last_in_frame_number: Option<u16>,
    /// Optional active decode targets mask to stamp onto outgoing descriptors carrying a mask.
    active_decode_targets_override: Option<u32>,
    /// Whether the active source has received its initial switch frame.
    initialized: bool,
}

impl DdRewriter {
    /// Creates a new Dependency Descriptor rewriter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an optional override for `active_decode_targets_bitmask` on outgoing descriptors
    /// that carry a structure or active-target bitmask.
    pub fn set_active_decode_targets_override(&mut self, bitmask: Option<u32>) {
        self.active_decode_targets_override = bitmask;
    }

    /// Returns the most recently observed [`FrameDependencyStructure`], if any.
    #[must_use]
    pub fn structure(&self) -> Option<&FrameDependencyStructure> {
        self.reader.structure()
    }

    /// Returns the last outgoing `frame_number` written.
    #[must_use]
    pub fn last_frame_number(&self) -> Option<u16> {
        self.last_out_frame_number
    }

    /// Resets the incoming source state (for example on a simulcast layer switch) while
    /// keeping `last_out_frame_number` continuous across the switch boundary.
    pub fn reset_source(&mut self) {
        self.reader = DependencyDescriptorReader::new();
        self.last_in_frame_number = None;
        self.initialized = false;
    }

    /// Records a skipped SVC frame (all packets of a dropped frame share one `in_frame_number`)
    /// so subsequent outgoing `frame_number` values close the gap by 1.
    pub fn skip_frame(&mut self, in_frame_number: u16) {
        if self.last_in_frame_number == Some(in_frame_number) {
            return;
        }
        self.last_in_frame_number = Some(in_frame_number);
        if self.initialized {
            self.frame_number_offset = self.frame_number_offset.wrapping_add(1);
        }
    }

    /// Rewrites the Dependency Descriptor extension with ID `ext_id` on `packet`, if present.
    ///
    /// On a layer switch (`is_switch == true`), aligns the new stream's `frame_number` to
    /// `last_out_frame_number + 1`. Returns the parsed (and rewritten) [`DependencyDescriptor`]
    /// when the extension was present and decoded.
    pub fn rewrite_packet(
        &mut self,
        packet: &mut rtp::Packet,
        ext_id: u8,
        is_switch: bool,
    ) -> Option<DependencyDescriptor> {
        let raw = packet.header.get_extension(ext_id)?;
        if is_switch {
            self.reset_source();
        }
        let parsed = self.reader.read(&raw).ok().flatten();
        if let Some(mut dd) = parsed {
            let in_fn = dd.frame_number;
            if !self.initialized {
                let target_out = self
                    .last_out_frame_number
                    .map_or(in_fn, |last| last.wrapping_add(1));
                self.frame_number_offset = in_fn.wrapping_sub(target_out);
                self.initialized = true;
            }
            let out_fn = in_fn.wrapping_sub(self.frame_number_offset);
            dd.frame_number = out_fn;
            self.last_in_frame_number = Some(in_fn);
            self.last_out_frame_number = Some(out_fn);

            let mut need_remarshal = false;
            if let Some(mask) = self.active_decode_targets_override
                && (dd.active_decode_targets_bitmask.is_some() || dd.attached_structure.is_some())
            {
                dd.active_decode_targets_bitmask = Some(mask);
                need_remarshal = true;
            }

            if need_remarshal
                && let Some(structure) = dd.attached_structure.as_ref().or(self.reader.structure())
                && let Ok(bytes) = dd.marshal(structure)
            {
                let _ = packet.header.set_extension(ext_id, bytes);
                return Some(dd);
            }

            // Fast path: overwrite the 16-bit big-endian `frame_number` at bytes [1..3] of
            // the mandatory 3-byte header without touching template/structure bytes.
            if raw.len() >= 3 {
                let mut mutated = raw.to_vec();
                let [hi, lo] = out_fn.to_be_bytes();
                mutated[1] = hi;
                mutated[2] = lo;
                let _ = packet.header.set_extension(ext_id, Bytes::from(mutated));
            }
            return Some(dd);
        }

        // Fallback when no template structure has arrived yet: still rewrite mandatory
        // 3-byte header frame_number continuously.
        if let Ok((_sof, _eof, _tid, in_fn)) = DependencyDescriptor::unmarshal_mandatory(&raw) {
            if !self.initialized {
                let target_out = self
                    .last_out_frame_number
                    .map_or(in_fn, |last| last.wrapping_add(1));
                self.frame_number_offset = in_fn.wrapping_sub(target_out);
                self.initialized = true;
            }
            let out_fn = in_fn.wrapping_sub(self.frame_number_offset);
            self.last_in_frame_number = Some(in_fn);
            self.last_out_frame_number = Some(out_fn);
            if raw.len() >= 3 {
                let mut mutated = raw.to_vec();
                let [hi, lo] = out_fn.to_be_bytes();
                mutated[1] = hi;
                mutated[2] = lo;
                let _ = packet.header.set_extension(ext_id, Bytes::from(mutated));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtci::rtp::codec::dependency_descriptor::{
        DecodeTargetIndication, FrameDependencyTemplate,
    };

    fn test_structure() -> FrameDependencyStructure {
        FrameDependencyStructure {
            template_id_offset: 0,
            num_decode_targets: 2,
            num_chains: 1,
            templates: vec![
                FrameDependencyTemplate {
                    spatial_id: 0,
                    temporal_id: 0,
                    dtis: vec![
                        DecodeTargetIndication::Switch,
                        DecodeTargetIndication::Switch,
                    ],
                    fdiffs: vec![],
                    chain_fdiffs: vec![0],
                },
                FrameDependencyTemplate {
                    spatial_id: 0,
                    temporal_id: 1,
                    dtis: vec![
                        DecodeTargetIndication::NotPresent,
                        DecodeTargetIndication::Discardable,
                    ],
                    fdiffs: vec![1],
                    chain_fdiffs: vec![0],
                },
            ],
            decode_target_protected_by: vec![0, 0],
            resolutions: vec![],
        }
    }

    fn packet_with_dd(
        ext_id: u8,
        dd: &DependencyDescriptor,
        s: &FrameDependencyStructure,
    ) -> rtp::Packet {
        let mut p = rtp::Packet::default();
        p.header.extension = true;
        p.header.extension_profile = 0xBEDE;
        p.header
            .set_extension(ext_id, dd.marshal(s).unwrap())
            .unwrap();
        p
    }

    #[test]
    fn dd_rewriter_keeps_frame_number_continuous_across_switch_and_skip() {
        let structure = test_structure();
        let mut rw = DdRewriter::new();
        let ext_id = 7;

        let mut dd0 = DependencyDescriptor::from_template(&structure, 0, 100).unwrap();
        dd0.attached_structure = Some(structure.clone());
        let mut p0 = packet_with_dd(ext_id, &dd0, &structure);
        let out0 = rw.rewrite_packet(&mut p0, ext_id, true).unwrap();
        assert_eq!(out0.frame_number, 100);

        // Skip frame 101 (e.g. temporal layer 1 dropped for a low-bandwidth subscriber).
        rw.skip_frame(101);

        // Frame 102 maps to outgoing 101.
        let dd2 = DependencyDescriptor::from_template(&structure, 0, 102).unwrap();
        let mut p2 = packet_with_dd(ext_id, &dd2, &structure);
        let out2 = rw.rewrite_packet(&mut p2, ext_id, false).unwrap();
        assert_eq!(out2.frame_number, 101);

        // Switch to a new simulcast stream starting at incoming frame 5000 -> outgoing 102!
        let mut dd_sw = DependencyDescriptor::from_template(&structure, 0, 5000).unwrap();
        dd_sw.attached_structure = Some(structure.clone());
        let mut p_sw = packet_with_dd(ext_id, &dd_sw, &structure);
        let out_sw = rw.rewrite_packet(&mut p_sw, ext_id, true).unwrap();
        assert_eq!(out_sw.frame_number, 102);

        // Verify the bytes on the wire carry frame_number = 102.
        let raw = p_sw.header.get_extension(ext_id).unwrap();
        let (_, _, _, wire_fn) = DependencyDescriptor::unmarshal_mandatory(&raw).unwrap();
        assert_eq!(wire_fn, 102);
    }
}
