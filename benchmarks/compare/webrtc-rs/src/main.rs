//! bench-webrtc-rs: the webrtc-rs driver of the comparison harness
//! (`benchmarks/compare/README.md`).
//!
//! The `webrtc` crate's async API as its examples use it: a `PeerConnectionBuilder` per
//! connection bound to loopback UDP (`with_udp_addrs`), a `PeerConnectionEventHandler` for its
//! callbacks, one task polling each data channel and each remote track, descriptions exchanged
//! once gathering is complete (as `data-channels-flow-control` does). Throughput follows that
//! example's flow control: send until `OnBufferedAmountHigh`, wait for `OnBufferedAmountLow`.
//! The forwarder writes each packet to every subscriber's `TrackLocalStaticRTP` in the task
//! that reads the publisher's track. Default media engine and default interceptors.

use async_trait::async_trait;
use bench_common::{
    Args, Counters, Failure, HIGH_WATER, IDLE_CONCURRENCY, LOW_WATER, Outcome, Pacer, RTT_WARMUP,
    Scenario, Snapshot, alloc,
};
use bytes::{Bytes, BytesMut};
use rtc::media_stream::MediaStreamTrack;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc, watch};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState, Registry,
    register_default_interceptors,
};

bench_common::install_counting_allocator!();

const STACK: &str = "webrtc-rs";
const VERSION: &str = "0.21.3";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One subscriber's track at the forwarder.
struct Out {
    track: Arc<TrackLocalStaticRTP>,
    ssrc: u32,
    payload_type: u8,
}

/// What a connection does with what it reads.
#[derive(Clone)]
enum Role {
    Plain,
    BulkSender(BytesMut),
    Sink(Arc<Counters>),
    Echo,
    Pinger(mpsc::UnboundedSender<(u64, Instant)>),
    Forwarder(Arc<Vec<Out>>),
}

struct Handler {
    role: Role,
    gathered: watch::Sender<bool>,
    connected: watch::Sender<Option<bool>>,
    open: watch::Sender<bool>,
}

#[async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathered.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        match state {
            RTCPeerConnectionState::Connected => {
                self.connected.send_replace(Some(true));
            }
            RTCPeerConnectionState::Failed => {
                self.connected.send_replace(Some(false));
            }
            _ => {}
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        // Announced: open on this side (it may still report OnOpen).
        self.open.send_replace(true);
        run_channel(data_channel, self.role.clone(), self.open.clone());
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let role = self.role.clone();
        tokio::spawn(async move {
            while let Some(event) = track.poll().await {
                let TrackRemoteEvent::OnRtpPacket(p) = event else {
                    continue;
                };
                match &role {
                    Role::Sink(c) => c.add(p.payload.len()),
                    Role::Forwarder(outs) => {
                        for out in outs.iter() {
                            let packet = rtc::rtp::Packet {
                                header: rtc::rtp::header::Header {
                                    version: 2,
                                    marker: p.header.marker,
                                    payload_type: out.payload_type,
                                    sequence_number: p.header.sequence_number,
                                    timestamp: p.header.timestamp,
                                    ssrc: out.ssrc,
                                    ..Default::default()
                                },
                                payload: p.payload.clone(),
                            };
                            let _ = out.track.write_rtp(packet).await;
                        }
                    }
                    _ => {}
                }
            }
        });
    }
}

/// Polls one data channel for as long as it lives, doing what `role` says.
fn run_channel(dc: Arc<dyn DataChannel>, role: Role, open: watch::Sender<bool>) {
    tokio::spawn(async move {
        if let Role::BulkSender(message) = &role {
            let _ = dc.set_buffered_amount_low_threshold(LOW_WATER as u32).await;
            let _ = dc
                .set_buffered_amount_high_threshold(HIGH_WATER as u32)
                .await;
            let (mut is_open, mut paused) = (false, false);
            loop {
                let event = if is_open && !paused {
                    tokio::select! {
                        biased;
                        event = dc.poll() => event,
                        _ = dc.send(message.clone()) => continue,
                    }
                } else {
                    dc.poll().await
                };
                match event {
                    Some(DataChannelEvent::OnOpen) => {
                        is_open = true;
                        open.send_replace(true);
                    }
                    Some(DataChannelEvent::OnBufferedAmountHigh) => paused = true,
                    Some(DataChannelEvent::OnBufferedAmountLow) => paused = false,
                    Some(DataChannelEvent::OnClose) | None => break,
                    _ => {}
                }
            }
            return;
        }
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => {
                    open.send_replace(true);
                }
                DataChannelEvent::OnMessage(m) => match &role {
                    Role::Sink(c) => c.add(m.data.len()),
                    Role::Echo => {
                        let _ = dc.send(m.data).await;
                    }
                    Role::Pinger(tx) => {
                        if let Some(seq) = bench_common::seq_of(&m.data) {
                            let _ = tx.send((seq, Instant::now()));
                        }
                    }
                    _ => {}
                },
                DataChannelEvent::OnClose => break,
                _ => {}
            }
        }
    });
}

