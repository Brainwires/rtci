//! The ICE servers handed to peers: STUN, and TURN with short-lived credentials.
//!
//! The TURN credentials follow coturn's `use-auth-secret` scheme (the "TURN REST API" of
//! draft-uberti-behave-turn-rest): the username is `<expiry unix time>:<id>` and the password is
//! `base64(HMAC-SHA1(secret, username))`. coturn, started with the same `static-auth-secret`,
//! recomputes the password and refuses a username whose expiry has passed, so the secret never
//! leaves the server and a leaked credential stops working by itself.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha1::Sha1;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One entry of `RTCConfiguration.iceServers`, in the browser's JSON form.
#[derive(Clone, Debug, Serialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// What the server hands out, read from the environment once at start.
#[derive(Clone, Debug, Default)]
pub struct IceConfig {
    /// `STUN_URIS`: comma separated, e.g. `stun:turn.example.com:3478`. None by default: two
    /// peers on one machine or one LAN need no STUN.
    pub stun_uris: Vec<String>,
    /// `TURN_URIS` and `TURN_SECRET`: TURN is offered only when both are set.
    pub turn: Option<TurnConfig>,
}

#[derive(Clone, Debug)]
pub struct TurnConfig {
    /// e.g. `turn:turn.example.com:3478?transport=udp`, `turn:turn.example.com:3478?transport=tcp`.
    pub uris: Vec<String>,
    /// The `static-auth-secret` coturn runs with.
    pub secret: String,
    /// How long a credential stays valid (`TURN_TTL`, seconds; default one hour).
    pub ttl: Duration,
}

impl IceConfig {
    pub fn from_env() -> Self {
        let list = |name: &str| -> Vec<String> {
            std::env::var(name)
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        let stun_uris = list("STUN_URIS");
        let turn_uris = list("TURN_URIS");
        let secret = std::env::var("TURN_SECRET").unwrap_or_default();
        let ttl = std::env::var("TURN_TTL")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3600);
        let turn = if turn_uris.is_empty() || secret.is_empty() {
            None
        } else {
            Some(TurnConfig {
                uris: turn_uris,
                secret,
                ttl: Duration::from_secs(ttl),
            })
        };
        Self { stun_uris, turn }
    }

    /// The ICE servers for a peer of room `id`: the STUN servers, then TURN with a credential
    /// that expires after the configured lifetime.
    pub fn servers(&self, id: &str) -> Vec<IceServer> {
        let mut servers = Vec::new();
        if !self.stun_uris.is_empty() {
            servers.push(IceServer {
                urls: self.stun_uris.clone(),
                username: None,
                credential: None,
            });
        }
        if let Some(turn) = &self.turn {
            let expiry = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_add(turn.ttl)
                .as_secs();
            let (username, credential) = turn_credential(&turn.secret, expiry, id);
            servers.push(IceServer {
                urls: turn.uris.clone(),
                username: Some(username),
                credential: Some(credential),
            });
        }
        servers
    }
}

/// coturn `use-auth-secret` credentials: (`"<expiry>:<id>"`, `base64(HMAC-SHA1(secret, username))`).
pub fn turn_credential(secret: &str, expiry_unix: u64, id: &str) -> (String, String) {
    let username = format!("{expiry_unix}:{id}");
    // HMAC takes a key of any length.
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(username.as_bytes());
    let credential = BASE64.encode(mac.finalize().into_bytes());
    (username, credential)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The credential coturn computes for the same secret and username (HMAC-SHA1, base64).
    #[test]
    fn turn_credential_matches_the_rest_scheme() {
        let (username, credential) = turn_credential("north", 1_700_000_000, "demo");
        assert_eq!(username, "1700000000:demo");
        // python3 -c 'import hmac,hashlib,base64;print(base64.b64encode(hmac.new(b"north",
        //   b"1700000000:demo",hashlib.sha1).digest()).decode())'
        assert_eq!(credential, "0fPtCL4ExhNV20Cjm4hWVgnceXs=");
    }

    #[test]
    fn turn_needs_both_uris_and_secret() {
        let config = IceConfig {
            stun_uris: vec!["stun:example.org:3478".into()],
            turn: None,
        };
        let servers = config.servers("demo");
        assert_eq!(servers.len(), 1);
        assert!(servers[0].username.is_none());
    }
}
