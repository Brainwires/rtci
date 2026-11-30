//! The Windows form of `owned_stack`: a thread whose dead stack frames the test reads byte for
//! byte while the thread is parked, for the measurement of `key_residue.rs`.
//!
//! Windows has no `pthread_attr_setstack`, and a stack the test maps itself cannot be handed to
//! `CreateThread`. What it does give: a thread made with a stack *reservation* of the size asked
//! (`std::thread::Builder::stack_size`, which passes `STACK_SIZE_PARAM_IS_A_RESERVATION`), whose
//! pages are committed as the thread's frames reach them (the guard page moves down; a frame
//! larger than a page is entered through `__chkstk`, which touches each page in order). So:
//!
//! * the worker first calls [`fill_area`], a frame holding a [`STACK_SIZE`]-byte array that it
//!   fills with [`FILL`] and whose address it returns: that area is now committed, holds the
//!   marker, and lies just below the worker's own frame;
//! * from the same frame the worker then calls the work through [`with_moat`], a frame holding
//!   [`MOAT`] bytes, as the Unix form does: the work's frames land inside the filled area, below
//!   the moat's lowest address (the `floor`);
//! * the worker hands the floor and the area to the test thread and WAITS in its own frame,
//!   above the moat; the test thread reads `[area start, floor)`, which is committed (the fill
//!   wrote every byte of it) and which the parked worker never touches ([`Parked::verify`]
//!   checks the moat and that the work never came near the area's low end);
//! * when the test is done, the worker overwrites the area with zeros (one more [`fill_area`]
//!   frame, at the same depth) before it ends, so what it computed is not left in a stack the
//!   system frees without erasing.
//!
//! Nothing here calls a Windows API; the only `unsafe` is the read of the parked worker's dead
//! frames, the same read the Unix form makes.

#![allow(dead_code)]

use std::ops::Range;
use std::sync::mpsc;

/// The size of the filled area the work's frames lie in.
pub const STACK_SIZE: usize = 1 << 20;
/// What the area is filled with before the work runs.
pub const FILL: u8 = 0xa5;
/// The frame between the worker's own frame and the work.
pub const MOAT: usize = 16 * 1024;
const MOAT_FILL: u8 = 0x5c;
/// How much of the moat, from the floor up, must still hold [`MOAT_FILL`] after the work.
const MOAT_INTACT: usize = MOAT / 2;
/// How much of the area, from its low end up, must still hold [`FILL`] after the work.
const UNUSED: usize = 128 * 1024;
/// The thread's stack reservation: the area, the moat and the worker's own frames, with room.
const RESERVATION: usize = 4 << 20;

/// A frame holding `STACK_SIZE` bytes, all set to `byte`; returns the array's lowest address.
/// Entering it commits every page of the array (stack probes), in order.
#[inline(never)]
fn fill_area(byte: u8) -> usize {
    let mut area = [0u8; STACK_SIZE];
    // SAFETY: `area` is a local array of exactly `STACK_SIZE` bytes.
    unsafe { std::ptr::write_bytes(area.as_mut_ptr(), byte, STACK_SIZE) };
    let start = std::hint::black_box(area.as_mut_ptr()) as usize;
    std::hint::black_box(&mut area);
    start
}

/// Calls `work` from a frame that holds [`MOAT`] bytes of [`MOAT_FILL`], and returns the moat's
/// lowest address: every frame of `work` and of what it calls lies below it.
#[inline(never)]
fn with_moat(work: &mut dyn FnMut()) -> usize {
    let mut moat = [MOAT_FILL; MOAT];
    let floor = std::hint::black_box(moat.as_mut_ptr()) as usize;
    work();
    std::hint::black_box(&mut moat);
    floor
}

