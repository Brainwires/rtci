//! Unified sans-I/O [`TerminalHub`] orchestrating terminals, surfaces, voice floor, and trust.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::arbiter::{ArbiterConfig, AudioLevelObservation, FloorDecision, MultiRoomMicArbiter};
use crate::error::TerminalError;
use crate::protocol::{
    ChallengeId, ControlMessage, HandoffMode, NodeId, SurfaceId, TerminalCapabilities, TerminalId,
    TerminalSummary, TrustTier, UiMessage,
};
use crate::surface_manager::SurfaceManager;
use crate::trust::{AuthDecision, PendingAction, StepUpVerifier, TrustConfig, TrustGate};
use crate::ui::{ActionValue, Surface};

/// Configuration for [`TerminalHub`].
#[derive(Debug, Clone, PartialEq)]
pub struct HubConfig {
    /// Multi-room microphone floor arbitration settings.
    pub arbiter: ArbiterConfig,
    /// Progressive trust and step-up policy settings.
    pub trust: TrustConfig,
    /// Initial trust tier assigned to newly connected terminals on `Hello`.
    pub initial_trust_tier: TrustTier,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            arbiter: ArbiterConfig::default(),
            trust: TrustConfig::default(),
            initial_trust_tier: TrustTier::Ambient,
        }
    }
}

/// Snapshot of a connected terminal registered in [`TerminalHub`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSession {
    /// Unique terminal identifier.
    pub id: TerminalId,
    /// Advertised terminal capabilities.
    pub capabilities: TerminalCapabilities,
    /// Active RFC 9266 DTLS `tls-exporter` 32-byte channel binding, if handshake completed.
    pub channel_binding: Option<[u8; 32]>,
}

impl TerminalSession {
    /// Projects this session into a public [`TerminalSummary`] for peer handoff pickers.
    #[must_use]
    pub fn summary(&self) -> TerminalSummary {
        TerminalSummary {
            id: self.id.clone(),
            room_id: self.capabilities.room_id.clone(),
            display_name: self.capabilities.display_name.clone(),
            form_factor: self.capabilities.form_factor,
            has_video_hud: self.capabilities.has_video_hud,
            active_skin: self.capabilities.active_skin.clone(),
        }
    }
}

/// Outbound actions and events produced by [`TerminalHub`].
#[derive(Debug, Clone, PartialEq)]
pub enum HubOutput {
    /// Send a control message on `rtci-terminal/control` to `terminal_id`.
    SendControl {
        /// Recipient terminal.
        terminal_id: TerminalId,
        /// Payload to encode and transmit.
        message: ControlMessage,
    },
    /// Send a semantic UI message on `rtci-terminal/ui` to `terminal_id`.
    SendUi {
        /// Recipient terminal.
        terminal_id: TerminalId,
        /// Payload to encode and transmit.
        message: UiMessage,
    },
    /// An interactive control action passed trust / step-up verification and is ready to execute.
    ActionAuthorized {
        /// Originating terminal.
        terminal_id: TerminalId,
        /// Target surface.
        surface_id: SurfaceId,
        /// Target control node.
        node_id: NodeId,
        /// Submitted action value.
        value: ActionValue,
        /// `true` if authorized via a single-use hardware WebAuthn step-up assertion.
        step_up_verified: bool,
    },
    /// The active multi-room voice floor winner changed.
    FloorChanged(FloorDecision),
    /// A terminal submitted a voice/text transcript line.
    VoiceTranscriptReceived {
        /// Originating terminal.
        terminal_id: TerminalId,
        /// Speaker role (`"user"` or `"assistant"`).
        role: String,
        /// Transcript text.
        text: String,
        /// Whether finalized.
        is_final: bool,
    },
    /// A terminal changed its active local skin.
    SkinUpdated {
        /// Terminal that switched skins.
        terminal_id: TerminalId,
        /// Newly active skin identifier.
        skin_id: String,
    },
    /// A terminal completed its `Hello` handshake.
    TerminalConnected {
        /// Newly connected terminal.
        terminal_id: TerminalId,
    },
    /// A terminal disconnected and was removed from the hub.
    TerminalDisconnected {
        /// Disconnected terminal.
        terminal_id: TerminalId,
    },
}

