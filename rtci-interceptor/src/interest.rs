//! Which packets an interceptor acts on, so a chain can carry the rest past it.

use crate::Packet;

/// The kinds of packet, on each leg, an interceptor acts on ([`Interceptor::interest`]).
///
/// A packet has one kind on the leg it travels: RTP, RTCP, or an attribute carrier (an empty
/// compound RTCP packet, see [`Packet::Rtcp`]). An interceptor *acts on* a packet when handing
/// it in could change anything: the packet, its attributes, the interceptor's state, what it
/// hands out or when. Reading an attribute off a packet is acting on it.
///
/// [`Interceptor::interest`]: crate::Interceptor::interest
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Interest(u8);

impl Interest {
    /// No packet on either leg.
    pub const NONE: Self = Self(0);
    /// RTP on the read leg (network to application).
    pub const READ_RTP: Self = Self(1);
    /// Non-empty compound RTCP on the read leg.
    pub const READ_RTCP: Self = Self(1 << 1);
    /// Attribute carriers (empty compound RTCP) on the read leg.
    pub const READ_CARRIER: Self = Self(1 << 2);
    /// RTP on the write leg (application to network).
    pub const WRITE_RTP: Self = Self(1 << 3);
    /// Non-empty compound RTCP on the write leg.
    pub const WRITE_RTCP: Self = Self(1 << 4);
    /// Attribute carriers (empty compound RTCP) on the write leg.
    pub const WRITE_CARRIER: Self = Self(1 << 5);
    /// Every kind on the read leg.
    pub const READ: Self = Self(0b000_111);
    /// Every kind on the write leg.
    pub const WRITE: Self = Self(0b111_000);
    /// Every packet on both legs: what an interceptor acts on unless it says otherwise.
    pub const ALL: Self = Self(0b111_111);

    /// Both sets of kinds.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every kind in `other` is in this one.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether this and `other` have a kind in common.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The one kind `packet` is on the write leg (`write`) or the read leg.
    pub fn of(packet: &Packet, write: bool) -> Self {
        let kind = match packet {
            Packet::Rtp(_) => 0,
            Packet::Rtcp(packets) if packets.is_empty() => 2,
            Packet::Rtcp(_) => 1,
        };
        Self(1 << (kind + if write { 3 } else { 0 }))
    }
}

impl Default for Interest {
    /// [`Interest::ALL`].
    fn default() -> Self {
        Self::ALL
    }
}

impl std::ops::BitOr for Interest {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl std::ops::BitOrAssign for Interest {
    fn bitor_assign(&mut self, other: Self) {
        *self = self.union(other);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_packet_has_one_kind_per_leg() {
        let rtp = Packet::Rtp(rtp::Packet::default());
        let carrier = Packet::Rtcp(vec![]);
        let rtcp = Packet::Rtcp(vec![Box::new(
            rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication::default(),
        )]);
        assert_eq!(Interest::of(&rtp, false), Interest::READ_RTP);
        assert_eq!(Interest::of(&rtcp, false), Interest::READ_RTCP);
        assert_eq!(Interest::of(&carrier, false), Interest::READ_CARRIER);
        assert_eq!(Interest::of(&rtp, true), Interest::WRITE_RTP);
        assert_eq!(Interest::of(&rtcp, true), Interest::WRITE_RTCP);
        assert_eq!(Interest::of(&carrier, true), Interest::WRITE_CARRIER);
        assert_eq!(Interest::READ | Interest::WRITE, Interest::ALL);
        assert!(Interest::ALL.contains(Interest::WRITE_CARRIER));
        assert!(!Interest::READ.intersects(Interest::WRITE));
        assert_eq!(Interest::default(), Interest::ALL);
    }
}
