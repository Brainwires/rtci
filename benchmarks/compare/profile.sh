#!/usr/bin/env bash
# Profiles the rtci driver of the comparison harness under `perf record` (issue #121): one
# scenario per run, the same programs and options as the matrix's cells, and for each a folded
# stack file, a flame graph (SVG), perf's own self-time report and the driver's JSON line.
# `profile_summary.py` then splits the samples by component (driver, engine crates, tokio,
# channels, allocator, kernel) and lists the hottest functions.
#
#   profile.sh [--scenarios LIST] [--seconds S] [--frequency HZ] [--call-graph fp|dwarf]
#              [--out DIR] [--keep-data] [--heap]
#
# Scenarios: throughput (16 KiB), throughput-1k, rtt (200 B), media (1 x 1000 pps x 1200 B),
# forward (1 -> 1), idle (100 pairs), setup. Default: throughput,rtt,media,forward,idle,setup.
# Recording starts after the warm-up (`perf record -D`), so connecting is left out (except for
# setup, which is all connecting).
#
# --heap runs each scenario under heaptrack instead of perf (the 0.7 packet-path work, #123):
# allocation sites by number of calls (`<scenario>-heap.txt`, `<scenario>-heap-allocations.svg`)
# and, for media and forward, `<scenario>-heap.md`: the allocations per packet sent over the
# whole run (warm-up and connecting included, so a little above the harness's
# `allocs_per_packet`), and the measured window's allocation calls per packet by the deepest
# rtci frame of each stack (`heap_sites.py`). heaptrack records a whole run and cannot start at
# the end of the warm-up, so the window is the full run less a run of the same scenario with a
# window of zero seconds (`<scenario>-base-heap*`). Symbols are demangled with rustfilt when it
# is installed (heaptrack prints Rust's v0 symbols mangled, `_RNv...`). Needs heaptrack and
# heaptrack_print instead of perf, and rustfilt.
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
heap=0

while [ $# -gt 0 ]; do
	case "$1" in
	--scenarios) scenarios=$2; shift 2 ;;
	--seconds) seconds=$2; shift 2 ;;
	--frequency) frequency=$2; shift 2 ;;
	--call-graph) call_graph=$2; shift 2 ;;
	--out) out=$2; shift 2 ;;
	--keep-data) keep=1; shift ;;
	--heap) heap=1; shift ;;
	*)
		sed -n '2,30p' "$0"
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

# Demangles Rust symbols in a file in place (rustfilt reads both the v0 `_RNv...` and the
# legacy `_ZN...` forms); without rustfilt the file stays as heaptrack wrote it.
demangle() {
	command -v rustfilt >/dev/null 2>&1 || return 0
	rustfilt <"$1" >"$1.demangled" && mv "$1.demangled" "$1"
}

# heaptrack's data file for the run recorded under `$out/<name>`.
heap_data() {
	find "$out" -maxdepth 1 -name "$1*" \( -name '*.zst' -o -name '*.gz' \) | head -n 1
}

# Allocation stacks of heaptrack data file $1 into folded file $2 (allocation calls), demangled.
heap_folded() {
	heaptrack_print -f "$1" --print-peaks 0 --print-allocators 0 --print-temporary 0 \
		--print-leaks 0 --print-flamegraph "$2" --flamegraph-cost-type allocations >/dev/null
	demangle "$2"
}

