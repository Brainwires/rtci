//! When the controlling agent nominates (RFC 8445 Section 8.1.1: "Prior to nominating, the
//! controlling agent lets connectivity checks continue until some stopping criterion is
//! met"), with the end-of-candidates indications in (RFC 8838 Section 14: no candidate is to
//! come). A nomination is final for the ICE session, so a relayed pair that is valid a moment
//! before the server-reflexive pair's check is answered must not be nominated while that
//! check may still succeed: the real-network cell `nat_matrix_with_turn::fullcone_restricted`
//! (train 40, run 46852037316) connected through TURN although its direct path worked, the
//! check through the restricted-cone NAT answered after the relayed one.
//!
//! Deterministic: the checks' outcomes are set by hand, time is given.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::candidate::candidate_host::CandidateHostConfig;
use crate::candidate::candidate_relay::CandidateRelayConfig;
use crate::candidate::candidate_server_reflexive::CandidateServerReflexiveConfig;

const LOCAL: &str = "10.0.0.2:4000";
const REMOTE_SRFLX: &str = "203.0.113.23:40000";
const REMOTE_RELAY: &str = "192.0.2.21:50000";

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn config(address: SocketAddr) -> CandidateConfig {
    CandidateConfig {
        network: "udp".to_owned(),
        address: address.ip().to_string(),
        port: address.port(),
        component: 1,
        ..Default::default()
    }
}

/// A controlling agent with a host candidate, the peer's server-reflexive and relayed
/// candidates, and both end-of-candidates indications: two pairs, the server-reflexive one of
/// higher priority, neither checked yet.
fn agent(base: Instant) -> (Agent, usize, usize) {
    let config_ = AgentConfig {
        is_controlling: true,
        ..AgentConfig::default()
    };
    let provider = crypto::default_provider().expect("a built-in crypto provider");
    let mut a = Agent::new(base, Arc::new(config_), provider).unwrap();
    let host = CandidateHostConfig {
        base_config: config(addr(LOCAL)),
        ..Default::default()
    }
    .new_candidate_host()
    .unwrap();
    a.add_local_candidate(host).unwrap();
    let srflx = CandidateServerReflexiveConfig {
        base_config: config(addr(REMOTE_SRFLX)),
        rel_addr: "10.11.0.2".to_owned(),
        rel_port: 4000,
        url: None,
    }
    .new_candidate_server_reflexive()
    .unwrap();
    let relay = CandidateRelayConfig {
        base_config: config(addr(REMOTE_RELAY)),
        rel_addr: "203.0.113.23".to_owned(),
        rel_port: 40001,
        url: None,
    }
    .new_candidate_relay()
    .unwrap();
    a.add_remote_candidate(srflx).unwrap();
    a.add_remote_candidate(relay).unwrap();
    a.set_remote_credentials("remoteufrag".to_owned(), "remotepwd".to_owned())
        .unwrap();
    a.set_local_gathering_complete();
    a.set_remote_end_of_candidates();
    let pair_to = |a: &Agent, remote: &str| {
        let remote_index = a.find_remote_candidate(addr(remote)).unwrap();
        a.find_pair(0, remote_index).unwrap()
    };
    let (srflx, relay) = (pair_to(&a, REMOTE_SRFLX), pair_to(&a, REMOTE_RELAY));
    assert!(a.candidate_pairs[srflx].priority() > a.candidate_pairs[relay].priority());
    (a, srflx, relay)
}

fn validate(a: &mut Agent, pair: usize) {
    let p = &mut a.candidate_pairs[pair];
    p.state = CandidatePairState::Succeeded;
    p.valid = true;
    p.valid_pair = Some(pair);
}

/// The relayed pair is valid while the server-reflexive pair's check is under way: the agent
/// does not nominate yet, and nominates the server-reflexive pair once its check succeeds.
#[test]
fn a_relayed_pair_is_not_nominated_while_a_better_pair_is_being_checked() {
    let base = Instant::now();
    let (mut a, srflx, relay) = agent(base);
    let start = a.start_time;
    a.candidate_pairs[srflx].state = CandidatePairState::InProgress;
    validate(&mut a, relay);

    a.maybe_nominate(start + Duration::from_millis(300));
    assert_eq!(
        a.nominated_pair, None,
        "the server-reflexive pair may still succeed: no nomination of the relayed one"
    );

    validate(&mut a, srflx);
    a.maybe_nominate(start + Duration::from_millis(700));
    assert_eq!(
        a.nominated_pair,
        Some(srflx),
        "the server-reflexive pair, once valid"
    );
}

/// With nothing better left to check (the server-reflexive pair failed), the end-of-candidates
/// indications still let the relayed pair be nominated at once (RFC 8838 Section 14); and while
/// a better check is under way the wait is bounded by the relayed candidate's (2 s).
#[test]
fn the_end_of_candidates_still_ends_the_wait_when_nothing_better_is_pending() {
    let base = Instant::now();
    let (mut a, srflx, relay) = agent(base);
    let start = a.start_time;
    a.candidate_pairs[srflx].state = CandidatePairState::Failed;
    validate(&mut a, relay);
    a.maybe_nominate(start + Duration::from_millis(300));
    assert_eq!(a.nominated_pair, Some(relay), "nothing better to wait for");

    let (mut a, srflx, relay) = agent(base);
    let start = a.start_time;
    a.candidate_pairs[srflx].state = CandidatePairState::InProgress;
    validate(&mut a, relay);
    a.maybe_nominate(start + Duration::from_millis(1900));
    assert_eq!(a.nominated_pair, None);
    a.maybe_nominate(start + Duration::from_millis(2100));
    assert_eq!(
        a.nominated_pair,
        Some(relay),
        "the relayed candidate's wait (2 s) bounds it"
    );
}
