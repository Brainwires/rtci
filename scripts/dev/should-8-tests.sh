#!/usr/bin/env bash
# The tests of conf/should-8-pacer-audio-and-fec-probe, for its mutation bundle:
#
#   bash scripts/dev/run-at-commits.sh 'bash $GITHUB_WORKSPACE/scripts/dev/should-8-tests.sh' <head> <mutation> ...
#
# Runs every named test in the current tree (whatever commit is checked out), all of them even
# when one fails, and exits 1 when any failed or when a filter matched no test.
set -uo pipefail
log=${CARGO_TARGET_DIR:-target}/should-8-tests.log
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
# RFC8835-4.1-1
t -p rtci-interceptor --test pacing an_audio_stream_above_its_share_is_held_to_it_and_the_others_get_theirs
t -p rtci-interceptor --test pacing ordinary_audio_within_its_share_is_not_delayed
t -p rtci-interceptor --test pacing audio_is_not_queued_behind_video
# RFC8854-8-3 (all of the file: the RFC 8627 tests are the regression guard)
t -p rtci-interceptor --test fec_probe_fill
# The two governed rows
t -p rtci --lib behaviour_profile
if grep -q '^running 0 tests' "$log"; then
    echo "a filter matched no test"
    status=1
fi
exit "$status"
