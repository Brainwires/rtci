//! The signaling connection: JSON messages over a WebSocket (`ws://` or `wss://`).
//!
//! Two tasks own the socket, one reading and one writing, so the peer's loop never blocks on
//! it: [`Signaling::try_recv`] takes what arrived, [`Signaling::send`] queues a message.

use futures_util::{SinkExt, StreamExt};
use rtci::peer_connection::transport::{RTCIceCandidateInit, RTCIceServer};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Who makes the offer; the server decides (the second peer to join offers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Offer,
    Answer,
}

/// Every message of the protocol (see the signaling server's documentation).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Signal {
    // From the server.
    Welcome {
        #[serde(rename = "iceServers")]
        ice_servers: Vec<RTCIceServer>,
    },
    Waiting,
    Start {
        role: Role,
    },
    PeerLeft,
    Error {
        reason: String,
    },
    // From the other peer, relayed as they are.
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    /// A trickled candidate; an empty `candidate` string ends a generation's candidates.
    Candidate {
        candidate: RTCIceCandidateInit,
    },
    Bye,
}

pub struct Signaling {
    incoming: mpsc::UnboundedReceiver<Signal>,
    outgoing: Option<mpsc::UnboundedSender<String>>,
    /// A message [`Self::wait`] received before [`Self::try_recv`] asked for it.
    pending: Option<Signal>,
    writer: tokio::task::JoinHandle<()>,
    reader: tokio::task::JoinHandle<()>,
}

/// The signaling connection ended.
#[derive(Debug)]
pub struct Closed;

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the signaling connection closed")
    }
}

impl std::error::Error for Closed {}

impl Signaling {
    pub async fn connect(url: &str) -> crate::Result<Self> {
        let connect = tokio_tungstenite::connect_async(url);
        let (socket, _) = tokio::time::timeout(Duration::from_secs(10), connect).await??;
        let (mut sink, mut stream) = socket.split();

        let (in_tx, incoming) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                match message {
                    Message::Text(text) => match serde_json::from_str::<Signal>(text.as_str()) {
                        Ok(signal) => {
                            if in_tx.send(signal).is_err() {
                                break;
                            }
                        }
                        Err(e) => tracing::debug!("ignored a signaling message: {e}"),
                    },
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        let (outgoing, mut out_rx) = mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });

        Ok(Self {
            incoming,
            outgoing: Some(outgoing),
            pending: None,
            writer,
            reader,
        })
    }

    /// Queues a message for the other peer.
    pub fn send(&self, signal: &Signal) {
        if let (Some(out), Ok(text)) = (&self.outgoing, serde_json::to_string(signal)) {
            let _ = out.send(text);
        }
    }

    /// The next message, if one arrived; `Err` once the connection is gone.
    pub fn try_recv(&mut self) -> Result<Option<Signal>, Closed> {
        if let Some(signal) = self.pending.take() {
            return Ok(Some(signal));
        }
        match self.incoming.try_recv() {
            Ok(signal) => Ok(Some(signal)),
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(Closed),
        }
    }

    /// Waits up to `timeout` for a message (it is kept for [`Self::try_recv`]).
    pub async fn wait(&mut self, timeout: Duration) {
        if self.pending.is_some() {
            return;
        }
        if let Ok(Some(signal)) = tokio::time::timeout(timeout, self.incoming.recv()).await {
            self.pending = Some(signal);
        }
    }

    /// Sends what is queued, then closes the socket.
    pub async fn close(mut self) {
        self.outgoing = None;
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut self.writer).await;
        self.reader.abort();
    }
}

impl Drop for Signaling {
    fn drop(&mut self) {
        self.writer.abort();
        self.reader.abort();
    }
}
