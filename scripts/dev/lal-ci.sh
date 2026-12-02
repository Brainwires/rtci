#!/usr/bin/env bash
# The CI of fix/lost-address-and-loss (PLAN S1, S2):
#
#   bash scripts/dev/lal-ci.sh tests   # the branch's new tests in the current tree
#   bash scripts/dev/lal-ci.sh mut     # the mutation bundle: the head and mut/lost-address-v2-1..6
#   bash scripts/dev/lal-ci.sh nomwait # the nomination-wait mutation pair
#   bash scripts/dev/lal-ci.sh call    # the 5 % loss call twin over 40 seeds, engine logs on failure
#
# `mut` runs the lost-address tests at the branch head and at each mutation commit through
# scripts/dev/run-at-commits.sh. The head must pass; each mutant must fail (see
# handoff/lost-address-and-loss.md for which test each one breaks):
#
#   mut/lost-address-v2-1  TURN links through a lost address left       RFC8656-8-2, RFC8445-5.1.1.4-3
#   mut/lost-address-v2-2  the release from a lost address retransmitted RFC8656-8-2
#   mut/lost-address-v2-3  server-reflexive probes of it go on          RFC8445-5.1.1.4-2/-3
#   mut/lost-address-v2-4  its ICE-TCP listeners go on                  RFC8445-5.1.1.4-3
#   mut/lost-address-v2-5  no withdrawal after a rollback               RFC9429-5.7-7
#   mut/lost-address-v2-6  PeerDriver un-retires its socket at rollback  RFC9429-5.7-7
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)

lost() {
    cargo test -p rtci --test lost_address_rtc && cargo test -p rtci-stream-driver --features peer,runtime-mock --test engine_gathering
}

case "${1:-}" in
tests)
    status=0
    lost || status=1
    cargo test -p rtci --test lossy_link_rtc2rtc a_call_over_five_percent_loss -- --nocapture || status=1
    exit $status
    ;;
mut)
    git fetch --quiet origin 'refs/heads/mut/lost-address-v2-*:refs/remotes/origin/mut/lost-address-v2-*'
    # Each target's failing tests once (`FAILS <target>: ...`), so that a commit's verdict
    # shows which test broke and where, for the engine and the driver separately.
    "$here/run-at-commits.sh" \
        'f() { n=$1; shift; cargo test "$@" --no-fail-fast >/tmp/lal-$n.log 2>&1; r=$?; echo "FAILS $n: $(grep -E "^test .* FAILED$" /tmp/lal-$n.log | sort -u | tr "\n" " ") $(grep -E "panicked at" /tmp/lal-$n.log | sed "s/.*panicked at //" | sort -u | tr "\n" " ")"; grep -E "^test result" /tmp/lal-$n.log | sed "s/^/$n /"; return $r; }; f engine -p rtci --test lost_address_rtc; a=$?; f driver -p rtci-stream-driver --features peer,runtime-mock --test engine_gathering; b=$?; [ $a -eq 0 ] && [ $b -eq 0 ]' \
        HEAD origin/mut/lost-address-v2-1 origin/mut/lost-address-v2-2 origin/mut/lost-address-v2-3 \
        origin/mut/lost-address-v2-4 origin/mut/lost-address-v2-5 origin/mut/lost-address-v2-6
    ;;
nomwait)
    # RFC8838-14-1 / RFC8445-8.1.1-2: the head passes, mut/nomination-wait-1 fails both tests.
    git fetch --quiet origin 'refs/heads/mut/nomination-wait-1:refs/remotes/origin/mut/nomination-wait-1'
    "$here/run-at-commits.sh" 'cargo test -p rtci-ice --lib -- agent_nomination_wait_test agent_trickle_test' \
        HEAD origin/mut/nomination-wait-1
    ;;
call)
    LOSSY_LINK_SEEDS=0..40 RUST_LOG=${RUST_LOG:-rtci_ice=info,rtci::peer_connection=info} \
        cargo test -p rtci --test lossy_link_rtc2rtc a_call_over_five_percent_loss -- --nocapture
    ;;
*)
    sed -n '2,18p' "$0" >&2
    exit 2
    ;;
esac
