//! Optional sans-I/O IETF MoQ Transport (`rtci-moq`) multi-room / multi-building fanout adapter.
//!
//! For large terminal deployments spanning many rooms or multiple buildings, point-to-point
//! WebRTC SCTP DataChannel fan-out from a single mainframe can be complemented or replaced by
//! hierarchical pub/sub distribution over [`rtci_moq::MoqRelay`]:
//!
//! - **Surface tracks**: namespace `["rtci-terminal", <site>, "surface", <surface_id>]`, track
//!   `b"ui"`. Full [`UiMessage::SurfaceMount`] snapshots start a new MoQ group (`object_id = 0`)
//!   acting as a keyframe in [`rtci_moq::GroupCache`], while incremental [`UiMessage::SurfacePatch`]
//!   updates append objects inside the active group. Late-joining terminals or newly reconnected
//!   building relays subscribing with [`FilterType::LatestGroup`] automatically receive the latest
//!   snapshot followed by every subsequent patch in exact order.
//! - **Building / room control tracks**: namespace
//!   `["rtci-terminal", <site>, "building", <building>, "room", <room>]`, track `b"control"`.
//!   Carries room-scoped or building-scoped [`ControlMessage`] broadcasts (`FloorLock`,
//!   `DuckMedia`, `AgentState`, `VoiceTranscript`, `TerminalList`).
//!
//! Like the rest of `rtci-terminal`, this adapter is strictly sans-I/O (`#![forbid(unsafe_code)]`,
//! deterministic, zero async runtime, zero ambient clock calls).

use std::collections::BTreeMap;

use bytes::Bytes;
use rtci_moq::{
    Announce, ClientSetup, ControlMessage as MoqControlMessage, FilterType, FullTrackName,
    GroupOrder, MoqError, MoqObject, MoqRelay, RelayConfig, RelayStats, Role, SessionId,
    SetupVersion, Subscribe, TrackNamespace, Unsubscribe,
};
use thiserror::Error;

use crate::error::TerminalError;
use crate::hub::HubOutput;
use crate::protocol::{
    ControlMessage, Envelope, RoomId, SurfaceId, TerminalId, UiMessage, decode_envelope,
    encode_envelope,
};

/// Root MoQT namespace prefix for Brainwires Terminal Fabric fan-out tracks.
pub const MOQ_NAMESPACE_ROOT: &str = "rtci-terminal";

/// Track name carrying versioned `Envelope<UiMessage>` objects.
pub const MOQ_UI_TRACK_NAME: &[u8] = b"ui";

/// Track name carrying versioned `Envelope<ControlMessage>` objects.
pub const MOQ_CONTROL_TRACK_NAME: &[u8] = b"control";

/// Default MoQ publisher priority for `SurfaceMount` / `SurfaceUnmount` keyframes (`0` = highest).
pub const MOQ_UI_KEYFRAME_PRIORITY: u8 = 16;

/// Default MoQ publisher priority for incremental `SurfacePatch` updates.
pub const MOQ_UI_PATCH_PRIORITY: u8 = 32;

/// Default MoQ publisher priority for room/building control broadcasts.
pub const MOQ_CONTROL_PRIORITY: u8 = 24;

