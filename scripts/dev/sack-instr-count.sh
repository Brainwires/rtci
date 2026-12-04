#!/usr/bin/env bash
# The instructions one SCTP SACK costs in the SACK benches of rtci-sctp/benches/bench.rs
# (`SCTP/sack-overlapping-blocks/{1000,4000}-x300`, `SCTP/sack-duplicate-tsns/{1000,4000}-x300`),
# counted by callgrind (deterministic, unlike a timer), at each commit given. A bench the gate
# measures slower with the same instructions per SACK moved with code or data layout, not work.
#
#   bash scripts/dev/sack-instr-count.sh <base-commit> <head-commit> [<commit> ...]
#
# Linux (valgrind; installed with apt when missing). Each commit is checked out in a worktree of
# its own, scripts/dev/sack_instr.rs of THIS checkout is put in it as an example of rtci-sctp and
# built in the bench profile with the feature `bench`, so every commit runs the same driver. Each
# bench runs under callgrind twice, handling its SACK $SACK_INSTR_LOW (50) and $SACK_INSTR_HIGH
# (150) times; the difference over the extra SACKs is the cost of one SACK repeated, the fixture
# and the first SACK cancelling out. Prints, per commit and bench:
#
#   INSTR <sha> <bench> <instructions per SACK>
#   CACHE <sha> <bench> <callgrind's simulated cache misses per SACK: I1mr D1mr D1mw ILmr DLmr DLmw>
#
# and for each commit after the first, per bench, `RATIO <bench> <sha>/<base sha> <ratio>`.
#
# SACK_INSTR_ANNOTATE=1 also prints, per commit, the [profile.*] sections of the workspace and
# rtci-sctp manifests, the resolved dependencies of rtci-sctp (`DEP <sha> <name> <version>`), and
# for overlapping-blocks/1000 the top $SACK_INSTR_TOP (25) functions of the 150-SACK run by
# self and by inclusive instructions (`ANNOTATE <sha> self|inclusive <line of callgrind_annotate>`),
# so that base and head can be compared function by function (for the first bench of the list).
set -euo pipefail

if [ $# -lt 2 ]; then
    sed -n '2,25p' "$0" >&2
    exit 2
fi
root=$(git rev-parse --show-toplevel)
low=${SACK_INSTR_LOW:-50}
high=${SACK_INSTR_HIGH:-150}
[ "$high" -gt "$low" ] || { echo "SACK_INSTR_HIGH must exceed SACK_INSTR_LOW" >&2; exit 2; }

if ! command -v valgrind >/dev/null; then
    sudo apt-get update -qq && sudo apt-get install -y -qq valgrind >/dev/null
fi
valgrind --version

work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/sack-instr.XXXXXX")
cleanup() {
    for tree in "$work"/tree-*; do
        [ -d "$tree" ] && git -C "$root" worktree remove --force "$tree" >/dev/null 2>&1
    done
    rm -rf "$work"
}
trap cleanup EXIT
# One target directory for every tree: the dependencies are built once.
target=${CARGO_TARGET_DIR:-$root/target}
unset CARGO_TARGET_DIR

# SACK_INSTR_BENCHES picks others, e.g. "part-messages-idata:16384" (one whole bench call per
# iteration; low and high then 1 and 3 are enough).
benches=${SACK_INSTR_BENCHES:-"overlapping-blocks:1000 overlapping-blocks:4000 duplicate-tsns:1000 duplicate-tsns:4000"}
# The bench's name for a driver case.
bench_name() { # <kind> <n>
    case $1 in
        part-messages-*) echo "SCTP/part-candidate-messages/${1#part-messages-}-$2" ;;
        *) echo "SCTP/sack-$1/$2-x300" ;;
    esac
}
results=$work/results
: >"$results"

# Callgrind's totals of one run as "event=count" words.
totals() { # <callgrind out file>
    awk '/^events:/ { n = split($0, e, " ") } /^(totals|summary):/ { for (i = 2; i <= NF; i++) printf "%s=%s ", e[i], $i; exit }' "$1"
}
event() { # <name> <totals words>
    local word
    for word in $2; do
        [ "${word%%=*}" = "$1" ] && { echo "${word#*=}"; return; }
    done
    echo 0
}

