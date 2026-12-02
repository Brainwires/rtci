//! RFC 7675 (consent freshness), read from the wire and the agent's events in virtual time.

use std::time::{Duration, Instant};

use sansio::Protocol;
use stun::attributes::{ATTR_USE_CANDIDATE, ATTR_USERNAME};

use super::agent_rfc8445_test::*;
use super::*;
use crate::attributes::control::AttrControlling;
use crate::attributes::priority::PriorityAttr;
use crate::attributes::use_candidate::UseCandidateAttr;

/// What happened while the agent's timer ran: Binding requests it sent (when, what, where to)
/// and its connection states (when, which).
#[derive(Default)]
struct Trace {
    requests: Vec<(Instant, Message, SocketAddr)>,
    states: Vec<(Instant, ConnectionState)>,
    /// When the media path went away (consent expired), if it did. The agent is `Failed` then
    /// or, within the PAC timer, when the timer expires (W3C webrtc-pc 5.6.4).
    lost: Option<Instant>,
    /// The selected pair changes it announced (when, to which remote address).
    pair_changes: Vec<(Instant, SocketAddr)>,
}

/// Runs the agent's timer from `from` to `until`, waking it exactly when it asks to be woken.
/// A Binding request is answered (success, signed with the peer's password) when `answer`
/// says so.
fn run_traced(
    a: &mut Agent,
    from: Instant,
    until: Instant,
    mut answer: impl FnMut(Instant, &Message) -> bool,
) -> Trace {
    run_traced_to(a, from, until, |at, m, _| answer(at, m))
}

/// [`run_traced`] whose `answer` also sees where the request went.
fn run_traced_to(
    a: &mut Agent,
    from: Instant,
    until: Instant,
    mut answer: impl FnMut(Instant, &Message, SocketAddr) -> bool,
) -> Trace {
    let mut trace = Trace::default();
    let mut now = from;
    loop {
        let had_path = a.media_path().is_some();
        a.handle_timeout(now).unwrap();
        if had_path && a.media_path().is_none() {
            trace.lost.get_or_insert(now);
        }
        while let Some(t) = a.poll_write() {
            let mut m = Message {
                raw: t.message.to_vec(),
                ..Message::default()
            };
            m.decode().unwrap();
            if m.typ != BINDING_REQUEST {
                continue;
            }
            if answer(now, &m, t.transport.peer_addr) {
                let response = peer_response(BINDING_SUCCESS, m.transaction_id, addr(LOCAL), None);
                let _ = deliver(a, now, &response, &t.transport.peer_addr.to_string());
            }
            trace.requests.push((t.now, m, t.transport.peer_addr));
        }
        while let Some(e) = a.poll_event() {
            match e.event {
                Event::ConnectionStateChange(s) => trace.states.push((e.now, s)),
                Event::SelectedCandidatePairChange(_, remote) => {
                    trace.pair_changes.push((e.now, remote.addr()));
                }
                _ => {}
            }
        }
        match a.poll_timeout() {
            Some(next) if next <= until => now = next.max(now + Duration::from_micros(1)),
            _ => return trace,
        }
    }
}

/// A connected controlling agent (one pair, `LOCAL` to `REMOTE_A`) and the instant it is at.
fn connected(config: AgentConfig) -> (Agent, Instant) {
    let start = Instant::now();
    let mut a = started_agent(start, config, &[REMOTE_A]);
    let now = start + Duration::from_millis(500);
    run_traced(&mut a, start, now, |_, _| true);
    assert_eq!(a.state(), ConnectionState::Connected);
    assert!(a.get_selected_candidate_pair().is_some());
    (a, now)
}

fn intervals(trace: &Trace) -> Vec<Duration> {
    trace
        .requests
        .windows(2)
        .map(|w| w[1].0.duration_since(w[0].0))
        .collect()
}

/// Section 5.1: each interval between consent checks is 0.8 to 1.2 times the period, 5 seconds
/// by default (4 to 6 seconds), randomized; each check is a new transaction; an agent whose
/// checks are answered is never Disconnected between two of them.
#[test]
fn test_consent_checks_are_four_to_six_seconds_apart_and_randomized() {
    let (mut a, now) = connected(config(true));
    let trace = run_traced(&mut a, now, now + Duration::from_secs(600), |_, _| true);

    let gaps = intervals(&trace);
    assert!(
        (100..=150).contains(&trace.requests.len()),
        "{} consent checks in 600 s",
        trace.requests.len()
    );
    let (min, max) = (gaps.iter().min().unwrap(), gaps.iter().max().unwrap());
    assert!(*min >= Duration::from_secs(4), "shortest interval {min:?}");
    assert!(*max <= Duration::from_secs(6), "longest interval {max:?}");
    assert!(
        *max - *min > Duration::from_millis(500),
        "intervals are not randomized: {min:?} to {max:?}"
    );
    let mut ids: Vec<_> = trace
        .requests
        .iter()
        .map(|(_, m, _)| m.transaction_id)
        .collect();
    ids.sort_by_key(|id| id.0);
    ids.dedup();
    assert_eq!(
        ids.len(),
        trace.requests.len(),
        "a transaction id was reused"
    );
    assert!(
        trace
            .requests
            .iter()
            .all(|(_, _, to)| *to == addr(REMOTE_A))
    );
    assert!(trace.states.is_empty(), "state changed: {:?}", trace.states);
}

/// Section 5.1: "Implementations MUST NOT set the period between checks to less than 4
/// seconds." A shorter configured period is raised.
#[test]
fn test_a_consent_period_under_the_minimum_is_raised() {
    for period in [Duration::from_millis(100), Duration::from_secs(4)] {
        let (mut a, now) = connected(AgentConfig {
            keepalive_interval: Some(period),
            ..config(true)
        });
        let trace = run_traced(&mut a, now, now + Duration::from_secs(120), |_, _| true);
        let gaps = intervals(&trace);
        assert!(gaps.len() >= 15);
        assert!(
            gaps.iter().all(|gap| *gap >= Duration::from_secs(4)),
            "period {period:?}: {:?}",
            gaps.iter().min()
        );
    }
}