# One scenario under heaptrack: allocation sites by number of calls, and for the packet
# scenarios the calls per packet sent (the driver sends 1000 a second, warm-up included) and,
# from a second run with a window of zero seconds, the window's calls per packet by site.
heap_run() {
	local s=$1 warmup=$2
	shift 2
	echo "== $s: bench-rtci $* under heaptrack" >&2
	if ! heaptrack -o "$out/$s-heap" "$BIN" "$@" >"$out/$s-heap.stdout" 2>"$out/$s-heap.stderr"; then
		echo "::warning::$s: the driver or heaptrack failed (see $s-heap.stderr)" >&2
		return 0
	fi
	local data
	data=$(heap_data "$s-heap")
	[ -n "$data" ] || { echo "::warning::$s: heaptrack wrote no data" >&2; return 0; }
	command -v rustfilt >/dev/null 2>&1 ||
		echo "::warning::$s: no rustfilt: the Rust symbols stay mangled (cargo install rustfilt)" >&2
	heaptrack_print -f "$data" --print-peaks 0 --print-allocators 1 --print-temporary 0 \
		--print-leaks 0 --peak-limit 60 --sub-peak-limit 6 >"$out/$s-heap.txt"
	demangle "$out/$s-heap.txt"
	heap_folded "$data" "$out/$s-heap-allocations.folded"
	inferno-flamegraph --title "bench-rtci $*: allocations" --countname calls \
		<"$out/$s-heap-allocations.folded" >"$out/$s-heap-allocations.svg" || true
	case "$s" in
	media | forward)
		local sent=$((1000 * (seconds + warmup)))
		local window=$((1000 * seconds))
		# The same scenario with a window of zero seconds: connecting, the warm-up and the
		# teardown, to take off the full run's.
		local base_args=() a
		while [ $# -gt 0 ]; do
			a=$1
			shift
			if [ "$a" = --seconds ] && [ $# -gt 0 ]; then
				base_args+=(--seconds 0)
				shift
			else
				base_args+=("$a")
			fi
		done
		local base=()
		echo "== $s: bench-rtci ${base_args[*]} under heaptrack (the zero-second window)" >&2
		if heaptrack -o "$out/$s-base-heap" "$BIN" "${base_args[@]}" \
			>"$out/$s-base-heap.stdout" 2>"$out/$s-base-heap.stderr"; then
			local base_data
			base_data=$(heap_data "$s-base-heap")
			if [ -n "$base_data" ]; then
				heap_folded "$base_data" "$out/$s-base-heap-allocations.folded"
				base=(--baseline "$out/$s-base-heap-allocations.folded")
			fi
		fi
		[ ${#base[@]} -gt 0 ] ||
			echo "::warning::$s: no zero-second run: the sites per packet include connecting and the warm-up" >&2
		{
			echo "## $s: allocations per packet sent (heaptrack, whole run, $sent packets)"
			echo
			echo '```'
			grep -m 1 '^{' "$out/$s-heap.stdout" || true
			awk -v sent="$sent" '/^calls to allocation functions:/ {
				printf "calls to allocation functions: %s, %.2f per packet sent\n", $5, $5 / sent }' \
				"$out/$s-heap.txt"
			echo '```'
			echo
			echo "### $s: the window's allocation sites per packet, by the deepest rtci frame"
			echo
			python3 "$HERE/heap_sites.py" --full "$out/$s-heap-allocations.folded" \
				${base[@]+"${base[@]}"} --packets "$window" --top 40 || true
			echo
			echo '<details><summary>allocation sites, most calls first (calls per packet sent)</summary>'
			echo
			echo '```'
			sed -n '/MOST CALLS TO ALLOCATION FUNCTIONS/,/PEAK MEMORY CONSUMERS\|MOST TEMPORARY\|^total runtime/p' \
				"$out/$s-heap.txt" | head -n 600 |
				awk -v sent="$sent" '/^[0-9]+ calls to allocation functions/ {
					printf "[%.3f/packet] ", $1 / sent } { print }'
			echo '```'
			echo '</details>'
		} >"$out/$s-heap.md"
		;;
	esac
}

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
	if [ "$heap" = 1 ]; then
		heap_run "$s" "$warmup" "${args[@]}"
		continue
	fi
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

if [ "$heap" = 1 ]; then
	cat "$out"/*-heap.md >"$out/heap-summary.md" 2>/dev/null || : >"$out/heap-summary.md"
	echo "$out/heap-summary.md"
	exit 0
fi
python3 "$HERE/profile_summary.py" --dir "$out" >"$out/summary.md"
echo "$out/summary.md"
