//! Multi-room, multi-publisher SFU routing state (`RoomManager`, `Room`).
//!
//! Organizes independent rooms with arbitrary numbers of simultaneous publishers, selective
//! per-subscriber track subscriptions, active-speaker detection, automatic Last-N video
//! forwarding, Dynacast publisher layer pause/resume directives, single-SSRC SVC routing
//! (`SvcLayerRouter` + `DecodeTargetSelector`), multi-track BWE allocation, and zero-downtime
//! SFU node draining / live participant migration. Pure sans-I/O state machine with zero
//! runtime or I/O dependencies.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use rtci::rtcp::transport_feedbacks::pause_resume::{PauseResume, PauseResumeEntry};
use rtci::rtp;
use rtci::rtp::codec::dependency_descriptor::{
    DecodeTargetSelector, DependencyDescriptor, DependencyDescriptorReader,
};
use rtci::rtp::extension::audio_level_extension::AudioLevelExtension;
use rtci::rtp_transceiver::rtp_sender::RtpCodecKind;

use crate::bwe::{
    BandwidthAllocator, BweAllocatorConfig, TrackAllocation, TrackOffer, TrackPriority,
};
use crate::layers::{
    Decision, Layer, LayerPolicy, LayerRates, SubscriberLayers, SvcLayer, SvcLayerRouter, SvcTarget,
};
use crate::rewrite::{CodecRewriter, StreamRewriter};
use crate::speaker::{ActiveSpeakerDetector, SpeakerChange, SpeakerConfig};
use crate::vp9::Vp9Ids;

/// Unique room identifier.
pub type RoomId = String;
/// Unique participant identifier within a room.
pub type ParticipantId = String;
/// Unique published track identifier within a room.
pub type TrackId = String;

/// Default hold-down delay before Dynacast emits [`PublisherLayerDirective::PauseLayer`]
/// after active subscriber demand for a simulcast layer drops to zero.
pub const DEFAULT_DYNACAST_PAUSE_DELAY: Duration = Duration::from_secs(3);

/// Errors returned by draining-aware [`RoomManager`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RoomError {
    /// The SFU node is draining (or already drained) and rejects new room joins.
    #[error("SFU node is draining (target_node={target_node:?})")]
    NodeDraining {
        /// Optional target SFU node identifier / URL to redirect the joining participant to.
        target_node: Option<String>,
    },
}

/// Lifecycle state of an SFU node drain managed by [`RoomManager`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DrainState {
    /// Accepting new room joins and routing media normally.
    #[default]
    Active,
    /// Rejecting new room joins and migrating active participants off this node.
    Draining {
        /// Optional target SFU node identifier / URL to steer migrating peers toward.
        target_node: Option<String>,
        /// Monotonic timestamp when draining started.
        started_at: Instant,
        /// Optional deadline by which migration should complete.
        deadline: Option<Instant>,
    },
    /// All active participants have departed; the node is safe to shut down cleanly.
    Drained,
}

/// Progress snapshot returned by [`RoomManager::drain_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainStatus {
    /// Current drain lifecycle state.
    pub state: DrainState,
    /// Number of rooms that still have at least one active participant.
    pub remaining_rooms: usize,
    /// Number of active participants still connected across all rooms.
    pub remaining_peers: usize,
    /// Cumulative number of participants that have departed since draining started.
    pub migrated_peers: usize,
}

/// Role of a migrating participant, used to order migration so receivers reconnect seamlessly
/// before publishers shift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum MigrationRole {
    /// Participant publishes no tracks (subscriber-only or idle); migrated first.
    Subscriber,
    /// Participant publishes one or more tracks; migrated after subscribers.
    Publisher,
}

/// Client-side reconnection action requested for a migrating participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MigrationAction {
    /// Reconnect to the target SFU node using an ICE restart / fresh signaling session.
    ReconnectWithIceRestart,
}

/// Structured migration directive emitted by [`RoomManager::begin_drain`] for each active peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationDirective {
    /// Room the participant belongs to.
    pub room_id: RoomId,
    /// Participant identifier within the room.
    pub peer_id: ParticipantId,
    /// Optional target SFU node identifier / endpoint to reconnect to.
    pub target_node: Option<String>,
    /// Whether this participant is a subscriber-only peer or a publisher.
    pub role: MigrationRole,
    /// Track IDs currently published by this participant (sorted).
    pub published_tracks: Vec<TrackId>,
    /// Track IDs this participant is currently subscribed to (sorted).
    pub subscriptions: Vec<TrackId>,
    /// Recommended migration action.
    pub action: MigrationAction,
}

/// Dynacast directive instructing a publisher (via RFC 7728 RTCP `PAUSE`/`RESUME` or signaling)
/// to pause or resume encoding/uploading a simulcast layer based on live subscriber demand.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PublisherLayerDirective {
    /// Subscriber demand for `(track_id, rid)` remained zero for the configured hold-down
    /// period; the publisher may pause this simulcast layer.
    PauseLayer {
        /// Publisher participant ID.
        publisher_id: ParticipantId,
        /// Published track ID.
        track_id: TrackId,
        /// Simulcast RID (`""` for single-layer).
        rid: String,
        /// Most recently observed or registered RTP SSRC for this layer, if known.
        ssrc: Option<u32>,
    },
    /// Subscriber demand for a previously paused `(track_id, rid)` returned (`0 -> 1`); the
    /// publisher should resume encoding and sending this simulcast layer.
    ResumeLayer {
        /// Publisher participant ID.
        publisher_id: ParticipantId,
        /// Published track ID.
        track_id: TrackId,
        /// Simulcast RID (`""` for single-layer).
        rid: String,
        /// Most recently observed or registered RTP SSRC for this layer, if known.
        ssrc: Option<u32>,
    },
}

impl PublisherLayerDirective {
    /// Returns the publisher participant ID targeted by this directive.
    #[must_use]
    pub fn publisher_id(&self) -> &str {
        match self {
            Self::PauseLayer { publisher_id, .. } | Self::ResumeLayer { publisher_id, .. } => {
                publisher_id
            }
        }
    }

    /// Returns the published track ID targeted by this directive.
    #[must_use]
    pub fn track_id(&self) -> &str {
        match self {
            Self::PauseLayer { track_id, .. } | Self::ResumeLayer { track_id, .. } => track_id,
        }
    }

    /// Returns the simulcast RID targeted by this directive.
    #[must_use]
    pub fn rid(&self) -> &str {
        match self {
            Self::PauseLayer { rid, .. } | Self::ResumeLayer { rid, .. } => rid,
        }
    }

    /// Returns the layer's RTP SSRC, if known.
    #[must_use]
    pub fn ssrc(&self) -> Option<u32> {
        match self {
            Self::PauseLayer { ssrc, .. } | Self::ResumeLayer { ssrc, .. } => *ssrc,
        }
    }

    /// Converts this directive into an RFC 7728 RTCP [`PauseResume`] feedback packet targeting
    /// the layer's SSRC, or returns `None` if no SSRC has been observed or registered yet.
    #[must_use]
    pub fn to_rtcp_pause_resume(&self, sender_ssrc: u32, pause_id: u16) -> Option<PauseResume> {
        let entry = match self {
            Self::PauseLayer { ssrc: Some(s), .. } => PauseResumeEntry::pause(*s, pause_id),
            Self::ResumeLayer { ssrc: Some(s), .. } => PauseResumeEntry::resume(*s, pause_id),
            Self::PauseLayer { ssrc: None, .. } | Self::ResumeLayer { ssrc: None, .. } => {
                return None;
            }
        };
        Some(PauseResume {
            sender_ssrc,
            entries: vec![entry],
        })
    }
}

/// Groups a slice of [`PublisherLayerDirective`]s with known SSRCs by publisher ID into RFC 7728
/// RTCP [`PauseResume`] feedback packets, incrementing `next_pause_id` for each entry.
///
/// Directives whose `ssrc` is `None` are skipped (callers should deliver those over out-of-band
/// signaling or register SSRCs via [`Room::set_track_layer_ssrc`] / [`Room::ingest_rtp`]).
pub fn directives_to_pause_resume_rtcp(
    sender_ssrc: u32,
    directives: &[PublisherLayerDirective],
    next_pause_id: &mut u16,
) -> Vec<(ParticipantId, PauseResume)> {
    let mut grouped: BTreeMap<ParticipantId, Vec<PauseResumeEntry>> = BTreeMap::new();
    for dir in directives {
        let entry = match dir {
            PublisherLayerDirective::PauseLayer { ssrc: Some(s), .. } => {
                let id = *next_pause_id;
                *next_pause_id = next_pause_id.wrapping_add(1);
                PauseResumeEntry::pause(*s, id)
            }
            PublisherLayerDirective::ResumeLayer { ssrc: Some(s), .. } => {
                let id = *next_pause_id;
                *next_pause_id = next_pause_id.wrapping_add(1);
                PauseResumeEntry::resume(*s, id)
            }
            PublisherLayerDirective::PauseLayer { ssrc: None, .. }
            | PublisherLayerDirective::ResumeLayer { ssrc: None, .. } => continue,
        };
        grouped
            .entry(dir.publisher_id().to_owned())
            .or_default()
            .push(entry);
    }
    grouped
        .into_iter()
        .map(|(publisher_id, entries)| {
            (
                publisher_id,
                PauseResume {
                    sender_ssrc,
                    entries,
                },
            )
        })
        .collect()
}

/// Configuration for a [`Room`].
///
/// For Last-N video forwarding caps (`max_forwarded_video_tracks`) and Dynacast hold-down tuning
/// (`dynacast_pause_delay`), use [`RoomOptions`] with [`Room::with_options`] /
/// [`RoomManager::with_options`] or [`Room::with_max_forwarded_video_tracks`] /
/// [`Room::with_dynacast_pause_delay`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RoomConfig {
    /// Simulcast/SVC layer selection policy.
    pub layer_policy: LayerPolicy,
    /// RFC 6464 active-speaker detector configuration.
    pub speaker: SpeakerConfig,
    /// Multi-track bandwidth allocation configuration.
    pub bwe: BweAllocatorConfig,
}

/// Extended SemVer-safe configuration for [`Room`] controlling automatic Last-N video
/// forwarding and Dynacast publisher layer hold-down behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RoomOptions {
    /// Optional Last-N cap on simultaneously forwarded video tracks per subscriber
    /// (`None` = unlimited for backwards compatibility). Audio tracks are never capped.
    pub max_forwarded_video_tracks: Option<usize>,
    /// Hold-down delay before Dynacast emits [`PublisherLayerDirective::PauseLayer`] after
    /// subscriber demand for a simulcast layer drops to zero (default: 3 seconds).
    pub dynacast_pause_delay: Duration,
}

impl Default for RoomOptions {
    fn default() -> Self {
        Self {
            max_forwarded_video_tracks: None,
            dynacast_pause_delay: DEFAULT_DYNACAST_PAUSE_DELAY,
        }
    }
}

impl RoomOptions {
    /// Creates default [`RoomOptions`] (unlimited Last-N video tracks, 3 s Dynacast pause
    /// hold-down).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the Last-N maximum simultaneously forwarded video tracks per subscriber.
    #[must_use]
    pub fn with_max_forwarded_video_tracks(mut self, max_tracks: Option<usize>) -> Self {
        self.max_forwarded_video_tracks = max_tracks;
        self
    }

    /// Sets the Dynacast pause hold-down delay before emitting
    /// [`PublisherLayerDirective::PauseLayer`].
    #[must_use]
    pub fn with_dynacast_pause_delay(mut self, delay: Duration) -> Self {
        self.dynacast_pause_delay = delay;
        self
    }
}

/// Metadata for a track published by a participant in a [`Room`].
#[derive(Debug, Clone)]
pub struct PublishedTrack {
    /// Unique track identifier.
    pub track_id: TrackId,
    /// Owner participant ID.
    pub publisher_id: ParticipantId,
    /// Audio or video.
    pub kind: RtpCodecKind,
    /// RTP clock rate (e.g., `48_000` for Opus, `90_000` for video).
    pub clock_rate: u32,
    /// Codec-specific descriptor rewriter mode for subscribers of this track.
    pub codec_rewriter: CodecRewriter,
    /// Whether the publisher has muted this track.
    pub muted: bool,
}

/// Event produced by room state transitions.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RoomEvent {
    /// A participant joined the room.
    ParticipantJoined {
        /// Room identifier.
        room_id: RoomId,
        /// Joining participant ID.
        participant_id: ParticipantId,
    },
    /// A participant left the room.
    ParticipantLeft {
        /// Room identifier.
        room_id: RoomId,
        /// Leaving participant ID.
        participant_id: ParticipantId,
    },
    /// A track was published.
    TrackPublished {
        /// Room identifier.
        room_id: RoomId,
        /// Publisher ID.
        publisher_id: ParticipantId,
        /// Published track ID.
        track_id: TrackId,
        /// Media kind.
        kind: RtpCodecKind,
    },
    /// A track was unpublished.
    TrackUnpublished {
        /// Room identifier.
        room_id: RoomId,
        /// Publisher ID.
        publisher_id: ParticipantId,
        /// Unpublished track ID.
        track_id: TrackId,
    },
    /// Dominant active speaker changed.
    ActiveSpeakerChanged {
        /// Room identifier.
        room_id: RoomId,
        /// Updated speaker ranking.
        change: SpeakerChange,
    },
    /// Dynacast emitted a pause or resume directive for a publisher simulcast layer.
    PublisherLayerDirective {
        /// Room identifier.
        room_id: RoomId,
        /// Pause or resume directive for the publisher.
        directive: PublisherLayerDirective,
    },
    /// Automatic Last-N video selection updated a subscriber's forwarded video track set.
    LastNChanged {
        /// Room identifier.
        room_id: RoomId,
        /// Affected subscriber participant ID.
        subscriber_id: ParticipantId,
        /// Video tracks currently forwarded to this subscriber (sorted).
        active_video_tracks: Vec<TrackId>,
        /// Video tracks currently paused by the Last-N cap for this subscriber (sorted).
        paused_video_tracks: Vec<TrackId>,
    },
}

/// A rewritten RTP packet ready to be sent to a specific subscriber on a specific track.
#[derive(Debug, Clone)]
pub struct ForwardedPacket {
    /// Destination subscriber participant ID.
    pub subscriber_id: ParticipantId,
    /// Source published track ID.
    pub track_id: TrackId,
    /// Rewritten RTP packet.
    pub packet: rtp::Packet,
}

/// A PLI request generated when one or more subscribers need a keyframe for a track layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyframeRequest {
    /// Target publisher participant ID.
    pub publisher_id: ParticipantId,
    /// Target published track ID.
    pub track_id: TrackId,
    /// Target simulcast RID (`""` for single-layer).
    pub rid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DynacastLayerState {
    Active,
    PendingPause { zero_since: Instant },
    Paused,
}

struct TrackState {
    meta: PublishedTrack,
    rates: LayerRates,
    announced_layers: Option<Vec<Layer>>,
    /// Advertised single-SSRC SVC operating points (sorted ascending by bitrate).
    svc_layers: Option<Vec<SvcLayer>>,
    /// Per-track Dependency Descriptor reader for AV1 / generic DD SVC tracks.
    dd_reader: DependencyDescriptorReader,
    /// Most recently observed or explicitly registered RTP SSRC per simulcast RID.
    rid_ssrc: HashMap<String, u32>,
    /// Per-RID Dynacast pause/resume state.
    dynacast: HashMap<String, DynacastLayerState>,
    /// Room-level per-RID last PLI timestamp for coalescing keyframe requests across all
    /// subscribers of this track.
    last_pli: HashMap<String, Instant>,
}

