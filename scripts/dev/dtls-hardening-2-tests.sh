#!/usr/bin/env bash
# The tests of fix/dtls-hardening-2 (S13 a-d), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/dtls-hardening-2-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/dtls-hardening-2-tests.log
mkdir -p "$(dirname "$log")"
: >"$log"
status=0
one=${log%.log}.one
t() {
    echo "=== cargo test $*"
    cargo test "$@" >"$one" 2>&1
    local rc=$?
    cat "$one" >>"$log"
    grep -E '^running|^test |test result|panicked' "$one" || tail -n 20 "$one"
    [ "$rc" -eq 0 ] || status=1
}
t -p rtci-dtls --lib fragment_buffer_robustness_test::shedding_goes_past_empty_messages_to_bytes
t -p rtci-dtls --lib reassembly_bound_test::gapped_fragments_cost_work_in_proportion_to_their_number -- --nocapture
t -p rtci-dtls --lib reassembly_bound_test::the_ranges_between_fragments_count_toward_what_is_held
t -p rtci-dtls --lib reassembly_robustness_test::a_forged_fragment_of_the_next_message_does_not_keep_the_genuine_one_out
t -p rtci-dtls --lib reassembly_robustness_test::records_trimmed_from_reassembly_are_sent_again
t -p rtci-dtls --lib rfc8446_conformance_test::a_discarded_handshake_message_is_not_acknowledged
t -p rtci-dtls --lib reliability_test::a_partial_flight_is_acknowledged_and_only_the_rest_is_sent_again
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
