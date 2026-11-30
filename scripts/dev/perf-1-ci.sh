#!/usr/bin/env bash
# CI groups of conf/perf-1-gate-and-hot-paths, round 11 (each NEEDS-CI command stays short):
#
#   bash scripts/dev/perf-1-ci.sh bundle1|bundle2   head + mutations, SCTP cost tests (VERDICT lines)
#   bash scripts/dev/perf-1-ci.sh crate             rtci-sctp with the counts printed, then the workspace
#
# HEAD is the code head the mutations were cut on (this script's commit changes no code).
set -uo pipefail
HEAD=f95e907a50d451fdebc5b48f3a076b3113a847f1
B1=(
    ab38e433e9c9a0bed116c4327f6f86c09a7d8ba5 # covered-product-4
    3518de9b4a969e1d782112ed6804c81370d42f38 # drain-listed-4
    1a8d8bb9bf802a7384e6890f74c87c6568a9f029 # earliest-walk-4
    bfad8f9a708453055fef3864843b34d63f6bcd4d # fast-gather-walk-4
    1f0c86aa136fb3ac10d16214bbc7776c55b17b68 # forward-every-stream-4
    c85c285039b11865bfb8c272609a67390d2d24ab # fresh-ignored-4
    f72881bffde345cb8b203f1d3f208b76256d44a2 # gap-walk-4
    c084919c5fdb6c7f98bb1755542c51afa2990fa0 # generations-listed-4
    0008ec720e41b827e1c29dc349e752db73c1cf7f # held-rescan-4
    fe32c50af27e3bfcff873e74119e9dd7e8ef8275 # merge-listed-4
    a92f4dfcc7789b487a0c38cde6cd3283edf182d2 # miss-walk-4
    28ce81cbf67b12936220c893bb291ba4e9be6923 # offer-walk-4
)
B2=(
    942e1252e068189996403a5fa126c84e051cd6e5 # renege-all-4
    23c40dc2e5316cb5b43eace9c1630e9e4d8bd7d4 # renege-from-top-4
    7fee1bbeca94f785b7dad2c1fd158d881068ea67 # renumber-walk-4
    8516817efc91ce977874e4f5fafb3a1b54c79956 # reset-all-streams-4
    67797ef42ee826414ea14112edb605fb8808c46b # reset-names-listed-4
    082789bb7422871e5e11f63892c52d29fd15a8a8 # retire-walk-4
    1617a746e2aea2f04baded85b80baed1536ce32a # retransmit-walk-4
    05d128cb1a4882d74cccde6a0dc5e9402e892ab9 # skipped-pass-4
    2fa410b0c415a3e5c9cd48c5262a56ab663449d4 # tsn-shift-4
    06db272865e948197bf4c6446319d48b0e316dfc # unordered-ssn-renumbered-4
    cc86c71fe51accb470cb2f8d5cf4a934eaa770d9 # walk-acked-4
)
here=$(cd "$(dirname "$0")/../.." && pwd)
tests='bash '"$here"'/scripts/dev/perf-1-tests.sh sctp-cost'
case "${1:-}" in
bundle1) bash "$here/scripts/dev/run-at-commits.sh" "$tests" "$HEAD" "${B1[@]}" ;;
bundle2) bash "$here/scripts/dev/run-at-commits.sh" "$tests" "$HEAD" "${B2[@]}" ;;
crate)
    cargo test -p rtci-sctp --no-fail-fast -- --nocapture 2>&1 |
        grep -E 'accepted difference|lines of the base left out|test result|FAILED|panicked|numbering steps|messages walked'
    cargo test --workspace --no-fail-fast
    ;;
*) sed -n '2,7p' "$0" >&2; exit 2 ;;
esac
