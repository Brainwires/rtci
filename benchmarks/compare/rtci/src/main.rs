//! bench-rtci: the rtci driver of the comparison harness (`benchmarks/compare/README.md`).
//!
//! Every peer connection is an `RTCPeerConnection` driven by the reference socket driver
//! (`rtci_stream_driver::peer::PeerDriver`) on loopback UDP, run as a task of its own
//! (`rtci_stream_driver::task`): the application reaches it through `PeerHandle::call` and
//! reads what it reports from `PeerEvents`, which is how an application with its own tasks
//! uses the engine. One "pump" task per connection reads its events (trickled candidates go to
//! the other side, data channel messages and RTP are counted, echoed or forwarded).
//!
//! Configuration: the default media engine and the default interceptor chain
//! (`register_default_interceptors_with_options`), no mDNS sockets (plain loopback host
//! candidates). For the media scenarios the congestion controller's start and floor are set to
//! twice the offered rate, so the pacer releases media as it is written and the figures are
//! the packet path's cost, not congestion control's ramp (README, "Configuration per stack").

use bench_common::{
    Args, Counters, Failure, HIGH_WATER, IDLE_CONCURRENCY, LOW_WATER, Outcome, Pacer, RTT_WARMUP,
    Scenario, Snapshot, alloc,
};
use bytes::{Bytes, BytesMut};
use rtci::data_channel::{RTCDataChannelId, RTCDataChannelInit};
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::interceptor_registry::{
    DefaultInterceptorOptions, Registry, register_default_interceptors_with_options,
};
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::rtp_transceiver::rtp_sender::{RTCRtpEncodingParameters, RtpCodecKind};
use rtci::rtp_transceiver::{
    RTCRtpTransceiverDirection, RTCRtpTransceiverId, RTCRtpTransceiverInit,
};
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};
use rtci_stream_driver::task::{self, PeerEvents, PeerHandle, PeerTaskEvent};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, watch};

bench_common::install_counting_allocator!();

const STACK: &str = "rtci";
/// The tree's revision, given by `run.sh` at build time.
const VERSION: &str = match option_env!("RTCI_BENCH_REV") {
    Some(v) => v,
    None => "tree",
};
const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What a connection does with what it reads.
#[derive(Clone)]
enum Role {
    /// Nothing beyond connecting.
    Plain,
    /// Fills its data channel between the watermarks with messages of this payload.
    BulkSender(Bytes),
    /// Counts data channel messages and RTP packets.
    Sink(Arc<Counters>),
    /// Sends every data channel message back.
    Echo,
    /// Reports each echoed message's sequence number and arrival.
    Pinger(mpsc::UnboundedSender<(u64, Instant)>),
    /// Hands every RTP packet to each subscriber's queue.
    Forwarder(Arc<Vec<mpsc::UnboundedSender<rtci::rtp::Packet>>>),
}

/// One peer connection, run as a task.
struct Peer {
    handle: PeerHandle,
    events: Option<PeerEvents>,
    connected: watch::Receiver<Option<bool>>,
    connected_tx: Option<watch::Sender<Option<bool>>>,
    open: watch::Receiver<Option<RTCDataChannelId>>,
    open_tx: Option<watch::Sender<Option<RTCDataChannelId>>>,
}

/// What the media scenarios need of the interceptor chain: the controller's start and floor
/// at twice the offered rate (RTP and SRTP overhead included), its ceiling at least that.
fn interceptor_options(media_bps: Option<f64>) -> DefaultInterceptorOptions {
    let mut options = DefaultInterceptorOptions::default();
    if let Some(bps) = media_bps {
        let floor = 2.0 * bps;
        options.congestion_min_bitrate = floor;
        options.congestion_start_bitrate = floor;
        options.congestion_max_bitrate = options.congestion_max_bitrate.max(2.0 * floor);
    }
    options
}

