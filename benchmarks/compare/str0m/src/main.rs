//! bench-str0m: the str0m driver of the comparison harness (`benchmarks/compare/README.md`).
//!
//! str0m does no I/O, so this driver is the event loop its README describes: each `Rtc` owns a
//! loopback UDP socket; after every input (`Input::Receive`, `Input::Timeout`) and every
//! mutation (a channel write, an RTP write) `poll_output` is drained to its timeout, transmits
//! go to the socket, events are acted on. The connections are spread over one "shard" thread
//! per available core (mio readiness and a timer heap per shard); the two ends of a pair sit on
//! different shards, and a forwarder's connections all sit on one shard, where it writes each
//! packet it reads to every subscriber's stream directly (str0m's own SFU example keeps every
//! connection of a room on one thread).
//!
//! Descriptions are exchanged in-process before the connections start (`sdp_api`: the offer
//! carries each side's host candidate). Media runs in RTP mode (`set_rtp_mode`, raw packets
//! written with `StreamTx::write_rtp`, nackable, read as `Event::RtpPacket`). str0m's
//! bandwidth estimation is off by default and stays off. SCTP send buffer: 4 MiB
//! (`set_sctp_max_buffered_amount`; the default 128 KiB is below the high watermark).

use bench_common::{
    Args, Counters, Failure, HIGH_WATER, IDLE_CONCURRENCY, LOW_WATER, Outcome, PACING_TICK, Pacer,
    RTT_WARMUP, Scenario, Snapshot, alloc,
};
use mio::net::UdpSocket;
use mio::{Events, Interest, Poll, Token, Waker};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::{ChannelConfig, ChannelId};
use str0m::media::{Direction, MediaKind, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::RtpWrite;
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

bench_common::install_counting_allocator!();

const STACK: &str = "str0m";
const VERSION: &str = "0.26.0";
const WAKER: Token = Token(usize::MAX);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What the main thread sees of a connection.
#[derive(Default)]
struct ConnStatus {
    connected: AtomicBool,
    open: AtomicBool,
    failed: AtomicBool,
}

/// Round trips of the rtt scenario, run by the pinging connection itself.
struct Ping {
    size: usize,
    total: u64,
    next: u64,
    sent_at: Instant,
    samples: Vec<Duration>,
    done: Option<mpsc::Sender<Vec<Duration>>>,
}

/// What a connection does with what it reads.
enum Role {
    Plain,
    BulkSender(Vec<u8>),
    Sink(Arc<Counters>),
    Echo,
    Pinger(Ping),
    /// The ids of the subscribers' connections (on this shard).
    Forwarder(Vec<usize>),
}

/// Paced media of a sending connection.
struct Paced {
    pps: u32,
    pacer: Option<Pacer>,
    payload: Arc<[u8]>,
    sent: Arc<AtomicU64>,
}

/// A connection's send-only video stream.
struct MediaTx {
    mid: Mid,
    pt: Option<Pt>,
    seq: u64,
    paced: Option<Paced>,
}

struct Conn {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    next_timeout: Option<Instant>,
    status: Arc<ConnStatus>,
    role: Role,
    channel: Option<ChannelId>,
    media: Option<MediaTx>,
}

enum Cmd {
    Add(usize, Box<Conn>),
    Remove(usize),
}

/// A packet the forwarder passes on: sequence number, timestamp, marker, payload.
type Forwarded = (u64, u32, bool, Arc<[u8]>);

struct Shard {
    poll: Poll,
    rx: mpsc::Receiver<Cmd>,
    conns: HashMap<usize, Conn>,
    heap: BinaryHeap<Reverse<(Instant, usize)>>,
    senders: Vec<usize>,
    go: Arc<AtomicBool>,
    next_tick: Instant,
}

#[derive(Clone)]
struct ShardHandle {
    tx: mpsc::Sender<Cmd>,
    waker: Arc<Waker>,
}

impl ShardHandle {
    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
        let _ = self.waker.wake();
    }
}