/// Bitflag of active reasons why a [`Subscription`] is currently paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PauseReasons(u8);

impl PauseReasons {
    const USER: Self = Self(1 << 0);
    const BWE: Self = Self(1 << 1);
    const LAST_N: Self = Self(1 << 2);

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) != 0
    }

    fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    fn remove(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }
}

/// Forwarding lifecycle state of a [`Subscription`].
///
/// Enforces two structural invariants:
/// 1. [`Paused`](Self::Paused) always holds a non-empty [`PauseReasons`] mask.
/// 2. `needs_resume_pli` only exists while [`Active`](Self::Active) and is set automatically
///    whenever a video subscription resumes from any pause reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForwardingState {
    Active { needs_resume_pli: bool },
    Paused(PauseReasons),
}

impl ForwardingState {
    fn is_paused(self) -> bool {
        matches!(self, Self::Paused(_))
    }

    fn is_paused_by(self, flag: PauseReasons) -> bool {
        match self {
            Self::Paused(reasons) => reasons.contains(flag),
            Self::Active { .. } => false,
        }
    }

    fn needs_resume_pli(self) -> bool {
        matches!(
            self,
            Self::Active {
                needs_resume_pli: true
            }
        )
    }

    fn clear_resume_pli(&mut self) {
        if let Self::Active { needs_resume_pli } = self {
            *needs_resume_pli = false;
        }
    }

    /// Updates `flag` in the pause mask, returning `(flag_changed, resumed_to_active)`.
    fn set_reason(
        &mut self,
        flag: PauseReasons,
        paused: bool,
        request_pli_on_resume: bool,
    ) -> (bool, bool) {
        if paused {
            match *self {
                Self::Active { .. } => {
                    *self = Self::Paused(flag);
                    (true, false)
                }
                Self::Paused(mut reasons) => {
                    if reasons.contains(flag) {
                        (false, false)
                    } else {
                        reasons.insert(flag);
                        *self = Self::Paused(reasons);
                        (true, false)
                    }
                }
            }
        } else {
            match *self {
                Self::Active { .. } => (false, false),
                Self::Paused(mut reasons) => {
                    if !reasons.contains(flag) {
                        return (false, false);
                    }
                    reasons.remove(flag);
                    if reasons.is_empty() {
                        *self = Self::Active {
                            needs_resume_pli: request_pli_on_resume,
                        };
                        (true, true)
                    } else {
                        *self = Self::Paused(reasons);
                        (true, false)
                    }
                }
            }
        }
    }
}

/// Exclusive per-subscription media routing mode.
///
/// Replaces dual simulcast + SVC fields so audio, simulcast video, and single-SSRC SVC video
/// subscriptions can never mix incompatible control state.
enum RoutingMode {
    Audio,
    Simulcast(SubscriberLayers),
    Svc {
        router: SvcLayerRouter,
        selector: Option<DecodeTargetSelector>,
        initialized: bool,
    },
}

struct Subscription {
    track_id: TrackId,
    priority: TrackPriority,
    forwarding: ForwardingState,
    routing: RoutingMode,
    rewriter: StreamRewriter,
}

impl Subscription {
    fn is_audio(&self) -> bool {
        matches!(self.routing, RoutingMode::Audio)
    }

    fn is_paused(&self) -> bool {
        self.forwarding.is_paused()
    }

    fn is_paused_by(&self, reason: PauseReasons) -> bool {
        self.forwarding.is_paused_by(reason)
    }

    fn set_pause_reason(&mut self, reason: PauseReasons, paused: bool) -> (bool, bool) {
        // Audio tracks structurally cannot be paused by BWE or Last-N.
        if self.is_audio() && reason != PauseReasons::USER {
            return (false, false);
        }
        let was_paused = self.forwarding.is_paused();
        let (changed, resumed) = self.forwarding.set_reason(reason, paused, !self.is_audio());
        if was_paused != self.forwarding.is_paused() {
            self.reset_forwarding_state();
        }
        (changed, resumed)
    }

    fn reset_forwarding_state(&mut self) {
        match &mut self.routing {
            RoutingMode::Audio => {}
            RoutingMode::Simulcast(layers) => layers.reset(),
            RoutingMode::Svc {
                router, selector, ..
            } => {
                router.reset();
                *selector = None;
            }
        }
        self.rewriter.reset_source();
    }

    fn rid_hint(&self) -> String {
        match &self.routing {
            RoutingMode::Audio | RoutingMode::Svc { .. } => String::new(),
            RoutingMode::Simulcast(layers) => layers
                .target()
                .or_else(|| layers.manual())
                .unwrap_or("")
                .to_owned(),
        }
    }
}

struct ParticipantState {
    published: HashSet<TrackId>,
    subscriptions: HashMap<TrackId, Subscription>,
    bwe_estimate: Option<(f64, Instant)>,
}

/// A single multi-publisher SFU room.
pub struct Room {
    id: RoomId,
    config: RoomConfig,
    options: RoomOptions,
    participants: HashMap<ParticipantId, ParticipantState>,
    tracks: HashMap<TrackId, TrackState>,
    speaker: ActiveSpeakerDetector,
    recent_speakers: HashMap<ParticipantId, (Instant, u64)>,
    speaker_seq: u64,
    allocator: BandwidthAllocator,
    events: Vec<RoomEvent>,
    layer_directives: Vec<PublisherLayerDirective>,
    pending_keyframe_requests: Vec<KeyframeRequest>,
}

impl Room {
    /// Creates a new empty room with `id` and `config` (using default [`RoomOptions`]).
    #[must_use]
    pub fn new(id: impl Into<RoomId>, config: RoomConfig) -> Self {
        Self::with_options(id, config, RoomOptions::default())
    }

    /// Creates a new empty room with `id`, `config`, and extended [`RoomOptions`] (Last-N cap
    /// and Dynacast hold-down).
    #[must_use]
    pub fn with_options(id: impl Into<RoomId>, config: RoomConfig, options: RoomOptions) -> Self {
        Self {
            id: id.into(),
            config,
            options,
            participants: HashMap::new(),
            tracks: HashMap::new(),
            speaker: ActiveSpeakerDetector::new(config.speaker),
            recent_speakers: HashMap::new(),
            speaker_seq: 0,
            allocator: BandwidthAllocator::new(config.bwe),
            events: Vec::new(),
            layer_directives: Vec::new(),
            pending_keyframe_requests: Vec::new(),
        }
    }

    /// Configures the automatic Last-N video forwarding cap (`None` = unlimited).
    #[must_use]
    pub fn with_max_forwarded_video_tracks(mut self, max_tracks: Option<usize>) -> Self {
        self.options.max_forwarded_video_tracks = max_tracks;
        self
    }

    /// Updates the automatic Last-N video forwarding cap at runtime and reconciles
    /// subscriptions.
    pub fn set_max_forwarded_video_tracks(&mut self, max_tracks: Option<usize>) {
        self.options.max_forwarded_video_tracks = max_tracks;
        self.reconcile_last_n(None);
    }

    /// Returns the configured Last-N video forwarding cap, if any.
    #[must_use]
    pub fn max_forwarded_video_tracks(&self) -> Option<usize> {
        self.options.max_forwarded_video_tracks
    }

    /// Configures the Dynacast pause hold-down delay before pausing unused publisher layers.
    #[must_use]
    pub fn with_dynacast_pause_delay(mut self, delay: Duration) -> Self {
        self.options.dynacast_pause_delay = delay;
        self
    }

    /// Updates the Dynacast pause hold-down delay at runtime.
    pub fn set_dynacast_pause_delay(&mut self, delay: Duration) {
        self.options.dynacast_pause_delay = delay;
    }

    /// Returns the configured Dynacast pause hold-down delay.
    #[must_use]
    pub fn dynacast_pause_delay(&self) -> Duration {
        self.options.dynacast_pause_delay
    }

    /// Room identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Drains all pending [`RoomEvent`]s.
    pub fn drain_events(&mut self) -> Vec<RoomEvent> {
        std::mem::take(&mut self.events)
    }

    /// Drains all pending Dynacast [`PublisherLayerDirective`]s.
    pub fn drain_layer_directives(&mut self) -> Vec<PublisherLayerDirective> {
        std::mem::take(&mut self.layer_directives)
    }

    /// Drains all pending coalesced [`KeyframeRequest`]s emitted by state transitions such as
    /// Last-N speaker promotions.
    pub fn drain_keyframe_requests(&mut self) -> Vec<KeyframeRequest> {
        std::mem::take(&mut self.pending_keyframe_requests)
    }

    /// Number of participants currently in the room.
    #[must_use]
    pub fn participant_count(&self) -> usize {
        self.participants.len()
    }

    /// Returns `true` if `participant_id` is currently in the room.
    #[must_use]
    pub fn has_participant(&self, participant_id: &str) -> bool {
        self.participants.contains_key(participant_id)
    }

