#!/usr/bin/env bash
# DIAGNOSTIC (exp/fec-19-q1000, not for merge): why the FlexFEC default froze video in
# cap/paced/gap300/up/q1000/rl0 (capacity-compare 46361759550: freeze over 2 s 1 -> 26 of 100).
# 1. Seeds 1-100 of the cell on the base tree and on this tree (FlexFEC on by default): the
#    IROW rows, and the seeds whose freeze is over 2 s here and not on the base.
# 2. The 100 ms timeline (ITRACE) of the first such seed: base, head, and head under toggles
#    (keep_rtx, no_probe_fill, fec_target_off, no_r1, no_flexfec).
#
#   bash scripts/dev/fec19-q1000.sh <base-commit>
set -uo pipefail
[ $# -eq 1 ] || { sed -n '2,9p' "$0" >&2; exit 2; }
root=$(git rev-parse --show-toplevel)
cell=cap/paced/gap300/up/q1000/rl0
out=${Q1000_OUT:-$root/target/fec19-q1000}
mkdir -p "$out"
instr() { # <tree> <target-dir> <seeds> <trace 0|1> [VAR=1]
    local tree=$1 target=$2 seeds=$3 trace=$4
    shift 4
    (cd "$tree" && env "$@" CARGO_TARGET_DIR="$target" RTC_INSTR_CELLS=$cell RTC_INSTR_SEEDS=$seeds \
        $( [ "$trace" = 1 ] && echo RTC_INSTR_TRACE=1 RTC_INSTR_THREADS=1 ) \
        cargo test --release -p rtci --test capacity_instrument -- --ignored --nocapture --exact measure 2>&1 \
        | grep -E '^(ITRACE|IROW)')
}
work=$(mktemp -d "${TMPDIR:-/tmp}/fec19-q1000.XXXXXX")
cleanup() { git -C "$root" worktree remove --force "$work/base" >/dev/null 2>&1 || true; rm -rf "$work"; }
trap cleanup EXIT
git -C "$root" cat-file -e "$1^{commit}" 2>/dev/null || git -C "$root" fetch --quiet --no-tags origin "$1"
git -C "$root" worktree add --quiet --detach "$work/base" "$1"
rm -rf "$work/base/tests/capacity_common"
cp -R "$root/tests/capacity_common" "$work/base/tests/capacity_common"
cp "$root/tests/capacity_instrument.rs" "$work/base/tests/"
mkdir -p "$work/base/tests/fixtures"
cp "$root/tests/fixtures/capacity-instrument-baseline.tsv" "$work/base/tests/fixtures/"
bt=${CARGO_TARGET_DIR:-$root/target}-base
ht=${CARGO_TARGET_DIR:-$root/target}
echo "######## scan"
instr "$work/base" "$bt" 1-100 0 | sed 's/^/base /' | tee "$out/base-scan.log"
instr "$root" "$ht" 1-100 0 | sed 's/^/head /' | tee "$out/head-scan.log"
freeze() { grep -o "seed=$2 .*" "$1" | grep -o ' freeze=[0-9.]*' | head -1 | cut -d= -f2; }
seed=""
for s in $(seq 1 100); do
    h=$(freeze "$out/head-scan.log" "$s"); b=$(freeze "$out/base-scan.log" "$s")
    [ -n "$h" ] && [ -n "$b" ] || continue
    if awk -v h="$h" -v b="$b" 'BEGIN{exit !(h>2 && b<=2)}'; then
        echo "FREEZES-HERE-ONLY seed=$s head=$h base=$b"
        [ -z "$seed" ] && seed=$s
    fi
done
[ -n "$seed" ] || { echo "no seed freezes here only"; exit 1; }
echo "######## timeline seed $seed"
instr "$work/base" "$bt" "$seed-$seed" 1 | sed 's/^/base /'
instr "$root" "$ht" "$seed-$seed" 1 | sed 's/^/head /'
instr "$root" "$ht" "$seed-$seed" 1 RTC_DIAG_KEEP_RTX=1 | sed 's/^/keep_rtx /'
instr "$root" "$ht" "$seed-$seed" 1 RTC_DIAG_NO_PROBE_FILL=1 | sed 's/^/no_probe_fill /'
instr "$root" "$ht" "$seed-$seed" 1 RTC_DIAG_FEC_TARGET_OFF=1 | sed 's/^/fec_target_off /'
instr "$root" "$ht" "$seed-$seed" 1 RTC_DIAG_NO_R1=1 | sed 's/^/no_r1 /'
instr "$root" "$ht" "$seed-$seed" 1 RTC_DIAG_NO_FLEXFEC=1 | sed 's/^/no_flexfec /'