shas=()
for commit in "$@"; do
    git -C "$root" cat-file -e "$commit^{commit}" 2>/dev/null ||
        git -C "$root" fetch --quiet --no-tags --depth=1 origin "$commit"
    sha=$(git -C "$root" rev-parse --verify "$commit^{commit}" 2>/dev/null ||
        git -C "$root" rev-parse FETCH_HEAD)
    shas+=("$sha")
    tree=$work/tree-${sha:0:12}
    [ -d "$tree" ] || git -C "$root" worktree add --quiet --detach "$tree" "$sha"
    cp "$root/scripts/dev/sack_instr.rs" "$tree/rtci-sctp/examples/sack_instr.rs"
    echo "::group::build $sha"
    bin=$(cd "$tree" && CARGO_TARGET_DIR=$target cargo build --profile bench -p rtci-sctp \
        --features bench --example sack_instr --message-format=json-render-diagnostics |
        python3 -c 'import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "sack_instr" and m.get("executable"):
        print(m["executable"])')
    echo "::endgroup::"
    [ -n "$bin" ] || { echo "no sack_instr binary built at $sha" >&2; exit 1; }
    if [ "${SACK_INSTR_ANNOTATE:-0}" = 1 ]; then
        for manifest in Cargo.toml rtci-sctp/Cargo.toml; do
            awk -v s="$sha" -v m="$manifest" '/^\[/ { p = /^\[profile/ } p && NF { print "PROFILE " s " " m ": " $0 }' \
                "$tree/$manifest"
        done
        (cd "$tree" && cargo tree -q -p rtci-sctp --features bench -e normal --prefix none) |
            awk -v s="$sha" '{ print "DEP " s " " $1 " " $2 }' | sort -u
    fi
    # The next tree's build overwrites it in the shared target directory.
    cp "$bin" "$work/bin-$sha"
    for spec in $benches; do
        kind=${spec%%:*} n=${spec#*:}
        name=$(bench_name "$kind" "$n")
        for iters in "$low" "$high"; do
            valgrind --tool=callgrind --cache-sim=yes --callgrind-out-file="$work/cg-$sha-$kind-$n-$iters" \
                "$work/bin-$sha" "$kind" "$n" "$iters" 2>"$work/vg-$sha-$kind-$n-$iters.log" ||
                { tail -n 30 "$work/vg-$sha-$kind-$n-$iters.log" >&2; exit 1; }
        done
        a=$(totals "$work/cg-$sha-$kind-$n-$low") b=$(totals "$work/cg-$sha-$kind-$n-$high")
        per() { echo $((($(event "$1" "$b") - $(event "$1" "$a")) / (high - low))); }
        ir=$(per Ir)
        echo "INSTR $sha $name $ir"
        echo "CACHE $sha $name $(per I1mr) $(per D1mr) $(per D1mw) $(per ILmr) $(per DLmr) $(per DLmw)"
        echo "$sha $name $ir" >>"$results"
        if [ "${SACK_INSTR_ANNOTATE:-0}" = 1 ] && [ "$spec" = "${benches%% *}" ]; then
            for mode in self inclusive; do
                inclusive=no
                [ "$mode" = inclusive ] && inclusive=yes
                callgrind_annotate --show=Ir --sort=Ir --threshold=100 --inclusive=$inclusive \
                    "$work/cg-$sha-$kind-$n-$high" 2>/dev/null |
                    # awk keeps reading to the end: `head` would close the pipe early and
                    # pipefail would end the script with callgrind_annotate's SIGPIPE (141).
                    awk -v top="${SACK_INSTR_TOP:-25}" '$1 ~ /^[0-9,]+$/ && !/PROGRAM TOTALS/ && k++ < top' |
                    sed "s|^|ANNOTATE $sha $mode |"
            done
        fi
    done
done

base=${shas[0]}
for sha in "${shas[@]:1}"; do
    for spec in $benches; do
        name=$(bench_name "${spec%%:*}" "${spec#*:}")
        b=$(awk -v s="$base" -v n="$name" '$1 == s && $2 == n { print $3 }' "$results")
        h=$(awk -v s="$sha" -v n="$name" '$1 == s && $2 == n { print $3 }' "$results")
        echo "RATIO $name ${sha:0:12}/${base:0:12} $(awk -v h="$h" -v b="$b" 'BEGIN { printf "%.4f", (b > 0 ? h / b : 0) }')"
    done
done