/// Errors returned by [`MoqTerminalFanout`].
#[derive(Debug, Error)]
pub enum MoqFanoutError {
    /// Underlying `rtci-terminal` wire codec or validation error.
    #[error(transparent)]
    Terminal(#[from] TerminalError),

    /// Underlying `rtci-moq` relay or wire framing error.
    #[error(transparent)]
    Moq(#[from] MoqError),

    /// Attempted to register a subscriber session with the reserved publisher session id.
    #[error("session id {0:?} is reserved for the mainframe publisher")]
    ReservedPublisherSession(SessionId),

    /// Attempted to operate on an unknown subscriber session.
    #[error("unknown MoQ subscriber session {0:?}")]
    UnknownSubscriber(SessionId),
}

/// Configuration for [`MoqTerminalFanout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoqFanoutConfig {
    /// Site or campus identifier placed as the second MoQ namespace tuple element.
    pub site_id: String,
    /// Reserved [`SessionId`] used internally for the mainframe publisher session.
    pub publisher_session: SessionId,
    /// Underlying [`rtci_moq::RelayConfig`] controlling group cache and queue backpressure.
    pub relay: RelayConfig,
}

impl Default for MoqFanoutConfig {
    fn default() -> Self {
        Self {
            site_id: "default".to_owned(),
            publisher_session: SessionId(0),
            relay: RelayConfig::new(),
        }
    }
}

impl MoqFanoutConfig {
    /// Creates a new configuration for `site_id` with default relay parameters.
    #[must_use]
    pub fn new(site_id: impl Into<String>) -> Self {
        Self {
            site_id: site_id.into(),
            ..Self::default()
        }
    }

    /// Overrides the underlying [`RelayConfig`].
    #[must_use]
    pub fn with_relay_config(mut self, relay: RelayConfig) -> Self {
        self.relay = relay;
        self
    }

    /// Overrides the internal mainframe publisher [`SessionId`].
    #[must_use]
    pub fn with_publisher_session(mut self, publisher_session: SessionId) -> Self {
        self.publisher_session = publisher_session;
        self
    }
}

/// Logical placement metadata for a subscribed terminal or building edge relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriberInfo {
    /// MoQ transport session id.
    pub session_id: SessionId,
    /// Logical terminal (or edge-relay) identifier.
    pub terminal_id: TerminalId,
    /// Building or wing identifier (e.g., `"main-house"`, `"workshop"`, `"annex"`).
    pub building: String,
    /// Room or zone identifier inside the building.
    pub room_id: RoomId,
}

#[derive(Debug, Clone, Copy, Default)]
struct TrackCursor {
    group_id: u64,
    next_object_id: u64,
    next_seq: u64,
    has_group: bool,
}

impl TrackCursor {
    fn next_keyframe(&mut self) -> (u64, u64, u64) {
        if self.has_group {
            self.group_id = self.group_id.saturating_add(1);
        } else {
            self.has_group = true;
            self.group_id = 1;
        }
        self.next_object_id = 1;
        self.next_seq = self.next_seq.saturating_add(1);
        (self.group_id, 0, self.next_seq)
    }

    fn next_delta(&mut self) -> (u64, u64, u64) {
        if !self.has_group {
            return self.next_keyframe();
        }
        let oid = self.next_object_id;
        self.next_object_id = self.next_object_id.saturating_add(1);
        self.next_seq = self.next_seq.saturating_add(1);
        (self.group_id, oid, self.next_seq)
    }
}

/// Builds the canonical MoQ [`TrackNamespace`] for a surface UI track:
/// `["rtci-terminal", site_id, "surface", surface_id]`.
pub fn surface_namespace(
    site_id: &str,
    surface_id: &SurfaceId,
) -> Result<TrackNamespace, MoqFanoutError> {
    Ok(TrackNamespace::from_parts([
        MOQ_NAMESPACE_ROOT,
        site_id,
        "surface",
        surface_id.as_str(),
    ])?)
}

/// Builds the canonical MoQ [`FullTrackName`] for a surface's Semantic UI stream.
pub fn surface_ui_track(
    site_id: &str,
    surface_id: &SurfaceId,
) -> Result<FullTrackName, MoqFanoutError> {
    Ok(FullTrackName::new(
        surface_namespace(site_id, surface_id)?,
        MOQ_UI_TRACK_NAME,
    ))
}

/// Builds the canonical MoQ [`TrackNamespace`] for a building/room control broadcast track:
/// `["rtci-terminal", site_id, "building", building, "room", room_id]`.
pub fn room_namespace(
    site_id: &str,
    building: &str,
    room_id: &RoomId,
) -> Result<TrackNamespace, MoqFanoutError> {
    Ok(TrackNamespace::from_parts([
        MOQ_NAMESPACE_ROOT,
        site_id,
        "building",
        building,
        "room",
        room_id.as_str(),
    ])?)
}

