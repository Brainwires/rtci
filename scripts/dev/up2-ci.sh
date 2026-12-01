#!/usr/bin/env bash
# The tests of fix/upstream-2 (seven fixes found by comparing with webrtc-rs/rtc), each group
# at the fixed head and at its mutation (`mut/up2-<n>`: that head with the one fix reverted, its
# tests kept). Each pair prints two VERDICT lines through scripts/dev/run-at-commits.sh: the
# head must pass and the mutation fail.
#
#   bash scripts/dev/up2-ci.sh all     # every group, head and mutation
#   bash scripts/dev/up2-ci.sh pair <n> # group n, head and mutation
#   bash scripts/dev/up2-ci.sh <1-7>   # one group's tests in the current tree
#
# The mutation commits do not hold this script, so `all` runs a copy of it from outside the
# tree.
set -uo pipefail

# The head each mutation was made from (the fixes and their tests, nothing after), and the
# mutation. Group 2's pair is later: its endpoint test moved to MTU 128 (171d47c6), so
# mut/up2-2b replaces mut/up2-2 (a0ec9633).
HEADS=(
    ""
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
    171d47c62cc4e916a37b5d126cc837f0ceea1991
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
    12d20923bf743bba31cc5096cc3d54ffa9fc0704
)
MUTATIONS=(
    ""
    0a03d445b776f52882f0bbfa343724a6055322f9 # 1 sctp handler: drained messages
    05db4b107a4958dd916eea12aa75bbd9643b6920 # 2 dtls fragment buffer (mut/up2-2b)
    a3f51c9448ceb224221324455b9bf0155e04bfd0 # 3 ice replayed success response
    42ba22a473f88fa4e9b74974bcf21621c850d3aa # 4 ice mDNS restart / duplicates
    bb7e4ceb014d6228769c4972971136eb281b58e4 # 5 mid after isize::MAX
    5fb58c806459ababadb932952b37127d26324e9b # 6 turn IPv4-mapped server address
    120f16d00d4c19e32ec89e6142b4cfd45c339113 # 7 ogg granule
)

group() {
    case $1 in
    1) cargo test -p rtci --lib -- a_stale_readable_after_a_deferred_reset \
        an_open_whose_read_removes_the_stream ;;
    2) cargo test -p rtci-dtls --lib -- fragment_buffer_robustness_test \
        fragmented_handshake_completes_despite_junk ;;
    3) cargo test -p rtci-ice --lib -- test_a_replayed_success_response_does_not_refresh_consent ;;
    4) cargo test -p rtci-ice --lib -- test_a_restart_cancels_pending_mdns_queries \
        test_a_repeated_mdns_candidate_is_queried_once ;;
    5) cargo test -p rtci --test remote_input_out_of_range ;;
    6) cargo test -p rtci-turn --lib -- test_a_response_from_the_servers_ipv4_mapped_address_is_taken ;;
    7) cargo test -p rtci-media --lib -- test_ogg_writer_timestamps_that_wrap_or_go_back ;;
    *)
        sed -n '2,10p' "$0" >&2
        return 2
        ;;
    esac
}

pairs() {
    root=$(git rev-parse --show-toplevel) || exit 2
    copy=$(mktemp "${TMPDIR:-/tmp}/up2-ci.XXXXXX") || exit 2
    cp "$0" "$copy"
    for n in "$@"; do
        echo "##### group $n"
        bash "$root/scripts/dev/run-at-commits.sh" "bash $copy $n" "${HEADS[$n]}" \
            "${MUTATIONS[$n]}" | grep -E '^VERDICT|^===|FAILED|panicked'
    done
    rm -f "$copy"
}

case ${1:-all} in
all) pairs 1 2 3 4 5 6 7 ;;
pair) pairs "$2" ;;
*) group "$1" ;;
esac
