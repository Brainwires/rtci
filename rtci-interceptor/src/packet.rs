use shared::TransportMessage;
use std::any::Any;
use std::sync::Arc;

/// RTP/RTCP Packet
///
/// An enum representing either an RTP or RTCP packet that can be processed
/// by interceptors in the chain.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Packet {
    /// RTP (Real-time Transport Protocol) packet containing media data
    Rtp(rtp::Packet),
    /// RTCP (RTP Control Protocol) packets for feedback and statistics.
    ///
    /// # An empty vector is reserved
    ///
    /// `Packet::Rtcp(vec![])` means **carrier** and nothing else: a packet that exists only to
    /// carry [`PacketMeta`] (a control message in its [`Extras`]) when no real packet is going
    /// the same way. `rtci`'s handler reads what it carries and then drops it, so it never
    /// reaches the wire or the application.
    ///
    /// An interceptor must therefore never emit an empty compound packet meaning anything else —
    /// it would be discarded with no error and no trace. Generators that build from a
    /// variable-length list return early when that list is empty rather than emitting nothing-shaped
    /// output; `rtci-interceptor/tests/empty_rtcp_is_reserved.rs` holds them to it.
    Rtcp(Vec<Box<dyn rtcp::Packet>>),
}

/// What the interceptors know about a packet, carried with it through the chain.
///
/// # Why it rides with the packet
///
/// Because it has to survive the journey. An interceptor that queues a packet and emits it later
/// puts it back on the belt *behind* itself, where every interceptor ahead sees it again — so what
/// was learned about that packet has to travel with it or be worked out twice. A side channel
/// cannot manage that: it has no way to say *which* packet it refers to once the packet has been
/// held, reordered or duplicated.
///
/// # Typed facts, and [`Extras`] for the rest
///
/// The facts the built-in interceptors attach to packets are fields: the RTP session the packet
/// travels in, [`PacketFlags`], where a retransmission arrived from, its transport-wide sequence
/// number and its probe cluster. Reading one is a field access, and a packet that carries
/// nothing else allocates nothing for them. Anything else (an application's own marks, and the
/// built-in control messages until they move to a control lane of their own) goes in
/// [`extras`](Self::extras), reached by type.
///
/// # When there is no packet to ride
///
/// A connection-level fact — a bandwidth estimate, a keyframe request from the application — often
/// needs to travel when no media is going that way. The carrier for those is an RTCP packet with an
/// empty payload, [`Packet::Rtcp(vec![])`](Packet::Rtcp), which is inert to every interceptor that
/// does not look for what it carries and is dropped at the crate boundary once that is read.
/// That makes an empty compound RTCP packet **reserved**: see [`Packet::Rtcp`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PacketMeta {
    /// The RTP session (the transport) the packet travels in, when it has been told one
    /// ([`RtpSession`](crate::RtpSession)); [`NO_SESSION`] when not. Four bytes rather than an
    /// `Option<usize>`'s sixteen: every hop moves the packet.
    session: u32,
    /// Yes-or-no facts: a retransmission, rebuilt by FEC, for the application, a FEC repair.
    pub flags: PacketFlags,
    /// For an inbound packet that arrived as an RTX retransmission (RFC 4588) and was rewritten
    /// into the original before the chain: the RTX stream's SSRC and sequence number, the ones
    /// it had on the wire.
    ///
    /// The chain sees the original packet, so a NACK generator stops asking for it and a jitter
    /// buffer slots it in. What the *network* delivered is another matter: reception statistics
    /// count this arrival on the RTX stream, not on the stream it repairs, which keeps a receiver
    /// report's loss figures those of the path (RFC 4588 section 3).
    pub rtx_origin: Option<Retransmitted>,
    /// The transport-wide sequence number (transport-cc) the TWCC sender stamped the packet
    /// with, so that what reads it wire-ward of the sender need not parse the extension again.
    pub twcc_seq: Option<u16>,
    /// The probe cluster the pacer released the packet in, on its way to the wire.
    pub probe_cluster: Option<u32>,
    /// Everything else, by type.
    pub extras: Extras,
}

