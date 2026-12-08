use crate::data_channel::RTCDataChannelId;
use crate::data_channel::closed::{MAX_KEPT_CLOSED_DATA_CHANNELS, RTCClosedDataChannel};
use crate::data_channel::internal::RTCDataChannelInternal;
use crate::peer_connection::rtc_error::RTCError;
use crate::peer_connection::transport::dtls::role::RTCDtlsRole;
use crate::peer_connection::transport::sctp::SCTP_MAX_CHANNELS;
use sctp::StreamId;
use shared::error::{Error, Result};
use std::collections::BTreeMap;

/// Every data channel on a peer connection, indexed by both of its identifiers.
///
/// A channel has two: the [`RTCDataChannelId`] handle the application uses to address it, and
/// the SCTP [`StreamId`] it occupies on the wire. They are deliberately different things.
///
/// The handle is allocated when the channel is created and never changes. The stream id cannot
/// be, because RFC 8832 §6 makes its parity depend on the DTLS role — even for the client, odd
/// for the server — and that role is not known until a remote description has been applied. An
/// in-band channel therefore has no stream id between `create_data_channel` and the SCTP
/// connected procedure, which is exactly the window in which an application wants to hold a
/// reference to it. Keying the collection by the handle is what lets it do so.
///
/// The reverse index exists because the two directions arrive differently: the application and
/// every event name a channel by handle, while SCTP hands us a stream id.
#[derive(Default)]
pub(crate) struct DataChannelRegistry {
    /// Each channel behind a pointer: a B-tree node holds room for eleven channels (about
    /// 300 bytes each) however few there are, and most connections have one or two.
    channels: BTreeMap<RTCDataChannelId, Box<RTCDataChannelInternal>>,

    /// Wire stream id -> handle, for every channel that has been assigned one. Doubles as the
    /// authoritative "which stream ids are taken" set consulted when assigning new ones: it is
    /// fed by all three channel origins (locally deferred, out-of-band, and accepted from the
    /// peer), so a generated id cannot collide with one the peer opened first.
    by_stream: BTreeMap<StreamId, RTCDataChannelId>,

    /// Monotonic handle counter. Never decremented, never reused.
    next_handle: RTCDataChannelId,

    /// The `RTCError` of each channel's `OnError`, newest last, for the application to read
    /// once the event has come (W3C `RTCErrorEvent.error`); kept after the channel closed, at
    /// most [`MAX_KEPT_CHANNEL_ERRORS`].
    errors: std::collections::VecDeque<(RTCDataChannelId, RTCError)>,

    /// The SCTP cause code of the association's failure, once it was aborted with one.
    pub(crate) sctp_failure_cause: Option<u16>,

    /// The final attributes of the channels removed (closed), newest last, at most
    /// [`MAX_KEPT_CLOSED_DATA_CHANNELS`].
    closed: std::collections::VecDeque<RTCClosedDataChannel>,
}

/// How many data channel errors [`DataChannelRegistry`] keeps.
pub(crate) const MAX_KEPT_CHANNEL_ERRORS: usize = 64;

impl DataChannelRegistry {
    pub(crate) fn new() -> Self {
        Self {
            channels: BTreeMap::new(),
            by_stream: BTreeMap::new(),
            next_handle: 0,
            errors: std::collections::VecDeque::new(),
            sctp_failure_cause: None,
            closed: std::collections::VecDeque::new(),
        }
    }

    /// Records the error channel `id` fails with, the oldest record going past
    /// [`MAX_KEPT_CHANNEL_ERRORS`].
    pub(crate) fn record_error(&mut self, id: RTCDataChannelId, error: RTCError) {
        self.errors.retain(|(channel, _)| *channel != id);
        if self.errors.len() == MAX_KEPT_CHANNEL_ERRORS {
            self.errors.pop_front();
        }
        self.errors.push_back((id, error));
    }

    /// The final attributes of channel `id`, once it was removed and while the record is kept.
    pub(crate) fn closed(&self, id: RTCDataChannelId) -> Option<&RTCClosedDataChannel> {
        self.closed.iter().find(|channel| channel.id() == id)
    }

    fn keep_closed(&mut self, channel: &RTCDataChannelInternal) {
        if self.closed.len() == MAX_KEPT_CLOSED_DATA_CHANNELS {
            self.closed.pop_front();
        }
        self.closed.push_back(RTCClosedDataChannel::of(channel));
    }

