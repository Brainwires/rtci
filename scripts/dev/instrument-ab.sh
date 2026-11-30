#!/usr/bin/env bash
# The capacity instrument's merge-point comparison (docs/capacity-instrument.md) of two sides
# measured in one job, on the cells and seeds given: either one tree under two environments, or
# two commits measured by THIS checkout's instrument (as capacity-compare.yml does, for cells it
# does not run).
#
#   scripts/dev/instrument-ab.sh env   '<cells>' <first-last> '<VAR=1 ...>' ['<VAR=1 ...>']
#       base: this tree with the second environment (none by default); head: with the first.
#   scripts/dev/instrument-ab.sh trees '<cells>' <first-last> <base-commit> <head-commit>
#       base and head checked out side by side, this checkout's tests/capacity_instrument.rs,
#       tests/capacity_common and baseline put over each.
#
# The rows go to $INSTR_AB_OUT (default target/instrument-ab): base.log, head.log, and the table,
# comparison.md. Exit status: that of `scripts/capacity-instrument.py compare` (1 when the rule is
# broken), 2 when a side measured no row.
set -euo pipefail

if [ $# -lt 4 ]; then
    sed -n '2,15p' "$0" >&2
    exit 2
fi
mode=$1 cells=$2 seeds=$3
root=$(git rev-parse --show-toplevel)
out=${INSTR_AB_OUT:-$root/target/instrument-ab}
mkdir -p "$out"

measure() { # <tree> <log> [VAR=value ...]
    local tree=$1 log=$2
    shift 2
    (cd "$tree" && env "$@" RTC_INSTR_CELLS="$cells" RTC_INSTR_SEEDS="$seeds" \
        cargo test --release --package rtci --test capacity_instrument -- \
        --ignored --nocapture --exact measure) >"$log"
    local rows
    rows=$(grep -c 'IROW ' "$log" || true)
    echo "$log: $rows rows"
    [ "$rows" -gt 0 ] || { tail -n 40 "$log"; exit 2; }
}

case "$mode" in
env)
    head_env=$4 base_env=${5:-}
    # shellcheck disable=SC2086 # each side's environment is a list of VAR=value words
    measure "$root" "$out/base.log" INSTR_AB_SIDE=base $base_env
    # shellcheck disable=SC2086
    measure "$root" "$out/head.log" INSTR_AB_SIDE=head $head_env
    base_label="this tree ${base_env:-(no setting)}" head_label="this tree $head_env"
    ;;
trees)
    [ $# -eq 5 ] || { echo "trees needs <base-commit> <head-commit>" >&2; exit 2; }
    work=$(mktemp -d "${TMPDIR:-/tmp}/instrument-ab.XXXXXX")
    cleanup() {
        git -C "$root" worktree remove --force "$work/base" >/dev/null 2>&1 || true
        git -C "$root" worktree remove --force "$work/head" >/dev/null 2>&1 || true
        rm -rf "$work"
    }
    trap cleanup EXIT
    for side in base head; do
        commit=$4
        [ "$side" = head ] && commit=$5
        git -C "$root" cat-file -e "$commit^{commit}" 2>/dev/null ||
            git -C "$root" fetch --quiet --no-tags origin "$commit"
        git -C "$root" worktree add --quiet --detach "$work/$side" "$commit"
        rm -rf "$work/$side/tests/capacity_common"
        cp -R "$root/tests/capacity_common" "$work/$side/tests/capacity_common"
        cp "$root/tests/capacity_instrument.rs" "$work/$side/tests/capacity_instrument.rs"
        mkdir -p "$work/$side/tests/fixtures"
        cp "$root/tests/fixtures/capacity-instrument-baseline.tsv" "$work/$side/tests/fixtures/"
        CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target} measure "$work/$side" "$out/$side.log"
    done
    base_label=$4 head_label=$5
    ;;
*)
    echo "mode is env or trees, not $mode" >&2
    exit 2
    ;;
esac

status=0
python3 "$root/scripts/capacity-instrument.py" compare \
    --base "$out/base.log" --base-label "$base_label" \
    --head "$out/head.log" --head-label "$head_label" >"$out/comparison.md" || status=$?
cat "$out/comparison.md"
exit "$status"
