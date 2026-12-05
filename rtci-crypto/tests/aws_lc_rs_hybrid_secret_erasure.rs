//! The aws-lc-rs provider's hybrid key exchanges (X25519MLKEM768, SecP384r1MLKEM1024) leave
//! neither half of their shared secret in a freed block of the Rust heap (RFC 8446 section 7.1;
//! `docs/key-erasure.md`).
//!
//! AWS-LC's own C heap is checked by `aws_lc_heap_erasure.rs` (Linux, its `sdallocx` hook). The
//! hybrid secret, though, is put together on the Rust heap by `rtci-crypto` (the ML-KEM secret,
//! then the ECDH one appended), and until 0.6.7 the X25519MLKEM768 code started it as a copy of
//! the 32-byte ML-KEM secret and then grew it: the growth moved it to a new block and freed the
//! old one, the ML-KEM secret still in it, where `aws_lc_heap_erasure.rs` cannot see.
//!
//! This binary's global allocator copies every block freed while a test records (it does not
//! override `GlobalAlloc::realloc`, so every reallocation is an allocation, a copy and the free
//! of the old block: a moved secret always leaves a freed block here, whatever the system
//! allocator would have done in place). After the exchange, with every secret dropped, the
//! copies are searched for the ML-KEM part and the ECDH part of the secret the two ends agreed
//! on. The control: a secret grown the old way is found.

#![cfg(feature = "crypto-aws-lc-rs")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rtci_crypto::providers::AwsLcRsProvider;
use rtci_crypto::{KeyExchangeAlgorithm, RTCCryptoProvider};

/// How many bytes of freed blocks one recording keeps.
const LOG_CAPACITY: usize = 4 << 20;
/// Blocks larger than this are not copied (none of the secrets' blocks is).
const LARGEST_COPIED: usize = 16 << 10;

struct Log(UnsafeCell<[u8; LOG_CAPACITY]>);
// SAFETY: written only under `LOCK`, read only while nothing records.
unsafe impl Sync for Log {}

static LOG: Log = Log(UnsafeCell::new([0; LOG_CAPACITY]));
static LOG_LEN: AtomicUsize = AtomicUsize::new(0);
static OVERFLOWED: AtomicBool = AtomicBool::new(false);
static RECORDING: AtomicBool = AtomicBool::new(false);
static LOCK: AtomicBool = AtomicBool::new(false);

struct Recording;

// SAFETY: every call is passed to `System` unchanged; `dealloc` only reads the block first.
unsafe impl GlobalAlloc for Recording {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller's contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if RECORDING.load(Ordering::SeqCst) && layout.size() <= LARGEST_COPIED {
            while LOCK
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                std::hint::spin_loop();
            }
            let at = LOG_LEN.load(Ordering::Relaxed);
            if at + layout.size() <= LOG_CAPACITY {
                // SAFETY: `ptr` is a live block of `layout.size()` bytes; the log is ours under
                // `LOCK` and the range is within it.
                unsafe {
                    let log = &mut *LOG.0.get();
                    log[at..at + layout.size()]
                        .copy_from_slice(std::slice::from_raw_parts(ptr, layout.size()));
                }
                LOG_LEN.store(at + layout.size(), Ordering::Relaxed);
            } else {
                OVERFLOWED.store(true, Ordering::SeqCst);
            }
            LOCK.store(false, Ordering::Release);
        }
        // SAFETY: as the caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Recording = Recording;

/// One test records at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// Runs `work` with every freed block recorded. `work` returns what to look for, complemented
/// (so that its own copies are never what is found), and drops everything else before it
/// returns. Returns, for each needle, whether a freed block held it.
fn freed_blocks_holding(work: impl FnOnce() -> Vec<Vec<u8>>) -> Vec<bool> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    LOG_LEN.store(0, Ordering::SeqCst);
    OVERFLOWED.store(false, Ordering::SeqCst);
    RECORDING.store(true, Ordering::SeqCst);
    let needles = work();
    RECORDING.store(false, Ordering::SeqCst);
    assert!(
        !OVERFLOWED.load(Ordering::SeqCst),
        "the log overflowed: the search would not be complete"
    );
    let len = LOG_LEN.load(Ordering::SeqCst);
    // SAFETY: nothing records now, so nothing writes the log.
    let log = unsafe { &(&*LOG.0.get())[..len] };
    needles
        .iter()
        .map(|complemented| {
            log.windows(complemented.len())
                .any(|w| w.iter().zip(complemented).all(|(b, n)| *b == !*n))
        })
        .collect()
}

fn complemented(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|b| !b).collect()
}

/// Both hybrids on the aws-lc-rs provider, initiator and responder: after the exchange and the
/// drop of every secret, no freed Rust block holds the ML-KEM part or the ECDH part of the
/// secret (X25519MLKEM768: ML-KEM 32 bytes then X25519 32; SecP384r1MLKEM1024: P-384 48 bytes
/// then ML-KEM 32). Fails on the 0.6.6 construction of the X25519MLKEM768 secret (mutation
/// `train-067-mutant-768-realloc`).
#[test]
fn the_aws_lc_rs_hybrid_secrets_leave_no_freed_rust_block() {
    let provider = AwsLcRsProvider::new();
    for (algorithm, kem_part, ecdh_part) in [
        (KeyExchangeAlgorithm::X25519MlKem768, 0..32, 32..64),
        (KeyExchangeAlgorithm::SecP384r1MlKem1024, 48..80, 0..48),
    ] {
        for round in 0..4 {
            let found = freed_blocks_holding(|| {
                let crypto = provider.crypto();
                let initiator = crypto.start_key_exchange(algorithm).expect("an initiator");
                let (share, responder_secret) = crypto
                    .key_exchange_respond(algorithm, initiator.public_key())
                    .expect("an answer");
                let initiator_secret = initiator.complete(&share).expect("a secret");
                assert_eq!(initiator_secret.as_ref(), responder_secret.as_ref());
                let needles = vec![
                    complemented(&initiator_secret.as_ref()[kem_part.clone()]),
                    complemented(&initiator_secret.as_ref()[ecdh_part.clone()]),
                ];
                drop(initiator_secret);
                drop(responder_secret);
                drop(share);
                needles
            });
            assert_eq!(
                found,
                vec![false, false],
                "{algorithm:?}, round {round}: a freed Rust block held (the ML-KEM part, the ECDH part)"
            );
        }
    }
}

/// The control: a 32-byte secret copied into a `Vec` of its own length and then grown (the
/// 0.6.6 construction) is found in a freed block, and the same bytes written into a buffer of
/// the full length and dropped through `Zeroizing` are not.
#[test]
fn a_secret_grown_after_its_first_part_is_found_in_a_freed_block() {
    let secret: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(37) ^ 0xa5);
    let found = freed_blocks_holding(|| {
        // The 0.6.6 construction: a copy of the first part, grown; the final buffer is
        // `Zeroizing`, the block the growth left behind is not.
        let mut grown = secret.to_vec();
        grown.extend_from_slice(&[0x11; 32]);
        drop(zeroize::Zeroizing::new(grown));
        vec![complemented(&secret)]
    });
    assert_eq!(found, vec![true], "the old construction is seen");

    let found = freed_blocks_holding(|| {
        let mut sized = zeroize::Zeroizing::new(Vec::with_capacity(64));
        sized.extend_from_slice(&secret);
        sized.extend_from_slice(&[0x11; 32]);
        drop(sized);
        vec![complemented(&secret)]
    });
    assert_eq!(found, vec![false], "the full-length buffer leaves nothing");
}
