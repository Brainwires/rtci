#[cfg(test)]
mod binding_test;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// How long a channel binding lasts on the server from the ChannelBind that made or refreshed
/// it (RFC 8656 §12).
pub(crate) const BINDING_LIFETIME: Duration = Duration::from_secs(600);
/// How long after a binding expires its channel number may not be bound to another peer
/// address, nor its peer address to another number (RFC 8656 §12).
pub(crate) const BINDING_REUSE_DELAY: Duration = Duration::from_secs(300);
/// The age at which a send on a binding rebinds it.
pub(crate) const BINDING_REFRESH_AGE: Duration = Duration::from_secs(300);

//  Channel number:
//    0x4000 through 0x4FFF: These values are the allowed channel
//    numbers (4,096 possible values).
const MIN_CHANNEL_NUMBER: u16 = 0x4000;
const MAX_CHANNEL_NUMBER: u16 = 0x4fff;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum BindingState {
    Idle,
    Request,
    Ready,
    Refresh,
    /// The server refused the ChannelBind; it is not asked again before `retry_at`.
    Failed,
}

/// Explicit lifecycle phase for a client channel [`Binding`].
///
/// Replaces the parallel `st`, `bound`, `used`, `refreshed_at`, and `retry_at` fields so
/// contradictory states (such as `Ready` with `bound == false`, `Failed` with `retry_at == None`,
/// or `Idle` carrying a stale `retry_at`) are structurally unrepresentable.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum BindingPhase {
    /// No active binding and no ChannelBind in flight.
    Idle,
    /// Initial (or post-expiry) ChannelBind in flight.
    Request,
    /// Confirmed bound at `refreshed_at`; `used` tracks whether data flowed since last bind.
    Ready { refreshed_at: Instant, used: bool },
    /// Live binding (`refreshed_at`) currently refreshing in flight.
    Refresh { refreshed_at: Instant, used: bool },
    /// Server refused the ChannelBind; do not retry before `retry_at`.
    Failed { retry_at: Instant },
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Binding {
    pub(crate) number: u16,
    pub(crate) phase: BindingPhase,
    pub(crate) addr: SocketAddr,
    /// When a ChannelBind for this pair was last sent. The server may hold the binding for
    /// [`BINDING_LIFETIME`] from then, whatever became of the response.
    pub(crate) last_request_at: Option<Instant>,
}

impl Binding {
    /// Whether the server still holds this binding at `now`, by the last ChannelBind it
    /// confirmed.
    pub(crate) fn is_live(&self, now: Instant) -> bool {
        match self.phase {
            BindingPhase::Ready { refreshed_at, .. }
            | BindingPhase::Refresh { refreshed_at, .. } => {
                now.saturating_duration_since(refreshed_at) < BINDING_LIFETIME
            }
            BindingPhase::Idle | BindingPhase::Request | BindingPhase::Failed { .. } => false,
        }
    }

    /// Whether the number and the address are free for another binding at `now`: no ChannelBind
    /// is in flight, and the last one was sent long enough ago that the binding it may have made
    /// expired and the wait after that is over.
    fn is_reusable(&self, now: Instant) -> bool {
        !matches!(
            self.phase,
            BindingPhase::Request | BindingPhase::Refresh { .. }
        ) && self.last_request_at.is_some_and(|at| {
            now.saturating_duration_since(at) >= BINDING_LIFETIME + BINDING_REUSE_DELAY
        })
    }

    pub(crate) fn state(&self) -> BindingState {
        match self.phase {
            BindingPhase::Idle => BindingState::Idle,
            BindingPhase::Request => BindingState::Request,
            BindingPhase::Ready { .. } => BindingState::Ready,
            BindingPhase::Refresh { .. } => BindingState::Refresh,
            BindingPhase::Failed { .. } => BindingState::Failed,
        }
    }

    /// Marks the binding as having carried ChannelData in either direction.
    pub(crate) fn mark_used(&mut self) {
        if let BindingPhase::Ready { used, .. } | BindingPhase::Refresh { used, .. } =
            &mut self.phase
        {
            *used = true;
        }
    }

