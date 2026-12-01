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
//! normalised. Accepted differences, each with its reason, are listed in `DIFFERENCES`: a
//! rule says which lines of the base may be missing from the head (never a line the head
//! has and the base has not), or how a datagram of the head may differ from the base's at
//! the same place; each line accepted is printed, and any other difference fails.

use super::robustness_test::*;
use super::*;
use crate::chunk::chunk_forward_tsn::{ChunkForwardTsn, ChunkForwardTsnStream};
use crate::chunk::chunk_i_forward_tsn::{ChunkIForwardTsn, ChunkIForwardTsnStream};
use crate::chunk::chunk_reconfig::ChunkReconfig;
use crate::chunk::chunk_selective_ack::GapAckBlock;
use crate::param::param_outgoing_reset_request::ParamOutgoingResetRequest;
use crypto::{CryptoError, RTCCrypto, RTCCryptoProvider, RTCRandom};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Mutex;

/// Seeds: I-DATA (even) and DATA (odd).
const SEEDS: [u64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const STEPS: u32 = 300;
const STREAMS: u16 = 4;

/// A kind of line the base has and the head may not.
#[derive(Clone, Copy, Debug)]
enum Accepted {
    /// `<seed> <step> event Stream(Readable { id: <n> })` at a step whose input was a
    /// FORWARD TSN (DATA seeds, not I-FORWARD-TSN).
    ReadableRepeatedByForwardTsn,
    /// `<seed> <step> out <hex>` whose datagram is the base's but for the I bit (RFC 7053)
    /// set on DATA or I-DATA chunks that had it clear, and the checksum (the head's valid),
    /// at a step at or after the first at which the association sent an Outgoing SSN Reset
    /// Request (a RE-CONFIG chunk carrying parameter type 13). A line pair, not a base line.
    ImmediateSackWhileResetUnderWay,
}

/// The accepted differences, each with why.
const DIFFERENCES: &[(Accepted, &str)] = &[
    (
        Accepted::ReadableRepeatedByForwardTsn,
        "perf-1 item 3 (coordinator's decision, 2026-11-30): a FORWARD TSN visits only the streams \
     whose unordered data it changes, not every stream holding data, so it no longer raises \
     Readable again for a stream it did not touch: that stream was announced when its data \
     became readable, and the repeat told the application nothing. Streams it changes, and \
     the streams it names, are announced as before.",
    ),
    (
        Accepted::ImmediateSackWhileResetUnderWay,
        "perf-3 (CHANGELOG [Unreleased] Behaviour changes, \"SCTP asks for an immediate SACK on \
         the last DATA before a stream reset\"; RFC 7053 section 5.1: \"The sending of an \
         Outgoing SSN Reset Request Parameter or an SSN/TSN Reset Request Parameter is \
         pending\"): the last DATA of a pass carries the I bit while a reset is under way. \
         The generator's peer never answers the association's own reset requests, so once \
         one is sent the reset stays in flight and every later pass's last DATA (and its \
         retransmissions) asks for an immediate SACK. Nothing else in the datagram changes.",
    ),
];

/// Whether `line` of the base is of an accepted kind, `forward_tsn_steps` being the steps
/// whose input was a FORWARD TSN.
fn accepted_kind(line: &str, forward_tsn_steps: &HashSet<(u64, u32)>) -> Option<Accepted> {
    let mut words = line.splitn(4, ' ');
    let seed: u64 = words.next()?.parse().ok()?;
    let step: u32 = words.next()?.parse().ok()?;
    let rest = (words.next()?, words.next()?);
    DIFFERENCES
        .iter()
        .map(|(kind, _)| *kind)
        .find(|kind| match kind {
            Accepted::ReadableRepeatedByForwardTsn => {
                rest.0 == "event"
                    && rest.1.starts_with("Stream(Readable { id: ")
                    && rest.1.ends_with(" })")
                    && forward_tsn_steps.contains(&(seed, step))
            }
            Accepted::ImmediateSackWhileResetUnderWay => false,
        })
}

/// A chunk of a datagram: (offset, type, flags, value).
type RawChunk<'a> = (usize, u8, u8, &'a [u8]);

/// The chunks of a datagram.
fn datagram_chunks(raw: &[u8]) -> Option<Vec<RawChunk<'_>>> {
    let mut chunks = vec![];
    let mut at = 12;
    while at < raw.len() {
        let header = raw.get(at..at + 4)?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let value = raw.get(at + 4..at + length.max(4))?;
        chunks.push((at, header[0], header[1], value));
        at += (length.max(4) + 3) & !3;
    }
    Some(chunks)
}

/// Per seed, the first step whose datagrams carry an Outgoing SSN Reset Request (RE-CONFIG,
/// parameter type 13) the association sent, read from `lines` (a transcript).
fn first_reset_request_steps(lines: &[&str]) -> HashMap<u64, u32> {
    let mut first = HashMap::new();
    for line in lines {
        let mut words = line.splitn(4, ' ');
        let (Some(seed), Some(step), Some("out"), Some(hex)) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        let (Ok(seed), Ok(step)) = (seed.parse::<u64>(), step.parse::<u32>()) else {
            continue;
        };
        let Some(raw) = unhex(hex) else { continue };
        let Some(chunks) = datagram_chunks(&raw) else {
            continue;
        };
        let requests = chunks.iter().any(|&(_, typ, _, value)| {
            let mut at = 0;
            let mut found = false;
            while typ == 130 && at + 4 <= value.len() {
                let param = u16::from_be_bytes([value[at], value[at + 1]]);
                let length = usize::from(u16::from_be_bytes([value[at + 2], value[at + 3]]));
                found |= param == 13;
                at += (length.max(4) + 3) & !3;
            }
            found
        });
        if requests {
            first.entry(seed).or_insert(step);
        }
    }
    first
}

