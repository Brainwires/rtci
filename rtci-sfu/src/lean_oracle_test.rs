//! Differential oracle tests comparing `rtci-sfu`'s `HopPath` cycle-prevention
//! and split-horizon invariants against the formally verified Lean 4
//! specification (`formal/lean/RtciFormal/SfuFederation.lean` via `rtci-oracle`).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtci::rtp;
use rtci::rtp_transceiver::rtp_sender::RtpCodecKind;

use crate::bwe::TrackPriority;
use crate::federation::{HopPath, RegionId};
use crate::layers::Layer;
use crate::rewrite::{CodecRewriter, StreamRewriter};
use crate::room::{PublishedTrack, RoomConfig, RoomError, RoomManager};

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

fn region(id: usize) -> RegionId {
    RegionId::from(format!("region-{id}"))
}

fn assert_hop_path_nodup(path: &HopPath, max_universe: usize) {
    let uniq: HashSet<&RegionId> = path.as_slice().iter().collect();
    assert_eq!(
        uniq.len(),
        path.len(),
        "HopPath contained duplicate region: {:?}",
        path.as_slice()
    );
    assert!(
        path.len() <= max_universe,
        "HopPath length {} exceeded universe size {}",
        path.len(),
        max_universe
    );
}

fn run_hop_trace(origin: usize, steps: &[usize], universe_size: usize) -> (String, String) {
    let origin_id = region(origin);
    let mut path = HopPath::new(origin_id.clone());
    assert_hop_path_nodup(&path, universe_size);

    let mut cmd = format!("sfu-hop-trace {origin}");
    let mut bits = Vec::with_capacity(steps.len());

    for &r in steps {
        cmd.push(' ');
        cmd.push_str(&r.to_string());
        let prev_len = path.len();
        let target = region(r);
        let already_in = path.contains(&target);
        match path.extend(target) {
            Some(next) => {
                assert!(
                    !already_in,
                    "extend succeeded on already-visited region {r}"
                );
                assert_eq!(next.len(), prev_len + 1);
                path = next;
                bits.push("1");
            }
            None => {
                assert!(already_in, "extend rejected unvisited region {r}");
                bits.push("0");
            }
        }
        assert_eq!(path.origin(), Some(&origin_id));
        assert_hop_path_nodup(&path, universe_size);
    }

    (cmd, bits.join(" "))
}

