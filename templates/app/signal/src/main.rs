//! Signaling server.
//!
//! * `GET /` serves the browser page (`web/index.html`, compiled in).
//! * `GET /ice-servers?room=<id>` returns `{"iceServers": [...]}` for `new RTCPeerConnection`.
//! * `GET /ws?room=<id>` is the signaling WebSocket.
//!
//! A room holds at most two peers. The server never looks inside the session: it relays the
//! peers' `offer`, `answer`, `candidate` and `bye` messages to the other member as they are, and
//! tells each peer what happens in the room:
//!
//! | server -> peer                          | when                                            |
//! |-----------------------------------------|-------------------------------------------------|
//! | `{"type":"welcome","iceServers":[...]}` | on joining (the same list as `/ice-servers`)    |
//! | `{"type":"waiting"}`                    | on joining an empty room                        |
//! | `{"type":"start","role":"offer"}`       | to the second peer to join: it makes the offer  |
//! | `{"type":"start","role":"answer"}`      | to the peer already there                       |
//! | `{"type":"peer-left"}`                  | when the other peer disconnects                 |
//! | `{"type":"error","reason":"..."}`       | a full room or a bad request, then the socket closes |
//!
//! Configuration (environment): `LISTEN` (default `127.0.0.1:8080`), `STUN_URIS`, `TURN_URIS`,
//! `TURN_SECRET`, `TURN_TTL` (see `ice.rs`), `RUST_LOG`.

#![forbid(unsafe_code)]

mod ice;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use ice::IceConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The browser page, compiled into the binary so `cargo run` works from any directory.
const INDEX_HTML: &str = include_str!("../../web/index.html");

/// Limits that keep one client from using up the server.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_ROOMS: usize = 10_000;
/// Messages a socket may send per second; an offer, an answer and a few dozen candidates per
/// negotiation are far below this. Messages over the limit are dropped.
const MAX_MESSAGES_PER_SECOND: u32 = 50;
/// Messages waiting for a slow receiver before more are dropped.
const OUTBOX: usize = 256;

/// The message types peers may send each other through the server.
const RELAYED: [&str; 4] = ["offer", "answer", "candidate", "bye"];

#[derive(Clone)]
struct AppState {
    ice: Arc<IceConfig>,
    rooms: Arc<Mutex<HashMap<String, Vec<Member>>>>,
    next_id: Arc<AtomicU64>,
}

struct Member {
    id: u64,
    tx: mpsc::Sender<String>,
}

#[derive(Deserialize)]
struct RoomQuery {
    room: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let state = AppState {
        ice: Arc::new(IceConfig::from_env()),
        rooms: Arc::default(),
        next_id: Arc::default(),
    };
    tracing::info!(
        stun = state.ice.stun_uris.len(),
        turn = state.ice.turn.is_some(),
        "ICE servers configured"
    );

    let app = Router::new()
        .route("/", get(index))
        .route("/ice-servers", get(ice_servers))
        .route("/ws", get(ws))
        .with_state(state);

    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!("listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // The page's own script and connections only.
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(INDEX_HTML),
    )
        .into_response()
}

async fn ice_servers(State(state): State<AppState>, Query(q): Query<RoomQuery>) -> Response {
    let room = q
        .room
        .filter(|r| valid_room(r))
        .unwrap_or_else(|| "anon".into());
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(json!({ "iceServers": state.ice.servers(&room) })),
    )
        .into_response()
}

async fn ws(
    State(state): State<AppState>,
    Query(q): Query<RoomQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(room) = q.room.filter(|r| valid_room(r)) else {
        return (StatusCode::BAD_REQUEST, "room: 1 to 64 of A-Z a-z 0-9 - _").into_response();
    };
    upgrade
        .max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| session(state, room, socket))
}

fn valid_room(room: &str) -> bool {
    (1..=64).contains(&room.len())
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One peer's connection: joins the room, relays its messages, leaves.
async fn session(state: AppState, room: String, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let id = state.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, mut outbox) = mpsc::channel::<String>(OUTBOX);

    // Everything for this peer goes through its outbox; one task writes it to the socket.
    let writer = tokio::spawn(async move {
        while let Some(text) = outbox.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let welcome = json!({ "type": "welcome", "iceServers": state.ice.servers(&room) });
    let _ = tx.try_send(welcome.to_string());

    if let Err(reason) = join(&state, &room, id, &tx) {
        tracing::info!(room, reason, "join refused");
        let _ = tx.try_send(json!({ "type": "error", "reason": reason }).to_string());
        drop(tx);
        let _ = writer.await;
        return;
    }
    tracing::info!(room, peer = id, "joined");

    let mut window = Instant::now();
    let mut count = 0u32;
    while let Some(Ok(message)) = stream.next().await {
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => break,
            // Pings are answered by axum; binary frames are not part of the protocol.
            _ => continue,
        };
        if window.elapsed() >= Duration::from_secs(1) {
            window = Instant::now();
            count = 0;
        }
        count += 1;
        if count > MAX_MESSAGES_PER_SECOND {
            continue;
        }
        let relayed = serde_json::from_str::<Value>(text.as_str())
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(String::from))
            .is_some_and(|t| RELAYED.contains(&t.as_str()));
        if !relayed {
            tracing::debug!(room, peer = id, "dropped a message that is not relayed");
            continue;
        }
        let rooms = state.rooms.lock().expect("rooms lock");
        for other in rooms.get(&room).into_iter().flatten() {
            if other.id != id {
                // A receiver that does not keep up loses messages rather than stalling the room.
                let _ = other.tx.try_send(text.as_str().to_owned());
            }
        }
    }

    leave(&state, &room, id);
    tracing::info!(room, peer = id, "left");
    drop(tx);
    let _ = writer.await;
}

/// Adds the peer to the room: the first one waits, the second one makes the offer.
fn join(
    state: &AppState,
    room: &str,
    id: u64,
    tx: &mpsc::Sender<String>,
) -> Result<(), &'static str> {
    let mut rooms = state.rooms.lock().expect("rooms lock");
    if !rooms.contains_key(room) && rooms.len() >= MAX_ROOMS {
        return Err("server full");
    }
    let members = rooms.entry(room.to_owned()).or_default();
    match members.as_slice() {
        [] => {
            let _ = tx.try_send(json!({ "type": "waiting" }).to_string());
        }
        [other] => {
            let _ = other
                .tx
                .try_send(json!({ "type": "start", "role": "answer" }).to_string());
            let _ = tx.try_send(json!({ "type": "start", "role": "offer" }).to_string());
        }
        _ => return Err("room full"),
    }
    members.push(Member { id, tx: tx.clone() });
    Ok(())
}

fn leave(state: &AppState, room: &str, id: u64) {
    let mut rooms = state.rooms.lock().expect("rooms lock");
    let Some(members) = rooms.get_mut(room) else {
        return;
    };
    members.retain(|m| m.id != id);
    for other in members.iter() {
        let _ = other
            .tx
            .try_send(json!({ "type": "peer-left" }).to_string());
    }
    if members.is_empty() {
        rooms.remove(room);
    }
}
