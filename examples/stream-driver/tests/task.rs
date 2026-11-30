//! Two drivers run as tasks (`task::task`), driven only through their handles and event
//! channels, negotiating with `negotiation::PerfectNegotiation` while both offer at once
//! (glare): the polite side rolls back and answers, both data channels open. On `MockRuntime`:
//! virtual time, the in-memory network.

use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci_stream_driver::negotiation::PerfectNegotiation;
use rtci_stream_driver::peer::{PeerDriver, PeerDriverConfig};
use rtci_stream_driver::runtime::{self, MockRuntime, Runtime};
use rtci_stream_driver::task::{PeerEvents, PeerHandle, PeerTaskEvent, task};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

struct Side {
    handle: PeerHandle,
    events: PeerEvents,
    negotiation: Arc<Mutex<PerfectNegotiation>>,
    open: usize,
}

fn side(runtime: &Arc<dyn Runtime>, ip: IpAddr, polite: bool, label: &str) -> Result<Side> {
    let mut pc = RTCPeerConnectionBuilder::new()
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_tcp_candidate_gathering(false)
                .build(),
        )
        .build(runtime.now())?;
    pc.create_data_channel(label, None)?;
    let driver = PeerDriver::with_runtime(runtime.clone(), pc, PeerDriverConfig::on(vec![ip]));
    let (loop_, handle, events) = task(driver);
    // Detached: the loop runs until its handle shuts it down.
    let _join = loop_.spawn();
    Ok(Side {
        handle,
        events,
        negotiation: Arc::new(Mutex::new(PerfectNegotiation::new(polite))),
        open: 0,
    })
}

/// Hands `description` to `to`'s negotiation; what it answers.
async fn deliver(
    to: &Side,
    description: RTCSessionDescription,
) -> Result<Option<RTCSessionDescription>> {
    let negotiation = to.negotiation.clone();
    Ok(to
        .handle
        .call(move |d| {
            let now = d.runtime().now();
            negotiation
                .lock()
                .unwrap()
                .on_remote_description(d.pc_mut(), now, description)
        })
        .await??)
}

#[test]
fn two_tasks_negotiate_through_glare_with_perfect_negotiation_and_open_both_channels() -> Result<()>
{
    let mock = MockRuntime::new();
    let runtime: Arc<dyn Runtime> = Arc::new(mock.clone());
    let mut sides = [
        side(&runtime, A, true, "from-a")?,
        side(&runtime, B, false, "from-b")?,
    ];
    mock.run(async {
        for _ in 0..3_000 {
            // Everything both sides reported, then the offers of both (so that they cross).
            let mut offers: Vec<(usize, RTCSessionDescription)> = Vec::new();
            for i in 0..2 {
                while let Some(event) = sides[i].events.try_recv() {
                    let PeerTaskEvent::Connection(event) = event else {
                        continue;
                    };
                    match *event {
                        RTCPeerConnectionEvent::OnNegotiationNeededEvent => {
                            let negotiation = sides[i].negotiation.clone();
                            let offer = sides[i]
                                .handle
                                .call(move |d| {
                                    let now = d.runtime().now();
                                    negotiation
                                        .lock()
                                        .unwrap()
                                        .on_negotiation_needed(d.pc_mut(), now)
                                })
                                .await??;
                            offers.extend(offer.map(|o| (i, o)));
                        }
                        RTCPeerConnectionEvent::OnIceCandidateEvent(event) => {
                            let Some(candidate) = event.candidate else {
                                continue;
                            };
                            let init = candidate.to_json()?;
                            let other = &sides[1 - i];
                            let negotiation = other.negotiation.clone();
                            other
                                .handle
                                .call(move |d| {
                                    negotiation
                                        .lock()
                                        .unwrap()
                                        .on_remote_candidate(d.pc_mut(), init)
                                })
                                .await??;
                        }
                        RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(_)) => {
                            sides[i].open += 1;
                        }
                        _ => {}
                    }
                }
            }
            for (from, offer) in offers {
                if let Some(answer) = deliver(&sides[1 - from], offer).await? {
                    deliver(&sides[from], answer).await?;
                }
            }
            if sides.iter().all(|s| s.open >= 2) {
                break;
            }
            runtime::sleep(runtime.as_ref(), Duration::from_millis(10)).await;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;
    assert!(
        sides.iter().all(|s| s.open >= 2),
        "both channels open on both sides: {} {}",
        sides[0].open,
        sides[1].open
    );
    let collisions: Vec<u64> = sides
        .iter()
        .map(|s| s.negotiation.lock().unwrap().collisions())
        .collect();
    assert!(
        collisions.iter().all(|c| *c >= 1),
        "the offers crossed: {collisions:?}"
    );

    // The handle ends the loop in order; the events say so, and later calls fail.
    let ended = mock.run(async {
        sides[0].handle.shutdown(Duration::from_millis(100)).await?;
        let mut ended = false;
        while let Some(event) = sides[0].events.recv().await {
            ended |= matches!(event, PeerTaskEvent::Ended);
        }
        Ok::<_, Box<dyn std::error::Error>>(ended)
    })?;
    assert!(ended);
    assert!(mock.run(sides[0].handle.call(|_| ())).is_err());
    Ok(())
}