/// Section 5.1: consent expires 30 seconds after the last valid response, and no configuration
/// stretches that: not long timeouts, not a zero `failed_timeout`.
#[test]
fn test_consent_expires_after_thirty_seconds_whatever_the_timeouts() {
    for (disconnected, failed) in [
        (Duration::from_secs(5), Duration::ZERO),
        (Duration::from_secs(3600), Duration::from_secs(3600)),
    ] {
        let (mut a, now) = connected(AgentConfig {
            disconnected_timeout: Some(disconnected),
            failed_timeout: Some(failed),
            ..config(true)
        });
        // No candidate is to come: consent that expires fails the agent (W3C webrtc-pc 5.6.4).
        a.set_local_gathering_complete();
        a.set_remote_end_of_candidates();
        let last_consent = a.remote_candidates[0].last_consent().unwrap();
        // The peer goes away.
        let trace = run_traced(&mut a, now, now + Duration::from_secs(120), |_, _| false);
        let lost_at = trace.lost.expect("consent expires");
        assert_eq!(
            lost_at.duration_since(last_consent),
            Duration::from_secs(30)
        );
        assert_eq!(a.state(), ConnectionState::Failed);
        assert!(a.media_path().is_none(), "nothing is sent without consent");
        // "All outstanding STUN consent transactions [...] MUST be discarded".
        assert!(a.pending_binding_requests.is_empty());
        // Consent checks were made, once each, until then.
        assert!(trace.requests.len() >= 4);
        assert!(a.poll_timeout().is_none());
    }
}

/// A shorter configured sum fails the agent sooner than 30 seconds.
#[test]
fn test_shorter_timeouts_fail_a_silent_pair_sooner() {
    let (mut a, now) = connected(AgentConfig {
        disconnected_timeout: Some(Duration::from_secs(5)),
        failed_timeout: Some(Duration::from_secs(7)),
        ..config(true)
    });
    a.set_local_gathering_complete();
    a.set_remote_end_of_candidates();
    let last_consent = a.remote_candidates[0].last_consent().unwrap();
    let trace = run_traced(&mut a, now, now + Duration::from_secs(60), |_, _| false);
    let lost_at = trace.lost.expect("consent expires");
    assert_eq!(
        lost_at.duration_since(last_consent),
        Duration::from_secs(12)
    );
    assert_eq!(a.state(), ConnectionState::Failed, "{:?}", trace.states);
}

/// The agent is Disconnected when a consent request has gone unanswered for
/// `disconnected_timeout`, and Connected again when a later one is answered.
#[test]
fn test_disconnected_after_an_unanswered_consent_request_and_back() {
    let (mut a, now) = connected(config(true));
    let silent_from = now + Duration::from_secs(20);
    let silent_until = silent_from + Duration::from_secs(14);
    let trace = run_traced(&mut a, now, now + Duration::from_secs(60), |at, _| {
        at < silent_from || at >= silent_until
    });

    let first_unanswered = trace
        .requests
        .iter()
        .map(|(at, _, _)| *at)
        .find(|at| *at >= silent_from)
        .unwrap();
    assert_eq!(trace.states.len(), 2, "{:?}", trace.states);
    assert_eq!(trace.states[0].1, ConnectionState::Disconnected);
    assert_eq!(
        trace.states[0].0.duration_since(first_unanswered),
        Duration::from_secs(5)
    );
    assert_eq!(trace.states[1].1, ConnectionState::Connected);
    assert!(trace.states[1].0 >= silent_until);
    assert!(a.media_path().is_some());
}

/// A controlled agent connected through the pair data goes on before the nomination (RFC 8445
/// Section 12.1, `send_data_before_nomination`): one pair, `LOCAL` to `REMOTE_A`, the W3C
/// selected pair, not nominated (the peer never nominates it).
fn connected_before_the_nomination() -> (Agent, Instant) {
    let start = Instant::now();
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        ..config(false)
    };
    let mut a = started_agent(start, cfg, &[REMOTE_A]);
    let now = start + Duration::from_millis(500);
    run_traced(&mut a, start, now, |_, _| true);
    assert_eq!(a.state(), ConnectionState::Connected);
    assert!(a.get_selected_candidate_pair().is_some());
    assert!(a.get_nominated_candidate_pair().is_none());
    (a, now)
}

/// The agent connected through a nominated pair (`true`) or through the pair data goes on
/// before the nomination (`false`).
fn connected_either_way(nominated: bool) -> (Agent, Instant) {
    if nominated {
        connected(config(true))
    } else {
        connected_before_the_nomination()
    }
}

/// The instant of the last request answered before `silent_from` (the last consent), and of
/// the first one left unanswered from then on.
fn last_answered_and_first_unanswered(trace: &Trace, silent_from: Instant) -> (Instant, Instant) {
    let last = trace
        .requests
        .iter()
        .map(|(at, _, _)| *at)
        .rfind(|at| *at < silent_from)
        .expect("a consent request was answered");
    let first = trace
        .requests
        .iter()
        .map(|(at, _, _)| *at)
        .find(|at| *at >= silent_from)
        .expect("a consent request went unanswered");
    (last, first)
}

/// RFC 7675 Section 5.1 and W3C webrtc-pc 5.6.4 hold for the pair data goes on, nominated or
/// not: the path goes dark, the agent is `Disconnected` `disconnected_timeout` (5 s) after the
/// first unanswered consent request, and `Failed` as consent expires, 30 seconds after the
/// last response, at the same instants for the pair in use before the nomination as for a
/// nominated one. (Before, the early pair never reported `Disconnected`: it went `Checking`
/// at the expiry and failed only by the checking timer, 30 seconds after that.)
#[test]
fn test_the_pair_in_use_before_the_nomination_loses_consent_as_a_nominated_pair_does() {
    for nominated in [true, false] {
        let (mut a, now) = connected_either_way(nominated);
        a.set_local_gathering_complete();
        a.set_remote_end_of_candidates();
        // Past the PAC timer (39.5 s, RFC 8863): consent that expires fails the agent at once.
        let silent_from = now + Duration::from_secs(40);
        let trace = run_traced(
            &mut a,
            now,
            silent_from + Duration::from_secs(120),
            |at, _| at < silent_from,
        );
        let (last_consent, first_unanswered) =
            last_answered_and_first_unanswered(&trace, silent_from);
        // The transitions once the path is dark (the nominated form is `Completed` before it,
        // the indications being in).
        let after_dark: Vec<_> = trace
            .states
            .iter()
            .copied()
            .filter(|(at, _)| *at >= silent_from)
            .collect();
        assert_eq!(
            after_dark,
            vec![
                (
                    first_unanswered + Duration::from_secs(5),
                    ConnectionState::Disconnected
                ),
                (
                    last_consent + Duration::from_secs(30),
                    ConnectionState::Failed
                ),
            ],
            "nominated: {nominated}"
        );
        assert_eq!(
            trace.lost,
            Some(last_consent + Duration::from_secs(30)),
            "nominated: {nominated}"
        );
        assert!(a.media_path().is_none(), "nothing is sent without consent");
        assert!(a.get_selected_candidate_pair().is_none());
        // "All outstanding STUN consent transactions [...] MUST be discarded".
        assert!(a.pending_binding_requests.is_empty());
        assert!(a.poll_timeout().is_none());
    }
}