fn unhex(hex: &str) -> Option<Vec<u8>> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Whether the head's line `got` is the base's `want` but for the I bit of
/// [`Accepted::ImmediateSackWhileResetUnderWay`], `reset_from` being
/// [`first_reset_request_steps`] of the base.
fn immediate_sack_only(want: &str, got: &str, reset_from: &HashMap<u64, u32>) -> bool {
    let (mut w, mut g) = (want.splitn(4, ' '), got.splitn(4, ' '));
    let prefix = (w.next(), w.next(), w.next());
    if prefix != (g.next(), g.next(), g.next()) || prefix.2 != Some("out") {
        return false;
    }
    let (Some(Ok(seed)), Some(Ok(step))) = (
        prefix.0.map(str::parse::<u64>),
        prefix.1.map(str::parse::<u32>),
    ) else {
        return false;
    };
    if reset_from.get(&seed).is_none_or(|&first| step < first) {
        return false;
    }
    let (Some(base), Some(head)) = (w.next().and_then(unhex), g.next().and_then(unhex)) else {
        return false;
    };
    let (Some(base_chunks), Some(head_chunks)) = (datagram_chunks(&base), datagram_chunks(&head))
    else {
        return false;
    };
    if base.len() != head.len()
        || base[..8] != head[..8]
        || base_chunks.len() != head_chunks.len()
        || crate::util::generate_packet_checksum(&Bytes::copy_from_slice(&head)).to_le_bytes()
            != head[8..12]
    {
        return false;
    }
    let mut changed = false;
    for (b, h) in base_chunks.iter().zip(&head_chunks) {
        if (b.0, b.1, b.3) != (h.0, h.1, h.3) {
            return false;
        }
        if b.2 != h.2 {
            // DATA (0) or I-DATA (64), the I bit (0x08) set in the head and clear in the base.
            if !matches!(b.1, 0 | 64) || b.2 & 0x08 != 0 || b.2 | 0x08 != h.2 {
                return false;
            }
            changed = true;
        }
    }
    changed
}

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

/// One run: the transcript lines of `seed`, and the steps whose input was a FORWARD TSN.
fn run(seed: u64) -> (Vec<String>, HashSet<(u64, u32)>) {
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
    let mut forward_tsn_steps = HashSet::new();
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
                    forward_tsn_steps.insert((seed, step));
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
    (out, forward_tsn_steps)
}

/// The transcript of every seed, and the steps whose input was a FORWARD TSN.
fn transcript() -> (Vec<String>, HashSet<(u64, u32)>) {
    let mut lines = vec![];
    let mut steps = HashSet::new();
    for &seed in &SEEDS {
        let (l, s) = run(seed);
        lines.extend(l);
        steps.extend(s);
    }
    (lines, steps)
}

/// The head's outputs equal the base's for every seed, but the listed differences.
#[test]
fn the_association_behaves_as_the_base_did_for_every_seed() {
    let (lines, forward_tsn_steps) = transcript();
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
    let reset_from = first_reset_request_steps(&expected);
    // The base's lines of an accepted kind that the head has fewer of (each line names its
    // seed and step): those, and only those, are left out of the base before the comparison.
    let mut head_count: HashMap<&str, usize> = HashMap::new();
    for line in &lines {
        *head_count.entry(line.as_str()).or_default() += 1;
    }
    let mut base_count: HashMap<&str, usize> = HashMap::new();
    for line in &expected {
        *base_count.entry(line).or_default() += 1;
    }
    let mut surplus: HashMap<&str, usize> = HashMap::new();
    for (line, &n) in &base_count {
        let have = head_count.get(line).copied().unwrap_or(0);
        if n > have && accepted_kind(line, &forward_tsn_steps).is_some() {
            surplus.insert(line, n - have);
        }
    }
    let mut kept = vec![];
    let mut left_out = vec![];
    for line in expected {
        match surplus.get_mut(line) {
            Some(n) if *n > 0 => {
                *n -= 1;
                left_out.push(line);
            }
            _ => kept.push(line),
        }
    }
    for line in &left_out {
        eprintln!("accepted difference (base only): {line}");
    }
    eprintln!(
        "{} lines of the base left out as accepted differences; {} compared",
        left_out.len(),
        kept.len()
    );
    let mut differences = vec![];
    let mut immediate_sack = 0;
    for i in 0..kept.len().max(lines.len()) {
        let (want, got) = (kept.get(i).copied(), lines.get(i).map(String::as_str));
        if let (Some(w), Some(g)) = (want, got)
            && w != g
            && immediate_sack_only(w, g, &reset_from)
        {
            eprintln!("accepted difference (I bit while a reset is under way): {g}");
            immediate_sack += 1;
            continue;
        }
        if want != got {
            differences.push(format!("line {i}:\n  base: {want:?}\n  head: {got:?}"));
            if differences.len() >= 5 {
                break;
            }
        }
    }
    eprintln!("{immediate_sack} datagrams accepted with the I bit set while a reset is under way");
    assert!(
        differences.is_empty(),
        "{} lines; first differences (after the accepted ones):\n{}",
        lines.len(),
        differences.join("\n")
    );
}

/// The same seed gives the same transcript twice in one process: the recording is not at the
/// mercy of anything but its seed.
#[test]
fn a_seed_gives_the_same_transcript_every_time() {
    assert_eq!(run(3).0, run(3).0);
    assert_eq!(run(4).0, run(4).0);
}