/// Unified sans-I/O coordinator for a Brainwires Terminal Fabric mainframe.
///
/// Combines terminal registration, [`SurfaceManager`], [`MultiRoomMicArbiter`], and [`TrustGate`]
/// into a single deterministic state machine driven purely by explicit inputs and `now: Instant`.
#[derive(Debug, Clone)]
pub struct TerminalHub {
    config: HubConfig,
    sessions: BTreeMap<TerminalId, TerminalSession>,
    surfaces: SurfaceManager,
    arbiter: MultiRoomMicArbiter,
    trust: TrustGate,
}

impl TerminalHub {
    /// Creates a new `TerminalHub` with the supplied configuration.
    #[must_use]
    pub fn new(config: HubConfig) -> Self {
        let arbiter = MultiRoomMicArbiter::new(config.arbiter.clone());
        let trust = TrustGate::new(config.trust.clone());
        Self {
            config,
            sessions: BTreeMap::new(),
            surfaces: SurfaceManager::new(),
            arbiter,
            trust,
        }
    }

    /// Returns a read-only reference to the underlying [`SurfaceManager`].
    #[must_use]
    pub fn surfaces(&self) -> &SurfaceManager {
        &self.surfaces
    }

    /// Returns a mutable reference to the underlying [`SurfaceManager`].
    pub fn surfaces_mut(&mut self) -> &mut SurfaceManager {
        &mut self.surfaces
    }

    /// Returns a read-only reference to the underlying [`MultiRoomMicArbiter`].
    #[must_use]
    pub fn arbiter(&self) -> &MultiRoomMicArbiter {
        &self.arbiter
    }

    /// Returns a read-only reference to the underlying [`TrustGate`].
    #[must_use]
    pub fn trust(&self) -> &TrustGate {
        &self.trust
    }

    /// Returns a mutable reference to the underlying [`TrustGate`].
    pub fn trust_mut(&mut self) -> &mut TrustGate {
        &mut self.trust
    }

    /// Looks up a connected terminal session by id.
    #[must_use]
    pub fn session(&self, terminal_id: &TerminalId) -> Option<&TerminalSession> {
        self.sessions.get(terminal_id)
    }

    /// Returns summaries of all currently connected terminals in deterministic order.
    #[must_use]
    pub fn terminal_summaries(&self) -> Vec<TerminalSummary> {
        self.sessions
            .values()
            .map(TerminalSession::summary)
            .collect()
    }

    /// Registers a surface and mounts it on `terminal_id`, returning outbound [`HubOutput`] events.
    pub fn register_and_mount_surface(
        &mut self,
        surface: Surface,
        terminal_id: &TerminalId,
    ) -> Result<Vec<HubOutput>, TerminalError> {
        if !self.sessions.contains_key(terminal_id) {
            return Err(TerminalError::UnknownTerminal(terminal_id.clone()));
        }
        let msg = self.surfaces.register_and_mount(surface, terminal_id)?;
        Ok(vec![HubOutput::SendUi {
            terminal_id: terminal_id.clone(),
            message: msg,
        }])
    }

    /// Mounts an already-registered surface onto `terminal_id`.
    pub fn mount_surface(
        &mut self,
        surface_id: &SurfaceId,
        terminal_id: &TerminalId,
    ) -> Result<Vec<HubOutput>, TerminalError> {
        if !self.sessions.contains_key(terminal_id) {
            return Err(TerminalError::UnknownTerminal(terminal_id.clone()));
        }
        let msg = self.surfaces.mount(surface_id, terminal_id)?;
        Ok(vec![HubOutput::SendUi {
            terminal_id: terminal_id.clone(),
            message: msg,
        }])
    }

    /// Updates a registered surface and fans out minimal [`crate::ui::UiPatch`] diffs to every
    /// terminal where it is mounted.
    pub fn update_surface(&mut self, surface: Surface) -> Result<Vec<HubOutput>, TerminalError> {
        let messages = self.surfaces.update(surface)?;
        Ok(messages
            .into_iter()
            .map(|(terminal_id, message)| HubOutput::SendUi {
                terminal_id,
                message,
            })
            .collect())
    }

