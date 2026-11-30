//! The forms an AES key takes in the providers' portable code, on an x86-64 CPU without AES-NI:
//! RustCrypto's fixsliced schedule, ring's / AWS-LC's vpaes schedule, AWS-LC's no-hardware one
//! and ring's no-hardware (compact) one. Shared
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
        // Building the cipher objects leaves copies of their schedules in the dead frames of
        // the crates' own code (the objects are erased; the key set-up's temporaries are not),
        // which a later heap block built over them could carry: overwritten here, a precaution
        // (it was not what run 46374314076 found: those were 32-byte needles matching half a
        // round key of another schedule, settled by whole windows, run 46385817387).
        scrub_below();
    }
}

/// Overwrites 32 KiB of stack below the caller's frame (the RustCrypto key set-up with one
/// block was measured at 5,240 bytes at most; `rtci-crypto` `record_depth`).
#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn scrub_below() {
    let mut area = [0u8; 32 * 1024];
    for byte in area.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusive reference into `area`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::hint::black_box(&mut area);
}

/// Every portable schedule of `key` this module models, whole, with a name: RustCrypto's
/// fixsliced object bytes, and on Linux the providers' (`with_provider_schedules`). For the
/// self-test's key-specificity check. Only on x86-64 without AES-NI.
#[cfg(target_arch = "x86_64")]
pub fn portable_schedules(key: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    use aes::cipher::KeyInit;
    fn bytes_of<T>(value: &T) -> Vec<u8> {
        // SAFETY: as in `rustcrypto_schedule`: the portable arm, written in full.
        unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
        }
        .to_vec()
    }
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut out = vec![(
        "RustCrypto, fixsliced",
        match key.len() {
            16 => bytes_of(&aes::Aes128::new_from_slice(key).expect("a key")),
            24 => bytes_of(&aes::Aes192::new_from_slice(key).expect("a key")),
            32 => bytes_of(&aes::Aes256::new_from_slice(key).expect("a key")),
            n => panic!("an AES key of {n} bytes"),
        },
    )];
    #[cfg(target_os = "linux")]
    with_provider_schedules(key, &mut |family, schedule| {
        out.push((family, schedule.to_vec()))
    });
    out
}

/// On a CPU without AES-NI, RustCrypto's `aes` (the AES-CM payload cipher, the SRTP key
/// derivation and AES-CBC, with either provider) keeps the key in its portable, fixsliced
/// schedule, which shares no 16 bytes with the FIPS-197 round keys: without these needles the
/// search could not see it (the liveness check of `key_residue.rs` failed on the portable pass,
/// run 46318613275; for AES-192 too while only AES-128 and AES-256 were modelled, runs
/// 46327650639 / 46327656694). The schedule is taken from the crate itself, built on this CPU:
/// each window of the object that determines the key, with at least four distinct byte values
/// and not made of 0x00 and 0xff alone, is a needle.
///
/// Which windows determine the key: the schedule holds, per round, the round key as eight
/// 64-bit bit planes (64 bytes; each fixsliced round key is a bijective rearrangement of the
/// FIPS-197 one). The FIPS-197 words satisfy `w[i] = w[i - Nk] ^ f(w[i - 1])`, so any `Nk`
/// consecutive words give back `w[i - Nk] = w[i] ^ f(w[i - 1])` and from there the key: a
/// window of at least `Nk` consecutive words is a bijection of the key, and two different keys
/// never share one. AES-128 (`Nk` = 4): one round key (4 words, 64 bytes). AES-192 (`Nk` = 6)
/// and AES-256 (`Nk` = 8): two consecutive round keys (8 words, 128 bytes). A single round key
/// of a longer key is not enough: AES-256's round keys 0 and 1 are the two halves of the key,
/// and a key one bit away in the other half shares one (run 46385817387). Every copy of a
/// schedule holds these windows, so the larger needles leave no copy unseen; a fragment shorter
/// than a window cannot be told from another key's.
///
/// (Earlier models, each refuted on the portable pass: a filter of ten distinct byte values,
/// as for the other schedules, dropped every block, since the 64-bit fixslice schedule loads
/// the key as four identical blocks before bitslicing, so its bytes take few values (runs
/// 46326618661 / 46326623673); 16-byte blocks carry 32 bits and matched by chance at unaligned
/// offsets in other live schedules (run 46360657980); 32-byte blocks hold four of a round
/// key's eight bit planes and a one-bit neighbour shared some (run 46379543442).)
#[cfg(target_arch = "x86_64")]
fn rustcrypto_schedule(push: &mut dyn FnMut(&'static str, &[u8]), key: &[u8]) {
    use aes::cipher::KeyInit;

    fn add_blocks<T>(push: &mut dyn FnMut(&'static str, &[u8]), value: &T, span: usize) -> usize {
        // SAFETY: called only on a CPU without AES-NI, where `aes` keeps its portable schedule:
        // that arm of its union is the larger (704 bytes for AES-128 against 352, 832 for
        // AES-192 against 416, 960 for AES-256 against 480) and is written in full, and the
        // struct has no padding (the other field is a zero-sized token), so every byte read is
        // initialised.
        let bytes = unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
        };
        let round_keys = bytes.len() / 64;
        let mut pushed = 0;
        for i in 0..=round_keys - span {
            let block = &bytes[i * 64..(i + span) * 64];
            let mut seen = [false; 256];
            for &b in block {
                seen[usize::from(b)] = true;
            }
            let distinct = seen.iter().filter(|&&s| s).count();
            if distinct < 4 || block.iter().all(|&b| b == 0 || b == 0xff) {
                continue;
            }
            let form: &'static str = Box::leak(
                if span == 1 {
                    format!("portable AES schedule (RustCrypto, fixsliced), round key {i}")
                } else {
                    format!(
                        "portable AES schedule (RustCrypto, fixsliced), round keys {i} to {}",
                        i + span - 1
                    )
                }
                .into_boxed_str(),
            );
            push(form, block);
            pushed += 1;
        }
        pushed
    }
    // The cipher objects are dropped here (the `zeroize` feature erases them).
    let pushed = match key.len() {
        16 => add_blocks(push, &aes::Aes128::new_from_slice(key).expect("a key"), 1),
        24 => add_blocks(push, &aes::Aes192::new_from_slice(key).expect("a key"), 2),
        32 => add_blocks(push, &aes::Aes256::new_from_slice(key).expect("a key"), 2),
        n => panic!("no fixsliced model for an AES key of {n} bytes"),
    };
    assert!(
        pushed > 0,
        "the fixsliced schedule of a {}-bit key yielded no needle",
        key.len() * 8
    );
}