    /// Returns all participant IDs currently in the room in deterministic sorted order.
    #[must_use]
    pub fn participant_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.participants.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }

    /// Number of currently published tracks in the room.
    #[must_use]
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Current dominant active speaker, if any.
    #[must_use]
    pub fn dominant_speaker(&self) -> Option<&str> {
        self.speaker.dominant()
    }

    /// Adds a participant to the room. Returns `false` if already present.
    pub fn join(&mut self, participant_id: impl Into<ParticipantId>) -> bool {
        let participant_id = participant_id.into();
        if self.participants.contains_key(&participant_id) {
            return false;
        }
        self.participants.insert(
            participant_id.clone(),
            ParticipantState {
                published: HashSet::new(),
                subscriptions: HashMap::new(),
                bwe_estimate: None,
            },
        );
        self.events.push(RoomEvent::ParticipantJoined {
            room_id: self.id.clone(),
            participant_id,
        });
        true
    }

    /// Removes a participant, unpublishing all of their tracks and cancelling subscriptions.
    pub fn leave(&mut self, participant_id: &str, now: Instant) -> bool {
        let Some(state) = self.participants.remove(participant_id) else {
            return false;
        };
        self.recent_speakers.remove(participant_id);
        for track_id in state.published {
            self.unpublish_inner(&track_id);
        }
        if let Some(change) = self.speaker.remove(participant_id, now) {
            self.events.push(RoomEvent::ActiveSpeakerChanged {
                room_id: self.id.clone(),
                change,
            });
        }
        self.events.push(RoomEvent::ParticipantLeft {
            room_id: self.id.clone(),
            participant_id: participant_id.to_owned(),
        });
        self.reconcile_last_n(Some(now));
        self.reconcile_dynacast(now);
        true
    }

    /// Publishes a track owned by `track.publisher_id`. Auto-joins the publisher if absent.
    pub fn publish_track(&mut self, track: PublishedTrack) {
        if self.tracks.contains_key(&track.track_id) {
            self.unpublish_inner(&track.track_id);
        }
        if !self.participants.contains_key(&track.publisher_id) {
            self.join(track.publisher_id.clone());
        }
        let track_id = track.track_id.clone();
        let publisher_id = track.publisher_id.clone();
        let kind = track.kind;
        if let Some(p) = self.participants.get_mut(&publisher_id) {
            p.published.insert(track_id.clone());
        }
        self.tracks.insert(
            track_id.clone(),
            TrackState {
                meta: track,
                rates: LayerRates::default(),
                announced_layers: None,
                svc_layers: None,
                dd_reader: DependencyDescriptorReader::new(),
                rid_ssrc: HashMap::new(),
                dynacast: HashMap::new(),
                last_pli: HashMap::new(),
            },
        );
        self.events.push(RoomEvent::TrackPublished {
            room_id: self.id.clone(),
            publisher_id,
            track_id,
            kind,
        });
    }

    /// Unpublishes `track_id` and removes every subscription to it.
    pub fn unpublish_track(&mut self, track_id: &str) -> bool {
        let affected_subs: Vec<ParticipantId> = self
            .participants
            .iter()
            .filter(|(_, p)| p.subscriptions.contains_key(track_id) && p.bwe_estimate.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        let removed = self.unpublish_inner(track_id);
        if removed {
            self.reconcile_last_n(None);
            for sub_id in affected_subs {
                self.reconcile_bwe_for_subscriber(&sub_id, None);
            }
        }
        removed
    }

    fn unpublish_inner(&mut self, track_id: &str) -> bool {
        let Some(removed) = self.tracks.remove(track_id) else {
            return false;
        };
        if let Some(p) = self.participants.get_mut(&removed.meta.publisher_id) {
            p.published.remove(track_id);
        }
        for p in self.participants.values_mut() {
            p.subscriptions.remove(track_id);
        }
        self.events.push(RoomEvent::TrackUnpublished {
            room_id: self.id.clone(),
            publisher_id: removed.meta.publisher_id,
            track_id: removed.meta.track_id,
        });
        true
    }

    /// Sets or clears mute state on a published track.
    pub fn set_track_muted(&mut self, track_id: &str, muted: bool) -> bool {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return false;
        };
        track.meta.muted = muted;
        true
    }

    /// Announces explicit simulcast layer bitrates (e.g. from Video Layers Allocation) for a track.
    pub fn set_track_layers(&mut self, track_id: &str, mut layers: Vec<Layer>) -> bool {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return false;
        };
        layers.sort_by(|a, b| a.bitrate_bps.total_cmp(&b.bitrate_bps));
        for layer in &layers {
            track
                .dynacast
                .entry(layer.rid.clone())
                .or_insert(DynacastLayerState::Active);
        }
        track.announced_layers = Some(layers);
        true
    }

    /// Registers the RTP SSRC for a simulcast layer `(track_id, rid)` so Dynacast
    /// [`PublisherLayerDirective`]s can immediately carry the target SSRC for RFC 7728 RTCP
    /// `PAUSE`/`RESUME` feedback even before the first RTP packet is ingested.
    pub fn set_track_layer_ssrc(
        &mut self,
        track_id: &str,
        rid: impl Into<String>,
        ssrc: u32,
    ) -> bool {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return false;
        };
        let rid = rid.into();
        track.rid_ssrc.insert(rid.clone(), ssrc);
        track
            .dynacast
            .entry(rid)
            .or_insert(DynacastLayerState::Active);
        true
    }

    /// Configures single-SSRC SVC operating points (`(spatial, temporal)` + cumulative bitrate)
    /// for `track_id` (AV1 Dependency Descriptor or VP9 L1T3–L3T3 / K-SVC).
    ///
    /// Returns `false` if `track_id` does not exist or is not a video track.
    pub fn set_track_svc_layers(&mut self, track_id: &str, mut layers: Vec<SvcLayer>) -> bool {
        let Some(track) = self.tracks.get_mut(track_id) else {
            return false;
        };
        if track.meta.kind != RtpCodecKind::Video {
            return false;
        }
        layers.sort_by(|a, b| {
            a.bitrate_bps
                .total_cmp(&b.bitrate_bps)
                .then_with(|| a.target.cmp(&b.target))
        });
        track.svc_layers = Some(layers);
        for p in self.participants.values_mut() {
            if let Some(sub) = p.subscriptions.get_mut(track_id)
                && matches!(sub.routing, RoutingMode::Simulcast(_))
            {
                sub.routing = RoutingMode::Svc {
                    router: SvcLayerRouter::new(),
                    selector: None,
                    initialized: false,
                };
            }
        }
        true
    }

    /// Returns `true` if `track_id` has single-SSRC SVC layers configured or has observed a
    /// multi-target Dependency Descriptor structure.
    #[must_use]
    pub fn is_track_svc(&self, track_id: &str) -> bool {
        self.tracks.get(track_id).is_some_and(|track| {
            track.meta.kind == RtpCodecKind::Video
                && (track.svc_layers.is_some()
                    || track
                        .dd_reader
                        .structure()
                        .is_some_and(|s| s.num_decode_targets > 1))
        })
    }

    /// Subscribes `subscriber_id` to `track_id` with `priority`.
    pub fn subscribe(
        &mut self,
        subscriber_id: &str,
        track_id: &str,
        priority: TrackPriority,
    ) -> bool {
        let Some(track) = self.tracks.get(track_id) else {
            return false;
        };
        let clock_rate = track.meta.clock_rate;
        let codec = track.meta.codec_rewriter;
        let routing = initial_routing_mode(track);
        let Some(sub) = self.participants.get_mut(subscriber_id) else {
            return false;
        };
        sub.subscriptions.insert(
            track_id.to_owned(),
            Subscription {
                track_id: track_id.to_owned(),
                priority,
                forwarding: ForwardingState::Active {
                    needs_resume_pli: false,
                },
                routing,
                rewriter: StreamRewriter::with_codec(clock_rate, codec),
            },
        );
        self.reconcile_last_n(None);
        true
    }

    /// Unsubscribes `subscriber_id` from `track_id`.
    pub fn unsubscribe(&mut self, subscriber_id: &str, track_id: &str) -> bool {
        let removed = self
            .participants
            .get_mut(subscriber_id)
            .is_some_and(|p| p.subscriptions.remove(track_id).is_some());
        if removed {
            self.reconcile_last_n(None);
            self.reconcile_bwe_for_subscriber(subscriber_id, None);
        }
        removed
    }

    /// Pauses or resumes a subscriber's subscription to `track_id`.
    ///
    /// Resuming a video subscription resets layer switching and stream rewriting and flags a
    /// resume PLI so the subscriber restarts cleanly on a keyframe. Both pause and resume
    /// reconcile Last-N and BWE eligibility so `paused_by_bwe` is never left stale.
    pub fn set_subscription_paused(
        &mut self,
        subscriber_id: &str,
        track_id: &str,
        paused: bool,
    ) -> bool {
        let Some(sub) = self
            .participants
            .get_mut(subscriber_id)
            .and_then(|p| p.subscriptions.get_mut(track_id))
        else {
            return false;
        };
        if paused {
            sub.set_pause_reason(PauseReasons::USER, true);
            sub.set_pause_reason(PauseReasons::BWE, false);
            sub.set_pause_reason(PauseReasons::LAST_N, false);
        } else {
            // Clear any stale BWE pause flag before lifting USER pause so unpausing transitions
            // cleanly to Active { needs_resume_pli: !is_audio }; BWE eligibility is then
            // re-evaluated against the subscriber's latest estimate below.
            sub.set_pause_reason(PauseReasons::BWE, false);
            sub.set_pause_reason(PauseReasons::USER, false);
        }
        self.reconcile_last_n(None);
        self.reconcile_bwe_for_subscriber(subscriber_id, None);
        true
    }

    /// Pins or unpins a manual simulcast RID for a subscriber's subscription.
    ///
    /// Returns `false` if the subscription does not exist or targets an audio or single-SSRC
    /// SVC track.
    pub fn set_subscription_layer(
        &mut self,
        subscriber_id: &str,
        track_id: &str,
        rid: Option<String>,
    ) -> bool {
        let Some(sub) = self
            .participants
            .get_mut(subscriber_id)
            .and_then(|p| p.subscriptions.get_mut(track_id))
        else {
            return false;
        };
        match &mut sub.routing {
            RoutingMode::Simulcast(layers) => {
                layers.set_manual(rid);
                true
            }
            RoutingMode::Audio | RoutingMode::Svc { .. } => false,
        }
    }

    /// Pins or unpins a manual single-SSRC SVC `(spatial, temporal)` target for a subscriber's
    /// subscription (`None` returns control to BWE adaptation).
    ///
    /// Returns `false` if the subscription does not exist or targets an audio or non-SVC track.
    pub fn set_subscription_svc_target(
        &mut self,
        subscriber_id: &str,
        track_id: &str,
        target: Option<SvcTarget>,
    ) -> bool {
        let Some(sub) = self
            .participants
            .get_mut(subscriber_id)
            .and_then(|p| p.subscriptions.get_mut(track_id))
        else {
            return false;
        };
        match &mut sub.routing {
            RoutingMode::Svc {
                router,
                selector,
                initialized,
            } => {
                match target {
                    Some(t) => {
                        router.pin_target(t);
                        *initialized = true;
                        if let Some(sel) = selector {
                            sel.set_target(t.spatial, t.temporal);
                        }
                    }
                    None => {
                        router.set_manual(None);
                    }
                }
                true
            }
            RoutingMode::Audio | RoutingMode::Simulcast(_) => false,
        }
    }

    /// Returns `(current, target)` [`SvcTarget`] for an SVC subscription, or `None` if the
    /// subscription does not exist or is not using SVC routing.
    #[must_use]
    pub fn subscription_svc_target(
        &self,
        subscriber_id: &str,
        track_id: &str,
    ) -> Option<(SvcTarget, SvcTarget)> {
        let sub = self
            .participants
            .get(subscriber_id)?
            .subscriptions
            .get(track_id)?;
        let track = self.tracks.get(track_id)?;
        let RoutingMode::Svc {
            router, selector, ..
        } = &sub.routing
        else {
            return None;
        };
        let target = router.target();
        let current = if let Some(sel) = selector
            && let Some(dt) = sel.current_decode_target()
            && let Some(structure) = track.dd_reader.structure()
            && let Some(&(spatial, temporal)) = structure.decode_target_layers().get(dt)
        {
            SvcTarget { spatial, temporal }
        } else {
            router.current()
        };
        Some((current, target))
    }

    /// Returns `true` if `subscriber_id`'s subscription to `track_id` is currently paused by the
    /// automatic Last-N video cap.
    #[must_use]
    pub fn is_subscription_paused_by_last_n(&self, subscriber_id: &str, track_id: &str) -> bool {
        self.participants
            .get(subscriber_id)
            .and_then(|p| p.subscriptions.get(track_id))
            .is_some_and(|s| s.is_paused_by(PauseReasons::LAST_N))
    }

    /// Returns the sorted list of video tracks currently actively forwarded (not paused by user,
    /// BWE, or Last-N) to `subscriber_id`.
    #[must_use]
    pub fn forwarded_video_tracks(&self, subscriber_id: &str) -> Vec<TrackId> {
        let Some(p) = self.participants.get(subscriber_id) else {
            return Vec::new();
        };
        let mut active: Vec<TrackId> = p
            .subscriptions
            .values()
            .filter(|s| {
                !s.is_paused()
                    && self
                        .tracks
                        .get(&s.track_id)
                        .is_some_and(|t| t.meta.kind == RtpCodecKind::Video)
            })
            .map(|s| s.track_id.clone())
            .collect();
        active.sort();
        active
    }

    /// Returns the number of active (unpaused) subscribers currently demanding simulcast layer
    /// `(track_id, rid)`.
    #[must_use]
    pub fn layer_demand(&self, track_id: &str, rid: &str) -> usize {
        let Some(track) = self.tracks.get(track_id) else {
            return 0;
        };
        self.count_layer_demand(track, rid)
    }

    /// Returns `true` if Dynacast currently considers simulcast layer `(track_id, rid)` paused.
    #[must_use]
    pub fn is_layer_paused_by_dynacast(&self, track_id: &str, rid: &str) -> bool {
        self.tracks
            .get(track_id)
            .and_then(|t| t.dynacast.get(rid))
            .is_some_and(|state| *state == DynacastLayerState::Paused)
    }

    /// Evaluates Dynacast demand and hold-down timers at `now` and returns all newly emitted
    /// [`PublisherLayerDirective`]s (draining any previously queued directives as well).
    pub fn poll_dynacast(&mut self, now: Instant) -> Vec<PublisherLayerDirective> {
        self.reconcile_dynacast(now);
        self.drain_layer_directives()
    }

    /// Updates a subscriber's GCC bandwidth estimate (`target_bitrate_bps`) and recomputes
    /// multi-track layer allocations across all of their subscribed video tracks (both simulcast
    /// and single-SSRC SVC).
    pub fn update_subscriber_bwe(
        &mut self,
        subscriber_id: &str,
        now: Instant,
        estimate_bps: f64,
    ) -> Vec<TrackAllocation> {
        let dominant = self.speaker.dominant().map(str::to_owned);
        let offers: Vec<TrackOffer> = {
            let Some(p) = self.participants.get_mut(subscriber_id) else {
                return Vec::new();
            };
            p.bwe_estimate = Some((estimate_bps, now));
            // Clear stale BWE pause on any subscription that is excluded from offers (audio,
            // user-paused, or Last-N paused) so `PauseReasons::BWE` can never stick.
            for sub in p.subscriptions.values_mut() {
                if sub.is_audio()
                    || sub.is_paused_by(PauseReasons::USER)
                    || sub.is_paused_by(PauseReasons::LAST_N)
                {
                    sub.set_pause_reason(PauseReasons::BWE, false);
                }
            }
            p.subscriptions
                .values()
                .filter(|s| {
                    !s.is_audio()
                        && !s.is_paused_by(PauseReasons::USER)
                        && !s.is_paused_by(PauseReasons::LAST_N)
                })
                .filter_map(|s| {
                    let track = self.tracks.get_mut(&s.track_id)?;
                    if track.meta.kind != RtpCodecKind::Video {
                        return None;
                    }
                    let mut priority = s.priority;
                    if dominant.as_deref() == Some(track.meta.publisher_id.as_str())
                        && priority == TrackPriority::Normal
                    {
                        priority = TrackPriority::ActiveSpeaker;
                    }
                    match &s.routing {
                        RoutingMode::Audio => None,
                        RoutingMode::Svc { router, .. } => {
                            let layers = if let Some(ref svc_layers) = track.svc_layers {
                                svc_layers
                                    .iter()
                                    .map(|l| Layer {
                                        rid: svc_layer_rid(l.target),
                                        bitrate_bps: l.bitrate_bps,
                                    })
                                    .collect()
                            } else {
                                track_layers(track, now, self.config.layer_policy.window)
                            };
                            let manual_rid = router.manual().map(svc_layer_rid);
                            Some(TrackOffer {
                                track_id: s.track_id.clone(),
                                priority,
                                layers,
                                manual_rid,
                            })
                        }
                        RoutingMode::Simulcast(layers_state) => {
                            let layers = track_layers(track, now, self.config.layer_policy.window);
                            Some(TrackOffer {
                                track_id: s.track_id.clone(),
                                priority,
                                layers,
                                manual_rid: layers_state.manual().map(str::to_owned),
                            })
                        }
                    }
                })
                .collect()
        };

        let allocations = self.allocator.allocate(estimate_bps, &offers);
        if let Some(p) = self.participants.get_mut(subscriber_id) {
            for alloc in &allocations {
                if let Some(sub) = p.subscriptions.get_mut(&alloc.track_id) {
                    sub.set_pause_reason(PauseReasons::BWE, alloc.paused);
                    if let Some(track) = self.tracks.get_mut(&alloc.track_id) {
                        let effective_est = if alloc.paused {
                            None
                        } else {
                            Some(alloc.allocated_bps / self.config.layer_policy.headroom.max(0.1))
                        };
                        match &mut sub.routing {
                            RoutingMode::Audio => {}
                            RoutingMode::Svc {
                                router,
                                selector,
                                initialized,
                            } => {
                                if let Some(ref svc_layers) = track.svc_layers {
                                    *initialized = true;
                                    router.update(
                                        now,
                                        svc_layers,
                                        effective_est,
                                        &self.config.layer_policy,
                                    );
                                    if let Some(sel) = selector {
                                        let tgt = router.target();
                                        sel.set_target(tgt.spatial, tgt.temporal);
                                    }
                                }
                            }
                            RoutingMode::Simulcast(layers_state) => {
                                let layers =
                                    track_layers(track, now, self.config.layer_policy.window);
                                layers_state.update(
                                    now,
                                    &layers,
                                    effective_est,
                                    &self.config.layer_policy,
                                );
                            }
                        }
                    }
                }
            }
        }
        self.reconcile_dynacast(now);
        allocations
    }

    fn reconcile_bwe_for_subscriber(&mut self, subscriber_id: &str, now: Option<Instant>) {
        let Some((est, last_at)) = self
            .participants
            .get(subscriber_id)
            .and_then(|p| p.bwe_estimate)
        else {
            return;
        };
        let _ = self.update_subscriber_bwe(subscriber_id, now.unwrap_or(last_at), est);
    }

    /// Feeds an audio-level extension sample for `participant_id` (RFC 6464), updating active
    /// speaker detection, automatic Last-N video selection (with coalesced PLIs on newly
    /// promoted video tracks), and Dynacast demand.
    pub fn observe_audio_level(
        &mut self,
        participant_id: &str,
        ext: AudioLevelExtension,
        now: Instant,
    ) {
        let is_speech = (!self.config.speaker.require_voice_activity || ext.voice)
            && ext.level <= self.config.speaker.max_active_level_dbov;
        if is_speech && self.participants.contains_key(participant_id) {
            self.speaker_seq = self.speaker_seq.saturating_add(1);
            self.recent_speakers
                .insert(participant_id.to_owned(), (now, self.speaker_seq));
        }
        if let Some(change) = self.speaker.observe(participant_id, ext, now) {
            if let Some(ref dom) = change.dominant {
                self.speaker_seq = self.speaker_seq.saturating_add(1);
                self.recent_speakers
                    .insert(dom.clone(), (now, self.speaker_seq));
            }
            self.events.push(RoomEvent::ActiveSpeakerChanged {
                room_id: self.id.clone(),
                change,
            });
        }
        self.reconcile_last_n(Some(now));
        self.reconcile_dynacast(now);
    }

    /// Coalesced room-level PLI request for `(track_id, rid)`: emits a [`KeyframeRequest`] at
    /// most once per [`LayerPolicy::keyframe_interval`](crate::layers::LayerPolicy::keyframe_interval)
    /// across all subscribers in the room.
    pub fn request_keyframe(
        &mut self,
        now: Instant,
        track_id: &str,
        rid: &str,
    ) -> Option<KeyframeRequest> {
        let interval = self.config.layer_policy.keyframe_interval;
        let track = self.tracks.get_mut(track_id)?;
        if track.meta.muted {
            return None;
        }
        if track
            .last_pli
            .get(rid)
            .is_some_and(|at| now.saturating_duration_since(*at) < interval)
        {
            return None;
        }
        track.last_pli.insert(rid.to_owned(), now);
        Some(KeyframeRequest {
            publisher_id: track.meta.publisher_id.clone(),
            track_id: track_id.to_owned(),
            rid: rid.to_owned(),
        })
    }

    /// Routes an inbound RTP packet from `track_id` (`rid` is `""` for non-simulcast /
    /// single-SSRC SVC) to all subscribed participants, returning rewritten [`ForwardedPacket`]s
    /// and any room-level coalesced [`KeyframeRequest`]s.
    pub fn ingest_rtp(
        &mut self,
        now: Instant,
        track_id: &str,
        rid: &str,
        keyframe_start: bool,
        packet: &rtp::Packet,
    ) -> (Vec<ForwardedPacket>, Vec<KeyframeRequest>) {
        let (kind, publisher_id, dd, vp9_ids, layers, track_is_svc, track_svc_layers) = {
            let Some(track) = self.tracks.get_mut(track_id) else {
                return (Vec::new(), Vec::new());
            };
            if track.meta.muted {
                return (Vec::new(), Vec::new());
            }
            let kind = track.meta.kind;
            let publisher_id = track.meta.publisher_id.clone();
            track.rates.record(now, rid, packet.payload.len());
            track.rid_ssrc.insert(rid.to_owned(), packet.header.ssrc);
            if kind == RtpCodecKind::Video && track.svc_layers.is_none() {
                track
                    .dynacast
                    .entry(rid.to_owned())
                    .or_insert(DynacastLayerState::Active);
            }

            let dd: Option<DependencyDescriptor> = match track.meta.codec_rewriter {
                CodecRewriter::DependencyDescriptor { ext_id } => packet
                    .header
                    .get_extension(ext_id)
                    .and_then(|raw| track.dd_reader.read(&raw).ok().flatten()),
                _ => None,
            };
            let vp9_ids: Option<Vp9Ids> = match track.meta.codec_rewriter {
                CodecRewriter::Vp9 => Vp9Ids::read(&packet.payload),
                _ => None,
            };
            let track_has_dd_svc = dd.is_some()
                && track
                    .dd_reader
                    .structure()
                    .is_some_and(|s| s.num_decode_targets > 1);
            let track_is_svc = track.svc_layers.is_some() || track_has_dd_svc;
            let track_svc_layers = track.svc_layers.clone();

            let needs_layers = kind == RtpCodecKind::Video
                && !track_is_svc
                && self.participants.values().any(|p| {
                    p.subscriptions.get(track_id).is_some_and(|s| {
                        !s.is_paused()
                            && match &s.routing {
                                RoutingMode::Simulcast(ls) => {
                                    ls.target().is_none()
                                        || ls.manual().is_some_and(|m| ls.target() != Some(m))
                                }
                                RoutingMode::Audio | RoutingMode::Svc { .. } => false,
                            }
                    })
                });
            let layers = if needs_layers {
                track_layers(track, now, self.config.layer_policy.window)
            } else {
                Vec::new()
            };

            (
                kind,
                publisher_id,
                dd,
                vp9_ids,
                layers,
                track_is_svc,
                track_svc_layers,
            )
        };

        let track_ref = &self.tracks[track_id];
        let mut forwarded = Vec::new();
        let mut wanted_rids: BTreeSet<String> = BTreeSet::new();

        for (sub_id, participant) in &mut self.participants {
            let Some(sub) = participant.subscriptions.get_mut(track_id) else {
                continue;
            };
            if sub.is_paused() {
                continue;
            }
            // Promote a simulcast video subscription to SVC if a multi-target Dependency
            // Descriptor structure is dynamically observed on this video track.
            if kind == RtpCodecKind::Video
                && track_is_svc
                && matches!(sub.routing, RoutingMode::Simulcast(_))
            {
                sub.routing = RoutingMode::Svc {
                    router: SvcLayerRouter::new(),
                    selector: None,
                    initialized: false,
                };
            }

            let bwe_estimate_bps = participant.bwe_estimate.map(|(bps, _)| bps);
            match &mut sub.routing {
                RoutingMode::Audio => {
                    let mut out = packet.clone();
                    if sub.rewriter.source() != Some(packet.header.ssrc) {
                        sub.rewriter.switch(now, &mut out);
                    } else if !sub.rewriter.rewrite(now, &mut out) {
                        continue;
                    }
                    forwarded.push(ForwardedPacket {
                        subscriber_id: sub_id.clone(),
                        track_id: track_id.to_owned(),
                        packet: out,
                    });
                }
                RoutingMode::Svc {
                    router,
                    selector,
                    initialized,
                } => {
                    if !*initialized && let Some(ref svc_layers) = track_svc_layers {
                        router.update(now, svc_layers, bwe_estimate_bps, &self.config.layer_policy);
                        *initialized = true;
                    }

                    if let Some(ref descriptor) = dd {
                        let sel = selector.get_or_insert_with(|| {
                            if *initialized || router.manual().is_some() {
                                let tgt = router.target();
                                DecodeTargetSelector::new(tgt.spatial, tgt.temporal)
                            } else {
                                DecodeTargetSelector::new(u8::MAX, u8::MAX)
                            }
                        });
                        if *initialized || router.manual().is_some() {
                            let tgt = router.target();
                            sel.set_target(tgt.spatial, tgt.temporal);
                        }
                        let forward = sel.forward(descriptor, &track_ref.dd_reader);
                        if forward {
                            let mut out = packet.clone();
                            let ok = if sub.rewriter.source() != Some(packet.header.ssrc) {
                                sub.rewriter.switch(now, &mut out);
                                true
                            } else {
                                sub.rewriter.rewrite(now, &mut out)
                            };
                            if ok {
                                if keyframe_start {
                                    sub.forwarding.clear_resume_pli();
                                }
                                forwarded.push(ForwardedPacket {
                                    subscriber_id: sub_id.clone(),
                                    track_id: track_id.to_owned(),
                                    packet: out,
                                });
                            }
                        } else {
                            sub.rewriter.skip(packet);
                        }
                        if sel.switch_pending(&track_ref.dd_reader)
                            || !sel.chain_intact(&track_ref.dd_reader)
                            || sub.forwarding.needs_resume_pli()
                        {
                            sub.forwarding.clear_resume_pli();
                            wanted_rids.insert(rid.to_owned());
                        }
                    } else {
                        let (sid, tid, kf, switching_up) = match vp9_ids {
                            Some(ids) => {
                                let (s, t) = ids.layer_indices.unwrap_or((0, 0));
                                (
                                    s,
                                    t,
                                    keyframe_start || ids.is_keyframe_start(),
                                    ids.switching_up_point,
                                )
                            }
                            None => (0, 0, keyframe_start, false),
                        };
                        match router.on_packet(sid, tid, kf, switching_up) {
                            Decision::Switch | Decision::Forward => {
                                let mut out = packet.clone();
                                let ok = if sub.rewriter.source() != Some(packet.header.ssrc) {
                                    sub.rewriter.switch(now, &mut out);
                                    true
                                } else {
                                    sub.rewriter.rewrite(now, &mut out)
                                };
                                if ok {
                                    if kf {
                                        sub.forwarding.clear_resume_pli();
                                    }
                                    forwarded.push(ForwardedPacket {
                                        subscriber_id: sub_id.clone(),
                                        track_id: track_id.to_owned(),
                                        packet: out,
                                    });
                                }
                            }
                            Decision::Drop => {
                                sub.rewriter.skip(packet);
                            }
                        }
                        if router.keyframe_wanted(now, &self.config.layer_policy)
                            || sub.forwarding.needs_resume_pli()
                        {
                            sub.forwarding.clear_resume_pli();
                            wanted_rids.insert(rid.to_owned());
                        }
                    }
                }
                RoutingMode::Simulcast(layers_state) => {
                    if layers_state.target().is_none()
                        || layers_state
                            .manual()
                            .is_some_and(|m| layers_state.target() != Some(m))
                    {
                        layers_state.update(
                            now,
                            &layers,
                            bwe_estimate_bps,
                            &self.config.layer_policy,
                        );
                    }
                    match layers_state.on_packet(rid, keyframe_start) {
                        Decision::Switch => {
                            let mut out = packet.clone();
                            sub.rewriter.switch(now, &mut out);
                            sub.forwarding.clear_resume_pli();
                            forwarded.push(ForwardedPacket {
                                subscriber_id: sub_id.clone(),
                                track_id: track_id.to_owned(),
                                packet: out,
                            });
                        }
                        Decision::Forward => {
                            let mut out = packet.clone();
                            if sub.rewriter.rewrite(now, &mut out) {
                                if keyframe_start {
                                    sub.forwarding.clear_resume_pli();
                                }
                                forwarded.push(ForwardedPacket {
                                    subscriber_id: sub_id.clone(),
                                    track_id: track_id.to_owned(),
                                    packet: out,
                                });
                            }
                        }
                        Decision::Drop => {}
                    }
                    if let Some(target_rid) =
                        layers_state.keyframe_wanted(now, &self.config.layer_policy)
                    {
                        sub.forwarding.clear_resume_pli();
                        wanted_rids.insert(target_rid);
                    } else if sub.forwarding.needs_resume_pli() {
                        sub.forwarding.clear_resume_pli();
                        wanted_rids.insert(
                            layers_state
                                .target()
                                .or_else(|| layers_state.manual())
                                .unwrap_or(rid)
                                .to_owned(),
                        );
                    }
                }
            }
        }

        let interval = self.config.layer_policy.keyframe_interval;
        let mut plis = Vec::new();
        if let Some(track) = self.tracks.get_mut(track_id) {
            for r in wanted_rids {
                if track
                    .last_pli
                    .get(&r)
                    .is_some_and(|at| now.saturating_duration_since(*at) < interval)
                {
                    continue;
                }
                track.last_pli.insert(r.clone(), now);
                plis.push(KeyframeRequest {
                    publisher_id: publisher_id.clone(),
                    track_id: track_id.to_owned(),
                    rid: r,
                });
            }
        }
        self.reconcile_dynacast(now);
        (forwarded, plis)
    }

    /// Periodic tick: expires silent active speakers, updates Last-N video selection, and
    /// advances Dynacast pause hold-down timers.
    pub fn tick(&mut self, now: Instant) {
        if let Some(change) = self.speaker.tick(now) {
            self.events.push(RoomEvent::ActiveSpeakerChanged {
                room_id: self.id.clone(),
                change,
            });
            self.reconcile_last_n(Some(now));
        }
        self.reconcile_dynacast(now);
    }

    // -------------------------------------------------------------------------
    // Internal Last-N & Dynacast Reconciliation
    // -------------------------------------------------------------------------

    fn reconcile_last_n(&mut self, now: Option<Instant>) {
        let Some(cap) = self.options.max_forwarded_video_tracks else {
            // If Last-N was previously enabled and is now cleared, unpause any Last-N paused
            // subscriptions cleanly and reconcile BWE eligibility for affected subscribers.
            let mut resume_plis: BTreeSet<(TrackId, String)> = BTreeSet::new();
            let mut bwe_dirty_subs: Vec<ParticipantId> = Vec::new();
            for (sub_id, p) in &mut self.participants {
                let mut sub_changed = false;
                for sub in p.subscriptions.values_mut() {
                    if sub.is_paused_by(PauseReasons::LAST_N) {
                        sub.set_pause_reason(PauseReasons::BWE, false);
                        let (_, resumed) = sub.set_pause_reason(PauseReasons::LAST_N, false);
                        sub_changed = true;
                        if resumed {
                            resume_plis.insert((sub.track_id.clone(), sub.rid_hint()));
                        }
                    }
                }
                if sub_changed {
                    bwe_dirty_subs.push(sub_id.clone());
                }
            }
            bwe_dirty_subs.sort();
            for sub_id in bwe_dirty_subs {
                self.reconcile_bwe_for_subscriber(&sub_id, now);
            }
            if let Some(t) = now {
                for (track_id, rid) in resume_plis {
                    if let Some(pli) = self.request_keyframe(t, &track_id, &rid) {
                        self.pending_keyframe_requests.push(pli);
                    }
                }
            }
            return;
        };
        let dominant = self.speaker.dominant().map(str::to_owned);
        let active_ranks: HashMap<String, usize> = now
            .map(|t| {
                self.speaker
                    .top_speakers(t)
                    .into_iter()
                    .enumerate()
                    .map(|(rank, (id, _))| (id, rank))
                    .collect()
            })
            .unwrap_or_default();

        let mut sub_ids: Vec<ParticipantId> = self.participants.keys().cloned().collect();
        sub_ids.sort();

        let mut resume_plis: BTreeSet<(TrackId, String)> = BTreeSet::new();
        let mut bwe_dirty_subs: Vec<ParticipantId> = Vec::new();

        for sub_id in sub_ids {
            let mut candidates = Vec::new();
            if let Some(p) = self.participants.get(&sub_id) {
                for sub in p.subscriptions.values() {
                    if sub.is_audio() || sub.is_paused_by(PauseReasons::USER) {
                        continue;
                    }
                    let Some(track) = self.tracks.get(&sub.track_id) else {
                        continue;
                    };
                    if track.meta.kind != RtpCodecKind::Video {
                        continue;
                    }
                    let pub_id = &track.meta.publisher_id;
                    let tier: u8 = if sub.priority == TrackPriority::Pinned {
                        4
                    } else if dominant.as_deref() == Some(pub_id.as_str())
                        || sub.priority == TrackPriority::ActiveSpeaker
                    {
                        3
                    } else if self.recent_speakers.contains_key(pub_id) {
                        2
                    } else if sub.priority == TrackPriority::Normal {
                        1
                    } else {
                        0
                    };
                    let recent = self.recent_speakers.get(pub_id).copied();
                    let active_rank = active_ranks.get(pub_id).copied().unwrap_or(usize::MAX);
                    candidates.push((
                        tier,
                        recent,
                        Reverse(active_rank),
                        sub.priority,
                        !sub.is_paused_by(PauseReasons::LAST_N),
                        Reverse(sub.track_id.clone()),
                    ));
                }
            }

            candidates.sort_by(|a, b| b.cmp(a));
            let active_set: HashSet<TrackId> = candidates
                .into_iter()
                .take(cap)
                .map(|(_, _, _, _, _, Reverse(tid))| tid)
                .collect();

            let mut changed = false;
            let mut active_video_tracks = Vec::new();
            let mut paused_video_tracks = Vec::new();

            if let Some(p) = self.participants.get_mut(&sub_id) {
                for sub in p.subscriptions.values_mut() {
                    if sub.is_audio() {
                        continue;
                    }
                    let Some(track) = self.tracks.get(&sub.track_id) else {
                        continue;
                    };
                    if track.meta.kind != RtpCodecKind::Video {
                        continue;
                    }
                    let user_paused = sub.is_paused_by(PauseReasons::USER);
                    let should_pause = !user_paused && !active_set.contains(&sub.track_id);
                    if sub.is_paused_by(PauseReasons::LAST_N) != should_pause {
                        changed = true;
                        // Clear any stale BWE flag on Last-N transitions; BWE eligibility is
                        // recomputed cleanly below for affected subscribers.
                        sub.set_pause_reason(PauseReasons::BWE, false);
                        let (_, resumed) = sub.set_pause_reason(PauseReasons::LAST_N, should_pause);
                        if resumed {
                            resume_plis.insert((sub.track_id.clone(), sub.rid_hint()));
                        }
                    }
                    if !user_paused {
                        if sub.is_paused_by(PauseReasons::LAST_N) {
                            paused_video_tracks.push(sub.track_id.clone());
                        } else {
                            active_video_tracks.push(sub.track_id.clone());
                        }
                    }
                }
            }

            if changed {
                bwe_dirty_subs.push(sub_id.clone());
                active_video_tracks.sort();
                paused_video_tracks.sort();
                self.events.push(RoomEvent::LastNChanged {
                    room_id: self.id.clone(),
                    subscriber_id: sub_id,
                    active_video_tracks,
                    paused_video_tracks,
                });
            }
        }

        for sub_id in bwe_dirty_subs {
            self.reconcile_bwe_for_subscriber(&sub_id, now);
        }

        if let Some(t) = now {
            for (track_id, rid) in resume_plis {
                if let Some(pli) = self.request_keyframe(t, &track_id, &rid) {
                    self.pending_keyframe_requests.push(pli);
                }
            }
        }
    }

    fn count_layer_demand(&self, track: &TrackState, rid: &str) -> usize {
        self.participants
            .values()
            .filter(|p| {
                p.subscriptions.get(&track.meta.track_id).is_some_and(|s| {
                    if s.is_paused() {
                        return false;
                    }
                    let demanded = sub_demanded_rid(s, track);
                    demanded == Some(rid)
                })
            })
            .count()
    }

    fn reconcile_dynacast(&mut self, now: Instant) {
        let mut track_ids: Vec<TrackId> = self.tracks.keys().cloned().collect();
        track_ids.sort();
        let delay = self.options.dynacast_pause_delay;

        for track_id in track_ids {
            let (publisher_id, rids, demands, ssrcs) = {
                let Some(track) = self.tracks.get(&track_id) else {
                    continue;
                };
                if track.meta.kind != RtpCodecKind::Video
                    || track.meta.muted
                    || track.svc_layers.is_some()
                {
                    continue;
                }
                let mut rids: BTreeSet<String> = BTreeSet::new();
                if let Some(ref announced) = track.announced_layers {
                    for l in announced {
                        rids.insert(l.rid.clone());
                    }
                }
                for r in track.rid_ssrc.keys() {
                    rids.insert(r.clone());
                }
                for r in track.dynacast.keys() {
                    rids.insert(r.clone());
                }
                if rids.is_empty() {
                    continue;
                }
                let mut demands = Vec::with_capacity(rids.len());
                let mut ssrcs = Vec::with_capacity(rids.len());
                for r in &rids {
                    demands.push(self.count_layer_demand(track, r));
                    ssrcs.push(track.rid_ssrc.get(r).copied());
                }
                (
                    track.meta.publisher_id.clone(),
                    rids.into_iter().collect::<Vec<_>>(),
                    demands,
                    ssrcs,
                )
            };

            let Some(track) = self.tracks.get_mut(&track_id) else {
                continue;
            };
            for ((rid, demand), ssrc) in rids.into_iter().zip(demands).zip(ssrcs) {
                let state = track
                    .dynacast
                    .entry(rid.clone())
                    .or_insert(DynacastLayerState::Active);
                if demand > 0 {
                    match *state {
                        DynacastLayerState::Active => {}
                        DynacastLayerState::PendingPause { .. } => {
                            *state = DynacastLayerState::Active;
                        }
                        DynacastLayerState::Paused => {
                            *state = DynacastLayerState::Active;
                            let directive = PublisherLayerDirective::ResumeLayer {
                                publisher_id: publisher_id.clone(),
                                track_id: track_id.clone(),
                                rid,
                                ssrc,
                            };
                            self.layer_directives.push(directive.clone());
                            self.events.push(RoomEvent::PublisherLayerDirective {
                                room_id: self.id.clone(),
                                directive,
                            });
                        }
                    }
                } else {
                    match *state {
                        DynacastLayerState::Active => {
                            if delay.is_zero() {
                                *state = DynacastLayerState::Paused;
                                let directive = PublisherLayerDirective::PauseLayer {
                                    publisher_id: publisher_id.clone(),
                                    track_id: track_id.clone(),
                                    rid,
                                    ssrc,
                                };
                                self.layer_directives.push(directive.clone());
                                self.events.push(RoomEvent::PublisherLayerDirective {
                                    room_id: self.id.clone(),
                                    directive,
                                });
                            } else {
                                *state = DynacastLayerState::PendingPause { zero_since: now };
                            }
                        }
                        DynacastLayerState::PendingPause { zero_since } => {
                            if now.saturating_duration_since(zero_since) >= delay {
                                *state = DynacastLayerState::Paused;
                                let directive = PublisherLayerDirective::PauseLayer {
                                    publisher_id: publisher_id.clone(),
                                    track_id: track_id.clone(),
                                    rid,
                                    ssrc,
                                };
                                self.layer_directives.push(directive.clone());
                                self.events.push(RoomEvent::PublisherLayerDirective {
                                    room_id: self.id.clone(),
                                    directive,
                                });
                            }
                        }
                        DynacastLayerState::Paused => {}
                    }
                }
            }
        }
    }

    fn collect_migration_directives(
        &self,
        target_node: &Option<String>,
    ) -> Vec<MigrationDirective> {
        let mut out = Vec::with_capacity(self.participants.len());
        for (peer_id, state) in &self.participants {
            let mut published_tracks: Vec<TrackId> = state.published.iter().cloned().collect();
            published_tracks.sort();
            let mut subscriptions: Vec<TrackId> = state.subscriptions.keys().cloned().collect();
            subscriptions.sort();
            let role = if published_tracks.is_empty() {
                MigrationRole::Subscriber
            } else {
                MigrationRole::Publisher
            };
            out.push(MigrationDirective {
                room_id: self.id.clone(),
                peer_id: peer_id.clone(),
                target_node: target_node.clone(),
                role,
                published_tracks,
                subscriptions,
                action: MigrationAction::ReconnectWithIceRestart,
            });
        }
        out
    }
}