#[test]
fn lean_oracle_sfu_hop_path_boundaries() {
    let Some(oracle) = find_oracle() else {
        eprintln!("skipping lean_oracle_sfu_hop_path_boundaries (rtci-oracle not built)");
        return;
    };

    let boundary_cases: &[(usize, &[usize], usize)] = &[
        // Immediate self-loop attempts
        (0, &[0, 0, 1, 0, 1, 2, 2], 4),
        // 2-cycle & diamond revisit
        (0, &[1, 0, 2, 1, 3, 2, 0, 3], 4),
        // Triangle loop rejection
        (1, &[2, 0, 1, 2, 0], 3),
        // Full saturation of 8-region universe followed by revisits
        (0, &[1, 2, 3, 4, 5, 6, 7, 0, 1, 2, 3, 4, 5, 6, 7], 8),
        // Reverse order traversal
        (5, &[4, 3, 2, 1, 0, 5, 4, 3], 6),
    ];

    let mut commands = Vec::with_capacity(boundary_cases.len());
    let mut rust_outputs = Vec::with_capacity(boundary_cases.len());

    for &(origin, steps, universe) in boundary_cases {
        let (cmd, out) = run_hop_trace(origin, steps, universe);
        commands.push(cmd);
        rust_outputs.push(out);
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (cmd, (r, l)) in commands
        .iter()
        .zip(rust_outputs.iter().zip(oracle_outputs.iter()))
    {
        assert_eq!(r, l, "sfu-hop-trace boundary mismatch for `{cmd}`");
    }
}

#[test]
fn lean_oracle_randomized_sfu_hop_traces() {
    let Some(oracle) = find_oracle() else {
        eprintln!("skipping lean_oracle_randomized_sfu_hop_traces (rtci-oracle not built)");
        return;
    };

    let started = Instant::now();
    let mut rng = SplitMix64::new(0x5F00_FEDE_2026);

    let mut commands = Vec::with_capacity(100);
    let mut rust_outputs = Vec::with_capacity(100);
    let mut total_ops = 0usize;

    // 100 randomized multi-region traces x 100 steps = 10,000 HopPath::extend ops
    // across region universes of size 2..=32.
    for trace_idx in 0..100usize {
        let universe_size = 2 + (trace_idx % 31); // sweeps 2..=32
        let origin = rng.gen_range(universe_size as u64) as usize;
        let mut steps = Vec::with_capacity(100);
        for _ in 0..100 {
            let r = rng.gen_range(universe_size as u64) as usize;
            steps.push(r);
        }

        total_ops += steps.len();
        let (cmd, out) = run_hop_trace(origin, &steps, universe_size);
        commands.push(cmd);
        rust_outputs.push(out);
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (cmd, (r, l)) in commands
        .iter()
        .zip(rust_outputs.iter().zip(oracle_outputs.iter()))
    {
        assert_eq!(r, l, "randomized sfu-hop-trace mismatch for `{cmd}`");
    }

    eprintln!(
        "lean_oracle_randomized_sfu_hop_traces: {} extend ops across {} traces matched in {:.2?}",
        total_ops,
        commands.len(),
        started.elapsed()
    );
}

#[test]
fn lean_oracle_sfu_room_isolation_dynacast_drain_and_seq_rewrite() {
    let Some(oracle) = find_oracle() else {
        eprintln!(
            "skipping lean_oracle_sfu_room_isolation_dynacast_drain_and_seq_rewrite (rtci-oracle not built)"
        );
        return;
    };

    let started = Instant::now();
    let mut commands = Vec::new();
    let mut rust_outputs = Vec::new();

    // Part A: Real RoomManager + Room multi-room isolation, Dynacast/BWE layer pause,
    // and graceful drain join rejection cross-checked against `sfu-isolation-trace`.
    {
        let t0 = Instant::now();
        let mut mgr = RoomManager::new(RoomConfig::default());

        // Room 0 (tenant 0): peer 1 (pub), peer 2 (sub), peer 3 (sub)
        // Room 1 (tenant 0): peer 4 (pub), peer 5 (sub)
        // Room 2 (tenant 1): peer 6 (sub)
        let mut ops = Vec::new();
        let mut rust_steps = Vec::new();

        for (room_name, peer_name, pid, tid, rid) in [
            ("room-0", "peer-1", 1usize, 0usize, 0usize),
            ("room-0", "peer-2", 2, 0, 0),
            ("room-0", "peer-3", 3, 0, 0),
            ("room-1", "peer-4", 4, 0, 1),
            ("room-1", "peer-5", 5, 0, 1),
            ("room-2", "peer-6", 6, 1, 2),
        ] {
            let ok = mgr.join_room(room_name, peer_name).expect("active join");
            assert!(ok);
            ops.push(format!("join:{pid}:{tid}:{rid}"));
            rust_steps.push("ok".to_owned());
        }

        // Publish track-1 in room-0 (pub=peer-1) and track-2 in room-1 (pub=peer-4).
        let layers = vec![
            Layer {
                rid: "q".into(),
                bitrate_bps: 150_000.0,
            },
            Layer {
                rid: "f".into(),
                bitrate_bps: 1_200_000.0,
            },
        ];
        {
            let r0 = mgr.room_mut("room-0");
            r0.publish_track(PublishedTrack {
                track_id: "track-1".into(),
                publisher_id: "peer-1".into(),
                kind: RtpCodecKind::Video,
                clock_rate: 90_000,
                codec_rewriter: CodecRewriter::None,
                muted: false,
            });
            r0.set_track_layers("track-1", layers.clone());
            // Same-room subscriptions succeed.
            assert!(r0.subscribe("peer-2", "track-1", TrackPriority::Normal));
            assert!(r0.set_subscription_layer("peer-2", "track-1", Some("q".into())));
            assert!(r0.subscribe("peer-3", "track-1", TrackPriority::Normal));
            assert!(r0.set_subscription_layer("peer-3", "track-1", Some("q".into())));
            // Cross-room subscribe (peer-5 belongs to room-1, not room-0) is rejected.
            assert!(!r0.subscribe("peer-5", "track-1", TrackPriority::Normal));
            // Cross-room track subscribe (track-2 belongs to room-1, not room-0) is rejected.
            assert!(!r0.subscribe("peer-2", "track-2", TrackPriority::Normal));
        }
        {
            let r1 = mgr.room_mut("room-1");
            r1.publish_track(PublishedTrack {
                track_id: "track-2".into(),
                publisher_id: "peer-4".into(),
                kind: RtpCodecKind::Video,
                clock_rate: 90_000,
                codec_rewriter: CodecRewriter::None,
                muted: false,
            });
            r1.set_track_layers("track-2", layers);
            assert!(r1.subscribe("peer-5", "track-2", TrackPriority::Normal));
            assert!(r1.set_subscription_layer("peer-5", "track-2", Some("q".into())));
            assert!(!r1.subscribe("peer-6", "track-2", TrackPriority::Normal));
        }
        ops.extend([
            "sub:2:1:1:0".to_owned(),
            "sub:3:1:1:0".to_owned(),
            "sub:5:1:1:0".to_owned(),
            "sub:2:4:2:0".to_owned(),
            "sub:5:4:2:0".to_owned(),
            "sub:6:4:2:0".to_owned(),
        ]);
        rust_steps.extend(["ok", "ok", "err", "err", "ok", "err"].map(str::to_owned));

        let make_pkt = |ssrc: u32, seq: u16| rtp::Packet {
            header: rtp::header::Header {
                ssrc,
                sequence_number: seq,
                timestamp: u32::from(seq) * 3000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };

        // Forward packet 1 on track-1/q in room-0 -> ONLY peer-2 and peer-3 receive it (zero cross-room leak).
        let (fwd1, _) =
            mgr.room_mut("room-0")
                .ingest_rtp(t0, "track-1", "q", true, &make_pkt(1001, 100));
        let mut recv1: Vec<usize> = fwd1
            .iter()
            .map(|p| {
                p.subscriber_id
                    .strip_prefix("peer-")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            })
            .collect();
        recv1.sort_unstable();
        assert_eq!(recv1, vec![2, 3]);
        ops.push("fwd:1:1:0".to_owned());
        rust_steps.push("2=1,3=1".to_owned());

        // Pause layer "q" via Dynacast (pause all subscriptions to track-1, then advance past hold-down).
        {
            let r0 = mgr.room_mut("room-0");
            assert!(r0.set_subscription_paused("peer-2", "track-1", true));
            assert!(r0.set_subscription_paused("peer-3", "track-1", true));
            let _ = r0.poll_dynacast(t0);
            let t_pause = t0 + r0.dynacast_pause_delay() + Duration::from_secs(1);
            let _ = r0.poll_dynacast(t_pause);
            assert!(r0.is_layer_paused_by_dynacast("track-1", "q"));

            // Paused layer MUST emit ZERO forwarded packets.
            let (fwd_paused, _) =
                r0.ingest_rtp(t_pause, "track-1", "q", true, &make_pkt(1001, 101));
            assert!(fwd_paused.is_empty());
        }
        ops.push("pause:1:1:0:1".to_owned());
        rust_steps.push("ok".to_owned());
        ops.push("fwd:1:1:0".to_owned());
        rust_steps.push("-".to_owned());

        // Resume subscriptions -> Dynacast resumes layer "q" and forwarding resumes continuously.
        let t_resume = t0 + Duration::from_secs(10);
        {
            let r0 = mgr.room_mut("room-0");
            assert!(r0.set_subscription_paused("peer-2", "track-1", false));
            assert!(r0.set_subscription_paused("peer-3", "track-1", false));
            let _ = r0.poll_dynacast(t_resume);
            assert!(!r0.is_layer_paused_by_dynacast("track-1", "q"));

            let (fwd_resumed, _) =
                r0.ingest_rtp(t_resume, "track-1", "q", true, &make_pkt(1001, 102));
            let mut recv: Vec<usize> = fwd_resumed
                .iter()
                .map(|p| {
                    p.subscriber_id
                        .strip_prefix("peer-")
                        .unwrap()
                        .parse::<usize>()
                        .unwrap()
                })
                .collect();
            recv.sort_unstable();
            assert_eq!(recv, vec![2, 3]);
        }
        ops.push("pause:1:1:0:0".to_owned());
        rust_steps.push("ok".to_owned());
        ops.push("fwd:1:1:0".to_owned());
        rust_steps.push("2=2,3=2".to_owned());

        // Begin graceful drain on RoomManager: new joins MUST be rejected with RoomError::NodeDraining,
        // while existing room-1 forwarding continues isolated.
        let _directives = mgr.begin_drain(Some("sfu-node-2".into()), t_resume, None);
        assert!(mgr.is_draining());
        ops.push("drain".to_owned());
        rust_steps.push("ok".to_owned());

        let join_err = mgr.join_room("room-0", "peer-7");
        assert!(matches!(join_err, Err(RoomError::NodeDraining { .. })));
        ops.push("join:7:0:0".to_owned());
        rust_steps.push("err".to_owned());

        // Existing room-1 forwards strictly to peer-5 even while draining.
        let (fwd_r1, _) =
            mgr.room_mut("room-1")
                .ingest_rtp(t_resume, "track-2", "q", true, &make_pkt(2002, 10));
        assert_eq!(fwd_r1.len(), 1);
        assert_eq!(fwd_r1[0].subscriber_id, "peer-5");
        ops.push("fwd:4:2:0".to_owned());
        rust_steps.push("5=1".to_owned());

        commands.push(format!("sfu-isolation-trace {}", ops.join(" ")));
        rust_outputs.push(rust_steps.join(" "));
    }

    // Part B: 20 randomized continuous StreamRewriter traces x 60 events = 1,200 ops
    // mixing forwards, paused drops, and simulcast layer switches vs `sfu-seq-rewrite`.
    {
        let mut rng = SplitMix64::new(0x5F00_1501_2026);
        let base_t = Instant::now();

        for trace_idx in 0..20usize {
            let mut rewriter = StreamRewriter::new(90_000, false);
            let mut active_layer: usize = 0;
            let mut ssrc_seqs = [100u16, 2000u16, 40000u16];
            let ssrcs = [0x1111_0000u32, 0x2222_0000u32, 0x3333_0000u32];
            let mut need_switch = true;
            let mut out_count = 0usize;
            let mut first_out_seq: Option<u16> = None;
            let mut emitted_rel = Vec::new();
            let mut ev_tokens = Vec::with_capacity(60);

            for step in 0..60u64 {
                let now = base_t + Duration::from_millis(step * 33);
                if rng.gen_range(5) == 0 {
                    let new_layer = rng.gen_range(3) as usize;
                    if new_layer != active_layer {
                        active_layer = new_layer;
                        need_switch = true;
                    }
                    ev_tokens.push(format!("s:{new_layer}"));
                } else {
                    let pkt_layer = if rng.gen_range(4) == 0 {
                        rng.gen_range(3) as usize
                    } else {
                        active_layer
                    };
                    let paused = rng.gen_range(6) == 0;
                    ev_tokens.push(format!("f:{pkt_layer}:{}", if paused { 1 } else { 0 }));

                    if pkt_layer == active_layer && !paused {
                        let seq = ssrc_seqs[pkt_layer];
                        ssrc_seqs[pkt_layer] = seq.wrapping_add(1);
                        let mut pkt = rtp::Packet {
                            header: rtp::header::Header {
                                ssrc: ssrcs[pkt_layer],
                                sequence_number: seq,
                                timestamp: (step as u32) * 3000 + (trace_idx as u32) * 900,
                                ..Default::default()
                            },
                            payload: Bytes::from_static(&[0xAA, 0xBB]),
                        };
                        if need_switch || rewriter.source() != Some(ssrcs[pkt_layer]) {
                            rewriter.switch(now, &mut pkt);
                            need_switch = false;
                        } else {
                            assert!(rewriter.rewrite(now, &mut pkt));
                        }
                        let out_seq = pkt.header.sequence_number;
                        let anchor = *first_out_seq.get_or_insert(out_seq);
                        let rel = usize::from(out_seq.wrapping_sub(anchor)) + 1;
                        out_count += 1;
                        assert_eq!(
                            rel, out_count,
                            "StreamRewriter output seq must increase strictly by +1 across layer switches"
                        );
                        emitted_rel.push(rel.to_string());
                    }
                }
            }

            commands.push(format!("sfu-seq-rewrite 0 0 {}", ev_tokens.join(" ")));
            let seq_str = if emitted_rel.is_empty() {
                "-".to_owned()
            } else {
                emitted_rel.join(",")
            };
            rust_outputs.push(format!("ok {out_count} {seq_str}"));
        }
    }

    let oracle_outputs = run_oracle_batch(&oracle, &commands);
    for (cmd, (r, l)) in commands
        .iter()
        .zip(rust_outputs.iter().zip(oracle_outputs.iter()))
    {
        assert_eq!(r, l, "sfu-isolation oracle mismatch for `{cmd}`");
    }

    eprintln!(
        "lean_oracle_sfu_room_isolation_dynacast_drain_and_seq_rewrite: {} traces matched in {:.2?}",
        commands.len(),
        started.elapsed()
    );
}
