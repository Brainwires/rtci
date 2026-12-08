//! The AWS-LC provider's own C heap is overwritten before AWS-LC returns it (RFC 7714 section
//! 13.1: "All keys MUST be properly erased when no longer needed"; owner ruling 2026-11-29:
//! memory inside a dependency is covered when the dependency overwrites it before releasing it).
//!
//! What AWS-LC does, by its source at the version the workspace resolves (aws-lc-sys 0.47.0,
//! `aws-lc/crypto/mem.c`): every allocation goes through `OPENSSL_malloc` and every release
//! through `OPENSSL_free`, which, with no custom allocator installed, does
//!
//! ```c
//! size_t size = *(size_t *)ptr;
//! OPENSSL_cleanse(ptr, size + OPENSSL_MALLOC_PREFIX);   // mem.c:195
//! ...
//! if (sdallocx) { sdallocx(ptr, size + OPENSSL_MALLOC_PREFIX, 0 /* flags */); } else { free(ptr); }
//! ```
//!
//! `sdallocx` is a weak symbol (`WEAK_SYMBOL_FUNC(void, sdallocx, ...)`, mem.c:47; weak on ELF
//! with GCC or Clang, `crypto/internal.h:1375`) that AWS-LC's symbol prefixing leaves unprefixed.
//! This test binary defines it, so it is handed every block AWS-LC releases, whole (the size
//! prefix included), AFTER AWS-LC's own cleanse and on the production path (no custom allocator
//! replaces AWS-LC's: `OPENSSL_malloc` and the cleanse run as they do in every build). The test
//! drives every kind of key-holding object the engine asks the AWS-LC provider for and requires
//! every block released meanwhile to be zero throughout: "overwritten before release" observed,
//! not only read. Linux only: on other targets the weak symbol is a null function pointer.

#![cfg(all(target_os = "linux", feature = "crypto-aws-lc-rs"))]

use std::ffi::{c_int, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rtci_crypto::providers::AwsLcRsProvider;
use rtci_crypto::{
    AeadAlgorithm, HEADER_MASK_SAMPLE_LEN, HeaderMaskAlgorithm, HmacAlgorithm,
    KeyExchangeAlgorithm, RTCCryptoProvider, SignatureScheme,
};

/// Blocks AWS-LC released through `sdallocx`, and those of them that held a non-zero byte.
static RELEASED: AtomicUsize = AtomicUsize::new(0);
static DIRTY: AtomicUsize = AtomicUsize::new(0);
static DIRTY_BYTES: AtomicUsize = AtomicUsize::new(0);
static LAST_DIRTY_SIZE: AtomicUsize = AtomicUsize::new(0);
/// The control's own block: its address (0: none watched), and what the hook saw of it (its
/// length and non-zero byte count, once seen). The counters above count every block released
/// in the process, by any thread: AWS-LC frees thread-local state when a test thread ends, after
/// that test's lock is released (run 46360657980: the control counted 3 releases, not 1), so the
/// control identifies its block by address and length instead.
static WATCHED: AtomicUsize = AtomicUsize::new(0);
static WATCHED_SIZE: AtomicUsize = AtomicUsize::new(0);
static WATCHED_NON_ZERO: AtomicUsize = AtomicUsize::new(0);

// SAFETY: the C library's `free` and `malloc` with their C declarations (stdlib.h).
unsafe extern "C" {
    /// The C library's `free`, which AWS-LC calls when no `sdallocx` is linked.
    fn free(ptr: *mut c_void);
    fn malloc(size: usize) -> *mut c_void;
}

/// jemalloc's sized deallocation, which AWS-LC's `OPENSSL_free` calls, when linked, with the whole
/// block it is releasing. Checks the block is zero throughout, then frees it as AWS-LC would have.
/// It allocates nothing and takes no lock (AWS-LC may call it from anywhere, its own locks held).
///
/// # Safety
///
/// Called by AWS-LC with a block it obtained from `malloc` and `size`, the block's full length.
// SAFETY: no other symbol of the test binary is named `sdallocx` (jemalloc is not linked),
// and the signature is jemalloc's.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdallocx(ptr: *mut c_void, size: usize, _flags: c_int) {
    if !ptr.is_null() {
        // SAFETY: AWS-LC passes the start of a live `malloc` block and its whole length.
        let block = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
        RELEASED.fetch_add(1, Ordering::SeqCst);
        let non_zero = block.iter().filter(|&&b| b != 0).count();
        if non_zero > 0 {
            DIRTY.fetch_add(1, Ordering::SeqCst);
            DIRTY_BYTES.fetch_add(non_zero, Ordering::SeqCst);
            LAST_DIRTY_SIZE.store(size, Ordering::SeqCst);
        }
        if ptr as usize == WATCHED.load(Ordering::SeqCst) {
            WATCHED_SIZE.store(size, Ordering::SeqCst);
            WATCHED_NON_ZERO.store(non_zero, Ordering::SeqCst);
        }
    }
    // SAFETY: the block came from `malloc` and is freed once, here.
    unsafe { free(ptr) };
}

/// One test at a time reads the counters.
static SERIAL: Mutex<()> = Mutex::new(());

fn counters() -> (usize, usize, usize) {
    (
        RELEASED.load(Ordering::SeqCst),
        DIRTY.load(Ordering::SeqCst),
        DIRTY_BYTES.load(Ordering::SeqCst),
    )
}

