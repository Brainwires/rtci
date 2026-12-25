//! RFC 8016 `MOBILITY-TICKET` attribute (`0x0030`) and `405 Mobility Forbidden` error code.
//!
//! Mobility with TURN ([RFC 8016]) allows a client whose local transport address changes
//! (for example, roaming between Wi-Fi and cellular) to preserve its TURN relayed address,
//! permissions, and channel bindings without tearing down and reallocating:
//!
//! 1. The client includes a zero-length `MOBILITY-TICKET` in its `Allocate` request.
//! 2. The server returns an opaque, integrity-protected `MOBILITY-TICKET` in the `Allocate`
//!    success response.
//! 3. When the client's 5-tuple changes, it sends an authenticated `Refresh` request from the
//!    new transport address carrying the server-issued `MOBILITY-TICKET`.
//! 4. The server validates ownership and liveness, re-keys the allocation to the new 5-tuple,
//!    and returns a freshly rotated `MOBILITY-TICKET` in the `Refresh` success response.
//!
//! [RFC 8016]: https://www.rfc-editor.org/rfc/rfc8016

use stun::attributes::AttrType;
use stun::error::Result;
use stun::error_code::{ErrorCode, ErrorCodeAttribute};
use stun::message::{Getter, Message, Setter};

/// STUN attribute type for `MOBILITY-TICKET` (RFC 8016 §7.1, comprehension-required).
pub const ATTR_MOBILITY_TICKET: AttrType = AttrType(0x0030);

/// STUN error code `405 Mobility Forbidden` (RFC 8016 §7.2).
pub const CODE_MOBILITY_FORBIDDEN: ErrorCode = ErrorCode(405);

/// Maximum byte length accepted for a `MOBILITY-TICKET` value (bounded to keep STUN messages
/// well within single-datagram limits).
pub const MAX_MOBILITY_TICKET_LEN: usize = 512;

/// Constructs the RFC 8016 §7.2 `405 Mobility Forbidden` `ERROR-CODE` attribute.
#[must_use]
pub fn mobility_forbidden_error() -> ErrorCodeAttribute {
    ErrorCodeAttribute {
        code: CODE_MOBILITY_FORBIDDEN,
        reason: b"Mobility Forbidden".to_vec(),
    }
}

/// The RFC 8016 `MOBILITY-TICKET` STUN attribute (`0x0030`).
///
/// An empty value (`MobilityTicket::empty()`) is sent by clients in `Allocate` requests to
/// request mobility support; non-empty values carry opaque server-issued tickets returned in
/// `Allocate` and `Refresh` responses and echoed by clients in migration `Refresh` requests.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct MobilityTicket(pub Vec<u8>);

impl MobilityTicket {
    /// Creates a `MOBILITY-TICKET` carrying `bytes`.
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// Creates a zero-length `MOBILITY-TICKET` for `Allocate` requests (RFC 8016 §3.1).
    #[must_use]
    pub fn empty() -> Self {
        Self(Vec::new())
    }

    /// Returns `true` if the ticket contains zero bytes (as sent in `Allocate` requests).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the ticket payload bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Setter for MobilityTicket {
    /// Adds `MOBILITY-TICKET` (`0x0030`) to `m`.
    fn add_to(&self, m: &mut Message) -> Result<()> {
        if self.0.len() > MAX_MOBILITY_TICKET_LEN {
            return Err(stun::Error::ErrAttributeSizeOverflow);
        }
        m.add(ATTR_MOBILITY_TICKET, &self.0);
        Ok(())
    }
}

impl Getter for MobilityTicket {
    /// Decodes `MOBILITY-TICKET` (`0x0030`) from `m`.
    fn get_from(&mut self, m: &Message) -> Result<()> {
        let v = m.get(ATTR_MOBILITY_TICKET)?;
        if v.len() > MAX_MOBILITY_TICKET_LEN {
            return Err(stun::Error::ErrAttributeSizeOverflow);
        }
        self.0 = v;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::allocate_request;
    use stun::message::{CLASS_ERROR_RESPONSE, METHOD_REFRESH, MessageType};

    #[test]
    fn mobility_ticket_empty_roundtrip() {
        let mut msg = Message::new();
        msg.build(&[
            Box::new(allocate_request()),
            Box::new(stun::message::TransactionId::new()),
            Box::new(MobilityTicket::empty()),
        ])
        .unwrap();

        let mut decoded_msg = Message::new();
        decoded_msg.raw = msg.raw.clone();
        decoded_msg.decode().unwrap();

        let mut ticket = MobilityTicket::new(vec![1, 2, 3]);
        ticket.get_from(&decoded_msg).unwrap();
        assert!(ticket.is_empty());
        assert_eq!(ticket.as_bytes(), b"");
    }

    #[test]
    fn mobility_ticket_opaque_bytes_roundtrip() {
        let payload = b"opaque-rfc8016-ticket-payload-0123456789".to_vec();
        let mut msg = Message::new();
        msg.build(&[
            Box::new(allocate_request()),
            Box::new(stun::message::TransactionId::new()),
            Box::new(MobilityTicket::new(payload.clone())),
        ])
        .unwrap();

        let mut decoded_msg = Message::new();
        decoded_msg.raw = msg.raw.clone();
        decoded_msg.decode().unwrap();

        let mut ticket = MobilityTicket::default();
        ticket.get_from(&decoded_msg).unwrap();
        assert!(!ticket.is_empty());
        assert_eq!(ticket.as_bytes(), payload.as_slice());
    }

    #[test]
    fn mobility_forbidden_error_roundtrip() {
        let mut msg = Message::new();
        msg.build(&[
            Box::new(MessageType::new(METHOD_REFRESH, CLASS_ERROR_RESPONSE)),
            Box::new(stun::message::TransactionId::new()),
            Box::new(mobility_forbidden_error()),
        ])
        .unwrap();

        let mut decoded_msg = Message::new();
        decoded_msg.raw = msg.raw.clone();
        decoded_msg.decode().unwrap();

        let mut err = ErrorCodeAttribute::default();
        err.get_from(&decoded_msg).unwrap();
        assert_eq!(err.code, CODE_MOBILITY_FORBIDDEN);
        assert_eq!(err.code.0, 405);
        assert_eq!(err.reason, b"Mobility Forbidden");
    }

    #[test]
    fn mobility_ticket_rejects_oversized_value() {
        let huge = MobilityTicket::new(vec![0xAA; MAX_MOBILITY_TICKET_LEN + 1]);
        let mut msg = Message::new();
        msg.write_header();
        assert!(huge.add_to(&mut msg).is_err());
    }
}
