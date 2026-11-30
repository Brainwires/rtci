#!/usr/bin/env bash
# truth-2 mutation pairs, run in one CI job per group (agent-test.yml), to keep each dispatched
# command short. For every pair: the head (this checkout's HEAD) and the mutation branch, each
# running the test the audit row names. Prints run-at-commits.sh's VERDICT lines, then the
# failing test names of each commit.
#
#   scripts/dev/truth-2-ci.sh <group>      groups: dtls, sctp, df, d23 (the RFC8446-D.2-3 pairs alone), all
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
  "rtci|fragments_made_before_a_reduction_leave_without_df_and_new_ones_with_it|pre-reduction-df-2|sctp_rfc_defaults_rtc2rtc"
)
pairs_d23=(
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-2"
  "rtci-dtls|a_server_of_greater_versions_only_answers_protocol_version|server-version-alert-endpoint"
)
case $group in
  d23) pairs=("${pairs_d23[@]}") ;;
  dtls) pairs=("${pairs_dtls[@]}") ;;
  sctp) pairs=("${pairs_sctp[@]}") ;;
  df) pairs=("${pairs_df[@]}") ;;
  all) pairs=("${pairs_dtls[@]}" "${pairs_sctp[@]}" "${pairs_df[@]}") ;;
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
    failed=$(grep -E '^test .* FAILED|panicked at' "$out/$sha.log" 2>/dev/null | head -n 3 | tr '\n' ' ')
    echo "  $sha: ${failed:-no failure}"
  done
done
