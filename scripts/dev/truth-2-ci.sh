#!/usr/bin/env bash
# truth-2 mutation pairs, run in one CI job per group (agent-test.yml), to keep each dispatched
# command short. For every pair: the head (this checkout's HEAD) and the mutation branch, each
# running the test the audit row names. Prints run-at-commits.sh's VERDICT lines, then the
# failing test names of each commit.
#
#   scripts/dev/truth-2-ci.sh <group>      groups: dtls, sctp, df, d23 (the RFC8446-D.2-3 pairs alone), ecdsa (RFC8446-C.3-1:
#   the ecdsa-rfc6979 feature's checks, then its mutation pair), rfc9846 (the RFC 9846 delta), keyshare
#   (RFC9846-4.3.8-1), fix3 (the three pairs whose test the third agent fixed: RFC9260-6.9-7,
#   RFC9846-4.7.3-1, RFC9846-6.1-1), all
set -uo pipefail
group=${1:-all}
root=$(git rev-parse --show-toplevel) || exit 2
head=$(git -C "$root" rev-parse HEAD) || exit 2

# crate | test | mutation branch [| integration test target; empty: the crate's --lib tests]
pairs_dtls=(
  "rtci-dtls|an_empty_protected_handshake_or_alert_record_is_an_unexpected_message|empty-record"
  "rtci-dtls|a_handshake_message_whose_fragments_span_a_key_change_is_an_unexpected_message|span-key-change"
  "rtci-dtls|the_handshake_survives_a_small_mtu|epoch-per-message"
  "rtci-dtls|a_stateless_server_ignores_0rtt_records|stateless-0rtt"
  "rtci-dtls|a_client_hello_with_status_request_v2_is_served_as_without|status-request-v2"
  "rtci-dtls|a_dtls_1_3_client_hello_in_a_renegotiation_leaves_the_association_dtls_1_2|renegotiation"
  "rtci-dtls|obsolete_groups_are_neither_offered_nor_negotiated|obsolete-group"
  "rtci-dtls|a_client_refuses_a_version_it_does_not_take_and_does_not_try_another|client-version-alert"
  "rtci-dtls|the_version_is_negotiated_between_dtls_1_2_and_1_3|server-ignores-supported-versions"
  "rtci-dtls|the_version_is_negotiated_between_dtls_1_2_and_1_3|server-1-3-unoffered"
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-2"
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-endpoint"
  "rtci-dtls|a_server_offers_a_sha1_signed_certificate_only_when_nothing_else_will_do|sha1-first-2"
)
pairs_sctp=(
  "rtci-sctp|the_last_chunk_sent_may_cross_the_window_by_less_than_a_packet|rule-b-2"
)
pairs_df=(
  "rtci|fragments_made_before_a_reduction_leave_without_df_and_new_ones_with_it|pre-reduction-df-4|sctp_rfc_defaults_rtc2rtc"
)
pairs_d23=(
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-2"
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-endpoint"
)
pairs_rfc9846=(
  "rtci-dtls|a_dtls_1_3_client_hello_with_another_legacy_version_is_a_protocol_version|9846-ch-legacy-endpoint"
  "rtci-dtls|a_dtls_1_3_client_hello_with_another_legacy_version_is_a_protocol_version|9846-ch-legacy-association"
  "rtci-dtls|a_server_hello_or_retry_request_with_another_legacy_version_is_a_protocol_version|9846-sh-legacy"
  "rtci-dtls|the_version_is_negotiated_between_dtls_1_2_and_1_3|client-version-from-legacy"
  "rtci-dtls|the_default_configuration_negotiates_dtls_1_3|9846-trailing-byte"
  "rtci-dtls|an_extension_with_data_after_its_structure_is_a_decode_error|9846-ee-server-name"
  "rtci-dtls|groups_are_listed_once_and_key_shares_are_fresh_per_connection|9846-duplicate-group"
  "rtci-dtls|no_post_handshake_authentication_after_an_external_psk_handshake|9846-external-psk-pha"
  "rtci-dtls|no_second_update_request_before_the_peers_key_update|9846-key-update-gate-2"
  "rtci-dtls|a_close_notify_is_sent_at_level_warning|9846-close-notify-level-2"
  "rtci-dtls|data_after_a_user_canceled_is_read_until_the_close_notify|9846-user-canceled"
)
pairs_keyshare=(
  "rtci-dtls|groups_are_listed_once_and_key_shares_are_fresh_per_connection|9846-key-share-reuse"
)
pairs_fix3=(
  "rtci|fragments_made_before_a_reduction_leave_without_df_and_new_ones_with_it|pre-reduction-df-4|sctp_rfc_defaults_rtc2rtc"
  "rtci-dtls|no_second_update_request_before_the_peers_key_update|9846-key-update-gate-2"
  "rtci-dtls|a_close_notify_is_sent_at_level_warning|9846-close-notify-level-2"
)
pairs_ecdsa=(
  "rtci|deterministic_ecdsa_signs_the_certificate_key_by_rfc_6979|rfc6979-hedged"
)
if [ "$group" = ecdsa ]; then
  # The feature's own checks first, as cargo.yml's ecdsa_rfc6979 job runs them.
  step() { echo "STEP $*"; if ( cd "$root" && "$@" ) >"$root/target/ecdsa-step.log" 2>&1; then echo "  pass"; else echo "  FAIL"; grep -E '^test .* FAILED|panicked at|^error' "$root/target/ecdsa-step.log" | head -n 5; fi; }
  mkdir -p "$root/target"
  step cargo test -p rtci-crypto --features ecdsa-rfc6979 --lib rfc6979
  step cargo test -p rtci-crypto --no-default-features --features crypto-aws-lc-rs,ecdsa-rfc6979 --lib rfc6979
  step cargo test -p rtci-crypto --lib rfc6979
  step cargo check -p rtci --lib
  step sh -c '! cargo tree -p rtci -e normal,build -i p256 2>/dev/null | grep -q p256'
  step cargo test -p rtci --test dtls_deterministic_ecdsa_rtc2rtc
  step cargo test -p rtci --test behaviour_profiles
