//! The forms an AES key takes in the providers' portable code, on an x86-64 CPU without AES-NI:
//! RustCrypto's fixsliced schedule and ring's / AWS-LC's vpaes or no-hardware schedule. Shared
//! by the SRTP needle sets (`rtci-srtp/tests/key_material`) and the DTLS ones
//! (`rtci-dtls/tests/residue_forms`), so that both measurements look for the same model, and
//! checked against live cipher objects by `rtci-srtp/tests/key_residue.rs`
//! (`the_portable_aes_model_is_found_in_live_cipher_objects`).
//!
//! Every AES key length (16, 24 and 32 bytes) is modelled; any other length is a test bug and
//! panics, so that no key is ever searched for without its portable forms.
//!
//! Which `aes`: the model is built with the `aes` this test crate depends on, the workspace's
//! `aes` 0.8.4, which is the one rtci-crypto uses on x86-64 (on AArch64 rtci-crypto uses `aes`
//! 0.9.4, and nothing here is modelled: no AArch64 portable pass exists; rtci-crypto's
//! Cargo.toml says why the split). Change the two together.

#![allow(dead_code)]

/// Each portable-code form of `key`, block by block, handed to `push` (nothing on a CPU with
/// AES-NI, or off x86-64, where these schedules are not used). Panics for a length that is not
/// an AES key's.
#[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))]
pub fn portable_forms(push: &mut dyn FnMut(&'static str, &[u8]), key: &[u8]) {
    assert!(
        matches!(key.len(), 16 | 24 | 32),
        "portable AES forms asked for a key of {} bytes: not an AES key length",
        key.len()
    );
    // A block that lies inside the key is the key itself, its own needle ("the key"): on
    // x86-64 AWS-LC's no-hardware schedule keeps round key 0 (and 1, for AES-256) as the key
    // bytes (`aes_nohw_compact_block` converts nothing with SSE2), which the qemu64 leg found
    // where the contexts hold the master key (run 46330510022).
    #[cfg(target_arch = "x86_64")]
    if !std::arch::is_x86_feature_detected!("aes") {
        let mut outside_key = |form: &'static str, block: &[u8]| {
            if !key.windows(block.len()).any(|w| w == block) {
                push(form, block);
            }
        };
        rustcrypto_schedule(&mut outside_key, key);
        #[cfg(target_os = "linux")]
        provider_schedule(&mut outside_key, key);
    }
}

/// On a CPU without AES-NI, RustCrypto's `aes` (the AES-CM payload cipher, the SRTP key
/// derivation and AES-CBC, with either provider) keeps the key in its portable, fixsliced
/// schedule, which shares no 16 bytes with the FIPS-197 round keys: without these needles the
/// search could not see it (the liveness check of `key_residue.rs` failed on the portable pass,
/// run 46318613275; for AES-192 too while only AES-128 and AES-256 were modelled, runs
/// 46327650639 / 46327656694). The schedule is taken from the crate itself, built on this CPU:
/// each 16-byte block of the object with at least four distinct byte values, not made of 0x00
/// and 0xff alone, is a needle. (The 64-bit fixslice schedule loads the key as four identical
/// blocks before bitslicing, so its bytes take few distinct values: a filter of ten distinct
/// values, as for the other schedules, dropped every block, runs 46326618661 / 46326623673.)
#[cfg(target_arch = "x86_64")]
fn rustcrypto_schedule(push: &mut dyn FnMut(&'static str, &[u8]), key: &[u8]) {
    use aes::cipher::KeyInit;

    fn add_blocks<T>(push: &mut dyn FnMut(&'static str, &[u8]), value: &T) -> usize {
        // SAFETY: called only on a CPU without AES-NI, where `aes` keeps its portable schedule:
        // that arm of its union is the larger (704 bytes for AES-128 against 352, 832 for
        // AES-192 against 416, 960 for AES-256 against 480) and is written in full, and the
        // struct has no padding (the other field is a zero-sized token), so every byte read is
        // initialised.
        let bytes = unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
        };
        let mut pushed = 0;
        for (i, block) in bytes.as_chunks::<16>().0.iter().enumerate() {
            let mut seen = [false; 256];
            for &b in block {
                seen[usize::from(b)] = true;
            }
            let distinct = seen.iter().filter(|&&s| s).count();
            if distinct < 4 || block.iter().all(|&b| b == 0 || b == 0xff) {
                continue;
            }
            let form: &'static str = Box::leak(
                format!("portable AES schedule (RustCrypto, fixsliced), block {i}")
                    .into_boxed_str(),
            );
            push(form, block);
            pushed += 1;
        }
        pushed
    }
    // The cipher objects are dropped here (the `zeroize` feature erases them).
    let pushed = match key.len() {
        16 => add_blocks(push, &aes::Aes128::new_from_slice(key).expect("a key")),
        24 => add_blocks(push, &aes::Aes192::new_from_slice(key).expect("a key")),
        32 => add_blocks(push, &aes::Aes256::new_from_slice(key).expect("a key")),
        n => panic!("no fixsliced model for an AES key of {n} bytes"),
    };
    assert!(
        pushed > 0,
        "the fixsliced schedule of a {}-bit key yielded no needle",
        key.len() * 8
    );
}