    /// The error channel `id` failed with, if it did and the record is still kept.
    pub(crate) fn error(&self, id: RTCDataChannelId) -> Option<&RTCError> {
        self.errors
            .iter()
            .find(|(channel, _)| *channel == id)
            .map(|(_, error)| error)
    }

    /// Registers `data_channel`, assigning it a fresh handle and indexing its stream id if it
    /// already has one.
    ///
    /// Handles are issued monotonically and never reused, so a handle an application is still
    /// holding can never come to name a different channel after the original closed. (The
    /// stream id it occupied does become available again, as before.) `usize` is what makes
    /// this affordable: exhausting the handle space is not a practical concern, so unlike
    /// stream-id allocation this cannot fail.
    ///
    /// Issuing handles in increasing order also means ascending handle order *is* creation
    /// order, which [`Self::pending_stream_id_handles`] relies on.
    pub(crate) fn insert(&mut self, mut data_channel: RTCDataChannelInternal) -> RTCDataChannelId {
        let handle = self.next_handle;
        self.next_handle += 1;

        // The channel carries its own handle: `pending_stream_id_handles` and the close path
        // both read it back off the value rather than the key.
        data_channel.id = handle;
        if let Some(stream_id) = data_channel.stream_id {
            self.by_stream.insert(stream_id, handle);
        }
        self.channels.insert(handle, Box::new(data_channel));

        handle
    }

    pub(crate) fn get(&self, handle: &RTCDataChannelId) -> Option<&RTCDataChannelInternal> {
        self.channels.get(handle).map(|channel| &**channel)
    }

    pub(crate) fn get_mut(
        &mut self,
        handle: &RTCDataChannelId,
    ) -> Option<&mut RTCDataChannelInternal> {
        self.channels.get_mut(handle).map(|channel| &mut **channel)
    }

    pub(crate) fn contains(&self, handle: &RTCDataChannelId) -> bool {
        self.channels.contains_key(handle)
    }

    /// The handle of the channel occupying `stream_id`, if any.
    pub(crate) fn handle_of_stream(&self, stream_id: &StreamId) -> Option<RTCDataChannelId> {
        self.by_stream.get(stream_id).copied()
    }

    pub(crate) fn get_by_stream(&self, stream_id: &StreamId) -> Option<&RTCDataChannelInternal> {
        self.channels
            .get(self.by_stream.get(stream_id)?)
            .map(|channel| &**channel)
    }

    pub(crate) fn get_by_stream_mut(
        &mut self,
        stream_id: &StreamId,
    ) -> Option<&mut RTCDataChannelInternal> {
        let handle = *self.by_stream.get(stream_id)?;
        self.channels.get_mut(&handle).map(|channel| &mut **channel)
    }

    /// Removes the channel occupying `stream_id`, freeing that id for reuse.
    pub(crate) fn remove_by_stream(
        &mut self,
        stream_id: &StreamId,
    ) -> Option<RTCDataChannelInternal> {
        let handle = self.by_stream.remove(stream_id)?;
        let channel = *self.channels.remove(&handle)?;
        self.keep_closed(&channel);
        Some(channel)
    }

    /// Removes channel `handle`, freeing its stream id if it has one.
    pub(crate) fn remove(&mut self, handle: &RTCDataChannelId) -> Option<RTCDataChannelInternal> {
        let channel = *self.channels.remove(handle)?;
        if let Some(stream_id) = channel.stream_id
            && self.by_stream.get(&stream_id) == Some(handle)
        {
            self.by_stream.remove(&stream_id);
        }
        self.keep_closed(&channel);
        Some(channel)
    }

    /// Whether `stream_id` is already claimed, by a channel of any origin.
    pub(crate) fn stream_id_in_use(&self, stream_id: &StreamId) -> bool {
        self.by_stream.contains_key(stream_id)
    }

    /// Handles of channels still awaiting a stream id, in creation order.
    ///
    /// Ascending handle order is creation order, because handles are issued monotonically.
    /// `channels` is a `BTreeMap` keyed by handle, so this is already that order (it was a
    /// `HashMap`, whose order would hand out different stream ids in two runs of the same
    /// program); the sort keeps it so whatever the map.
    pub(crate) fn pending_stream_id_handles(&self) -> Vec<RTCDataChannelId> {
        let mut handles: Vec<_> = self
            .channels
            .values()
            .filter(|dc| dc.stream_id.is_none())
            .map(|dc| dc.id)
            .collect();
        handles.sort_unstable();
        handles
    }

