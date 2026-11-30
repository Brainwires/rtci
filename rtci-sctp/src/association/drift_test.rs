//! A guard against behaviour drift while the association's bookkeeping is rewritten (perf-1):
//! a deterministic generator of peer input (DATA and I-DATA in adversarial and random orders,
//! duplicates, FORWARD TSN and I-FORWARD-TSN, SACKs with gap blocks and duplicate TSNs, RE-CONFIG
//! outgoing reset requests, timeouts) drives an association whose random values come from a
//! seeded source, and every observable output is recorded: each datagram sent, byte for byte;
//! the events raised; the messages and parts the application reads. The recording made on the
//! base commit (b9fc49e3, train 38 before perf-1) is committed as the expected transcript
//! (`drift_transcript.txt`), and the test asserts the head produces the same, line by line.
//!
//! Record (on the base, or after an accepted difference) with
//! `RTCI_SCTP_DRIFT_RECORD=1 cargo test -p rtci-sctp --lib drift_test -- --nocapture`: the
//! transcript is printed between `DRIFT-BEGIN` and `DRIFT-END`, each line prefixed `DRIFT `.
//!
//! Normalisation: the events raised by one input are compared in sorted order (their order
//! among streams follows hash-map iteration, which is not a behaviour). Nothing else is
//! normalised. Accepted differences, each with its reason, are listed in `DIFFERENCES`.

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_forward_tsn::{ChunkForwardTsn, ChunkForwardTsnStream};
use crate::chunk::chunk_i_forward_tsn::{ChunkIForwardTsn, ChunkIForwardTsnStream};
use crate::chunk::chunk_reconfig::ChunkReconfig;
use crate::chunk::chunk_selective_ack::GapAckBlock;
use crate::param::param_outgoing_reset_request::ParamOutgoingResetRequest;
use crypto::{CryptoError, RTCCrypto, RTCCryptoProvider, RTCRandom};
use std::fmt::Write as _;
use std::sync::Mutex;

/// Seeds: I-DATA (even) and DATA (odd).
const SEEDS: [u64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const STEPS: u32 = 300;
const STREAMS: u16 = 4;

/// Lines of the transcript that may differ from the base's, each with why: `(line prefix,
/// reason)`. Empty: perf-1 changes no output.
const DIFFERENCES: &[(&str, &str)] = &[];

/// The built-in crypto with a counter for its randomness: the same values in every run.
struct Seeded {
    inner: Arc<dyn RTCCryptoProvider>,
    next: Mutex<u64>,
}

impl RTCCryptoProvider for Seeded {
    fn name(&self) -> &'static str {
        "seeded"
    }

    fn crypto(&self) -> &dyn RTCCrypto {
        self.inner.crypto()
    }

    fn random(&self) -> &dyn RTCRandom {
        self
    }
}

impl RTCRandom for Seeded {
    fn fill(&self, output: &mut [u8]) -> std::result::Result<(), CryptoError> {
        let mut next = self
            .next
            .lock()
            .map_err(|_| CryptoError::RandomnessFailed)?;
        for byte in output.iter_mut() {
            *next = next
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *byte = (*next >> 56) as u8;
        }
        Ok(())
    }
}

/// The generator's own randomness (xorshift).
struct Gen(u64);

