#!/usr/bin/env bash
# The tests of conf/erase-3-private-crypto-stack (keyed operations on a private stack,
# rtci-crypto/src/key_stack.rs), by group, for agent-test.yml and for its mutation bundles:
#
#   bash scripts/dev/erase-3-tests.sh <group> [<group> ...]
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/erase-3-tests.sh mechanism' <head> <mutation> ...
#
# Groups:
#   mechanism  the private stack's own tests, unoptimised and optimised
#   fallback   the same tests built with --cfg rtci_key_stack_fallback (the overwrite only: what
#              a target without the private stack runs)
#   callsites  the depth probe (ordinary and private stack) and every rtci-crypto test with both
#              providers, unoptimised and optimised: the record paths now run on the private stack
#   residue    the SRTP and DTLS stack measurements and the heap measurements, both providers,
#              unoptimised and optimised
#   residue-aws  the SRTP stack measurement of the AWS-LC provider's packet path alone, optimised
#              (the mutation bundle's residue-level test: with_aws_lc_key_handling_...)
#   soft       the depth probe and the key derivation test with RustCrypto's portable AES
#              (--cfg aes_force_soft)
#   bench      the benchmarks the change moves, compared with ERASE3_BASE (a commit) through
#              scripts/bench-compare.sh with both providers
#   aarch64-linux  the same tests for aarch64-unknown-linux-gnu under qemu-user (ubuntu: installs
#              the cross linker and qemu-user; built without a provider, so no C is cross-compiled)
#
# Runs every test of the groups named in the current tree, all of them even when one fails,
# and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
if [ $# -eq 0 ]; then
    sed -n '2,27p' "$0" >&2
    exit 2
fi
log=${CARGO_TARGET_DIR:-target}/erase-3-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== ${RUSTFLAGS:+RUSTFLAGS=$RUSTFLAGS }cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    case " $* " in
    *" --lib "* | *" --test "*)
        if ! grep -q '^running [1-9]' "$one"; then
            echo "NO TESTS: cargo test $*" | tee -a "$log"
        fi
        ;;
    esac
    grep -a -E '^running|^test |test result|^KEY STACK|^RECORD DEPTH|^KEY SETUP|^INVENTORY|^LEFT|^PRIVATE|^NOTE' "$one" || tail -n 30 "$one"
    # A panic's message is on the lines after "panicked at".
    grep -a -A8 'panicked at' "$one" | grep -a -v -E '^--$|^note: run with'
    if [ "$rc" -ne 0 ]; then
        status=1
        # What a residue measurement found where nothing may be (the first of each kind).
        grep -a -E '^FORM .*\|(Derivation|RecordKey)\|' "$one" | head -n 60
        grep -a -E '^FORM ' "$one" | grep -a -v -E '\|(Derivation|RecordKey|NotKey)\|' | head -n 60
        tail -n 25 "$one"
    fi
}
for group in "$@"; do
    case "$group" in
    mechanism)
        t -p rtci-crypto --features test-support --test key_stack -- --nocapture
        t --release -p rtci-crypto --features test-support --test key_stack -- --nocapture
        ;;
    fallback)
        (
            export RUSTFLAGS="${RUSTFLAGS:-} --cfg rtci_key_stack_fallback"
            export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/fallback
            t -p rtci-crypto --features test-support --test key_stack -- --nocapture
            t --release -p rtci-crypto --features test-support --test key_stack -- --nocapture
            exit "$status"
        ) || status=1
        ;;
    callsites)
        for profile in "" --release; do
            t $profile -p rtci-crypto --features crypto-aws-lc-rs,test-support --lib record_stack_erasure_tests -- --nocapture --test-threads=1
            t $profile -p rtci-crypto --features crypto-aws-lc-rs,test-support
        done
        ;;
    residue)
        for profile in "" --release; do
            t $profile -p rtci-srtp --features crypto-aws-lc-rs --test key_residue -- --nocapture
            t $profile -p rtci-dtls --features crypto-aws-lc-rs --test key_residue -- --nocapture
            t $profile -p rtci-srtp --features crypto-aws-lc-rs --test key_erasure --test key_schedule_erasure
            t $profile -p rtci-sframe --features crypto-aws-lc-rs --test key_erasure
            t $profile -p rtci --test dtls_secret_erasure --test dtls_srtp_keying_material_erasure
            t $profile -p rtci-crypto --features crypto-aws-lc-rs,test-support --test ring_key_object_erasure --test aws_lc_heap_erasure
        done
        ;;
    residue-aws)
        t --release -p rtci-srtp --features crypto-aws-lc-rs --test key_residue with_aws_lc_key_handling -- --nocapture
        ;;
    soft)
        (
            export RUSTFLAGS="${RUSTFLAGS:-} --cfg aes_force_soft"
            export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target}/aes-force-soft
            for profile in "" --release; do
                # The crypto probe and key derivation test only, as the key_residue CI job runs
                # it: the SRTP measurement's needles follow the CPU, not this cfg, so on AES
                # hardware it does not model the forced portable schedule (run 46401916372).
                t $profile -p rtci-crypto --features crypto-aws-lc-rs,test-support --lib record_stack_erasure_tests -- --nocapture --test-threads=1
            done
            exit "$status"
        ) || status=1
        ;;
    bench)
        BENCH_FEATURES=crypto-aws-lc-rs bash scripts/bench-compare.sh "${ERASE3_BASE:?the base commit}" rtci-srtp:bench rtci-dtls:record_protection || status=1
        ;;
    aarch64-linux)
        sudo apt-get update -q >/dev/null && sudo apt-get install -y -q gcc-aarch64-linux-gnu qemu-user >/dev/null || status=1
        rustup target add aarch64-unknown-linux-gnu || status=1
        (
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
            export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu"
            t -p rtci-crypto --no-default-features --features test-support --target aarch64-unknown-linux-gnu --test key_stack -- --nocapture
            t --release -p rtci-crypto --no-default-features --features test-support --target aarch64-unknown-linux-gnu --test key_stack -- --nocapture
            exit "$status"
        ) || status=1
        ;;
    *)
        echo "unknown group: $group" >&2
        exit 2
        ;;
    esac
done
# A run that names test targets must run at least one test in each; a whole-package run also
# starts targets that are empty in this configuration, so only the named ones are checked.
if grep -q '^NO TESTS' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
