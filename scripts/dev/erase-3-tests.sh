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
#   aarch64-linux  the same tests for aarch64-unknown-linux-gnu under qemu-user (ubuntu: installs
#              the cross linker and qemu-user; built without a provider, so no C is cross-compiled)
#
# Runs every test of the groups named in the current tree, all of them even when one fails,
# and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
if [ $# -eq 0 ]; then
    sed -n '2,17p' "$0" >&2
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
    grep -E '^running|^test |test result|panicked|^KEY STACK|^RECORD DEPTH|^KEY SETUP' "$one" || tail -n 30 "$one"
    if [ "$rc" -ne 0 ]; then
        status=1
        tail -n 40 "$one"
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
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