fn new_peer(media_bps: Option<f64>) -> Result<Peer, BoxError> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let (registry, _handles) = register_default_interceptors_with_options(
        Registry::new(),
        &mut media_engine,
        &interceptor_options(media_bps),
    )?;
    let pc = RTCPeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(SettingEngineBuilder::new().build())
        .build(Instant::now())?;
    let driver = PeerDriver::new(
        pc,
        PeerDriverConfig::on(vec![LOOPBACK]).with_mdns_sockets(false),
    );
    let (task, handle, events) = task::task(driver);
    // Dropping the join handle detaches the task; it ends when every handle is dropped.
    drop(task.spawn());
    let (connected_tx, connected) = watch::channel(None);
    let (open_tx, open) = watch::channel(None);
    Ok(Peer {
        handle,
        events: Some(events),
        connected,
        connected_tx: Some(connected_tx),
        open,
        open_tx: Some(open_tx),
    })
}

/// Offer from `a`, answer from `b`. Candidates queue in each side's events until the pumps
/// start, after both descriptions are set.
async fn negotiate(a: &Peer, b: &Peer) -> Result<(), BoxError> {
    let offer = a
        .handle
        .call(|d| {
            let offer = d.pc_mut().create_offer(None)?;
            let now = d.runtime().now();
            d.pc_mut().set_local_description(now, offer.clone())?;
            Ok::<_, rtci::shared::error::Error>(offer)
        })
        .await??;
    let answer = b
        .handle
        .call(move |d| {
            let now = d.runtime().now();
            d.pc_mut().set_remote_description(now, offer)?;
            let answer = d.pc_mut().create_answer(None)?;
            d.pc_mut().set_local_description(now, answer.clone())?;
            Ok::<_, rtci::shared::error::Error>(answer)
        })
        .await??;
    a.handle
        .call(move |d| {
            let now = d.runtime().now();
            d.pc_mut().set_remote_description(now, answer)
        })
        .await??;
    Ok(())
}

/// Sends messages until the channel's buffered amount reaches the high watermark.
fn fill(d: &mut PeerDriver, id: RTCDataChannelId, message: &Bytes) {
    let now = d.runtime().now();
    let Some(mut dc) = d.pc_mut().data_channel(id) else {
        return;
    };
    if dc.buffered_amount_low_threshold() != LOW_WATER as u32 {
        dc.set_buffered_amount_low_threshold(LOW_WATER as u32);
    }
    while (dc.buffered_amount() as usize) < HIGH_WATER {
        if dc.send(now, BytesMut::from(&message[..])).is_err() {
            return;
        }
    }
}

/// Reads one connection's events for as long as it runs.
fn spawn_pump(peer: &mut Peer, other: PeerHandle, role: Role) {
    let events = peer.events.take().expect("one pump per peer");
    let me = peer.handle.clone();
    let connected = peer.connected_tx.take().expect("one pump per peer");
    let open = peer.open_tx.take().expect("one pump per peer");
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                PeerTaskEvent::Connection(event) => match *event {
                    RTCPeerConnectionEvent::OnIceCandidateEvent(e) => {
                        if let Some(c) = e.candidate.filter(|c| !c.end_of_candidates)
                            && let Ok(init) = c.to_json()
                        {
                            let _ = other
                                .call(move |d| {
                                    let _ = d.pc_mut().add_remote_candidate(init);
                                })
                                .await;
                        }
                    }
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => match state {
                        RTCPeerConnectionState::Connected => {
                            connected.send_replace(Some(true));
                        }
                        RTCPeerConnectionState::Failed => {
                            connected.send_replace(Some(false));
                        }
                        _ => {}
                    },
                    RTCPeerConnectionEvent::OnDataChannel(
                        RTCDataChannelEvent::OnOpen(id) | RTCDataChannelEvent::OnDataChannel(id),
                    ) => {
                        open.send_replace(Some(id));
                        if let Role::BulkSender(message) = &role {
                            let message = message.clone();
                            let _ = me.call(move |d| fill(d, id, &message)).await;
                        }
                    }
                    RTCPeerConnectionEvent::OnDataChannel(
                        RTCDataChannelEvent::OnBufferedAmountLow(id),
                    ) => {
                        if let Role::BulkSender(message) = &role {
                            let message = message.clone();
                            let _ = me.call(move |d| fill(d, id, &message)).await;
                        }
                    }
                    _ => {}
                },
                PeerTaskEvent::Message(message) => match (message.message, &role) {
                    (RTCMessage::DataChannelMessage(_, m), Role::Sink(c)) => c.add(m.data.len()),
                    (RTCMessage::DataChannelMessage(id, m), Role::Echo) => {
                        let _ = me
                            .call(move |d| {
                                let now = d.runtime().now();
                                if let Some(mut dc) = d.pc_mut().data_channel(id) {
                                    let _ = dc.send(now, m.data);
                                }
                            })
                            .await;
                    }
                    (RTCMessage::DataChannelMessage(_, m), Role::Pinger(tx)) => {
                        if let Some(seq) = bench_common::seq_of(&m.data) {
                            let _ = tx.send((seq, Instant::now()));
                        }
                    }
                    (RTCMessage::RtpPacket(_, p), Role::Sink(c)) => c.add(p.payload.len()),
                    (RTCMessage::RtpPacket(_, p), Role::Forwarder(outs)) => {
                        for out in outs.iter() {
                            let _ = out.send(p.clone());
                        }
                    }
                    _ => {}
                },
                PeerTaskEvent::Ended => break,
                _ => {}
            }
        }
    });
}