fn initial_routing_mode(track: &TrackState) -> RoutingMode {
    if track.meta.kind == RtpCodecKind::Audio {
        return RoutingMode::Audio;
    }
    let is_svc = track.svc_layers.is_some()
        || track
            .dd_reader
            .structure()
            .is_some_and(|s| s.num_decode_targets > 1)
        || (matches!(
            track.meta.codec_rewriter,
            CodecRewriter::DependencyDescriptor { .. }
        ) && track.announced_layers.is_none());
    if is_svc {
        RoutingMode::Svc {
            router: SvcLayerRouter::new(),
            selector: None,
            initialized: false,
        }
    } else {
        RoutingMode::Simulcast(SubscriberLayers::default())
    }
}

fn sub_demanded_rid<'a>(sub: &'a Subscription, track: &TrackState) -> Option<&'a str> {
    let RoutingMode::Simulcast(layers) = &sub.routing else {
        return None;
    };
    if let Some(manual) = layers.manual()
        && track
            .announced_layers
            .as_ref()
            .is_none_or(|ls| ls.iter().any(|l| l.rid == manual))
    {
        return Some(manual);
    }
    layers.target().or_else(|| layers.current())
}

fn svc_layer_rid(target: SvcTarget) -> String {
    format!("s{}t{}", target.spatial, target.temporal)
}