struct Peer {
    pc: Arc<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    connected: watch::Receiver<Option<bool>>,
    open: watch::Receiver<bool>,
    open_tx: watch::Sender<bool>,
}

async fn new_peer(role: Role) -> Result<Peer, BoxError> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let (gathered_tx, gathered) = watch::channel(false);
    let (connected_tx, connected) = watch::channel(None);
    let (open_tx, open) = watch::channel(false);
    let pc = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(Handler {
            role,
            gathered: gathered_tx,
            connected: connected_tx,
            open: open_tx.clone(),
        }))
        .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
        .build()
        .await?;
    Ok(Peer {
        pc: Arc::new(pc),
        gathered,
        connected,
        open,
        open_tx,
    })
}

#[derive(Clone, Copy, Default)]
struct PairSpec {
    channel: bool,
    ordered: bool,
    video: bool,
}

struct Pair {
    a: Peer,
    b: Peer,
    channel: Option<Arc<dyn DataChannel>>,
    video: Option<(Arc<TrackLocalStaticRTP>, u32, u8)>,
}

fn video_track(ssrc: u32) -> Arc<TrackLocalStaticRTP> {
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        format!("bench-{ssrc}"),
        format!("bench-video-{ssrc}"),
        format!("bench-{ssrc}"),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: RTCRtpCodec {
                mime_type: "video/VP8".to_string(),
                clock_rate: 90000,
                ..Default::default()
            },
            ..Default::default()
        }],
    )))
}

async fn gathered_description(
    peer: &Peer,
) -> Result<webrtc::peer_connection::RTCSessionDescription, BoxError> {
    let mut gathered = peer.gathered.clone();
    tokio::time::timeout(Duration::from_secs(10), gathered.wait_for(|g| *g))
        .await
        .map_err(|_| "gathering did not complete")??;
    Ok(peer
        .pc
        .local_description()
        .await
        .ok_or("no local description")?)
}

async fn wait_up(peer: &Peer, channel: bool, timeout: Duration) -> Result<(), BoxError> {
    let mut connected = peer.connected.clone();
    let mut open = peer.open.clone();
    tokio::time::timeout(timeout, async {
        if !connected.wait_for(Option::is_some).await?.unwrap_or(false) {
            return Err::<(), BoxError>("connection failed".into());
        }
        if channel {
            open.wait_for(|o| *o).await?;
        }
        Ok(())
    })
    .await
    .map_err(|_| "timed out connecting")?
}

async fn connect_pair(
    spec: PairSpec,
    role_a: Role,
    role_b: Role,
    ssrc: u32,
    timeout: Duration,
) -> Result<Pair, BoxError> {
    let a = new_peer(role_a.clone()).await?;
    let b = new_peer(role_b).await?;
    let track = if spec.video {
        let track = video_track(ssrc);
        a.pc.add_track(track.clone() as Arc<dyn TrackLocal>).await?;
        Some(track)
    } else {
        None
    };
    let channel = if spec.channel {
        let dc =
            a.pc.create_data_channel(
                "bench",
                Some(RTCDataChannelInit {
                    ordered: spec.ordered,
                    ..Default::default()
                }),
            )
            .await?;
        run_channel(dc.clone(), role_a, a.open_tx.clone());
        Some(dc)
    } else {
        None
    };
    let offer = a.pc.create_offer(None).await?;
    a.pc.set_local_description(offer).await?;
    let offer = gathered_description(&a).await?;
    let payload_type = bench_common::payload_type_of(&offer.sdp, "VP8").unwrap_or(96);
    b.pc.set_remote_description(offer).await?;
    let answer = b.pc.create_answer(None).await?;
    b.pc.set_local_description(answer).await?;
    let answer = gathered_description(&b).await?;
    a.pc.set_remote_description(answer).await?;
    wait_up(&a, spec.channel, timeout).await?;
    wait_up(&b, spec.channel, timeout).await?;
    Ok(Pair {
        a,
        b,
        channel,
        video: track.map(|t| (t, ssrc, payload_type)),
    })
}