/// Waits until `peer` is connected (and, with `channel`, has a data channel open).
async fn wait_up(peer: &Peer, channel: bool, timeout: Duration) -> Result<(), BoxError> {
    let mut connected = peer.connected.clone();
    let mut open = peer.open.clone();
    tokio::time::timeout(timeout, async {
        let state = connected.wait_for(Option::is_some).await?.unwrap_or(false);
        if !state {
            return Err::<(), BoxError>("connection failed".into());
        }
        if channel {
            open.wait_for(Option::is_some).await?;
        }
        Ok(())
    })
    .await
    .map_err(|_| "timed out connecting")?
}

/// A connected pair: `a` offered, `b` answered.
struct Pair {
    a: Peer,
    b: Peer,
    /// `a`'s data channel, when it made one.
    channel: Option<RTCDataChannelId>,
    /// `a`'s send-only video transceiver, when it made one.
    video: Option<RTCRtpTransceiverId>,
}

#[derive(Clone, Copy, Default)]
struct PairSpec {
    channel: bool,
    ordered: bool,
    video: bool,
    media_bps: Option<f64>,
}

async fn connect_pair(
    spec: PairSpec,
    role_a: Role,
    role_b: Role,
    timeout: Duration,
) -> Result<Pair, BoxError> {
    let mut a = new_peer(spec.media_bps)?;
    let mut b = new_peer(spec.media_bps)?;
    let ordered = spec.ordered;
    let channel = if spec.channel {
        Some(
            a.handle
                .call(move |d| {
                    d.pc_mut()
                        .create_data_channel(
                            "bench",
                            Some(RTCDataChannelInit {
                                ordered,
                                ..Default::default()
                            }),
                        )
                        .map(|dc| dc.id())
                })
                .await??,
        )
    } else {
        None
    };
    let video = if spec.video {
        Some(
            a.handle
                .call(|d| {
                    d.pc_mut().add_transceiver_from_kind(
                        RtpCodecKind::Video,
                        Some(RTCRtpTransceiverInit {
                            direction: RTCRtpTransceiverDirection::Sendonly,
                            streams: vec![],
                            send_encodings: vec![RTCRtpEncodingParameters {
                                active: true,
                                ..Default::default()
                            }],
                        }),
                    )
                })
                .await??,
        )
    } else {
        None
    };
    negotiate(&a, &b).await?;
    let (ha, hb) = (a.handle.clone(), b.handle.clone());
    spawn_pump(&mut a, hb, role_a);
    spawn_pump(&mut b, ha, role_b);
    wait_up(&a, spec.channel, timeout).await?;
    wait_up(&b, spec.channel, timeout).await?;
    Ok(Pair {
        a,
        b,
        channel,
        video,
    })
}

