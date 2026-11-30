#!/usr/bin/env bash
# conf/truth-4-unchecked-sdp-sctp-ice: the mutation bundles, one group per CI run (agent-test.yml).
#
#   scripts/dev/truth-4-ci.sh <s1|s2|s3>
#
# Each group runs its tests at the commit the group's mutations were made on (expected: pass)
# and at each mutation commit (expected: fail), through scripts/dev/run-at-commits.sh, then
# prints the VERDICT lines and, for every commit, the names of the tests that failed.
set -uo pipefail

root=$(git rev-parse --show-toplevel) || exit 2
out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
export RUN_AT_OUT=$out

t() { printf -- '--test %s ' "$@"; }
case "${1:-}" in
s1) # SDP: RFC8842-3.1-4 (renewal by offer/answer), RFC8839-5.6-2 (ice2 only when listed)
    cmd="cargo test -p rtci $(t srtp_automatic_rekeying_rtc2rtc jsep_selected_pair_sdp jsep_default_candidate)"
    commits="de8eed810d7d18c99abc8cc358dd58bccaa61842 5412e6a03519ad01c7874520f5dbf0957e497f12
79fc09479ff89e389b4b830bb559914aa7aef2e9" ;;
s2) # SDP: RFC7714-7.2-1 (no padding-only probe packets with the setting off)
    cmd="cargo test -p rtci-interceptor $(t probe_cluster_padding) && cargo test -p rtci --lib behaviour_profile"
    commits="5992ce9add1a676759892cf2a4c0de4ebe06ebbb 4eabf33ffbc192bf0b36457a214c74a4c3e8c898" ;;
s3) # ICE: RFC8489-6.2.2-6 (a passive candidate never connects back to answer)
    cmd="cargo test -p rtci $(t ice_tcp_streams_rtc2rtc)"
    commits="6c5a1f33617db440410d7639b87cad05590757d3 508846ea3e233687184ef37ce18ce3117daa1b0f" ;;
*)
    sed -n '2,8p' "$0" >&2
    exit 2 ;;
esac

# shellcheck disable=SC2086
"$root/scripts/dev/run-at-commits.sh" "$cmd" $commits | tee "$out.verdicts"
status=${PIPESTATUS[0]}
echo "--- failing tests per commit"
for c in $commits; do
    failed=$(grep -hE '^test .* \.\.\. FAILED$|^---- .* stdout ----$' "$out/$c.log" 2>/dev/null \
        | sed -E 's/^test (.*) \.\.\. FAILED$/\1/; s/^---- (.*) stdout ----$/\1/' | sort -u | tr '\n' ' ')
    echo "FAILED-AT $c: ${failed:-none}"
done
exit "$status"