/// Sends messages until the channel's buffered amount reaches the high watermark.
fn fill(rtc: &mut Rtc, id: ChannelId, message: &[u8]) {
    let Some(mut ch) = rtc.channel(id) else {
        return;
    };
    ch.set_buffered_amount_low_threshold(LOW_WATER);
    while ch.buffered_amount() < HIGH_WATER {
        if !matches!(ch.write(true, message), Ok(true)) {
            return;
        }
    }
}

fn send_ping(rtc: &mut Rtc, id: ChannelId, ping: &mut Ping) {
    let message = bench_common::payload(ping.size, ping.next);
    ping.sent_at = Instant::now();
    if let Some(mut ch) = rtc.channel(id) {
        let _ = ch.write(true, &message);
    }
}

/// Writes RTP packets on the connection's video stream.
fn write_media(conn: &mut Conn, packets: impl IntoIterator<Item = Forwarded>) -> u64 {
    let Some(media) = conn.media.as_mut() else {
        return 0;
    };
    if media.pt.is_none() {
        media.pt = conn
            .rtc
            .media(media.mid)
            .and_then(|m| m.remote_pts().first().copied());
    }
    let Some(pt) = media.pt else {
        return 0;
    };
    let now = Instant::now();
    let mut api = conn.rtc.direct_api();
    let Some(tx) = api.stream_tx_by_mid(media.mid, None) else {
        return 0;
    };
    let mut n = 0;
    for (seq, time, marker, payload) in packets {
        tx.write_rtp(
            RtpWrite::new(pt, seq.into(), time, now, payload)
                .marker(marker)
                .nackable(true),
        );
        n += 1;
    }
    n
}