/// The SSRC and VP8 payload type of a send-only video transceiver, once negotiated.
fn video_sender(
    d: &mut PeerDriver,
    transceiver: RTCRtpTransceiverId,
) -> Result<(u32, u8), BoxError> {
    let pc = d.pc_mut();
    let sender = pc
        .rtp_transceiver(transceiver)
        .and_then(|t| t.sender())
        .ok_or("no sender")?;
    let mut sender = pc.rtp_sender(sender).ok_or("no sender")?;
    let parameters = sender.get_parameters();
    let ssrc = parameters
        .encodings
        .first()
        .and_then(|e| e.rtp_coding_parameters.ssrc)
        .ok_or("no SSRC")?;
    let payload_type = parameters
        .rtp_parameters
        .codecs
        .iter()
        .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case("video/vp8"))
        .ok_or("VP8 not negotiated")?
        .payload_type;
    Ok((ssrc, payload_type))
}

/// Writes `packets` on the video transceiver (SSRC and payload type rewritten to its own).
fn write_video(
    d: &mut PeerDriver,
    transceiver: RTCRtpTransceiverId,
    ssrc: u32,
    payload_type: u8,
    packets: impl IntoIterator<Item = (u16, u32, Bytes)>,
) {
    let now = d.runtime().now();
    let pc = d.pc_mut();
    let Some(sender) = pc.rtp_transceiver(transceiver).and_then(|t| t.sender()) else {
        return;
    };
    let Some(mut sender) = pc.rtp_sender(sender) else {
        return;
    };
    for (sequence_number, timestamp, payload) in packets {
        let _ = sender.write_rtp(
            now,
            rtci::rtp::Packet {
                header: rtci::rtp::header::Header {
                    version: 2,
                    payload_type,
                    sequence_number,
                    timestamp,
                    ssrc,
                    marker: true,
                    ..Default::default()
                },
                payload,
            },
        );
    }
}

/// Paces media on `a`'s video transceiver: `pps` packets of `payload` a second, counted in
/// `sent`.
fn spawn_media_sender(pair: &Pair, pps: u32, payload: Bytes, sent: Arc<AtomicU64>) {
    let handle = pair.a.handle.clone();
    let transceiver = pair.video.expect("a video transceiver");
    tokio::spawn(async move {
        let Ok(Ok((ssrc, pt))) = handle.call(move |d| video_sender(d, transceiver)).await else {
            return;
        };
        let mut pacer = Pacer::new(pps);
        let mut seq: u16 = 0;
        let mut interval = tokio::time::interval(bench_common::PACING_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let n = pacer.due(Instant::now());
            if n == 0 {
                continue;
            }
            let batch: Vec<(u16, u32, Bytes)> = (0..n)
                .map(|_| {
                    seq = seq.wrapping_add(1);
                    (seq, u32::from(seq).wrapping_mul(3000), payload.clone())
                })
                .collect();
            if handle
                .call(move |d| write_video(d, transceiver, ssrc, pt, batch))
                .await
                .is_err()
            {
                return;
            }
            sent.fetch_add(n, Ordering::Relaxed);
        }
    });
}

/// Writes what the forwarder queues for one subscriber, in batches, on its connection.
async fn forward_to(pair: &Pair, mut queue: mpsc::UnboundedReceiver<rtci::rtp::Packet>) {
    let handle = pair.a.handle.clone();
    let transceiver = pair.video.expect("a video transceiver");
    let Ok(Ok((ssrc, pt))) = handle.call(move |d| video_sender(d, transceiver)).await else {
        return;
    };
    tokio::spawn(async move {
        while let Some(first) = queue.recv().await {
            let mut batch = vec![first];
            while let Ok(p) = queue.try_recv() {
                batch.push(p);
            }
            let batch: Vec<(u16, u32, Bytes)> = batch
                .into_iter()
                .map(|p| (p.header.sequence_number, p.header.timestamp, p.payload))
                .collect();
            if handle
                .call(move |d| write_video(d, transceiver, ssrc, pt, batch))
                .await
                .is_err()
            {
                return;
            }
        }
    });
}

/// The window: `warmup`, then `seconds` between two snapshots (allocations counted inside it
/// when asked).
async fn window(args: &Args, counters: &Counters) -> (Snapshot, Snapshot) {
    tokio::time::sleep(args.warmup_time()).await;
    alloc::enable(args.count_allocs);
    let a = Snapshot::take(counters);
    tokio::time::sleep(args.window()).await;
    let b = Snapshot::take(counters);
    alloc::enable(false);
    (a, b)
}

