# perfect-negotiation

Demonstrates the **Perfect Negotiation** pattern at the application level using the rtci sans-I/O API.

## What is Perfect Negotiation?

Perfect Negotiation is a design pattern that allows both peers to use **identical connection setup code**, eliminating
the traditional offerer/answerer asymmetry. Key benefits:

- 🔄 **Bidirectional calling** - Either peer can initiate connection/renegotiation
- 🤝 **Symmetric code** - Same logic runs on both peers
- ⚡ **Collision handling** - Automatically resolves simultaneous offers
- 🎯 **Application-level** - Implemented using spec-compliant RTC primitives

## Architecture

This example demonstrates that Perfect Negotiation is an **application-level pattern**, not a library feature. It uses
only the spec-compliant primitives provided by rtci:

- `RTCSdpType::Rollback` - Recover from offer collisions
- `signaling_state()` - Detect collisions
- `RTCPeerConnectionEvent::OnNegotiationNeededEvent` - Handle renegotiation
- Standard offer/answer methods

### PerfectNegotiationHandler

The `PerfectNegotiationHandler` struct wraps `RTCPeerConnection` to implement collision detection and resolution:

```rust
struct PerfectNegotiationHandler {
    pc: RTCPeerConnection,
    polite: bool,                       // Role: yields on collision
    is_making_offer: bool,              // Track ongoing offer
    ignore_offer: bool,                 // Collision resolution flag
    signaling_state: RTCSignalingState, // Tracked from OnSignalingStateChangeEvent
}
```

**Key methods:**

- `handle_remote_description_with_response()` - Collision detection and rollback; returns the answer to send, if any
- `handle_remote_candidate()` - ICE candidate handling (ignored while an offer is ignored)
- `update_signaling_state()` - Follows `OnSignalingStateChangeEvent`

The offer itself is made in `run_peer()` when `OnNegotiationNeededEvent` arrives (or "Renegotiate" is clicked), only
from the `Stable` state.

### Collision Resolution

When both peers send offers simultaneously:

1. **Polite peer**: Rolls back local offer, accepts remote offer, sends answer
2. **Impolite peer**: Ignores remote offer, waits for remote peer to accept its offer

```rust
// Collision detection: both peers sent offer simultaneously
let offer_collision = description.sdp_type == RTCSdpType::Offer
    && (self.is_making_offer || self.signaling_state != RTCSignalingState::Stable);

// Ignore offer if we're impolite and there's a collision
self.ignore_offer = !self.polite && offer_collision;

if self.ignore_offer {
    return Ok(None);
}

// If polite and collision, rollback our offer
if self.polite && offer_collision {
    // Create rollback description (empty SDP per WebRTC spec)
    let mut rollback = RTCSessionDescription::default();
    rollback.sdp_type = RTCSdpType::Rollback;
    rollback.sdp = String::new(); // Spec: SDP omitted or empty for rollback

    self.pc.set_local_description(Instant::now(), rollback)?;

    // Update our signaling state after rollback
    self.signaling_state = RTCSignalingState::Stable;
}

// Set the remote description
self.pc
    .set_remote_description(Instant::now(), description.clone())?;
```

## How to Run

### 1. Start the Example

```bash
cargo run --example perfect-negotiation
```

Output:

```
Open
- http://localhost:8080/polite
- http://localhost:8080/impolite
 in two browser tabs
Click 'Connect' in EITHER browser to create data channel and start connection
  - Try clicking in BOTH browsers quickly to test collision handling!
After connection, click 'Renegotiate' to test renegotiation collision handling
Press ctrl-c to stop
```

### 2. Open Two Browser Tabs

- **Tab 1**: http://localhost:8080/polite (Polite peer - yields on collision)
- **Tab 2**: http://localhost:8080/impolite (Impolite peer - stays on collision)

### 3. Test Perfect Negotiation

**Basic Connection:**

1. Click "Connect" in **either** tab (demonstrates bidirectionality)
2. Observe automatic negotiation in both tabs
3. Both peers establish connection using identical code

**Collision Testing:**

1. After connection, click "Renegotiate" in **both tabs simultaneously**
2. Observe collision detection messages
3. Polite peer automatically yields and accepts impolite peer's offer
4. Connection continues without interruption

**Data Channel:**

1. Once connected, type messages in either tab
2. Messages are exchanged bidirectionally
3. Both peers use the same data channel code

## Code Highlights

### Symmetric Peer Code

The `run_peer()` function demonstrates the key innovation - **identical code for both peers**:

```rust
async fn run_peer(
    polite: bool,
    mut ws: WebSocketStream<TcpStream>,
    mut peer_rx: tokio::sync::mpsc::Receiver<String>,
    peer_tx: tokio::sync::mpsc::Sender<String>,
) -> Result<()> {
    // Create peer connection (same for both)
    let pc = RTCPeerConnectionBuilder::new()
        .with_configuration(config)
        .with_setting_engine(setting_engine)
        .build(Instant::now())?;

    // Wrap in Perfect Negotiation handler
    let mut negotiation = PerfectNegotiationHandler::new(pc, polite);

    // Event loop - IDENTICAL for both peers (abridged)
    loop {
        tokio::select! {
            _ = tokio::time::sleep(sleep_duration) => {
                negotiation.peer_connection().handle_timeout(Instant::now()).ok();
                while let Some(event) = negotiation.peer_connection().poll_event() {
                    match event {
                        RTCPeerConnectionEvent::OnNegotiationNeededEvent => pending_negotiation = true,
                        RTCPeerConnectionEvent::OnSignalingStateChangeEvent(state) => {
                            negotiation.update_signaling_state(state)
                        }
                        // ... ICE candidates, connection state, data channels
                        _ => {}
                    }
                }
                // pending_negotiation: create and send an offer if Stable
                // poll_write: send datagrams; poll_read: data channel messages
            }
            Some(peer_msg) = peer_rx.recv() => {
                // SignalingMessage::Description: the same handler on both peers
                let response = negotiation.handle_remote_description_with_response(description, local_addr)?;
                if let Some(answer) = response {
                    // send the answer to the other peer
                }
            }
            // ... browser WebSocket messages ("connect", "renegotiate", chat)
        }
    }
}
```

### Application-Level Implementation

This example proves that Perfect Negotiation **does not require library support**:

✅ **Uses only spec-compliant primitives:**

- No custom library APIs
- No convenience methods
- Just standard WebRTC operations

✅ **Flexible and customizable:**

- Applications control politeness assignment
- Can customize collision resolution
- Integrates with any signaling mechanism

✅ **Keeps library focused:**

- Library provides WebRTC spec compliance
- Applications implement design patterns
- Clear separation of concerns

## Comparison with Traditional Examples

| Aspect             | Traditional Approach             | Perfect Negotiation   |
|--------------------|----------------------------------|-----------------------|
| Code symmetry      | Asymmetric (offerer vs answerer) | Symmetric (identical) |
| Initiation         | Fixed roles                      | Either peer           |
| Renegotiation      | Often asymmetric                 | Fully bidirectional   |
| Collision handling | Manual or avoided                | Automatic             |
| Code reuse         | Separate paths                   | Single codebase       |

## Expected Output

### Polite Peer Log:

```
[POLITE] Starting peer
[POLITE] UDP socket bound to 127.0.0.1:54321
[POLITE] Received 'connect' command - creating data channel and initiating connection
[POLITE] Created data channel 'data-polite'
[POLITE] Negotiation needed
[POLITE] Sending Offer
[POLITE] Received remote Offer description
[POLITE] Collision detected, rolling back local offer
[POLITE] Creating answer
[POLITE] Sending Answer
[POLITE] ✓ Peer connection connected!
[POLITE] Data channel 'data-polite-0' opened
```

### Impolite Peer Log:

```
[IMPOLITE] Starting peer
[IMPOLITE] UDP socket bound to 127.0.0.1:54322
[IMPOLITE] Created data channel 'data-impolite'
[IMPOLITE] Received remote Offer description
[IMPOLITE] Ignoring remote offer due to collision (impolite)
[IMPOLITE] Received remote Answer description
[IMPOLITE] ✓ Peer connection connected!
[IMPOLITE] Data channel 'data-impolite-0' opened
```

## Key Takeaways

1. **Perfect Negotiation is an application pattern**, not a library feature
2. **rtci provides all necessary primitives** (rollback, state machine, events)
3. **Application-level implementation offers maximum flexibility**
4. **Symmetric code dramatically simplifies bidirectional applications**
5. **Collision handling is straightforward** with polite/impolite roles

## References

- [MDN: Perfect Negotiation](https://developer.mozilla.org/en-US/docs/Web/API/WebRTC_API/Perfect_negotiation)
- [W3C WebRTC Spec: Perfect Negotiation Example](https://www.w3.org/TR/webrtc/#perfect-negotiation-example)
- [Perfect Negotiation analysis (webrtc-rs blog, upstream)](https://webrtc.rs/blog/perfect-negotiation-analysis.html)