/// Consent requests on the pair in use before the nomination that go unanswered for
/// `disconnected_timeout` make the agent `Disconnected`, and an answered one `Connected`
/// again, as on a nominated pair; the pair stays the one data goes on.
#[test]
fn test_the_pair_in_use_before_the_nomination_is_disconnected_and_back_as_a_nominated_pair_is() {
    for nominated in [true, false] {
        let (mut a, now) = connected_either_way(nominated);
        let silent_from = now + Duration::from_secs(20);
        let silent_until = silent_from + Duration::from_secs(14);
        let trace = run_traced(&mut a, now, now + Duration::from_secs(60), |at, _| {
            at < silent_from || at >= silent_until
        });
        let (_, first_unanswered) = last_answered_and_first_unanswered(&trace, silent_from);
        assert_eq!(
            trace.states.len(),
            2,
            "nominated {nominated}: {:?}",
            trace.states
        );
        assert_eq!(trace.states[0].1, ConnectionState::Disconnected);
        assert_eq!(
            trace.states[0].0.duration_since(first_unanswered),
            Duration::from_secs(5),
            "nominated: {nominated}"
        );
        assert_eq!(trace.states[1].1, ConnectionState::Connected);
        assert!(trace.states[1].0 >= silent_until);
        assert!(a.media_path().is_some());
        assert_eq!(a.get_nominated_candidate_pair().is_some(), nominated);
    }
}

/// W3C webrtc-pc 5.6.4, "connected": consent that fails on the connection in use with no
/// other successful pair "transitions to "checking" (if there are candidate pairs remaining
/// to be checked)". Before the nomination a pair still being checked may yet be nominated
/// (RFC 8445 Section 8.1.1), so the agent is `Checking` at the expiry, not `Failed`.
#[test]
fn test_the_pair_in_use_before_the_nomination_expiring_with_a_pair_left_to_check_is_checking() {
    let (mut a, now) = connected_before_the_nomination();
    a.set_local_gathering_complete();
    let silent_from = now + Duration::from_secs(40);
    let first = run_traced(
        &mut a,
        now,
        silent_from + Duration::from_secs(20),
        |at, _| at < silent_from,
    );
    // A new remote candidate: its pair is being checked when consent on the first expires.
    let added = silent_from + Duration::from_secs(20);
    a.add_remote_candidate(host(addr(REMOTE_B))).unwrap();
    a.set_remote_end_of_candidates();
    let second = run_traced(&mut a, added, added + Duration::from_secs(20), |_, _| false);
    let (last_consent, _) = last_answered_and_first_unanswered(&first, silent_from);
    let expiry = last_consent + Duration::from_secs(30);
    assert!(
        expiry > added,
        "the new pair is checked when consent expires"
    );
    assert_eq!(
        second.lost,
        Some(expiry),
        "no data once consent has expired"
    );
    assert_eq!(
        second.states.first(),
        Some(&(expiry, ConnectionState::Checking)),
        "{:?}",
        second.states
    );
}

/// A controlled agent connected before the nomination (as `connected_before_the_nomination`)
/// with two valid pairs: `LOCAL` to `REMOTE_A`, the one data goes on (its remote candidate has
/// the higher priority), and `LOCAL` to `REMOTE_B`, valid too.
fn two_pairs_before_the_nomination() -> (Agent, Instant) {
    let start = Instant::now();
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        ..config(false)
    };
    let mut a = bare_agent(start, cfg);
    a.add_remote_candidate(host_with_priority(addr(REMOTE_A), 2_130_706_431))
        .unwrap();
    a.add_remote_candidate(host_with_priority(addr(REMOTE_B), 2_130_706_175))
        .unwrap();
    a.start_connectivity_checks(start, false, REMOTE_UFRAG.to_owned(), REMOTE_PWD.to_owned())
        .unwrap();
    let now = start + Duration::from_millis(500);
    let trace = run_traced(&mut a, start, now, |_, _| true);
    assert_eq!(a.state(), ConnectionState::Connected);
    assert!(a.get_nominated_candidate_pair().is_none());
    assert_eq!(
        a.get_selected_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_A))
    );
    assert_eq!(
        a.candidate_pairs.iter().filter(|p| p.valid).count(),
        2,
        "both pairs are valid"
    );
    assert_eq!(
        trace.pair_changes.last().map(|(_, to)| *to),
        Some(addr(REMOTE_A))
    );
    (a, now)
}

/// The instants of the consent requests sent to `to`.
fn requests_to(trace: &Trace, to: &str) -> Vec<Instant> {
    trace
        .requests
        .iter()
        .filter(|(_, _, dest)| *dest == addr(to))
        .map(|(at, _, _)| *at)
        .collect()
}

/// RFC 8445 Section 12.1 ("An ICE agent MAY send data on any valid pair before selected pairs
/// have been produced for the data stream") and W3C webrtc-pc 5.6.4 ("connected" is left only
/// when consent fails "on the connection in use, and there are no other successful candidate
/// pairs available"): the pair data goes on before the nomination goes silent, and at the
/// instant the agent would be `Disconnected` (5 s after the first unanswered consent request)
/// data moves to the other valid pair whose consent has not expired, announced as the new
/// selected pair; the agent stays `Connected`, the new pair's consent is checked at once and
/// kept, and nothing more goes to the silent one. libwebrtc moves when its selected
/// connection stops being writable (`BasicIceController::SortAndSwitchConnection`). Before,
/// data stayed on the silent pair until its consent expired, about 25 seconds later.
#[test]
fn test_the_pair_in_use_before_the_nomination_moves_to_another_valid_pair_when_silent() {
    let (mut a, now) = two_pairs_before_the_nomination();
    // Early enough that the other pair's consent (from its check, before `now`) is still fresh
    // when the first one is left.
    let silent_from = now + Duration::from_secs(10);
    let until = now + Duration::from_secs(60);
    let trace = run_traced_to(&mut a, now, until, |at, _, to| {
        to != addr(REMOTE_A) || at < silent_from
    });
    let to_a = requests_to(&trace, REMOTE_A);
    let last_consent = *to_a.iter().rfind(|at| **at < silent_from).unwrap();
    let first_unanswered = *to_a.iter().find(|at| **at >= silent_from).unwrap();
    let switched_at = first_unanswered + Duration::from_secs(5);

    assert_eq!(
        trace.pair_changes,
        vec![(switched_at, addr(REMOTE_B))],
        "one change, at the instant the agent would be disconnected"
    );
    assert!(
        last_consent + Duration::from_secs(30) - switched_at >= Duration::from_secs(19),
        "the move comes long before the expiry"
    );
    assert!(
        trace.states.is_empty(),
        "the agent stays connected: {:?}",
        trace.states
    );
    assert_eq!(a.state(), ConnectionState::Connected);
    assert!(trace.lost.is_none());
    // Data goes on the new pair, still before the nomination.
    let path = a.media_path().expect("a path for data");
    assert_eq!(path.peer_addr, addr(REMOTE_B));
    assert_eq!(path.local_addr, addr(LOCAL));
    assert_eq!(
        a.get_selected_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_B))
    );
    assert!(a.get_nominated_candidate_pair().is_none());
    // Its consent is checked every 4 to 6 seconds, as a backup before the move
    // (`backup_keepalive`) and as the pair in use after it, with no gap or burst at the move;
    // the silent pair is not checked any more.
    let to_b = requests_to(&trace, REMOTE_B);
    assert!(
        to_b.first().is_some_and(|first| *first < switched_at),
        "{to_b:?}"
    );
    assert!(
        to_b.iter().filter(|at| **at >= switched_at).count() >= 6,
        "{to_b:?}"
    );
    assert!(
        to_b.windows(2).all(|w| {
            let gap = w[1].duration_since(w[0]);
            gap >= Duration::from_secs(4) && gap <= Duration::from_secs(6)
        }),
        "{to_b:?}"
    );
    assert!(
        to_a.iter().all(|at| *at < switched_at),
        "consent requests on the silent pair after the move: {to_a:?}"
    );
}