fi
case $group in
  rfc9846) pairs=("${pairs_rfc9846[@]}") ;;
  keyshare) pairs=("${pairs_keyshare[@]}") ;;
  fix3) pairs=("${pairs_fix3[@]}") ;;
  ecdsa) pairs=("${pairs_ecdsa[@]}") ;;
  d23) pairs=("${pairs_d23[@]}") ;;
  dtls) pairs=("${pairs_dtls[@]}") ;;
  sctp) pairs=("${pairs_sctp[@]}") ;;
  df) pairs=("${pairs_df[@]}") ;;
  all) pairs=("${pairs_dtls[@]}" "${pairs_sctp[@]}" "${pairs_df[@]}" "${pairs_ecdsa[@]}" "${pairs_rfc9846[@]}" "${pairs_keyshare[@]}") ;;
  *) echo "unknown group $group" >&2; exit 2 ;;
esac

out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
export RUN_AT_OUT=$out
for pair in "${pairs[@]}"; do
  IFS='|' read -r crate test mutation target <<<"$pair"
  if [ -n "${target:-}" ]; then kind="--test $target"; else kind="--lib"; fi
  git -C "$root" fetch --quiet --no-tags origin "mut/truth-2-$mutation" || { echo "PAIR $mutation: no branch"; continue; }
  mut=$(git -C "$root" rev-parse FETCH_HEAD)
  echo "PAIR $mutation test=$test head=$head mut=$mut"
  "$root/scripts/dev/run-at-commits.sh" "cargo test -p $crate $kind -- $test 2>&1 | tail -n 40; exit \${PIPESTATUS[0]}" "$head" "$mut" \
    | grep -E '^VERDICT'
  for sha in "$head" "$mut"; do
    failed=$(grep -E -A2 '^test .* FAILED|panicked at|^Error: ' "$out/$sha.log" 2>/dev/null | head -n 8 | tr '\n' ' ')
    echo "  $sha: ${failed:-no failure}"
  done
done
