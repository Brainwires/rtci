#!/usr/bin/env bash
# Builds and starts examples/turn-server in the "turn" namespace on dedicated ports alongside
# coturn, reusing the environment's server certificate and key (/run/rtc-env/turn.{crt,key}).
#
# Dedicated ports:
#   UDP / TCP: 203.0.113.10:3482
#   TLS:       203.0.113.10:5351
#   Relay UDP/TCP range: 45000..=49151 (disjoint from coturn's 49152..=65535)
#
# --allowed-peer-ip 203.0.113.0/24 is required because DEFAULT_DENIED_IPV4 denies TEST-NET-3
# (RFC 5737), which is the test environment's WAN subnet.
set -euo pipefail
D=/run/rtc-env
A=${RTC_TESTENV_ARTIFACTS_DIR:-/artifacts}
mkdir -p "$D" "$A"

cargo build --example turn-server > "$A/rtci-turn-build.log" 2>&1 || {
  echo "turn-server build failed (see rtci-turn-build.log):" >&2
  tail -40 "$A/rtci-turn-build.log" >&2
  exit 1
}

BIN="${CARGO_TARGET_DIR:-/src/target}/debug/examples/turn-server"
RUST_LOG="${RTC_TESTENV_RTCI_TURN_LOG_LEVEL:-info}" \
  ip netns exec turn "$BIN" \
    --listening-ip 203.0.113.10 \
    --relay-ip 203.0.113.10 \
    --listening-port 3482 \
    --tls-listening-port 5351 \
    --cert "$D/turn.crt" \
    --pkey "$D/turn.key" \
    --realm rtc.test \
    --user test:test \
    --allowed-peer-ip 203.0.113.0/24 \
    --min-port 45000 \
    --max-port 49151 \
    > "$D/rtci-turn.log" 2>&1 &
echo $! > "$D/rtci-turn.pid"

wait_for() {
  local port=$1 proto=${2:-u}
  for _ in $(seq 1 50); do
    if ip netns exec turn ss -ln"$proto" | grep -q "203.0.113.10:$port"; then
      return 0
    fi
    sleep 0.2
  done
  echo "rtci-turn on 203.0.113.10:$port ($proto) did not start:" >&2
  cat "$D/rtci-turn.log" >&2
  return 1
}

wait_for 3482 u && wait_for 3482 t && wait_for 5351 t \
  && echo "rtci-turn up (203.0.113.10:3482 UDP/TCP, 203.0.113.10:5351 TLS)"
