#!/usr/bin/env bash
# The tests of conf/erase-2-provider-level (provider-level key erasure without a per-packet
# overwrite: AWS-LC HMAC-SHA1 in place, the AWS-LC AES record-number mask, AArch64 hardware AES,
# rtci-ring's ChaCha20-Poly1305), for its mutation bundles:
#
#   bash scripts/dev/erase-2-tests.sh bundle <head sha> <mutation sha> ...
#
# which runs scripts/dev/run-at-commits.sh with this script at every commit and exits 1 unless
# the head's VERDICT is pass and every mutation's is fail (run-at-commits.sh itself exits 0
# whatever the verdicts). `bundle-qemu64` does the same with the qemu64 mode at every commit.
#
# Modes (first argument):
#   (none)        the bundle below, optimised builds.
#   residue       the SRTP and DTLS key residue measurements and the depth probe, unoptimised and
#                 optimised, with the default toolchain (the `key_residue` CI job's matrix).
#   residue-1.89  the same with rustc 1.89, the workspace's rust-version (installed if missing).
#   qemu64        the portable pass under `qemu-x86_64 -cpu qemu64` (no SSSE3 / SSE4 / AES-NI /
#                 CLMUL / SHA): scripts/dev/portable-residue.sh, ubuntu-22.04 only.
#
# Runs every step in the current tree (whatever commit is checked out), all of them even when one
# fails, and exits 1 when any failed or when a filter matched no test. Optimised builds
# (`--release`), as the record overwrites are sized for them; both providers.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/erase-2-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
here=$(cd "$(dirname "$0")" && pwd)
mode=${1:-}
case "$mode" in
    bundle | bundle-qemu64)
        shift
        [ "$#" -ge 1 ] || { echo "usage: $0 $mode <head sha> [<mutation sha> ...]" >&2; exit 2; }
        inner=
        [ "$mode" = bundle-qemu64 ] && inner=qemu64
        head=$1
        shift
        verdicts=$(mktemp)
        bash "$here/run-at-commits.sh" "bash $here/erase-2-tests.sh $inner" "$head" "$@" | tee "$verdicts"
        rc=0
        if ! grep -q "^VERDICT $head pass" "$verdicts"; then
            echo "BUNDLE: the head $head did not pass"
            rc=1
        fi
        for mutation in "$@"; do
            if ! grep -q "^VERDICT $mutation fail" "$verdicts"; then
                echo "BUNDLE: the mutation $mutation was not caught"
                rc=1
            fi
        done
        [ "$rc" -eq 0 ] && echo "BUNDLE: head passed, every mutation caught"
        exit "$rc"
        ;;
    qemu64)
        exec bash "$here/portable-residue.sh" 'qemu64|aes,pclmulqdq,sha,avx,ssse3,vaes,vpclmulqdq'
        ;;
    residue | residue-1.89 | "") ;;
    *)
        echo "unknown mode $mode" >&2
        exit 2
        ;;
esac
toolchain=
if [ "$mode" = residue-1.89 ]; then
    rustup toolchain install 1.89 --profile minimal >/dev/null 2>&1 || true
    toolchain=+1.89
fi
build=--release
t() {
    echo "=== cargo $toolchain test $build $*"
    cargo $toolchain test $build "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^running|^test |test result|panicked|AARCH64 AES|RECORD DEPTH|INVENTORY|TOO SHALLOW|^FORM ' "$one" | head -200 || tail -n 40 "$one"
    [ "$rc" -eq 0 ] || status=1
}
f=crypto-aws-lc-rs
if [ -n "$mode" ]; then
    for build in "" --release; do
        t -p rtci-crypto --features "$f" --lib record_stack_erasure_tests -- --nocapture
        t -p rtci-srtp --features "$f" --test key_residue -- --nocapture
        t -p rtci-dtls --features "$f" --test key_residue -- --nocapture
    done
    if grep -q '^running 0 tests' "$log"; then
        echo "a filter matched no test"
        status=1
    fi
    exit "$status"
fi
# The depth probe (every overwrite still covers its path), the key-derivation erasure and, on
# AArch64, the hardware-AES assertion (`rustcrypto_aes_hardware_on_aarch64`).
t -p rtci-crypto --features "$f" --lib record_stack_erasure_tests -- --nocapture
# HMAC-SHA1 of both providers against RFC 2202, keyed objects reused.
t -p rtci-crypto --features "$f" --test hmac_sha1_vectors
t -p rtci-crypto --features "$f" --test cross_provider
t -p rtci-crypto --features "$f,test-support" --test conformance
# The heap: nothing left in freed memory by either provider.
t -p rtci-srtp --features "$f" --test key_schedule_erasure
t -p rtci-srtp --features "$f" --test key_erasure
# The stack residue measurements, every step, both providers.
t -p rtci-srtp --features "$f" --test key_residue -- --nocapture
t -p rtci-dtls --features "$f" --test key_residue -- --nocapture
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