/// Every key-holding object the engine makes with the AWS-LC provider, used and dropped: AEADs
/// (SRTP and DTLS AES-GCM, DTLS ChaCha20-Poly1305), HMACs (SRTP HMAC-SHA1, PRF and HKDF
/// SHA-256 / SHA-384, cookie MACs), DTLS 1.3 record-number masks, every key exchange (ECDH
/// private scalars and shared secrets, X25519MLKEM768, SecP384r1MLKEM1024), and the signing
/// keys the provider generates (Ed25519, ECDSA P-256, RSA).
fn every_key_object(provider: &AwsLcRsProvider) {
    let crypto = provider.crypto();
    for (algorithm, key_len) in [
        (AeadAlgorithm::Aes128Gcm, 16),
        (AeadAlgorithm::Aes256Gcm, 32),
        (AeadAlgorithm::ChaCha20Poly1305, 32),
    ] {
        let mut aead = crypto
            .new_aead(algorithm, &vec![0x3c; key_len])
            .expect("an AEAD");
        let mut data = vec![0x11u8; 1200];
        let mut tag = vec![0u8; aead.tag_len()];
        aead.seal_in_place(&[7; 12], b"aad", &mut data, &mut tag)
            .expect("sealed");
        aead.open_in_place(&[7; 12], b"aad", &mut data, &tag)
            .expect("opened");
        drop(aead);
    }
    for algorithm in [
        HmacAlgorithm::Sha1,
        HmacAlgorithm::Sha256,
        HmacAlgorithm::Sha384,
        HmacAlgorithm::Sha512,
    ] {
        let mut mac = crypto.new_hmac(algorithm, &[0x5a; 48]).expect("an HMAC");
        let mut out = vec![0u8; algorithm.output_len()];
        mac.sign(&[b"message"], &mut out).expect("signed");
        mac.verify(&[b"message"], &out).expect("verified");
        drop(mac);
    }
    for (algorithm, key_len) in [
        (HeaderMaskAlgorithm::Aes128, 16),
        (HeaderMaskAlgorithm::Aes256, 32),
        (HeaderMaskAlgorithm::ChaCha20, 32),
    ] {
        let mut mask = crypto
            .new_header_mask(algorithm, &vec![0x6b; key_len])
            .expect("a header mask");
        mask.mask(&[0x17; HEADER_MASK_SAMPLE_LEN]).expect("a mask");
        drop(mask);
    }
    for algorithm in [
        KeyExchangeAlgorithm::X25519,
        KeyExchangeAlgorithm::P256,
        KeyExchangeAlgorithm::P384,
        KeyExchangeAlgorithm::X25519MlKem768,
        KeyExchangeAlgorithm::SecP384r1MlKem1024,
    ] {
        let initiator = crypto
            .start_key_exchange(algorithm)
            .expect("a key exchange");
        let (share, responder_secret) = crypto
            .key_exchange_respond(algorithm, initiator.public_key())
            .expect("a response");
        let initiator_secret = initiator.complete(&share).expect("a shared secret");
        assert_eq!(initiator_secret.as_ref(), responder_secret.as_ref());
    }
    // The schemes the AWS-LC provider generates (Ed25519, ECDSA P-256, RSA 2048: webrtc-pc
    // generateCertificate's RSASSA-PKCS1-v1_5); P-384 keys it only imports.
    for scheme in [
        SignatureScheme::Ed25519,
        SignatureScheme::EcdsaP256Sha256,
        SignatureScheme::RsaPkcs1Sha256,
    ] {
        let key = crypto.generate_signing_key(scheme).expect("a signing key");
        let signature = key.sign(scheme, b"message").expect("signed");
        assert!(!signature.is_empty());
        drop(key);
    }
}

#[test]
fn aws_lc_overwrites_every_block_it_releases() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let provider = AwsLcRsProvider::new();
    let (released_before, dirty_before, bytes_before) = counters();
    for _ in 0..3 {
        every_key_object(&provider);
    }
    let (released, dirty, bytes) = counters();
    let released = released - released_before;
    println!(
        "AWS-LC released {released} blocks through sdallocx; {} held a non-zero byte",
        dirty - dirty_before
    );
    assert!(
        released > 0,
        "AWS-LC released no block through sdallocx: the hook is not linked (the weak symbol \
         resolved elsewhere, or AWS-LC's allocator changed), so nothing was observed"
    );
    assert_eq!(
        dirty - dirty_before,
        0,
        "blocks AWS-LC released without overwriting them first ({} non-zero bytes, last block {} \
         bytes)",
        bytes - bytes_before,
        LAST_DIRTY_SIZE.load(Ordering::SeqCst)
    );
}

/// The check itself: a block released without being overwritten is seen. A block from `malloc`
/// filled with key-like bytes is handed to the same `sdallocx`.
#[test]
fn the_hook_sees_a_block_released_without_overwriting() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    WATCHED_SIZE.store(0, Ordering::SeqCst);
    WATCHED_NON_ZERO.store(0, Ordering::SeqCst);
    // SAFETY: a fresh `malloc` block of 64 bytes, written in full, then handed to `sdallocx`,
    // which frees it once.
    unsafe {
        let block = malloc(64);
        assert!(!block.is_null());
        std::ptr::write_bytes(block.cast::<u8>(), 0x42, 64);
        WATCHED.store(block as usize, Ordering::SeqCst);
        sdallocx(block, 64, 0);
    }
    WATCHED.store(0, Ordering::SeqCst);
    assert_eq!(
        WATCHED_SIZE.load(Ordering::SeqCst),
        64,
        "the hook did not see the control's block"
    );
    assert_eq!(
        WATCHED_NON_ZERO.load(Ordering::SeqCst),
        64,
        "the hook did not see the control's block as dirty"
    );
}
