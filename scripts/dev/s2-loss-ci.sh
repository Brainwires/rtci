#!/usr/bin/env bash
# PLAN S2 "a call survives sustained 5% loss": runs the test-env test `nack_recovers_lost_rtp`
# (tests/testenv_impairment.rs, two calls over netem 'delay 30ms 5ms loss 5%') N times in a row
# and reports how many runs failed, to measure its real failure rate.
#
#   bash scripts/dev/s2-loss-ci.sh stress [N]     (N runs, default 40)
#
# For a disposable Linux machine where sudo works: a GitHub-hosted ubuntu runner through
# agent-test.yml (never a machine that matters: it builds network namespaces on the machine
# itself and installs packages). As scripts/test-env/hosted-cell.sh does, it builds the test
# environment's topology (scripts/test-env/topology.sh, normally run inside the test container)
# on the runner; the test needs only the open-a / open-b hosts and sets netem itself. No coturn:
# the test uses none (the TURN variables below only have to parse; the CA file only has to
# exist). The test binary runs as root (setns into the namespaces, `tc`).
#
# Each run's engine log (RUST_LOG, default: ICE agent at debug, the peer connection's state
# machine at info, DTLS at debug, everything else at warn) goes to $S2_OUT/run-<i>.log; a
# failing run's log is kept and its last lines are printed, a passing run's is deleted. One line
# per run, then the summary:
#
#   S2-RUN <i> pass|fail <seconds>s disconnected=<ICE Disconnected entries> failed=<ICE Failed entries> dtls-failed=<n>
#   S2-STRESS <failures> of <N> runs failed; runs with a Disconnected blip: <n>
#
# Exit status: 0 when every run passed, 1 otherwise (2 on a set-up error).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
env_dir=$root/scripts/test-env
out=${S2_OUT:-$root/target/s2-loss}

stress() {
    local n=${1:-40}
    mkdir -p "$out"
    sudo apt-get update -qq >"$out/apt.log" 2>&1
    sudo apt-get install -y -qq iproute2 iptables ipset >>"$out/apt.log" 2>&1 || { tail -20 "$out/apt.log"; exit 2; }
    sudo modprobe sch_netem 2>/dev/null || true

    cargo test -p rtci --test testenv_impairment --no-run >"$out/build.log" 2>&1 || { tail -40 "$out/build.log"; exit 2; }
    local bin
    # cargo prints `Executable tests/testenv_impairment.rs (<path>)`; this workspace's test
    # binaries live under target/<profile>/build/rtci/<hash>/out/, not deps/ (run 47122232775
    # found no path, and `-x` let the bare directory through).
    bin=$(grep -oE '\(([^()]*/testenv_impairment-[0-9a-f]+)\)' "$out/build.log" | tail -1 | tr -d '()')
    [ -n "$bin" ] || { echo "test binary not named in build.log"; tail -5 "$out/build.log"; exit 2; }
    case "$bin" in /*) ;; *) bin=$root/$bin ;; esac
    [ -f "$bin" ] && [ -x "$bin" ] || { echo "test binary $bin is not an executable file"; exit 2; }

    sudo bash "$env_dir/topology.sh" down >/dev/null 2>&1 || true
    sudo bash "$env_dir/topology.sh" up >"$out/topology.log" 2>&1 || { tail -30 "$out/topology.log"; exit 2; }
    trap 'sudo bash "$env_dir/topology.sh" down >/dev/null 2>&1 || true' EXIT
    local ca=$out/ca.crt
    : >"$ca"

    echo "binary: $bin"
    local fails=0 blips=0 quick=0 i
    for i in $(seq 1 "$n"); do
        local log=$out/run-$i.log start=$SECONDS rc=0
        sudo env RTC_TESTENV=1 RTC_TESTENV_TURN_UDP=203.0.113.10:3478 RTC_TESTENV_TURN_TCP=203.0.113.10:3478 \
            RTC_TESTENV_TURN_TLS=203.0.113.10:5349 RTC_TESTENV_TURN_TLS_NAME=turn.rtc.test \
            RTC_TESTENV_TURN_USER=test RTC_TESTENV_TURN_PASS=test RTC_TESTENV_TURN_REALM=rtc.test \
            RTC_TESTENV_TURN_CA="$ca" RUST_BACKTRACE=1 \
            RUST_LOG="${RUST_LOG:-warn,rtci_ice::agent=debug,rtci::peer_connection::internal=info,rtci_dtls=debug}" \
            "$bin" nack_recovers_lost_rtp --exact --ignored --nocapture >"$log" 2>&1 || rc=$?
        local disc failed dtls verdict=pass
        disc=$(grep -c 'Setting new connection state: Disconnected' "$log")
        failed=$(grep -c 'Setting new connection state: Failed' "$log")
        dtls=$(grep -c 'dtls transport failed' "$log")
        [ "$disc" -gt 0 ] && blips=$((blips + 1))
        if [ "$rc" -ne 0 ]; then
            verdict=fail
            fails=$((fails + 1))
        fi
        echo "S2-RUN $i $verdict $((SECONDS - start))s disconnected=$disc failed=$failed dtls-failed=$dtls"
        if [ "$verdict" = fail ]; then
            # What left `connected`, and why: the state changes, warnings and the panic.
            grep -E 'connection state|consent|dtls|alert|WARN|panicked|sender never|left:|right:' "$log" | tail -80
            # Whatever else it printed (an exec or set-up error matches none of the above).
            echo "--- last 40 lines of run $i (exit $rc) ---"
            tail -40 "$log"
            # Three runs in a row that end within a second never ran the call: a set-up error,
            # not a measurement.
            if [ $((SECONDS - start)) -le 1 ]; then quick=$((quick + 1)); else quick=0; fi
            if [ "$quick" -ge 3 ]; then
                echo "S2-SETUP-ERROR three runs in a row ended within a second; stopping"
                exit 2
            fi
        else
            quick=0
            rm -f "$log"
        fi
    done
    echo "S2-STRESS $fails of $n runs failed; runs with a Disconnected blip: $blips"
    [ "$fails" -eq 0 ]
}

case "${1:-}" in
stress)
    shift
    stress "$@"
    ;;
*)
    sed -n '2,24p' "$0" >&2
    exit 2
    ;;
esac