/// With no other valid pair whose consent is fresh (the other pair went dark from the start:
/// its consent, from its check, expired before the first went silent, its backup consent
/// requests unanswered), the pair in use stays and the agent is `Disconnected` 5 s after the
/// first unanswered consent request and `Failed` as consent expires, as with a single pair
/// (S10's behaviour): no pair change. The dark backup is checked only while its consent lasts.
#[test]
fn test_the_pair_in_use_before_the_nomination_stays_when_no_other_pair_has_consent() {
    let (mut a, now) = two_pairs_before_the_nomination();
    a.set_local_gathering_complete();
    a.set_remote_end_of_candidates();
    // Past the other pair's consent expiry and the PAC timer (39.5 s, RFC 8863).
    let silent_from = now + Duration::from_secs(40);
    let trace = run_traced_to(
        &mut a,
        now,
        silent_from + Duration::from_secs(120),
        |at, _, to| to == addr(REMOTE_A) && at < silent_from,
    );
    let to_a = requests_to(&trace, REMOTE_A);
    let last_consent = *to_a.iter().rfind(|at| **at < silent_from).unwrap();
    let first_unanswered = *to_a.iter().find(|at| **at >= silent_from).unwrap();
    assert!(trace.pair_changes.is_empty(), "{:?}", trace.pair_changes);
    // B's consent came from its check, before `now`: it expired by `now + 30 s`.
    let to_b = requests_to(&trace, REMOTE_B);
    assert!(
        !to_b.is_empty(),
        "the backup is checked while it has consent"
    );
    assert!(
        to_b.iter().all(|at| *at < now + Duration::from_secs(30)),
        "no consent request on a backup whose consent has expired: {to_b:?}"
    );
    let after_dark: Vec<_> = trace
        .states
        .iter()
        .copied()
        .filter(|(at, _)| *at >= silent_from)
        .collect();
    assert_eq!(
        after_dark,
        vec![
            (
                first_unanswered + Duration::from_secs(5),
                ConnectionState::Disconnected
            ),
            (
                last_consent + Duration::from_secs(30),
                ConnectionState::Failed
            ),
        ]
    );
    assert!(a.media_path().is_none(), "nothing is sent without consent");
}

const REMOTE_C: &str = "192.168.0.5:4000";
const REMOTE_D: &str = "192.168.0.6:5000";
/// Remote host priorities, highest first: `REMOTE_A`'s pair is the best.
const PRIORITY_A: u32 = 2_130_706_431;
const PRIORITY_B: u32 = 2_130_706_175;
const PRIORITY_C: u32 = 2_130_705_919;
const PRIORITY_D: u32 = 2_130_705_663;

/// An agent configured by `cfg` (`send_data_before_nomination` or not) with one pair per
/// remote host candidate of `remotes` (address, priority), every check answered for a second:
/// all of them valid, none nominated.
fn valid_pairs_before_the_nomination(
    cfg: AgentConfig,
    remotes: &[(&str, u32)],
) -> (Agent, Instant) {
    let start = Instant::now();
    let controlling = cfg.is_controlling;
    let early_data = cfg.send_data_before_nomination;
    let mut a = bare_agent(start, cfg);
    for (remote, priority) in remotes {
        a.add_remote_candidate(host_with_priority(addr(remote), *priority))
            .unwrap();
    }
    a.start_connectivity_checks(
        start,
        controlling,
        REMOTE_UFRAG.to_owned(),
        REMOTE_PWD.to_owned(),
    )
    .unwrap();
    let now = start + Duration::from_secs(1);
    run_traced(&mut a, start, now, |_, _| true);
    assert!(a.get_nominated_candidate_pair().is_none());
    assert_eq!(
        a.candidate_pairs.iter().filter(|p| p.valid).count(),
        remotes.len(),
        "every pair is valid"
    );
    if early_data {
        assert_eq!(a.state(), ConnectionState::Connected);
        assert_eq!(
            a.get_selected_candidate_pair().map(|(_, r)| r.addr()),
            Some(addr(remotes[0].0)),
            "data goes on the best pair"
        );
    }
    (a, now)
}

/// The nominations (requests with USE-CANDIDATE) in `trace`: when, and where to.
fn nominations(trace: &Trace) -> Vec<(Instant, SocketAddr)> {
    trace
        .requests
        .iter()
        .filter(|(_, m, _)| m.contains(ATTR_USE_CANDIDATE))
        .map(|(at, _, to)| (*at, *to))
        .collect()
}

/// Every two consecutive instants are 4 to 6 seconds apart (RFC 7675 Section 5.1).
fn four_to_six_seconds_apart(at: &[Instant]) -> bool {
    at.windows(2).all(|w| {
        let gap = w[1].duration_since(w[0]);
        gap >= Duration::from_secs(4) && gap <= Duration::from_secs(6)
    })
}

/// The pair data moves to is never one found silent (RFC 7675 Section 5.1, W3C webrtc-pc
/// 5.6.4): A in use, B a backup whose consent requests go unanswered (B dark), C a healthy
/// backup. A goes silent while B's consent, from its check, has not formally expired; at the
/// instant the agent would be `Disconnected` data moves to C, not to B of higher priority (the
/// same evidence as the nomination's, `consent_lost_evidence`).
#[test]
fn test_the_pair_in_use_before_the_nomination_moves_past_a_backup_found_silent() {
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        ..config(false)
    };
    let (mut a, now) = valid_pairs_before_the_nomination(
        cfg,
        &[
            (REMOTE_A, PRIORITY_A),
            (REMOTE_B, PRIORITY_B),
            (REMOTE_C, PRIORITY_C),
        ],
    );
    let silent_from = now + Duration::from_secs(10);
    let trace = run_traced_to(&mut a, now, now + Duration::from_secs(25), |at, _, to| {
        to == addr(REMOTE_C) || (to == addr(REMOTE_A) && at < silent_from)
    });
    let to_a = requests_to(&trace, REMOTE_A);
    let first_unanswered = *to_a.iter().find(|at| **at >= silent_from).unwrap();
    let switched_at = first_unanswered + Duration::from_secs(5);
    let to_b = requests_to(&trace, REMOTE_B);
    assert!(
        to_b.first()
            .is_some_and(|first| *first + Duration::from_secs(5) <= switched_at),
        "the precondition: a request to B went unanswered for 5 s by the move: {to_b:?}"
    );
    assert!(
        switched_at < now + Duration::from_secs(29),
        "the precondition: B's consent, from its check, has not expired at the move"
    );
    assert_eq!(
        trace.pair_changes,
        vec![(switched_at, addr(REMOTE_C))],
        "data moves to the healthy backup"
    );
    assert!(
        trace.states.is_empty(),
        "the agent stays connected: {:?}",
        trace.states
    );
    assert_eq!(a.media_path().map(|p| p.peer_addr), Some(addr(REMOTE_C)));
}

