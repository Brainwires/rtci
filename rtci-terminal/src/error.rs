//! Error types for `rtci-terminal`.

use thiserror::Error;

use crate::protocol::{ChallengeId, NodeId, SurfaceId, TerminalId};

/// Errors produced by `rtci-terminal` protocol codecs and state machines.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TerminalError {
    /// Wire message exceeded [`crate::protocol::MAX_MESSAGE_BYTES`].
    #[error("message size {size} exceeds maximum {max} bytes")]
    MessageTooLarge {
        /// Actual byte length.
        size: usize,
        /// Configured ceiling.
        max: usize,
    },

    /// Wire envelope version is not supported by this implementation.
    #[error("unsupported protocol version {got} (expected {expected})")]
    UnsupportedVersion {
        /// Version received on the wire.
        got: u16,
        /// Version expected by this endpoint.
        expected: u16,
    },

    /// JSON serialization or deserialization failed.
    #[error("wire codec error: {reason}")]
    Codec {
        /// Human-readable diagnostic from `serde_json`.
        reason: String,
    },

    /// A semantic UI tree violated depth, node-count, uniqueness, or numeric bounds.
    #[error("invalid semantic UI surface: {reason}")]
    InvalidSurface {
        /// Explanation of the violated invariant.
        reason: String,
    },

    /// A `UiPatch` could not be applied to the target surface.
    #[error("cannot apply UI patch to surface {surface_id}: {reason}")]
    PatchMismatch {
        /// Target surface identifier.
        surface_id: SurfaceId,
        /// Why the patch failed (revision mismatch or missing node).
        reason: String,
    },

    /// Referenced terminal is not registered in the hub.
    #[error("unknown terminal `{0}`")]
    UnknownTerminal(TerminalId),

    /// Referenced surface does not exist in the surface manager.
    #[error("unknown surface `{0}`")]
    UnknownSurface(SurfaceId),

    /// Referenced node does not exist inside the target surface.
    #[error("unknown node `{node_id}` in surface `{surface_id}`")]
    UnknownNode {
        /// Surface identifier.
        surface_id: SurfaceId,
        /// Node identifier.
        node_id: NodeId,
    },

    /// Action requires a higher trust tier than the terminal currently holds.
    #[error("action requires higher trust tier")]
    InsufficientTrust,

    /// Step-up challenge was unknown, belonged to another terminal, or was already consumed.
    #[error("unknown or already-consumed step-up challenge `{0}`")]
    UnknownChallenge(ChallengeId),

    /// Step-up challenge expired before an assertion arrived.
    #[error("step-up challenge `{0}` expired")]
    ChallengeExpired(ChallengeId),

    /// Step-up challenge was bound to a previous DTLS association (channel binding changed).
    #[error("step-up challenge `{0}` invalidated by DTLS channel binding rotation")]
    ChannelBindingMismatch(ChallengeId),

    /// Step-up cryptographic verifier rejected the assertion.
    #[error("step-up verification failed: {reason}")]
    StepUpRejected {
        /// Reason reported by the verifier.
        reason: String,
    },

    /// Pending step-up challenge table reached its configured capacity.
    #[error("too many pending step-up challenges (limit {limit})")]
    TooManyPendingChallenges {
        /// Maximum simultaneous pending challenges per session.
        limit: usize,
    },
}
