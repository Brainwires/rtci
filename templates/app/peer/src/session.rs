//! One WebRTC connection to the other peer of the room: rtci's `RTCPeerConnection`, driven over
//! real sockets by rtci-stream-driver's `PeerDriver` (it gathers the candidates, STUN and TURN
//! included, and runs the timers; the application signals and reads events).

use crate::Args;
use crate::signaling::{Role, Signal, Signaling};
use rtci::data_channel::RTCDataChannelId;
use rtci::interceptor::Registry;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::BehaviourProfile;
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::{RTCPeerConnectionState, RTCSignalingState};
use rtci::peer_connection::transport::{RTCIceCandidateInit, RTCIceServer};
use rtci::sansio::Protocol;
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};
use rtci_stream_driver::sockets::AddressSelection;
use std::time::{Duration, Instant};

/// How long the offerer lets a dropped connection try to recover by itself before it restarts
/// ICE.
const RESTART_ICE_AFTER: Duration = Duration::from_secs(3);

/// What one [`Session::step`] saw.
pub enum Outcome {
    Continue,
    /// `--once`: the greeting came back.
    Finished,
    /// The connection is down (disconnected or failed) and recovering.
    Lost,
}

pub struct Session {
    driver: PeerDriver,
    role: Role,
    once: bool,
    /// The data channel, once open.
    channel: Option<RTCDataChannelId>,
    /// Candidates that arrived before the remote description.
    early_candidates: Vec<RTCIceCandidateInit>,
    /// Since when the connection is down.
    trouble_since: Option<Instant>,
    /// ICE was restarted for the current trouble.
    restarted: bool,
    /// This peer answered a message with an echo.
    echoed: bool,
}

