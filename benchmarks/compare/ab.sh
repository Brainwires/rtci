#!/usr/bin/env bash
# Same-job interleaved A/B benchmark harness for rtci (M0).
#
# Builds `bench-rtci` for a base git ref (default: v0.6.13) and the checked-out head in the
# same job with isolated target directories, builds pinned reference stacks (str0m, webrtc-rs),
# runs interleaved A/B rounds via `ab.py`, and optionally compares criterion engine
# micro-benchmarks (`RTCI/...`) via `scripts/bench-compare.sh`.
#
# Usage:
#   benchmarks/compare/ab.sh [--base REF] [--profile ab|quick] [--runs N]
#                            [--scenarios LIST] [--refs str0m,webrtc-rs]
#                            [--out DIR] [--check-base|--no-check-base]
#                            [--require-beat-base] [--check-targets] [--micro]
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(git -C "$HERE" rev-parse --show-toplevel)
BIN="$HERE/build/bin"

base_ref=v0.6.13
profile=ab
runs=""
scenarios=""
refs=str0m,webrtc-rs
out=""
check_base=1
require_beat_base=0
check_targets=0
micro=0

while [ $# -gt 0 ]; do
	case "$1" in
	--base) base_ref=$2; shift 2 ;;
	--profile) profile=$2; shift 2 ;;
	--runs) runs=$2; shift 2 ;;
	--scenarios) scenarios=$2; shift 2 ;;
	--refs) refs=$2; shift 2 ;;
	--out) out=$2; shift 2 ;;
	--check-base) check_base=1; shift ;;
	--no-check-base) check_base=0; shift ;;
	--require-beat-base) require_beat_base=1; shift ;;
	--check-targets) check_targets=1; shift ;;
	--micro) micro=1; shift ;;
	*)
		sed -n '2,15p' "$0" >&2
		exit 2
		;;
	esac
done

mkdir -p "$BIN"
if [ -z "$out" ]; then
	out="$HERE/results/ab-$(date -u +%Y%m%dT%H%M%SZ)"
fi
mkdir -p "$out"

if ! base_sha=$(git -C "$ROOT" rev-parse --verify --quiet "$base_ref^{commit}"); then
	git -C "$ROOT" fetch --no-tags --depth=1 origin "$base_ref"
	base_sha=$(git -C "$ROOT" rev-parse FETCH_HEAD)
fi
head_label=$(git -C "$ROOT" describe --always --dirty --tags)
base_label="$base_ref ($(git -C "$ROOT" rev-parse --short "$base_sha"))"

base_dir=${RUNNER_TEMP:-${TMPDIR:-/tmp}}/rtci-ab-base-$$
git -C "$ROOT" worktree remove --force "$base_dir" 2>/dev/null || rm -rf "$base_dir"
git -C "$ROOT" worktree add --detach "$base_dir" "$base_sha" >/dev/null
cleanup() {
	git -C "$ROOT" worktree remove --force "$base_dir" 2>/dev/null || rm -rf "$base_dir" || true
}
trap cleanup EXIT

echo "== building bench-rtci-base ($base_label)" >&2
RTCI_BENCH_REV="$base_label" \
	CARGO_TARGET_DIR="$base_dir/benchmarks/compare/rtci/target" \
	cargo build --release --manifest-path "$base_dir/benchmarks/compare/rtci/Cargo.toml"
cp "$base_dir/benchmarks/compare/rtci/target/release/bench-rtci" "$BIN/bench-rtci-base"

echo "== building bench-rtci-head ($head_label)" >&2
RTCI_BENCH_REV="$head_label" \
	cargo build --release --manifest-path "$HERE/rtci/Cargo.toml"
cp "$HERE/rtci/target/release/bench-rtci" "$BIN/bench-rtci-head"

if [ -n "$refs" ]; then
	IFS=',' read -r -a ref_list <<<"$refs"
	"$HERE/run.sh" build "${ref_list[@]}"
fi

ab_args=(
	--bin-dir "$BIN"
	--profile "$profile"
	--refs "$refs"
	--base-label "$base_label"
	--head-label "$head_label"
	--out "$out"
)
[ -n "$runs" ] && ab_args+=(--runs "$runs")
[ -n "$scenarios" ] && ab_args+=(--scenarios "$scenarios")
if [ "$check_base" -eq 1 ]; then
	ab_args+=(--check-base)
else
	ab_args+=(--no-check-base)
fi
[ "$require_beat_base" -eq 1 ] && ab_args+=(--require-beat-base)
[ "$check_targets" -eq 1 ] && ab_args+=(--check-targets)

ab_rc=0
python3 "$HERE/ab.py" "${ab_args[@]}" || ab_rc=$?

micro_rc=0
if [ "$micro" -eq 1 ]; then
	echo "== running same-job criterion micro-benchmarks (rtci:peer_connection)" >&2
	mkdir -p "$out/micro"
	BENCH_ROUNDS=${BENCH_ROUNDS:-3} \
		BENCH_OUT="$out/micro" \
		GITHUB_STEP_SUMMARY="$out/micro/summary.md" \
		"$ROOT/scripts/bench-compare.sh" "$base_sha" rtci:peer_connection || micro_rc=$?
	if [ -f "$out/micro/summary.md" ]; then
		{
			echo ""
			echo "## Engine micro-benchmarks (rtci:peer_connection)"
			echo ""
			cat "$out/micro/summary.md"
		} >>"$out/ab-report.md"
	fi
fi

if [ "$ab_rc" -ne 0 ] || [ "$micro_rc" -ne 0 ]; then
	exit 1
fi
