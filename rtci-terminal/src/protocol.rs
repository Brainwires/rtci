//! Wire protocol types and bounded codecs for `rtci-terminal` DataChannels.

use serde::{Deserialize, Serialize};

use crate::error::TerminalError;
use crate::ui::{ActionValue, Surface, UiPatch};

/// Current `rtci-terminal` wire protocol version.
pub const PROTOCOL_VERSION: u16 = 1;

/// Maximum serialized payload size accepted on `control`, `ui`, or `input` channels (256 KiB).
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// Well-known SCTP DataChannel label for ordered reliable control messages.
pub const CONTROL_CHANNEL_LABEL: &str = "rtci-terminal/control";

/// Well-known SCTP DataChannel label for ordered reliable Semantic UI mounts, patches, and actions.
pub const UI_CHANNEL_LABEL: &str = "rtci-terminal/ui";

/// Well-known SCTP DataChannel label for low-latency pointer/remote/gesture input events.
pub const INPUT_CHANNEL_LABEL: &str = "rtci-terminal/input";

macro_rules! id_newtype {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Creates a new identifier.
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Returns the identifier as a string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_newtype!(TerminalId, "Unique identifier for a connected terminal.");
id_newtype!(SurfaceId, "Unique identifier for a semantic UI surface.");
id_newtype!(
    NodeId,
    "Unique identifier for a node inside a semantic UI surface."
);
id_newtype!(
    RoomId,
    "Logical room or zone identifier (e.g., `living-room`, `kitchen`)."
);
id_newtype!(
    ChallengeId,
    "Unique identifier for a single-use step-up authentication challenge."
);

/// Physical / presentation form factor of a connected terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalFormFactor {
    /// Handheld touchscreen phone.
    Phone,
    /// Wall-mounted or countertop touchscreen panel.
    WallPanel,
    /// 10-foot living-room television with remote control.
    Tv,
    /// Desktop workstation or browser window.
    Desktop,
    /// Spatial XR headset (Quest 3 / Vision Pro / Android XR) with floating panels.
    SpatialXr,
    /// Lightweight monocular/binocular AR smart glasses with glanceable HUD.
    HudGlasses,
}

/// Input modalities supported by a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputCapability {
    /// Direct capacitive touch input.
    Touch,
    /// Physical keyboard and pointer.
    KeyboardMouse,
    /// Television D-pad / IR / HDMI-CEC remote.
    DpadRemote,
    /// Spatial hand tracking and eye-gaze pinch.
    HandGaze,
    /// Voice-only satellite with no pointer/touch surface.
    VoiceOnly,
    /// Wristband EMG / temple tap gesture input (smart glasses).
    EmgGesture,
}

/// Capabilities advertised by a terminal in its `Hello` handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCapabilities {
    /// Presentation form factor.
    pub form_factor: TerminalFormFactor,
    /// Room or zone where the terminal is located.
    pub room_id: RoomId,
    /// Human-readable display label (e.g., `"Living Room TV"`).
    pub display_name: String,
    /// Whether the terminal can stream uplink microphone audio.
    pub has_audio_in: bool,
    /// Whether the terminal can play downlink TTS / media audio.
    pub has_audio_out: bool,
    /// Whether the terminal can stream uplink camera video.
    pub has_video_in: bool,
    /// Whether the terminal can render downlink WebRTC HUD video inside a `VideoSlot`.
    pub has_video_hud: bool,
    /// Whether the terminal can perform hardware-backed WebAuthn / FIDO2 step-up signatures.
    pub has_webauthn: bool,
    /// Supported input modalities.
    pub inputs: Vec<InputCapability>,
    /// Skin identifiers installed on the terminal (e.g., `["futuristic", "industrial", "minimal"]`).
    pub supported_skins: Vec<String>,
    /// Currently active skin identifier.
    pub active_skin: Option<String>,
}

/// Summary of an online terminal shared with peer terminals (e.g., for screen handoff pickers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSummary {
    /// Terminal identifier.
    pub id: TerminalId,
    /// Room identifier.
    pub room_id: RoomId,
    /// Human-readable name.
    pub display_name: String,
    /// Presentation form factor.
    pub form_factor: TerminalFormFactor,
    /// Whether this terminal can display video HUD slots.
    pub has_video_hud: bool,
    /// Currently active skin identifier.
    pub active_skin: Option<String>,
}

/// Progressive session trust level mapped onto `rullama-permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// Paired LAN terminal: read-only telemetry and ambient queries only.
    Ambient = 0,
    /// Continuous presence verified (e.g., voice speaker-ID / face presence / unlocked phone).
    ContinuousPresence = 1,
    /// Single-action hardware Passkey / WebAuthn signature bound to the DTLS channel binding.
    HardwareStepUp = 2,
}