impl Session {
    pub fn new(args: &Args, ice_servers: Vec<RTCIceServer>, role: Role) -> crate::Result<Self> {
        // The Chrome profile: libwebrtc's choice wherever an RFC and Chrome differ, the one to
        // start from when the other peer may be a browser.
        let profile = BehaviourProfile::Chrome;
        let mut media_engine = MediaEngine::for_profile(profile);
        media_engine.register_default_codecs()?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let pc = RTCPeerConnectionBuilder::new()
            .with_configuration(
                RTCConfigurationBuilder::new()
                    .with_ice_servers(ice_servers)
                    .build(),
            )
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_behaviour_profile(profile)
                    .build(),
            )
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(Instant::now())?;
        let config = match args.address {
            Some(ip) => PeerDriverConfig::on(vec![ip]),
            // Host candidates on the default route's interface.
            None => PeerDriverConfig::on_interfaces(AddressSelection::new()),
        };
        Ok(Self {
            driver: PeerDriver::new(pc, config),
            role,
            once: args.once,
            channel: None,
            early_candidates: Vec::new(),
            trouble_since: None,
            restarted: false,
            echoed: false,
        })
    }

    /// Makes and sends an offer: the first one (with the data channel), or an ICE restart.
    pub fn offer(&mut self, signaling: &mut Signaling) -> crate::Result<()> {
        let pc = self.driver.pc_mut();
        if pc.remote_description().is_none() {
            pc.create_data_channel("chat", None)?;
        }
        let offer = pc.create_offer(None)?;
        pc.set_local_description(Instant::now(), offer)?;
        let sdp = pc.local_description().ok_or("no local description")?.sdp;
        signaling.send(&Signal::Offer { sdp });
        Ok(())
    }

    /// An offer, answer or candidate from the other peer.
    pub fn on_signal(&mut self, signal: Signal, signaling: &mut Signaling) -> crate::Result<()> {
        let now = Instant::now();
        let pc = self.driver.pc_mut();
        match signal {
            // The first offer, or the other side restarting ICE.
            Signal::Offer { sdp } => {
                pc.set_remote_description(now, RTCSessionDescription::offer(sdp)?)?;
                self.add_early_candidates();
                let pc = self.driver.pc_mut();
                let answer = pc.create_answer(None)?;
                pc.set_local_description(now, answer)?;
                let sdp = pc.local_description().ok_or("no local description")?.sdp;
                signaling.send(&Signal::Answer { sdp });
            }
            Signal::Answer { sdp } => {
                pc.set_remote_description(now, RTCSessionDescription::answer(sdp)?)?;
                self.add_early_candidates();
            }
            Signal::Candidate { candidate } => {
                if pc.remote_description().is_some() {
                    if let Err(e) = pc.add_remote_candidate(candidate) {
                        tracing::warn!("remote candidate refused: {e}");
                    }
                } else {
                    self.early_candidates.push(candidate);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn add_early_candidates(&mut self) {
        for candidate in std::mem::take(&mut self.early_candidates) {
            if let Err(e) = self.driver.pc_mut().add_remote_candidate(candidate) {
                tracing::warn!("remote candidate refused: {e}");
            }
        }
    }

    /// Runs the connection for up to 20 ms: sockets, timers, events, data channel messages.
    pub async fn step(&mut self, signaling: &mut Signaling) -> crate::Result<Outcome> {
        self.driver.step(Duration::from_millis(20)).await?;

        while let Some(event) = self.driver.poll_event() {
            match event {
                // Trickle ICE: each local candidate goes to the other peer as soon as it is
                // gathered (an end-of-candidates one has an empty `candidate`).
                RTCPeerConnectionEvent::OnIceCandidateEvent(event) => {
                    if let Some(candidate) = event.candidate {
                        signaling.send(&Signal::Candidate {
                            candidate: candidate.to_json()?,
                        });
                    }
                }
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                    tracing::info!("connection: {state}");
                    match state {
                        RTCPeerConnectionState::Connected => {
                            self.trouble_since = None;
                            self.restarted = false;
                        }
                        RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed => {
                            self.trouble_since.get_or_insert_with(Instant::now);
                        }
                        _ => {}
                    }
                }
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => {
                    tracing::info!("data channel open");
                    self.channel = Some(id);
                    if self.role == Role::Offer {
                        self.send_text("hello from the rtci peer")?;
                    }
                }
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnClose(_)) => {
                    self.channel = None;
                }
                _ => {}
            }
        }

        while let Some(read) = self.driver.pc_mut().poll_read() {
            let RTCMessage::DataChannelMessage(_, message) = read.message else {
                continue;
            };
            let text = String::from_utf8_lossy(&message.data).into_owned();
            tracing::info!("received: {text}");
            if text.starts_with("echo: ") {
                if self.once && self.role == Role::Offer {
                    return Ok(Outcome::Finished);
                }
            } else {
                self.send_text(format!("echo: {text}"))?;
                self.echoed = true;
            }
        }

        // The offerer restarts ICE once per trouble, when the connection did not recover by
        // itself; the answerer answers the new offer.
        let Some(since) = self.trouble_since else {
            return Ok(Outcome::Continue);
        };
        if self.role == Role::Offer
            && !self.restarted
            && since.elapsed() > RESTART_ICE_AFTER
            && self.driver.pc().signaling_state() == RTCSignalingState::Stable
        {
            tracing::info!("restarting ICE");
            self.driver.pc_mut().restart_ice();
            self.offer(signaling)?;
            self.restarted = true;
        }
        Ok(Outcome::Lost)
    }

    fn send_text(&mut self, text: impl Into<String>) -> crate::Result<()> {
        if let Some(mut channel) = self
            .channel
            .and_then(|id| self.driver.pc_mut().data_channel(id))
        {
            channel.send_text(Instant::now(), text)?;
        }
        Ok(())
    }

    /// How long the connection has been down (zero while it is up).
    pub fn trouble_for(&self) -> Duration {
        self.trouble_since.map(|t| t.elapsed()).unwrap_or_default()
    }

    pub fn echoed(&self) -> bool {
        self.echoed
    }

    /// Closes the connection in order (DTLS close, TURN allocations released) and its sockets.
    pub async fn shutdown(&mut self) {
        if let Err(e) = self.driver.shutdown(Duration::from_millis(500)).await {
            tracing::debug!("shutdown: {e}");
        }
    }
}
