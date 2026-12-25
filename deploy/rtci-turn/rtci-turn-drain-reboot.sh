#!/usr/bin/env bash
# Zero-interruption graceful drain and maintenance reboot guard for rtci-turn.
#
# Triggers POST http://127.0.0.1:9100/admin/drain so new Allocate requests receive
# RFC 5389 300 Try Alternate (if --alternate-server is configured) or 503 while
# existing calls keep flowing, polls Prometheus /metrics until
# rtci_turn_active_allocations == 0, stops rtci-turn.service cleanly, and reboots
# (unless --no-reboot or --dry-run is specified).
#
# Usage:
#   rtci-turn-drain-reboot.sh [--metrics-addr 127.0.0.1:9100] [--timeout 2700] \
#                             [--interval 5] [--no-reboot] [--undrain-on-timeout] [--dry-run]
set -euo pipefail

METRICS_ADDR="${RTCI_TURN_METRICS_ADDR:-127.0.0.1:9100}"
TIMEOUT_SECS="${RTCI_TURN_DRAIN_TIMEOUT:-2700}"
POLL_INTERVAL="${RTCI_TURN_POLL_INTERVAL:-5}"
NO_REBOOT=0
UNDRAIN_ON_TIMEOUT=0
DRY_RUN=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --metrics-addr)
      METRICS_ADDR="$2"
      shift 2
      ;;
    --timeout)
      TIMEOUT_SECS="$2"
      shift 2
      ;;
    --interval)
      POLL_INTERVAL="$2"
      shift 2
      ;;
    --no-reboot)
      NO_REBOOT=1
      shift
      ;;
    --undrain-on-timeout)
      UNDRAIN_ON_TIMEOUT=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

log() {
  printf '[rtci-turn-drain %s] %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"
}

if [ "$DRY_RUN" -eq 1 ]; then
  log "DRY-RUN: would POST http://${METRICS_ADDR}/admin/drain and poll rtci_turn_active_allocations == 0 (timeout=${TIMEOUT_SECS}s, interval=${POLL_INTERVAL}s, no_reboot=${NO_REBOOT})"
  exit 0
fi

log "Entering drain mode via POST http://${METRICS_ADDR}/admin/drain"
curl -fsS -X POST "http://${METRICS_ADDR}/admin/drain" >/dev/null

ELAPSED=0
DRAINED=0
while [ "$ELAPSED" -lt "$TIMEOUT_SECS" ]; do
  ACTIVE="$(curl -fsS "http://${METRICS_ADDR}/metrics" | awk '/^rtci_turn_active_allocations /{print $2; exit}')"
  log "active_allocations=${ACTIVE:-unknown} elapsed=${ELAPSED}s/${TIMEOUT_SECS}s"
  if [ "${ACTIVE:-}" = "0" ]; then
    DRAINED=1
    log "All TURN allocations drained to 0."
    break
  fi
  sleep "$POLL_INTERVAL"
  ELAPSED=$((ELAPSED + POLL_INTERVAL))
done

if [ "$DRAINED" -eq 0 ]; then
  if [ "$UNDRAIN_ON_TIMEOUT" -eq 1 ]; then
    log "Drain timed out after ${TIMEOUT_SECS}s; restoring service via POST /admin/undrain and aborting."
    curl -fsS -X POST "http://${METRICS_ADDR}/admin/undrain" >/dev/null || true
    exit 1
  fi
  log "Drain timeout (${TIMEOUT_SECS}s) reached; proceeding with service stop."
fi

log "Stopping rtci-turn.service"
systemctl stop rtci-turn.service

if [ "$NO_REBOOT" -eq 1 ]; then
  log "--no-reboot specified; rtci-turn.service stopped cleanly."
  exit 0
fi

log "Initiating system reboot"
systemctl reboot
