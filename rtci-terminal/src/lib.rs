#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Sans-I/O distributed thin-terminal protocol, semantic UI diff/patch engine,
//! cross-terminal screen handoff, multi-room microphone floor arbitration, and
//! DTLS channel-bound progressive trust gating for the Brainwires Terminal Fabric.
//!
//! `rtci-terminal` is intentionally transport- and runtime-agnostic:
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]`).
//! - Zero async runtime or wall-clock calls (all time-dependent methods take `now: Instant`).
//! - Zero cryptographic dependencies (channel-bound step-up verification plugs in via
//!   [`StepUpVerifier`]).

pub mod arbiter;
pub mod error;
pub mod hub;
#[cfg(test)]
mod lean_oracle_test;
#[cfg(feature = "moq")]
pub mod moq_fanout;
pub mod protocol;
pub mod surface_manager;
pub mod telemetry;
pub mod trust;
pub mod ui;

pub use arbiter::{ArbiterConfig, AudioLevelObservation, FloorDecision, MultiRoomMicArbiter};
pub use error::TerminalError;
pub use hub::{HubConfig, HubOutput, TerminalHub, TerminalSession};
#[cfg(feature = "moq")]
pub use moq_fanout::{
    MOQ_CONTROL_PRIORITY, MOQ_CONTROL_TRACK_NAME, MOQ_NAMESPACE_ROOT, MOQ_UI_KEYFRAME_PRIORITY,
    MOQ_UI_PATCH_PRIORITY, MOQ_UI_TRACK_NAME, MoqFanoutConfig, MoqFanoutError, MoqTerminalFanout,
    SubscriberInfo, decode_control_object, decode_ui_object, room_control_track, room_namespace,
    surface_namespace, surface_ui_track,
};
pub use protocol::{
    AssistantState, CONTROL_CHANNEL_LABEL, ChallengeId, ControlMessage, DpadKey, Envelope,
    HandoffMode, INPUT_CHANNEL_LABEL, InputCapability, InputMessage, MAX_MESSAGE_BYTES, NodeId,
    PROTOCOL_VERSION, RoomId, StepUpAssertionPayload, StepUpChallengePayload, SurfaceId,
    TerminalCapabilities, TerminalFormFactor, TerminalId, TerminalSummary, TrustTier,
    UI_CHANNEL_LABEL, UiMessage, decode_envelope, encode_envelope,
};
pub use surface_manager::{HandoffOutcome, SurfaceManager};
pub use telemetry::{
    Attitude, CDR_LE_HEADER, CdrDecoder, CdrEncoder, CommandLong, CompressedImageHeader,
    GlobalPositionInt, Heartbeat, Imu, MAVLINK_CRC_EXTRA_ATTITUDE, MAVLINK_CRC_EXTRA_COMMAND_LONG,
    MAVLINK_CRC_EXTRA_GLOBAL_POSITION_INT, MAVLINK_CRC_EXTRA_HEARTBEAT,
    MAVLINK_CRC_EXTRA_MANUAL_CONTROL, MAVLINK_IFLAG_SIGNED, MAVLINK_MSG_ID_ATTITUDE,
    MAVLINK_MSG_ID_COMMAND_LONG, MAVLINK_MSG_ID_GLOBAL_POSITION_INT, MAVLINK_MSG_ID_HEARTBEAT,
    MAVLINK_MSG_ID_MANUAL_CONTROL, MAVLINK_V2_STX, ManualControl, MavlinkMessage, MavlinkV2Frame,
    PoseStamped, Quaternion, RosHeader, RosTime, TELEMETRY_CHANNEL_LABEL, TELEMETRY_MAGIC,
    TELEMETRY_PROTOCOL_VERSION, TelemetryError, TelemetryPacket, TelemetryPayload, Twist, Vector3,
    crc16_mcrf4xx, crc16_mcrf4xx_accumulate, mavlink_crc_extra,
};
pub use trust::{
    AuthDecision, PendingAction, RejectAllVerifier, StepUpTranscript, StepUpVerifier, TrustConfig,
    TrustGate,
};
pub use ui::{
    ActionIntent, ActionValue, AspectHint, Axis, LayoutHint, MAX_TREE_DEPTH, MAX_TREE_NODES,
    NavItem, SemanticNode, SemanticTone, Surface, SurfaceDomain, TranscriptEntry, Trend, UiPatch,
    UiPatchOp, apply_patch, diff_surface,
};

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    struct TranscriptEchoVerifier;

    impl StepUpVerifier for TranscriptEchoVerifier {
        fn verify(
            &self,
            _terminal_id: &TerminalId,
            transcript: &StepUpTranscript,
            assertion: &StepUpAssertionPayload,
        ) -> Result<(), String> {
            if assertion.signature == transcript.as_bytes() {
                Ok(())
            } else {
                Err("signature did not match channel-bound transcript".to_owned())
            }
        }
    }

    fn sample_caps(
        name: &str,
        room: &str,
        form_factor: TerminalFormFactor,
    ) -> TerminalCapabilities {
        TerminalCapabilities {
            form_factor,
            room_id: RoomId::new(room),
            display_name: name.to_owned(),
            has_audio_in: true,
            has_audio_out: true,
            has_video_in: false,
            has_video_hud: true,
            has_webauthn: true,
            inputs: vec![InputCapability::Touch],
            supported_skins: vec![
                "futuristic".to_owned(),
                "industrial".to_owned(),
                "minimal".to_owned(),
            ],
            active_skin: Some("futuristic".to_owned()),
        }
    }

    fn sample_home_surface(temp: f64, lights_on: bool, door_locked: bool) -> Surface {
        Surface {
            id: SurfaceId::new("home-overview"),
            title: "Home Command".to_owned(),
            domain: SurfaceDomain::Home,
            layout: LayoutHint::Dashboard,
            revision: 1,
            root: SemanticNode::Group {
                id: NodeId::new("root"),
                title: Some("Mainframe Fabric".to_owned()),
                direction: Axis::Vertical,
                children: vec![
                    SemanticNode::Slider {
                        id: NodeId::new("thermostat"),
                        label: "Living Room".to_owned(),
                        min: 60.0,
                        max: 82.0,
                        step: 1.0,
                        value: temp,
                        unit: "°F".to_owned(),
                        min_trust: TrustTier::ContinuousPresence,
                    },
                    SemanticNode::Toggle {
                        id: NodeId::new("kitchen-lights"),
                        label: "Kitchen Lights".to_owned(),
                        checked: lights_on,
                        min_trust: TrustTier::ContinuousPresence,
                    },
                    SemanticNode::LockControl {
                        id: NodeId::new("front-door"),
                        label: "Front Door".to_owned(),
                        locked: door_locked,
                        unlock_min_trust: TrustTier::HardwareStepUp,
                    },
                    SemanticNode::SparkBar {
                        id: NodeId::new("net-rx"),
                        label: "Mainframe Downlink".to_owned(),
                        samples: vec![12.0, 24.5, 19.0],
                        unit: Some("Mbps".to_owned()),
                    },
                ],
            },
        }
    }

    #[test]
    fn envelope_codec_round_trip_and_bounds() {
        let env = Envelope::new(
            7,
            ControlMessage::Hello {
                terminal_id: TerminalId::new("phone-1"),
                capabilities: sample_caps("Alex Phone", "living-room", TerminalFormFactor::Phone),
            },
        );
        let bytes = encode_envelope(&env).expect("encode");
        let decoded: Envelope<ControlMessage> = decode_envelope(&bytes).expect("decode");
        assert_eq!(decoded, env);

        let wrong_version = br#"{"v":99,"seq":1,"payload":{"type":"duck_media","ducked":true}}"#;
        assert!(matches!(
            decode_envelope::<ControlMessage>(wrong_version),
            Err(TerminalError::UnsupportedVersion {
                got: 99,
                expected: 1
            })
        ));

        let oversized = vec![b' '; MAX_MESSAGE_BYTES + 1];
        assert!(matches!(
            decode_envelope::<ControlMessage>(&oversized),
            Err(TerminalError::MessageTooLarge { .. })
        ));
    }

    #[test]
    fn surface_validation_and_patch_round_trip() {
        let mut s1 = sample_home_surface(72.0, true, true);
        s1.validate().expect("valid");

        let mut s2 = sample_home_surface(74.0, false, false);
        s2.revision = 2;

        let patch = diff_surface(&s1, &s2);
        assert_eq!(patch.ops.len(), 3);
        apply_patch(&mut s1, &patch).expect("apply patch");
        assert_eq!(s1, s2);

        // Duplicate node IDs are rejected.
        let bad = Surface {
            id: SurfaceId::new("dup"),
            title: "Bad".to_owned(),
            domain: SurfaceDomain::Home,
            layout: LayoutHint::Focus,
            revision: 1,
            root: SemanticNode::Group {
                id: NodeId::new("same"),
                title: None,
                direction: Axis::Horizontal,
                children: vec![SemanticNode::StatusBadge {
                    id: NodeId::new("same"),
                    label: "Dup".to_owned(),
                    tone: SemanticTone::Warn,
                }],
            },
        };
        assert!(matches!(
            bad.validate(),
            Err(TerminalError::InvalidSurface { .. })
        ));
    }

    #[test]
    fn surface_manager_handoff_move_and_mirror_and_disconnect_survival() {
        let mut mgr = SurfaceManager::new();
        let phone = TerminalId::new("phone-1");
        let tv = TerminalId::new("tv-1");
        let glasses = TerminalId::new("glasses-1");

        let surface = sample_home_surface(72.0, true, true);
        let sid = surface.id.clone();

        mgr.register_and_mount(surface, &phone).expect("mount");
        assert_eq!(mgr.mounted_terminals(&sid), vec![phone.clone()]);

        // Move from phone -> TV.
        let outcome = mgr
            .handoff(&sid, Some(&phone), &tv, "Living Room TV", HandoffMode::Move)
            .expect("move");
        assert_eq!(mgr.mounted_terminals(&sid), vec![tv.clone()]);
        assert_eq!(outcome.ui_messages.len(), 2);
        assert!(matches!(
            outcome.control_notice,
            Some((ref src, ControlMessage::HandoffNotice { mode: HandoffMode::Move, .. })) if src == &phone
        ));

        // Mirror from TV -> AR glasses.
        let mirror = mgr
            .handoff(
                &sid,
                Some(&tv),
                &glasses,
                "Hud Glasses",
                HandoffMode::Mirror,
            )
            .expect("mirror");
        assert_eq!(
            mgr.mounted_terminals(&sid),
            vec![glasses.clone(), tv.clone()]
        );
        assert_eq!(mirror.ui_messages.len(), 1);

        // Live update fans out to both TV and AR glasses, not phone.
        let patches = mgr
            .update(sample_home_surface(70.0, true, true))
            .expect("update");
        assert_eq!(patches.len(), 2);

        // Disconnecting all terminals preserves the authoritative surface on the mainframe.
        mgr.remove_terminal(&tv);
        mgr.remove_terminal(&glasses);
        assert!(mgr.mounted_terminals(&sid).is_empty());
        assert!(mgr.surface(&sid).is_some());
    }

    #[test]
    fn multi_room_arbiter_loudness_proximity_hysteresis_and_silence_release() {
        let t0 = Instant::now();
        let mut arbiter = MultiRoomMicArbiter::new(ArbiterConfig::default());
        let living = TerminalId::new("tv-living");
        let kitchen = TerminalId::new("panel-kitchen");
        arbiter.register_terminal(t0, living.clone(), RoomId::new("living-room"));
        arbiter.register_terminal(t0, kitchen.clone(), RoomId::new("kitchen"));

        // Kitchen mic hears speech first (acoustically closer via abs-capture-time) at equal dBov.
        let d1 = arbiter
            .observe(
                t0,
                AudioLevelObservation {
                    terminal_id: kitchen.clone(),
                    room_id: RoomId::new("kitchen"),
                    level_dbov: -22,
                    voice_activity: true,
                    capture_time_ms: Some(1_000),
                    recent_interaction: false,
                },
            )
            .expect("kitchen wins initial floor");
        assert_eq!(d1.winner, Some(kitchen.clone()));
        assert_eq!(d1.duck_terminals, vec![living.clone()]);

        // Living room hears echo 12ms later at slightly louder -21 dBov — should NOT steal floor
        // during hold window because kitchen gets proximity bonus and margin isn't met.
        let d2 = arbiter.observe(
            t0 + Duration::from_millis(20),
            AudioLevelObservation {
                terminal_id: living.clone(),
                room_id: RoomId::new("living-room"),
                level_dbov: -21,
                voice_activity: true,
                capture_time_ms: Some(1_012),
                recent_interaction: false,
            },
        );
        assert!(d2.is_none());
        assert_eq!(arbiter.current_winner(), Some(&kitchen));

        // Much louder direct speech + recent interaction in living room preempts immediately.
        let d3 = arbiter
            .observe(
                t0 + Duration::from_millis(100),
                AudioLevelObservation {
                    terminal_id: living.clone(),
                    room_id: RoomId::new("living-room"),
                    level_dbov: -12,
                    voice_activity: true,
                    capture_time_ms: Some(1_100),
                    recent_interaction: true,
                },
            )
            .expect("living room preempts");
        assert_eq!(d3.winner, Some(living.clone()));
        assert_eq!(d3.duck_terminals, vec![kitchen.clone()]);

        // Silence release after deadline.
        let deadline = arbiter.poll_timeout().expect("timeout armed");
        let d4 = arbiter
            .handle_timeout(deadline)
            .expect("floor released on silence");
        assert_eq!(d4.winner, None);
        assert!(d4.duck_terminals.is_empty());
    }

    #[test]
    fn trust_gate_decay_channel_binding_rotation_replay_and_uv_enforcement() {
        let t0 = Instant::now();
        let mut gate = TrustGate::new(TrustConfig {
            presence_idle_timeout: Duration::from_secs(10),
            challenge_ttl: Duration::from_secs(30),
            max_pending_challenges_per_terminal: 4,
        });
        let phone = TerminalId::new("phone-1");
        let binding_a = [0xAA; 32];
        let binding_b = [0xBB; 32];
        gate.register_session(t0, phone.clone(), Some(binding_a), TrustTier::Ambient);

        let action = PendingAction {
            surface_id: SurfaceId::new("home-overview"),
            node_id: NodeId::new("front-door"),
            value: ActionValue::Bool { value: false },
            action_digest: [0x11; 32],
            action_summary: "Unlock Front Door".to_owned(),
        };

        // Ambient session is denied ContinuousPresence actions.
        let denied = gate
            .authorize_or_challenge(
                t0,
                &phone,
                TrustTier::ContinuousPresence,
                action.clone(),
                ChallengeId::new("unused"),
                [0; 32],
            )
            .expect("decision");
        assert!(matches!(
            denied,
            AuthDecision::DeniedInsufficientTrust { .. }
        ));

        // Elevate presence -> authorized, then decays back to Ambient after idle timeout.
        gate.elevate_presence(t0, &phone).expect("elevate");
        assert_eq!(
            gate.effective_tier(t0 + Duration::from_secs(5), &phone)
                .expect("tier"),
            TrustTier::ContinuousPresence
        );
        assert_eq!(
            gate.effective_tier(t0 + Duration::from_secs(11), &phone)
                .expect("tier"),
            TrustTier::Ambient
        );

        // Hardware step-up issues a channel-bound challenge.
        let nonce = [0x22; 32];
        let ch_id = ChallengeId::new("ch-1");
        let step_up = gate
            .authorize_or_challenge(
                t0,
                &phone,
                TrustTier::HardwareStepUp,
                action.clone(),
                ch_id.clone(),
                nonce,
            )
            .expect("challenge");
        assert!(matches!(step_up, AuthDecision::RequiresStepUp(_)));

        let transcript = StepUpTranscript::new(nonce, binding_a, action.action_digest);

        // UV=false must be rejected (and burns the challenge).
        let no_uv = StepUpAssertionPayload {
            challenge_id: ch_id.clone(),
            credential_id: "cred-1".to_owned(),
            authenticator_data: vec![],
            client_data_json: vec![],
            signature: transcript.as_bytes().to_vec(),
            user_verified: false,
        };
        assert!(matches!(
            gate.verify_step_up(
                t0 + Duration::from_secs(1),
                &phone,
                &no_uv,
                &TranscriptEchoVerifier
            ),
            Err(TerminalError::StepUpRejected { .. })
        ));
        // Replaying the same challenge ID fails with UnknownChallenge.
        assert!(matches!(
            gate.verify_step_up(
                t0 + Duration::from_secs(2),
                &phone,
                &no_uv,
                &TranscriptEchoVerifier
            ),
            Err(TerminalError::UnknownChallenge(_))
        ));

        // Issue a second challenge and rotate DTLS channel binding -> invalidates it.
        let ch_2 = ChallengeId::new("ch-2");
        gate.authorize_or_challenge(
            t0,
            &phone,
            TrustTier::HardwareStepUp,
            action.clone(),
            ch_2.clone(),
            nonce,
        )
        .expect("ch-2");
        assert_eq!(gate.update_channel_binding(&phone, Some(binding_b)), 1);
        assert_eq!(gate.pending_challenge_count(), 0);

        // Issue a third challenge under binding_b and verify end-to-end.
        let ch_3 = ChallengeId::new("ch-3");
        gate.authorize_or_challenge(
            t0,
            &phone,
            TrustTier::HardwareStepUp,
            action.clone(),
            ch_3.clone(),
            nonce,
        )
        .expect("ch-3");
        let transcript_b = StepUpTranscript::new(nonce, binding_b, action.action_digest);
        let good = StepUpAssertionPayload {
            challenge_id: ch_3,
            credential_id: "cred-1".to_owned(),
            authenticator_data: vec![1, 2, 3],
            client_data_json: vec![4, 5, 6],
            signature: transcript_b.as_bytes().to_vec(),
            user_verified: true,
        };
        let verified = gate
            .verify_step_up(
                t0 + Duration::from_secs(3),
                &phone,
                &good,
                &TranscriptEchoVerifier,
            )
            .expect("step-up verified");
        assert_eq!(verified.node_id, NodeId::new("front-door"));
    }

    #[test]
    fn terminal_hub_end_to_end_multi_terminal_handoff_and_step_up() {
        let t0 = Instant::now();
        let mut hub = TerminalHub::new(HubConfig::default());
        let phone = TerminalId::new("phone-1");
        let tv = TerminalId::new("tv-1");
        let binding_phone = [0x42; 32];
        let binding_tv = [0x99; 32];

        // Phone + TV connect.
        let out_p = hub
            .handle_control(
                t0,
                &phone,
                ControlMessage::Hello {
                    terminal_id: phone.clone(),
                    capabilities: sample_caps(
                        "Alex Phone",
                        "living-room",
                        TerminalFormFactor::Phone,
                    ),
                },
                Some(binding_phone),
                &TranscriptEchoVerifier,
            )
            .expect("phone hello");
        assert!(out_p.iter().any(
            |e| matches!(e, HubOutput::TerminalConnected { terminal_id } if terminal_id == &phone)
        ));

        hub.handle_control(
            t0,
            &tv,
            ControlMessage::Hello {
                terminal_id: tv.clone(),
                capabilities: sample_caps("Living Room TV", "living-room", TerminalFormFactor::Tv),
            },
            Some(binding_tv),
            &TranscriptEchoVerifier,
        )
        .expect("tv hello");

        // Mount home surface on phone, then hand off to TV via ControlMessage::HandoffRequest.
        let surface = sample_home_surface(72.0, true, true);
        let sid = surface.id.clone();
        hub.register_and_mount_surface(surface, &phone)
            .expect("mount");

        let handoff_out = hub
            .handle_control(
                t0,
                &phone,
                ControlMessage::HandoffRequest {
                    surface_id: sid.clone(),
                    to_terminal: tv.clone(),
                    mode: HandoffMode::Move,
                },
                Some(binding_phone),
                &TranscriptEchoVerifier,
            )
            .expect("handoff");
        assert!(handoff_out.iter().any(|e| matches!(
            e,
            HubOutput::SendUi { terminal_id, message: UiMessage::SurfaceMount { .. } } if terminal_id == &tv
        )));
        assert!(handoff_out.iter().any(|e| matches!(
            e,
            HubOutput::SendControl { terminal_id, message: ControlMessage::HandoffNotice { .. } } if terminal_id == &phone
        )));

        // Phone invokes Front Door Unlock -> receives channel-bound StepUpChallenge.
        let nonce = [0x77; 32];
        let digest = [0x55; 32];
        let ch_id = ChallengeId::new("unlock-1");
        let ui_out = hub
            .handle_ui(
                t0,
                &phone,
                UiMessage::ActionInvoke {
                    surface_id: sid.clone(),
                    node_id: NodeId::new("front-door"),
                    value: ActionValue::Bool { value: false },
                },
                ch_id.clone(),
                nonce,
                digest,
            )
            .expect("invoke");
        assert!(ui_out.iter().any(|e| matches!(
            e,
            HubOutput::SendControl { terminal_id, message: ControlMessage::StepUpChallenge(p) }
            if terminal_id == &phone && p.challenge_id == ch_id
        )));

        // Phone signs canonical 96-byte transcript with hardware passkey -> ActionAuthorized.
        let transcript = StepUpTranscript::new(nonce, binding_phone, digest);
        let verify_out = hub
            .handle_control(
                t0 + Duration::from_secs(2),
                &phone,
                ControlMessage::StepUpAssertion(StepUpAssertionPayload {
                    challenge_id: ch_id,
                    credential_id: "passkey-iphone".to_owned(),
                    authenticator_data: vec![0x05],
                    client_data_json: vec![0x7b, 0x7d],
                    signature: transcript.as_bytes().to_vec(),
                    user_verified: true,
                }),
                Some(binding_phone),
                &TranscriptEchoVerifier,
            )
            .expect("verify");
        assert!(verify_out.iter().any(|e| matches!(
            e,
            HubOutput::ActionAuthorized {
                terminal_id,
                node_id,
                step_up_verified: true,
                ..
            } if terminal_id == &phone && node_id == &NodeId::new("front-door")
        )));
    }
}
