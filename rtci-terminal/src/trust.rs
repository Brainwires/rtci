//! Progressive session trust state machine and DTLS channel-bound step-up gate.
//!
//! This module contains no cryptographic primitives (preserving `rtci`'s `rtci-crypto` boundary).
//! Instead, it constructs a canonical 96-byte [`StepUpTranscript`] (`nonce || channel_binding ||
//! action_digest`), enforces single-use nonces, deterministic TTL expiry, DTLS association binding,
//! and delegates signature/WebAuthn verification to a pluggable [`StepUpVerifier`].

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::error::TerminalError;
use crate::protocol::{
    ChallengeId, NodeId, StepUpAssertionPayload, StepUpChallengePayload, SurfaceId, TerminalId,
    TrustTier,
};
use crate::ui::ActionValue;

/// Policy configuration for [`TrustGate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustConfig {
    /// Duration of inactivity after which [`TrustTier::ContinuousPresence`] decays back to
    /// [`TrustTier::Ambient`].
    pub presence_idle_timeout: Duration,
    /// Lifetime of a single-use hardware step-up challenge.
    pub challenge_ttl: Duration,
    /// Maximum simultaneous pending step-up challenges per terminal.
    pub max_pending_challenges_per_terminal: usize,
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            presence_idle_timeout: Duration::from_secs(300),
            challenge_ttl: Duration::from_secs(60),
            max_pending_challenges_per_terminal: 8,
        }
    }
}

/// Canonical 96-byte transcript signed by a terminal's WebAuthn / FIDO2 authenticator:
/// `nonce (32 bytes) || dtls_channel_binding (32 bytes) || action_digest (32 bytes)`.
///
/// The verifier hashes or compares this transcript against the WebAuthn `clientDataJSON.challenge`
/// field, cryptographically binding the biometric/passkey tap to both the exact live DTLS session
/// (RFC 9266 `tls-exporter`) and the exact privileged action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepUpTranscript([u8; 96]);

impl StepUpTranscript {
    /// Constructs the canonical 96-byte transcript from its three 32-byte components.
    #[must_use]
    pub fn new(nonce: [u8; 32], channel_binding: [u8; 32], action_digest: [u8; 32]) -> Self {
        let mut out = [0u8; 96];
        out[0..32].copy_from_slice(&nonce);
        out[32..64].copy_from_slice(&channel_binding);
        out[64..96].copy_from_slice(&action_digest);
        Self(out)
    }

    /// Returns the full 96-byte canonical transcript.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 96] {
        &self.0
    }

    /// Returns the 32-byte server nonce slice.
    #[must_use]
    pub fn nonce(&self) -> &[u8] {
        &self.0[0..32]
    }

    /// Returns the 32-byte RFC 9266 DTLS `tls-exporter` channel-binding slice.
    #[must_use]
    pub fn channel_binding(&self) -> &[u8] {
        &self.0[32..64]
    }

    /// Returns the 32-byte action digest slice.
    #[must_use]
    pub fn action_digest(&self) -> &[u8] {
        &self.0[64..96]
    }
}

/// Privileged action awaiting step-up verification.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingAction {
    /// Surface hosting the invoked control.
    pub surface_id: SurfaceId,
    /// Node identifier of the invoked control.
    pub node_id: NodeId,
    /// Requested control value.
    pub value: ActionValue,
    /// Caller-computed 32-byte digest committing to the canonical action parameters.
    pub action_digest: [u8; 32],
    /// Human-readable description shown to the user before biometric/passkey approval.
    pub action_summary: String,
}

/// Result of evaluating an action against [`TrustGate::authorize_or_challenge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    /// Terminal currently satisfies the required trust tier; execute immediately.
    Authorized,
    /// Terminal needs hardware step-up confirmation; send the challenge over `control`.
    RequiresStepUp(StepUpChallengePayload),
    /// Terminal is at [`TrustTier::Ambient`] and the action requires
    /// [`TrustTier::ContinuousPresence`].
    DeniedInsufficientTrust {
        /// Minimum trust tier required.
        required: TrustTier,
        /// Current effective trust tier of the terminal.
        current: TrustTier,
    },
}

