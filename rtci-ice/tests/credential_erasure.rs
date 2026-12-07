//! The ICE agent's passwords are erased when it no longer needs them (the crate's key-erasure
//! rule, docs/key-erasure.md). The ICE password is the `MESSAGE-INTEGRITY` key of the
//! connectivity checks (RFC 8445 section 7.2.2); a TURN password is the long-term credential
//! the relay allocation is made with (RFC 8656 section 9).
//!
//! A test allocator looks at every block of memory as it is given back: while the check is on,
//! a freed block that still holds a password is a password left behind. The agent is made with
//! the check off (the test's own copies are the application's); then, with it on, the remote
//! credentials are set, the agent is restarted twice (each restart replaces the local password),
//! the STUN / TURN servers are replaced, and the agent is dropped.
//!
//! Out of reach of this test, and of the agent: the application's own `Credentials` and
//! `AgentConfig` values (public fields), and the session descriptions that carry
//! `a=ice-pwd` in the clear (docs/key-erasure.md, "What holds what").

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rtci_ice::agent::Agent;
use rtci_ice::agent::agent_config::AgentConfig;
use rtci_ice::url::Url;

const REMOTE_PWD: &str = "Rq7Zt2Lx9Vb4Nm8Hs3Jd6Kp1";
const RESTART_PWD_1: &str = "Wf5Gy8Tc2Xn7Bv4Mz9Qa3Ls6";
const RESTART_PWD_2: &str = "Pe3Dk6Hw9Ju2Ry5Ci8Ot1Fz4";
const TURN_PWD_1: &str = "turn-secret-Yh4Nc8Vx2Bm6";
const TURN_PWD_2: &str = "turn-secret-Gt7Kw3Lp9Qd5";

static CHECKING: AtomicBool = AtomicBool::new(false);
static LEFT_BEHIND: AtomicUsize = AtomicUsize::new(0);

struct Checking;

fn holds(block: &[u8], needle: &[u8]) -> bool {
    block.len() >= needle.len() && block.windows(needle.len()).any(|w| w == needle)
}

/// The needles: the first 16 bytes of each password (a 16-byte match by chance is out of the
/// question).
fn needles() -> [&'static [u8]; 5] {
    [
        &REMOTE_PWD.as_bytes()[..16],
        &RESTART_PWD_1.as_bytes()[..16],
        &RESTART_PWD_2.as_bytes()[..16],
        &TURN_PWD_1.as_bytes()[..16],
        &TURN_PWD_2.as_bytes()[..16],
    ]
}

// SAFETY: every method hands the caller's arguments to `System` (or, for a block kept
// back, frees nothing) and returns what `System` returns, so `System`'s `GlobalAlloc`
// guarantees hold; the bookkeeping around it allocates nothing.
unsafe impl GlobalAlloc for Checking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's arguments, unchanged, under the same `GlobalAlloc` contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if CHECKING.load(Ordering::SeqCst) {
            // SAFETY: `ptr` is a live block of `layout.size()` bytes until it is freed below.
            let block = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
            if needles().iter().any(|needle| holds(block, needle)) {
                LEFT_BEHIND.fetch_add(1, Ordering::SeqCst);
            }
        }
        // SAFETY: `ptr` and `layout` are the caller's, unchanged: a block `System` allocated
        // with this layout, freed once.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Checking = Checking;

/// One test at a time looks at the allocator.
static SERIAL: Mutex<()> = Mutex::new(());

fn turn_server(password: &str) -> Url {
    let mut url = Url::parse_url("turn:192.0.2.1:3478?transport=udp").expect("a TURN URL");
    url.username = "user".to_owned();
    url.password = password.to_owned();
    url
}

#[test]
fn the_agents_ice_and_turn_passwords_are_erased() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let config = Arc::new(AgentConfig {
        urls: vec![turn_server(TURN_PWD_1)],
        ..Default::default()
    });
    let mut agent = Agent::new(
        now,
        config.clone(),
        rtci_ice::crypto::default_provider().expect("a built-in crypto provider"),
    )
    .expect("an agent");
    // The application's copy goes with the check off.
    drop(config);
    let second_servers = vec![turn_server(TURN_PWD_2)];

    LEFT_BEHIND.store(0, Ordering::SeqCst);
    CHECKING.store(true, Ordering::SeqCst);
    agent
        .set_remote_credentials("rufrag".to_owned(), REMOTE_PWD.to_owned())
        .expect("remote credentials");
    agent
        .restart(now, "lufrag1".to_owned(), RESTART_PWD_1.to_owned(), false)
        .expect("a restart");
    let after_first = agent.get_local_credentials().pwd == RESTART_PWD_1;
    agent
        .restart(now, "lufrag2".to_owned(), RESTART_PWD_2.to_owned(), false)
        .expect("a second restart");
    let after_second = agent.get_local_credentials().pwd == RESTART_PWD_2;
    agent.set_ice_servers(second_servers);
    drop(agent);
    CHECKING.store(false, Ordering::SeqCst);

    assert!(
        after_first && after_second,
        "each restart took its password"
    );
    assert_eq!(
        LEFT_BEHIND.load(Ordering::SeqCst),
        0,
        "blocks freed with an ICE or TURN password in them"
    );
}

/// The check itself: a password freed without erasure is seen.
#[test]
fn the_allocator_sees_a_password_left_behind() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for password in [REMOTE_PWD, RESTART_PWD_1, TURN_PWD_2] {
        let careless = password.to_owned();
        LEFT_BEHIND.store(0, Ordering::SeqCst);
        CHECKING.store(true, Ordering::SeqCst);
        drop(careless);
        CHECKING.store(false, Ordering::SeqCst);
        assert_eq!(LEFT_BEHIND.load(Ordering::SeqCst), 1, "{password}");
    }
}