/// [`PacketMeta::session`] when the packet has been told none.
const NO_SESSION: u32 = u32::MAX;

impl Default for PacketMeta {
    fn default() -> Self {
        Self {
            session: NO_SESSION,
            flags: PacketFlags::NONE,
            rtx_origin: None,
            twcc_seq: None,
            probe_cluster: None,
            extras: Extras::new(),
        }
    }
}

impl PacketMeta {
    /// Nothing known.
    pub fn new() -> Self {
        Self::default()
    }

    /// The RTP session the packet travels in, if it has been told one.
    pub fn session(&self) -> Option<usize> {
        (self.session != NO_SESSION).then_some(self.session as usize)
    }

    /// Tags the packet with RTP session `session` (or with none).
    ///
    /// # Panics
    ///
    /// When `session` is `u32::MAX` or more: a session is a transport of one peer connection,
    /// numbered from zero.
    pub fn set_session(&mut self, session: Option<usize>) {
        self.session = match session {
            Some(session) => u32::try_from(session)
                .ok()
                .filter(|session| *session != NO_SESSION)
                .expect("an RTP session number below u32::MAX"),
            None => NO_SESSION,
        };
    }

    /// Whether the packet carries nothing beyond its session: no flag, no field, no extra. The
    /// session is routing, not something for anyone to act on, so a carrier that holds only
    /// that carries nothing.
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
            && self.rtx_origin.is_none()
            && self.twcc_seq.is_none()
            && self.probe_cluster.is_none()
            && self.extras.is_empty()
    }
}

/// An inbound packet that arrived as an RTX retransmission (RFC 4588): the stream and sequence
/// number it had on the wire ([`PacketMeta::rtx_origin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Retransmitted {
    /// The SSRC of the retransmission stream the packet arrived on.
    pub ssrc: u32,
    /// Its sequence number in that stream.
    pub sequence_number: u16,
}

/// Yes-or-no facts about a packet ([`PacketMeta::flags`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PacketFlags(u16);

impl PacketFlags {
    /// None.
    pub const NONE: Self = Self(0);

    /// Rebuilt by FEC rather than received: these bytes never arrived on the wire.
    ///
    /// Not needed by the NACK generator, despite the obvious guess. The FEC decoder is wire-ward of
    /// it, so a rebuilt packet reaches the generator on the read walk like any other arrival and
    /// fills the gap in its receive log — there is nothing left to ask for, by ordering rather than
    /// by inspection. `tests/flexfec_receive.rs` pins that.
    ///
    /// It matters to anything that must distinguish *arrived* from *present*: an arrival recorder
    /// telling the remote a packet turned up, when in fact it was lost and rebuilt here, overstates
    /// what the path delivered.
    pub const RECOVERED_BY_FEC: Self = Self(1 << 0);

    /// A retransmission answering a NACK, not a first transmission.
    ///
    /// Still new bytes on the wire, which is why a send history has to count it — counting it as
    /// an original tells a bandwidth estimator the path is carrying less than it is.
    pub const RETRANSMISSION: Self = Self(1 << 1);

    /// Inbound RTCP an interceptor has decided the application should see.
    ///
    /// [`NoopInterceptor`](crate::NoopInterceptor) ends the inbound RTCP path unless the packet
    /// carries this, which makes forwarding a per-packet judgement by whichever interceptor is
    /// qualified to make it, rather than a chain-wide setting. An SFU relaying keyframe requests
    /// marks those and leaves the receiver reports its own chain is acting on alone; a chain-wide
    /// switch could only offer all of it or none.
    ///
    /// Usually set by an interceptor the application supplies, since the application is what
    /// knows which packets it can act on. Setting it is the only way past the terminus:
    /// re-emitting a copy does not work, because what an interceptor emits from `poll_read` rejoins
    /// the belt *behind* itself, where the terminus is still ahead of it.
    pub const DELIVER_TO_APPLICATION: Self = Self(1 << 2);

