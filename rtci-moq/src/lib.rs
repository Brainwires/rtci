#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(rust_2018_idioms)]

//! Pure-Rust sans-I/O **IETF Media over QUIC Transport (`draft-ietf-moq-transport`)**
//! wire codec, GOP-aware group cache, pub/sub relay engine, and WebRTC RTP bridge.
//!
//! `rtci-moq` decouples MoQ Transport framing, session negotiation, caching, and fan-out
//! completely from any QUIC or async runtime (`quinn`, `quiche`, `s2n-quic`, WebTransport,
//! or custom drivers). All state transitions are deterministic with zero ambient clock reads
//! and zero `unsafe` code.
//!
//! # Architecture
//!
//! * [`varint`] — RFC 9000 §16 1/2/4/8-byte QUIC variable-length integer encoder/decoder
//!   with strict bounds checking and typed [`MoqError`] reporting.
//! * [`wire`] — MoQ Transport control messages ([`ClientSetup`], [`ServerSetup`],
//!   [`Announce`], [`AnnounceOk`], [`AnnounceError`], [`Unannounce`], [`Subscribe`],
//!   [`SubscribeOk`], [`SubscribeError`], [`Unsubscribe`], [`SubscribeDone`], [`Fetch`],
//!   [`GoAway`], [`MaxSubscribeId`]) plus subgroup stream ([`SubgroupHeader`], [`ObjectHeader`])
//!   and datagram ([`MoqObject`]) framing.
//! * [`cache`] — Bounded GOP/group-aware ring cache ([`GroupCache`]) storing `(group_id, object_id)`
//!   objects with keyframe-aligned late-joiner catch-up and whole-group eviction.
//! * [`relay`] — Sans-I/O [`MoqRelay`] and [`MoqSession`] pub/sub fan-out engine with namespace
//!   prefix routing, priority + [`GroupOrder`] scheduling, congestion group-drop backpressure,
//!   and [`RelayStats`] telemetry.
//! * `bridge` *(requires feature `rtp`, enabled by default)* — WebRTC RTP <-> MoQ Object
//!   bridge (`RtpToMoqPacketizer` and `MoqToRtpDepacketizer`) enabling direct fan-out of
//!   `rtci` WebRTC / WHIP ingest streams over MoQ Transport.
//!
//! # Embedded `#![no_std]` + `alloc` Support
//!
//! Disable default features (`default-features = false`) to build the full MoQT varint codec,
//! control/data wire framing, [`GroupCache`], and [`MoqRelay`] engine in `#![no_std]` + `alloc`
//! environments (such as embedded microcontrollers and `wasm32-unknown-unknown`).
//!
//! # Quick Start
//!
//! ```
//! use bytes::Bytes;
//! use rtci_moq::{
//!     Announce, ClientSetup, ControlMessage, FilterType, FullTrackName, MoqObject, MoqRelay,
//!     RelayConfig, Role, SessionId, SetupVersion, Subscribe, TrackNamespace,
//! };
//!
//! let mut relay = MoqRelay::new(RelayConfig::new()).unwrap();
//! let publisher = SessionId(1);
//! let subscriber = SessionId(2);
//!
//! // Register and negotiate both sessions.
//! for (id, role) in [(publisher, Role::Publisher), (subscriber, Role::Subscriber)] {
//!     relay.add_session(id).unwrap();
//!     let setup = ControlMessage::ClientSetup(ClientSetup::new(
//!         vec![SetupVersion::DRAFT_11],
//!         role,
//!     ));
//!     relay.handle_control(id, setup).unwrap();
//!     assert!(matches!(
//!         relay.poll_outbound_control(id),
//!         Some(ControlMessage::ServerSetup(_))
//!     ));
//! }
//!
//! // Publisher announces namespace and publishes a keyframe object.
//! let ns = TrackNamespace::from_parts(["live", "studio"]).unwrap();
//! let track = FullTrackName::new(ns.clone(), b"video");
//! relay
//!     .handle_control(publisher, ControlMessage::Announce(Announce::new(ns)))
//!     .unwrap();
//! relay
//!     .publish_object(
//!         publisher,
//!         &track,
//!         MoqObject::new(1, 0, 0, 0, 16, Bytes::from_static(b"keyframe")),
//!     )
//!     .unwrap();
//!
//! // Late-joining subscriber subscribes with LatestGroup and catches up from GroupCache.
//! relay
//!     .handle_control(
//!         subscriber,
//!         ControlMessage::Subscribe(
//!             Subscribe::new(0, 99, track).with_filter(FilterType::LatestGroup),
//!         ),
//!     )
//!     .unwrap();
//!
//! let delivered = relay.poll_outbound_object(subscriber).unwrap();
//! assert_eq!(delivered.track_alias, 99);
//! assert_eq!(delivered.payload, Bytes::from_static(b"keyframe"));
//! ```

extern crate alloc;

#[cfg(feature = "rtp")]
pub mod bridge;
pub mod cache;
pub mod error;
#[cfg(all(test, feature = "std"))]
mod lean_oracle_test;
pub mod relay;
pub mod varint;
pub mod wire;

#[cfg(feature = "rtp")]
pub use bridge::{
    BridgeCodec, MoqRtpMetadata, MoqToRtpDepacketizer, RtpBridgeConfig, RtpToMoqPacketizer,
    decode_rtp_metadata, detect_keyframe,
};
pub use cache::{CacheStats, GroupCache, GroupCacheConfig};
pub use error::{MoqError, Result};
pub use relay::{MoqRelay, MoqSession, RelayConfig, RelayStats, SessionId, SessionState};
pub use varint::{
    MAX_1BYTE_VARINT, MAX_2BYTE_VARINT, MAX_4BYTE_VARINT, MAX_VARINT, decode_varint,
    decode_varint_cursor, encode_varint, encode_varint_to_slice, encoded_len,
};
pub use wire::{
    Announce, AnnounceError, AnnounceOk, ClientSetup, ControlMessage, Fetch, FetchCancel,
    FetchError, FetchOk, FilterType, FullTrackName, GoAway, GroupOrder, MaxSubscribeId, MoqObject,
    ObjectHeader, ObjectStatus, Role, ServerSetup, SetupParameter, SetupVersion, SubgroupHeader,
    Subscribe, SubscribeAnnounces, SubscribeAnnouncesError, SubscribeAnnouncesOk, SubscribeDone,
    SubscribeError, SubscribeOk, SubscribeUpdate, TrackNamespace, TrackStatus, TrackStatusCode,
    TrackStatusRequest, Unannounce, Unsubscribe, UnsubscribeAnnounces, VersionSpecificParameter,
};
