//! Differential oracle tests comparing `rtci-terminal`'s `TrustGate` and `SurfaceManager`
//! against the formally verified Lean 4 specification (`formal/lean/RtciFormal/Terminal.lean`
//! via `rtci-oracle`).

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::TerminalError;
use crate::protocol::{
    ChallengeId, HandoffMode, NodeId, StepUpAssertionPayload, SurfaceId, TerminalId, TrustTier,
};
use crate::surface_manager::SurfaceManager;
use crate::trust::{
    AuthDecision, PendingAction, StepUpTranscript, StepUpVerifier, TrustConfig, TrustGate,
};
use crate::ui::{
    ActionValue, Axis, LayoutHint, SemanticNode, SemanticTone, Surface, SurfaceDomain,
};

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

struct FixedBoolVerifier(bool);

impl StepUpVerifier for FixedBoolVerifier {
    fn verify(
        &self,
        _terminal_id: &TerminalId,
        _transcript: &StepUpTranscript,
        _assertion: &StepUpAssertionPayload,
    ) -> Result<(), String> {
        if self.0 {
            Ok(())
        } else {
            Err("verifier rejected".to_owned())
        }
    }
}

fn find_oracle() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("RTCI_LEAN_ORACLE") {
        let p = PathBuf::from(&path);
        assert!(
            p.exists(),
            "RTCI_LEAN_ORACLE={path} was set but does not exist"
        );
        return Some(p);
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../formal/lean/.lake/build/bin/rtci-oracle");
    fallback.exists().then_some(fallback)
}

fn run_oracle_batch(oracle: &PathBuf, commands: &[String]) -> Vec<String> {
    let mut child = Command::new(oracle)
        .arg("batch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to spawn rtci-oracle");

    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    let lines = std::thread::scope(|s| {
        s.spawn(move || {
            let mut writer = BufWriter::new(stdin);
            for cmd in commands {
                writeln!(writer, "{cmd}").expect("write command");
            }
            writer.flush().expect("flush commands");
        });

        BufReader::new(stdout)
            .lines()
            .map(|l| l.expect("read oracle line"))
            .collect::<Vec<String>>()
    });

    let status = child.wait().expect("wait rtci-oracle");
    assert!(status.success(), "rtci-oracle exited with {status}");
    assert_eq!(lines.len(), commands.len(), "oracle line count mismatch");
    lines
}

fn u64_to_bytes32(v: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..8].copy_from_slice(&v.to_be_bytes());
    out
}

fn bytes32_to_u64(b: &[u8; 32]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().expect("8 bytes"))
}

fn tier_from_u64(v: u64) -> TrustTier {
    match v {
        0 => TrustTier::Ambient,
        1 => TrustTier::ContinuousPresence,
        _ => TrustTier::HardwareStepUp,
    }
}

fn sample_surface(sid: u64) -> Surface {
    Surface {
        id: SurfaceId::new(format!("{sid:04}")),
        title: format!("Surface {sid}"),
        domain: SurfaceDomain::Home,
        layout: LayoutHint::Dashboard,
        revision: 1,
        root: SemanticNode::Group {
            id: NodeId::new("root"),
            title: None,
            direction: Axis::Vertical,
            children: vec![SemanticNode::StatusBadge {
                id: NodeId::new("ok"),
                label: "Ready".to_owned(),
                tone: SemanticTone::Ok,
            }],
        },
    }
}

fn tid_str(tid: u64) -> TerminalId {
    TerminalId::new(format!("{tid:04}"))
}

fn sid_str(sid: u64) -> SurfaceId {
    SurfaceId::new(format!("{sid:04}"))
}

fn cid_str(cid: u64) -> ChallengeId {
    ChallengeId::new(format!("{cid:06}"))
}

#[derive(Clone)]
enum TrustOp {
    Reg {
        now_ms: u64,
        tid: u64,
        cb: Option<u64>,
        tier: u64,
    },
    Cb {
        tid: u64,
        cb: Option<u64>,
    },
    Auth {
        now_ms: u64,
        tid: u64,
        req: u64,
        cid: u64,
        nonce: u64,
        digest: u64,
    },
    Ver {
        now_ms: u64,
        tid: u64,
        cid: u64,
        uv: bool,
        sig_ok: bool,
    },
}

