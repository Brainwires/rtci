//! The SFU's one UDP port on an `rtci-stream-driver` [`Runtime`]: tokio in the binary, the
//! virtual clock and in-memory network of `MockRuntime` in the tests. The [`Sfu`] is shared
//! behind a mutex with the HTTP side; the lock is never held across an await.

use std::io;
use std::io::IoSliceMut;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use rtci_stream_driver::runtime::{self, AsyncUdpSocket, RecvMeta, Runtime};

use crate::sfu::Sfu;

/// Drives an [`Sfu`] over one UDP socket.
#[derive(Debug)]
pub struct SfuDriver {
    runtime: Arc<dyn Runtime>,
    socket: Arc<dyn AsyncUdpSocket>,
    sfu: Arc<Mutex<Sfu>>,
    buf: Vec<u8>,
}

fn lock(sfu: &Mutex<Sfu>) -> MutexGuard<'_, Sfu> {
    sfu.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Waits for what the socket received next.
async fn recv(socket: &dyn AsyncUdpSocket, buf: &mut [u8]) -> io::Result<RecvMeta> {
    std::future::poll_fn(|cx| try_recv(socket, cx, buf)).await
}

fn try_recv(
    socket: &dyn AsyncUdpSocket,
    cx: &mut Context<'_>,
    buf: &mut [u8],
) -> Poll<io::Result<RecvMeta>> {
    let mut meta = [RecvMeta::default()];
    let mut bufs = [IoSliceMut::new(buf)];
    socket
        .poll_recv(cx, &mut bufs, &mut meta)
        .map_ok(|_| meta[0])
}

/// Hands the SFU each datagram of a receive (several when the socket coalesced them, GRO).
fn dispatch(sfu: &mut Sfu, now: Instant, meta: RecvMeta, buf: &[u8]) {
    let data = &buf[..meta.len.min(buf.len())];
    let stride = if meta.stride == 0 {
        data.len()
    } else {
        meta.stride
    };
    for datagram in data.chunks(stride.max(1)) {
        sfu.handle_datagram(now, meta.addr, datagram);
    }
}

impl SfuDriver {
    /// A driver of `sfu` on `socket` (bound to the SFU's shared address), on `runtime`'s clock.
    pub fn new(
        runtime: Arc<dyn Runtime>,
        socket: Arc<dyn AsyncUdpSocket>,
        sfu: Arc<Mutex<Sfu>>,
    ) -> Self {
        Self {
            runtime,
            socket,
            sfu,
            buf: vec![0; 65536],
        }
    }

    /// The SFU.
    pub fn sfu(&self) -> &Arc<Mutex<Sfu>> {
        &self.sfu
    }

    /// Sends what the SFU has to send.
    ///
    /// # Errors
    ///
    /// None so far: a failed send is logged and dropped, as the network would.
    pub async fn flush(&mut self) -> io::Result<()> {
        let out: Vec<_> = {
            let mut sfu = lock(&self.sfu);
            std::iter::from_fn(|| sfu.poll_transmit()).collect()
        };
        for (to, data) in out {
            if let Err(e) = self.socket.send_to(&data, to).await {
                log::debug!("send to {to}: {e}");
            }
        }
        Ok(())
    }

    /// One step: sends what the SFU has to send, waits for a datagram (at most `wait`, or until
    /// the SFU's next timer), hands it and every datagram already queued behind it to the SFU,
    /// runs the SFU's timers and sends again.
    ///
    /// # Errors
    ///
    /// A socket error.
    pub async fn step(&mut self, wait: Duration) -> io::Result<()> {
        {
            let now = self.runtime.now();
            lock(&self.sfu).handle_timeout(now);
        }
        self.flush().await?;
        let deadline = {
            let limit = self.runtime.now() + wait;
            lock(&self.sfu)
                .poll_timeout()
                .map_or(limit, |t| t.min(limit))
        };
        let received =
            runtime::timeout_at(&*self.runtime, deadline, recv(&*self.socket, &mut self.buf)).await;
        if let Ok(received) = received {
            let meta = received?;
            let now = self.runtime.now();
            let mut sfu = lock(&self.sfu);
            dispatch(&mut sfu, now, meta, &self.buf);
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                match try_recv(&*self.socket, &mut cx, &mut self.buf) {
                    Poll::Ready(Ok(meta)) => dispatch(&mut sfu, now, meta, &self.buf),
                    Poll::Ready(Err(e)) => return Err(e),
                    Poll::Pending => break,
                }
            }
        }
        let now = self.runtime.now();
        lock(&self.sfu).handle_timeout(now);
        self.flush().await
    }
}