/// With the only backup found silent (its consent requests unanswered, its consent not
/// formally expired), the pair in use going silent has nothing to move to: the agent is
/// `Disconnected` 5 s after the first unanswered request, as with a single pair (S10), and data
/// stays on A rather than going to the dark backup.
#[test]
fn test_the_pair_in_use_before_the_nomination_stays_when_the_only_backup_is_found_silent() {
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        ..config(false)
    };
    let (mut a, now) =
        valid_pairs_before_the_nomination(cfg, &[(REMOTE_A, PRIORITY_A), (REMOTE_B, PRIORITY_B)]);
    let silent_from = now + Duration::from_secs(10);
    let trace = run_traced_to(&mut a, now, now + Duration::from_secs(25), |at, _, to| {
        to == addr(REMOTE_A) && at < silent_from
    });
    let to_a = requests_to(&trace, REMOTE_A);
    let first_unanswered = *to_a.iter().find(|at| **at >= silent_from).unwrap();
    let disconnected_at = first_unanswered + Duration::from_secs(5);
    assert!(
        disconnected_at < now + Duration::from_secs(29),
        "the precondition: B's consent, from its check, has not expired"
    );
    assert!(
        !requests_to(&trace, REMOTE_B).is_empty(),
        "the precondition: B was checked, unanswered"
    );
    assert!(trace.pair_changes.is_empty(), "{:?}", trace.pair_changes);
    assert_eq!(
        trace.states,
        vec![(disconnected_at, ConnectionState::Disconnected)]
    );
    assert_eq!(a.media_path().map(|p| p.peer_addr), Some(addr(REMOTE_A)));
}

/// RFC 8445 Section 8.1.1 leaves the choice of the valid pair to nominate to the controlling
/// agent; RFC 7675 Section 5.1 sends nothing on a 5-tuple without consent. A controlling agent
/// sending data before the nomination (two valid pairs, the nomination held back by a 30 s
/// host acceptance wait) moved off the better pair when it went silent (S16); when it
/// nominates, it nominates the pair it moved to, not the silent one of higher priority. Before,
/// it nominated the best valid pair whatever its consent: the nomination went unanswered and
/// the agent failed (by default, Section 7.2.5.3.4) or tried the next pair 30 s later.
#[test]
fn test_the_controlling_agent_nominates_a_pair_with_consent_not_the_one_left_silent() {
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        host_acceptance_min_wait: Some(Duration::from_secs(30)),
        ..config(true)
    };
    let (mut a, now) =
        valid_pairs_before_the_nomination(cfg, &[(REMOTE_A, PRIORITY_A), (REMOTE_B, PRIORITY_B)]);
    let silent_from = now + Duration::from_secs(10);
    let trace = run_traced_to(&mut a, now, now + Duration::from_secs(60), |at, _, to| {
        to != addr(REMOTE_A) || at < silent_from
    });
    let moved = trace
        .pair_changes
        .first()
        .copied()
        .expect("the precondition: data moved off the silent pair");
    assert_eq!(moved.1, addr(REMOTE_B));
    let to_a = requests_to(&trace, REMOTE_A);
    let last_consent_a = *to_a.iter().rfind(|at| **at < silent_from).unwrap();
    let sent = nominations(&trace);
    let first = sent.first().expect("a nomination").0;
    assert!(
        first > moved.0,
        "the precondition: nominated after the move"
    );
    assert!(
        first < last_consent_a + Duration::from_secs(30),
        "the precondition: the silent pair's consent has not expired when the nomination goes"
    );
    assert!(
        sent.iter().all(|(_, to)| *to == addr(REMOTE_B)),
        "the silent pair is nominated: {sent:?}"
    );
    assert_eq!(
        a.get_nominated_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_B))
    );
    assert!(
        trace.states.is_empty(),
        "the agent stays connected: {:?}",
        trace.states
    );
}

/// A pair whose consent requests went unanswered is not nominated either, though it was never
/// left: three valid pairs A > B > C, data on A, B dark from the start (its backup consent
/// requests unanswered, its consent expired 30 s after its check), C answered. A goes silent at
/// 40 s and data moves to C (B's consent has expired, so it cannot take A's place); at 60 s
/// the nomination goes to C, not to B, whose requests went unanswered (RFC 7675 Section 5.1),
/// nor to A, left silent (RFC 8445 Section 8.1.1: the controlling agent picks the pair).
#[test]
fn test_the_controlling_agent_does_not_nominate_a_pair_whose_consent_requests_went_unanswered() {
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        host_acceptance_min_wait: Some(Duration::from_secs(60)),
        ..config(true)
    };
    let (mut a, now) = valid_pairs_before_the_nomination(
        cfg,
        &[
            (REMOTE_A, PRIORITY_A),
            (REMOTE_B, PRIORITY_B),
            (REMOTE_C, PRIORITY_C),
        ],
    );
    let silent_from = now + Duration::from_secs(40);
    let trace = run_traced_to(&mut a, now, now + Duration::from_secs(80), |at, _, to| {
        to == addr(REMOTE_C) || (to == addr(REMOTE_A) && at < silent_from)
    });
    assert!(
        !requests_to(&trace, REMOTE_B).is_empty(),
        "the precondition: consent requests went to B, unanswered"
    );
    let moved = trace
        .pair_changes
        .first()
        .copied()
        .expect("the precondition: data moved off the silent pair");
    assert_eq!(moved.1, addr(REMOTE_C));
    let sent = nominations(&trace);
    assert!(
        sent.first().is_some_and(|(at, _)| *at > moved.0),
        "the precondition: nominated after the move: {sent:?}"
    );
    assert!(
        sent.iter().all(|(_, to)| *to == addr(REMOTE_C)),
        "a pair found silent is nominated: {sent:?}"
    );
    assert_eq!(
        a.get_nominated_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_C))
    );
}