/// A worker that has run its work and waits, alive.
pub struct Parked<T> {
    /// What the search calls this worker ("build", "packets", ...).
    pub name: &'static str,
    value: Option<T>,
    area: Range<usize>,
    floor: usize,
    release: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Runs `work` on a new thread and returns once the work has returned; the thread then waits
/// until the [`Parked`] is finished or dropped.
///
/// `T` is handed to the test thread through the worker's own frame, above the moat: it must
/// hold no key bytes inline (a `Box`, a `SecretVec` and `()` do not).
pub fn run_parked<T: Send + 'static>(
    name: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Parked<T> {
    let (done_tx, done_rx) = mpsc::channel::<(T, usize, usize)>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name(format!("residue-{name}"))
        .stack_size(RESERVATION)
        .spawn(move || {
            let area = fill_area(FILL);
            let mut work = Some(work);
            let mut value = None;
            let floor = with_moat(&mut || {
                value = Some((work.take().expect("the work runs once"))());
            });
            let _ = done_tx.send((value.expect("the work ran"), area, floor));
            let _ = release_rx.recv();
            // What the work computed is not left in a stack freed without erasure.
            fill_area(0);
        })
        .expect("a worker thread");
    let Ok((value, area, floor)) = done_rx.recv() else {
        let _ = thread.join();
        panic!("the worker `{name}` panicked (its message is above)");
    };
    Parked {
        name,
        value: Some(value),
        area: area..area + STACK_SIZE,
        floor,
        release: Some(release_tx),
        thread: Some(thread),
    }
}

/// Runs `work` on a worker of its own and returns its value once the worker has overwritten its
/// area and ended (see the Unix form for why the keys the test looks for are computed there).
pub fn on_scratch_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let mut worker = run_parked("scratch", work);
    let value = worker.take();
    worker.finish();
    value
}

impl<T> Parked<T> {
    /// What the work returned. Once.
    pub fn take(&mut self) -> T {
        self.value.take().expect("the work's value is taken once")
    }

    /// The addresses of the filled area the work ran in.
    pub fn stack(&self) -> Range<usize> {
        self.area.clone()
    }

    /// The lowest address of the moat: the dead frames of the work lie below it.
    pub fn floor(&self) -> usize {
        self.floor
    }

    /// The addresses of the dead frames: the area below the floor.
    pub fn dead_range(&self) -> Range<usize> {
        self.area.start..self.floor
    }

    /// The area below the floor: the dead frames of the work, down to the area's low end.
    pub fn dead(&self) -> &[u8] {
        let range = self.dead_range();
        assert!(
            self.area.contains(&range.start) && range.end <= self.area.end,
            "worker `{}`: its floor {:#x} is outside its area {:#x?}",
            self.name,
            self.floor,
            self.area
        );
        // SAFETY: the range lies inside the area `fill_area` wrote, so its pages are committed
        // stack of the worker, which is alive (its stack is not freed before `end` joins it).
        // The worker waits in a frame above the floor and writes nothing below it (`verify`
        // checks the moat between them is intact), so nothing writes these bytes while they
        // are borrowed.
        unsafe { std::slice::from_raw_parts(range.start as *const u8, range.len()) }
    }

    /// How deep the work went: the bytes between the lowest one it wrote and the floor.
    pub fn used(&self) -> usize {
        let dead = self.dead();
        dead.len() - dead.iter().position(|&b| b != FILL).unwrap_or(dead.len())
    }

    /// The measurement is what the module says it is: the floor lies in the area, the work wrote
    /// below it, never came near the area's low end, and the waiting stayed inside the upper
    /// half of the moat.
    pub fn verify(&self) {
        assert!(
            self.area.contains(&self.floor) && self.floor - self.area.start > UNUSED + MOAT,
            "worker `{}`: its floor {:#x} is not well inside its area {:#x?}",
            self.name,
            self.floor,
            self.area
        );
        let used = self.used();
        assert!(
            used > 0,
            "worker `{}` wrote nothing below its floor: it did not run in the filled area",
            self.name
        );
        assert!(
            self.dead()[..UNUSED].iter().all(|&b| b == FILL),
            "worker `{}` used {used} bytes of stack and reached the last {UNUSED} of its area",
            self.name
        );
        // SAFETY: the lower half of the moat lies in the worker's committed stack (the moat's
        // frame was entered after the area's, at the same depth, and wrote it); the worker waits
        // above it. If it does not, the bytes read here differ and the assertion fails.
        let moat = unsafe { std::slice::from_raw_parts(self.floor as *const u8, MOAT_INTACT) };
        assert!(
            moat.iter().all(|&b| b == MOAT_FILL),
            "worker `{}`: what it did after the work reached the lower half of the moat",
            self.name
        );
    }

    /// Checks the measurement ([`Self::verify`]), lets the worker overwrite its area and end,
    /// and joins it.
    pub fn finish(mut self) {
        self.verify();
        self.end();
    }

    fn end(&mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl<T> Drop for Parked<T> {
    fn drop(&mut self) {
        self.end();
    }
}