    /// Programmatically hands off a surface (e.g., from a voice command like *"Move climate to TV"*).
    pub fn handoff_surface(
        &mut self,
        surface_id: &SurfaceId,
        from_terminal: Option<&TerminalId>,
        to_terminal: &TerminalId,
        mode: HandoffMode,
    ) -> Result<Vec<HubOutput>, TerminalError> {
        let display_name = self
            .sessions
            .get(to_terminal)
            .ok_or_else(|| TerminalError::UnknownTerminal(to_terminal.clone()))?
            .capabilities
            .display_name
            .clone();

        let outcome =
            self.surfaces
                .handoff(surface_id, from_terminal, to_terminal, display_name, mode)?;
        let mut out = Vec::with_capacity(outcome.ui_messages.len() + 1);
        for (terminal_id, message) in outcome.ui_messages {
            out.push(HubOutput::SendUi {
                terminal_id,
                message,
            });
        }
        if let Some((terminal_id, message)) = outcome.control_notice {
            out.push(HubOutput::SendControl {
                terminal_id,
                message,
            });
        }
        Ok(out)
    }

    /// Updates the RFC 9266 DTLS `tls-exporter` channel binding for `terminal_id` (e.g., on
    /// DTLS handshake completion or ICE/DTLS restart). Invalidates any pending step-up challenges
    /// tied to the prior association.
    pub fn update_channel_binding(
        &mut self,
        terminal_id: &TerminalId,
        channel_binding: Option<[u8; 32]>,
    ) -> usize {
        if let Some(session) = self.sessions.get_mut(terminal_id) {
            session.channel_binding = channel_binding;
        }
        self.trust
            .update_channel_binding(terminal_id, channel_binding)
    }

    /// Elevates `terminal_id` to [`TrustTier::ContinuousPresence`] and returns a `TrustState`
    /// notification to send to the terminal.
    pub fn elevate_presence(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
        reason: impl Into<String>,
    ) -> Result<Vec<HubOutput>, TerminalError> {
        let tier = self.trust.elevate_presence(now, terminal_id)?;
        Ok(vec![HubOutput::SendControl {
            terminal_id: terminal_id.clone(),
            message: ControlMessage::TrustState {
                tier,
                reason: reason.into(),
            },
        }])
    }