/// Builds the canonical MoQ [`FullTrackName`] for a building/room control broadcast stream.
pub fn room_control_track(
    site_id: &str,
    building: &str,
    room_id: &RoomId,
) -> Result<FullTrackName, MoqFanoutError> {
    Ok(FullTrackName::new(
        room_namespace(site_id, building, room_id)?,
        MOQ_CONTROL_TRACK_NAME,
    ))
}

/// Decodes a [`MoqObject`] received on a `b"ui"` track back into its versioned [`UiMessage`]
/// envelope.
pub fn decode_ui_object(object: &MoqObject) -> Result<Envelope<UiMessage>, MoqFanoutError> {
    Ok(decode_envelope::<UiMessage>(&object.payload)?)
}

/// Decodes a [`MoqObject`] received on a `b"control"` track back into its versioned
/// [`ControlMessage`] envelope.
pub fn decode_control_object(
    object: &MoqObject,
) -> Result<Envelope<ControlMessage>, MoqFanoutError> {
    Ok(decode_envelope::<ControlMessage>(&object.payload)?)
}

/// Sans-I/O multi-room / multi-building pub/sub fanout adapter backed by [`rtci_moq::MoqRelay`].
#[derive(Debug)]
pub struct MoqTerminalFanout {
    config: MoqFanoutConfig,
    relay: MoqRelay,
    subscribers: BTreeMap<SessionId, SubscriberInfo>,
    next_subscribe_id: BTreeMap<SessionId, u64>,
    surface_cursors: BTreeMap<SurfaceId, TrackCursor>,
    room_cursors: BTreeMap<(String, RoomId), TrackCursor>,
}

impl MoqTerminalFanout {
    /// Creates a new MoQ terminal fanout engine and announces the root site namespace
    /// `["rtci-terminal", site_id]` on the internal publisher session.
    pub fn new(config: MoqFanoutConfig) -> Result<Self, MoqFanoutError> {
        let mut relay = MoqRelay::new(config.relay.clone())?;
        let pub_id = config.publisher_session;
        relay.add_session(pub_id)?;
        let version = config
            .relay
            .supported_versions
            .first()
            .copied()
            .unwrap_or(SetupVersion::DRAFT_11);
        relay.handle_control(
            pub_id,
            MoqControlMessage::ClientSetup(ClientSetup::new(vec![version], Role::Publisher)),
        )?;
        // Drain the ServerSetup response for the internal publisher session.
        let _ = relay.poll_outbound_control(pub_id);

        // Announce the site prefix once; MoqRelay matches namespace prefixes hierarchically.
        let site_prefix = TrackNamespace::from_parts([MOQ_NAMESPACE_ROOT, &config.site_id])?;
        relay.handle_control(
            pub_id,
            MoqControlMessage::Announce(Announce::new(site_prefix)),
        )?;
        let _ = relay.poll_outbound_control(pub_id);

        Ok(Self {
            config,
            relay,
            subscribers: BTreeMap::new(),
            next_subscribe_id: BTreeMap::new(),
            surface_cursors: BTreeMap::new(),
            room_cursors: BTreeMap::new(),
        })
    }

    /// Returns the configured site identifier.
    #[must_use]
    pub fn site_id(&self) -> &str {
        &self.config.site_id
    }

    /// Returns a read-only reference to the underlying [`MoqRelay`].
    #[must_use]
    pub fn relay(&self) -> &MoqRelay {
        &self.relay
    }

    /// Returns a mutable reference to the underlying [`MoqRelay`].
    #[must_use]
    pub fn relay_mut(&mut self) -> &mut MoqRelay {
        &mut self.relay
    }

