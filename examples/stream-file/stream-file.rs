//! Stream a VP8 IVF file over a WebRTC loopback connection using the frame API (`FrameSender`
//! + `FrameReceiver`) and `IVFReader`.
//!
//! Run with:
//! ```sh
//! cargo run --example stream-file
//! cargo run --example stream-file -- path/to/video.ivf
//! ```
#![forbid(unsafe_code)]

use std::fs::File;
use std::io::BufReader;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rtci::frame::{AssemblerConfig, EncodedFrame, FrameReceiver, FrameSender};
use rtci::media::io::ivf_reader::IVFReader;
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::event::RTCPeerConnectionEvent;
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::RTCIceCandidateInit;
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::shared::{TransportContext, TransportMessage, TransportProtocol};

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "examples/test-data/output_vp8.ivf".to_owned());
    let (mut ivf, header) = IVFReader::new(BufReader::new(File::open(&path)?))?;
    let mut link = LoopbackLink::connect()?;
    let frame_step = Duration::from_secs_f64(
        f64::from(header.timebase_numerator.max(1)) / f64::from(header.timebase_denominator.max(1)),
    );
    let ticks = (frame_step.as_secs_f64() * 90_000.0).round() as u32;
    let (mut sent, mut ts) = (0usize, 0u32);
    while let Ok((frame, _)) = ivf.parse_next_frame() {
        let keyframe = frame.first().is_some_and(|b| b & 1 == 0);
        link.send_frame(
            EncodedFrame::new(frame.freeze(), ts).with_keyframe(keyframe),
            frame_step,
        )?;
        sent += 1;
        ts = ts.wrapping_add(ticks);
    }
    let received = link.finish()?;
    println!("stream-file: sent {sent}, received {received} VP8 frames from {path}");
    if received != sent {
        bail!("expected {sent} frames, received {received}");
    }
    Ok(())
}

/// Two in-process `RTCPeerConnection`s with a negotiated VP8 `FrameSender` -> `FrameReceiver` link.
struct LoopbackLink {
    now: Instant,
    tx_pc: RTCPeerConnection,
    rx_pc: RTCPeerConnection,
    tx_addr: SocketAddr,
    rx_addr: SocketAddr,
    sender: FrameSender,
    receiver: FrameReceiver,
    received: usize,
}

impl LoopbackLink {
    fn connect() -> Result<Self> {
        let mut now = Instant::now();
        let tx_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 52001);
        let rx_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 52002);

        let mut tx_me = MediaEngine::default();
        tx_me.register_default_codecs()?;
        let mut rx_me = MediaEngine::default();
        rx_me.register_default_codecs()?;

        let mut tx_pc = RTCPeerConnectionBuilder::new()
            .with_media_engine(tx_me)
            .build(now)?;
        let mut rx_pc = RTCPeerConnectionBuilder::new()
            .with_media_engine(rx_me)
            .build(now)?;

        let track = MediaStreamTrack::new(
            "stream-file".to_owned(),
            "video-0".to_owned(),
            "video-0".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(0x57E4_0001),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_VP8.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: vec![],
                },
                ..Default::default()
            }],
        );
        let sender_id = tx_pc.add_track(track)?;
        add_host(&mut tx_pc, tx_addr.port())?;
        add_host(&mut rx_pc, rx_addr.port())?;

        let offer = tx_pc.create_offer(None)?;
        tx_pc.set_local_description(now, offer.clone())?;
        rx_pc.set_remote_description(now, offer)?;
        let answer = rx_pc.create_answer(None)?;
        rx_pc.set_local_description(now, answer.clone())?;
        tx_pc.set_remote_description(now, answer)?;

        let (mut tx_up, mut rx_up) = (false, false);
        for _ in 0..200 {
            pump(now, &mut tx_pc, &mut rx_pc, tx_addr, rx_addr);
            while let Some(ev) = tx_pc.poll_event() {
                if matches!(
                    ev,
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                        RTCPeerConnectionState::Connected
                    )
                ) {
                    tx_up = true;
                }
            }
            while let Some(ev) = rx_pc.poll_event() {
                if matches!(
                    ev,
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                        RTCPeerConnectionState::Connected
                    )
                ) {
                    rx_up = true;
                }
            }
            if tx_up && rx_up {
                break;
            }
            now += Duration::from_millis(10);
            let _ = tx_pc.handle_timeout(now);
            let _ = rx_pc.handle_timeout(now);
        }
        if !tx_up || !rx_up {
            bail!("loopback connection did not reach Connected");
        }
        let receiver_id = rx_pc
            .get_receivers()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no video receiver"))?;
        let sender = FrameSender::new(&mut tx_pc, sender_id)?;
        let receiver = FrameReceiver::new(&mut rx_pc, receiver_id, AssemblerConfig::default())?;
        Ok(Self {
            now,
            tx_pc,
            rx_pc,
            tx_addr,
            rx_addr,
            sender,
            receiver,
            received: 0,
        })
    }

    fn send_frame(&mut self, frame: EncodedFrame, step: Duration) -> Result<()> {
        self.sender
            .write_frame(&mut self.tx_pc, self.now, 0, &frame)?;
        pump(
            self.now,
            &mut self.tx_pc,
            &mut self.rx_pc,
            self.tx_addr,
            self.rx_addr,
        );
        while let Some(msg) = self.rx_pc.poll_read() {
            if let RTCMessage::RtpPacket(_, pkt) = msg.message {
                self.receiver.handle_rtp(self.now, &pkt);
            }
        }
        while self.receiver.poll_frame().is_some() {
            self.received += 1;
        }
        let _ = self.receiver.poll(&mut self.rx_pc, self.now);
        self.now += step;
        Ok(())
    }

    fn finish(mut self) -> Result<usize> {
        pump(
            self.now,
            &mut self.tx_pc,
            &mut self.rx_pc,
            self.tx_addr,
            self.rx_addr,
        );
        while let Some(msg) = self.rx_pc.poll_read() {
            if let RTCMessage::RtpPacket(_, pkt) = msg.message {
                self.receiver.handle_rtp(self.now, &pkt);
            }
        }
        while self.receiver.poll_frame().is_some() {
            self.received += 1;
        }
        let _ = self.tx_pc.close();
        let _ = self.rx_pc.close();
        Ok(self.received)
    }
}

fn add_host(pc: &mut RTCPeerConnection, port: u16) -> Result<()> {
    pc.add_local_candidate(RTCIceCandidateInit {
        candidate: format!("candidate:1 1 udp 2130706431 127.0.0.1 {port} typ host"),
        ..Default::default()
    })?;
    Ok(())
}

fn pump(
    now: Instant,
    a: &mut RTCPeerConnection,
    b: &mut RTCPeerConnection,
    a_addr: SocketAddr,
    b_addr: SocketAddr,
) {
    for _ in 0..32 {
        let mut moved = false;
        while let Some(tx) = a.poll_write() {
            moved = true;
            let _ = b.handle_read(TransportMessage {
                now,
                transport: TransportContext {
                    local_addr: b_addr,
                    peer_addr: a_addr,
                    transport_protocol: TransportProtocol::UDP,
                    ecn: tx.transport.ecn,
                },
                message: tx.message,
            });
        }
        while let Some(tx) = b.poll_write() {
            moved = true;
            let _ = a.handle_read(TransportMessage {
                now,
                transport: TransportContext {
                    local_addr: a_addr,
                    peer_addr: b_addr,
                    transport_protocol: TransportProtocol::UDP,
                    ecn: tx.transport.ecn,
                },
                message: tx.message,
            });
        }
        if !moved {
            break;
        }
    }
}