    /// Assigns SCTP stream identifiers to every channel still awaiting one.
    ///
    /// This is the W3C "RTCSctpTransport connected procedure" step that RFC 8832 §6 governs:
    ///
    /// > The peer that initiates opening a data channel selects a stream identifier for which
    /// > the corresponding incoming and outgoing streams are unused. If the side is acting as
    /// > the DTLS client, it MUST choose an even stream identifier; if the side is acting as
    /// > the DTLS server, it MUST choose an odd one.
    ///
    /// `role` must already be resolved. An unresolved role is a caller bug, and returning an
    /// error rather than defaulting is the entire point: silently treating
    /// [`RTCDtlsRole::Auto`] as server parity — which is what the previous
    /// `generate_data_channel_id` did, at channel-creation time when the role could not yet be
    /// known — gave every channel an odd id regardless of role. The endpoint that later
    /// resolved to DTLS client was then holding ids it was not allowed to use, and which the
    /// peer acting as server was handing out at the same time
    /// (<https://github.com/webrtc-rs/rtc/issues/199>).
    ///
    /// `max_channels` is the association's negotiated stream limit, bounding the id space;
    /// `None` before the association reports one. Channels are served in creation order, so
    /// the assignment is deterministic across runs.
    ///
    /// Lives here, on the type that owns the id space, because both callers need it: the SCTP
    /// connected procedure in `DataChannelHandler`, which sees only the registry, and
    /// `RTCPeerConnection::create_data_channel` when an association already exists.
    pub(crate) fn assign_stream_ids(
        &mut self,
        role: RTCDtlsRole,
        max_channels: Option<StreamId>,
    ) -> Result<()> {
        let mut next: StreamId = match role {
            RTCDtlsRole::Client => 0,
            RTCDtlsRole::Server => 1,
            // Never guess a parity.
            _ => return Err(Error::ErrDataChannelStreamIdNotAssigned),
        };

        // The negotiated stream count bounds stream ids, but only once it is known: a channel
        // may be created before the association exists, and until it connects there is nothing
        // to bound against. This matches W3C §6.1.1.3, which applies the limit at the connected
        // procedure rather than at creation.
        let max = max_channels.unwrap_or(SCTP_MAX_CHANNELS);

        for handle in self.pending_stream_id_handles() {
            // Skip ids already claimed — by an out-of-band channel the application pinned, or
            // by one the peer opened first. Carrying the cursor across iterations rather than
            // restarting the scan keeps this a single pass.
            // Ids run from 0 to `max - 1` (W3C 6.1.1.3: an id "equal to or greater than"
            // [[MaxChannels]] is unusable); 65535 is never one (`SCTP_MAX_CHANNELS`).
            // (Saturating: with every id of this side's parity in use the cursor would pass
            // 65534 and overflow.)
            while next < max && self.stream_id_in_use(&next) {
                next = next.saturating_add(2);
            }
            if next >= max {
                return Err(Error::ErrMaxDataChannelID);
            }
            self.assign_stream_id(handle, next);
            next = next.saturating_add(2);
        }

        Ok(())
    }

    /// Binds `handle` to `stream_id`. No-op if the handle is unknown.
    pub(crate) fn assign_stream_id(&mut self, handle: RTCDataChannelId, stream_id: StreamId) {
        if let Some(data_channel) = self.channels.get_mut(&handle) {
            data_channel.stream_id = Some(stream_id);
            self.by_stream.insert(stream_id, handle);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.channels.len()
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &RTCDataChannelInternal> {
        self.channels.values().map(|channel| &**channel)
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut RTCDataChannelInternal> {
        self.channels.values_mut().map(|channel| &mut **channel)
    }

    /// Removes every channel, in handle order, freeing all stream ids.
    pub(crate) fn drain(&mut self) -> Vec<RTCDataChannelInternal> {
        self.by_stream.clear();
        let mut channels: Vec<_> = std::mem::take(&mut self.channels)
            .into_values()
            .map(|channel| *channel)
            .collect();
        channels.sort_by_key(|channel| channel.id);
        channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A B-tree node holds room for eleven values however few there are: the channels are held
    /// behind a pointer, so the one or two channels of most connections take a small node (it
    /// was about 3.4 KB with the channels inline).
    #[test]
    fn the_channels_are_held_behind_a_pointer() {
        fn value_size<K, V>(_: &BTreeMap<K, V>) -> usize {
            std::mem::size_of::<V>()
        }
        let registry = DataChannelRegistry::default();
        assert_eq!(value_size(&registry.channels), std::mem::size_of::<usize>());
    }
}
