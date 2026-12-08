#!/usr/bin/env bash
# Smoke test on loopback: the signaling server and two native peers in one room. The second
# peer offers, greets on the data channel and exits once the greeting comes back as an echo;
# the first exits once the second has left. Fails on a timeout or a non-zero exit.
#
#   cargo build --bins && scripts/smoke.sh
#
# Binaries are taken from $CARGO_TARGET_DIR (default ./target)/debug. Needs `timeout` (GNU
# coreutils; on macOS `brew install coreutils`).
set -euo pipefail

bin="${CARGO_TARGET_DIR:-target}/debug"
port="${SMOKE_PORT:-18080}"
room="smoke-$$"
limit="${SMOKE_TIMEOUT:-60}"
export RUST_LOG="${RUST_LOG:-info}"

pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

LISTEN="127.0.0.1:$port" "$bin/signal" &
pids+=($!)
for _ in $(seq 50); do
  (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
  sleep 0.1
done

peer=("$bin/peer" --server "ws://127.0.0.1:$port" --room "$room" --address 127.0.0.1 --once)
timeout "$limit" "${peer[@]}" &
answerer=$!
pids+=("$answerer")
sleep 1
offerer=0
timeout "$limit" "${peer[@]}" || offerer=$?
answered=0
wait "$answerer" || answered=$?
echo "smoke: offerer exited $offerer, answerer exited $answered"
[ "$offerer" -eq 0 ] && [ "$answered" -eq 0 ]
