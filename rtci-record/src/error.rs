//! Typed errors returned by `rtci-record` muxers, synchronizers, and segmenting recorders.

use std::io;
use thiserror::Error;

use crate::{AudioCodec, VideoCodec};

/// Convenience result alias for `rtci-record` operations.
pub type Result<T> = std::result::Result<T, RecordError>;

/// Errors returned by `rtci-record` encoders, muxers, timeline synchronizers, and segment sinks.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RecordError {
    /// Underlying I/O error while writing container bytes or segment files.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// Recording or muxing was initialized without any configured video or audio tracks.
    #[error("no audio or video tracks configured")]
    NoTracksConfigured,

    /// Attempted to write media for a track identifier that was not registered.
    #[error("unknown track id: {0}")]
    UnknownTrack(u32),

    /// Attempted to register a track identifier that already exists.
    #[error("duplicate track id: {0}")]
    DuplicateTrack(u32),

    /// Invalid or incomplete codec or track configuration.
    #[error("invalid codec configuration: {0}")]
    InvalidCodecConfig(&'static str),

    /// RTP clock rate must be strictly greater than zero.
    #[error("invalid RTP clock rate: {0}")]
    InvalidClockRate(u32),

    /// Timestamp calculation overflowed or could not be represented in the container.
    #[error("timestamp overflow")]
    TimestampOverflow,

    /// Value cannot be encoded as an EBML variable-length integer (VINT).
    #[error("EBML VINT value out of range: {0}")]
    EbmlValueOutOfRange(u64),

    /// Invalid EBML element identifier or fixed VINT width.
    #[error("invalid EBML encoding parameter: {0}")]
    InvalidEbmlParameter(&'static str),

    /// ISO BMFF box or sample payload exceeded the 32-bit box size limit.
    #[error("ISO BMFF box size overflow: {0} bytes")]
    BoxSizeOverflow(usize),

    /// Attempted to push media to or finish a muxer/recorder that has already been finalized.
    #[error("muxer or recorder has already been finalized")]
    AlreadyFinalized,

    /// The selected container format does not support the configured video codec.
    #[error("unsupported video codec {0:?} for container format")]
    UnsupportedCodec(VideoCodec),

    /// The selected container format does not support the configured audio codec.
    #[error("unsupported audio codec {0:?} for container format")]
    UnsupportedAudioCodec(AudioCodec),

    /// Track number is outside the valid 1-based range for the container.
    #[error("invalid track number: {0}")]
    InvalidTrackNumber(u32),

    /// Frame payload is invalid (for example, empty or exceeding container block limits).
    #[error("invalid frame payload: {0}")]
    InvalidFramePayload(&'static str),

    /// Compliance audit log verification or serialization error.
    #[error("compliance audit error: {0}")]
    Audit(#[from] crate::compliance::AuditError),

    /// Referenced participant identifier is not registered in a multi-track session.
    #[error("unknown participant: {0}")]
    UnknownParticipant(String),

    /// Attempted to register a participant identifier that already exists.
    #[error("duplicate participant: {0}")]
    DuplicateParticipant(String),

    /// Referenced RTP SSRC is not registered in a multi-track session.
    #[error("unknown SSRC: {0}")]
    UnknownSsrc(u32),

    /// Attempted to register an RTP SSRC already bound to a participant.
    #[error("duplicate SSRC: {0}")]
    DuplicateSsrc(u32),

    /// Invalid HLS / LL-HLS packager configuration.
    #[error("invalid HLS configuration: {0}")]
    InvalidHlsConfig(&'static str),

    /// Invalid caption, WebVTT, CEA-608/708 SEI, or caption JSON format.
    #[error("invalid caption format: {0}")]
    InvalidCaptionFormat(&'static str),
}