/// Consent that merely aged is no evidence against a pair: without data before the nomination
/// no consent request goes on any pair before the selection, so the best pair's consent, from
/// its check at the start, is past 30 s when a nomination held by a 40 s host acceptance wait
/// goes; a pair of lower priority validated at 35 s is fresher. The best pair is nominated
/// still (RFC 8445 Section 8.1.1; RFC 7675 Section 5.1 measures the expiry from responses to
/// requests actually sent).
#[test]
fn test_the_controlling_agent_nominates_the_best_pair_whose_consent_merely_aged() {
    let cfg = AgentConfig {
        host_acceptance_min_wait: Some(Duration::from_secs(40)),
        ..config(true)
    };
    let (mut a, now) = valid_pairs_before_the_nomination(cfg, &[(REMOTE_A, PRIORITY_A)]);
    let added = now + Duration::from_secs(34);
    let first = run_traced(&mut a, now, added, |_, _| true);
    assert!(
        first.requests.is_empty(),
        "the precondition: nothing checks the valid pair: {:?}",
        first.requests.len()
    );
    a.add_remote_candidate(host_with_priority(addr(REMOTE_B), PRIORITY_B))
        .unwrap();
    let second = run_traced(&mut a, added, added + Duration::from_secs(25), |_, _| true);
    assert!(
        !requests_to(&second, REMOTE_B).is_empty(),
        "the precondition: the second pair was checked"
    );
    assert!(
        a.candidate_pairs.iter().filter(|p| p.valid).count() == 2,
        "the precondition: both pairs are valid"
    );
    let sent = nominations(&second);
    assert!(!sent.is_empty(), "a nomination");
    assert!(
        sent.iter().all(|(_, to)| *to == addr(REMOTE_A)),
        "the best pair, whose consent merely aged, is passed over: {sent:?}"
    );
    assert_eq!(
        a.get_nominated_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_A))
    );
}

/// Backups' consent (`backup_keepalive`): before the nomination the other valid pair's consent
/// is kept by consent requests of its own, so the pair in use going silent a minute on (long
/// after the other pair's check, whose consent alone lasts 30 s) still moves data to it at the
/// instant the agent would be `Disconnected`, as in the first 30 s (S16). libwebrtc pings
/// every writable connection before ICE completes (`BasicIceController::IsPingable`). Before,
/// the other pair's consent expired 30 s after its check and the agent went `Disconnected`,
/// then `Failed`, with a working pair.
#[test]
fn test_a_backup_pairs_consent_is_kept_so_data_still_moves_to_it_a_minute_on() {
    let (mut a, now) = two_pairs_before_the_nomination();
    let silent_from = now + Duration::from_secs(60);
    let trace = run_traced_to(
        &mut a,
        now,
        silent_from + Duration::from_secs(30),
        |at, _, to| to != addr(REMOTE_A) || at < silent_from,
    );
    let to_a = requests_to(&trace, REMOTE_A);
    let first_unanswered = *to_a.iter().find(|at| **at >= silent_from).unwrap();
    let switched_at = first_unanswered + Duration::from_secs(5);
    assert_eq!(
        trace.pair_changes,
        vec![(switched_at, addr(REMOTE_B))],
        "one change, at the instant the agent would be disconnected"
    );
    assert!(
        trace.states.is_empty(),
        "the agent stays connected: {:?}",
        trace.states
    );
    assert!(trace.lost.is_none());
    assert_eq!(a.media_path().map(|p| p.peer_addr), Some(addr(REMOTE_B)));
    // The backup's consent requests: from its check on, every 4 to 6 s, before and after it
    // carries the data.
    let to_b = requests_to(&trace, REMOTE_B);
    assert!(
        to_b.first()
            .is_some_and(|first| *first <= now + Duration::from_secs(6)),
        "{to_b:?}"
    );
    assert!(four_to_six_seconds_apart(&to_b), "{to_b:?}");
    assert!(
        to_b.last()
            .is_some_and(|last| *last >= silent_from + Duration::from_secs(24))
    );
}

/// The cost of backups' consent is bounded: before the selection, of four valid pairs, the two
/// best other than the one in use (`MAX_BACKUP_CONSENT_PAIRS`) get consent requests at the
/// consent period (4 to 6 s, RFC 7675 Section 5.1), at most 15 a minute each, and the fourth
/// none: at most 30 extra requests a minute. Once a pair is selected none goes to a backup:
/// data goes on the selected pair only (RFC 8445 Section 12.1) and no other pair can be
/// nominated (Section 8.1.1), so their consent has no use.
#[test]
fn test_backup_consent_requests_go_to_the_two_best_backups_at_the_consent_period_until_the_selection()
 {
    let cfg = AgentConfig {
        send_data_before_nomination: true,
        ..config(false)
    };
    let (mut a, now) = valid_pairs_before_the_nomination(
        cfg,
        &[
            (REMOTE_A, PRIORITY_A),
            (REMOTE_B, PRIORITY_B),
            (REMOTE_C, PRIORITY_C),
            (REMOTE_D, PRIORITY_D),
        ],
    );
    let minute = now + Duration::from_secs(60);
    let before = run_traced_to(&mut a, now, minute, |_, _, _| true);
    assert!(before.pair_changes.is_empty(), "{:?}", before.pair_changes);
    for checked in [REMOTE_A, REMOTE_B, REMOTE_C] {
        let at = requests_to(&before, checked);
        assert!(
            at.first()
                .is_some_and(|first| *first <= now + Duration::from_secs(6)),
            "{checked}: {at:?}"
        );
        assert!(four_to_six_seconds_apart(&at), "{checked}: {at:?}");
        assert!(at.len() <= 15, "{checked}: {at:?}");
    }
    assert!(
        requests_to(&before, REMOTE_D).is_empty(),
        "a third backup is checked"
    );
    assert!(before.requests.len() <= 45, "{}", before.requests.len());

    // The peer nominates the pair in use: no consent request goes to a backup from then on.
    let nominate = peer_request(
        &a,
        vec![
            Box::new(AttrControlling(1)),
            Box::new(PriorityAttr(1000)),
            Box::new(UseCandidateAttr::new()),
        ],
    );
    deliver(&mut a, minute, &nominate, REMOTE_A).unwrap();
    assert_eq!(
        a.get_nominated_candidate_pair().map(|(_, r)| r.addr()),
        Some(addr(REMOTE_A))
    );
    let after = run_traced_to(
        &mut a,
        minute,
        minute + Duration::from_secs(60),
        |_, _, _| true,
    );
    assert!(!requests_to(&after, REMOTE_A).is_empty());
    for backup in [REMOTE_B, REMOTE_C, REMOTE_D] {
        assert!(
            requests_to(&after, backup).is_empty(),
            "{backup} checked after the selection"
        );
    }
}