    /// Returns live telemetry counters from the underlying [`MoqRelay`].
    #[must_use]
    pub fn stats(&self) -> RelayStats {
        self.relay.stats()
    }

    /// Registers a subscriber terminal or building edge relay and negotiates its MoQ session.
    pub fn add_subscriber(
        &mut self,
        session_id: SessionId,
        terminal_id: TerminalId,
        building: impl Into<String>,
        room_id: RoomId,
    ) -> Result<(), MoqFanoutError> {
        if session_id == self.config.publisher_session {
            return Err(MoqFanoutError::ReservedPublisherSession(session_id));
        }
        self.relay.add_session(session_id)?;
        let version = self
            .config
            .relay
            .supported_versions
            .first()
            .copied()
            .unwrap_or(SetupVersion::DRAFT_11);
        self.relay.handle_control(
            session_id,
            MoqControlMessage::ClientSetup(ClientSetup::new(vec![version], Role::Subscriber)),
        )?;
        let _ = self.relay.poll_outbound_control(session_id);

        self.subscribers.insert(
            session_id,
            SubscriberInfo {
                session_id,
                terminal_id,
                building: building.into(),
                room_id,
            },
        );
        self.next_subscribe_id.insert(session_id, 0);
        Ok(())
    }

    /// Removes a subscriber session and cancels all of its active subscriptions.
    pub fn remove_subscriber(&mut self, session_id: SessionId) -> Option<SubscriberInfo> {
        self.next_subscribe_id.remove(&session_id);
        let removed = self.subscribers.remove(&session_id);
        if removed.is_some() {
            let _ = self.relay.remove_session(session_id);
        }
        removed
    }

    /// Returns metadata for a registered subscriber session.
    #[must_use]
    pub fn subscriber(&self, session_id: SessionId) -> Option<&SubscriberInfo> {
        self.subscribers.get(&session_id)
    }

    /// Returns all currently registered subscribers in deterministic session order.
    pub fn subscribers(&self) -> impl Iterator<Item = &SubscriberInfo> {
        self.subscribers.values()
    }

    /// Subscribes `session_id` to `surface_id`'s Semantic UI track.
    ///
    /// Pass [`FilterType::LatestGroup`] to automatically catch up late-joining terminals with the
    /// latest `SurfaceMount` keyframe and all subsequent `SurfacePatch` objects in `GroupCache`.
    /// Returns the assigned MoQ `subscribe_id`.
    pub fn subscribe_surface(
        &mut self,
        session_id: SessionId,
        surface_id: &SurfaceId,
        track_alias: u64,
        filter: FilterType,
    ) -> Result<u64, MoqFanoutError> {
        if !self.subscribers.contains_key(&session_id) {
            return Err(MoqFanoutError::UnknownSubscriber(session_id));
        }
        let sub_id = self.alloc_subscribe_id(session_id);
        let track = surface_ui_track(&self.config.site_id, surface_id)?;
        let sub = Subscribe::new(sub_id, track_alias, track)
            .with_filter(filter)
            .with_group_order(GroupOrder::Ascending);
        self.relay
            .handle_control(session_id, MoqControlMessage::Subscribe(sub))?;
        let _ = self.relay.poll_outbound_control(session_id);
        Ok(sub_id)
    }

    /// Subscribes `session_id` to control broadcasts for `(building, room_id)`.
    ///
    /// Returns the assigned MoQ `subscribe_id`.
    pub fn subscribe_room_control(
        &mut self,
        session_id: SessionId,
        building: &str,
        room_id: &RoomId,
        track_alias: u64,
        filter: FilterType,
    ) -> Result<u64, MoqFanoutError> {
        if !self.subscribers.contains_key(&session_id) {
            return Err(MoqFanoutError::UnknownSubscriber(session_id));
        }
        let sub_id = self.alloc_subscribe_id(session_id);
        let track = room_control_track(&self.config.site_id, building, room_id)?;
        let sub = Subscribe::new(sub_id, track_alias, track)
            .with_filter(filter)
            .with_group_order(GroupOrder::Ascending);
        self.relay
            .handle_control(session_id, MoqControlMessage::Subscribe(sub))?;
        let _ = self.relay.poll_outbound_control(session_id);
        Ok(sub_id)
    }

