#!/usr/bin/env bash
# The comparison harness in one command (benchmarks/compare/README.md).
#
#   run.sh build [stack ...]          build the drivers into build/bin (all six by default)
#   run.sh run [harness.py options]   run the matrix (harness.py --help), then write results.md
#   run.sh all [harness.py options]   both, for the stacks named by --stacks (all by default)
#
# Needs: a Rust toolchain (stable), Go (the version pion/go.mod names), CMake, a C/C++ compiler
# and OpenSSL headers (libdatachannel), Python 3.11+. Linux for the memory figures (they read
# /proc). Results: results/<UTC stamp>/results.json and results.md, or --out.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
BIN="$HERE/build/bin"
ALL_STACKS=(rtci str0m webrtc-rs rustrtc pion libdatachannel)
JOBS=${CARGO_BUILD_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu)}

build_one() {
	local stack=$1
	echo "== building bench-$stack" >&2
	case "$stack" in
	rtci)
		# The tree this script sits in, by path; its revision goes into the results.
		RTCI_BENCH_REV=$(git -C "$HERE" describe --always --dirty --tags) \
			cargo build --release --manifest-path "$HERE/rtci/Cargo.toml"
		cp "$HERE/rtci/target/release/bench-rtci" "$BIN/"
		;;
	str0m | webrtc-rs | rustrtc)
		# Pinned by Cargo.toml (=version) and the committed Cargo.lock.
		cargo build --release --locked --manifest-path "$HERE/$stack/Cargo.toml"
		cp "$HERE/$stack/target/release/bench-$stack" "$BIN/"
		;;
	pion)
		(cd "$HERE/pion" && GOFLAGS=-mod=readonly go build -trimpath -o "$BIN/bench-pion" .)
		;;
	libdatachannel)
		cmake -S "$HERE/libdatachannel" -B "$HERE/build/libdatachannel" -DCMAKE_BUILD_TYPE=Release >&2
		cmake --build "$HERE/build/libdatachannel" --parallel "$JOBS" >&2
		cp "$HERE/build/libdatachannel/bench-libdatachannel" "$BIN/"
		;;
	*)
		echo "unknown stack $stack (one of ${ALL_STACKS[*]})" >&2
		return 2
		;;
	esac
}

build() {
	mkdir -p "$BIN"
	local stacks=("$@")
	[ ${#stacks[@]} -gt 0 ] || stacks=("${ALL_STACKS[@]}")
	for s in "${stacks[@]}"; do
		build_one "$s"
	done
}

run() {
	local out=""
	local args=("$@")
	for ((i = 0; i < ${#args[@]}; i++)); do
		[ "${args[$i]}" = "--out" ] && out=${args[$((i + 1))]}
	done
	if [ -z "$out" ]; then
		out="$HERE/results/$(date -u +%Y%m%dT%H%M%SZ)"
		args+=(--out "$out")
	fi
	python3 "$HERE/harness.py" --bin-dir "$BIN" "${args[@]}"
	python3 "$HERE/report.py" "$out/results.json" --out "$out/results.md"
	echo "$out/results.md"
}

# The stacks named by --stacks a,b (all by default).
stacks_of() {
	local list
	list=$(printf '%s\n' "$@" | awk 'prev == "--stacks" { print; exit } { prev = $0 }')
	if [ -n "$list" ]; then
		tr ',' ' ' <<<"$list"
	else
		echo "${ALL_STACKS[*]}"
	fi
}

cmd=${1:-}
shift || true
case "$cmd" in
build) build "$@" ;;
run) run "$@" ;;
all)
	# shellcheck disable=SC2046
	build $(stacks_of "$@")
	run "$@"
	;;
*)
	sed -n '2,11p' "$0"
	exit 2
	;;
esac
