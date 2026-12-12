//! The SFU example's server: WHIP and WHEP over HTTP (axum), every peer connection on one UDP
//! port (tokio, through `rtci-stream-driver`).
//!
//! ```text
//! cargo run -p rtci-sfu-example -- --http 127.0.0.1:8080 --udp 127.0.0.1:5000
//! ```
//!
//! * `http://127.0.0.1:8080/` is a test page: publish the camera with three simulcast layers,
//!   play it back.
//! * WHIP ingest at `/whip` (OBS: Settings, Stream, Service "WHIP"; GStreamer `whipclientsink`).
//! * WHEP playback at `/whep` (the page, `cargo run -p rtci-whip --example whep-client`, or any
//!   WHEP player).
//! * `POST /layer/<session>?rid=<rid>` pins a subscriber to a layer, `?rid=` (empty) hands it
//!   back to its bandwidth estimate; `POST /svc/<session>?sid=<u8>&tid=<u8>` pins a subscriber's
//!   SVC target (omit both to hand it back to its estimate); `GET /layers` lists the publisher's
//!   layers and what each subscriber gets.
//!
//! `--udp` must be an address the clients can reach: it is the one host candidate of every
//! answer.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use clap::Parser;
use rtci_sfu_example::driver::SfuDriver;
use rtci_sfu_example::http::SfuHttp;
use rtci_sfu_example::sfu::{Sfu, SfuConfig};
use rtci_stream_driver::runtime::{Runtime, TokioRuntime};
use rtci_whip::link::IceServer;
use serde::Deserialize;

#[derive(Parser)]
#[command(about = "A layer-switching SFU on rtci: WHIP in, WHEP out, one UDP port")]
struct Cli {
    /// The HTTP listen address.
    #[arg(long, default_value = "127.0.0.1:8080")]
    http: SocketAddr,
    /// The UDP port every peer connection shares (an address clients can reach).
    #[arg(long, default_value = "127.0.0.1:5000")]
    udp: SocketAddr,
    /// A bearer token WHIP and WHEP ask for.
    #[arg(long)]
    token: Option<String>,
    /// A STUN or TURN server given to clients (`Link: <url>; rel="ice-server"`), repeatable.
    #[arg(long)]
    ice_server: Vec<String>,
}

#[derive(Clone)]
struct App {
    sfu: Arc<Mutex<Sfu>>,
    http: Arc<SfuHttp>,
    runtime: Arc<dyn Runtime>,
}

const INDEX_HTML: &str = include_str!("index.html");

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    let runtime: Arc<dyn Runtime> = Arc::new(TokioRuntime::new());
    let socket = runtime.bind_udp(cli.udp)?;
    let local = socket.local_addr()?;
    let sfu = Arc::new(Mutex::new(Sfu::new(SfuConfig::new(local))));
    let ice_servers = cli.ice_server.into_iter().map(IceServer::new).collect();
    let app = App {
        sfu: sfu.clone(),
        http: Arc::new(SfuHttp::new(ice_servers, cli.token)),
        runtime: runtime.clone(),
    };

    let mut driver = SfuDriver::new(runtime, socket, sfu);
    tokio::spawn(async move {
        loop {
            if let Err(e) = driver.step(Duration::from_millis(10)).await {
                log::error!("udp: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    });

    let router = Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/whip", any(signal))
        .route("/whip/session/{id}", any(signal))
        .route("/whep", any(signal))
        .route("/whep/session/{id}", any(signal))
        .route("/layer/{id}", post(layer))
        .route("/svc/{id}", post(svc))
        .route("/layers", get(layers))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(cli.http).await?;
    log::info!(
        "WHIP http://{0}/whip, WHEP http://{0}/whep, media on udp {local}",
        listener.local_addr()?
    );
    axum::serve(listener, router).await?;
    Ok(())
}

/// WHIP and WHEP: axum's request as an `http::Request<Bytes>` to `SfuHttp`, its response back.
async fn signal(State(app): State<App>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    let request = http::Request::from_parts(parts, body);
    let now = app.runtime.now();
    let response = {
        let mut sfu = app.sfu.lock().unwrap_or_else(|p| p.into_inner());
        app.http.handle(&mut sfu, now, &request)
    };
    response.map(axum::body::Body::from)
}

#[derive(Deserialize)]
struct LayerQuery {
    rid: Option<String>,
}

/// The knob: pins a subscriber to a layer, or (empty `rid`) hands it back to its estimate.
async fn layer(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<LayerQuery>,
) -> impl IntoResponse {
    let rid = query.rid.filter(|r| !r.is_empty());
    let now = app.runtime.now();
    let found = app
        .sfu
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_manual_layer(now, &id, rid);
    if found {
        http::StatusCode::NO_CONTENT
    } else {
        http::StatusCode::NOT_FOUND
    }
}

#[derive(Deserialize)]
struct SvcQuery {
    sid: Option<u8>,
    tid: Option<u8>,
}

/// The SVC knob: pins a subscriber to spatial layer `sid` and temporal layers up to `tid`,
/// or (omitting both) hands it back to its estimate.
async fn svc(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<SvcQuery>,
) -> impl IntoResponse {
    let layers = match (query.sid, query.tid) {
        (Some(sid), Some(tid)) => Some((sid, tid)),
        (None, None) => None,
        _ => return http::StatusCode::BAD_REQUEST,
    };
    let now = app.runtime.now();
    let found = app
        .sfu
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_manual_svc(now, &id, layers);
    if found {
        http::StatusCode::NO_CONTENT
    } else {
        http::StatusCode::NOT_FOUND
    }
}

/// The publisher's layers and what each subscriber gets, as text.
async fn layers(State(app): State<App>) -> String {
    let now = app.runtime.now();
    let mut sfu = app.sfu.lock().unwrap_or_else(|p| p.into_inner());
    let mut out = String::new();
    for l in sfu.layers(now) {
        out.push_str(&format!(
            "layer {:?}: {} kbit/s\n",
            l.rid,
            (l.bitrate_bps / 1000.0).round()
        ));
    }
    for (id, current, target) in sfu.subscriber_list() {
        out.push_str(&format!(
            "{id}: forwarding {current:?}, target {target:?}\n"
        ));
    }
    out
}