    /// Cancels a previously created subscription on `session_id`.
    pub fn unsubscribe(
        &mut self,
        session_id: SessionId,
        subscribe_id: u64,
    ) -> Result<(), MoqFanoutError> {
        if !self.subscribers.contains_key(&session_id) {
            return Err(MoqFanoutError::UnknownSubscriber(session_id));
        }
        self.relay.handle_control(
            session_id,
            MoqControlMessage::Unsubscribe(Unsubscribe::new(subscribe_id)),
        )?;
        Ok(())
    }

    /// Publishes a Semantic UI message (`SurfaceMount`, `SurfacePatch`, or `SurfaceUnmount`) for
    /// `surface_id`, returning the number of matching subscribers that received it immediately.
    ///
    /// - `SurfaceMount` and `SurfaceUnmount` advance to a new MoQ group (`object_id = 0`) so
    ///   [`rtci_moq::GroupCache`] treats them as clean keyframe boundaries for late joiners.
    /// - `SurfacePatch` appends to the active MoQ group (`object_id = 1, 2, ...`).
    pub fn publish_ui(
        &mut self,
        surface_id: &SurfaceId,
        message: &UiMessage,
    ) -> Result<usize, MoqFanoutError> {
        let track = surface_ui_track(&self.config.site_id, surface_id)?;
        let cursor = self.surface_cursors.entry(surface_id.clone()).or_default();
        let (group_id, object_id, seq, priority) = match message {
            UiMessage::SurfaceMount { .. } | UiMessage::SurfaceUnmount { .. } => {
                let (g, o, s) = cursor.next_keyframe();
                (g, o, s, MOQ_UI_KEYFRAME_PRIORITY)
            }
            UiMessage::SurfacePatch { .. } | UiMessage::ActionInvoke { .. } => {
                let (g, o, s) = cursor.next_delta();
                (g, o, s, MOQ_UI_PATCH_PRIORITY)
            }
        };

        let bytes = encode_envelope(&Envelope::new(seq, message))?;
        let obj = MoqObject::new(0, group_id, 0, object_id, priority, Bytes::from(bytes));
        let forwarded = self
            .relay
            .publish_object(self.config.publisher_session, &track, obj)?;
        Ok(forwarded)
    }

    /// Publishes a room/building control broadcast (`FloorLock`, `DuckMedia`, `AgentState`, etc.),
    /// returning the number of matching subscribers that received it immediately.
    pub fn publish_room_control(
        &mut self,
        building: &str,
        room_id: &RoomId,
        message: &ControlMessage,
    ) -> Result<usize, MoqFanoutError> {
        let track = room_control_track(&self.config.site_id, building, room_id)?;
        let cursor = self
            .room_cursors
            .entry((building.to_owned(), room_id.clone()))
            .or_default();
        let (group_id, object_id, seq) = cursor.next_keyframe();
        let bytes = encode_envelope(&Envelope::new(seq, message))?;
        let obj = MoqObject::new(
            0,
            group_id,
            0,
            object_id,
            MOQ_CONTROL_PRIORITY,
            Bytes::from(bytes),
        );
        let forwarded = self
            .relay
            .publish_object(self.config.publisher_session, &track, obj)?;
        Ok(forwarded)
    }