    /// Processes an inbound [`ControlMessage`] received from `from`.
    ///
    /// Pass the peer connection's live RFC 9266 `channel_binding` (from
    /// `RTCPeerConnection::channel_binding()`) on `Hello` (and update via
    /// [`Self::update_channel_binding`] on DTLS renewals).
    pub fn handle_control(
        &mut self,
        now: Instant,
        from: &TerminalId,
        message: ControlMessage,
        channel_binding: Option<[u8; 32]>,
        verifier: &dyn StepUpVerifier,
    ) -> Result<Vec<HubOutput>, TerminalError> {
        match message {
            ControlMessage::Hello {
                terminal_id,
                capabilities,
            } => {
                let effective_id = if terminal_id.as_str().is_empty() {
                    from.clone()
                } else {
                    terminal_id
                };
                let room_id = capabilities.room_id.clone();
                let session = TerminalSession {
                    id: effective_id.clone(),
                    capabilities,
                    channel_binding,
                };
                self.sessions.insert(effective_id.clone(), session);
                self.arbiter
                    .register_terminal(now, effective_id.clone(), room_id);
                self.trust.register_session(
                    now,
                    effective_id.clone(),
                    channel_binding,
                    self.config.initial_trust_tier,
                );
                let tier = self.trust.effective_tier(now, &effective_id)?;
                let mut out = vec![
                    HubOutput::TerminalConnected {
                        terminal_id: effective_id.clone(),
                    },
                    HubOutput::SendControl {
                        terminal_id: effective_id,
                        message: ControlMessage::Welcome {
                            terminal_id: from.clone(),
                            trust_tier: tier,
                            channel_binding_hex: channel_binding.map(encode_hex_32),
                        },
                    },
                ];
                // Ensure Welcome carries the registered terminal_id.
                if let Some(HubOutput::SendControl {
                    terminal_id: target,
                    message: ControlMessage::Welcome { terminal_id, .. },
                }) = out.get_mut(1)
                {
                    *terminal_id = target.clone();
                }
                self.push_terminal_list_broadcast(&mut out);
                Ok(out)
            }
            ControlMessage::HandoffRequest {
                surface_id,
                to_terminal,
                mode,
            } => {
                if !self.sessions.contains_key(from) {
                    return Err(TerminalError::UnknownTerminal(from.clone()));
                }
                self.handoff_surface(&surface_id, Some(from), &to_terminal, mode)
            }
            ControlMessage::StepUpAssertion(assertion) => {
                let challenge_id = assertion.challenge_id.clone();
                match self.trust.verify_step_up(now, from, &assertion, verifier) {
                    Ok(action) => Ok(vec![
                        HubOutput::SendControl {
                            terminal_id: from.clone(),
                            message: ControlMessage::StepUpResult {
                                challenge_id,
                                approved: true,
                                message: format!("Approved: {}", action.action_summary),
                            },
                        },
                        HubOutput::ActionAuthorized {
                            terminal_id: from.clone(),
                            surface_id: action.surface_id,
                            node_id: action.node_id,
                            value: action.value,
                            step_up_verified: true,
                        },
                    ]),
                    Err(err) => Ok(vec![HubOutput::SendControl {
                        terminal_id: from.clone(),
                        message: ControlMessage::StepUpResult {
                            challenge_id,
                            approved: false,
                            message: err.to_string(),
                        },
                    }]),
                }
            }
            ControlMessage::SkinChanged { skin_id } => {
                let session = self
                    .sessions
                    .get_mut(from)
                    .ok_or_else(|| TerminalError::UnknownTerminal(from.clone()))?;
                session.capabilities.active_skin = Some(skin_id.clone());
                let mut out = vec![HubOutput::SkinUpdated {
                    terminal_id: from.clone(),
                    skin_id,
                }];
                self.push_terminal_list_broadcast(&mut out);
                Ok(out)
            }
            ControlMessage::VoiceTranscript {
                role,
                text,
                is_final,
            } => {
                if !self.sessions.contains_key(from) {
                    return Err(TerminalError::UnknownTerminal(from.clone()));
                }
                Ok(vec![HubOutput::VoiceTranscriptReceived {
                    terminal_id: from.clone(),
                    role,
                    text,
                    is_final,
                }])
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Processes an inbound [`UiMessage`] received from `from`.
    ///
    /// When the message is [`UiMessage::ActionInvoke`], the hub looks up the control node in the
    /// authoritative surface, determines its required [`TrustTier`], and either authorizes the
    /// action immediately, emits a channel-bound [`ControlMessage::StepUpChallenge`], or emits a
    /// non-fatal `insufficient_trust` error.
    pub fn handle_ui(
        &mut self,
        now: Instant,
        from: &TerminalId,
        message: UiMessage,
        challenge_id: ChallengeId,
        nonce: [u8; 32],
        action_digest: [u8; 32],
    ) -> Result<Vec<HubOutput>, TerminalError> {
        if !self.sessions.contains_key(from) {
            return Err(TerminalError::UnknownTerminal(from.clone()));
        }
        let UiMessage::ActionInvoke {
            surface_id,
            node_id,
            value,
        } = message
        else {
            return Ok(Vec::new());
        };

        let surface = self
            .surfaces
            .surface(&surface_id)
            .ok_or_else(|| TerminalError::UnknownSurface(surface_id.clone()))?;
        let node = surface
            .find_node(&node_id)
            .ok_or_else(|| TerminalError::UnknownNode {
                surface_id: surface_id.clone(),
                node_id: node_id.clone(),
            })?;

        let Some(required) = node.required_trust_for_action(&value) else {
            return Ok(vec![HubOutput::SendControl {
                terminal_id: from.clone(),
                message: ControlMessage::Error {
                    code: "non_interactive_node".to_owned(),
                    message: format!("node `{node_id}` does not accept actions"),
                },
            }]);
        };

        let action_summary = format!("{surface_id}/{node_id}");
        let pending = PendingAction {
            surface_id: surface_id.clone(),
            node_id: node_id.clone(),
            value: value.clone(),
            action_digest,
            action_summary,
        };

        match self.trust.authorize_or_challenge(
            now,
            from,
            required,
            pending,
            challenge_id,
            nonce,
        )? {
            AuthDecision::Authorized => {
                self.trust.record_activity(now, from);
                Ok(vec![HubOutput::ActionAuthorized {
                    terminal_id: from.clone(),
                    surface_id,
                    node_id,
                    value,
                    step_up_verified: false,
                }])
            }
            AuthDecision::RequiresStepUp(payload) => Ok(vec![HubOutput::SendControl {
                terminal_id: from.clone(),
                message: ControlMessage::StepUpChallenge(payload),
            }]),
            AuthDecision::DeniedInsufficientTrust { required, current } => {
                Ok(vec![HubOutput::SendControl {
                    terminal_id: from.clone(),
                    message: ControlMessage::Error {
                        code: "insufficient_trust".to_owned(),
                        message: format!(
                            "action on `{node_id}` requires {required:?}, session holds {current:?}"
                        ),
                    },
                }])
            }
        }
    }

    /// Feeds a microphone audio-level observation into the multi-room arbiter and emits
    /// `FloorLock` + `DuckMedia` control messages whenever the floor changes.
    pub fn observe_audio_level(
        &mut self,
        now: Instant,
        obs: AudioLevelObservation,
    ) -> Vec<HubOutput> {
        let mut out = Vec::new();
        if let Some(decision) = self.arbiter.observe(now, obs) {
            self.emit_floor_decision(&mut out, decision);
        }
        out
    }

    /// Returns the earliest deterministic deadline for [`Self::handle_timeout`].
    #[must_use]
    pub fn poll_timeout(&self) -> Option<Instant> {
        match (self.arbiter.poll_timeout(), self.trust.poll_timeout()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Advances deterministic timers for voice floor silence-release and trust idle-decay.
    pub fn handle_timeout(&mut self, now: Instant) -> Vec<HubOutput> {
        let mut out = Vec::new();
        if let Some(decision) = self.arbiter.handle_timeout(now) {
            self.emit_floor_decision(&mut out, decision);
        }
        for (terminal_id, tier) in self.trust.reap_expired(now) {
            out.push(HubOutput::SendControl {
                terminal_id,
                message: ControlMessage::TrustState {
                    tier,
                    reason: "idle_decay".to_owned(),
                },
            });
        }
        out
    }

    /// Disconnects `terminal_id`, preserving all authoritative surfaces while cleaning up mounts,
    /// trust state, and floor ownership.
    pub fn disconnect_terminal(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
    ) -> Vec<HubOutput> {
        if self.sessions.remove(terminal_id).is_none() {
            return Vec::new();
        }
        self.surfaces.remove_terminal(terminal_id);
        self.trust.remove_session(terminal_id);

        let mut out = vec![HubOutput::TerminalDisconnected {
            terminal_id: terminal_id.clone(),
        }];
        if let Some(decision) = self.arbiter.remove_terminal(now, terminal_id) {
            self.emit_floor_decision(&mut out, decision);
        }
        self.push_terminal_list_broadcast(&mut out);
        out
    }

    fn emit_floor_decision(&self, out: &mut Vec<HubOutput>, decision: FloorDecision) {
        let lock_msg = ControlMessage::FloorLock {
            winner: decision.winner.clone(),
            room_id: decision.room_id.clone(),
        };
        for tid in self.sessions.keys() {
            out.push(HubOutput::SendControl {
                terminal_id: tid.clone(),
                message: lock_msg.clone(),
            });
            let should_duck = decision.duck_terminals.contains(tid);
            out.push(HubOutput::SendControl {
                terminal_id: tid.clone(),
                message: ControlMessage::DuckMedia {
                    ducked: should_duck,
                },
            });
        }
        out.push(HubOutput::FloorChanged(decision));
    }

    fn push_terminal_list_broadcast(&self, out: &mut Vec<HubOutput>) {
        let list_msg = ControlMessage::TerminalList {
            terminals: self.terminal_summaries(),
        };
        for tid in self.sessions.keys() {
            out.push(HubOutput::SendControl {
                terminal_id: tid.clone(),
                message: list_msg.clone(),
            });
        }
    }
}

fn encode_hex_32(bytes: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
