#!/usr/bin/env bash
# Miri and the sanitizers over rtci's tests (roadmap #113, docs/memory-safety.md). The
# memory-safety workflow runs it on a nightly toolchain pinned by date (NIGHTLY there); locally:
#
#   rustup toolchain install <nightly> --component miri,rust-src
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh miri codecs    # sdp, rtcp, shared
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh miri media     # media
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh miri rtp       # rtp, sframe headers, crypto
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh miri chunks    # sctp and stun codecs
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh miri protocols # moq, record, ingest, terminal, whip, turn-ebpf
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh asan           # AddressSanitizer + LSan (x86_64 Linux)
#   RUSTUP_TOOLCHAIN=<nightly> scripts/memory-safety.sh tsan           # ThreadSanitizer (x86_64 Linux)
#
# Miri runs the unit tests of the pure-Rust crates (each test in its own Miri process, in
# parallel, through cargo-nextest, with the `miri` profile of .config/nextest.toml: a test that
# runs past ten minutes is stopped and named). Tests with large loops run fewer rounds under
# `cfg!(miri)`; the few whose size is a bound of the library itself are left out below. It cannot run foreign code, so the tests that reach ring or
# aws-lc-rs (their C and assembly), the operating system's interface tables (rtci-shared's
# `ifaces`) or real sockets are left out by the filters below; the crypto crates' own unsafe
# code (rtci-crypto's erasure helpers, which read dead stack on purpose) is covered by the key
# residue tests instead.
#
# AddressSanitizer (with LeakSanitizer) runs every library crate's unit tests, the stream
# driver's included; the integration tests are left out because the key residue and erasure
# tests measure the stack and the heap the sanitizer reshapes, and so is rtci-crypto's unit test
# of the record paths' stack depth (`record_stack_erasure_tests`) for the same reason. ThreadSanitizer runs the stream
# driver, the threaded part of rtci (tokio worker threads, socket tasks), with the standard
# library rebuilt instrumented (`-Zbuild-std`, as ThreadSanitizer requires).
set -euo pipefail

cd "$(dirname "$0")/.."

HOST=x86_64-unknown-linux-gnu

run() {
    echo "==> $*"
    "$@"
}