    /// Bridges [`HubOutput`] events from [`crate::TerminalHub`] into MoQ pub/sub fan-out.
    ///
    /// Deduplicates identical per-surface UI messages produced for multiple terminals into a
    /// single MoQ publication per unique `(surface_id, message)` so the relay performs the fan-out
    /// once across all subscribed rooms and buildings. Also publishes `FloorChanged` notifications
    /// onto the winning room's control track under `default_building`.
    ///
    /// Returns the total number of subscriber deliveries enqueued across all publications.
    pub fn publish_hub_outputs(
        &mut self,
        outputs: &[HubOutput],
        default_building: &str,
    ) -> Result<usize, MoqFanoutError> {
        let mut total_deliveries = 0usize;
        let mut published_ui: Vec<(SurfaceId, UiMessage)> = Vec::new();

        for output in outputs {
            match output {
                HubOutput::SendUi { message, .. } => {
                    let surface_id = match message {
                        UiMessage::SurfaceMount { surface } => surface.id.clone(),
                        UiMessage::SurfacePatch { patch } => patch.surface_id.clone(),
                        UiMessage::SurfaceUnmount { surface_id, .. } => surface_id.clone(),
                        UiMessage::ActionInvoke { surface_id, .. } => surface_id.clone(),
                    };
                    if !published_ui
                        .iter()
                        .any(|(sid, msg)| sid == &surface_id && msg == message)
                    {
                        total_deliveries += self.publish_ui(&surface_id, message)?;
                        published_ui.push((surface_id, message.clone()));
                    }
                }
                HubOutput::FloorChanged(decision) => {
                    if let Some(room_id) = &decision.room_id {
                        let msg = ControlMessage::FloorLock {
                            winner: decision.winner.clone(),
                            room_id: decision.room_id.clone(),
                        };
                        total_deliveries +=
                            self.publish_room_control(default_building, room_id, &msg)?;
                    }
                }
                _ => {}
            }
        }
        Ok(total_deliveries)
    }

    /// Pops the next raw outbound [`MoqObject`] queued for `session_id`.
    pub fn poll_outbound_object(&mut self, session_id: SessionId) -> Option<MoqObject> {
        self.relay.poll_outbound_object(session_id)
    }

    /// Pops and decodes the next outbound [`UiMessage`] envelope queued for `session_id`.
    pub fn poll_outbound_ui(
        &mut self,
        session_id: SessionId,
    ) -> Result<Option<(u64, Envelope<UiMessage>)>, MoqFanoutError> {
        let Some(obj) = self.relay.poll_outbound_object(session_id) else {
            return Ok(None);
        };
        let env = decode_ui_object(&obj)?;
        Ok(Some((obj.track_alias, env)))
    }

    /// Pops and decodes the next outbound [`ControlMessage`] envelope queued for `session_id`.
    pub fn poll_outbound_control(
        &mut self,
        session_id: SessionId,
    ) -> Result<Option<(u64, Envelope<ControlMessage>)>, MoqFanoutError> {
        let Some(obj) = self.relay.poll_outbound_object(session_id) else {
            return Ok(None);
        };
        let env = decode_control_object(&obj)?;
        Ok(Some((obj.track_alias, env)))
    }

    fn alloc_subscribe_id(&mut self, session_id: SessionId) -> u64 {
        let entry = self.next_subscribe_id.entry(session_id).or_insert(0);
        let id = *entry;
        *entry = entry.saturating_add(1);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AssistantState, NodeId, TrustTier};
    use crate::ui::{
        Axis, LayoutHint, SemanticNode, SemanticTone, Surface, SurfaceDomain, apply_patch,
        diff_surface,
    };

    fn demo_surface(temp: f64, rev: u64) -> Surface {
        Surface {
            id: SurfaceId::new("campus-climate"),
            title: "Campus Climate".to_owned(),
            domain: SurfaceDomain::Climate,
            layout: LayoutHint::Dashboard,
            revision: rev,
            root: SemanticNode::Group {
                id: NodeId::new("root"),
                title: Some("HVAC".to_owned()),
                direction: Axis::Vertical,
                children: vec![
                    SemanticNode::Metric {
                        id: NodeId::new("temp"),
                        label: "Ambient".to_owned(),
                        value: format!("{temp:.1}"),
                        unit: Some("°F".to_owned()),
                        trend: None,
                    },
                    SemanticNode::StatusBadge {
                        id: NodeId::new("status"),
                        label: "Nominal".to_owned(),
                        tone: SemanticTone::Ok,
                    },
                    SemanticNode::Toggle {
                        id: NodeId::new("eco"),
                        label: "Eco Mode".to_owned(),
                        checked: temp < 72.0,
                        min_trust: TrustTier::ContinuousPresence,
                    },
                ],
            },
        }
    }