fn track_layers(track: &mut TrackState, now: Instant, window: Duration) -> Vec<Layer> {
    if let Some(ref announced) = track.announced_layers {
        return announced.clone();
    }
    let mut layers: Vec<Layer> = track
        .rates
        .rates(now, window)
        .into_iter()
        .map(|(rid, bitrate_bps)| Layer { rid, bitrate_bps })
        .collect();
    layers.sort_by(|a, b| a.bitrate_bps.total_cmp(&b.bitrate_bps));
    layers
}

/// Internal single-source-of-truth drain state for [`RoomManager`].
///
/// Couples `target_node`, timestamps, and migration counters inside the active drain lifecycle
/// so no duplicate `drain_target_node` field can drift.
#[derive(Debug, Clone, Default)]
enum DrainTracker {
    #[default]
    Active,
    Draining {
        target_node: Option<String>,
        started_at: Instant,
        deadline: Option<Instant>,
        initial_peers: usize,
        migrated_peers: usize,
    },
    Drained {
        target_node: Option<String>,
        started_at: Instant,
        deadline: Option<Instant>,
        initial_peers: usize,
        migrated_peers: usize,
    },
}

/// Manages multiple independent [`Room`]s with zero-downtime node drain & participant migration
/// support.
#[derive(Default)]
pub struct RoomManager {
    default_config: RoomConfig,
    default_options: RoomOptions,
    rooms: HashMap<RoomId, Room>,
    drain: DrainTracker,
}

impl RoomManager {
    /// Creates a new manager using `default_config` (and default [`RoomOptions`]) for newly
    /// created rooms.
    #[must_use]
    pub fn new(default_config: RoomConfig) -> Self {
        Self::with_options(default_config, RoomOptions::default())
    }

    /// Creates a new manager using `default_config` and `default_options` for newly created
    /// rooms.
    #[must_use]
    pub fn with_options(default_config: RoomConfig, default_options: RoomOptions) -> Self {
        Self {
            default_config,
            default_options,
            rooms: HashMap::new(),
            drain: DrainTracker::Active,
        }
    }

    /// Configures the default Last-N video track cap applied to newly created rooms.
    #[must_use]
    pub fn with_default_max_forwarded_video_tracks(mut self, max_tracks: Option<usize>) -> Self {
        self.default_options.max_forwarded_video_tracks = max_tracks;
        self
    }

    /// Configures the default Dynacast pause hold-down delay applied to newly created rooms.
    #[must_use]
    pub fn with_default_dynacast_pause_delay(mut self, delay: Duration) -> Self {
        self.default_options.dynacast_pause_delay = delay;
        self
    }

    /// Gets or creates the room with `room_id`.
    pub fn room_mut(&mut self, room_id: impl Into<RoomId>) -> &mut Room {
        let id = room_id.into();
        let cfg = self.default_config;
        let opts = self.default_options;
        self.rooms
            .entry(id.clone())
            .or_insert_with(|| Room::with_options(id, cfg, opts))
    }

    /// Borrows an existing room by ID.
    #[must_use]
    pub fn room(&self, room_id: &str) -> Option<&Room> {
        self.rooms.get(room_id)
    }

    /// Removes an empty or finished room, updating drain state if the last remaining peers
    /// departed.
    pub fn remove_room(&mut self, room_id: &str) -> Option<Room> {
        let removed = self.rooms.remove(room_id);
        if let Some(ref room) = removed {
            let count = room.participant_count();
            if let DrainTracker::Draining { migrated_peers, .. }
            | DrainTracker::Drained { migrated_peers, .. } = &mut self.drain
            {
                *migrated_peers = migrated_peers.saturating_add(count);
            }
            self.reconcile_drain_state();
        }
        removed
    }

    /// Lists all active room IDs.
    #[must_use]
    pub fn room_ids(&self) -> Vec<&str> {
        self.rooms.keys().map(String::as_str).collect()
    }

    /// Joins `participant_id` to `room_id`, creating the room if absent.
    ///
    /// Returns [`Err(RoomError::NodeDraining)`](RoomError::NodeDraining) while the node is
    /// draining or drained so new joins are steered to `target_node`.
    pub fn join_room(
        &mut self,
        room_id: impl Into<RoomId>,
        participant_id: impl Into<ParticipantId>,
    ) -> Result<bool, RoomError> {
        match &self.drain {
            DrainTracker::Active => Ok(self.room_mut(room_id).join(participant_id)),
            DrainTracker::Draining { target_node, .. }
            | DrainTracker::Drained { target_node, .. } => Err(RoomError::NodeDraining {
                target_node: target_node.clone(),
            }),
        }
    }

    /// Removes `participant_id` from `room_id` at `now`, advancing drain migration progress and
    /// transitioning [`DrainState::Draining`] to [`DrainState::Drained`] once `remaining_peers`
    /// reaches zero.
    pub fn leave_room(&mut self, room_id: &str, participant_id: &str, now: Instant) -> bool {
        let left = self
            .rooms
            .get_mut(room_id)
            .is_some_and(|room| room.leave(participant_id, now));
        if left {
            if let DrainTracker::Draining { migrated_peers, .. }
            | DrainTracker::Drained { migrated_peers, .. } = &mut self.drain
            {
                *migrated_peers = migrated_peers.saturating_add(1);
            }
            self.reconcile_drain_state();
        }
        left
    }

    /// Initiates a zero-downtime SFU node drain.
    ///
    /// Rejects subsequent [`Self::join_room`] calls with [`RoomError::NodeDraining`] and emits
    /// structured [`MigrationDirective`]s for every active participant across all rooms, ordered
    /// subscribers first and publishers second so receivers reconnect seamlessly before
    /// publishers shift. If no active peers remain, transitions immediately to
    /// [`DrainState::Drained`].
    pub fn begin_drain(
        &mut self,
        target_node: Option<String>,
        now: Instant,
        deadline: Option<Instant>,
    ) -> Vec<MigrationDirective> {
        let mut directives = Vec::new();
        for room in self.rooms.values() {
            directives.extend(room.collect_migration_directives(&target_node));
        }
        directives.sort_by(|a, b| {
            a.role
                .cmp(&b.role)
                .then_with(|| a.room_id.cmp(&b.room_id))
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });

        let remaining_peers = directives.len();
        if remaining_peers == 0 {
            self.drain = DrainTracker::Drained {
                target_node,
                started_at: now,
                deadline,
                initial_peers: 0,
                migrated_peers: 0,
            };
        } else {
            self.drain = DrainTracker::Draining {
                target_node,
                started_at: now,
                deadline,
                initial_peers: remaining_peers,
                migrated_peers: 0,
            };
        }
        directives
    }

    /// Cancels an active or completed drain, returning this node to [`DrainState::Active`] so
    /// new room joins are accepted again.
    pub fn cancel_drain(&mut self) {
        self.drain = DrainTracker::Active;
    }

