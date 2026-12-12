#!/usr/bin/env bash
# Real-network head-to-head Chromium (libwebrtc GoogCC) vs rtci (Draft & LossBasedBweV2)
# RFC 8867 evaluation runner.
#
# Usage:
#   scripts/test-env/cc-eval/run.sh            # from host (launches rtc-testenv container)
#                                              # or directly inside the rtc-testenv container
#
# Environment:
#   RTC_TESTENV_IMAGE      override Docker image (default: rtc-testenv:<image-tag.sh>)
#   RTC_TESTENV_ARTIFACTS  output directory on host (default: target/cc-eval)
#   RTC_TESTENV_TARGET     cargo target cache on host (default: target/test-env/cargo)
#   RTC_TESTENV_CPUS       container CPUs (default: 4)
#   CC_EVAL_CASES          comma-separated cases (default: 5.1,5.2,5.3,5.6,5.7,5.8)
#   CC_EVAL_PROFILES       comma-separated legs (default: chromium,rfc,chrome)
#   CC_EVAL_SCALE          duration multiplier, e.g. 0.5 for faster smoke runs (default: 1.0)
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)

# When invoked on the host (not inside the rtc-testenv container), delegate to Docker using
# the existing cached rtc-testenv image with zero Dockerfile changes.
if [ ! -d /opt/interop/node_modules ]; then
  ARTIFACTS=${RTC_TESTENV_ARTIFACTS:-$ROOT/target/cc-eval}
  TARGET=${RTC_TESTENV_TARGET:-$ROOT/target/test-env/cargo}
  mkdir -p "$ARTIFACTS" "$TARGET"
  ARTIFACTS=$(cd "$ARTIFACTS" && pwd)
  TARGET=$(cd "$TARGET" && pwd)

  if [ -n "${RTC_TESTENV_IMAGE:-}" ]; then
    IMAGE=$RTC_TESTENV_IMAGE
  else
    TAG=$("$ROOT/scripts/test-env/image-tag.sh")
    IMAGE=rtc-testenv:$TAG
    if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
      echo "== building $IMAGE"
      docker build -t "$IMAGE" -f "$ROOT/scripts/test-env/Dockerfile" "$ROOT/scripts/test-env"
    fi
  fi

  NAME=rtc-cc-eval-$$
  cleanup_host() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }
  trap cleanup_host EXIT INT TERM

  CAPS=(--cap-add NET_ADMIN --cap-add SYS_ADMIN --cap-add NET_RAW
    --security-opt apparmor=unconfined --security-opt systempaths=unconfined --tmpfs /run:exec)

  exec docker run --rm --name "$NAME" \
    --cpus "${RTC_TESTENV_CPUS:-4}" \
    "${CAPS[@]}" \
    -v "$ROOT:/src" -v "$TARGET:/target" -v "$ARTIFACTS:/artifacts" \
    -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
    -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-${RTC_TESTENV_CPUS:-4}}" \
    -e CC_EVAL_CASES="${CC_EVAL_CASES:-5.1,5.2,5.3,5.6,5.7,5.8}" \
    -e CC_EVAL_PROFILES="${CC_EVAL_PROFILES:-chromium,rfc,chrome}" \
    -e CC_EVAL_SCALE="${CC_EVAL_SCALE:-1.0}" \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    -w /src "$IMAGE" bash /src/scripts/test-env/cc-eval/run.sh
fi

# ---------------------------------------------------------------------------
# Inside the rtc-testenv container
# ---------------------------------------------------------------------------
A=${RTC_TESTENV_ARTIFACTS_DIR:-/artifacts}
mkdir -p "$A"
ENV_DIR=/src/scripts/test-env

PEER_PID=
finish_container() {
  if [ -n "${PEER_PID:-}" ]; then
    kill "$PEER_PID" 2>/dev/null || true
    wait "$PEER_PID" 2>/dev/null || true
  fi
  for ns in open-a open-b; do
    ip netns exec "$ns" tc qdisc del dev eth0 root 2>/dev/null || true
  done
  "$ENV_DIR/topology.sh" down >/dev/null 2>&1 || true
  if [ -n "${HOST_UID:-}" ]; then
    chown -R "$HOST_UID:${HOST_GID:-$HOST_UID}" "$A" /target 2>/dev/null || true
  fi
}
trap finish_container EXIT

echo "== cc-eval: setting up network namespaces"
modprobe -q sch_htb 2>/dev/null || true
modprobe -q sch_netem 2>/dev/null || true
"$ENV_DIR/topology.sh" down >/dev/null 2>&1 || true
"$ENV_DIR/topology.sh" up

echo "== cc-eval: building interop-peer (release)"
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
  cargo build --release --example interop-peer > "$A/interop-peer-build.log" 2>&1 || {
    echo "interop-peer build failed; last 40 lines:"
    tail -40 "$A/interop-peer-build.log"
    exit 1
  }
PEER="${CARGO_TARGET_DIR:-/src/target}/release/examples/interop-peer"

echo "== cc-eval: starting interop-peer in open-b (203.0.113.51:8080)"
ip netns exec open-b "$PEER" --listen 203.0.113.51:8080 --ice-ip 203.0.113.51 \
  > "$A/interop-peer.log" 2>&1 &
PEER_PID=$!

for _ in $(seq 1 50); do
  if ip netns exec open-b ss -ltn | grep -q '203.0.113.51:8080'; then
    break
  fi
  sleep 0.2
done
if ! ip netns exec open-b ss -ltn | grep -q '203.0.113.51:8080'; then
  echo "interop-peer did not listen on 203.0.113.51:8080"
  cat "$A/interop-peer.log"
  exit 1
fi

# Place eval.mjs and peer.js beside Playwright's node_modules in /opt/interop.
mkdir -p /opt/interop/cc-eval
cp "$ENV_DIR/interop/peer.js" /opt/interop/cc-eval/peer.js
cp "$HERE/eval.mjs" /opt/interop/cc-eval/eval.mjs

echo "== cc-eval: running RFC 8867 head-to-head benchmark in open-a (203.0.113.50)"
cd /opt/interop
RTC_INTEROP_WS="ws://203.0.113.51:8080" \
  CC_EVAL_ARTIFACTS="$A" \
  CC_EVAL_CASES="${CC_EVAL_CASES:-5.1,5.2,5.3,5.6,5.7,5.8}" \
  CC_EVAL_PROFILES="${CC_EVAL_PROFILES:-chromium,rfc,chrome}" \
  CC_EVAL_SCALE="${CC_EVAL_SCALE:-1.0}" \
  ip netns exec open-a node /opt/interop/cc-eval/eval.mjs

echo "== cc-eval: complete; results in $A/results.md and $A/results.json"
if [ -f "$A/results.md" ]; then
  cat "$A/results.md"
fi
