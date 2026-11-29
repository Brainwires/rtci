//! The precondition of the key residue pass on the providers' portable code paths
//! (`key_residue_portable` in `.github/workflows/cargo.yml`).
//!
//! That pass runs the residue measurements under emulated x86-64 CPUs (qemu-user): on
//! ubuntu-latest, `-cpu max` without AES-NI, CLMUL, SHA-NI, VAES and VPCLMULQDQ (AES without
//! AES-NI, GHASH without carry-less multiply, SHA without SHA-NI, AVX2 still present: that
//! image's own dynamic loader executes AVX instructions, `_dl_start` in `elf/rtld.c`, so no
//! process starts there on a CPU without AVX); on ubuntu-22.04, whose glibc is built for the
//! x86-64 baseline, `-cpu Nehalem` (no AES-NI, CLMUL, SHA or AVX) and `-cpu qemu64` (no SSSE3 or
//! SSE4 either). Every provider chooses its code path from CPUID: ring 0.17
//! (`crypto/cpu_intel.c`, which reads no environment variable, so an emulated CPU is the only
//! way to put it on its portable path), AWS-LC (`crypto/fipsmodule/cpucap/cpu_intel.c`, which
//! also honours `OPENSSL_ia32cap`), and RustCrypto's `aes`, `sha1` and `polyval` through
//! `cpufeatures`. The standard library reads the same CPUID, so when it reports none of the
//! instructions the pass names, none of the providers can use them either.
//!
//! `RTCI_EXPECT_PORTABLE_CRYPTO` names the instructions the CPU must NOT have (comma-separated:
//! `aes`, `pclmulqdq`, `sha`, `avx`, `ssse3`, `vaes`, `vpclmulqdq`); without it the test only
//! prints what the CPU has. A pass whose emulation did not take effect fails here instead of
//! measuring the hardware paths a second time.

#[test]
fn the_cpu_lacks_the_instructions_the_portable_pass_names() {
    let expected = std::env::var("RTCI_EXPECT_PORTABLE_CRYPTO").unwrap_or_default();
    #[cfg(target_arch = "x86_64")]
    {
        let has = |name: &str| -> bool {
            match name {
                "aes" => std::arch::is_x86_feature_detected!("aes"),
                "pclmulqdq" => std::arch::is_x86_feature_detected!("pclmulqdq"),
                "sha" => std::arch::is_x86_feature_detected!("sha"),
                "avx" => std::arch::is_x86_feature_detected!("avx"),
                "ssse3" => std::arch::is_x86_feature_detected!("ssse3"),
                "vaes" => std::arch::is_x86_feature_detected!("vaes"),
                "vpclmulqdq" => std::arch::is_x86_feature_detected!("vpclmulqdq"),
                other => {
                    panic!("RTCI_EXPECT_PORTABLE_CRYPTO names an unknown instruction {other:?}")
                }
            }
        };
        let all = [
            "aes",
            "pclmulqdq",
            "sha",
            "avx",
            "ssse3",
            "vaes",
            "vpclmulqdq",
        ];
        let present: Vec<&str> = all.iter().copied().filter(|name| has(name)).collect();
        println!("CPU FEATURES present: {present:?}");
        let wrong: Vec<&str> = expected
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .filter(|name| has(name))
            .collect();
        assert!(
            wrong.is_empty(),
            "the portable pass asked for a CPU without {expected:?}, but it has {wrong:?}: the \
             emulation did not take effect"
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        assert!(
            expected.is_empty(),
            "RTCI_EXPECT_PORTABLE_CRYPTO is checked on x86-64 only (got {expected:?})"
        );
        println!("CPU FEATURES: not checked on this architecture");
    }
}
