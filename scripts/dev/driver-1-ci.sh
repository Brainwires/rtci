#!/usr/bin/env bash
# The CI of conf/driver-1-unified-udp (the unified driver, rtci-stream-driver for 0.6.0):
#
#   bash scripts/dev/driver-1-ci.sh tests   # the branch's tests in the current tree
#   bash scripts/dev/driver-1-ci.sh must    # the mutation bundle of the MUST rows
#
# `must` runs the address selection tests at the branch head and at each mutation commit
# (mut/driver-1-*, the head of the branch when they were made plus one break each) through
# scripts/dev/run-at-commits.sh and prints the VERDICT lines and the tests that failed. The head
# must pass; each mutation must fail the test of its row:
#
#   mut/driver-1-loopback          RFC8445-5.1.1.1-4  rfc8445_5_1_1_1_4_loopback_addresses_are_not_selected
#   mut/driver-1-deprecated-forms  RFC8445-5.1.1.1-5  rfc8445_5_1_1_1_5_v4_compatible_and_site_local_ipv6_are_not_selected
#   mut/driver-1-trackable-2       RFC8445-5.1.1.1-7  rfc8445_5_1_1_1_7_a_temporary_address_hides_the_trackable_ones_of_its_prefix
#   mut/driver-1-link-local-2      RFC8445-5.1.1.1-8  rfc8445_5_1_1_1_8_no_link_local_beside_a_temporary_address
#   mut/driver-1-mode-2            RFC8828-5.2-4, -7  rfc8828_5_2_mode_2_by_default_mode_1_on_request
#   mut/driver-1-turn-route        RFC8828-5.2-2, -3  rfc8828_5_2_2_and_3_mode_2_takes_the_route_towards_the_turn_server
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

tests() {
    local log=${CARGO_TARGET_DIR:-target}/driver-1-tests.log one status=0
    mkdir -p "$(dirname "$log")"
    : >"$log"
    one=${log%.log}.one
    t() {
        echo "=== cargo test $*"
        cargo test "$@" >"$one" 2>&1
        local rc=$?
        cat "$one" >>"$log"
        grep -E '^running|^test |test result|panicked|^Error|^---- |left:|right:' "$one" || tail -n 20 "$one"
        [ "$rc" -eq 0 ] || status=1
    }
    case "$1" in
    all)
        t -p rtci-stream-driver --all-features
        t -p rtci-mdns --lib proto::mdns_resolver_test
        t -p rtci-shared --lib ifaces
        ;;
    must)
        t -p rtci-stream-driver --no-default-features --features peer,runtime-mock --lib selection::tests
        ;;
    *)
        echo "unknown test group $1" >&2
        return 2
        ;;
    esac
    if grep -q '^running 0 tests' "$log" && ! grep -q '^test result: ok. [1-9]' "$log"; then
        echo "a filter matched no test"
        status=1
    fi
    return "$status"
}

case "${1:-}" in
tests)
    tests all
    ;;
must)
    mkdir -p "$root/target"
    out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
    bash "$root/scripts/dev/run-at-commits.sh" "bash '$here/driver-1-ci.sh' tests-must" \
        "$(git -C "$root" rev-parse HEAD)" \
        b35c0c9eed9282a77307a9c20803ed028f4528e7 \
        9b79ad18f497e630734a15221b56eaca69461b67 \
        ba5791b253271303f5e93d9c6369c948cb2d2e03 \
        45e1bbf3390596f993f63696092fb3ddff258e98 \
        c219fad9b892419365ab610dc60521dff93b0313 \
        c50108a98b8d3b7d25cb0fc20ea27329ec725bf8 | tee "$root/target/driver-1-must.txt"
    echo "--- failed tests per commit"
    for log in "$out"/*.log; do
        echo "$(basename "$log" .log): $(grep -E '^test .* \.\.\. FAILED' "$log" | sed -e 's/^test //' -e 's/ \.\.\. FAILED//' | sort -u | tr '\n' ' ')"
    done
    ;;
tests-*)
    tests "${1#tests-}"
    ;;
*)
    sed -n '2,20p' "$0" >&2
    exit 2
    ;;
esac