/// On a CPU without AES-NI, ring and AWS-LC keep an AES key in the schedule of their portable
/// code: vpaes's (with SSSE3) or the no-hardware one (without), which share nothing with the
/// FIPS-197 round keys. Both choose it the same way and build it with the same routines (ring
/// 0.17.14 `src/aead/aes/vp.rs` `vpaes_set_encrypt_key`, `fallback.rs`
/// `aes_nohw_set_encrypt_key`; AWS-LC `crypto/fipsmodule/aes/aes.c` `AES_set_encrypt_key`:
/// hardware, else vpaes, else no-hardware), so AWS-LC's `AES_set_encrypt_key` on this CPU gives
/// the schedule both hold (ring has no AES-192; AWS-LC's routines take all three lengths).
/// Each 16-byte block of it with at least ten distinct byte values is a needle.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn provider_schedule(push: &mut dyn FnMut(&'static str, &[u8]), key: &[u8]) {
    let bits: u32 = match key.len() {
        16 => 128,
        24 => 192,
        32 => 256,
        n => panic!("no vpaes / no-hardware model for an AES key of {n} bytes"),
    };
    // SAFETY: `AES_KEY` is plain data; all zeros is a valid value.
    let mut schedule: aws_lc_sys::AES_KEY = unsafe { std::mem::zeroed() };
    // SAFETY: `key` holds `bits / 8` bytes and `schedule` is a valid `AES_KEY` to write.
    let made = unsafe { aws_lc_sys::AES_set_encrypt_key(key.as_ptr(), bits, &mut schedule) };
    assert_eq!(made, 0, "AES_set_encrypt_key for a {bits}-bit key");
    // SAFETY: `schedule` is initialised (zeroed, then written by AWS-LC); read as bytes only.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut schedule as *mut aws_lc_sys::AES_KEY).cast::<u8>(),
            std::mem::size_of::<aws_lc_sys::AES_KEY>(),
        )
    };
    let mut pushed = 0;
    for (i, block) in bytes.as_chunks::<16>().0.iter().enumerate() {
        let mut seen = [false; 256];
        for &b in block {
            seen[usize::from(b)] = true;
        }
        if seen.iter().filter(|&&s| s).count() < 10 {
            continue;
        }
        let form: &'static str = Box::leak(
            format!("portable AES schedule (ring / AWS-LC: vpaes or no-hardware), block {i}")
                .into_boxed_str(),
        );
        push(form, block);
        pushed += 1;
    }
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned byte of `schedule`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    assert!(
        pushed > 0,
        "the vpaes / no-hardware schedule of a {bits}-bit key yielded no needle"
    );
}
