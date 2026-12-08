#!/usr/bin/env bash
# Profiles the rtci driver of the comparison harness under `perf record` (issue #121): one
# scenario per run, the same programs and options as the matrix's cells, and for each a folded
# stack file, a flame graph (SVG), perf's own self-time report and the driver's JSON line.
# `profile_summary.py` then splits the samples by component (driver, engine crates, tokio,
# channels, allocator, kernel) and lists the hottest functions.
#
#   profile.sh [--scenarios LIST] [--seconds S] [--frequency HZ] [--call-graph fp|dwarf]
#              [--out DIR] [--keep-data]
#
# Scenarios: throughput (16 KiB), throughput-1k, rtt (200 B), media (1 x 1000 pps x 1200 B),
# forward (1 -> 1), idle (100 pairs), setup. Default: throughput,rtt,media,forward,idle,setup.
# Recording starts after the warm-up (`perf record -D`), so connecting is left out (except for
# setup, which is all connecting).
#
# Needs: Linux perf allowed to sample (kernel.perf_event_paranoid <= 1, or -1 for kernel
# stacks), inferno (`inferno-collapse-perf`, `inferno-flamegraph`), Python 3, and the driver
# built by `run.sh build rtci` (with `-C force-frame-pointers=yes` for `--call-graph fp`, the
# default; `dwarf` needs no frame pointers and records far more). PERF names the perf binary.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${BENCH_RTCI:-$HERE/build/bin/bench-rtci}
PERF=${PERF:-perf}
scenarios=throughput,rtt,media,forward,idle,setup
seconds=10
frequency=999
call_graph=fp
out=$HERE/profile
keep=0

while [ $# -gt 0 ]; do
	case "$1" in
	--scenarios) scenarios=$2; shift 2 ;;
	--seconds) seconds=$2; shift 2 ;;
	--frequency) frequency=$2; shift 2 ;;
	--call-graph) call_graph=$2; shift 2 ;;
	--out) out=$2; shift 2 ;;
	--keep-data) keep=1; shift ;;
	*)
		sed -n '2,19p' "$0"
		exit 2
		;;
	esac
done

case "$scenarios" in *[!a-z0-9,-]*) echo "scenarios is a comma-separated list" >&2; exit 2 ;; esac
case "$seconds$frequency" in *[!0-9]*) echo "seconds and frequency are whole numbers" >&2; exit 2 ;; esac
case "$call_graph" in
fp) graph=(--call-graph fp) ;;
dwarf) graph=(--call-graph "dwarf,16384") ;;
*) echo "call graph: fp or dwarf" >&2; exit 2 ;;
esac
[ -x "$BIN" ] || { echo "no driver at $BIN (run.sh build rtci)" >&2; exit 2; }
mkdir -p "$out"

for s in ${scenarios//,/ }; do
	warmup=2
	case "$s" in
	throughput) args=(throughput --size 16384 --seconds "$seconds") ;;
	throughput-1k) args=(throughput --size 1024 --seconds "$seconds") ;;
	# About 4000 round trips a second at the first run's 250 us; the first 100 are a warm-up.
	rtt) args=(rtt --size 200 --count $((seconds * 4000))); warmup=0 ;;
	media) args=(media --conns 1 --pps 1000 --size 1200 --seconds "$seconds") ;;
	forward) args=(forward --receivers 1 --pps 1000 --size 1200 --seconds "$seconds") ;;
	# 100 pairs connect in well under a second; the idle window starts after the warm-up.
	idle) args=(idle --conns 100 --seconds "$seconds"); warmup=4 ;;
	setup) args=(setup --count 200); warmup=0 ;;
	*) echo "unknown scenario $s" >&2; exit 2 ;;
	esac
	case "$s" in rtt | setup) ;; *) args+=(--warmup "$warmup") ;; esac
	delay_ms=$((warmup * 1000))
	# perf rejects `-D 0` (it prints its usage text and records nothing), so the scenarios
	# without a warm-up (rtt, setup) record from the start without the option.
	delay=()
	[ "$delay_ms" -gt 0 ] && delay=(-D "$delay_ms")
	echo "== $s: bench-rtci ${args[*]} (recording after ${delay_ms} ms)" >&2
	data="$out/$s.perf.data"
	if ! "$PERF" record -F "$frequency" "${graph[@]}" ${delay[@]+"${delay[@]}"} -o "$data" -- \
		"$BIN" "${args[@]}" >"$out/$s.stdout" 2>"$out/$s.stderr"; then
		echo "::warning::$s: the driver or perf failed (see $s.stderr)" >&2
	fi
	grep '^{' "$out/$s.stdout" | tail -n 1 >"$out/$s.json" || true
	cat "$out/$s.json" >&2
	if [ -s "$data" ]; then
		"$PERF" script -i "$data" 2>/dev/null | inferno-collapse-perf --kernel >"$out/$s.folded"
		inferno-flamegraph --title "bench-rtci ${args[*]}" --countname samples \
			<"$out/$s.folded" >"$out/$s.svg" || true
		"$PERF" report -i "$data" --no-children --stdio --percent-limit 0.3 \
			--sort dso,symbol >"$out/$s.self.txt" 2>/dev/null || true
		[ "$keep" = 1 ] || rm -f "$data"
	fi
done

python3 "$HERE/profile_summary.py" --dir "$out" >"$out/summary.md"
echo "$out/summary.md"
