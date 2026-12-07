//! SFrame keys are erased when they are no longer needed (the crate's rule, `docs/key-erasure.md`:
//! memory a secret was in is overwritten before it is freed; RFC 9605 section 9.1 leaves key
//! management to the application, the keys the crate derives and holds are its own to erase).
//!
//! A test allocator looks at every block of memory as it is given back: while the check is on, a
//! freed block that still holds a needle is a key left behind. The needles: the `base_key`, the
//! `sframe_key` and `sframe_salt` derived from it (RFC 9605 section 4.4.2, computed here with
//! the provider's HMAC), and the next `base_key` of the sender-key ratchet (section 5.1). Each
//! suite, with each provider of the build: a sending and a receiving context are keyed, frames
//! are protected and unprotected, the sending key is removed, a sender-key ratchet is advanced,
//! and everything is dropped. Memory a provider allocates in C (AWS-LC) is not seen by the Rust
//! allocator and is that provider's to cleanse.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crypto::{HmacAlgorithm, RTCCryptoProvider};
use rtci_sframe::{
    CipherSuite, SFrameContext, SenderKeyIdLayout, SenderKeyRatchet, ratchet_base_key,
};

/// A `base_key` no other memory of the process holds by chance.
const BASE_KEY: [u8; 32] = [
    0x5b, 0xe0, 0xcd, 0x19, 0x13, 0x7e, 0x21, 0x79, 0x1f, 0x83, 0xd9, 0xab, 0xfb, 0x41, 0xbd, 0x6b,
    0x9b, 0x05, 0x68, 0x8c, 0x2b, 0x3e, 0x6c, 0x1f, 0xa5, 0x4f, 0xf5, 0x3a, 0x3c, 0x6e, 0xf3, 0x72,
];
const KID: u64 = 0x0102;

static CHECKING: AtomicBool = AtomicBool::new(false);
static LEFT_BEHIND: AtomicUsize = AtomicUsize::new(0);
/// Blocks found per needle (base key, sframe_key, sframe_salt, next base key) and the size of
/// the last block found: what a failure names.
static FOUND: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static FOUND_SIZE: AtomicUsize = AtomicUsize::new(0);
const NEEDLE_NAMES: [&str; 4] = ["base_key", "sframe_key", "sframe_salt", "next base_key"];
/// The needles, each at least 12 bytes; set while the check is off.
static NEEDLES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

struct Checking;

fn holds(block: &[u8], needle: &[u8]) -> bool {
    block.len() >= needle.len() && block.windows(needle.len()).any(|w| w == needle)
}

