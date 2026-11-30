#!/usr/bin/env bash
# The tests of conf/sec-9-ccs-after-handshake (a forged DTLS 1.2 ChangeCipherSpec; FORWARD TSN
# entries repeated for one stream), for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/sec-9-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/sec-9-tests.log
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
# Defect 1: the forged ChangeCipherSpec.
t -p rtci-dtls --lib conn::forged_change_cipher_spec_test::a_forged_change_cipher_spec_does_not_end_an_established_association
t -p rtci-dtls --lib conn::forged_change_cipher_spec_test::with_connection_ids_a_forged_change_cipher_spec_does_not_end_the_association
t -p rtci-dtls --lib conn::forged_change_cipher_spec_test::a_forged_change_cipher_spec_does_not_stop_connection_id_migration
t -p rtci-dtls --lib conn::forged_change_cipher_spec_test::after_a_resumed_handshake_a_forged_change_cipher_spec_does_not_end_the_association
t -p rtci-dtls --lib conn::forged_change_cipher_spec_test::a_forged_change_cipher_spec_during_the_handshake_is_discarded
t -p rtci-dtls --lib crypto::crypto_record_test::every_content_type_is_authenticated_by_every_record_cipher
# Neighbours that must stay green.
t -p rtci-dtls --lib conn::conn_test::test_change_cipher_spec_
t -p rtci-dtls --lib endpoint::tests::a_plaintext_record_cannot_close_an_established_connection
t -p rtci-dtls --lib conn::connection_id_test::records_without_the_negotiated_connection_id_are_discarded
t -p rtci-dtls --lib conn::connection_id_test::a_dtls12_association_follows_its_peer_only_for_a_newer_authentic_record
# Defect 2: FORWARD TSN / I-FORWARD-TSN entries repeated for one stream.
t -p rtci-sctp --lib forward_tsn_duplicate_entries_test::a_forward_tsn_naming_a_stream_many_times_is_applied_once_as_its_largest_entry
t -p rtci-sctp --lib forward_tsn_duplicate_entries_test::an_i_forward_tsn_naming_a_stream_many_times_is_applied_once_per_stream_and_flag
t -p rtci-sctp --lib forward_tsn_duplicate_entries_test::forward_tsn_entries_reduce_to_the_largest_per_stream_in_serial_order
t -p rtci-sctp --lib forward_tsn_unseen_stream_test::
t -p rtci-sctp --lib pr_sctp_misbehaviour_test::
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
