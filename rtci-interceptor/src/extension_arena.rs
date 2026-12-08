//! Header extension values cut from one shared buffer instead of an allocation each.

use bytes::{Bytes, BytesMut};
use shared::error::Error;
use shared::marshal::Marshal;

/// How much one buffer holds: about a thousand of the few-octet values the interceptors
/// stamp (a transport-wide sequence number is two octets, an abs-send-time three).
const SLAB: usize = 4096;

/// Where an interceptor that stamps every outbound packet takes the extension value's bytes
/// from: each value is a reference into a buffer shared with the values before it, so a
/// packet's stamp costs no allocation of its own. A buffer stays alive while a value in it
/// does (a packet in a send history); a full one is left to them and a new one started.
#[derive(Default)]
pub(crate) struct ExtensionArena {
    slab: BytesMut,
}

impl ExtensionArena {
    /// `value`, as bytes of its own.
    pub(crate) fn copy(&mut self, value: &[u8]) -> Bytes {
        self.room(value.len());
        self.slab.extend_from_slice(value);
        self.slab.split().freeze()
    }

    /// What `value` marshals to.
    pub(crate) fn marshal(&mut self, value: &impl Marshal) -> Result<Bytes, Error> {
        let size = value.marshal_size();
        self.room(size);
        self.slab.resize(size, 0);
        match value.marshal_to(&mut self.slab) {
            Ok(written) if written == size => Ok(self.slab.split().freeze()),
            Ok(written) => {
                self.slab.clear();
                Err(Error::Other(format!(
                    "marshal_to output size {written}, but expect {size}"
                )))
            }
            Err(err) => {
                self.slab.clear();
                Err(err)
            }
        }
    }

    /// A new buffer when what is left of this one cannot hold `size` octets.
    fn room(&mut self, size: usize) {
        if self.slab.capacity() < size {
            self.slab = BytesMut::with_capacity(SLAB.max(size));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_their_bytes_across_buffers() {
        let mut arena = ExtensionArena::default();
        let values: Vec<Bytes> = (0..3000u16).map(|n| arena.copy(&n.to_be_bytes())).collect();
        for (n, value) in values.iter().enumerate() {
            assert_eq!(value.as_ref(), (n as u16).to_be_bytes());
        }
        let tcc = rtp::extension::transport_cc_extension::TransportCcExtension {
            transport_sequence: 0x1234,
        };
        assert_eq!(
            arena.marshal(&tcc).unwrap(),
            tcc.marshal().unwrap().freeze()
        );
        let big = vec![7u8; SLAB + 1];
        assert_eq!(arena.copy(&big), big);
    }
}