// SAFETY: every method hands the caller's arguments to `System` (or, for a block kept
// back, frees nothing) and returns what `System` returns, so `System`'s `GlobalAlloc`
// guarantees hold; the bookkeeping around it allocates nothing.
unsafe impl GlobalAlloc for Checking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's arguments, unchanged, under the same `GlobalAlloc` contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // `swap` turns the check off while this block is looked at, so that locking and reading
        // the needles (which may free nothing, but must not recurse) is not itself checked.
        if CHECKING.swap(false, Ordering::SeqCst) {
            // SAFETY: `ptr` is a live block of `layout.size()` bytes until it is freed below.
            let block = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
            if let Ok(needles) = NEEDLES.try_lock() {
                let mut any = false;
                for (index, needle) in needles.iter().enumerate() {
                    if holds(block, needle) {
                        any = true;
                        if let Some(count) = FOUND.get(index) {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
                if any {
                    LEFT_BEHIND.fetch_add(1, Ordering::SeqCst);
                    FOUND_SIZE.store(layout.size(), Ordering::SeqCst);
                }
            }
            CHECKING.store(true, Ordering::SeqCst);
        }
        // SAFETY: `ptr` and `layout` are the caller's, unchanged: a block `System` allocated
        // with this layout, freed once.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Checking = Checking;

/// One test at a time looks at the allocator.
static SERIAL: Mutex<()> = Mutex::new(());

#[allow(clippy::vec_init_then_push)] // the pushes are feature-gated
fn providers() -> Vec<Arc<dyn RTCCryptoProvider>> {
    let mut providers: Vec<Arc<dyn RTCCryptoProvider>> = Vec::new();
    #[cfg(feature = "crypto-ring")]
    providers.push(Arc::new(crypto::providers::RingProvider::new()));
    #[cfg(feature = "crypto-aws-lc-rs")]
    providers.push(Arc::new(crypto::providers::AwsLcRsProvider::new()));
    assert!(!providers.is_empty(), "a provider is built");
    providers
}

fn hmac_of(suite: CipherSuite) -> HmacAlgorithm {
    match suite.hash_len() {
        32 => HmacAlgorithm::Sha256,
        64 => HmacAlgorithm::Sha512,
        other => panic!("no SFrame suite hashes to {other} bytes"),
    }
}

/// The first block of `HKDF-Expand(HKDF-Extract("", BASE_KEY), label + KID + suite)`: the start
/// of `sframe_key` (label "SFrame 1.0 Secret key ") or of `sframe_salt` ("... salt "), RFC 9605
/// section 4.4.2.
fn derived(provider: &Arc<dyn RTCCryptoProvider>, suite: CipherSuite, label: &[u8]) -> Vec<u8> {
    derived_from(provider, suite, &BASE_KEY, KID, label)
}

fn derived_from(
    provider: &Arc<dyn RTCCryptoProvider>,
    suite: CipherSuite,
    base_key: &[u8],
    kid: u64,
    label: &[u8],
) -> Vec<u8> {
    let algorithm = hmac_of(suite);
    let len = suite.hash_len();
    let mut prk = vec![0u8; len];
    provider
        .crypto()
        .new_hmac(algorithm, &vec![0u8; len])
        .unwrap()
        .sign(&[base_key], &mut prk)
        .unwrap();
    let mut block = vec![0u8; len];
    provider
        .crypto()
        .new_hmac(algorithm, &prk)
        .unwrap()
        .sign(
            &[label, &kid.to_be_bytes(), &suite.id().to_be_bytes(), &[1]],
            &mut block,
        )
        .unwrap();
    block
}

/// The needles of `suite` with `provider`: the base key, the starts of the derived key and
/// salt, and the start of the next ratchet base key.
fn needles(provider: &Arc<dyn RTCCryptoProvider>, suite: CipherSuite) -> Vec<Vec<u8>> {
    let key = derived(provider, suite, b"SFrame 1.0 Secret key ");
    let salt = derived(provider, suite, b"SFrame 1.0 Secret salt ");
    let next = ratchet_base_key(provider.crypto(), suite, &BASE_KEY).unwrap();
    vec![
        BASE_KEY[..16].to_vec(),
        key[..16].to_vec(),
        salt[..12].to_vec(),
        next.as_ref()[..16].to_vec(),
    ]
}

/// A session's life with `suite` and `provider`. Returns that the keys were in use: the
/// receiver opened what the sender sealed.
fn session(provider: &Arc<dyn RTCCryptoProvider>, suite: CipherSuite) -> bool {
    let mut sender = SFrameContext::new(suite, provider.clone());
    let mut receiver = SFrameContext::new(suite, provider.clone());
    sender.add_send_key(KID, &BASE_KEY).unwrap();
    receiver.add_recv_key(KID, &BASE_KEY).unwrap();
    let mut opened = true;
    for frame in 0..3u8 {
        let plaintext = vec![frame; 40];
        let ciphertext = sender.encrypt(KID, b"metadata", &plaintext).unwrap();
        opened &= receiver.decrypt(b"metadata", &ciphertext).unwrap() == plaintext;
    }
    assert!(sender.remove_key(KID));
    let mut ratchet = SenderKeyRatchet::new(
        suite,
        provider.clone(),
        SenderKeyIdLayout::new(4).unwrap(),
        1,
        &BASE_KEY,
    )
    .unwrap();
    ratchet.advance().unwrap();
    drop(ratchet);
    drop(receiver);
    drop(sender);
    let next = ratchet_base_key(provider.crypto(), suite, &BASE_KEY).unwrap();
    drop(next);
    opened
}

#[test]
fn sframe_keys_are_erased_when_dropped_with_every_provider() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut left = Vec::new();
    let mut tested = Vec::new();
    for provider in providers() {
        tested.push(provider.name());
        for suite in CipherSuite::ALL {
            *NEEDLES.lock().unwrap() = needles(&provider, suite);
            LEFT_BEHIND.store(0, Ordering::SeqCst);
            for count in &FOUND {
                count.store(0, Ordering::SeqCst);
            }
            CHECKING.store(true, Ordering::SeqCst);
            let opened = session(&provider, suite);
            CHECKING.store(false, Ordering::SeqCst);
            assert!(opened, "{} {suite:?}: the frames open", provider.name());
            let found = LEFT_BEHIND.load(Ordering::SeqCst);
            if found > 0 {
                let which: Vec<String> = NEEDLE_NAMES
                    .iter()
                    .zip(&FOUND)
                    .filter(|(_, count)| count.load(Ordering::SeqCst) > 0)
                    .map(|(name, count)| format!("{name} x{}", count.load(Ordering::SeqCst)))
                    .collect();
                left.push(format!(
                    "{} {suite:?}: {found} blocks ({}; last block {} bytes)",
                    provider.name(),
                    which.join(", "),
                    FOUND_SIZE.load(Ordering::SeqCst)
                ));
            }
        }
    }
    NEEDLES.lock().unwrap().clear();
    assert!(
        left.is_empty(),
        "blocks freed with an SFrame key in them: {left:?} (providers tested: {tested:?})"
    );
}

/// The check itself: the needles are computed as RFC 9605 derives the keys (its appendix C.4
/// vector for AES-128-GCM-SHA256-128: base_key 000102...0f, KID 0x123), and a key freed
/// without erasure is seen.
#[test]
fn the_allocator_sees_a_key_left_behind() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let suite = CipherSuite::Aes128GcmSha256_128;
    let rfc_base_key: Vec<u8> = (0u8..16).collect();
    for provider in providers() {
        let key = derived_from(
            &provider,
            suite,
            &rfc_base_key,
            0x123,
            b"SFrame 1.0 Secret key ",
        );
        let salt = derived_from(
            &provider,
            suite,
            &rfc_base_key,
            0x123,
            b"SFrame 1.0 Secret salt ",
        );
        assert_eq!(
            key[..16],
            [
                0xd3, 0x4f, 0x54, 0x7f, 0x4c, 0xa4, 0xf9, 0xa7, 0x44, 0x70, 0x06, 0xfe, 0x7f, 0xcb,
                0xf7, 0x68
            ],
            "{}: sframe_key of RFC 9605 C.4",
            provider.name()
        );
        assert_eq!(
            salt[..12],
            [
                0x75, 0x23, 0x4e, 0xde, 0xfe, 0x07, 0x81, 0x90, 0x26, 0x75, 0x18, 0x16
            ],
            "{}: sframe_salt of RFC 9605 C.4",
            provider.name()
        );
    }

    let provider = providers().remove(0);
    let needles = needles(&provider, suite);
    let careless: Vec<Vec<u8>> = needles.iter().map(|needle| needle.to_vec()).collect();
    *NEEDLES.lock().unwrap() = needles;
    for copy in careless {
        LEFT_BEHIND.store(0, Ordering::SeqCst);
        CHECKING.store(true, Ordering::SeqCst);
        drop(copy);
        CHECKING.store(false, Ordering::SeqCst);
        assert_eq!(LEFT_BEHIND.load(Ordering::SeqCst), 1);
    }
    NEEDLES.lock().unwrap().clear();
}