/// The window of consecutive round keys that determines an AES key (`Nk` words or more; see
/// `rustcrypto_schedule`): one round key for AES-128, two for AES-192 and AES-256.
fn span_of(key: &[u8]) -> usize {
    if key.len() == 16 { 1 } else { 2 }
}

/// Every window of `span` consecutive `unit`-byte round keys of `schedule` with at least ten
/// distinct byte values, handed to `push` under `family`; returns how many.
fn push_windows(
    push: &mut dyn FnMut(&'static str, &[u8]),
    family: &str,
    schedule: &[u8],
    unit: usize,
    span: usize,
) -> usize {
    let round_keys = schedule.len() / unit;
    let mut pushed = 0;
    for i in 0..=round_keys.saturating_sub(span) {
        let window = &schedule[i * unit..(i + span) * unit];
        let mut seen = [false; 256];
        for &b in window {
            seen[usize::from(b)] = true;
        }
        if seen.iter().filter(|&&s| s).count() < 10 {
            continue;
        }
        let form: &'static str = Box::leak(
            if span == 1 {
                format!("portable AES schedule ({family}), round key {i}")
            } else {
                format!(
                    "portable AES schedule ({family}), round keys {i} to {}",
                    i + span - 1
                )
            }
            .into_boxed_str(),
        );
        push(form, window);
        pushed += 1;
    }
    pushed
}

/// The schedules ring and AWS-LC hold an AES key in on this CPU without AES-NI, each as the
/// bytes of its round keys in order (16 bytes each), handed to `each` with a name: what
/// `provider_schedule` cuts into needles and the self-test checks for key-specificity.
///
/// * AWS-LC's `AES_set_encrypt_key` (`crypto/fipsmodule/aes/aes.c`: hardware, else vpaes, else
///   no-hardware). With SSSE3 that is vpaes, the same assembly as ring's (`vpaes_set_encrypt_key`,
///   ring 0.17.14 `src/aead/aes/vp.rs`): the schedule both providers hold. Without SSSE3 it is
///   AWS-LC's no-hardware code, whose x86-64 build (`OPENSSL_SSE2`) keeps the FIPS-197 round keys
///   unconverted (`aes_nohw_compact_block`: "No conversions needed").
/// * ring's no-hardware schedule (ring 0.17.14 `crypto/fipsmodule/aes/aes_nohw.c`, the fallback
///   ring selects without SSSE3: `src/aead/aes_gcm.rs` `DynKey::new`): it has no `OPENSSL_SSE2`
///   branch, so on 64-bit it keeps every round key in its "compact" form, a fixed bit
///   permutation of the FIPS-197 round key (`aes_nohw_compact_block`, ported in
///   `ring_compact_block`). Not what AWS-LC builds here: the qemu64 leg found no form of ring's
///   live AES-GCM key objects without it (`key_schedule_erasure.rs`, run 46389270411). ring has
///   no AES-192.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn with_provider_schedules(key: &[u8], each: &mut dyn FnMut(&'static str, &[u8])) {
    let (bits, rounds): (u32, usize) = match key.len() {
        16 => (128, 10),
        24 => (192, 12),
        32 => (256, 14),
        n => panic!("no vpaes / no-hardware model for an AES key of {n} bytes"),
    };
    let len = 16 * (rounds + 1);
    // The schedules are held only in these stack arrays, wiped before returning: a heap buffer
    // freed with them inside is what the whole-process search would then find (run
    // 46393871737: a `Vec` of FIPS-197 round keys here, freed unwiped, was found as the master
    // and session keys' round keys in the heap).
    {
        // SAFETY: `AES_KEY` is plain data; all zeros is a valid value.
        let mut schedule: aws_lc_sys::AES_KEY = unsafe { std::mem::zeroed() };
        // SAFETY: `key` holds `bits / 8` bytes and `schedule` is a valid `AES_KEY` to write.
        let made = unsafe { aws_lc_sys::AES_set_encrypt_key(key.as_ptr(), bits, &mut schedule) };
        assert_eq!(made, 0, "AES_set_encrypt_key for a {bits}-bit key");
        // SAFETY: `schedule` is initialised (zeroed, then written by AWS-LC); read as bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                (&mut schedule as *mut aws_lc_sys::AES_KEY).cast::<u8>(),
                std::mem::size_of::<aws_lc_sys::AES_KEY>(),
            )
        };
        each(
            "ring / AWS-LC: vpaes or no-hardware, as AWS-LC builds it here",
            &bytes[..len],
        );
        wipe_bytes(bytes);
    }
    if key.len() != 24 {
        let mut fips = [0u8; 240];
        fips_round_keys(key, &mut fips[..len]);
        let mut compact = [0u8; 240];
        for (out, round_key) in compact[..len]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(fips[..len].as_chunks::<16>().0)
        {
            *out = ring_compact_block(round_key);
        }
        each("ring no-hardware, compact", &compact[..len]);
        wipe_bytes(&mut fips);
        wipe_bytes(&mut compact);
    }
}