    #[test]
    fn multi_building_surface_fanout_and_late_joiner_keyframe_catchup() {
        let mut fanout = MoqTerminalFanout::new(MoqFanoutConfig::new("hq")).expect("init fanout");
        let b1_lobby = SessionId(10);
        let b2_lab = SessionId(20);
        let b3_late = SessionId(30);

        fanout
            .add_subscriber(
                b1_lobby,
                TerminalId::new("wall-lobby"),
                "building-a",
                RoomId::new("lobby"),
            )
            .expect("add b1");
        fanout
            .add_subscriber(
                b2_lab,
                TerminalId::new("tv-lab"),
                "building-b",
                RoomId::new("lab-2"),
            )
            .expect("add b2");

        let sid = SurfaceId::new("campus-climate");
        fanout
            .subscribe_surface(b1_lobby, &sid, 100, FilterType::LatestGroup)
            .expect("sub b1");
        fanout
            .subscribe_surface(b2_lab, &sid, 200, FilterType::LatestGroup)
            .expect("sub b2");

        // Publish initial SurfaceMount keyframe (group 1, object 0) and two incremental patches.
        let s1 = demo_surface(70.0, 1);
        let s2 = demo_surface(72.5, 2);
        let s3 = demo_surface(74.0, 3);
        let p12 = diff_surface(&s1, &s2);
        let p23 = diff_surface(&s2, &s3);

        assert_eq!(
            fanout
                .publish_ui(
                    &sid,
                    &UiMessage::SurfaceMount {
                        surface: s1.clone()
                    }
                )
                .expect("mount"),
            2
        );
        assert_eq!(
            fanout
                .publish_ui(&sid, &UiMessage::SurfacePatch { patch: p12 })
                .expect("patch 1->2"),
            2
        );
        assert_eq!(
            fanout
                .publish_ui(&sid, &UiMessage::SurfacePatch { patch: p23 })
                .expect("patch 2->3"),
            2
        );

        // Both live buildings reconstruct s3 identically via mount + 2 patches.
        for (sess, expected_alias) in [(b1_lobby, 100u64), (b2_lab, 200u64)] {
            let (alias1, env1) = fanout.poll_outbound_ui(sess).expect("dec").expect("mount");
            assert_eq!(alias1, expected_alias);
            let UiMessage::SurfaceMount { mut surface } = env1.payload else {
                panic!("expected SurfaceMount");
            };
            let (_, env2) = fanout.poll_outbound_ui(sess).expect("dec").expect("p12");
            let UiMessage::SurfacePatch { patch } = env2.payload else {
                panic!("expected SurfacePatch");
            };
            apply_patch(&mut surface, &patch).expect("apply p12");

            let (_, env3) = fanout.poll_outbound_ui(sess).expect("dec").expect("p23");
            let UiMessage::SurfacePatch { patch } = env3.payload else {
                panic!("expected SurfacePatch");
            };
            apply_patch(&mut surface, &patch).expect("apply p23");
            assert_eq!(surface, s3);
            assert!(fanout.poll_outbound_ui(sess).expect("dec").is_none());
        }

        // Building 3 connects LATE and subscribes with LatestGroup -> catches up from GroupCache!
        fanout
            .add_subscriber(
                b3_late,
                TerminalId::new("kiosk-annex"),
                "building-c",
                RoomId::new("atrium"),
            )
            .expect("add b3");
        fanout
            .subscribe_surface(b3_late, &sid, 300, FilterType::LatestGroup)
            .expect("sub b3");

        let (alias, env1) = fanout
            .poll_outbound_ui(b3_late)
            .expect("dec")
            .expect("cached mount");
        assert_eq!(alias, 300);
        let UiMessage::SurfaceMount { mut surface } = env1.payload else {
            panic!("expected cached SurfaceMount");
        };
        while let Some((_, env)) = fanout.poll_outbound_ui(b3_late).expect("dec") {
            if let UiMessage::SurfacePatch { patch } = env.payload {
                apply_patch(&mut surface, &patch).expect("apply cached patch");
            }
        }
        assert_eq!(surface, s3);
        assert!(fanout.stats().objects_delivered_from_cache >= 3);
    }