impl Shard {
    fn new(go: Arc<AtomicBool>) -> std::io::Result<(Self, ShardHandle)> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKER)?);
        let (tx, rx) = mpsc::channel();
        Ok((
            Self {
                poll,
                rx,
                conns: HashMap::new(),
                heap: BinaryHeap::new(),
                senders: vec![],
                go,
                next_tick: Instant::now(),
            },
            ShardHandle { tx, waker },
        ))
    }

    fn run(mut self) {
        let mut events = Events::with_capacity(1024);
        let mut buf = vec![0u8; 2048];
        loop {
            let now = Instant::now();
            let mut deadline = now + Duration::from_millis(50);
            if let Some(Reverse((t, _))) = self.heap.peek() {
                deadline = deadline.min(*t);
            }
            let pacing = !self.senders.is_empty() && self.go.load(Ordering::Relaxed);
            if pacing {
                deadline = deadline.min(self.next_tick);
            }
            if self
                .poll
                .poll(&mut events, Some(deadline.saturating_duration_since(now)))
                .is_err()
            {
                continue;
            }
            for event in events.iter() {
                if event.token() == WAKER {
                    if !self.commands() {
                        return;
                    }
                } else {
                    self.read(event.token().0, &mut buf);
                }
            }
            self.timers();
            let now = Instant::now();
            if pacing && now >= self.next_tick {
                self.next_tick = now + PACING_TICK;
                for id in self.senders.clone() {
                    self.pace(id, now);
                }
            }
        }
    }

    /// Takes the commands waiting; false when the main thread is gone.
    fn commands(&mut self) -> bool {
        loop {
            match self.rx.try_recv() {
                Ok(Cmd::Add(id, mut conn)) => {
                    if self
                        .poll
                        .registry()
                        .register(&mut conn.socket, Token(id), Interest::READABLE)
                        .is_err()
                    {
                        conn.status.failed.store(true, Ordering::SeqCst);
                        continue;
                    }
                    if conn.media.as_ref().is_some_and(|m| m.paced.is_some()) {
                        self.senders.push(id);
                    }
                    let _ = conn.rtc.handle_input(Input::Timeout(Instant::now()));
                    self.conns.insert(id, *conn);
                    self.drain(id);
                }
                Ok(Cmd::Remove(id)) => {
                    if let Some(mut conn) = self.conns.remove(&id) {
                        let _ = self.poll.registry().deregister(&mut conn.socket);
                    }
                    self.senders.retain(|s| *s != id);
                }
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn read(&mut self, id: usize, buf: &mut [u8]) {
        loop {
            let Some(conn) = self.conns.get_mut(&id) else {
                return;
            };
            let (n, source) = match conn.socket.recv_from(buf) {
                Ok(r) => r,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(_) => return,
            };
            let Ok(contents) = (&buf[..n]).try_into() else {
                continue;
            };
            let input = Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source,
                    destination: conn.local,
                    contents,
                },
            );
            if conn.rtc.accepts(&input) {
                let _ = conn.rtc.handle_input(input);
                self.drain(id);
            }
        }
    }

    fn timers(&mut self) {
        let now = Instant::now();
        while let Some(&Reverse((t, id))) = self.heap.peek() {
            if t > now {
                return;
            }
            self.heap.pop();
            let Some(conn) = self.conns.get_mut(&id) else {
                continue;
            };
            if conn.next_timeout != Some(t) {
                continue; // superseded
            }
            conn.next_timeout = None;
            let _ = conn.rtc.handle_input(Input::Timeout(now));
            self.drain(id);
        }
    }

    fn pace(&mut self, id: usize, now: Instant) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        let Some(media) = conn.media.as_mut() else {
            return;
        };
        let Some(paced) = media.paced.as_mut() else {
            return;
        };
        let pacer = paced.pacer.get_or_insert_with(|| Pacer::new(paced.pps));
        let n = pacer.due(now);
        let first = media.seq;
        media.seq += n;
        let payload = paced.payload.clone();
        let sent = paced.sent.clone();
        let packets = (first..first + n).map(|s| {
            (
                s + 1,
                (s as u32 + 1).wrapping_mul(3000),
                true,
                payload.clone(),
            )
        });
        let written = write_media(conn, packets);
        sent.fetch_add(written, Ordering::Relaxed);
        self.drain(id);
    }

    /// Drains `poll_output` to its timeout, then passes on what a forwarder read.
    fn drain(&mut self, id: usize) {
        let mut forwarded: Vec<Forwarded> = vec![];
        let outs: Vec<usize>;
        {
            let Shard { conns, heap, .. } = self;
            let Some(conn) = conns.get_mut(&id) else {
                return;
            };
            loop {
                match conn.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        if conn.next_timeout != Some(t) {
                            conn.next_timeout = Some(t);
                            heap.push(Reverse((t, id)));
                        }
                        break;
                    }
                    Ok(Output::Transmit(t)) => {
                        let _ = conn.socket.send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Event(e)) => on_event(conn, e, &mut forwarded),
                    Err(_) => {
                        conn.status.failed.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
            outs = match &conn.role {
                Role::Forwarder(outs) if !forwarded.is_empty() => outs.clone(),
                _ => return,
            };
        }
        for out in outs {
            if let Some(conn) = self.conns.get_mut(&out) {
                write_media(conn, forwarded.iter().cloned());
                self.drain(out);
            }
        }
    }
}

fn on_event(conn: &mut Conn, event: Event, forwarded: &mut Vec<Forwarded>) {
    match event {
        Event::Connected => conn.status.connected.store(true, Ordering::SeqCst),
        Event::ChannelOpen(id, _) => {
            conn.channel = Some(id);
            conn.status.open.store(true, Ordering::SeqCst);
            match &mut conn.role {
                Role::BulkSender(message) => fill(&mut conn.rtc, id, message),
                Role::Pinger(ping) => send_ping(&mut conn.rtc, id, ping),
                _ => {}
            }
        }
        Event::ChannelBufferedAmountLow(id) => {
            if let Role::BulkSender(message) = &conn.role {
                fill(&mut conn.rtc, id, message);
            }
        }
        Event::ChannelData(d) => match &mut conn.role {
            Role::Sink(c) => c.add(d.data.len()),
            Role::Echo => {
                if let Some(mut ch) = conn.rtc.channel(d.id) {
                    let _ = ch.write(d.binary, &d.data);
                }
            }
            Role::Pinger(ping) if bench_common::seq_of(&d.data) == Some(ping.next) => {
                if ping.next >= RTT_WARMUP as u64 {
                    ping.samples.push(ping.sent_at.elapsed());
                }
                ping.next += 1;
                if ping.next < ping.total {
                    send_ping(&mut conn.rtc, d.id, ping);
                } else if let Some(done) = ping.done.take() {
                    let _ = done.send(std::mem::take(&mut ping.samples));
                }
            }
            _ => {}
        },
        Event::RtpPacket(p) => match &conn.role {
            Role::Sink(c) => c.add(p.payload.len()),
            Role::Forwarder(_) => forwarded.push((
                *p.seq_no,
                p.header.timestamp,
                p.header.marker,
                p.payload.clone(),
            )),
            _ => {}
        },
        _ => {}
    }
}