    /// An inbound RTP packet that carried only FEC in a RED stream (was `UlpfecRepair`).
    ///
    /// Such a packet has a sequence number of the media stream. Whoever counts the stream's
    /// sequence numbers must see that number as received: the interceptors application-ward of the
    /// FEC decoder (the NACK generator, the receiver report, the arrival recorders), and the
    /// receiver that puts frames together, for which a number that never arrives is a missing
    /// media packet (a frame with one inside it is never complete; one between two frames is
    /// waited for). So the packet is passed on, with its payload removed and
    /// this flag set, instead of being swallowed. It is not media: it goes on as a packet
    /// **without a payload**, under the payload type of the stream's media (the primary block of
    /// the last media packet; the FEC payload type before any media arrived), with the FEC
    /// packet's sequence number, timestamp and no marker. That is what a padding packet of
    /// libwebrtc's looks like, and what libwebrtc's own receiver makes of a FEC packet
    /// (`video/rtp_video_stream_receiver2.cc:1603-1612` at a222406d, "Notify video_receiver about
    /// received FEC packets to avoid NACKing these packets": `NotifyReceiverOfEmptyPacket`, which
    /// is `PacketBuffer::InsertPadding` and the NACK module's `OnReceivedPacket`, `:1622-1637`).
    /// `rtci`'s peer connection delivers it to the application so; an application driving a chain
    /// itself can tell it by this flag.
    pub const FEC_REPAIR: Self = Self(1 << 3);

    /// Whether every flag of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any flag of `other` is set.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Sets the flags of `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears the flags of `other`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// The flags as bits (for logging and tests).
    pub const fn bits(self) -> u16 {
        self.0
    }
}

impl std::ops::BitOr for PacketFlags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOrAssign for PacketFlags {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl std::fmt::Debug for PacketFlags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: [(PacketFlags, &str); 4] = [
            (PacketFlags::RECOVERED_BY_FEC, "RECOVERED_BY_FEC"),
            (PacketFlags::RETRANSMISSION, "RETRANSMISSION"),
            (
                PacketFlags::DELIVER_TO_APPLICATION,
                "DELIVER_TO_APPLICATION",
            ),
            (PacketFlags::FEC_REPAIR, "FEC_REPAIR"),
        ];
        let mut set = f.debug_set();
        for (flag, name) in NAMES {
            if self.contains(flag) {
                set.entry(&format_args!("{name}"));
            }
        }
        set.finish()
    }
}

/// A value an interceptor or the application attaches to a packet, reached by its type.
pub type Extra = Arc<dyn Any + Send + Sync>;

/// What a packet carries beyond its typed facts ([`PacketMeta::extras`]): values of any type,
/// in the order they were attached, reached by type.
///
/// Empty, it allocates nothing — and most packets carry nothing here. Each value is behind an
/// `Arc`, so a packet stays cheap to clone: the NACK responder clones into its send buffer and
/// the FEC encoder into its block, and neither should deep-copy an application's value. Lookup
/// is a linear scan of a handful of pointers, cheaper than hashing.
///
/// Several values of one type may ride together; [`get`](Self::get) finds the first.
#[derive(Clone, Default)]
pub struct Extras(Option<Box<[Extra]>>);

impl Extras {
    /// Nothing.
    pub const fn new() -> Self {
        Self(None)
    }

