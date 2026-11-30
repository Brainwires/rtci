#!/usr/bin/env bash
# conf/driver-rows: the driver rows' tests and mutation, one group per CI run (agent-test.yml).
#
#   scripts/dev/drows-ci.sh <mdns-route|new>
#
# mdns-route: RFC6762-6.2-1, the multi-homed mDNS test at the head the mutation was cut from
#   (expected: pass) and at mut/drows-mdns-route (an IPv4 record's message sent by no named
#   interface; expected: fail).
# new: the two driver tests this branch adds (RFC6762-11-1, RFC8445-19.1-1), at that head
#   (expected: pass).
# Runs through scripts/dev/run-at-commits.sh and prints the VERDICT lines, then the failing
# tests per commit.
set -uo pipefail

root=$(git rev-parse --show-toplevel) || exit 2
out=${RUN_AT_OUT:-$root/target/run-at-commits-out}
export RUN_AT_OUT=$out

head=8aa0045f242ae2fd800cd10264b3c6d375c32557
case "${1:-}" in
mdns-route)
    cmd="cargo test -p rtci-stream-driver --features runtime-mock --test mdns_virtual_time a_multi_homed_driver_answers_for_each_name_on_the_interface_of_its_address"
    commits="$head 02378d92077014ba8ce65d99a2cc0f92baf18028" ;;
new)
    cmd="cargo test -p rtci-stream-driver --test sockets the_mdns_socket_sends_with_hop_limit_255 && cargo test -p rtci-stream-driver --features runtime-mock --test virtual_time the_driver_gathers_only_on_the_addresses_it_is_given"
    commits="$head" ;;
*)
    sed -n '2,12p' "$0" >&2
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