/// Mode for migrating a live surface from one terminal to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffMode {
    /// Unmount from the source terminal and mount on the destination terminal.
    Move,
    /// Keep mounted on the source terminal while mirroring live updates to the destination.
    Mirror,
}

/// Conversational turn state of the central AI assistant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantState {
    /// Waiting for wake word or user speech.
    Idle,
    /// Capturing active user speech.
    Listening,
    /// Processing intent / executing tools.
    Thinking,
    /// Streaming TTS response to the winning terminal.
    Speaking,
    /// Waiting for hardware step-up confirmation on a terminal.
    AwaitingStepUp,
}

/// Payload carried in [`ControlMessage::StepUpChallenge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUpChallengePayload {
    /// Unique identifier for this challenge.
    pub challenge_id: ChallengeId,
    /// Fresh 32-byte random server nonce.
    pub nonce: [u8; 32],
    /// 32-byte digest of the exact privileged action being authorized.
    pub action_digest: [u8; 32],
    /// Human-readable summary shown to the user before biometric/key tap.
    pub action_summary: String,
    /// Remaining lifetime of the challenge in milliseconds.
    pub expires_in_ms: u64,
}

/// Signed WebAuthn / FIDO2 assertion returned in [`ControlMessage::StepUpAssertion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUpAssertionPayload {
    /// Challenge being answered.
    pub challenge_id: ChallengeId,
    /// Credential identifier chosen by the authenticator (base64url / hex string).
    pub credential_id: String,
    /// Raw WebAuthn `authenticatorData` bytes (or opaque hardware assertion header).
    pub authenticator_data: Vec<u8>,
    /// Raw WebAuthn `clientDataJSON` bytes (or canonical transcript bytes).
    pub client_data_json: Vec<u8>,
    /// Raw cryptographic signature over the channel-bound challenge transcript.
    pub signature: Vec<u8>,
    /// Whether the authenticator asserted `UV` (user verification: Face ID / Touch ID / PIN).
    pub user_verified: bool,
}

/// Messages exchanged on the ordered reliable `control` DataChannel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// Terminal → Mainframe capability announcement.
    Hello {
        /// Client-chosen or assigned terminal identifier.
        terminal_id: TerminalId,
        /// Terminal hardware and rendering capabilities.
        capabilities: TerminalCapabilities,
    },
    /// Mainframe → Terminal acknowledgement once DTLS + `Hello` are registered.
    Welcome {
        /// Confirmed terminal identifier.
        terminal_id: TerminalId,
        /// Current trust tier for the session.
        trust_tier: TrustTier,
        /// Hex-encoded RFC 9266 DTLS channel binding (optional informational echo).
        channel_binding_hex: Option<String>,
    },
    /// Mainframe → Terminal snapshot of all currently connected terminals.
    TerminalList {
        /// Online terminals available for handoff/routing.
        terminals: Vec<TerminalSummary>,
    },
    /// Terminal → Mainframe request to move or mirror a surface to another terminal.
    HandoffRequest {
        /// Surface to migrate.
        surface_id: SurfaceId,
        /// Destination terminal identifier.
        to_terminal: TerminalId,
        /// Whether to move or mirror.
        mode: HandoffMode,
    },
    /// Mainframe → Source terminal notice that a surface was handed off elsewhere.
    HandoffNotice {
        /// Surface that moved or was mirrored.
        surface_id: SurfaceId,
        /// Destination terminal identifier.
        to_terminal: TerminalId,
        /// Destination display label (e.g., `"Living Room TV"`).
        to_display_name: String,
        /// Whether it was moved or mirrored.
        mode: HandoffMode,
    },
    /// Mainframe → Terminal trust-tier change notification.
    TrustState {
        /// Current effective trust tier.
        tier: TrustTier,
        /// Human-readable reason (e.g., `"idle_decay"`, `"presence_verified"`).
        reason: String,
    },
    /// Mainframe → Terminal request for hardware-backed WebAuthn step-up confirmation.
    StepUpChallenge(StepUpChallengePayload),
    /// Terminal → Mainframe signed step-up assertion.
    StepUpAssertion(StepUpAssertionPayload),
    /// Mainframe → Terminal outcome of step-up verification.
    StepUpResult {
        /// Challenge identifier.
        challenge_id: ChallengeId,
        /// Whether verification succeeded and the action executed.
        approved: bool,
        /// Optional diagnostic or confirmation message.
        message: String,
    },
    /// Mainframe → Terminal multi-room voice floor arbitration status.
    FloorLock {
        /// Winning terminal holding the voice floor, or `None` when idle.
        winner: Option<TerminalId>,
        /// Winning room identifier, if any.
        room_id: Option<RoomId>,
    },
    /// Mainframe → Terminal command to duck or restore ambient audio during another room's turn.
    DuckMedia {
        /// `true` to duck local media/mic, `false` to restore.
        ducked: bool,
    },
    /// Mainframe ↔ Terminal transcript line (user utterance or assistant reply).
    VoiceTranscript {
        /// Speaker role (`"user"` or `"assistant"`).
        role: String,
        /// Transcript text.
        text: String,
        /// Whether this utterance is finalized.
        is_final: bool,
    },
    /// Mainframe → Terminal assistant state transition.
    AgentState {
        /// Current conversational turn state.
        state: AssistantState,
    },
    /// Terminal → Mainframe notice that the user switched their local skin.
    SkinChanged {
        /// Newly active skin identifier.
        skin_id: String,
    },
    /// Mainframe → Terminal non-fatal protocol or authorization error notice.
    Error {
        /// Machine-readable error code.
        code: String,
        /// Human-readable message.
        message: String,
    },
}