fn run_trust_trace(
    idle_ms: u64,
    ttl_ms: u64,
    max_pending: usize,
    ops: &[TrustOp],
) -> (String, String) {
    let base = Instant::now();
    let mut gate = TrustGate::new(TrustConfig {
        presence_idle_timeout: Duration::from_millis(idle_ms),
        challenge_ttl: Duration::from_millis(ttl_ms),
        max_pending_challenges_per_terminal: max_pending,
    });

    let mut cmd = format!("terminal-trust-trace {idle_ms} {ttl_ms} {max_pending}");
    let mut out = Vec::with_capacity(ops.len());

    for op in ops {
        match *op {
            TrustOp::Reg {
                now_ms,
                tid,
                cb,
                tier,
            } => {
                let cb_s = cb.map_or_else(|| "-".to_owned(), |v| v.to_string());
                cmd.push_str(&format!(" reg:{now_ms}:{tid}:{cb_s}:{tier}"));
                gate.register_session(
                    base + Duration::from_millis(now_ms),
                    tid_str(tid),
                    cb.map(u64_to_bytes32),
                    tier_from_u64(tier),
                );
                out.push("ok".to_owned());
            }
            TrustOp::Cb { tid, cb } => {
                let cb_s = cb.map_or_else(|| "-".to_owned(), |v| v.to_string());
                cmd.push_str(&format!(" cb:{tid}:{cb_s}"));
                let _ = gate.update_channel_binding(&tid_str(tid), cb.map(u64_to_bytes32));
                out.push("ok".to_owned());
            }
            TrustOp::Auth {
                now_ms,
                tid,
                req,
                cid,
                nonce,
                digest,
            } => {
                cmd.push_str(&format!(
                    " auth:{now_ms}:{tid}:{req}:{cid}:{nonce}:{digest}"
                ));
                let action = PendingAction {
                    surface_id: SurfaceId::new("s"),
                    node_id: NodeId::new("lock"),
                    value: ActionValue::Bool { value: false },
                    action_digest: u64_to_bytes32(digest),
                    action_summary: "Unlock".to_owned(),
                };
                let tag = match gate.authorize_or_challenge(
                    base + Duration::from_millis(now_ms),
                    &tid_str(tid),
                    tier_from_u64(req),
                    action,
                    cid_str(cid),
                    u64_to_bytes32(nonce),
                ) {
                    Ok(AuthDecision::Authorized) => "auth",
                    Ok(AuthDecision::RequiresStepUp(_)) => "stepup",
                    Ok(AuthDecision::DeniedInsufficientTrust { .. }) => "denied",
                    Err(TerminalError::UnknownTerminal(_)) => "unknown",
                    Err(TerminalError::TooManyPendingChallenges { .. }) => "limit",
                    Err(TerminalError::StepUpRejected { .. }) => "nobind",
                    Err(other) => panic!("unexpected authorize_or_challenge error: {other}"),
                };
                out.push(tag.to_owned());
            }
            TrustOp::Ver {
                now_ms,
                tid,
                cid,
                uv,
                sig_ok,
            } => {
                let uv_b = u8::from(uv);
                let sig_b = u8::from(sig_ok);
                cmd.push_str(&format!(" ver:{now_ms}:{tid}:{cid}:{uv_b}:{sig_b}"));
                let assertion = StepUpAssertionPayload {
                    challenge_id: cid_str(cid),
                    credential_id: "cred".to_owned(),
                    authenticator_data: vec![],
                    client_data_json: vec![],
                    signature: vec![],
                    user_verified: uv,
                };
                let tag = match gate.verify_step_up(
                    base + Duration::from_millis(now_ms),
                    &tid_str(tid),
                    &assertion,
                    &FixedBoolVerifier(sig_ok),
                ) {
                    Ok(pending) => format!("ok:{}", bytes32_to_u64(&pending.action_digest)),
                    Err(_) => "err".to_owned(),
                };
                out.push(tag);
            }
        }
    }

    (cmd, out.join(" "))
}