fn wipe_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

/// ring's and AWS-LC's portable schedules of `key` (`with_provider_schedules`), each cut into
/// the windows that determine the key (`span_of`) as needles.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn provider_schedule(push: &mut dyn FnMut(&'static str, &[u8]), key: &[u8]) {
    with_provider_schedules(key, &mut |family, schedule| {
        let pushed = push_windows(push, family, schedule, 16, span_of(key));
        assert!(
            pushed > 0,
            "the {family} schedule of a {}-bit key yielded no needle",
            key.len() * 8
        );
    });
}

/// ring 0.17.14 `aes_nohw_compact_block` on a 64-bit little-endian target.
fn ring_compact_block(input: &[u8; 16]) -> [u8; 16] {
    fn delta_swap(a: u64, mask: u64, shift: u32) -> u64 {
        let b = (a ^ (a >> shift)) & mask;
        a ^ b ^ (b << shift)
    }
    fn compact_word(a: u64) -> u64 {
        let a = delta_swap(a, 0x00f0_00f0_00f0_00f0, 4);
        let a = delta_swap(a, 0x0000_ff00_0000_ff00, 8);
        delta_swap(a, 0x0000_0000_ffff_0000, 16)
    }
    let a0 = compact_word(u64::from_le_bytes(input[..8].try_into().expect("8 bytes")));
    let a1 = compact_word(u64::from_le_bytes(input[8..].try_into().expect("8 bytes")));
    let out0 = (a0 & 0x0000_0000_ffff_ffff) | (a1 << 32);
    let out1 = (a1 & 0xffff_ffff_0000_0000) | (a0 >> 32);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&out0.to_le_bytes());
    out[8..].copy_from_slice(&out1.to_le_bytes());
    out
}

/// The FIPS-197 round keys of `key` (section 5.2), in order, 16 bytes each, written into
/// `out` (16 * (Nr + 1) bytes). Stack only: no heap buffer ever holds them.
fn fips_round_keys(key: &[u8], out: &mut [u8]) {
    fn gmul(mut a: u8, mut b: u8) -> u8 {
        let mut p = 0;
        while b != 0 {
            if b & 1 != 0 {
                p ^= a;
            }
            let carry = a & 0x80 != 0;
            a <<= 1;
            if carry {
                a ^= 0x1b;
            }
            b >>= 1;
        }
        p
    }
    fn sbox(x: u8) -> u8 {
        // The multiplicative inverse (x^254; 0 for 0), then the affine map.
        let mut inverse = 1u8;
        for _ in 0..254 {
            inverse = gmul(inverse, x);
        }
        if x == 0 {
            inverse = 0;
        }
        let mut out = 0x63;
        for shift in 0..5 {
            out ^= inverse.rotate_left(shift);
        }
        out
    }
    let nk = key.len() / 4;
    let rounds = nk + 6;
    assert_eq!(out.len(), 16 * (rounds + 1), "room for the round keys");
    out[..key.len()].copy_from_slice(key);
    let mut rcon = 1u8;
    for i in nk..4 * (rounds + 1) {
        let mut t = [0u8; 4];
        t.copy_from_slice(&out[4 * (i - 1)..4 * i]);
        if i % nk == 0 {
            t.rotate_left(1);
            t = t.map(sbox);
            t[0] ^= rcon;
            rcon = gmul(rcon, 2);
        } else if nk > 6 && i % nk == 4 {
            t = t.map(sbox);
        }
        for j in 0..4 {
            out[4 * i + j] = out[4 * (i - nk) + j] ^ t[j];
        }
        wipe_bytes(&mut t);
    }
}