/// Pluggable cryptographic verifier for [`StepUpAssertionPayload`] (e.g., WebAuthn P-256 / Ed25519
/// signature verification implemented by the host application).
pub trait StepUpVerifier {
    /// Verifies `assertion` against the canonical 96-byte channel-bound `transcript`.
    ///
    /// Returns `Ok(())` when the signature, credential ownership, origin/RP-ID, and challenge
    /// binding are valid, or `Err(reason)` otherwise.
    fn verify(
        &self,
        terminal_id: &TerminalId,
        transcript: &StepUpTranscript,
        assertion: &StepUpAssertionPayload,
    ) -> Result<(), String>;
}

/// Default fail-closed [`StepUpVerifier`] used when no hardware verifier is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct RejectAllVerifier;

impl StepUpVerifier for RejectAllVerifier {
    fn verify(
        &self,
        _terminal_id: &TerminalId,
        _transcript: &StepUpTranscript,
        _assertion: &StepUpAssertionPayload,
    ) -> Result<(), String> {
        Err("no step-up cryptographic verifier configured".to_owned())
    }
}

#[derive(Debug, Clone)]
struct SessionTrustState {
    tier: TrustTier,
    last_presence_at: Instant,
    channel_binding: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
struct PendingChallenge {
    terminal_id: TerminalId,
    nonce: [u8; 32],
    channel_binding: [u8; 32],
    expires_at: Instant,
    action: PendingAction,
}

/// Sans-I/O progressive trust state machine and channel-bound WebAuthn step-up gate.
#[derive(Debug, Clone)]
pub struct TrustGate {
    config: TrustConfig,
    sessions: BTreeMap<TerminalId, SessionTrustState>,
    challenges: BTreeMap<ChallengeId, PendingChallenge>,
}

impl TrustGate {
    /// Creates a new trust gate with the supplied policy configuration.
    #[must_use]
    pub fn new(config: TrustConfig) -> Self {
        Self {
            config,
            sessions: BTreeMap::new(),
            challenges: BTreeMap::new(),
        }
    }

    /// Registers or replaces a terminal's trust session.
    ///
    /// Note that sessions never persist at [`TrustTier::HardwareStepUp`]; step-up is always
    /// single-action and capped at [`TrustTier::ContinuousPresence`] for session baseline.
    pub fn register_session(
        &mut self,
        now: Instant,
        terminal_id: TerminalId,
        channel_binding: Option<[u8; 32]>,
        initial_tier: TrustTier,
    ) {
        let clamped_tier = match initial_tier {
            TrustTier::HardwareStepUp => TrustTier::ContinuousPresence,
            other => other,
        };
        // Drop any stale challenges previously belonging to this terminal id.
        self.challenges
            .retain(|_, ch| ch.terminal_id != terminal_id);
        self.sessions.insert(
            terminal_id,
            SessionTrustState {
                tier: clamped_tier,
                last_presence_at: now,
                channel_binding,
            },
        );
    }

    /// Removes a disconnected terminal and invalidates all of its pending challenges.
    pub fn remove_session(&mut self, terminal_id: &TerminalId) {
        self.sessions.remove(terminal_id);
        self.challenges
            .retain(|_, ch| &ch.terminal_id != terminal_id);
    }

    /// Updates a terminal's RFC 9266 DTLS `tls-exporter` channel binding (e.g., after ICE/DTLS
    /// restart). Any pending step-up challenges bound to the old association are invalidated.
    ///
    /// Returns the number of pending challenges invalidated.
    pub fn update_channel_binding(
        &mut self,
        terminal_id: &TerminalId,
        channel_binding: Option<[u8; 32]>,
    ) -> usize {
        if let Some(session) = self.sessions.get_mut(terminal_id) {
            if session.channel_binding == channel_binding {
                return 0;
            }
            session.channel_binding = channel_binding;
        }
        let before = self.challenges.len();
        self.challenges.retain(|_, ch| {
            if &ch.terminal_id != terminal_id {
                return true;
            }
            channel_binding.is_some_and(|cb| cb == ch.channel_binding)
        });
        before.saturating_sub(self.challenges.len())
    }