miri() {
    # Isolation off: a few tests read the wall clock (`SystemTime`). The engine's own clock is
    # the caller's `Instant`, which Miri's isolated clock would also give.
    export MIRIFLAGS="${MIRIFLAGS:--Zmiri-disable-isolation}"
    run cargo miri setup
    local nextest=(cargo miri nextest run --profile miri --no-fail-fast --no-tests=fail)
    case "$1" in
        codecs)
            # Not the input-limit tests (`test_unmarshal_rejects_*`, `test_unmarshal_*_limit*`,
            # `test_unmarshal_scales_*`) nor the mutated browser offers: they parse inputs at the
            # bounds the library sets (MAX_SDP_SIZE, MAX_SDP_LINES 65,536, the per-section,
            # attribute and format caps) or thousands of mutations, minutes each under Miri and
            # different ones past the 10-minute cut-off on different runners (jobs 147095371659,
            # 147107801793). rtci-sdp forbids unsafe code; its other tests run the parser under Miri.
            run "${nextest[@]}" -p rtci-sdp --lib -E 'not (test(/^description::description_test::test_unmarshal_(rejects_|scales_|[a-z_]*limit)/) | test(=description::browser_test::mutated_browser_offers_never_break_the_parse_and_marshal_fixed_point))'
            run "${nextest[@]}" -p rtci-rtcp --lib
            # Not `ifaces`: the interface tables come from the operating system (ioctl,
            # getifaddrs, GetAdaptersAddresses), which Miri does not provide.
            # Not `stream::stream_test::rfc4571_messages_survive_any_segmentation` either: it cuts
            # each framed message at every boundary, combinatorial work past the 10-minute
            # cut-off under Miri (job 147118191577); the stream module's other tests run.
            run "${nextest[@]}" -p rtci-shared --lib -E 'not (test(/^ifaces::/) | test(=stream::stream_test::rfc4571_messages_survive_any_segmentation))'
            ;;
        media)
            # Its own job: rtci-media alone ran 37 minutes in the codecs group (job on
            # 47962872756). Not the sample builder's tests: they push sequence numbers through
            # long windows and the 16-bit wrap, five of them past the 10-minute cut-off under
            # Miri. rtci-media forbids unsafe code; its other modules run under Miri.
            run "${nextest[@]}" -p rtci-media --lib -E 'not test(/^io::sample_builder::/)'
            ;;
        rtp)
            # Not the four tests of the reordering buffers' bounds: they fill a buffer to a
            # bound the library sets (4096 NAL units, 32 MiB) and every push walks the buffer,
            # tens of millions of steps that cannot shrink with the bound fixed (the H.264 two
            # ran past 25 minutes under Miri). rtci-rtp forbids unsafe code, and the other
            # interleaved_test and rfc7798_test tests run the buffers' code under Miri.
            local bounds=(
                'test(=codec::h264::interleaved_test::the_buffer_is_bounded_whatever_the_parameters_say)'
                'test(=codec::h264::interleaved_test::the_buffer_holds_the_deint_buf_cap_it_states)'
                'test(=codec::h265::rfc7798_test::the_depacketization_buffer_is_bounded)'
                'test(=codec::h265::rfc7798_test::the_multi_stream_receiver_is_bounded)'
                # Past the 10-minute cut-off as well, different ones on different runners (jobs
                # 147118191572 and 147162377253; 588 to 590 of 593 passing, no Undefined
                # Behavior): the scalability-pattern module, whose tests walk every mode or switch
                # layers over hundreds of pictures; the Dependency Descriptor mutation sweep; and
                # the VP9 payloader test, whose 32,768 payloads check the picture ID's wrap. The
                # descriptor's and VP9's other tests run the same parsers and writers.
                'test(/^codec::svc::svc_pattern_test::/)'
                'test(=codec::dependency_descriptor::dependency_descriptor_test::mutated_descriptors_never_panic_and_round_trip)'
                'test(=codec::vp9::vp9_test::test_vp9_payloader_payload)'
            )
            run "${nextest[@]}" -p rtci-rtp --lib -E "not ($(IFS='|'; echo "${bounds[*]}"))"
            # The header codec (RFC 9605 section 4.3) and its vectors; the AEAD and the key
            # schedule call the crypto provider.
            run "${nextest[@]}" -p rtci-sframe --lib -E 'test(/^header/)'
            # The provider-neutral types (Secret, the constant-time comparison) and the erased
            # stack's plumbing; the providers call ring's C.
            run "${nextest[@]}" -p rtci-crypto --lib -E 'test(/^(tests|erased_stack)::/)'
            ;;
        chunks)
            # The chunk and parameter codecs and the packet framing (RFC 9260 section 3); the
            # association runs the cookie HMAC on the provider.
            run "${nextest[@]}" -p rtci-sctp --lib -E 'test(/^(chunk|param|packet)::/)'
            # The attribute codecs (RFC 8489 section 14); MESSAGE-INTEGRITY and the long-term
            # credentials call the provider.
            run "${nextest[@]}" -p rtci-stun --lib -E 'test(/^(addr|xoraddr|error_code|textattrs|uattrs|uri|fingerprint|attributes)::/)'
            ;;
        protocols)
            # Pure-Rust v1.5.0 protocol & service crates: MoQ (#![no_std]+alloc), recorder
            # codecs/muxers/captions/HLS (skipping directory-fsync file-sink tests and the
            # 10k-step differential oracle test), ingest parsers, terminal fabric, WHIP/WHEP,
            # and TURN eBPF ABI/rewrite reference math.
            run "${nextest[@]}" -p rtci-moq --no-default-features --lib
            run "${nextest[@]}" -p rtci-record --lib -E 'not (test(/^lean_oracle_test::/) | test(=recorder::tests::file_segment_sink_writes_atomically_without_leftover_tmp) | test(=recorder::tests::streaming_recorder_crash_recovery_preserves_flushed_gops_webm_and_fmp4) | test(=recorder::tests::streaming_recorder_normal_rotation_and_seal_matches_audit_sha256))'
            run "${nextest[@]}" -p rtci-ingest --lib
            run "${nextest[@]}" -p rtci-terminal --lib -E 'not test(/^lean_oracle_test::/)'
            run "${nextest[@]}" -p rtci-whip --lib
            run "${nextest[@]}" -p rtci-turn-ebpf --lib -E 'not test(/^lean_oracle_test::/)'
            ;;
        *)
            echo "miri: unknown group '$1' (codecs, media, rtp, chunks, protocols)"
            exit 2
            ;;
    esac
}

