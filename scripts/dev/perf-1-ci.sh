#!/usr/bin/env bash
# CI groups of conf/perf-1-gate-and-hot-paths, round 12 (each NEEDS-CI command stays short):
#
#   bash scripts/dev/perf-1-ci.sh bundle1|bundle2   head + mutations, SCTP cost tests (VERDICT lines)
#   bash scripts/dev/perf-1-ci.sh crate             rtci-sctp with the counts printed, then the workspace
#
# HEAD is the code head the mutations were cut on (this script's commit changes no code).
set -uo pipefail
HEAD=a0fdfe5698526cd22f015d68612cb088b7dc2c8b
B1=(
    75005c2161fb66074d89de754a2e100b9bd0e2be # covered-product-5
    7aa6d13d52ec1e12a2ede0145335a33baeb86689 # deferred-rescan-5 (new)
    e657edd871ce946a20ab42885ac713b4f4049fd2 # drain-listed-5
    209372766d41739dca4fe29bdfbfccab936d04d5 # earliest-walk-5
    c3ff1aae1829f715bcc129ed3cbea833e16d6b8a # every-collect-5 (new)
    87726bd60a90540283776e052ff0f3448b77f46f # every-release-scan-5 (new)
    121ac42d1044bb908e24e94292e668c5e8579fb8 # fast-gather-walk-5
    8c0e603a23c02309a62489cff570a4ced13dc518 # forward-every-stream-5
    ebc485810219011df52ad089ae237ac4c6b04071 # gap-walk-5
    375f8b97005a9f0d02b4a002461bb8bb4f86896f # generations-listed-5
    e8f09338d241f5290d774a4cd9dbe26375b89694 # held-rescan-5
    f6933748e7fb4b296b50ea446a49aeb495c1b46f # incoming-all-markers-5 (new)
    b7659dc4010af1abdc0af480fd4539d3ee30f9f0 # merge-listed-5
)
B2=(
    b7ce5d19f28371233af4d9f8b989c8c29e38b0d1 # miss-walk-5
    0b61f57760923679dc5249bd32c2ef4b7b02a174 # offer-walk-5
    f1a1fe3e9ce5e8e03e97d01ba02e7b68c45c92e3 # renege-all-5
    c70737056e9e729d075cc5c4354b23753024fbae # renege-from-top-5
    cfe56f50dfd749f44b781fe7b56afbd9037cdb91 # renumber-walk-5
    33b8745bd9561ad560c01b2a02384aaeb58f7865 # reset-all-streams-5
    83b41aedc1bac076fcb215982a3e738a197a742b # reset-names-listed-5
    29769e23f459aab5ee943cd5c9dc52435046da32 # retire-walk-5
    80356c9f2741323a5f33e49de98b59c5fe9bf81b # retransmit-walk-5
    0649b9a9cb81822b4e567d00213eec75a76861c9 # skipped-pass-5
    cc13205b520e856ce5304207fe1339bbef1c82ee # tsn-shift-5
    97648435bcec653d46ab7eca21e622052cacc52d # unordered-ssn-renumbered-5
    b38553c83c96fa1dc062b0e330fba2980e79267f # walk-acked-5
)
here=$(cd "$(dirname "$0")/../.." && pwd)
tests='bash '"$here"'/scripts/dev/perf-1-tests.sh sctp-cost'
case "${1:-}" in
bundle1) bash "$here/scripts/dev/run-at-commits.sh" "$tests" "$HEAD" "${B1[@]}" ;;
bundle2) bash "$here/scripts/dev/run-at-commits.sh" "$tests" "$HEAD" "${B2[@]}" ;;
crate)
    cargo test -p rtci-sctp --no-fail-fast -- --nocapture 2>&1 |
        grep -E 'accepted difference|lines of the base left out|test result|FAILED|panicked|numbering steps|messages walked|reset work units'
    cargo test --workspace --no-fail-fast
    ;;
*) sed -n '2,7p' "$0" >&2; exit 2 ;;
esac
