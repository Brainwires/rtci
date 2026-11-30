//! The mock network's impairments (`LinkConfig::jitter`, `reorder`, `rate_bps`, `queue`): what
//! `parolnet-simnet` modelled for ParolNet's call scenarios, now on `MockRuntime` for every
//! driver user; and two `PeerDriver`s connecting over an impaired path in virtual time.

mod common;

use common::{Peer, Result, connect_and_exchange};
use rtci_stream_driver::runtime::mock::{Fate, LinkConfig};
use rtci_stream_driver::runtime::{self, MockRuntime, Runtime};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const A: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
const B: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

/// Sends `count` datagrams of `size` bytes from A to B at one instant (the first byte of each
/// is its index), then waits a virtual second; what B received, in order, with the instant.
fn burst(runtime: &MockRuntime, count: u8, size: usize) -> Vec<(u8, Instant)> {
    let sender = runtime.bind_udp(SocketAddr::new(A, 0)).expect("A's socket");
    let receiver = runtime
        .bind_udp(SocketAddr::new(B, 5000))
        .expect("B's socket");
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let clock = runtime.clone();
    let _reader = runtime.spawn(Box::pin(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((n, _)) = receiver.recv_from(&mut buf).await {
            if n > 0 {
                sink.lock().unwrap().push((buf[0], clock.now()));
            }
        }
    }));
    let to = SocketAddr::new(B, 5000);
    let clock: Arc<dyn Runtime> = Arc::new(runtime.clone());
    runtime.run(async move {
        for i in 0..count {
            let mut data = vec![0u8; size];
            data[0] = i;
            let _ = sender.send_to(&data, to).await;
        }
        runtime::sleep(clock.as_ref(), Duration::from_secs(1)).await;
    });
    received.lock().unwrap().clone()
}

/// A rate-limited link carries each datagram in its size at the rate, after those before it,
/// and drops at the tail what would wait longer than its queue.
#[test]
fn a_rate_limited_link_paces_datagrams_and_drops_the_tail_of_a_full_queue() {
    let runtime = MockRuntime::new();
    let start = runtime.now();
    // 100 bytes at 80 kbit/s: 10 ms each. A 100 ms queue takes the ones that start within it.
    runtime.net().set_link(
        A,
        B,
        LinkConfig {
            delay: Duration::from_millis(20),
            rate_bps: Some(80_000),
            queue: Duration::from_millis(100),
            ..Default::default()
        },
    );
    let received = burst(&runtime, 20, 100);
    let log = runtime.net().log();
    let delivered = log
        .iter()
        .filter(|d| matches!(d.fate, Fate::Delivered(_)))
        .count();
    let dropped = log.iter().filter(|d| d.fate == Fate::QueueFull).count();
    assert_eq!((delivered, dropped), (11, 9), "{log:?}");
    assert_eq!(received.len(), 11);
    // The first leaves after 10 ms and takes 20; the eleventh after 110 ms.
    assert_eq!(received[0].1 - start, Duration::from_millis(30));
    assert_eq!(received[10].1 - start, Duration::from_millis(130));
    let order: Vec<u8> = received.iter().map(|r| r.0).collect();
    assert_eq!(order, (0..11).collect::<Vec<u8>>());
}

/// Jitter without reordering delays datagrams but never lets one overtake an earlier one;
/// with reordering each is delayed on its own.
#[test]
fn jitter_keeps_the_order_unless_the_link_reorders() {
    let jittery = |reorder| LinkConfig {
        delay: Duration::from_millis(10),
        jitter: Duration::from_millis(50),
        reorder,
        ..Default::default()
    };
    let runtime = MockRuntime::with_seed(7);
    runtime.net().set_link(A, B, jittery(false));
    let start = runtime.now();
    let in_order = burst(&runtime, 50, 64);
    assert_eq!(in_order.len(), 50);
    let order: Vec<u8> = in_order.iter().map(|r| r.0).collect();
    assert_eq!(order, (0..50).collect::<Vec<u8>>());
    let latest = in_order.iter().map(|r| r.1 - start).max().unwrap();
    assert!(latest > Duration::from_millis(10) && latest <= Duration::from_millis(60));

    let runtime = MockRuntime::with_seed(7);
    runtime.net().set_link(A, B, jittery(true));
    let reordered = burst(&runtime, 50, 64);
    assert_eq!(reordered.len(), 50);
    let order: Vec<u8> = reordered.iter().map(|r| r.0).collect();
    assert_ne!(order, (0..50).collect::<Vec<u8>>(), "some overtook others");
}

/// Two drivers connect and carry a data channel message each way over a path with loss,
/// jitter with reordering and a rate limit, in virtual time.
#[test]
fn two_drivers_connect_over_an_impaired_path_in_virtual_time() -> Result<()> {
    let runtime = MockRuntime::with_seed(3);
    runtime.net().set_links(
        A,
        B,
        LinkConfig {
            delay: Duration::from_millis(30),
            loss: 0.02,
            jitter: Duration::from_millis(40),
            reorder: true,
            rate_bps: Some(1_000_000),
            ..Default::default()
        },
    );
    let shared: Arc<dyn Runtime> = Arc::new(runtime.clone());
    let mut a = Peer::new(shared.clone(), A)?;
    let mut b = Peer::new(shared, B)?;
    runtime.run(connect_and_exchange(
        &mut a,
        &mut b,
        Duration::from_millis(10),
        20_000,
    ))?;
    assert!(a.connected() && b.connected());
    Ok(())
}
