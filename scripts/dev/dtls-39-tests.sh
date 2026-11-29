#!/usr/bin/env bash
# The tests of conf/dtls-39-old-and-new-association, for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/dtls-39-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/dtls-39-tests.log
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
t -p rtci --test dtls_old_and_new_association data_sent_on_the_old_association_while_the_new_one_forms_is_delivered
t -p rtci --lib previous_association_test::records_of_the_replaced_association_are_read_while_the_new_handshake_runs
t -p rtci --lib previous_association_test::once_the_new_handshake_completes_the_replaced_association_is_closed
t -p rtci --lib previous_association_test::the_replaced_association_is_kept_no_longer_than_its_bound
t -p rtci --lib previous_association_test::on_a_shared_udp_five_tuple_each_association_reads_its_own_records
t -p rtci --lib previous_association_test::on_a_tcp_connection_the_records_before_the_new_handshake_are_the_old_associations
t -p rtci --lib previous_association_path::tests::on_a_tcp_connection_the_order_tells_the_associations_apart
t -p rtci --lib previous_association_path::tests::on_a_tcp_connection_the_replaced_association_sends_only_before_the_new_one
t -p rtci --lib previous_association_path::tests::on_a_shared_udp_five_tuple_the_records_tell_the_associations_apart
t -p rtci --lib previous_association_path::tests::a_record_in_the_clear_is_told_from_a_protected_one
t -p rtci --test dtls_old_and_new_association on_the_previous_addresses_data_sent_on_the_old_association_is_delivered
t -p rtci --test dtls_old_and_new_association without_an_ice_restart_data_sent_on_the_old_association_is_delivered
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