    /// Returns `true` if this node is currently draining or already drained.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        !matches!(self.drain, DrainTracker::Active)
    }

    /// Returns a live [`DrainStatus`] snapshot across all managed rooms.
    ///
    /// Always reflects live ground truth: never reports [`DrainState::Drained`] while
    /// `remaining_peers > 0` even if a room was mutated directly via [`Self::room_mut`].
    #[must_use]
    pub fn drain_status(&self) -> DrainStatus {
        let mut remaining_rooms = 0usize;
        let mut remaining_peers = 0usize;
        for room in self.rooms.values() {
            let count = room.participant_count();
            if count > 0 {
                remaining_rooms += 1;
                remaining_peers += count;
            }
        }
        let (state, migrated_peers) = match &self.drain {
            DrainTracker::Active => (DrainState::Active, 0),
            DrainTracker::Draining {
                target_node,
                started_at,
                deadline,
                initial_peers,
                migrated_peers,
            }
            | DrainTracker::Drained {
                target_node,
                started_at,
                deadline,
                initial_peers,
                migrated_peers,
            } => {
                let state = if remaining_peers == 0 {
                    DrainState::Drained
                } else {
                    DrainState::Draining {
                        target_node: target_node.clone(),
                        started_at: *started_at,
                        deadline: *deadline,
                    }
                };
                let migrated = (*migrated_peers).max(initial_peers.saturating_sub(remaining_peers));
                (state, migrated)
            }
        };
        DrainStatus {
            state,
            remaining_rooms,
            remaining_peers,
            migrated_peers,
        }
    }

    fn reconcile_drain_state(&mut self) {
        let remaining_peers: usize = self.rooms.values().map(Room::participant_count).sum();
        self.drain = match std::mem::take(&mut self.drain) {
            DrainTracker::Active => DrainTracker::Active,
            DrainTracker::Draining {
                target_node,
                started_at,
                deadline,
                initial_peers,
                migrated_peers,
            }
            | DrainTracker::Drained {
                target_node,
                started_at,
                deadline,
                initial_peers,
                migrated_peers,
            } => {
                if remaining_peers == 0 {
                    DrainTracker::Drained {
                        target_node,
                        started_at,
                        deadline,
                        initial_peers,
                        migrated_peers,
                    }
                } else {
                    DrainTracker::Draining {
                        target_node,
                        started_at,
                        deadline,
                        initial_peers,
                        migrated_peers,
                    }
                }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use rtci::rtcp::transport_feedbacks::pause_resume::PauseResumeType;
    use rtci::rtp::codec::dependency_descriptor::{
        DecodeTargetIndication, FrameDependencyStructure, FrameDependencyTemplate,
    };

    #[test]
    fn multi_publisher_room_selective_subscription_and_bwe_allocation() {
        let t0 = Instant::now();
        let mut mgr = RoomManager::new(RoomConfig::default());
        let room = mgr.room_mut("standup");

        room.join("alice");
        room.join("bob");
        room.join("carol");

        room.publish_track(PublishedTrack {
            track_id: "alice-vid".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.publish_track(PublishedTrack {
            track_id: "bob-vid".into(),
            publisher_id: "bob".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });

        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_200_000.0,
            },
        ];
        room.set_track_layers("alice-vid", layers.clone());
        room.set_track_layers("bob-vid", layers);

        assert!(room.subscribe("carol", "alice-vid", TrackPriority::Pinned));
        assert!(room.subscribe("carol", "bob-vid", TrackPriority::Background));

        // Tight BWE pauses bob-vid while keeping pinned alice-vid on "q".
        let allocs = room.update_subscriber_bwe("carol", t0, 260_000.0);
        let alice_alloc = allocs.iter().find(|a| a.track_id == "alice-vid").unwrap();
        let bob_alloc = allocs.iter().find(|a| a.track_id == "bob-vid").unwrap();
        assert_eq!(alice_alloc.selected_rid.as_deref(), Some("q"));
        assert!(bob_alloc.paused);

        let pkt = rtp::Packet {
            header: rtp::header::Header {
                ssrc: 1001,
                sequence_number: 1,
                timestamp: 3000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };
        let (fwd, _) = room.ingest_rtp(t0, "alice-vid", "q", true, &pkt);
        assert_eq!(fwd.len(), 1);
        assert_eq!(fwd[0].subscriber_id, "carol");

        // Bob's paused video is not forwarded to Carol.
        let (fwd_bob, _) = room.ingest_rtp(t0, "bob-vid", "q", true, &pkt);
        assert!(fwd_bob.is_empty());
    }

    #[test]
    fn room_coalesces_plis_per_track_and_rid_across_join_storm() {
        let t0 = Instant::now();
        let mut cfg = RoomConfig::default();
        cfg.layer_policy.keyframe_interval = Duration::from_millis(500);
        let mut room = Room::new("webinar", cfg);

        room.publish_track(PublishedTrack {
            track_id: "stage-vid".into(),
            publisher_id: "host".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.publish_track(PublishedTrack {
            track_id: "slides-vid".into(),
            publisher_id: "host".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_500_000.0,
            },
        ];
        room.set_track_layers("stage-vid", layers.clone());
        room.set_track_layers("slides-vid", layers);

        let make_pkt = |seq: u16| rtp::Packet {
            header: rtp::header::Header {
                ssrc: 4242,
                sequence_number: seq,
                timestamp: u32::from(seq) * 3000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };

        // Join storm: 100 viewers join staggered 4 ms apart (400 ms < 500 ms keyframe_interval).
        // Only ONE PLI should be emitted for ("stage-vid", "q") across the entire burst.
        let mut total_plis = 0usize;
        for i in 0..100u16 {
            let viewer = format!("viewer-{i}");
            room.join(viewer.clone());
            assert!(room.subscribe(&viewer, "stage-vid", TrackPriority::Normal));
            let now = t0 + Duration::from_millis(u64::from(i) * 4);
            let (_, plis) = room.ingest_rtp(now, "stage-vid", "q", false, &make_pkt(i + 1));
            total_plis += plis.len();
        }
        assert_eq!(
            total_plis, 1,
            "100 staggered viewers within keyframe_interval must coalesce to 1 PLI"
        );

        // A different RID ("f") on the same track gets its own independent cooldown.
        room.join("hd-viewer");
        assert!(room.subscribe("hd-viewer", "stage-vid", TrackPriority::Normal));
        assert!(room.set_subscription_layer("hd-viewer", "stage-vid", Some("f".into())));
        let (_, plis_f) = room.ingest_rtp(
            t0 + Duration::from_millis(200),
            "stage-vid",
            "q",
            false,
            &make_pkt(200),
        );
        assert_eq!(
            plis_f,
            vec![KeyframeRequest {
                publisher_id: "host".into(),
                track_id: "stage-vid".into(),
                rid: "f".into(),
            }]
        );

        // A different track ("slides-vid", "q") gets its own independent cooldown.
        room.join("slides-viewer");
        assert!(room.subscribe("slides-viewer", "slides-vid", TrackPriority::Normal));
        let (_, plis_slides) = room.ingest_rtp(
            t0 + Duration::from_millis(200),
            "slides-vid",
            "q",
            false,
            &make_pkt(201),
        );
        assert_eq!(
            plis_slides,
            vec![KeyframeRequest {
                publisher_id: "host".into(),
                track_id: "slides-vid".into(),
                rid: "q".into(),
            }]
        );

        // Explicit room.request_keyframe respects the same per-(track_id, rid) cooldown.
        assert!(
            room.request_keyframe(t0 + Duration::from_millis(450), "stage-vid", "q")
                .is_none()
        );

        // Once keyframe_interval (500 ms) has elapsed, another PLI is allowed.
        let (_, plis_after) = room.ingest_rtp(
            t0 + Duration::from_millis(500),
            "stage-vid",
            "q",
            false,
            &make_pkt(300),
        );
        assert_eq!(
            plis_after,
            vec![KeyframeRequest {
                publisher_id: "host".into(),
                track_id: "stage-vid".into(),
                rid: "q".into(),
            }]
        );
    }

    #[test]
    fn room_manager_drain_lifecycle_orders_subscribers_before_publishers_and_cancels() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(30);
        let mut mgr = RoomManager::new(RoomConfig::default());

        assert_eq!(mgr.drain_status().state, DrainState::Active);
        assert!(mgr.join_room("alpha", "pub-alice").unwrap());
        assert!(mgr.join_room("alpha", "sub-bob").unwrap());
        assert!(mgr.join_room("beta", "sub-carol").unwrap());

        mgr.room_mut("alpha").publish_track(PublishedTrack {
            track_id: "alice-cam".into(),
            publisher_id: "pub-alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        assert!(
            mgr.room_mut("alpha")
                .subscribe("sub-bob", "alice-cam", TrackPriority::Normal)
        );

        // Begin drain: subscribers MUST be ordered before publishers!
        let directives = mgr.begin_drain(Some("sfu-node-2".into()), t0, Some(deadline));
        assert_eq!(directives.len(), 3);
        assert_eq!(directives[0].role, MigrationRole::Subscriber);
        assert_eq!(directives[0].peer_id, "sub-bob");
        assert_eq!(directives[0].room_id, "alpha");
        assert_eq!(directives[0].subscriptions, vec!["alice-cam"]);
        assert!(directives[0].published_tracks.is_empty());
        assert_eq!(directives[0].target_node.as_deref(), Some("sfu-node-2"));
        assert_eq!(
            directives[0].action,
            MigrationAction::ReconnectWithIceRestart
        );

        assert_eq!(directives[1].role, MigrationRole::Subscriber);
        assert_eq!(directives[1].peer_id, "sub-carol");
        assert_eq!(directives[1].room_id, "beta");

        assert_eq!(directives[2].role, MigrationRole::Publisher);
        assert_eq!(directives[2].peer_id, "pub-alice");
        assert_eq!(directives[2].published_tracks, vec!["alice-cam"]);

        // New room joins MUST be rejected with RoomError::NodeDraining carrying target_node.
        let join_err = mgr.join_room("alpha", "newcomer").unwrap_err();
        assert_eq!(
            join_err,
            RoomError::NodeDraining {
                target_node: Some("sfu-node-2".into()),
            }
        );

        let status = mgr.drain_status();
        assert_eq!(
            status.state,
            DrainState::Draining {
                target_node: Some("sfu-node-2".into()),
                started_at: t0,
                deadline: Some(deadline),
            }
        );
        assert_eq!(status.remaining_rooms, 2);
        assert_eq!(status.remaining_peers, 3);
        assert_eq!(status.migrated_peers, 0);

        // Cancel drain restores Active and permits joins again.
        mgr.cancel_drain();
        assert_eq!(mgr.drain_status().state, DrainState::Active);
        assert!(mgr.join_room("alpha", "newcomer").unwrap());

        // Drain again and depart every peer until remaining_peers == 0 -> DrainState::Drained.
        let directives2 = mgr.begin_drain(Some("sfu-node-3".into()), t0, None);
        assert_eq!(directives2.len(), 4);
        assert!(mgr.leave_room("alpha", "sub-bob", t0 + Duration::from_secs(1)));
        assert!(mgr.leave_room("alpha", "newcomer", t0 + Duration::from_secs(2)));
        assert!(mgr.leave_room("beta", "sub-carol", t0 + Duration::from_secs(3)));

        let mid = mgr.drain_status();
        assert_eq!(mid.remaining_rooms, 1);
        assert_eq!(mid.remaining_peers, 1);
        assert_eq!(mid.migrated_peers, 3);
        assert!(matches!(mid.state, DrainState::Draining { .. }));

        assert!(mgr.leave_room("alpha", "pub-alice", t0 + Duration::from_secs(4)));
        let done = mgr.drain_status();
        assert_eq!(done.state, DrainState::Drained);
        assert_eq!(done.remaining_rooms, 0);
        assert_eq!(done.remaining_peers, 0);
        assert_eq!(done.migrated_peers, 4);
        // Even in Drained state, new joins remain rejected until cancel_drain().
        assert!(matches!(
            mgr.join_room("gamma", "latecomer"),
            Err(RoomError::NodeDraining {
                target_node: Some(ref n)
            }) if n == "sfu-node-3"
        ));

        // Draining an already-empty RoomManager transitions straight to Drained.
        let mut empty_mgr = RoomManager::new(RoomConfig::default());
        assert!(empty_mgr.begin_drain(None, t0, None).is_empty());
        assert_eq!(empty_mgr.drain_status().state, DrainState::Drained);
    }

    #[test]
    fn dynacast_hold_down_hysteresis_cancellation_and_rtcp_pause_resume() {
        let t0 = Instant::now();
        let mut room = Room::new("dynacast-room", RoomConfig::default())
            .with_dynacast_pause_delay(Duration::from_secs(3));

        room.publish_track(PublishedTrack {
            track_id: "alice-vid".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.set_track_layers(
            "alice-vid",
            vec![
                Layer {
                    rid: "q".into(),
                    bitrate_bps: 150_000.0,
                },
                Layer {
                    rid: "f".into(),
                    bitrate_bps: 1_500_000.0,
                },
            ],
        );
        room.set_track_layer_ssrc("alice-vid", "q", 0x1111_0001);
        room.set_track_layer_ssrc("alice-vid", "f", 0x1111_0002);

        room.join("bob");
        assert!(room.subscribe("bob", "alice-vid", TrackPriority::Normal));
        assert!(room.set_subscription_layer("bob", "alice-vid", Some("f".into())));

        // At t0: "f" has demand 1, "q" has demand 0 -> starts hold-down for "q", no pause yet.
        assert_eq!(room.layer_demand("alice-vid", "f"), 1);
        assert_eq!(room.layer_demand("alice-vid", "q"), 0);
        assert!(room.poll_dynacast(t0).is_empty());
        assert!(room.poll_dynacast(t0 + Duration::from_secs(2)).is_empty());

        // At t0 + 3s: hold-down expires -> PauseLayer emitted for "q" with its SSRC!
        let paused = room.poll_dynacast(t0 + Duration::from_secs(3));
        assert_eq!(
            paused,
            vec![PublisherLayerDirective::PauseLayer {
                publisher_id: "alice".into(),
                track_id: "alice-vid".into(),
                rid: "q".into(),
                ssrc: Some(0x1111_0001),
            }]
        );
        assert!(room.is_layer_paused_by_dynacast("alice-vid", "q"));

        // Helper converts PauseLayer cleanly into RFC 7728 RTCP PauseResume.
        let rtcp_pause = paused[0].to_rtcp_pause_resume(0xABCD_0001, 7).unwrap();
        assert_eq!(rtcp_pause.sender_ssrc, 0xABCD_0001);
        assert_eq!(rtcp_pause.entries.len(), 1);
        assert_eq!(rtcp_pause.entries[0].typ, PauseResumeType::Pause);
        assert_eq!(rtcp_pause.entries[0].target_ssrc, 0x1111_0001);
        assert_eq!(rtcp_pause.entries[0].pause_id, 7);

        // Bob switches to "q" at t0 + 4s -> "q" immediately emits ResumeLayer (0 -> 1),
        // while "f" enters PendingPause (1 -> 0).
        assert!(room.set_subscription_layer("bob", "alice-vid", Some("q".into())));
        let resumed = room.poll_dynacast(t0 + Duration::from_secs(4));
        assert_eq!(
            resumed,
            vec![PublisherLayerDirective::ResumeLayer {
                publisher_id: "alice".into(),
                track_id: "alice-vid".into(),
                rid: "q".into(),
                ssrc: Some(0x1111_0001),
            }]
        );
        assert!(!room.is_layer_paused_by_dynacast("alice-vid", "q"));

        let mut pause_id = 10;
        let batch = directives_to_pause_resume_rtcp(0xABCD_0001, &resumed, &mut pause_id);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, "alice");
        assert_eq!(batch[0].1.entries[0].typ, PauseResumeType::Resume);
        assert_eq!(batch[0].1.entries[0].pause_id, 10);
        assert_eq!(pause_id, 11);

        // Demand for "f" returns at t0 + 5s (before 3s hold-down expires) -> cancels pending pause
        // with zero thrashing directives!
        room.join("carol");
        assert!(room.subscribe("carol", "alice-vid", TrackPriority::Normal));
        assert!(room.set_subscription_layer("carol", "alice-vid", Some("f".into())));
        assert!(room.poll_dynacast(t0 + Duration::from_secs(5)).is_empty());
        assert!(room.poll_dynacast(t0 + Duration::from_secs(10)).is_empty());
        assert!(!room.is_layer_paused_by_dynacast("alice-vid", "f"));

        // Carol leaves at t0 + 11s -> "f" demand drops 1 -> 0 and pauses after 3s (t0 + 14s).
        assert!(room.leave("carol", t0 + Duration::from_secs(11)));
        assert!(room.poll_dynacast(t0 + Duration::from_secs(13)).is_empty());
        let paused_f = room.poll_dynacast(t0 + Duration::from_secs(14));
        assert_eq!(
            paused_f,
            vec![PublisherLayerDirective::PauseLayer {
                publisher_id: "alice".into(),
                track_id: "alice-vid".into(),
                rid: "f".into(),
                ssrc: Some(0x1111_0002),
            }]
        );
    }

    #[test]
    fn last_n_video_cap_keeps_pinned_promotes_active_speaker_and_triggers_pli() {
        let t0 = Instant::now();
        let mut room = Room::with_options(
            "gallery",
            RoomConfig::default(),
            RoomOptions::new().with_max_forwarded_video_tracks(Some(2)),
        );

        for (pub_id, track_id) in [
            ("alice", "alice-vid"),
            ("bob", "bob-vid"),
            ("carol", "carol-vid"),
            ("dave", "dave-vid"),
        ] {
            room.publish_track(PublishedTrack {
                track_id: track_id.into(),
                publisher_id: pub_id.into(),
                kind: RtpCodecKind::Video,
                clock_rate: 90_000,
                codec_rewriter: CodecRewriter::None,
                muted: false,
            });
        }

        room.join("viewer");
        assert!(room.subscribe("viewer", "alice-vid", TrackPriority::Pinned));
        assert!(room.subscribe("viewer", "bob-vid", TrackPriority::Normal));
        assert!(room.subscribe("viewer", "carol-vid", TrackPriority::Normal));
        assert!(room.subscribe("viewer", "dave-vid", TrackPriority::Normal));

        // Pinned alice-vid stays active; among Normal idle tracks only 1 additional fits (cap=2).
        assert!(!room.is_subscription_paused_by_last_n("viewer", "alice-vid"));
        assert_eq!(room.forwarded_video_tracks("viewer").len(), 2);

        // Bob speaks at t0 -> active set becomes [alice-vid (Pinned), bob-vid (ActiveSpeaker)].
        room.observe_audio_level(
            "bob",
            AudioLevelExtension {
                level: 20,
                voice: true,
            },
            t0,
        );
        // Audio track from dave is NEVER capped by Last-N even when video cap is full.
        room.publish_track(PublishedTrack {
            track_id: "dave-aud".into(),
            publisher_id: "dave".into(),
            kind: RtpCodecKind::Audio,
            clock_rate: 48_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        assert!(room.subscribe("viewer", "dave-aud", TrackPriority::Normal));
        assert!(!room.is_subscription_paused_by_last_n("viewer", "dave-aud"));

        assert_eq!(
            room.forwarded_video_tracks("viewer"),
            vec!["alice-vid".to_owned(), "bob-vid".to_owned()]
        );
        assert!(room.is_subscription_paused_by_last_n("viewer", "carol-vid"));
        assert!(room.is_subscription_paused_by_last_n("viewer", "dave-vid"));
        let _ = room.drain_keyframe_requests();

        // After speaker hold_time, Dave speaks loudly -> Dave displaces Bob, Pinned Alice stays
        // active, and a coalesced PLI is emitted for dave-vid!
        let t1 = t0 + Duration::from_secs(1);
        room.observe_audio_level(
            "dave",
            AudioLevelExtension {
                level: 10,
                voice: true,
            },
            t1,
        );
        assert_eq!(
            room.forwarded_video_tracks("viewer"),
            vec!["alice-vid".to_owned(), "dave-vid".to_owned()]
        );
        assert!(!room.is_subscription_paused_by_last_n("viewer", "alice-vid"));
        assert!(!room.is_subscription_paused_by_last_n("viewer", "dave-vid"));
        assert!(room.is_subscription_paused_by_last_n("viewer", "bob-vid"));
        assert!(room.is_subscription_paused_by_last_n("viewer", "carol-vid"));

        let plis = room.drain_keyframe_requests();
        assert_eq!(
            plis,
            vec![KeyframeRequest {
                publisher_id: "dave".into(),
                track_id: "dave-vid".into(),
                rid: String::new(),
            }]
        );

        // Forwarding obeys Last-N: Dave's video forwards, Bob's paused video is dropped.
        let pkt = rtp::Packet {
            header: rtp::header::Header {
                ssrc: 7001,
                sequence_number: 1,
                timestamp: 3000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3]),
        };
        let (fwd_dave, _) = room.ingest_rtp(t1, "dave-vid", "", true, &pkt);
        assert_eq!(fwd_dave.len(), 1);
        assert_eq!(fwd_dave[0].subscriber_id, "viewer");

        let (fwd_bob, _) = room.ingest_rtp(t1, "bob-vid", "", true, &pkt);
        assert!(fwd_bob.is_empty());

        // Audio from dave continues forwarding unaffected by video Last-N cap.
        let (fwd_aud, _) = room.ingest_rtp(t1, "dave-aud", "", false, &pkt);
        assert_eq!(fwd_aud.len(), 1);
    }

    #[test]
    fn room_vp9_svc_per_subscriber_spatial_temporal_switching_and_bwe() {
        let t0 = Instant::now();
        let mut room = Room::new("svc-vp9-room", RoomConfig::default());

        room.publish_track(PublishedTrack {
            track_id: "cam-vp9".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::Vp9,
            muted: false,
        });
        assert!(room.set_track_svc_layers(
            "cam-vp9",
            vec![
                SvcLayer {
                    target: SvcTarget {
                        spatial: 0,
                        temporal: 0,
                    },
                    bitrate_bps: 150_000.0,
                },
                SvcLayer {
                    target: SvcTarget {
                        spatial: 0,
                        temporal: 1,
                    },
                    bitrate_bps: 300_000.0,
                },
                SvcLayer {
                    target: SvcTarget {
                        spatial: 1,
                        temporal: 1,
                    },
                    bitrate_bps: 1_200_000.0,
                },
            ],
        ));
        assert!(room.is_track_svc("cam-vp9"));

        room.join("low-sub");
        room.join("hd-sub");
        assert!(room.subscribe("low-sub", "cam-vp9", TrackPriority::Normal));
        assert!(room.subscribe("hd-sub", "cam-vp9", TrackPriority::Normal));

        // Low-BWE subscriber gets S0T0; HD subscriber pinned to S1T1.
        room.update_subscriber_bwe("low-sub", t0, 260_000.0);
        assert!(room.set_subscription_svc_target(
            "hd-sub",
            "cam-vp9",
            Some(SvcTarget {
                spatial: 1,
                temporal: 1,
            }),
        ));

        let make_vp9 = |seq: u16, pid: u16, sid: u8, tid: u8, keyframe: bool| {
            // I=1 (0x80), P=(!keyframe << 6), L=1 (0x20), F=0, B=1 (0x08), E=1 (0x04)
            let first = 0x80 | if keyframe { 0 } else { 0x40 } | 0x20 | 0x08 | 0x04;
            let layer = ((tid & 0x07) << 5) | ((sid & 0x07) << 1);
            rtp::Packet {
                header: rtp::header::Header {
                    ssrc: 9001,
                    sequence_number: seq,
                    timestamp: u32::from(seq) * 3000,
                    ..Default::default()
                },
                payload: Bytes::from(vec![
                    first,
                    0x80 | ((pid >> 8) as u8 & 0x7f),
                    pid as u8,
                    layer,
                    1,
                    0xAA,
                ]),
            }
        };

        // 1. Keyframe at S0T0: both subscribers receive it; hd-sub switches up to S1T1.
        let (fwd0, _) = room.ingest_rtp(t0, "cam-vp9", "", true, &make_vp9(100, 10, 0, 0, true));
        assert_eq!(fwd0.len(), 2);

        // 2. Inter frame at S0T1: low-sub drops it (closes seq gap), hd-sub receives it.
        let (fwd1, _) = room.ingest_rtp(
            t0 + Duration::from_millis(33),
            "cam-vp9",
            "",
            false,
            &make_vp9(101, 11, 0, 1, false),
        );
        assert_eq!(fwd1.len(), 1);
        assert_eq!(fwd1[0].subscriber_id, "hd-sub");

        // 3. Inter frame at S1T0: low-sub drops it, hd-sub receives it.
        let (fwd2, _) = room.ingest_rtp(
            t0 + Duration::from_millis(66),
            "cam-vp9",
            "",
            false,
            &make_vp9(102, 12, 1, 0, false),
        );
        assert_eq!(fwd2.len(), 1);
        assert_eq!(fwd2[0].subscriber_id, "hd-sub");

        // 4. Next S0T0 frame: both receive it, and low-sub sees continuous sequence number 101!
        let (fwd3, _) = room.ingest_rtp(
            t0 + Duration::from_millis(100),
            "cam-vp9",
            "",
            false,
            &make_vp9(103, 13, 0, 0, false),
        );
        assert_eq!(fwd3.len(), 2);
        let low_pkt = fwd3.iter().find(|f| f.subscriber_id == "low-sub").unwrap();
        assert_eq!(low_pkt.packet.header.sequence_number, 101);
        let hd_pkt = fwd3.iter().find(|f| f.subscriber_id == "hd-sub").unwrap();
        assert_eq!(hd_pkt.packet.header.sequence_number, 103);

        // 5. BWE upgrade for low-sub (after up_hold) upgrades target to S1T1 and triggers PLI
        //    until a keyframe arrives, at which point S1T1 frames start forwarding.
        let t_probe = t0 + Duration::from_secs(1);
        room.update_subscriber_bwe("low-sub", t_probe, 2_000_000.0);
        let t_up = t_probe + Duration::from_secs(3);
        room.update_subscriber_bwe("low-sub", t_up, 2_000_000.0);
        assert_eq!(
            room.subscription_svc_target("low-sub", "cam-vp9"),
            Some((
                SvcTarget {
                    spatial: 0,
                    temporal: 0
                },
                SvcTarget {
                    spatial: 1,
                    temporal: 1
                }
            ))
        );
        let (_, plis) =
            room.ingest_rtp(t_up, "cam-vp9", "", false, &make_vp9(104, 14, 1, 0, false));
        assert_eq!(
            plis,
            vec![KeyframeRequest {
                publisher_id: "alice".into(),
                track_id: "cam-vp9".into(),
                rid: String::new(),
            }]
        );
        // Keyframe unlocks S1T1 for low-sub!
        let (fwd_kf, _) = room.ingest_rtp(
            t_up + Duration::from_millis(33),
            "cam-vp9",
            "",
            true,
            &make_vp9(105, 15, 0, 0, true),
        );
        assert_eq!(fwd_kf.len(), 2);
        let (fwd_s1, _) = room.ingest_rtp(
            t_up + Duration::from_millis(66),
            "cam-vp9",
            "",
            false,
            &make_vp9(106, 16, 1, 1, false),
        );
        assert_eq!(fwd_s1.len(), 2);
    }

    #[test]
    fn room_dependency_descriptor_svc_rewrites_frame_number_and_switches_decode_targets() {
        let t0 = Instant::now();
        let ext_id = 7u8;
        let structure = FrameDependencyStructure {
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
        };

        let mut room = Room::new("svc-av1-room", RoomConfig::default());
        room.publish_track(PublishedTrack {
            track_id: "cam-av1".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::DependencyDescriptor { ext_id },
            muted: false,
        });
        room.join("t0-sub");
        room.join("t1-sub");
        assert!(room.subscribe("t0-sub", "cam-av1", TrackPriority::Normal));
        assert!(room.subscribe("t1-sub", "cam-av1", TrackPriority::Normal));
        assert!(room.set_subscription_svc_target(
            "t0-sub",
            "cam-av1",
            Some(SvcTarget {
                spatial: 0,
                temporal: 0,
            }),
        ));
        assert!(room.set_subscription_svc_target(
            "t1-sub",
            "cam-av1",
            Some(SvcTarget {
                spatial: 0,
                temporal: 1,
            }),
        ));

        let make_dd_pkt = |seq: u16, template_idx: usize, frame_num: u16, attach: bool| {
            let mut dd =
                DependencyDescriptor::from_template(&structure, template_idx, frame_num).unwrap();
            if attach {
                dd.attached_structure = Some(structure.clone());
            }
            let mut pkt = rtp::Packet {
                header: rtp::header::Header {
                    ssrc: 5555,
                    sequence_number: seq,
                    timestamp: u32::from(seq) * 3000,
                    extension: true,
                    extension_profile: 0xBEDE,
                    ..Default::default()
                },
                payload: Bytes::from_static(&[0x01, 0x02, 0x03]),
            };
            pkt.header
                .set_extension(ext_id, dd.marshal(&structure).unwrap())
                .unwrap();
            pkt
        };

        // Frame 100 (T0, attached structure): both subscribers receive it.
        let (fwd0, _) = room.ingest_rtp(t0, "cam-av1", "", true, &make_dd_pkt(10, 0, 100, true));
        assert_eq!(fwd0.len(), 2);
        assert_eq!(
            room.subscription_svc_target("t0-sub", "cam-av1"),
            Some((
                SvcTarget {
                    spatial: 0,
                    temporal: 0
                },
                SvcTarget {
                    spatial: 0,
                    temporal: 0
                }
            ))
        );
        assert_eq!(
            room.subscription_svc_target("t1-sub", "cam-av1"),
            Some((
                SvcTarget {
                    spatial: 0,
                    temporal: 1
                },
                SvcTarget {
                    spatial: 0,
                    temporal: 1
                }
            ))
        );

        // Frame 101 (T1 discardable): only t1-sub receives it; t0-sub skips it.
        let (fwd1, _) = room.ingest_rtp(
            t0 + Duration::from_millis(33),
            "cam-av1",
            "",
            false,
            &make_dd_pkt(11, 1, 101, false),
        );
        assert_eq!(fwd1.len(), 1);
        assert_eq!(fwd1[0].subscriber_id, "t1-sub");

        // Frame 102 (T0): both receive it; t0-sub has BOTH RTP seq (11) and DD frame_number (101)
        // rewritten continuously without gaps!
        let (fwd2, _) = room.ingest_rtp(
            t0 + Duration::from_millis(66),
            "cam-av1",
            "",
            false,
            &make_dd_pkt(12, 0, 102, false),
        );
        assert_eq!(fwd2.len(), 2);
        let t0_pkt = fwd2.iter().find(|f| f.subscriber_id == "t0-sub").unwrap();
        assert_eq!(t0_pkt.packet.header.sequence_number, 11);
        let raw_dd = t0_pkt.packet.header.get_extension(ext_id).unwrap();
        let (_, _, _, wire_fn) = DependencyDescriptor::unmarshal_mandatory(&raw_dd).unwrap();
        assert_eq!(wire_fn, 101);
    }

    #[test]
    fn b6_routing_mode_rejects_cross_mode_pinning_on_audio_simulcast_and_svc() {
        let mut room = Room::new("b6-routing", RoomConfig::default());
        room.publish_track(PublishedTrack {
            track_id: "mic".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Audio,
            clock_rate: 48_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.publish_track(PublishedTrack {
            track_id: "cam-sim".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.publish_track(PublishedTrack {
            track_id: "cam-svc".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::Vp9,
            muted: false,
        });
        assert!(!room.set_track_svc_layers(
            "mic",
            vec![SvcLayer {
                target: SvcTarget {
                    spatial: 0,
                    temporal: 0,
                },
                bitrate_bps: 64_000.0,
            }],
        ));
        assert!(room.set_track_svc_layers(
            "cam-svc",
            vec![SvcLayer {
                target: SvcTarget {
                    spatial: 0,
                    temporal: 0,
                },
                bitrate_bps: 150_000.0,
            }],
        ));

        room.join("bob");
        assert!(room.subscribe("bob", "mic", TrackPriority::Normal));
        assert!(room.subscribe("bob", "cam-sim", TrackPriority::Normal));
        assert!(room.subscribe("bob", "cam-svc", TrackPriority::Normal));

        // Audio rejects BOTH simulcast RID and SVC target pinning.
        assert!(!room.set_subscription_layer("bob", "mic", Some("f".into())));
        assert!(!room.set_subscription_svc_target(
            "bob",
            "mic",
            Some(SvcTarget {
                spatial: 0,
                temporal: 0,
            })
        ));
        assert_eq!(room.subscription_svc_target("bob", "mic"), None);

        // Simulcast video accepts RID pinning and rejects SVC target pinning.
        assert!(room.set_subscription_layer("bob", "cam-sim", Some("q".into())));
        assert!(!room.set_subscription_svc_target(
            "bob",
            "cam-sim",
            Some(SvcTarget {
                spatial: 0,
                temporal: 0,
            })
        ));
        assert_eq!(room.subscription_svc_target("bob", "cam-sim"), None);

        // SVC video accepts SVC target pinning and rejects simulcast RID pinning.
        assert!(!room.set_subscription_layer("bob", "cam-svc", Some("q".into())));
        assert!(room.set_subscription_svc_target(
            "bob",
            "cam-svc",
            Some(SvcTarget {
                spatial: 0,
                temporal: 0,
            })
        ));
        assert!(room.subscription_svc_target("bob", "cam-svc").is_some());
    }

    #[test]
    fn b6_bwe_pause_never_sticks_across_user_pause_and_unpause_requests_resume_pli() {
        let t0 = Instant::now();
        let mut room = Room::new("b6-bwe-pause", RoomConfig::default());
        room.publish_track(PublishedTrack {
            track_id: "alice-vid".into(),
            publisher_id: "alice".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        room.publish_track(PublishedTrack {
            track_id: "bob-vid".into(),
            publisher_id: "bob".into(),
            kind: RtpCodecKind::Video,
            clock_rate: 90_000,
            codec_rewriter: CodecRewriter::None,
            muted: false,
        });
        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_200_000.0,
            },
        ];
        room.set_track_layers("alice-vid", layers.clone());
        room.set_track_layers("bob-vid", layers);

        room.join("carol");
        assert!(room.subscribe("carol", "alice-vid", TrackPriority::Pinned));
        assert!(room.subscribe("carol", "bob-vid", TrackPriority::Background));

        // 1. Tight BWE pauses bob-vid.
        let allocs = room.update_subscriber_bwe("carol", t0, 260_000.0);
        assert!(
            allocs
                .iter()
                .find(|a| a.track_id == "bob-vid")
                .unwrap()
                .paused
        );
        assert_eq!(room.forwarded_video_tracks("carol"), vec!["alice-vid"]);

        // 2. User pauses bob-vid, then BWE recovers to 5 Mbps while bob-vid is user-paused.
        assert!(room.set_subscription_paused("carol", "bob-vid", true));
        let _ = room.update_subscriber_bwe("carol", t0 + Duration::from_secs(1), 5_000_000.0);

        // 3. User unpauses bob-vid -> MUST NOT be stuck paused_by_bwe AND must request a resume PLI!
        assert!(room.set_subscription_paused("carol", "bob-vid", false));
        assert_eq!(
            room.forwarded_video_tracks("carol"),
            vec!["alice-vid".to_owned(), "bob-vid".to_owned()]
        );

        let delta_pkt = rtp::Packet {
            header: rtp::header::Header {
                ssrc: 2002,
                sequence_number: 10,
                timestamp: 30_000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };
        let (fwd_delta, plis) = room.ingest_rtp(
            t0 + Duration::from_secs(2),
            "bob-vid",
            "q",
            false,
            &delta_pkt,
        );
        assert!(fwd_delta.is_empty(), "must wait for keyframe after unpause");
        assert_eq!(
            plis,
            vec![KeyframeRequest {
                publisher_id: "bob".into(),
                track_id: "bob-vid".into(),
                rid: "q".into(),
            }]
        );

        // Keyframe arrives -> switches and forwards cleanly with zero black-screen.
        let kf_pkt = rtp::Packet {
            header: rtp::header::Header {
                ssrc: 2002,
                sequence_number: 11,
                timestamp: 33_000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[9, 9, 9, 9]),
        };
        let (fwd_kf, _) =
            room.ingest_rtp(t0 + Duration::from_secs(2), "bob-vid", "q", true, &kf_pkt);
        assert_eq!(fwd_kf.len(), 1);
        assert_eq!(fwd_kf[0].subscriber_id, "carol");
    }

    #[test]
    fn b6_drain_status_never_reports_drained_with_remaining_peers() {
        let t0 = Instant::now();
        let mut mgr = RoomManager::new(RoomConfig::default());
        assert!(mgr.begin_drain(Some("sfu-2".into()), t0, None).is_empty());
        assert_eq!(mgr.drain_status().state, DrainState::Drained);
        assert_eq!(mgr.drain_status().remaining_peers, 0);

        // Even if a caller accesses a room directly via room_mut() and joins a peer,
        // drain_status() MUST reflect ground truth (Draining, never Drained with peers > 0!).
        assert!(mgr.room_mut("backdoor").join("sneaky-peer"));
        let status = mgr.drain_status();
        assert_eq!(status.remaining_peers, 1);
        assert_eq!(status.remaining_rooms, 1);
        assert!(
            matches!(
                status.state,
                DrainState::Draining {
                    target_node: Some(ref n),
                    ..
                } if n == "sfu-2"
            ),
            "expected Draining when remaining_peers > 0, got {:?}",
            status.state
        );

        // Once the peer leaves, DrainState transitions cleanly back to Drained.
        assert!(mgr.leave_room("backdoor", "sneaky-peer", t0 + Duration::from_secs(1)));
        let done = mgr.drain_status();
        assert_eq!(done.state, DrainState::Drained);
        assert_eq!(done.remaining_peers, 0);
    }

    #[test]
    fn randomized_5000_op_room_and_manager_invariant_fuzz() {
        let t0 = Instant::now();
        let mut mgr = RoomManager::new(RoomConfig::default())
            .with_default_max_forwarded_video_tracks(Some(2));
        let peers = ["p0", "p1", "p2", "p3", "p4"];
        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "h".into(),
                bitrate_bps: 500_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_200_000.0,
            },
        ];
        let svc_layers = vec![
            SvcLayer {
                target: SvcTarget {
                    spatial: 0,
                    temporal: 0,
                },
                bitrate_bps: 150_000.0,
            },
            SvcLayer {
                target: SvcTarget {
                    spatial: 1,
                    temporal: 1,
                },
                bitrate_bps: 1_000_000.0,
            },
        ];

        let mut seed: u64 = 0xB6B6_CAFE_1234_5678;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let mut now = t0;
        let mut seq = 1u16;

        for step in 0..5_000u64 {
            now += Duration::from_millis(50);
            let op = next_u64() % 13;
            let p_idx = (next_u64() as usize) % peers.len();
            let q_idx = (next_u64() as usize) % peers.len();
            let peer = peers[p_idx];
            let other = peers[q_idx];
            let track_kind = next_u64() % 3;
            let track_id = match track_kind {
                0 => format!("{other}-aud"),
                1 => format!("{other}-sim"),
                _ => format!("{other}-svc"),
            };

            match op {
                0 => {
                    let _ = mgr.join_room("main", peer);
                }
                1 => {
                    let _ = mgr.leave_room("main", peer, now);
                }
                2 => {
                    let room = mgr.room_mut("main");
                    let kind = if track_kind == 0 {
                        RtpCodecKind::Audio
                    } else {
                        RtpCodecKind::Video
                    };
                    let codec_rewriter = if track_kind == 2 {
                        CodecRewriter::Vp9
                    } else {
                        CodecRewriter::None
                    };
                    room.publish_track(PublishedTrack {
                        track_id: track_id.clone(),
                        publisher_id: other.to_owned(),
                        kind,
                        clock_rate: if kind == RtpCodecKind::Audio {
                            48_000
                        } else {
                            90_000
                        },
                        codec_rewriter,
                        muted: false,
                    });
                    if track_kind == 1 {
                        room.set_track_layers(&track_id, layers.clone());
                    } else if track_kind == 2 {
                        room.set_track_svc_layers(&track_id, svc_layers.clone());
                    }
                }
                3 => {
                    let _ = mgr.room_mut("main").unpublish_track(&track_id);
                }
                4 => {
                    let prio = match next_u64() % 3 {
                        0 => TrackPriority::Pinned,
                        1 => TrackPriority::Normal,
                        _ => TrackPriority::Background,
                    };
                    let _ = mgr.room_mut("main").subscribe(peer, &track_id, prio);
                }
                5 => {
                    let _ = mgr.room_mut("main").unsubscribe(peer, &track_id);
                }
                6 => {
                    let pause = (next_u64() % 2) == 0;
                    let _ = mgr
                        .room_mut("main")
                        .set_subscription_paused(peer, &track_id, pause);
                }
                7 => {
                    let est = match next_u64() % 4 {
                        0 => 100_000.0,
                        1 => 260_000.0,
                        2 => 800_000.0,
                        _ => 5_000_000.0,
                    };
                    let _ = mgr.room_mut("main").update_subscriber_bwe(peer, now, est);
                }
                8 => {
                    let level = (next_u64() % 60) as u8;
                    let voice = (next_u64() % 2) == 0;
                    mgr.room_mut("main").observe_audio_level(
                        peer,
                        AudioLevelExtension { level, voice },
                        now,
                    );
                }
                9 => {
                    // Attempt both layer & SVC pinning (wrong modes must be rejected cleanly).
                    let room = mgr.room_mut("main");
                    let _ = room.set_subscription_layer(peer, &track_id, Some("q".into()));
                    let _ = room.set_subscription_svc_target(
                        peer,
                        &track_id,
                        Some(SvcTarget {
                            spatial: 0,
                            temporal: 0,
                        }),
                    );
                }
                10 => {
                    seq = seq.wrapping_add(1);
                    let pkt = rtp::Packet {
                        header: rtp::header::Header {
                            ssrc: 1000 + q_idx as u32,
                            sequence_number: seq,
                            timestamp: u32::from(seq) * 3000,
                            ..Default::default()
                        },
                        payload: Bytes::from_static(&[0x90, 0x01, 0x02, 0x03]),
                    };
                    let rid = if track_kind == 1 { "q" } else { "" };
                    let _ =
                        mgr.room_mut("main")
                            .ingest_rtp(now, &track_id, rid, step % 5 == 0, &pkt);
                }
                11 => {
                    mgr.room_mut("main").tick(now);
                }
                _ => {
                    if step % 2 == 0 {
                        let _ = mgr.begin_drain(Some("sfu-next".into()), now, None);
                    } else {
                        mgr.cancel_drain();
                    }
                }
            }

            // Assert ALL invariants after EVERY single op!
            let status = mgr.drain_status();
            if status.state == DrainState::Drained {
                assert_eq!(
                    status.remaining_peers, 0,
                    "step {step}: Drained reported with {} remaining peers",
                    status.remaining_peers
                );
            }
            if let Some(room) = mgr.room("main") {
                for (pid, pstate) in &room.participants {
                    for (tid, sub) in &pstate.subscriptions {
                        let track = room
                            .tracks
                            .get(tid)
                            .expect("subscription references existing track");
                        // Audio tracks are NEVER paused by BWE or Last-N, and always RoutingMode::Audio.
                        if track.meta.kind == RtpCodecKind::Audio {
                            assert!(
                                sub.is_audio(),
                                "step {step}: audio sub {pid}/{tid} not Audio"
                            );
                            assert!(
                                !sub.is_paused_by(PauseReasons::BWE),
                                "step {step}: audio sub paused by BWE"
                            );
                            assert!(
                                !sub.is_paused_by(PauseReasons::LAST_N),
                                "step {step}: audio sub paused by Last-N"
                            );
                        }
                        // Excluded (USER or LAST_N paused) subscriptions must never retain stuck BWE pause.
                        if sub.is_paused_by(PauseReasons::USER)
                            || sub.is_paused_by(PauseReasons::LAST_N)
                        {
                            assert!(
                                !sub.is_paused_by(PauseReasons::BWE),
                                "step {step}: stuck PauseReasons::BWE alongside USER/LAST_N on {pid}/{tid}"
                            );
                        }
                        // ForwardingState::Paused must never hold empty PauseReasons.
                        if let ForwardingState::Paused(reasons) = sub.forwarding {
                            assert!(!reasons.is_empty(), "step {step}: empty Paused mask");
                        }
                    }
                    // Active forwarded video tracks must never exceed Last-N cap (2).
                    let active_vids = room.forwarded_video_tracks(pid).len();
                    assert!(
                        active_vids <= 2,
                        "step {step}: peer {pid} exceeded Last-N cap ({active_vids} > 2)"
                    );
                }
            }
        }
    }

    #[test]
    fn memory_churn_soak_1000_cycles_room_leaves_zero_map_leaks() {
        let t0 = Instant::now();
        let mut room = Room::with_options(
            "soak-room",
            RoomConfig::default(),
            RoomOptions::new()
                .with_max_forwarded_video_tracks(Some(2))
                .with_dynacast_pause_delay(Duration::from_millis(500)),
        );
        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_200_000.0,
            },
        ];

        let mut now = t0;
        for cycle in 0..1_000u64 {
            now += Duration::from_millis(100);
            let pub_id = format!("pub-{cycle}");
            let sub_id = format!("sub-{cycle}");
            let vid_id = format!("vid-{cycle}");
            let aud_id = format!("aud-{cycle}");

            assert!(room.join(pub_id.clone()));
            assert!(room.join(sub_id.clone()));
            room.publish_track(PublishedTrack {
                track_id: vid_id.clone(),
                publisher_id: pub_id.clone(),
                kind: RtpCodecKind::Video,
                clock_rate: 90_000,
                codec_rewriter: CodecRewriter::None,
                muted: false,
            });
            room.publish_track(PublishedTrack {
                track_id: aud_id.clone(),
                publisher_id: pub_id.clone(),
                kind: RtpCodecKind::Audio,
                clock_rate: 48_000,
                codec_rewriter: CodecRewriter::None,
                muted: false,
            });
            room.set_track_layers(&vid_id, layers.clone());
            room.set_track_layer_ssrc(&vid_id, "q", (cycle as u32) * 2 + 1);
            room.set_track_layer_ssrc(&vid_id, "f", (cycle as u32) * 2 + 2);

            assert!(room.subscribe(&sub_id, &vid_id, TrackPriority::Normal));
            assert!(room.subscribe(&sub_id, &aud_id, TrackPriority::Normal));
            assert!(room.set_subscription_layer(&sub_id, &vid_id, Some("f".into())));
            let _ = room.update_subscriber_bwe(&sub_id, now, 1_500_000.0);
            room.observe_audio_level(
                &pub_id,
                AudioLevelExtension {
                    level: 20,
                    voice: true,
                },
                now,
            );

            let pkt = rtp::Packet {
                header: rtp::header::Header {
                    ssrc: (cycle as u32) * 2 + 2,
                    sequence_number: (cycle & 0xFFFF) as u16,
                    timestamp: (cycle as u32).wrapping_mul(3000),
                    ..Default::default()
                },
                payload: Bytes::from_static(&[1, 2, 3, 4]),
            };
            let (fwd, _) = room.ingest_rtp(now, &vid_id, "f", true, &pkt);
            assert_eq!(fwd.len(), 1);
            let _ = room.poll_dynacast(now + Duration::from_secs(1));

            // Tear down both peers cleanly.
            assert!(room.leave(&sub_id, now + Duration::from_secs(1)));
            assert!(room.leave(&pub_id, now + Duration::from_secs(1)));
            let _ = room.drain_events();
            let _ = room.drain_layer_directives();
            let _ = room.drain_keyframe_requests();
        }

        // After 1,000 full join/publish/subscribe/switch/leave cycles, ALL internal maps must
        // return to len() == 0 with zero leaks!
        assert_eq!(room.participants.len(), 0);
        assert_eq!(room.tracks.len(), 0);
        assert_eq!(room.recent_speakers.len(), 0);
        assert_eq!(room.dominant_speaker(), None);
        assert_eq!(room.events.len(), 0);
        assert_eq!(room.layer_directives.len(), 0);
        assert_eq!(room.pending_keyframe_requests.len(), 0);
    }
}
