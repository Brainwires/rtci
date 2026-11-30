# data-channels-flow-control

This example demonstrates how to pace a data channel's sender with its buffered amount:

* `RTCDataChannel::set_buffered_amount_low_threshold(&mut self, threshold: u32)` and
  `buffered_amount_low_threshold(&self) -> u32` (0 on a new channel)
* `RTCDataChannel::set_buffered_amount_high_threshold(&mut self, threshold: u32)` and
  `buffered_amount_high_threshold(&self) -> u32` (`u32::MAX`, effectively off, on a new channel)
* `RTCDataChannel::buffered_amount(&self) -> u64`
* the events `RTCDataChannelEvent::OnBufferedAmountLow(channel_id)`, when the buffered amount falls from above the
  low threshold to at or below it, and `RTCDataChannelEvent::OnBufferedAmountHigh(channel_id)`, when it rises from
  below the high threshold to at or above it; both arrive through `RTCPeerConnection::poll_event` as
  `RTCPeerConnectionEvent::OnDataChannel(..)`

The low threshold and its event are those of the JavaScript WebRTC API (`bufferedAmountLowThreshold`,
`bufferedamountlow`); the high threshold has no JavaScript counterpart.
See <https://developer.mozilla.org/en-US/docs/Web/API/RTCDataChannel> for more details.

The requester opens an unordered channel without retransmissions (`ordered: false`, `max_retransmits: Some(0)`), sets
the low threshold to 512 KiB and the high one to 1 MiB, and sends 1024-byte messages on every turn of its event loop
while it may: it stops on `OnBufferedAmountHigh` and starts again on `OnBufferedAmountLow`. The responder counts what
it receives and prints the throughput once a second.

## When do we need it?

`send` or `send_text` is called on an `RTCDataChannel` to send data to the connected peer.
The call returns immediately, but that does not mean the data was sent onto the wire: it is
queued in a buffer, and leaves through `poll_write` as SCTP's congestion and flow control allow.

When you have a large amount of data to send, it is an application's responsibility to
control the buffered amount in order not to indefinitely grow the buffer size to eventually
exhaust the memory.

The rate you wish to send data might be much higher than the rate the data channel can
actually send to the peer over the Internet. The above properties/methods help your
application to pace the amount of data to be pushed into the data channel.

## How to run the example code

The demo code implements two endpoints (requester and responder) in it.

```plain
                        signaling messages
           +----------------------------------------+
           |                                        |
           v                                        v
   +---------------+                        +---------------+
   |               |          data          |               |
   |   requester   |----------------------->|   responder   |
   |:PeerConnection|                        |:PeerConnection|
   +---------------+                        +---------------+
```

First requester and responder will exchange signaling message to establish a peer-to-peer
connection, and data channel (label: "data").

Once the data channel is successfully opened, requester will start sending a series of
1024-byte packets to responder, until you kill the process by Ctrl+С.

Here's how to run the code:

```shell
$ cargo run --release --example data-channels-flow-control
    Finished `release` profile [optimized] target(s) in 0.11s
     Running `target/release/examples/data-channels-flow-control`
Press Ctrl-C to stop
Responder listening on 127.0.0.1:64124
Requester listening on 127.0.0.1:57338
Responder: Data channel opened
Requester: Data channel opened
Throughput is about 116.599 Mbps
Throughput is about 233.999 Mbps
Throughput is about 232.550 Mbps
Throughput is about 231.028 Mbps
Throughput is about 229.491 Mbps
Throughput is about 227.874 Mbps
Throughput is about 226.476 Mbps
Throughput is about 224.842 Mbps
Throughput is about 223.859 Mbps
Throughput is about 222.279 Mbps
...
```