    #[test]
    fn room_control_broadcast_isolates_buildings_and_rooms() {
        let mut fanout = MoqTerminalFanout::new(MoqFanoutConfig::new("campus")).expect("init");
        let s_a = SessionId(1);
        let s_b = SessionId(2);
        fanout
            .add_subscriber(
                s_a,
                TerminalId::new("panel-a"),
                "north-wing",
                RoomId::new("conf-1"),
            )
            .expect("a");
        fanout
            .add_subscriber(
                s_b,
                TerminalId::new("panel-b"),
                "south-wing",
                RoomId::new("conf-1"),
            )
            .expect("b");

        fanout
            .subscribe_room_control(
                s_a,
                "north-wing",
                &RoomId::new("conf-1"),
                11,
                FilterType::LatestObject,
            )
            .expect("sub a");
        fanout
            .subscribe_room_control(
                s_b,
                "south-wing",
                &RoomId::new("conf-1"),
                22,
                FilterType::LatestObject,
            )
            .expect("sub b");

        let delivered = fanout
            .publish_room_control(
                "north-wing",
                &RoomId::new("conf-1"),
                &ControlMessage::AgentState {
                    state: AssistantState::Speaking,
                },
            )
            .expect("pub");
        assert_eq!(delivered, 1);

        let (alias, env) = fanout
            .poll_outbound_control(s_a)
            .expect("dec")
            .expect("msg");
        assert_eq!(alias, 11);
        assert_eq!(
            env.payload,
            ControlMessage::AgentState {
                state: AssistantState::Speaking
            }
        );
        assert!(fanout.poll_outbound_control(s_b).expect("dec").is_none());
    }

    #[test]
    fn reserved_publisher_session_and_hub_output_deduplication() {
        let mut fanout = MoqTerminalFanout::new(MoqFanoutConfig::new("hq")).expect("init");
        assert!(matches!(
            fanout.add_subscriber(
                SessionId(0),
                TerminalId::new("bad"),
                "b1",
                RoomId::new("r1")
            ),
            Err(MoqFanoutError::ReservedPublisherSession(SessionId(0)))
        ));

        let s1 = SessionId(1);
        fanout
            .add_subscriber(s1, TerminalId::new("t1"), "b1", RoomId::new("r1"))
            .expect("add");
        let surface = demo_surface(71.0, 1);
        let sid = surface.id.clone();
        fanout
            .subscribe_surface(s1, &sid, 7, FilterType::LatestGroup)
            .expect("sub");

        // Two HubOutput::SendUi for different terminals carrying the same mount deduplicate to 1 MoQ publish.
        let msg = UiMessage::SurfaceMount { surface };
        let outputs = vec![
            HubOutput::SendUi {
                terminal_id: TerminalId::new("t1"),
                message: msg.clone(),
            },
            HubOutput::SendUi {
                terminal_id: TerminalId::new("t2"),
                message: msg,
            },
        ];
        assert_eq!(fanout.publish_hub_outputs(&outputs, "b1").expect("pub"), 1);
        assert_eq!(fanout.stats().objects_published, 1);
    }
}