/// The shards, one per available core, and the ids handed to connections.
struct Pool {
    shards: Vec<ShardHandle>,
    next_id: AtomicUsize,
    go: Arc<AtomicBool>,
}

impl Pool {
    fn new() -> std::io::Result<Self> {
        let n = std::thread::available_parallelism().map_or(2, |n| n.get());
        let go = Arc::new(AtomicBool::new(false));
        let mut shards = vec![];
        for i in 0..n {
            let (shard, handle) = Shard::new(go.clone())?;
            std::thread::Builder::new()
                .name(format!("shard-{i}"))
                .spawn(move || shard.run())?;
            shards.push(handle);
        }
        Ok(Self {
            shards,
            next_id: AtomicUsize::new(0),
            go,
        })
    }

    fn shard(&self, i: usize) -> &ShardHandle {
        &self.shards[i % self.shards.len()]
    }

    fn id(&self) -> usize {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Default)]
struct PairSpec {
    channel: bool,
    ordered: bool,
    video: bool,
}

fn rtc(spec: PairSpec) -> Rtc {
    let mut config = RtcConfig::new().set_sctp_max_buffered_amount(4 << 20);
    if spec.video {
        config = config.clear_codecs().enable_vp8(true).set_rtp_mode(true);
    }
    config.build(Instant::now())
}

fn bind() -> Result<(UdpSocket, SocketAddr), BoxError> {
    let socket = UdpSocket::bind("127.0.0.1:0".parse()?)?;
    let local = socket.local_addr()?;
    Ok((socket, local))
}

/// The two ends of a pair, negotiated and ready to start.
struct Built {
    a: Conn,
    b: Conn,
}

fn build_pair(spec: PairSpec, role_a: Role, role_b: Role) -> Result<Built, BoxError> {
    let (socket_a, local_a) = bind()?;
    let (socket_b, local_b) = bind()?;
    let mut rtc_a = rtc(spec);
    let mut rtc_b = rtc(spec);
    rtc_a.add_local_candidate(Candidate::host(local_a, "udp")?);
    rtc_b.add_local_candidate(Candidate::host(local_b, "udp")?);
    let mut api = rtc_a.sdp_api();
    let channel = spec.channel.then(|| {
        api.add_channel_with_config(ChannelConfig {
            label: "bench".into(),
            ordered: spec.ordered,
            ..Default::default()
        })
    });
    let mid = spec
        .video
        .then(|| api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None));
    let (offer, pending): (SdpOffer, _) = api.apply().ok_or("nothing to offer")?;
    let answer = rtc_b.sdp_api().accept_offer(offer)?;
    rtc_a.sdp_api().accept_answer(pending, answer)?;
    let conn = |rtc, socket, local, role| Conn {
        rtc,
        socket,
        local,
        next_timeout: None,
        status: Arc::new(ConnStatus::default()),
        role,
        channel: None,
        media: None,
    };
    let mut a = conn(rtc_a, socket_a, local_a, role_a);
    a.channel = channel;
    a.media = mid.map(|mid| MediaTx {
        mid,
        pt: None,
        seq: 0,
        paced: None,
    });
    Ok(Built {
        a,
        b: conn(rtc_b, socket_b, local_b, role_b),
    })
}

