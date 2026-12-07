//! A data channel with a browser: the README's quick start.
//!
//! `PeerDriver` owns the sockets and gathers the local candidates; the application only
//! signals (here, by copy and paste) and reads events. The connection uses the `Chrome`
//! behaviour profile, the one to start from when the peer is a browser.
//!
//! 1. `cargo run -p rtci-stream-driver --example browser-data-channel`
//!    (optionally followed by a STUN or TURN URL, and for TURN its user name and password).
//! 2. In a browser's developer console (any page), paste the JavaScript this program prints.
//!    Copy the offer it logs (several lines) into this program, then press Enter on an empty
//!    line. A file holding the offer works too: give its path instead.
//! 3. Paste the `answer("...")` line this program prints into the console.
//!
//! The browser sends "hello from the browser"; this program answers every message with an
//! echo, and exits when the browser closes the connection.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rtci::interceptor::Registry;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::MediaEngine;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::configuration::{BehaviourProfile, RTCConfigurationBuilder};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::state::{RTCIceGatheringState, RTCPeerConnectionState};
use rtci::peer_connection::transport::RTCIceServer;
use rtci::sansio::Protocol;
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};
use rtci_stream_driver::sockets::AddressSelection;
use std::io::BufRead;
use std::time::{Duration, Instant};

// `ICE_SERVERS` is replaced with the servers given on the command line (none: `[]`). The
// offer is logged in lines of 64 characters, which a terminal takes whole when pasted.
const BROWSER: &str = r#"(async () => {
  const pc = new RTCPeerConnection({ iceServers: ICE_SERVERS });
  const dc = pc.createDataChannel("chat");
  dc.onopen = () => dc.send("hello from the browser");
  dc.onmessage = (e) => console.log("rtci says:", e.data);
  pc.onconnectionstatechange = () => console.log("connection:", pc.connectionState);
  window.answer = (b64) => pc.setRemoteDescription({ type: "answer", sdp: atob(b64) });
  await pc.setLocalDescription();
  await new Promise((r) => pc.iceGatheringState === "complete" ? r() :
    pc.addEventListener("icegatheringstatechange", () => pc.iceGatheringState === "complete" && r()));
  console.log(btoa(pc.localDescription.sdp).match(/.{1,64}/g).join("\n"));
})();"#;

/// A JavaScript string literal of `s`.
fn js(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The offer: lines up to an empty line (or the end of input), or the file the first line
/// names.
fn read_offer() -> Result<String, Box<dyn std::error::Error>> {
    let mut text = String::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            if text.is_empty() {
                continue;
            }
            break;
        }
        if text.is_empty() && std::path::Path::new(line).is_file() {
            text = std::fs::read_to_string(line)?;
            break;
        }
        text.push_str(line);
    }
    text.retain(|c| !c.is_whitespace());
    Ok(String::from_utf8(BASE64.decode(text)?)?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Optional: a STUN or TURN server for both sides, to connect across NATs.
    // `-- stun:stun.example.org:3478` or `-- turn:turn.example.org:3478 user password`.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ice_servers: Vec<RTCIceServer> = match args.as_slice() {
        [] => vec![],
        [url] => vec![RTCIceServer {
            urls: vec![url.clone()],
            ..Default::default()
        }],
        [url, username, credential] => vec![RTCIceServer {
            urls: vec![url.clone()],
            username: username.clone(),
            credential: credential.clone(),
        }],
        _ => return Err("arguments: [URL [USERNAME CREDENTIAL]]".into()),
    };
    let browser_servers = ice_servers
        .iter()
        .map(|s| {
            if s.username.is_empty() {
                format!("{{ urls: {} }}", js(&s.urls[0]))
            } else {
                format!(
                    "{{ urls: {}, username: {}, credential: {} }}",
                    js(&s.urls[0]),
                    js(&s.username),
                    js(&s.credential)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    // The Chrome profile: libwebrtc's choice wherever an RFC and Chrome differ.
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
    // Host candidates on the default route's interface, read from the host.
    let mut driver = PeerDriver::new(pc, PeerDriverConfig::on_interfaces(AddressSelection::new()));

    let browser = BROWSER.replace("ICE_SERVERS", &format!("[{browser_servers}]"));
    println!("Paste this into the browser's console:\n\n{browser}\n");
    println!("Then paste the offer it logs here, and press Enter on an empty line:");
    let offer = read_offer()?;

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