/// Paces media on `pair`'s video track, counting what was written in `sent`.
fn spawn_media_sender(pair: &Pair, pps: u32, payload: Bytes, sent: Arc<AtomicU64>) {
    let (track, ssrc, payload_type) = pair.video.clone().expect("a video track");
    tokio::spawn(async move {
        let mut pacer = Pacer::new(pps);
        let mut seq: u16 = 0;
        let mut interval = tokio::time::interval(bench_common::PACING_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            for _ in 0..pacer.due(Instant::now()) {
                seq = seq.wrapping_add(1);
                let packet = rtc::rtp::Packet {
                    header: rtc::rtp::header::Header {
                        version: 2,
                        marker: true,
                        payload_type,
                        sequence_number: seq,
                        timestamp: u32::from(seq).wrapping_mul(3000),
                        ssrc,
                        ..Default::default()
                    },
                    payload: payload.clone(),
                };
                // A refused write (not bound yet) is not counted as sent; the next one is tried.
                if track.write_rtp(packet).await.is_ok() {
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
}

fn media_spec() -> PairSpec {
    PairSpec {
        video: true,
        ..Default::default()
    }
}

fn channel_spec(ordered: bool) -> PairSpec {
    PairSpec {
        channel: true,
        ordered,
        ..Default::default()
    }
}

async fn measure_packets(
    args: &Args,
    counters: &Counters,
    sent: &AtomicU64,
    receivers: u64,
) -> Outcome {
    tokio::time::sleep(args.warmup_time()).await;
    alloc::enable(args.count_allocs);
    let (a, s0) = (Snapshot::take(counters), sent.load(Ordering::Relaxed));
    tokio::time::sleep(args.window()).await;
    let (b, s1) = (Snapshot::take(counters), sent.load(Ordering::Relaxed));
    alloc::enable(false);
    Ok(bench_common::packet_metrics(&a, &b, (s1 - s0) * receivers))
}

async fn throughput(args: &Args) -> Outcome {
    let counters = Arc::new(Counters::default());
    let message = BytesMut::from(&bench_common::payload(args.size, 0)[..]);
    let mut pairs = vec![];
    for i in 0..args.conns {
        pairs.push(
            connect_pair(
                channel_spec(args.ordered),
                Role::BulkSender(message.clone()),
                Role::Sink(counters.clone()),
                1000 + i as u32,
                args.connect_timeout(),
            )
            .await
            .map_err(Failure::from)?,
        );
    }
    tokio::time::sleep(args.warmup_time()).await;
    alloc::enable(args.count_allocs);
    let a = Snapshot::take(&counters);
    tokio::time::sleep(args.window()).await;
    let b = Snapshot::take(&counters);
    alloc::enable(false);
    Ok(bench_common::throughput_metrics(&a, &b))
}

async fn rtt(args: &Args) -> Outcome {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let pair = connect_pair(
        channel_spec(true),
        Role::Pinger(tx),
        Role::Echo,
        1000,
        args.connect_timeout(),
    )
    .await
    .map_err(Failure::from)?;
    let dc = pair.channel.clone().expect("a channel");
    let mut samples = Vec::with_capacity(args.count);
    for seq in 0..(RTT_WARMUP + args.count) as u64 {
        let message = BytesMut::from(&bench_common::payload(args.size, seq)[..]);
        let start = Instant::now();
        dc.send(message).await.map_err(Failure::from)?;
        let (got, at) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .map_err(|_| Failure::Error(format!("no echo of message {seq}")))?
            .ok_or("the channel ended")?;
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
    let mut pairs = vec![];
    for i in 0..args.conns {
        pairs.push(
            connect_pair(
                media_spec(),
                Role::Plain,
                Role::Sink(counters.clone()),
                1000 + i as u32,
                args.connect_timeout(),
            )
            .await
            .map_err(Failure::from)?,
        );
    }
    for pair in &pairs {
        spawn_media_sender(pair, args.pps, payload.clone(), sent.clone());
    }
    measure_packets(args, &counters, &sent, 1).await
}

async fn forward(args: &Args) -> Outcome {
    let counters = Arc::new(Counters::default());
    let sent = Arc::new(AtomicU64::new(0));
    let mut outs = vec![];
    let mut subscriptions = vec![];
    for i in 0..args.receivers {
        let pair = connect_pair(
            media_spec(),
            Role::Plain,
            Role::Sink(counters.clone()),
            2000 + i as u32,
            args.connect_timeout(),
        )
        .await
        .map_err(Failure::from)?;
        let (track, ssrc, payload_type) = pair.video.clone().expect("a video track");
        outs.push(Out {
            track,
            ssrc,
            payload_type,
        });
        subscriptions.push(pair);
    }
    let publisher = connect_pair(
        media_spec(),
        Role::Plain,
        Role::Forwarder(Arc::new(outs)),
        1000,
        args.connect_timeout(),
    )
    .await
    .map_err(Failure::from)?;
    let payload = Bytes::from(bench_common::payload(args.size, 0));
    spawn_media_sender(&publisher, args.pps, payload, sent.clone());
    let mut m = measure_packets(args, &counters, &sent, args.receivers as u64).await?;
    m.insert("receivers".into(), serde_json::json!(args.receivers));
    Ok(m)
}

async fn setup(args: &Args) -> Outcome {
    let mut samples = Vec::with_capacity(args.count);
    let mut failures = 0u64;
    for _ in 0..args.count {
        let start = Instant::now();
        match connect_pair(
            channel_spec(true),
            Role::Plain,
            Role::Plain,
            1000,
            args.connect_timeout(),
        )
        .await
        {
            Ok(pair) => {
                samples.push(start.elapsed());
                let _ = pair.a.pc.close().await;
                let _ = pair.b.pc.close().await;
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
            connect_pair(channel_spec(true), Role::Plain, Role::Plain, 1000, timeout)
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
    Ok(bench_common::idle_metrics(
        args.conns,
        pairs.len(),
        rss_before,
        pss_before,
        connect_s,
        &a,
        &b,
    ))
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