/// Messages exchanged on the ordered reliable `ui` DataChannel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiMessage {
    /// Mainframe → Terminal: mount or replace an entire semantic surface.
    SurfaceMount {
        /// Full semantic UI surface tree.
        surface: Surface,
    },
    /// Mainframe → Terminal: apply an incremental diff to an already-mounted surface.
    SurfacePatch {
        /// Incremental patch operations.
        patch: UiPatch,
    },
    /// Mainframe → Terminal: remove a mounted surface.
    SurfaceUnmount {
        /// Surface identifier to unmount.
        surface_id: SurfaceId,
        /// Human-readable unmount reason (e.g., `"handed_off"` or `"closed"`).
        reason: String,
    },
    /// Terminal → Mainframe: user interacted with a semantic control.
    ActionInvoke {
        /// Surface hosting the control.
        surface_id: SurfaceId,
        /// Control node identifier.
        node_id: NodeId,
        /// Value submitted by the user interaction.
        value: ActionValue,
    },
}

/// D-pad / TV remote directional actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DpadKey {
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Confirm / OK / Enter.
    Select,
    /// Back / Escape.
    Back,
    /// Home / Dashboard shortcut.
    Home,
}

/// Messages exchanged on the low-latency `input` DataChannel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputMessage {
    /// Television remote or keyboard D-pad navigation.
    Dpad {
        /// Key pressed.
        key: DpadKey,
    },
    /// Normalized pointer/touch coordinate (`0.0..=1.0`) inside an interactive `VideoSlot`.
    Pointer {
        /// Target surface identifier.
        surface_id: SurfaceId,
        /// Target `VideoSlot` node identifier.
        node_id: NodeId,
        /// Normalized horizontal coordinate (`0.0..=1.0`).
        x: f32,
        /// Normalized vertical coordinate (`0.0..=1.0`).
        y: f32,
        /// Whether primary button / finger is down.
        pressed: bool,
    },
    /// Smart-glasses EMG / spatial hand-pinch gesture.
    Gesture {
        /// Gesture kind (e.g., `"pinch"`, `"double_tap"`, `"swipe_left"`, `"dismiss"`).
        kind: String,
    },
}

/// Versioned wire envelope wrapping messages on any `rtci-terminal` DataChannel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope<T> {
    /// Protocol version (must equal [`PROTOCOL_VERSION`]).
    pub v: u16,
    /// Monotonic per-channel sequence number.
    pub seq: u64,
    /// Typed channel payload.
    pub payload: T,
}

impl<T> Envelope<T> {
    /// Wraps `payload` with [`PROTOCOL_VERSION`] and sequence number `seq`.
    #[must_use]
    pub fn new(seq: u64, payload: T) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            seq,
            payload,
        }
    }
}

/// Encodes a versioned envelope to bounded UTF-8 JSON bytes.
pub fn encode_envelope<T: Serialize>(envelope: &Envelope<T>) -> Result<Vec<u8>, TerminalError> {
    let bytes = serde_json::to_vec(envelope).map_err(|e| TerminalError::Codec {
        reason: e.to_string(),
    })?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(TerminalError::MessageTooLarge {
            size: bytes.len(),
            max: MAX_MESSAGE_BYTES,
        });
    }
    Ok(bytes)
}

/// Decodes a bounded UTF-8 JSON envelope and checks [`PROTOCOL_VERSION`].
pub fn decode_envelope<T: for<'de> Deserialize<'de>>(
    bytes: &[u8],
) -> Result<Envelope<T>, TerminalError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(TerminalError::MessageTooLarge {
            size: bytes.len(),
            max: MAX_MESSAGE_BYTES,
        });
    }
    let env: Envelope<T> = serde_json::from_slice(bytes).map_err(|e| TerminalError::Codec {
        reason: e.to_string(),
    })?;
    if env.v != PROTOCOL_VERSION {
        return Err(TerminalError::UnsupportedVersion {
            got: env.v,
            expected: PROTOCOL_VERSION,
        });
    }
    Ok(env)
}