#[derive(Clone)]
enum SurfaceOp {
    Reg(u64),
    Mount(u64, u64),
    Unmount(u64, u64),
    Handoff(u64, Option<u64>, u64, HandoffMode),
    RmTerm(u64),
    Query(u64),
}

fn fmt_mounts(mounts: &[TerminalId]) -> String {
    if mounts.is_empty() {
        return "-".to_owned();
    }
    let mut nums: Vec<u64> = mounts
        .iter()
        .map(|t| t.as_str().parse::<u64>().expect("numeric tid"))
        .collect();
    nums.sort_unstable();
    nums.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn run_surface_trace(ops: &[SurfaceOp]) -> (String, String) {
    let mut mgr = SurfaceManager::new();
    let mut cmd = "terminal-surface-trace".to_owned();
    let mut out = Vec::with_capacity(ops.len());

    for op in ops {
        match *op {
            SurfaceOp::Reg(sid) => {
                cmd.push_str(&format!(" reg:{sid}"));
                mgr.register(sample_surface(sid)).expect("register");
                out.push("ok".to_owned());
            }
            SurfaceOp::Mount(sid, tid) => {
                cmd.push_str(&format!(" mount:{sid}:{tid}"));
                match mgr.mount(&sid_str(sid), &tid_str(tid)) {
                    Ok(_) => out.push("ok".to_owned()),
                    Err(_) => out.push("err".to_owned()),
                }
            }
            SurfaceOp::Unmount(sid, tid) => {
                cmd.push_str(&format!(" unmount:{sid}:{tid}"));
                match mgr.unmount(&sid_str(sid), &tid_str(tid), "test") {
                    Ok(_) => out.push("ok".to_owned()),
                    Err(_) => out.push("err".to_owned()),
                }
            }
            SurfaceOp::Handoff(sid, from, to, mode) => {
                let from_s = from.map_or_else(|| "-".to_owned(), |v| v.to_string());
                let mode_s = match mode {
                    HandoffMode::Move => "move",
                    HandoffMode::Mirror => "mirror",
                };
                cmd.push_str(&format!(" handoff:{sid}:{from_s}:{to}:{mode_s}"));
                let from_tid = from.map(tid_str);
                match mgr.handoff(&sid_str(sid), from_tid.as_ref(), &tid_str(to), "Peer", mode) {
                    Ok(_) => {
                        let m = fmt_mounts(&mgr.mounted_terminals(&sid_str(sid)));
                        out.push(format!("ok:{m}"));
                    }
                    Err(_) => out.push("err".to_owned()),
                }
            }
            SurfaceOp::RmTerm(tid) => {
                cmd.push_str(&format!(" rmterm:{tid}"));
                mgr.remove_terminal(&tid_str(tid));
                out.push("ok".to_owned());
            }
            SurfaceOp::Query(sid) => {
                cmd.push_str(&format!(" query:{sid}"));
                let has = u8::from(mgr.surface(&sid_str(sid)).is_some());
                let m = fmt_mounts(&mgr.mounted_terminals(&sid_str(sid)));
                out.push(format!("{has}:{m}"));
            }
        }
    }

    (cmd, out.join(" "))
}

#[test]
fn lean_oracle_trust_gate_boundaries_and_randomized() {
    let Some(oracle) = find_oracle() else {
        eprintln!(
            "skipping lean_oracle_trust_gate_boundaries_and_randomized (rtci-oracle not built)"
        );
        return;
    };

    let mut commands = Vec::new();
    let mut rust_outputs = Vec::new();

    // Boundary scenarios: missing binding, step-up clamping, UV=false burn, replay rejection,
    // exact TTL expiry boundary, DTLS channel-binding rotation invalidation, cross-terminal burn guard.
    let boundary_ops = vec![
        TrustOp::Reg {
            now_ms: 0,
            tid: 1,
            cb: None,
            tier: 2,
        }, // clamped to 1, no binding
        TrustOp::Auth {
            now_ms: 10,
            tid: 1,
            req: 1,
            cid: 1,
            nonce: 10,
            digest: 99,
        },
        TrustOp::Auth {
            now_ms: 10,
            tid: 1,
            req: 2,
            cid: 1,
            nonce: 10,
            digest: 99,
        }, // nobind
        TrustOp::Cb {
            tid: 1,
            cb: Some(42),
        },
        TrustOp::Auth {
            now_ms: 20,
            tid: 1,
            req: 2,
            cid: 1,
            nonce: 11,
            digest: 777,
        }, // stepup
        TrustOp::Reg {
            now_ms: 20,
            tid: 2,
            cb: Some(42),
            tier: 1,
        },
        // Terminal 2 cannot burn terminal 1's challenge 1:
        TrustOp::Ver {
            now_ms: 25,
            tid: 2,
            cid: 1,
            uv: true,
            sig_ok: true,
        },
        // Terminal 1 succeeds and consumes challenge 1:
        TrustOp::Ver {
            now_ms: 25,
            tid: 1,
            cid: 1,
            uv: true,
            sig_ok: true,
        },
        // Replay fails:
        TrustOp::Ver {
            now_ms: 26,
            tid: 1,
            cid: 1,
            uv: true,
            sig_ok: true,
        },
        // Exact expiry boundary (now=20 + ttl=50 = 70 -> expired at 70):
        TrustOp::Auth {
            now_ms: 20,
            tid: 1,
            req: 2,
            cid: 2,
            nonce: 12,
            digest: 888,
        },
        TrustOp::Ver {
            now_ms: 70,
            tid: 1,
            cid: 2,
            uv: true,
            sig_ok: true,
        },
        // DTLS channel-binding rotation invalidates pending challenge 3:
        TrustOp::Auth {
            now_ms: 75,
            tid: 1,
            req: 2,
            cid: 3,
            nonce: 13,
            digest: 999,
        },
        TrustOp::Cb {
            tid: 1,
            cb: Some(43),
        },
        TrustOp::Ver {
            now_ms: 80,
            tid: 1,
            cid: 3,
            uv: true,
            sig_ok: true,
        },
        // Idle decay boundary (idle=100, last=0 -> decayed at 100):
        TrustOp::Auth {
            now_ms: 100,
            tid: 1,
            req: 1,
            cid: 4,
            nonce: 14,
            digest: 111,
        },
    ];
    let (cmd, out) = run_trust_trace(100, 50, 4, &boundary_ops);
    commands.push(cmd);
    rust_outputs.push(out);

    // 400 randomized traces x 25 ops = 10,000 randomized TrustGate ops.
    let mut rng = SplitMix64::new(0x5452_5553_5447_4154);
    for trace_idx in 0..400u64 {
        let mut ops = Vec::with_capacity(25);
        let mut now_ms = 0u64;
        let mut next_cid = 1u64;
        let idle = 80 + rng.gen_range(120);
        let ttl = 20 + rng.gen_range(60);
        let max_p = 1 + (rng.gen_range(4) as usize);

        for _ in 0..25 {
            now_ms += rng.gen_range(35);
            let tid = 1 + rng.gen_range(3);
            match rng.gen_range(10) {
                0..=1 => {
                    let cb = if rng.gen_range(4) == 0 {
                        None
                    } else {
                        Some(10 + rng.gen_range(3))
                    };
                    ops.push(TrustOp::Reg {
                        now_ms,
                        tid,
                        cb,
                        tier: rng.gen_range(3),
                    });
                }
                2 => {
                    let cb = if rng.gen_range(4) == 0 {
                        None
                    } else {
                        Some(10 + rng.gen_range(3))
                    };
                    ops.push(TrustOp::Cb { tid, cb });
                }
                3..=6 => {
                    let cid = next_cid;
                    next_cid += 1;
                    ops.push(TrustOp::Auth {
                        now_ms,
                        tid,
                        req: rng.gen_range(3),
                        cid,
                        nonce: rng.gen_range(10_000),
                        digest: 100 + trace_idx * 100 + cid,
                    });
                }
                _ => {
                    let cid = if next_cid > 1 {
                        1 + rng.gen_range(next_cid - 1)
                    } else {
                        1
                    };
                    ops.push(TrustOp::Ver {
                        now_ms,
                        tid,
                        cid,
                        uv: rng.gen_range(4) != 0,
                        sig_ok: rng.gen_range(4) != 0,
                    });
                }
            }
        }
        let (c, o) = run_trust_trace(idle, ttl, max_p, &ops);
        commands.push(c);
        rust_outputs.push(o);
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (i, (rust_out, lean_out)) in rust_outputs.iter().zip(oracle_outputs.iter()).enumerate() {
        assert_eq!(
            rust_out, lean_out,
            "TrustGate mismatch on trace {i}:\ncmd: {}",
            commands[i]
        );
    }
}

#[test]
fn lean_oracle_surface_manager_boundaries_and_randomized() {
    let Some(oracle) = find_oracle() else {
        eprintln!(
            "skipping lean_oracle_surface_manager_boundaries_and_randomized (rtci-oracle not built)"
        );
        return;
    };

    let mut commands = Vec::new();
    let mut rust_outputs = Vec::new();

    // Boundary trace: register, mount, Move handoff, Mirror handoff, self-handoff, disconnect survival.
    let boundary_ops = vec![
        SurfaceOp::Handoff(1, Some(10), 20, HandoffMode::Move), // err (unregistered)
        SurfaceOp::Reg(1),
        SurfaceOp::Mount(1, 10),
        SurfaceOp::Query(1),
        SurfaceOp::Handoff(1, Some(10), 20, HandoffMode::Move), // sole owner 10 -> 20
        SurfaceOp::Handoff(1, Some(20), 20, HandoffMode::Move), // self-move keeps 20
        SurfaceOp::Handoff(1, Some(20), 30, HandoffMode::Mirror), // mirror keeps 20 + adds 30
        SurfaceOp::RmTerm(20),
        SurfaceOp::RmTerm(30),
        SurfaceOp::Query(1), // surface survives disconnect with empty mounts
    ];
    let (cmd, out) = run_surface_trace(&boundary_ops);
    commands.push(cmd);
    rust_outputs.push(out);

    // 400 randomized traces x 25 ops = 10,000 randomized SurfaceManager ops.
    let mut rng = SplitMix64::new(0x5355_5246_4143_4531);
    for _ in 0..400 {
        let mut ops = Vec::with_capacity(25);
        for _ in 0..25 {
            let sid = 1 + rng.gen_range(4);
            let t1 = 1 + rng.gen_range(5);
            let t2 = 1 + rng.gen_range(5);
            match rng.gen_range(8) {
                0 => ops.push(SurfaceOp::Reg(sid)),
                1 => ops.push(SurfaceOp::Mount(sid, t1)),
                2 => ops.push(SurfaceOp::Unmount(sid, t1)),
                3..=5 => {
                    let from = if rng.gen_range(4) == 0 {
                        None
                    } else {
                        Some(t1)
                    };
                    let mode = if rng.gen_range(2) == 0 {
                        HandoffMode::Move
                    } else {
                        HandoffMode::Mirror
                    };
                    ops.push(SurfaceOp::Handoff(sid, from, t2, mode));
                }
                6 => ops.push(SurfaceOp::RmTerm(t1)),
                _ => ops.push(SurfaceOp::Query(sid)),
            }
        }
        let (c, o) = run_surface_trace(&ops);
        commands.push(c);
        rust_outputs.push(o);
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (i, (rust_out, lean_out)) in rust_outputs.iter().zip(oracle_outputs.iter()).enumerate() {
        assert_eq!(
            rust_out, lean_out,
            "SurfaceManager mismatch on trace {i}:\ncmd: {}",
            commands[i]
        );
    }
}