    /// Whether nothing is attached.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// How many values are attached.
    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |values| values.len())
    }

    /// The values, in the order they were attached.
    pub fn iter(&self) -> std::slice::Iter<'_, Extra> {
        self.0.as_deref().unwrap_or(&[]).iter()
    }

    /// Attaches `value` after what is there.
    pub fn add<T: Any + Send + Sync>(&mut self, value: T) {
        self.add_arc(Arc::new(value));
    }

    /// Attaches a value already behind an `Arc` (one read off another packet, say).
    pub fn add_arc(&mut self, value: Extra) {
        let mut values = self.0.take().map(Vec::from).unwrap_or_default();
        values.reserve_exact(1);
        values.push(value);
        self.0 = Some(values.into_boxed_slice());
    }

    /// The first value of type `T`.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.iter().find_map(|value| value.downcast_ref::<T>())
    }

    /// Every value of type `T`, in the order they were attached.
    pub fn all<T: Any + Send + Sync>(&self) -> impl Iterator<Item = &T> {
        self.iter().filter_map(|value| value.downcast_ref::<T>())
    }

    /// Changes every value of type `T` in place: one shared with another packet (a clone of
    /// this one) is copied first, so the other keeps its own.
    pub fn update<T: Any + Send + Sync + Clone>(&mut self, mut change: impl FnMut(&mut T)) {
        let Some(values) = self.0.as_mut() else {
            return;
        };
        for slot in values.iter_mut() {
            if !slot.is::<T>() {
                continue;
            }
            if Arc::get_mut(slot).is_none() {
                let own: Option<Extra> = slot
                    .downcast_ref::<T>()
                    .map(|shared| Arc::new(shared.clone()) as Extra);
                if let Some(own) = own {
                    *slot = own;
                }
            }
            if let Some(value) = Arc::get_mut(slot).and_then(|value| value.downcast_mut::<T>()) {
                change(value);
            }
        }
    }

    /// Whether a value of type `T` is attached.
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        self.iter().any(|value| value.is::<T>())
    }

    /// Takes every value of type `T` off; whether there was one.
    pub fn remove<T: Any + Send + Sync>(&mut self) -> bool {
        let before = self.len();
        self.retain(|value| !value.is::<T>());
        self.len() != before
    }

    /// Keeps only the values `keep` says yes to, in order.
    pub fn retain(&mut self, mut keep: impl FnMut(&(dyn Any + Send + Sync)) -> bool) {
        let Some(values) = self.0.take() else {
            return;
        };
        if values.iter().all(|value| keep(value.as_ref())) {
            self.0 = Some(values);
            return;
        }
        let kept: Vec<Extra> = Vec::from(values)
            .into_iter()
            .filter(|value| keep(value.as_ref()))
            .collect();
        self.0 = (!kept.is_empty()).then(|| kept.into_boxed_slice());
    }

    /// The values from position `at` on, taken off.
    pub fn split_off(&mut self, at: usize) -> Extras {
        if at >= self.len() {
            return Extras::new();
        }
        let mut head = self.0.take().map(Vec::from).unwrap_or_default();
        let tail = head.split_off(at);
        self.0 = (!head.is_empty()).then(|| head.into_boxed_slice());
        Extras((!tail.is_empty()).then(|| tail.into_boxed_slice()))
    }

    /// The first `len` values kept, the rest taken off.
    pub fn truncate(&mut self, len: usize) {
        drop(self.split_off(len));
    }

    /// The position of the first value of type `T`.
    pub fn position<T: Any + Send + Sync>(&self) -> Option<usize> {
        self.iter().position(|value| value.is::<T>())
    }
}

impl std::fmt::Debug for Extras {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The values are `dyn Any`, which is not `Debug`.
        write!(f, "Extras({})", self.len())
    }
}

/// The congestion controller's estimate, in bits per second, carried in [`Extras`].
///
/// Rides outbound so the pacer reads it on the way past. A bitrate is connection state rather
/// than a property of the packet carrying it — it travels this way because with no event
/// channel there is nowhere else for it to go.
///
/// **Zero means pause**: produce nothing until the next target. The pacer hands zero
/// application-ward while its queue would take half its queue time bound or more to drain
/// (`PacerPause` carries the controller's own target for the interceptors that need it);
/// an encoder skips the frames captured meanwhile and resumes with the next target, without
/// a key frame (nothing it encoded was lost). See "Pausing the source" on `PacerInterceptor`.
///
/// What the application writes has to keep to this target. One that does not hear it
/// otherwise hears it from the pacer: media that waited the pacer's queue time bound is
/// discarded whole frames at a time, announced as [`PacerDiscard`](crate::PacerDiscard)
/// on the read leg (`RTCPeerConnectionEvent::OnPacerDiscard` in the peer connection) with a
/// key-frame request for the stream: **your source is above the target**.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetBitrateChanged {
    /// The new target, in bits per second.
    pub bits_per_second: f64,
}