    /// Elevates a terminal to [`TrustTier::ContinuousPresence`] (e.g., after voice speaker-ID,
    /// face presence, or local phone unlock) and resets its idle-decay clock.
    pub fn elevate_presence(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
    ) -> Result<TrustTier, TerminalError> {
        let session = self
            .sessions
            .get_mut(terminal_id)
            .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.clone()))?;
        session.tier = TrustTier::ContinuousPresence;
        session.last_presence_at = now;
        Ok(session.tier)
    }

    /// Records verified presence activity to keep a [`TrustTier::ContinuousPresence`] session from
    /// decaying.
    pub fn record_activity(&mut self, now: Instant, terminal_id: &TerminalId) {
        if let Some(session) = self.sessions.get_mut(terminal_id)
            && session.tier == TrustTier::ContinuousPresence
        {
            session.last_presence_at = now;
        }
    }

    /// Returns the effective trust tier of `terminal_id` at `now`, accounting for idle decay.
    pub fn effective_tier(
        &self,
        now: Instant,
        terminal_id: &TerminalId,
    ) -> Result<TrustTier, TerminalError> {
        let session = self
            .sessions
            .get(terminal_id)
            .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.clone()))?;
        if session.tier == TrustTier::ContinuousPresence
            && now.saturating_duration_since(session.last_presence_at)
                >= self.config.presence_idle_timeout
        {
            Ok(TrustTier::Ambient)
        } else {
            Ok(session.tier)
        }
    }

    /// Returns the earliest deterministic timeout across idle-decay and challenge-expiry timers.
    #[must_use]
    pub fn poll_timeout(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for session in self.sessions.values() {
            if session.tier == TrustTier::ContinuousPresence {
                let deadline = session.last_presence_at + self.config.presence_idle_timeout;
                earliest = Some(match earliest {
                    Some(cur) => cur.min(deadline),
                    None => deadline,
                });
            }
        }
        for ch in self.challenges.values() {
            earliest = Some(match earliest {
                Some(cur) => cur.min(ch.expires_at),
                None => ch.expires_at,
            });
        }
        earliest
    }

    /// Decays idle sessions back to [`TrustTier::Ambient`] and purges expired challenges.
    ///
    /// Returns `(terminal_id, TrustTier::Ambient)` for every session that decayed.
    pub fn reap_expired(&mut self, now: Instant) -> Vec<(TerminalId, TrustTier)> {
        self.challenges.retain(|_, ch| now < ch.expires_at);
        let mut decayed = Vec::new();
        for (id, session) in &mut self.sessions {
            if session.tier == TrustTier::ContinuousPresence
                && now.saturating_duration_since(session.last_presence_at)
                    >= self.config.presence_idle_timeout
            {
                session.tier = TrustTier::Ambient;
                decayed.push((id.clone(), TrustTier::Ambient));
            }
        }
        decayed
    }

    /// Evaluates whether `terminal_id` can perform an action requiring `required` trust.
    ///
    /// - [`TrustTier::Ambient`]: always authorized for registered sessions.
    /// - [`TrustTier::ContinuousPresence`]: authorized if effective tier is `ContinuousPresence`,
    ///   otherwise returns [`AuthDecision::DeniedInsufficientTrust`].
    /// - [`TrustTier::HardwareStepUp`]: always issues a fresh single-use
    ///   [`StepUpChallengePayload`] bound to the session's RFC 9266 DTLS `channel_binding`.
    ///   Refuses to issue a challenge if no DTLS channel binding is active.
    pub fn authorize_or_challenge(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
        required: TrustTier,
        action: PendingAction,
        challenge_id: ChallengeId,
        nonce: [u8; 32],
    ) -> Result<AuthDecision, TerminalError> {
        // Purge expired challenges before counting capacity.
        self.challenges.retain(|_, ch| now < ch.expires_at);

        let current = self.effective_tier(now, terminal_id)?;
        match required {
            TrustTier::Ambient => Ok(AuthDecision::Authorized),
            TrustTier::ContinuousPresence => {
                if current >= TrustTier::ContinuousPresence {
                    Ok(AuthDecision::Authorized)
                } else {
                    Ok(AuthDecision::DeniedInsufficientTrust { required, current })
                }
            }
            TrustTier::HardwareStepUp => {
                let session = self
                    .sessions
                    .get(terminal_id)
                    .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.clone()))?;
                let channel_binding = session.channel_binding.ok_or_else(|| {
                    TerminalError::StepUpRejected {
                        reason: "cannot issue step-up challenge without an active DTLS RFC 9266 channel binding".to_owned(),
                    }
                })?;

                let pending_count = self
                    .challenges
                    .values()
                    .filter(|ch| &ch.terminal_id == terminal_id)
                    .count();
                if pending_count >= self.config.max_pending_challenges_per_terminal {
                    return Err(TerminalError::TooManyPendingChallenges {
                        limit: self.config.max_pending_challenges_per_terminal,
                    });
                }

                let expires_in_ms =
                    u64::try_from(self.config.challenge_ttl.as_millis()).unwrap_or(u64::MAX);
                let payload = StepUpChallengePayload {
                    challenge_id: challenge_id.clone(),
                    nonce,
                    action_digest: action.action_digest,
                    action_summary: action.action_summary.clone(),
                    expires_in_ms,
                };

                self.challenges.insert(
                    challenge_id,
                    PendingChallenge {
                        terminal_id: terminal_id.clone(),
                        nonce,
                        channel_binding,
                        expires_at: now + self.config.challenge_ttl,
                        action,
                    },
                );

                Ok(AuthDecision::RequiresStepUp(payload))
            }
        }
    }

    /// Verifies a single-use [`StepUpAssertionPayload`] against the pending challenge, live DTLS
    /// channel binding, expiry deadline, `user_verified` flag, and pluggable [`StepUpVerifier`].
    ///
    /// Challenges matched to `terminal_id` are consumed on the first verification attempt to
    /// prevent replay and brute-force attacks.
    pub fn verify_step_up(
        &mut self,
        now: Instant,
        terminal_id: &TerminalId,
        assertion: &StepUpAssertionPayload,
        verifier: &dyn StepUpVerifier,
    ) -> Result<PendingAction, TerminalError> {
        let session = self
            .sessions
            .get(terminal_id)
            .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.clone()))?;
        let current_binding = session.channel_binding;

        // Verify ownership before removing so one terminal cannot burn another terminal's challenge.
        let belongs_to_terminal = self
            .challenges
            .get(&assertion.challenge_id)
            .is_some_and(|ch| &ch.terminal_id == terminal_id);
        if !belongs_to_terminal {
            return Err(TerminalError::UnknownChallenge(
                assertion.challenge_id.clone(),
            ));
        }

        // Single-use: consume immediately.
        let pending = self
            .challenges
            .remove(&assertion.challenge_id)
            .ok_or_else(|| TerminalError::UnknownChallenge(assertion.challenge_id.clone()))?;

        if now >= pending.expires_at {
            return Err(TerminalError::ChallengeExpired(
                assertion.challenge_id.clone(),
            ));
        }

        if current_binding != Some(pending.channel_binding) {
            return Err(TerminalError::ChannelBindingMismatch(
                assertion.challenge_id.clone(),
            ));
        }

        if !assertion.user_verified {
            return Err(TerminalError::StepUpRejected {
                reason: "authenticator did not assert user verification (UV)".to_owned(),
            });
        }

        let transcript = StepUpTranscript::new(
            pending.nonce,
            pending.channel_binding,
            pending.action.action_digest,
        );

        verifier
            .verify(terminal_id, &transcript, assertion)
            .map_err(|reason| TerminalError::StepUpRejected { reason })?;

        Ok(pending.action)
    }

    /// Returns the number of currently pending step-up challenges across all terminals.
    #[must_use]
    pub fn pending_challenge_count(&self) -> usize {
        self.challenges.len()
    }
}