    /// Clears a `Failed` backoff back to `Idle` once its `retry_at` has passed.
    pub(crate) fn expire_failure(&mut self, now: Instant) {
        if let BindingPhase::Failed { retry_at } = self.phase
            && retry_at <= now
        {
            self.phase = BindingPhase::Idle;
        }
    }

    /// Begins an initial or post-expiry ChannelBind request if currently `Idle` or expired `Ready`.
    /// Returns `true` if a new ChannelBind request should be sent.
    pub(crate) fn begin_request(&mut self, now: Instant) -> bool {
        self.expire_failure(now);
        let stale = matches!(self.phase, BindingPhase::Ready { .. }) && !self.is_live(now);
        if matches!(self.phase, BindingPhase::Idle) || stale {
            self.phase = BindingPhase::Request;
            true
        } else {
            false
        }
    }

    /// Begins a periodic refresh if `Ready`, `used`, and approaching [`BINDING_REFRESH_AGE`].
    pub(crate) fn begin_periodic_refresh(
        &mut self,
        now: Instant,
        sweep_interval: Duration,
    ) -> bool {
        if let BindingPhase::Ready {
            refreshed_at,
            used: true,
        } = self.phase
            && now.saturating_duration_since(refreshed_at) + sweep_interval >= BINDING_REFRESH_AGE
        {
            self.phase = BindingPhase::Refresh {
                refreshed_at,
                used: true,
            };
            true
        } else {
            false
        }
    }

    /// Begins a refresh triggered by sending data on an aging `Ready` binding.
    pub(crate) fn begin_send_refresh(&mut self, now: Instant) -> bool {
        if let BindingPhase::Ready { refreshed_at, used } = self.phase
            && now.saturating_duration_since(refreshed_at) > BINDING_REFRESH_AGE
        {
            self.phase = BindingPhase::Refresh { refreshed_at, used };
            true
        } else {
            false
        }
    }

    /// Reverts an unsent `Refresh` back to `Ready` while preserving its confirmed timestamp.
    pub(crate) fn cancel_refresh(&mut self) {
        if let BindingPhase::Refresh { refreshed_at, used } = self.phase {
            self.phase = BindingPhase::Ready { refreshed_at, used };
        }
    }

    /// Records a successful ChannelBind confirmation at `now`.
    pub(crate) fn mark_bound(&mut self, now: Instant) {
        self.phase = BindingPhase::Ready {
            refreshed_at: now,
            used: false,
        };
    }

    /// Records a refused ChannelBind; retries are suppressed until `retry_at`.
    pub(crate) fn mark_failed(&mut self, retry_at: Instant) {
        self.phase = BindingPhase::Failed { retry_at };
    }

    /// Resets a timed-out ChannelBind back to `Idle`.
    pub(crate) fn mark_timed_out(&mut self) {
        self.phase = BindingPhase::Idle;
    }
}
/// Thread-safe Binding map.
#[derive(Default)]
pub(crate) struct BindingManager {
    chan_map: HashMap<u16, String>,
    addr_map: HashMap<String, Binding>,
    next: u16,
}

impl BindingManager {
    pub(crate) fn new() -> Self {
        BindingManager {
            chan_map: HashMap::new(),
            addr_map: HashMap::new(),
            next: MIN_CHANNEL_NUMBER,
        }
    }

    pub(crate) fn assign_channel_number(&mut self) -> u16 {
        let n = self.next;
        if self.next == MAX_CHANNEL_NUMBER {
            self.next = MIN_CHANNEL_NUMBER;
        } else {
            self.next += 1;
        }
        n
    }

