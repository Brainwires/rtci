#!/usr/bin/env bash
# The tests of fix/dtls-hardening-3 (S14), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/dtls-hardening-3-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/dtls-hardening-3-tests.log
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
t -p rtci-dtls --lib reassembly_robustness_test::a_forged_repeat_of_the_first_client_hello_does_not_keep_the_second_out
t -p rtci-dtls --lib reassembly_robustness_test::a_forged_repeat_of_the_hello_retry_request_does_not_keep_the_server_hello_out
t -p rtci-dtls --lib reassembly_robustness_test::a_forged_fragment_of_the_next_message_does_not_keep_the_genuine_one_out
t -p rtci-dtls --lib reliability_test::a_repeated_client_hello_draws_the_servers_flight_again
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
