//! A Certificate message that announces a long certificate but carries few octets must not
//! make the parser allocate what it announces (a three-octet length reaches 16 MiB): the
//! buffer grows with the octets actually read. Found while writing the parser round-trip
//! oracles (fuzz package 6); `fuzz/regressions/handshake_handshake_message_certificate_unmarshal`
//! holds the same input.
//!
//! The allocator below records the largest single allocation made on the test's own thread
//! while it is armed, so other threads of the test harness do not count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};

use rtci_dtls::handshake::handshake_message_certificate::HandshakeMessageCertificate;

struct LargestAllocation;

static LARGEST: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

fn record(size: usize) {
    if ARMED.try_with(Cell::get).unwrap_or(false) {
        LARGEST.fetch_max(size, Ordering::Relaxed);
    }
}

// SAFETY: every method hands the caller's arguments to `System` (or, for a block kept
// back, frees nothing) and returns what `System` returns, so `System`'s `GlobalAlloc`
// guarantees hold; the bookkeeping around it allocates nothing.
unsafe impl GlobalAlloc for LargestAllocation {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: the caller's arguments, unchanged, under the same `GlobalAlloc` contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: the caller's arguments, unchanged, under the same `GlobalAlloc` contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        // SAFETY: the caller's arguments, unchanged, under the same `GlobalAlloc` contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` are the caller's, unchanged: a block `System` allocated
        // with this layout, freed once.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: LargestAllocation = LargestAllocation;

/// Runs `f` with the allocation recorder armed and returns the largest allocation it made.
fn largest_allocation_of(f: impl FnOnce()) -> usize {
    LARGEST.store(0, Ordering::Relaxed);
    ARMED.with(|armed| armed.set(true));
    f();
    ARMED.with(|armed| armed.set(false));
    LARGEST.load(Ordering::Relaxed)
}

#[test]
fn a_certificate_length_is_not_allocated_before_its_octets_arrive() {
    // certificate_list length 0xFFFFFF, first certificate length 0xFFFFFF, then four octets.
    let message = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x30, 0x82, 0x01, 0x00];

    // Precondition: the recorder sees an allocation of the size at stake.
    let probe = largest_allocation_of(|| drop(std::hint::black_box(vec![0u8; 1 << 20])));
    assert!(probe >= 1 << 20, "the recorder saw {probe} octets");

    let mut parsed = None;
    let largest = largest_allocation_of(|| {
        parsed = Some(HandshakeMessageCertificate::unmarshal(&mut Cursor::new(
            &message[..],
        )));
    });
    assert!(
        parsed.expect("the parser ran").is_err(),
        "a certificate longer than the message is refused"
    );
    assert!(
        largest < 64 * 1024,
        "parsing 10 octets allocated {largest} octets at once"
    );
}
