#!/usr/bin/env bash
# The tests of conf/perf-1-gate-and-hot-paths (bench names and the gate, SRTP send digest, NACK
# responder expiry, SCTP reassembly and Gap Ack Block cost), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/perf-1-tests.sh' <head> <mutation> ...
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/perf-1-tests.sh sctp-cost' <failing-first>
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test. With the
# argument `sctp-cost`, only the SCTP worst-case tests (the failing-first branch has nothing
# else of the branch).
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/perf-1-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E -A2 '^running|^test |test result|panicked|assertion|placement units|steps \(bound|steps for|reset work units|stream visits|send-side work units|renege lookups|offer visits|messages walked|numbering steps|accepted difference|lines of the base left out' "$one" || tail -n 20 "$one"
    if grep -q '^running 0 tests' "$one" && ! grep -q '^running [1-9]' "$one"; then
        echo "a filter matched no test: $*"
        status=1
    fi
    [ "$rc" -eq 0 ] || status=1
}
py() {
    echo "=== python3 $*"
    python3 "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^(Ran|OK|FAILED)|^(FAIL|ERROR):|::error::|benchmark names' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}

# SCTP: out-of-order fragments and repeated Gap Ack Blocks (review S1, S2).
# --nocapture: each prints its measured count against its bound, on every commit.
t -p rtci-sctp --lib reassembly_cost_test:: -- --nocapture
t -p rtci-sctp --lib sack_gap_cost_test:: -- --nocapture
t -p rtci-sctp --lib part_candidate_cost_test:: -- --nocapture
t -p rtci-sctp --lib queue::aug_tree::
t -p rtci-sctp --lib queue::recent_tsns::
# Batch A: the receiver's TSNs above a gap (payload queue) and the Gap Ack Blocks per SACK.
t -p rtci-sctp --lib gap_report_cost_test:: -- --nocapture
t -p rtci-sctp --lib queue::tsn_ranges::
# Batch B: the peer's RE-CONFIG requests (stream lists, DATA held for a reset).
t -p rtci-sctp --lib reconfig_cost_test:: -- --nocapture
t -p rtci-sctp --lib association::held_reset::
# Item 3: a FORWARD TSN visits the streams it changes; the drift guard with its accepted rule.
t -p rtci-sctp --lib forward_tsn_cost_test:: -- --nocapture
t -p rtci-sctp --lib drift_test:: -- --nocapture --test-threads=1
# Batch C: the send side per SACK and per retransmission; the zero window renege's search.
t -p rtci-sctp --lib send_cost_test:: -- --nocapture
t -p rtci-sctp --lib further_cost_test:: -- --nocapture
# Round 11: the messages of a stream reset numbered at the head, against numbering at once.
t -p rtci-sctp --lib queue::pending_queue::tests::numbering_as_messages_reach_the_head
# Round 12: the resets of an Incoming SSN Reset Request for every stream as one group, against
# a marker on each stream; the reset requests' neighbours.
t -p rtci-sctp --lib queue::pending_queue::tests::a_group_of_resets_leaves
t -p rtci-sctp --lib reconfig_test::
t -p rtci-sctp --lib stream_reset_test::
t -p rtci-sctp --lib stream_reconfig_test::
t -p rtci-sctp --lib reset_answer_test::
t -p rtci-sctp --lib sack_gap_cost_test::
t -p rtci-sctp --lib sack_validation_test::
if [ "${1:-}" = sctp-cost ]; then
    exit "$status"
fi
# Their neighbours: the reassembly queue, partial delivery, interleaving, SACK validation.
t -p rtci-sctp --lib queue::
t -p rtci-sctp --lib partial_delivery_test::
t -p rtci-sctp --lib interleaving_test::
t -p rtci-sctp --lib sack_validation_test::
t -p rtci-sctp --lib forward_tsn_duplicate_entries_test::
t -p rtci-sctp --lib zero_window_renege_test::

# Bench names and the gate (review G1, G2).
py scripts/test_bench_compare.py
py scripts/test_check_bench_names.py
py scripts/check-bench-names.py

# SRTP: a packet sent again told by its tag (review H1).
t -p rtci-srtp --lib context::send_index_test::
t -p rtci-srtp --lib context::srtp_test::test_encrypt_refuses_a_used_packet_index
t -p rtci-srtp --lib context::keying_test::
t -p rtci-srtp --lib context::cryptex_test::

# NACK responder expiry (review H2) and the responder's integration tests.
t -p rtci-interceptor --lib nack::responder::tests::
t -p rtci-interceptor --test nack_repeat_repairs
t -p rtci-interceptor --test nack_rtx_red

exit "$status"