impl Gen {
    fn next(&mut self, bound: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % u64::from(bound.max(1))) as u32
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn association(seed: u64, interleaving: bool, now: Instant) -> Association {
    let provider: Arc<dyn RTCCryptoProvider> = Arc::new(Seeded {
        inner: crypto::default_provider().expect("a crypto provider"),
        next: Mutex::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
    });
    let mut a = Association::new(
        None,
        Arc::new(TransportConfig::default().with_max_receive_buffer_size(16 * 1024)),
        1400,
        0,
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        TransportProtocol::UDP,
        now,
        crate::util::RandomSource::new(Some(provider)),
    );
    a.max_burst = None;
    a.control_queue.clear();
    a.timers.stop(Timer::T1Init);
    a.set_state(AssociationState::Established);
    a.use_forward_tsn = true;
    if interleaving {
        a.set_interleaving(true);
    }
    a
}

/// One run: the transcript lines of `seed`.
fn run(seed: u64) -> Vec<String> {
    let interleaving = seed.is_multiple_of(2);
    let start = Instant::now();
    let mut now = start;
    let mut a = association(seed, interleaving, now);
    let mut g = Gen(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
    let ppi = PayloadProtocolIdentifier::Binary;
    let base = a.peer_last_tsn;
    let first_sent = a.my_next_tsn;
    let mut rsn = base.wrapping_add(1);
    let mut out = vec![];
    let _ = a.open_stream(1, ppi);
    for step in 0..STEPS {
        let mut chunks: Vec<Vec<u8>> = vec![];
        let action = g.next(12);
        match action {
            0..=5 => {
                for _ in 0..1 + g.next(3) {
                    let tsn = base.wrapping_add(1 + g.next(64));
                    let shape = g.next(4);
                    let (beginning, ending) = match shape {
                        0 => (true, true),
                        1 => (true, false),
                        2 => (false, true),
                        _ => (false, false),
                    };
                    let len = 1 + g.next(3) as usize;
                    let sequence = g.next(8);
                    chunks.push(chunk_bytes(&ChunkPayloadData {
                        tsn,
                        stream_identifier: g.next(u32::from(STREAMS)) as u16,
                        stream_sequence_number: if interleaving { 0 } else { sequence as u16 },
                        i_data: interleaving,
                        mid: if interleaving { sequence } else { 0 },
                        fsn: if interleaving && !beginning {
                            1 + g.next(6)
                        } else {
                            0
                        },
                        unordered: g.next(3) == 0,
                        beginning_fragment: beginning,
                        ending_fragment: ending,
                        payload_type: ppi,
                        user_data: Bytes::from(vec![(step % 251) as u8; len]),
                        ..Default::default()
                    }));
                }
            }
            6 => {
                let new_cumulative_tsn = a.peer_last_tsn.wrapping_add(1 + g.next(6));
                if interleaving {
                    chunks.push(chunk_bytes(&ChunkIForwardTsn {
                        new_cumulative_tsn,
                        streams: (0..g.next(3))
                            .map(|_| ChunkIForwardTsnStream {
                                identifier: g.next(u32::from(STREAMS)) as u16,
                                unordered: g.next(2) == 0,
                                mid: g.next(8),
                            })
                            .collect(),
                    }));
                } else {
                    chunks.push(chunk_bytes(&ChunkForwardTsn {
                        new_cumulative_tsn,
                        streams: (0..g.next(3))
                            .map(|_| ChunkForwardTsnStream {
                                identifier: g.next(u32::from(STREAMS)) as u16,
                                sequence: g.next(8) as u16,
                            })
                            .collect(),
                    }));
                }
            }
            7 => {
                if let Ok(mut s) = a.stream(1) {
                    for _ in 0..1 + g.next(3) {
                        let _ = s.write_sctp(
                            now,
                            &Bytes::from(vec![7u8; 1 + g.next(300) as usize]),
                            ppi,
                        );
                    }
                }
            }
            8 => {
                let sent = a.my_next_tsn.wrapping_sub(first_sent);
                let acked = a.cumulative_tsn_ack_point;
                let outstanding = a.my_next_tsn.wrapping_sub(acked).wrapping_sub(1);
                let cumulative = acked.wrapping_add(g.next(outstanding.min(60_000) + 1));
                let room = a
                    .my_next_tsn
                    .wrapping_sub(cumulative)
                    .wrapping_sub(1)
                    .min(60_000);
                chunks.push(chunk_bytes(&ChunkSelectiveAck {
                    cumulative_tsn_ack: cumulative,
                    advertised_receiver_window_credit: 1 << 20,
                    gap_ack_blocks: (0..if room == 0 { 0 } else { g.next(5) })
                        .map(|_| {
                            let (x, y) = (1 + g.next(room.max(1)), 1 + g.next(room.max(1)));
                            let (start, end) = if g.next(6) == 0 {
                                (x.max(y), x.min(y))
                            } else {
                                (x.min(y), x.max(y))
                            };
                            GapAckBlock {
                                start: start.min(u32::from(u16::MAX)) as u16,
                                end: end.min(room.max(1)).min(u32::from(u16::MAX)) as u16,
                            }
                        })
                        .collect(),
                    duplicate_tsn: (0..g.next(4))
                        .map(|_| first_sent.wrapping_add(g.next(sent.max(1))))
                        .collect(),
                }));
            }
            9 => {
                let streams: Vec<u16> = (0..g.next(4))
                    .map(|_| g.next(u32::from(STREAMS)) as u16)
                    .collect();
                chunks.push(chunk_bytes(&ChunkReconfig {
                    param_a: Some(Box::new(ParamOutgoingResetRequest {
                        reconfig_request_sequence_number: rsn,
                        reconfig_response_sequence_number: a.my_next_tsn.wrapping_sub(1),
                        sender_last_tsn: a.peer_last_tsn.wrapping_add(g.next(4)),
                        stream_identifiers: streams,
                    })),
                    param_b: None,
                }));
                rsn = rsn.wrapping_add(1);
            }
            _ => {
                now += Duration::from_millis(u64::from(10 + g.next(800)));
                a.handle_timeout(now);
            }
        }
        if !chunks.is_empty() {
            let packet = packet_to(&a, &chunks);
            inject(&mut a, now, packet);
        }
        a.handle_timeout(now);
        for datagram in sent_datagrams(&mut a, now) {
            out.push(format!("{seed} {step} out {}", hex(&datagram)));
        }
        let mut events = vec![];
        while let Some(event) = a.poll() {
            events.push(format!("{seed} {step} event {event:?}"));
        }
        events.sort();
        out.extend(events);
        for s in 0..STREAMS {
            let Ok(mut stream) = a.stream(s) else {
                continue;
            };
            for _ in 0..64 {
                let read = if g.next(4) == 0 {
                    stream.read_part().ok().flatten().map(|p| {
                        (
                            p.chunks,
                            format!(" part first={} end={}", p.first, p.end_of_record),
                        )
                    })
                } else {
                    stream
                        .read_sctp()
                        .ok()
                        .flatten()
                        .map(|c| (c, String::new()))
                };
                let Some((chunks, how)) = read else {
                    break;
                };
                let mut buf = vec![0u8; chunks.len()];
                let n = chunks.read(&mut buf).unwrap_or(0);
                out.push(format!("{seed} {step} read {s}{how} {}", hex(&buf[..n])));
            }
        }
        if a.is_ended() {
            out.push(format!("{seed} {step} ended"));
            break;
        }
    }
    out
}

/// The transcript of every seed.
fn transcript() -> Vec<String> {
    SEEDS.iter().flat_map(|&seed| run(seed)).collect()
}

/// The head's outputs equal the base's for every seed, but the listed differences.
#[test]
fn the_association_behaves_as_the_base_did_for_every_seed() {
    let lines = transcript();
    if std::env::var_os("RTCI_SCTP_DRIFT_RECORD").is_some() {
        println!("DRIFT-BEGIN");
        for line in &lines {
            println!("DRIFT {line}");
        }
        println!("DRIFT-END");
        return;
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/association/drift_transcript.txt");
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e} (record it on the base: see the module doc)",
            path.display()
        )
    });
    let expected: Vec<&str> = expected.lines().collect();
    let accepted = |line: &str| {
        DIFFERENCES
            .iter()
            .any(|(prefix, _)| line.starts_with(prefix))
    };
    let mut differences = vec![];
    for i in 0..expected.len().max(lines.len()) {
        let (want, got) = (expected.get(i).copied(), lines.get(i).map(String::as_str));
        if want != got && !want.is_some_and(accepted) && !got.is_some_and(accepted) {
            differences.push(format!("line {i}:\n  base: {want:?}\n  head: {got:?}"));
            if differences.len() >= 5 {
                break;
            }
        }
    }
    assert!(
        differences.is_empty(),
        "{} lines; first differences:\n{}",
        lines.len(),
        differences.join("\n")
    );
}

/// The same seed gives the same transcript twice in one process: the recording is not at the
/// mercy of anything but its seed.
#[test]
fn a_seed_gives_the_same_transcript_every_time() {
    assert_eq!(run(3), run(3));
    assert_eq!(run(4), run(4));
}
