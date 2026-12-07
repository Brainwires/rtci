//! A data channel with a browser: the README's quick start.
//!
//! `PeerDriver` owns the sockets and gathers the local candidates; the application only
//! signals (here, by copy and paste) and reads events. The connection uses the `Chrome`
//! behaviour profile, the one to start from when the peer is a browser.
//!
//! 1. `cargo run -p rtci-stream-driver --example browser-data-channel`
//! 2. In a browser's developer console (any page), paste the JavaScript this program prints,
//!    then copy the offer it logs into this program and press Enter.
//! 3. Paste the answer this program prints into the console as `answer("...")`.
//!
//! The browser sends "hello from the browser"; this program answers every message with an
//! echo, and exits when the browser closes the connection.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rtci::interceptor::Registry;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::BehaviourProfile;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::{RTCIceGatheringState, RTCPeerConnectionState};
use rtci::sansio::Protocol;
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};
use rtci_stream_driver::sockets::AddressSelection;
use std::time::{Duration, Instant};

const BROWSER: &str = r#"const pc = new RTCPeerConnection();
const dc = pc.createDataChannel("chat");
dc.onopen = () => dc.send("hello from the browser");
dc.onmessage = (e) => console.log("rtci says:", e.data);
await pc.setLocalDescription();
await new Promise((r) => pc.iceGatheringState === "complete" ? r() :
  pc.addEventListener("icegatheringstatechange", () => pc.iceGatheringState === "complete" && r()));
console.log(btoa(pc.localDescription.sdp));
var answer = (b64) => pc.setRemoteDescription({ type: "answer", sdp: atob(b64) });"#;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The Chrome profile: libwebrtc's choice wherever an RFC and Chrome differ.
    let profile = BehaviourProfile::Chrome;
    let mut media_engine = MediaEngine::for_profile(profile);
    media_engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let pc = RTCPeerConnectionBuilder::new()
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_behaviour_profile(profile)
                .build(),
        )
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build(Instant::now())?;
    // Host candidates on the default route's interface, read from the host.
    let mut driver = PeerDriver::new(pc, PeerDriverConfig::on_interfaces(AddressSelection::new()));

    println!("Paste this into the browser's console:\n\n{BROWSER}\n\nThen paste its offer here:");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let offer = String::from_utf8(BASE64.decode(line.trim())?)?;

    let now = Instant::now();
    driver
        .pc_mut()
        .set_remote_description(now, RTCSessionDescription::offer(offer)?)?;
    let answer = driver.pc_mut().create_answer(None)?;
    driver.pc_mut().set_local_description(now, answer)?;

    let mut answered = false;
    loop {
        driver.step(Duration::from_millis(20)).await?;
        while let Some(event) = driver.poll_event() {
            match event {
                // The answer goes out once it lists every local candidate (no trickling over
                // copy and paste).
                RTCPeerConnectionEvent::OnIceGatheringStateChangeEvent(
                    RTCIceGatheringState::Complete,
                ) if !answered => {
                    let sdp = driver.pc().local_description().ok_or("no answer")?.sdp;
                    println!(
                        "\nIn the browser's console:\n\nanswer(\"{}\")\n",
                        BASE64.encode(sdp)
                    );
                    answered = true;
                }
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                    println!("connection: {state}");
                    if matches!(
                        state,
                        RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed
                    ) {
                        return Ok(());
                    }
                }
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => {
                    println!("data channel {id:?} open");
                }
                _ => {}
            }
        }
        while let Some(read) = driver.pc_mut().poll_read() {
            if let RTCMessage::DataChannelMessage(id, message) = read.message {
                let text = String::from_utf8_lossy(&message.data).into_owned();
                println!("browser says: {text}");
                if let Some(mut channel) = driver.pc_mut().data_channel(id) {
                    channel.send_text(Instant::now(), format!("echo: {text}"))?;
                }
            }
        }
    }
}