/// Bits a second of `pps` packets of `size` payload bytes, with RTP and SRTP overhead.
fn media_bps(pps: u32, size: usize) -> f64 {
    f64::from(pps) * (size as f64 + 12.0 + 10.0 + 28.0) * 8.0
}

async fn throughput(args: &Args) -> Outcome {
    let counters = Arc::new(Counters::default());
    let message = Bytes::from(bench_common::payload(args.size, 0));
    let mut pairs = vec![];
    for _ in 0..args.conns {
        pairs.push(
            connect_pair(
                PairSpec {
                    channel: true,
                    ordered: args.ordered,
                    ..Default::default()
                },
                Role::BulkSender(message.clone()),
                Role::Sink(counters.clone()),
                args.connect_timeout(),
            )
            .await
            .map_err(Failure::from)?,
        );
    }
    let (a, b) = window(args, &counters).await;
    Ok(bench_common::throughput_metrics(&a, &b))
}

async fn rtt(args: &Args) -> Outcome {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let pair = connect_pair(
        PairSpec {
            channel: true,
            ordered: true,
            ..Default::default()
        },
        Role::Pinger(tx),
        Role::Echo,
        args.connect_timeout(),
    )
    .await
    .map_err(Failure::from)?;
    let id = pair.channel.expect("a channel");
    let mut samples = Vec::with_capacity(args.count);
    for seq in 0..(RTT_WARMUP + args.count) as u64 {
        let message = BytesMut::from(&bench_common::payload(args.size, seq)[..]);
        let start = Instant::now();
        pair.a
            .handle
            .call(move |d| {
                let now = d.runtime().now();
                d.pc_mut()
                    .data_channel(id)
                    .ok_or(rtci::shared::error::Error::ErrDataChannelClosed)?
                    .send(now, message)
            })
            .await
            .map_err(Failure::from)?
            .map_err(Failure::from)?;
        let (got, at) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .map_err(|_| Failure::Error(format!("no echo of message {seq}")))?
            .ok_or("the pump ended")?;
        if got != seq {
            return Err(Failure::Error(format!("echo {got} for message {seq}")));
        }
        if seq >= RTT_WARMUP as u64 {
            samples.push(at - start);
        }
    }
    Ok(bench_common::latency_metrics(&mut samples, "us"))
}

async fn media(args: &Args) -> Outcome {
    let counters = Arc::new(Counters::default());
    let sent = Arc::new(AtomicU64::new(0));
    let payload = Bytes::from(bench_common::payload(args.size, 0));
    let spec = PairSpec {
        video: true,
        media_bps: Some(media_bps(args.pps, args.size)),
        ..Default::default()
    };
    let mut pairs = vec![];
    for _ in 0..args.conns {
        pairs.push(
            connect_pair(
                spec,
                Role::Plain,
                Role::Sink(counters.clone()),
                args.connect_timeout(),
            )
            .await
            .map_err(Failure::from)?,
        );
    }
    for pair in &pairs {
        spawn_media_sender(pair, args.pps, payload.clone(), sent.clone());
    }
    tokio::time::sleep(args.warmup_time()).await;
    alloc::enable(args.count_allocs);
    let (a, s0) = (Snapshot::take(&counters), sent.load(Ordering::Relaxed));
    tokio::time::sleep(args.window()).await;
    let (b, s1) = (Snapshot::take(&counters), sent.load(Ordering::Relaxed));
    alloc::enable(false);
    Ok(bench_common::packet_metrics(&a, &b, s1 - s0))
}