sanitizer_flags() {
    # The sanitizer instruments rtci's Rust code and its Rust dependencies for the target; build
    # scripts and proc macros (built for the host without `--target`'s flags) stay plain.
    export RUSTFLAGS="-Zsanitizer=$1 -Cforce-frame-pointers=yes"
    export RUSTDOCFLAGS="-Zsanitizer=$1"
    export CARGO_INCREMENTAL=0
}

case "${1:-}" in
    miri)
        miri "${2:-}"
        ;;
    asan)
        sanitizer_flags address
        export ASAN_OPTIONS="${ASAN_OPTIONS:-detect_leaks=1}"
        # Cover every library crate in the workspace, including the four crates holding 86.2% of
        # rtci's unsafe sites: rtci-c (C11/C++ FFI), rtci-video, rtci-capture, and rtci-turn-ebpf.
        run cargo test --no-fail-fast --target "$HOST" --lib \
            -p rtci -p rtci-audio -p rtci-c -p rtci-crypto -p rtci-datachannel -p rtci-dtls \
            -p rtci-ice -p rtci-ingest -p rtci-interceptor -p rtci-mdns -p rtci-media \
            -p rtci-moq -p rtci-record -p rtci-rtcp -p rtci-rtp -p rtci-sctp -p rtci-sdp \
            -p rtci-sframe -p rtci-sfu -p rtci-shared -p rtci-simnet -p rtci-srtp -p rtci-stun \
            -p rtci-terminal -p rtci-turn -p rtci-turn-ebpf -p rtci-whip -p rtci-stream-driver \
            -- --skip record_stack_erasure_tests
        # rtci-video: engine + pure-Rust VP8 + dynamically loaded codec backends (no C toolchain or
        # system libs required at build time; `av1` is omitted here because rav1d 1.1.0 has a known
        # per-frame leak tracked in rav1d#1522 that trips LSan).
        run cargo test --no-fail-fast --target "$HOST" --lib -p rtci-video \
            --features engine,vp8,libvpx,dav1d,vaapi,nvcodec
        # rtci-capture: synthetic patterns + pure-Rust pixel conversion + SIMD crop/resize scaling
        # (no X11/PipeWire/V4L2 system libraries required on CI).
        run cargo test --no-fail-fast --target "$HOST" --lib -p rtci-capture \
            --features synthetic,convert,scale
        ;;
    tsan)
        sanitizer_flags thread
        # The suppressions cover races ordered by the kernel (epoll) that TSan cannot see, each
        # with its reason in the file; none in rtci's code.
        export TSAN_OPTIONS="${TSAN_OPTIONS:-halt_on_error=1:second_deadlock_stack=1:suppressions=$(pwd)/scripts/tsan-suppressions.txt}"
        # The four test targets' required features (examples/stream-driver/Cargo.toml):
        # task needs peer + runtime-mock, runtimes peer + runtime-tokio + runtime-smol, loopback
        # runtime-tokio, shard needs shard (`ShardPool` concurrency).
        # Address-space randomisation off for the test processes (setarch -R): with the high
        # mmap entropy some kernels use (vm.mmap_rnd_bits=32), TSan aborts at start with
        # "incompatible memory layout" (self-hosted runner linux-x64-3, job 147208599846).
        norand=()
        if command -v setarch >/dev/null 2>&1 && setarch "$(uname -m)" -R true 2>/dev/null; then
            norand=(setarch "$(uname -m)" -R)
        fi
        run ${norand[@]+"${norand[@]}"} cargo test --no-fail-fast -Zbuild-std --target "$HOST" -p rtci-stream-driver \
            --features peer,runtime-mock,runtime-tokio,runtime-smol,shard \
            --lib --test task --test runtimes --test loopback --test shard
        run ${norand[@]+"${norand[@]}"} cargo test --no-fail-fast -Zbuild-std --target "$HOST" -p rtci-turn \
            --features tls --lib
        run ${norand[@]+"${norand[@]}"} cargo test --no-fail-fast -Zbuild-std --target "$HOST" \
            -p rtci-sfu -p rtci-audio --lib
        ;;
    *)
        sed -n '2,25p' "$0"
        exit 2
        ;;
esac
