#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Device-independent, sans-I/O WebRTC audio pipeline for `rtci`.
//!
//! All default modules are pure Rust with zero C dependencies and zero ambient wall-clock
//! reads. Hardware audio devices (`audio-io`), pure-Rust Opus (`opus`), pure-Rust WebRTC
//! AEC3/NS/AGC2 (`aec3`), and `rtci` peer-connection glue (`engine`) are opt-in Cargo
//! features.

pub mod ai_adapters;
#[cfg(feature = "audio-io")]
pub mod audio_io;
pub mod dtmf;
pub mod duplex;
#[cfg(feature = "engine")]
pub mod engine;
mod error;
pub mod frame;
pub mod g711;
pub mod g722;
pub mod gateway;
pub mod jitter;
pub mod mixer;
pub mod neteq;
#[cfg(feature = "opus")]
pub mod opus;
pub mod playout;
pub mod processing;
pub mod resample;
pub mod selftest;
pub mod source;
pub mod vad;

pub use ai_adapters::{
    AdapterError, DeepgramAdapter, DeepgramConfig, DeepgramEvent, ElevenLabsAdapter,
    ElevenLabsConfig, ElevenLabsEvent, GeminiAudioChunk, GeminiLiveAdapter, GeminiLiveSetupConfig,
    GeminiServerEvent, GeminiToolCall, OpenAiRealtimeAdapter, OpenAiServerEvent,
    OpenAiSessionConfig,
};
pub use error::MediaError;
pub use frame::AudioFrame;
pub use g722::{
    G722_FRAME_20MS_BYTES, G722_FRAME_20MS_SAMPLES, G722_PAYLOAD_TYPE, G722_RTP_CLOCK_RATE,
    G722_SAMPLE_RATE, G722Decoder, G722Encoder,
};
pub use gateway::{
    AgentAudioEvent, AgentControlMessage, AgentTurnState, GatewayError, MultimodalTimeline,
    TimedAgentAudioEvent, TimelineEntry, TimelineEventKind, TranscriptRole, VoiceAgentConfig,
    VoiceAgentPipeline, ms_to_ntp64, ntp64_diff_ms,
};
pub use jitter::AudioJitterBuffer;
pub use mixer::{AudioMixer, AudioMixerConfig, MixedFrame, soft_clip_sample};
pub use neteq::{NetEq, NetEqConfig, NetEqStats, PlayoutDecision};
pub use playout::{
    MultiRoomPlayoutAligner, PlayoutSyncConfig, RoomDuckState, RoomPlayoutSchedule, db_to_linear,
};
pub use processing::{AudioProcessor, Passthrough, ProcessingConfig};
pub use source::{AudioSink, AudioSource, DeviceInfo};
pub use vad::{TurnEvent, TurnFrameMetrics, TurnTakingConfig, TurnTakingDetector};

/// Standard WebRTC / Opus audio sample rate (48 kHz).
pub const SAMPLE_RATE: u32 = 48_000;
/// Samples per 10 ms frame at [`SAMPLE_RATE`] (what AEC3 / audio processing expects).
pub const FRAME_10MS: usize = 480;
/// Samples per 20 ms frame at [`SAMPLE_RATE`] (standard Opus packetization duration).
pub const FRAME_20MS: usize = 960;