/// A packet together with what the interceptors have learned about it.
#[derive(Clone, Debug)]
pub struct AttributedPacket {
    /// What the interceptors have learned about the packet on the way.
    pub meta: PacketMeta,
    /// The packet itself.
    pub packet: Packet,
}

impl AttributedPacket {
    /// A packet with nothing attached.
    pub fn new(packet: Packet) -> Self {
        Self {
            meta: PacketMeta::default(),
            packet,
        }
    }

    /// Sets `flags`, taking ownership — for building a packet in one expression.
    pub fn with_flags(mut self, flags: PacketFlags) -> Self {
        self.meta.flags.insert(flags);
        self
    }

    /// Whether every flag of `flags` is set.
    pub fn has_flags(&self, flags: PacketFlags) -> bool {
        self.meta.flags.contains(flags)
    }

    /// Tags the packet with RTP session `session`, taking ownership.
    pub fn with_session(mut self, session: usize) -> Self {
        self.meta.set_session(Some(session));
        self
    }

    /// Attaches `value` to [`extras`](PacketMeta::extras), taking ownership — for building a
    /// packet in one expression.
    pub fn with_custom<T: Any + Send + Sync>(mut self, value: T) -> Self {
        self.meta.extras.add(value);
        self
    }

    /// Attaches `value` to [`extras`](PacketMeta::extras).
    ///
    /// Attaching the same type twice is allowed; [`custom`](Self::custom) finds the first.
    pub fn add_custom<T: Any + Send + Sync>(&mut self, value: T) -> &mut Self {
        self.meta.extras.add(value);
        self
    }

    /// Attaches a value already behind an `Arc` to [`extras`](PacketMeta::extras), taking
    /// ownership.
    pub fn with_extra(mut self, value: Extra) -> Self {
        self.meta.extras.add_arc(value);
        self
    }

    /// Attaches a value already behind an `Arc` to [`extras`](PacketMeta::extras).
    pub fn add_extra(&mut self, value: Extra) -> &mut Self {
        self.meta.extras.add_arc(value);
        self
    }

    /// Records where a retransmission arrived from ([`PacketMeta::rtx_origin`]), taking
    /// ownership.
    pub fn with_rtx_origin(mut self, origin: Retransmitted) -> Self {
        self.meta.rtx_origin = Some(origin);
        self
    }

    /// The first value of type `T` in [`extras`](PacketMeta::extras), if this packet carries one.
    pub fn custom<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.meta.extras.get::<T>()
    }
}

impl From<Packet> for AttributedPacket {
    fn from(packet: Packet) -> Self {
        Self::new(packet)
    }
}