/// The peer's request on the old generation, as it keeps sending them during a restart.
fn old_generation_request(local: &Credentials) -> Message {
    let mut msg = Message::new();
    msg.build(&[
        Box::new(BINDING_REQUEST),
        Box::new(TransactionId::new()),
        Box::new(Username::new(
            ATTR_USERNAME,
            local.ufrag.clone() + ":" + REMOTE_UFRAG,
        )),
        Box::new(AttrControlling(1)),
        Box::new(PriorityAttr(1000)),
        Box::new(MessageIntegrity::new_short_term_integrity_with_provider(
            local.pwd.clone(),
            provider().crypto(),
        )),
        Box::new(FINGERPRINT),
    ])
    .unwrap();
    msg
}

/// Section 5.1: "an endpoint that continues to send traffic on the previously validated
/// candidate pair during ICE restart MUST continue to perform consent freshness on that
/// candidate pair". The checks go on, with the old generation's credentials, and while they
/// are answered the path stays.
#[test]
fn test_consent_checks_continue_on_the_previous_path_during_a_restart() {
    for keep_local_candidates in [true, false] {
        let (mut a, now) = connected(config(true));
        let old_local = a.ufrag_pwd.local_credentials.clone();
        let path = a.media_path().unwrap();

        a.restart(now, String::new(), String::new(), keep_local_candidates)
            .unwrap();
        assert_ne!(a.ufrag_pwd.local_credentials.ufrag, old_local.ufrag);
        assert_eq!(a.media_path(), Some(path));

        // The peer's new description never arrives; it keeps answering on the old pair.
        let trace = run_traced(&mut a, now, now + Duration::from_secs(90), |_, _| true);
        assert_eq!(a.media_path(), Some(path), "an answered path was dropped");
        assert!(
            trace.requests.len() >= 14,
            "{} checks",
            trace.requests.len()
        );
        for gap in intervals(&trace) {
            assert!(gap >= Duration::from_secs(4) && gap <= Duration::from_secs(6));
        }
        for (_, m, to) in &trace.requests {
            assert_eq!(*to, path.peer_addr);
            let mut username = Username::new(ATTR_USERNAME, String::new());
            username.get_from(m).unwrap();
            assert_eq!(
                username.to_string(),
                format!("{REMOTE_UFRAG}:{}", old_local.ufrag),
                "consent on the old pair uses the old generation's credentials"
            );
            let mut copy = m.clone();
            MessageIntegrity::check(&mut copy, REMOTE_PWD.as_bytes(), provider().crypto()).unwrap();
        }
    }
}

/// Section 5.1: without a response for 30 seconds the path kept across the restart is given
/// up, whatever the timeouts (a zero `failed_timeout` kept it for ever).
#[test]
fn test_previous_path_is_dropped_when_its_consent_expires() {
    let (mut a, now) = connected(AgentConfig {
        failed_timeout: Some(Duration::ZERO),
        ..config(true)
    });
    let last_consent = a.remote_candidates[0].last_consent().unwrap();
    a.restart(now, String::new(), String::new(), true).unwrap();
    assert!(a.media_path().is_some());

    // The peer has gone away: nothing is answered.
    let mut dropped_at = None;
    let mut t = now;
    while t < now + Duration::from_secs(60) {
        // One timeout at `t` exactly, nothing answered: a drop at `t` is the agent's, not a
        // later instant a helper stepped to.
        a.handle_timeout(t).unwrap();
        while a.poll_write().is_some() {}
        while a.poll_event().is_some() {}
        if a.media_path().is_none() {
            dropped_at = Some(t);
            break;
        }
        // Straight to the agent's next timer, which must lie after `t`: a deadline left in
        // the past is a path not dropped when due. (Stepping at least a millisecond, as this loop did, jumped past the expiry when a
        // consent request fell less than a millisecond before it: the randomized 4 to 6 s
        // intervals put one there about once in five thousand runs.)
        let next = a
            .poll_timeout()
            .expect("a timer runs while the path is kept");
        assert!(next > t, "the agent's timer does not advance past {t:?}");
        t = next;
    }
    let dropped_at = dropped_at.expect("the path is dropped");
    assert_eq!(
        dropped_at.duration_since(last_consent),
        Duration::from_secs(30)
    );
    assert!(a.previous_generation.is_none());
}

/// During a restart the peer goes on asking for consent on the old pair, with the old
/// credentials: those requests are answered (or the peer would stop sending to us), and they
/// are not taken for checks of the new generation.
#[test]
fn test_old_generation_consent_requests_are_answered_during_a_restart() {
    for lite in [false, true] {
        let cfg = AgentConfig {
            lite,
            candidate_types: if lite {
                vec![CandidateType::Host]
            } else {
                vec![]
            },
            ..config(false)
        };
        let start = Instant::now();
        let mut a = started_agent(start, cfg, &[REMOTE_A]);
        if lite {
            let nominate = peer_request(
                &a,
                vec![
                    Box::new(AttrControlling(1)),
                    Box::new(PriorityAttr(1000)),
                    Box::new(crate::attributes::use_candidate::UseCandidateAttr::new()),
                ],
            );
            deliver(&mut a, start, &nominate, REMOTE_A).unwrap();
        } else {
            a.candidate_pairs[0].state = CandidatePairState::Succeeded;
            a.remote_candidates[0].last_consent = Some(start);
            a.candidate_pairs[0].last_consent = Some(start);
            a.set_selected_pair(Some(start), Some(0));
        }
        let _ = sent(&mut a);
        let old_local = a.ufrag_pwd.local_credentials.clone();
        let now = start + Duration::from_secs(1);
        a.restart(now, String::new(), String::new(), false).unwrap();
        assert!(a.local_candidates.is_empty());

        let request = old_generation_request(&old_local);
        deliver(&mut a, now, &request, REMOTE_A).unwrap();
        let out = sent(&mut a);
        assert_eq!(out.len(), 1, "lite={lite}");
        let (response, to) = &out[0];
        assert_eq!(response.typ, BINDING_SUCCESS);
        assert_eq!(response.transaction_id, request.transaction_id);
        assert_eq!(*to, addr(REMOTE_A));
        let mut copy = response.clone();
        MessageIntegrity::check(&mut copy, old_local.pwd.as_bytes(), provider().crypto()).unwrap();
        assert!(
            a.remote_candidates.is_empty(),
            "no candidate of the new generation"
        );

        // From another address the old credentials open nothing (the restart dropped the
        // local candidates: the datagram is for no candidate of the agent, and is not answered).
        assert!(deliver(&mut a, now, &old_generation_request(&old_local), REMOTE_B).is_err());
        assert!(sent(&mut a).is_empty());
    }
}