/// Waits until every status is connected (and open, with `channel`).
fn wait_up(statuses: &[Arc<ConnStatus>], channel: bool, timeout: Duration) -> Result<(), String> {
    let until = Instant::now() + timeout;
    loop {
        if statuses.iter().any(|s| s.failed.load(Ordering::SeqCst)) {
            return Err("connection failed".into());
        }
        if statuses.iter().all(|s| {
            s.connected.load(Ordering::SeqCst) && (!channel || s.open.load(Ordering::SeqCst))
        }) {
            return Ok(());
        }
        if Instant::now() > until {
            return Err("timed out connecting".into());
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// Starts a built pair, its ends on shards `sa` and `sb`; returns their ids and statuses.
fn start(pool: &Pool, built: Built, sa: usize, sb: usize) -> ([usize; 2], [Arc<ConnStatus>; 2]) {
    let (ia, ib) = (pool.id(), pool.id());
    let statuses = [built.a.status.clone(), built.b.status.clone()];
    pool.shard(sa).send(Cmd::Add(ia, Box::new(built.a)));
    pool.shard(sb).send(Cmd::Add(ib, Box::new(built.b)));
    ([ia, ib], statuses)
}

fn channel_spec(ordered: bool) -> PairSpec {
    PairSpec {
        channel: true,
        ordered,
        ..Default::default()
    }
}

fn media_spec() -> PairSpec {
    PairSpec {
        video: true,
        ..Default::default()
    }
}

fn paced(pps: u32, size: usize, sent: &Arc<AtomicU64>) -> Paced {
    Paced {
        pps,
        pacer: None,
        payload: bench_common::payload(size, 0).into(),
        sent: sent.clone(),
    }
}

fn window(args: &Args, counters: &Counters, sent: &AtomicU64) -> (Snapshot, Snapshot, u64) {
    std::thread::sleep(args.warmup_time());
    alloc::enable(args.count_allocs);
    let (a, s0) = (Snapshot::take(counters), sent.load(Ordering::Relaxed));
    std::thread::sleep(args.window());
    let (b, s1) = (Snapshot::take(counters), sent.load(Ordering::Relaxed));
    alloc::enable(false);
    (a, b, s1 - s0)
}

fn throughput(args: &Args, pool: &Pool) -> Outcome {
    let counters = Arc::new(Counters::default());
    let message = bench_common::payload(args.size, 0);
    let mut statuses = vec![];
    for i in 0..args.conns {
        let built = build_pair(
            channel_spec(args.ordered),
            Role::BulkSender(message.clone()),
            Role::Sink(counters.clone()),
        )?;
        let (_, s) = start(pool, built, 2 * i, 2 * i + 1);
        statuses.extend(s);
    }
    wait_up(&statuses, true, args.connect_timeout())?;
    let (a, b, _) = window(args, &counters, &AtomicU64::new(0));
    Ok(bench_common::throughput_metrics(&a, &b))
}

fn rtt(args: &Args, pool: &Pool) -> Outcome {
    let (tx, rx) = mpsc::channel();
    let ping = Ping {
        size: args.size,
        total: (RTT_WARMUP + args.count) as u64,
        next: 0,
        sent_at: Instant::now(),
        samples: Vec::with_capacity(args.count),
        done: Some(tx),
    };
    let built = build_pair(channel_spec(true), Role::Pinger(ping), Role::Echo)?;
    let (_, statuses) = start(pool, built, 0, 1);
    wait_up(&statuses, true, args.connect_timeout())?;
    let mut samples = rx
        .recv_timeout(Duration::from_secs(5) + Duration::from_millis(5 * args.count as u64))
        .map_err(|_| Failure::Error("the round trips did not complete".into()))?;
    Ok(bench_common::latency_metrics(&mut samples, "us"))
}

fn media(args: &Args, pool: &Pool) -> Outcome {
    let counters = Arc::new(Counters::default());
    let sent = Arc::new(AtomicU64::new(0));
    let mut statuses = vec![];
    for i in 0..args.conns {
        let mut built = build_pair(media_spec(), Role::Plain, Role::Sink(counters.clone()))?;
        if let Some(m) = built.a.media.as_mut() {
            m.paced = Some(paced(args.pps, args.size, &sent));
        }
        let (_, s) = start(pool, built, 2 * i, 2 * i + 1);
        statuses.extend(s);
    }
    wait_up(&statuses, false, args.connect_timeout())?;
    pool.go.store(true, Ordering::SeqCst);
    let (a, b, expected) = window(args, &counters, &sent);
    Ok(bench_common::packet_metrics(&a, &b, expected))
}

fn forward(args: &Args, pool: &Pool) -> Outcome {
    let counters = Arc::new(Counters::default());
    let sent = Arc::new(AtomicU64::new(0));
    // Shard 0 holds the forwarder; the publisher and the subscribers use the others.
    let others = pool.shards.len().max(2) - 1;
    let mut statuses = vec![];
    let mut outs = vec![];
    for i in 0..args.receivers {
        let built = build_pair(media_spec(), Role::Plain, Role::Sink(counters.clone()))?;
        let (ids, s) = start(pool, built, 0, 1 + (i % others));
        outs.push(ids[0]);
        statuses.extend(s);
    }
    let mut built = build_pair(media_spec(), Role::Plain, Role::Forwarder(outs))?;
    if let Some(m) = built.a.media.as_mut() {
        m.paced = Some(paced(args.pps, args.size, &sent));
    }
    let (_, s) = start(pool, built, 1, 0);
    statuses.extend(s);
    wait_up(&statuses, false, args.connect_timeout())?;
    pool.go.store(true, Ordering::SeqCst);
    let (a, b, sent_in_window) = window(args, &counters, &sent);
    let mut m = bench_common::packet_metrics(&a, &b, sent_in_window * args.receivers as u64);
    m.insert("receivers".into(), serde_json::json!(args.receivers));
    Ok(m)
}

fn setup(args: &Args, pool: &Pool) -> Outcome {
    let mut samples = Vec::with_capacity(args.count);
    let mut failures = 0u64;
    for _ in 0..args.count {
        let begin = Instant::now();
        let built = build_pair(channel_spec(true), Role::Plain, Role::Plain)?;
        let (ids, statuses) = start(pool, built, 0, 1);
        match wait_up(&statuses, true, args.connect_timeout()) {
            Ok(()) => samples.push(begin.elapsed()),
            Err(_) => failures += 1,
        }
        pool.shard(0).send(Cmd::Remove(ids[0]));
        pool.shard(1).send(Cmd::Remove(ids[1]));
    }
    let mut m = bench_common::latency_metrics(&mut samples, "ms");
    m.insert("failures".into(), serde_json::json!(failures));
    Ok(m)
}

fn idle(args: &Args, pool: &Pool) -> Outcome {
    let counters = Counters::default();
    let rss_before = bench_common::proc::rss_kib();
    let pss_before = bench_common::proc::pss_kib();
    let begin = Instant::now();
    let mut connected = 0;
    for batch in (0..args.conns).collect::<Vec<_>>().chunks(IDLE_CONCURRENCY) {
        let mut statuses = vec![];
        for &i in batch {
            let built = build_pair(channel_spec(true), Role::Plain, Role::Plain)?;
            let (_, s) = start(pool, built, 2 * i, 2 * i + 1);
            statuses.push(s);
        }
        connected += statuses
            .iter()
            .filter(|s| wait_up(&s[..], true, args.connect_timeout()).is_ok())
            .count();
    }
    let connect_s = begin.elapsed().as_secs_f64();
    std::thread::sleep(args.warmup_time());
    let a = Snapshot::take(&counters);
    std::thread::sleep(args.window());
    let b = Snapshot::take(&counters);
    Ok(bench_common::idle_metrics(
        args.conns, connected, rss_before, pss_before, connect_s, &a, &b,
    ))
}

fn main() {
    alloc::mark_installed();
    let started = Instant::now();
    let args = Args::from_env(STACK, VERSION);
    let outcome = match Pool::new() {
        Err(e) => Err(Failure::from(e)),
        Ok(pool) => match args.scenario {
            Scenario::Throughput => throughput(&args, &pool),
            Scenario::Rtt => rtt(&args, &pool),
            Scenario::Media => media(&args, &pool),
            Scenario::Forward => forward(&args, &pool),
            Scenario::Setup => setup(&args, &pool),
            Scenario::Idle => idle(&args, &pool),
        },
    };
    bench_common::emit(STACK, VERSION, &args, started, outcome);
}
