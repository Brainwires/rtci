//! Native peer: joins a room on the signaling server, connects to the other member (the
//! browser page or a second native peer) and answers every data channel message with an echo.
//!
//! ```text
//! cargo run --bin peer -- [--server ws://127.0.0.1:8080] [--room demo] [--address IP] [--once]
//! ```
//!
//! * `--server`: the signaling server (`ws://` or `wss://`); env `SIGNAL_URL`.
//! * `--room`: the room to join; env `ROOM`.
//! * `--address`: gather host candidates on this address only (the default is the interface of
//!   the default route). `--address 127.0.0.1` keeps a test on loopback.
//! * `--once`: exit after one exchange (the offerer once its greeting came back as an echo, the
//!   answerer once the other peer left after its echo); used by `scripts/smoke.sh`.
//!
//! The server says who offers (the second peer to join). The offerer creates the data channel
//! "chat" and greets on it; whoever receives a message that is not an echo answers `echo: ...`.
//!
//! Failure handling: when the connection drops, the offerer restarts ICE (a new offer with new
//! credentials, the same DTLS and SCTP association); if it is not back within `REJOIN_AFTER`,
//! or the signaling connection breaks, the peer leaves and joins the room again with a fresh
//! connection. Ctrl-C closes the connection in order (`PeerDriver::shutdown`) and leaves.

#![forbid(unsafe_code)]

mod session;
mod signaling;

use session::{Outcome, Session};
use signaling::{Role, Signal, Signaling};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug)]
pub struct Args {
    server: String,
    room: String,
    address: Option<std::net::IpAddr>,
    once: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Args {
            server: std::env::var("SIGNAL_URL").unwrap_or_else(|_| "ws://127.0.0.1:8080".into()),
            room: std::env::var("ROOM").unwrap_or_else(|_| "demo".into()),
            address: None,
            once: false,
        };
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--server" => args.server = it.next().ok_or("--server needs a URL")?,
                "--room" => args.room = it.next().ok_or("--room needs a name")?,
                "--address" => {
                    args.address = Some(it.next().ok_or("--address needs an IP")?.parse()?)
                }
                "--once" => args.once = true,
                "-h" | "--help" => {
                    println!(
                        "peer [--server ws://127.0.0.1:8080] [--room demo] [--address IP] [--once]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other}").into()),
            }
        }
        Ok(args)
    }

    /// The signaling WebSocket's URL for the room.
    fn ws_url(&self) -> String {
        format!(
            "{}/ws?room={}",
            self.server.trim_end_matches('/'),
            self.room
        )
    }
}

/// How long a dropped connection may take to come back before the peer joins again.
const REJOIN_AFTER: Duration = Duration::from_secs(20);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    // The TLS provider for `wss://` signaling (the WebRTC connection has its own DTLS).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let args = Args::parse()?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop.store(true, Ordering::SeqCst);
        });
    }

    let mut backoff = Duration::from_secs(1);
    loop {
        let started = std::time::Instant::now();
        match run(&args, &stop).await {
            Ok(Exit::Done) => return Ok(()),
            Ok(Exit::Rejoin) => tracing::info!("joining the room again"),
            Err(e) if is_fatal(&*e) => return Err(e),
            Err(e) => tracing::warn!("signaling: {e}"),
        }
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        // A stay that lasted a while starts the backoff over.
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

enum Exit {
    /// Ctrl-C, or `--once` finished.
    Done,
    /// Leave and join the room again.
    Rejoin,
}

#[derive(Debug)]
struct Fatal(String);

impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fatal {}

fn is_fatal(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<Fatal>().is_some()
}

/// One stay in the room: from joining to leaving.
async fn run(args: &Args, stop: &AtomicBool) -> Result<Exit> {
    let mut signaling = Signaling::connect(&args.ws_url()).await?;
    tracing::info!(room = args.room, "connected to {}", args.server);
    let mut ice_servers = Vec::new();
    let mut session: Option<Session> = None;
    // `--once`, answerer side: the other peer left after this one echoed.
    let mut finished = false;

    let exit = 'room: loop {
        if stop.load(Ordering::SeqCst) || finished {
            break Exit::Done;
        }

        // Run the connection for a moment (or just wait for signaling without one).
        if let Some(s) = session.as_mut() {
            match s.step(&mut signaling).await? {
                Outcome::Continue => {}
                Outcome::Finished => break Exit::Done,
                Outcome::Lost if s.trouble_for() > REJOIN_AFTER => {
                    tracing::warn!("the connection did not come back");
                    break Exit::Rejoin;
                }
                Outcome::Lost => {}
            }
        } else {
            signaling.wait(Duration::from_millis(50)).await;
        }

        // Everything the server and the other peer sent meanwhile.
        loop {
            let message = match signaling.try_recv() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(closed) => {
                    tracing::warn!("{closed}");
                    break 'room Exit::Rejoin;
                }
            };
            match message {
                Signal::Welcome {
                    ice_servers: servers,
                } => ice_servers = servers,
                Signal::Waiting => tracing::info!("waiting for the other peer"),
                Signal::Start { role } => {
                    if let Some(mut old) = session.take() {
                        old.shutdown().await;
                    }
                    tracing::info!(?role, "the other peer is here");
                    let mut s = Session::new(args, ice_servers.clone(), role)?;
                    if role == Role::Offer {
                        s.offer(&mut signaling)?;
                    }
                    session = Some(s);
                }
                Signal::PeerLeft | Signal::Bye => {
                    tracing::info!("the other peer left");
                    if let Some(mut s) = session.take() {
                        finished = args.once && s.echoed();
                        s.shutdown().await;
                    }
                }
                Signal::Error { reason } => {
                    return Err(Box::new(Fatal(format!("server refused: {reason}"))));
                }
                remote => {
                    if let Some(s) = session.as_mut() {
                        s.on_signal(remote, &mut signaling)?;
                    }
                }
            }
        }
    };

    if let Some(mut s) = session.take() {
        signaling.send(&Signal::Bye);
        s.shutdown().await;
    }
    signaling.close().await;
    Ok(exit)
}