/// Tagged packet with transport metadata.
///
/// A [`TransportMessage`] wrapping a [`Packet`], which includes transport-level
/// context such as source/destination addresses and protocol information.
/// This is the primary message type passed through interceptor chains.
pub type TaggedPacket = TransportMessage<AttributedPacket>;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Mark(u32);

    #[derive(Debug, Clone, PartialEq)]
    struct Other;

    #[test]
    fn extras_keep_the_order_and_find_the_first_of_a_type() {
        let mut extras = Extras::new();
        assert!(extras.is_empty());
        assert_eq!(extras.get::<Mark>(), None);
        extras.add(Mark(1));
        extras.add(Other);
        extras.add(Mark(2));
        assert_eq!(extras.len(), 3);
        assert_eq!(extras.get::<Mark>(), Some(&Mark(1)));
        assert_eq!(
            extras.all::<Mark>().cloned().collect::<Vec<_>>(),
            [Mark(1), Mark(2)]
        );
        assert_eq!(extras.position::<Other>(), Some(1));
        assert!(extras.contains::<Other>());
    }

    #[test]
    fn extras_remove_retain_split_and_truncate() {
        let mut extras = Extras::new();
        extras.add(Mark(1));
        extras.add(Other);
        extras.add(Mark(2));
        assert!(extras.remove::<Mark>());
        assert!(!extras.remove::<Mark>());
        assert_eq!(extras.len(), 1);
        extras.retain(|value| !value.is::<Other>());
        assert!(extras.is_empty(), "nothing left is nothing held");

        extras.add(Mark(1));
        extras.add(Other);
        extras.add(Mark(2));
        let tail = extras.split_off(1);
        assert_eq!(extras.len(), 1);
        assert_eq!(tail.len(), 2);
        assert_eq!(tail.get::<Mark>(), Some(&Mark(2)));
        assert!(extras.split_off(5).is_empty());
        let mut tail = tail;
        tail.truncate(0);
        assert!(tail.is_empty());
    }

    /// A value shared with a clone of the packet is copied before it changes: the clone keeps
    /// what it had.
    #[test]
    fn an_update_leaves_a_clone_as_it_was() {
        let mut extras = Extras::new();
        extras.add(TargetBitrateChanged {
            bits_per_second: 1_000.0,
        });
        let kept = extras.clone();
        extras.update::<TargetBitrateChanged>(|target| target.bits_per_second /= 2.0);
        assert_eq!(
            extras
                .get::<TargetBitrateChanged>()
                .map(|t| t.bits_per_second),
            Some(500.0)
        );
        assert_eq!(
            kept.get::<TargetBitrateChanged>()
                .map(|t| t.bits_per_second),
            Some(1_000.0)
        );
        // Held alone, it changes in place.
        extras.update::<TargetBitrateChanged>(|target| target.bits_per_second = 0.0);
        assert_eq!(
            extras
                .get::<TargetBitrateChanged>()
                .map(|t| t.bits_per_second),
            Some(0.0)
        );
    }

    #[test]
    fn the_session_is_routing_not_content() {
        let mut meta = PacketMeta::new();
        assert_eq!(meta.session(), None);
        assert!(meta.is_empty());
        meta.set_session(Some(3));
        assert_eq!(meta.session(), Some(3));
        assert!(
            meta.is_empty(),
            "a packet carrying only its session carries nothing"
        );
        meta.set_session(None);
        assert_eq!(meta.session(), None);
        meta.set_session(Some(0));
        assert_eq!(meta.session(), Some(0));

        for fill in [
            |meta: &mut PacketMeta| meta.flags.insert(PacketFlags::RETRANSMISSION),
            |meta: &mut PacketMeta| {
                meta.rtx_origin = Some(Retransmitted {
                    ssrc: 1,
                    sequence_number: 2,
                })
            },
            |meta: &mut PacketMeta| meta.twcc_seq = Some(7),
            |meta: &mut PacketMeta| meta.probe_cluster = Some(1),
            |meta: &mut PacketMeta| meta.extras.add(Other),
        ] {
            let mut meta = PacketMeta::new();
            fill(&mut meta);
            assert!(!meta.is_empty());
        }
    }

    #[test]
    fn flags_combine() {
        let mut flags = PacketFlags::NONE;
        assert!(flags.is_empty());
        flags.insert(PacketFlags::RETRANSMISSION);
        flags |= PacketFlags::FEC_REPAIR;
        assert!(flags.contains(PacketFlags::RETRANSMISSION | PacketFlags::FEC_REPAIR));
        assert!(!flags.contains(PacketFlags::RECOVERED_BY_FEC));
        assert!(flags.intersects(PacketFlags::RECOVERED_BY_FEC | PacketFlags::FEC_REPAIR));
        flags.remove(PacketFlags::RETRANSMISSION);
        assert_eq!(flags, PacketFlags::FEC_REPAIR);
        assert_eq!(format!("{flags:?}"), "{FEC_REPAIR}");
    }

    #[test]
    fn a_packet_is_built_in_one_expression() {
        let packet = AttributedPacket::new(Packet::Rtcp(vec![]))
            .with_flags(PacketFlags::DELIVER_TO_APPLICATION)
            .with_session(2)
            .with_custom(Mark(9))
            .with_rtx_origin(Retransmitted {
                ssrc: 5,
                sequence_number: 6,
            });
        assert!(packet.has_flags(PacketFlags::DELIVER_TO_APPLICATION));
        assert_eq!(packet.meta.session(), Some(2));
        assert_eq!(packet.custom::<Mark>(), Some(&Mark(9)));
        assert_eq!(packet.meta.rtx_origin.map(|origin| origin.ssrc), Some(5));
    }
}