async fn forward(args: &Args) -> Outcome {
    let counters = Arc::new(Counters::default());
    let sent = Arc::new(AtomicU64::new(0));
    let spec = PairSpec {
        video: true,
        media_bps: Some(media_bps(args.pps, args.size)),
        ..Default::default()
    };
    // The forwarder's side of each subscription offers, its subscriber answers.
    let mut queues = vec![];
    let mut subscriptions = vec![];
    for _ in 0..args.receivers {
        let (tx, rx) = mpsc::unbounded_channel();
        let pair = connect_pair(
            spec,
            Role::Plain,
            Role::Sink(counters.clone()),
            args.connect_timeout(),
        )
        .await
        .map_err(Failure::from)?;
        forward_to(&pair, rx).await;
        queues.push(tx);
        subscriptions.push(pair);
    }
    // The publisher offers, the forwarder's inbound connection answers.
    let publisher = connect_pair(
        spec,
        Role::Plain,
        Role::Forwarder(Arc::new(queues)),
        args.connect_timeout(),
    )
    .await
    .map_err(Failure::from)?;
    let payload = Bytes::from(bench_common::payload(args.size, 0));
    spawn_media_sender(&publisher, args.pps, payload, sent.clone());
    tokio::time::sleep(args.warmup_time()).await;
    alloc::enable(args.count_allocs);
    let (a, s0) = (Snapshot::take(&counters), sent.load(Ordering::Relaxed));
    tokio::time::sleep(args.window()).await;
    let (b, s1) = (Snapshot::take(&counters), sent.load(Ordering::Relaxed));
    alloc::enable(false);
    let mut m = bench_common::packet_metrics(&a, &b, (s1 - s0) * args.receivers as u64);
    m.insert("receivers".into(), serde_json::json!(args.receivers));
    Ok(m)
}

async fn setup(args: &Args) -> Outcome {
    let mut samples = Vec::with_capacity(args.count);
    let mut failures = 0u64;
    for _ in 0..args.count {
        let start = Instant::now();
        match connect_pair(
            PairSpec {
                channel: true,
                ordered: true,
                ..Default::default()
            },
            Role::Plain,
            Role::Plain,
            args.connect_timeout(),
        )
        .await
        {
            Ok(pair) => {
                samples.push(start.elapsed());
                let _ = pair.a.handle.shutdown(Duration::ZERO).await;
                let _ = pair.b.handle.shutdown(Duration::ZERO).await;
            }
            Err(_) => failures += 1,
        }
    }
    let mut m = bench_common::latency_metrics(&mut samples, "ms");
    m.insert("failures".into(), serde_json::json!(failures));
    Ok(m)
}

async fn idle(args: &Args) -> Outcome {
    let counters = Counters::default();
    let rss_before = bench_common::proc::rss_kib();
    let pss_before = bench_common::proc::pss_kib();
    let start = Instant::now();
    let limit = Arc::new(Semaphore::new(IDLE_CONCURRENCY));
    let mut tasks = vec![];
    for _ in 0..args.conns {
        let limit = limit.clone();
        let timeout = args.connect_timeout();
        tasks.push(tokio::spawn(async move {
            let _permit = limit.acquire_owned().await;
            connect_pair(
                PairSpec {
                    channel: true,
                    ordered: true,
                    ..Default::default()
                },
                Role::Plain,
                Role::Plain,
                timeout,
            )
            .await
            .ok()
        }));
    }
    let mut pairs = vec![];
    for t in tasks {
        if let Ok(Some(pair)) = t.await {
            pairs.push(pair);
        }
    }
    let connect_s = start.elapsed().as_secs_f64();
    tokio::time::sleep(args.warmup_time()).await;
    let a = Snapshot::take(&counters);
    tokio::time::sleep(args.window()).await;
    let b = Snapshot::take(&counters);
    let m = bench_common::idle_metrics(
        args.conns,
        pairs.len(),
        rss_before,
        pss_before,
        connect_s,
        &a,
        &b,
    );
    drop(pairs);
    Ok(m)
}

#[tokio::main]
async fn main() {
    alloc::mark_installed();
    let started = Instant::now();
    let args = Args::from_env(STACK, VERSION);
    let outcome = match args.scenario {
        Scenario::Throughput => throughput(&args).await,
        Scenario::Rtt => rtt(&args).await,
        Scenario::Media => media(&args).await,
        Scenario::Forward => forward(&args).await,
        Scenario::Setup => setup(&args).await,
        Scenario::Idle => idle(&args).await,
    };
    bench_common::emit(STACK, VERSION, &args, started, outcome);
}