/// A lite agent sends no consent requests; the path it keeps across a restart lives on the
/// peer's authenticated requests and ends without them.
#[test]
fn test_lite_previous_path_lives_on_the_peers_requests() {
    let cfg = AgentConfig {
        lite: true,
        candidate_types: vec![CandidateType::Host],
        ..config(false)
    };
    let start = Instant::now();
    let mut a = started_agent(start, cfg, &[REMOTE_A]);
    let nominate = peer_request(
        &a,
        vec![
            Box::new(AttrControlling(1)),
            Box::new(PriorityAttr(1000)),
            Box::new(crate::attributes::use_candidate::UseCandidateAttr::new()),
        ],
    );
    deliver(&mut a, start, &nominate, REMOTE_A).unwrap();
    let old_local = a.ufrag_pwd.local_credentials.clone();
    a.restart(start, String::new(), String::new(), true)
        .unwrap();
    let _ = sent(&mut a);

    let mut now = start;
    for _ in 0..10 {
        now += Duration::from_secs(5);
        deliver(&mut a, now, &old_generation_request(&old_local), REMOTE_A).unwrap();
        let trace = run_traced(&mut a, now, now, |_, _| false);
        assert!(trace.requests.is_empty(), "a lite agent sent a request");
        assert!(a.media_path().is_some());
    }
    let _ = sent(&mut a);
    run_traced(&mut a, now, now + Duration::from_secs(31), |_, _| false);
    assert!(a.media_path().is_none());
}

/// RFC 8445 Section 11: an agent keeps its selected pair alive. A lite agent cannot send
/// Binding requests, so after 15 silent seconds it sends a Binding indication, which carries
/// FINGERPRINT and no authentication.
#[test]
fn test_lite_agent_sends_binding_indications_as_keepalives() {
    let cfg = AgentConfig {
        lite: true,
        candidate_types: vec![CandidateType::Host],
        // The peer is quiet in this test; it must not count as gone.
        disconnected_timeout: Some(Duration::ZERO),
        failed_timeout: Some(Duration::ZERO),
        ..config(false)
    };
    let start = Instant::now();
    let mut a = started_agent(start, cfg, &[REMOTE_A]);
    let nominate = peer_request(
        &a,
        vec![
            Box::new(AttrControlling(1)),
            Box::new(PriorityAttr(1000)),
            Box::new(crate::attributes::use_candidate::UseCandidateAttr::new()),
        ],
    );
    deliver(&mut a, start, &nominate, REMOTE_A).unwrap();
    let _ = sent(&mut a);

    let mut indications = vec![];
    let mut now = start;
    while now < start + Duration::from_secs(100) {
        a.handle_timeout(now).unwrap();
        while let Some(t) = a.poll_write() {
            let mut m = Message {
                raw: t.message.to_vec(),
                ..Message::default()
            };
            m.decode().unwrap();
            assert_eq!(m.typ, MessageType::new(METHOD_BINDING, CLASS_INDICATION));
            assert_eq!(t.transport.peer_addr, addr(REMOTE_A));
            assert_eq!(m.attributes.0.len(), 1, "FINGERPRINT and nothing else");
            FINGERPRINT.check(&m).unwrap();
            indications.push(t.now);
        }
        now = a
            .poll_timeout()
            .unwrap()
            .max(now + Duration::from_millis(1));
    }
    assert!(
        (4..=7).contains(&indications.len()),
        "{}",
        indications.len()
    );
    for pair in indications.windows(2) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_secs(15));
    }
}

/// Section 5.1: consent lasts 30 seconds from the last response. A controlled agent whose own
/// check validated the pair at once, and whose peer nominates it 15 seconds later (every
/// response to the peer's checks was lost), has 15 seconds of consent left when it selects the
/// pair: its first consent check goes at the selection, not an interval later (the check that
/// validated the pair was sent 15 seconds before, so the period between checks stays above
/// four seconds). With the first check an interval later, three lost consent checks lapsed
/// consent at 10 % loss (`tests/lossy_link_rtc2rtc.rs` sweep, aws-lc-rs seed 1049).
#[test]
fn test_a_pair_selected_long_after_its_last_consent_is_checked_at_once() {
    use crate::attributes::use_candidate::UseCandidateAttr;
    let start = Instant::now();
    let mut a = started_agent(start, config(false), &[REMOTE_A]);
    run_traced(&mut a, start, start + Duration::from_millis(500), |_, _| {
        true
    });
    assert!(
        a.get_selected_candidate_pair().is_none(),
        "controlled: waits"
    );

    let later = start + Duration::from_secs(15);
    let nomination = peer_request(
        &a,
        vec![
            Box::new(AttrControlling(1)),
            Box::new(PriorityAttr(1000)),
            Box::new(UseCandidateAttr::new()),
        ],
    );
    deliver(&mut a, later, &nomination, REMOTE_A).unwrap();
    assert!(a.get_selected_candidate_pair().is_some());
    while a.poll_write().is_some() {}
    let trace = run_traced(&mut a, later, later + Duration::from_secs(1), |_, _| true);
    assert_eq!(
        1,
        trace.requests.len(),
        "a consent check at the selection: {:?}",
        trace
            .requests
            .iter()
            .map(|(at, _, _)| *at - later)
            .collect::<Vec<_>>()
    );
}

/// A pair selected right after its validating response keeps the first consent check one
/// interval (4 to 6 seconds) later.
#[test]
fn test_a_pair_selected_at_once_is_checked_an_interval_later() {
    let (mut a, now) = connected(config(true));
    let trace = run_traced(&mut a, now, now + Duration::from_secs(10), |_, _| true);
    let first = trace.requests.first().expect("a consent check").0;
    let after = first - now;
    assert!(after >= Duration::from_millis(3500), "{after:?}");
}

/// Section 5.1: consent is refreshed by a response that answers a request of this agent. A
/// signed success response replayed after its transaction ended (captured on the path, or a
/// duplicate the network delivered late) passes MESSAGE-INTEGRITY all the same, and used to
/// refresh the remote candidate's `last_authenticated`, which keeps a nomination alive past
/// consent expiry; it must not. A response to a live request still refreshes it.
#[test]
fn test_a_replayed_success_response_does_not_refresh_consent() {
    let (mut a, now) = connected(config(true));
    let until = now + Duration::from_secs(6);
    let trace = run_traced(&mut a, now, until, |_, _| true);
    let (answered_at, request, _) = trace.requests.last().expect("a consent request");
    let remote = a.find_remote_candidate(addr(REMOTE_A)).expect("the remote");
    let selected = a.selected_pair.expect("a selected pair");
    assert_eq!(
        a.remote_candidates[remote].last_authenticated,
        Some(*answered_at),
        "precondition: the answered request refreshed it"
    );

    // The same response again, past consent expiry: its transaction is over.
    let replay = peer_response(BINDING_SUCCESS, request.transaction_id, addr(LOCAL), None);
    let later = until + Duration::from_secs(40);
    let _ = deliver(&mut a, later, &replay, REMOTE_A);
    assert_eq!(
        a.remote_candidates[remote].last_authenticated,
        Some(*answered_at),
        "a replayed response is not evidence of the peer"
    );
    assert!(!a.nomination_is_alive(later, selected));
}