    pub(crate) fn create(&mut self, now: Instant, addr: SocketAddr) -> Option<&Binding> {
        // RFC 8656 section 12 forbids assigning a channel that is still bound.
        let mut available = None;
        for _ in MIN_CHANNEL_NUMBER..=MAX_CHANNEL_NUMBER {
            let candidate = self.assign_channel_number();
            if !self.chan_map.contains_key(&candidate) {
                available = Some(candidate);
                break;
            }
        }
        // Every number is taken: take one whose binding expired at least five minutes ago.
        if available.is_none()
            && let Some(old) = self
                .addr_map
                .values()
                .find(|b| b.is_reusable(now))
                .map(|b| b.number)
        {
            self.delete_by_number(old);
            available = Some(old);
        }
        let number = available?;
        let b = Binding {
            number,
            phase: BindingPhase::Idle,
            addr,
            last_request_at: None,
        };

        self.chan_map.insert(b.number, b.addr.to_string());
        self.addr_map.insert(b.addr.to_string(), b);
        self.addr_map.get(&addr.to_string())
    }

    pub(crate) fn find_by_addr(&self, addr: &SocketAddr) -> Option<&Binding> {
        self.addr_map.get(&addr.to_string())
    }

    pub(crate) fn get_by_addr(&mut self, addr: &SocketAddr) -> Option<&mut Binding> {
        self.addr_map.get_mut(&addr.to_string())
    }

    pub(crate) fn find_by_number(&self, number: u16) -> Option<&Binding> {
        let s = self.chan_map.get(&number)?;
        self.addr_map.get(s)
    }

    pub(crate) fn get_by_number(&mut self, number: u16) -> Option<&mut Binding> {
        let s = self.chan_map.get(&number)?;
        self.addr_map.get_mut(s)
    }

    pub(crate) fn delete_by_addr(&mut self, addr: &SocketAddr) -> bool {
        if let Some(b) = self.addr_map.remove(&addr.to_string()) {
            self.chan_map.remove(&b.number);
            true
        } else {
            false
        }
    }

    pub(crate) fn delete_by_number(&mut self, number: u16) -> bool {
        if let Some(s) = self.chan_map.remove(&number) {
            self.addr_map.remove(&s);
            true
        } else {
            false
        }
    }

    pub(crate) fn size(&self) -> usize {
        self.addr_map.len()
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Binding> {
        self.addr_map.values_mut()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Binding> {
        self.addr_map.values()
    }
}

#[cfg(test)]
mod binding_phase_state_machine_tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn randomized_binding_phase_transitions_preserve_liveness_and_reusability() {
        let mut seed: u64 = 0x7024_b1ad_c0de_4321;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let base = Instant::now();
        let peer = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9000));
        for _ in 0..64 {
            let mut now = base;
            let mut b = Binding {
                number: 0x4000,
                phase: BindingPhase::Idle,
                addr: peer,
                last_request_at: None,
            };

            for _ in 0..60 {
                let dt = Duration::from_secs(next() % 400);
                now += dt;
                match next() % 8 {
                    0 => {
                        if b.begin_request(now) {
                            b.last_request_at = Some(now);
                            assert_eq!(b.state(), BindingState::Request);
                            assert!(!b.is_live(now));
                        }
                    }
                    1 => b.mark_bound(now),
                    2 => b.mark_used(),
                    3 => {
                        if b.begin_periodic_refresh(now, Duration::from_secs(30)) {
                            b.last_request_at = Some(now);
                            assert_eq!(b.state(), BindingState::Refresh);
                        }
                    }
                    4 => {
                        if b.begin_send_refresh(now) {
                            b.last_request_at = Some(now);
                            assert_eq!(b.state(), BindingState::Refresh);
                        }
                    }
                    5 => b.cancel_refresh(),
                    6 => b.mark_failed(now + Duration::from_secs(30)),
                    _ => b.mark_timed_out(),
                }

                // Invariants checked after every single operation:
                match b.phase {
                    BindingPhase::Idle | BindingPhase::Request | BindingPhase::Failed { .. } => {
                        assert!(!b.is_live(now));
                    }
                    BindingPhase::Ready { refreshed_at, .. }
                    | BindingPhase::Refresh { refreshed_at, .. } => {
                        let expected_live =
                            now.saturating_duration_since(refreshed_at) < BINDING_LIFETIME;
                        assert_eq!(b.is_live(now), expected_live);
                    }
                }
                if matches!(
                    b.phase,
                    BindingPhase::Request | BindingPhase::Refresh { .. }
                ) {
                    assert!(!b.is_reusable(now));
                }
            }
        }
    }
}
