#!/usr/bin/env bash
# Inside the test container (run.sh starts it): builds the topology, starts coturn, makes the
# media fixtures, then runs the requested stages (unit, layers, env, interop) and writes
# /artifacts/report.md.
set -uo pipefail

STAGES=("$@")
[ ${#STAGES[@]} -eq 0 ] && STAGES=(unit env interop)
HERE=/src/scripts/test-env
A=/artifacts
mkdir -p "$A"
REPORT=$A/report.md
: > "$REPORT"
FAILED=()

log() { echo "== $*" | tee -a "$A/run.log"; }

finish() {
  if [ -f /run/rtc-env/rtci-turn.pid ]; then
    kill "$(cat /run/rtc-env/rtci-turn.pid)" 2>/dev/null || true
    rm -f /run/rtc-env/rtci-turn.pid
  fi
  cp /run/rtc-env/rtci-turn.log "$A/" 2>/dev/null || true
  # Hand the artifacts and target dir back to the invoking user.
  [ -n "${HOST_UID:-}" ] && chown -R "$HOST_UID:${HOST_GID:-$HOST_UID}" "$A" /target 2>/dev/null
  "$HERE/topology.sh" down >/dev/null 2>&1 || true
}
trap finish EXIT

log "topology"
"$HERE/topology.sh" up || { echo "topology failed"; exit 1; }
"$HERE/topology.sh" show > "$A/topology.txt" 2>&1
log "coturn"
"$HERE/coturn/start.sh" || exit 1
NEED_RTCI_TURN=0
for s in "${STAGES[@]}"; do
  if [ "$s" = "env" ] || [ "$s" = "interop" ]; then
    NEED_RTCI_TURN=1
  fi
done
if [ "$NEED_RTCI_TURN" -eq 1 ]; then
  log "rtci-turn"
  "$HERE/rtci-turn/start.sh" || exit 1
fi

export RTC_TESTENV=1
export RTC_TESTENV_TURN_UDP=203.0.113.10:3478
export RTC_TESTENV_TURN_TCP=203.0.113.10:3478
export RTC_TESTENV_TURN_TLS=203.0.113.10:5349
export RTC_TESTENV_TURN_TLS_NAME=turn.rtc.test
# The TLS 1.2-only coturn (coturn/turnserver-tls12.conf).
export RTC_TESTENV_TURN_TLS12=203.0.113.10:5350
export RTC_TESTENV_RTCI_TURN_UDP=203.0.113.10:3482
export RTC_TESTENV_RTCI_TURN_TCP=203.0.113.10:3482
export RTC_TESTENV_RTCI_TURN_TLS=203.0.113.10:5351
export RTC_TESTENV_TURN_USER=test RTC_TESTENV_TURN_PASS=test RTC_TESTENV_TURN_REALM=rtc.test
export RTC_TESTENV_TURN_CA=/run/rtc-env/ca.crt
export RTC_TESTENV_TURN_STALE_UDP=203.0.113.10:3479
export RTC_TESTENV_TURN_STALE_LOG=/run/rtc-env/turnserver-stale.log
export RTC_TESTENV_TURN_CLIENT=203.0.113.10:3480
export RTC_TESTENV_TURN_CLIENT_LOG=/run/rtc-env/turnserver-client.log
export RTC_TESTENV_MEDIA=/run/rtc-env/media

log "media fixtures (GStreamer)"
# H.264: one slice per picture (no tune=zerolatency, whose sliced threads code a picture as
# several slices); h264-slices.h264 has four slices per picture on purpose.
# Opus: opus.ogg has one packet per Ogg page (max-page-delay=1 ns); opus-multi.ogg puts up to
# half a second of packets on a page (an RTP packet carries one Opus packet, RFC 7587, so a
# sender must read packets, not pages).
M=$RTC_TESTENV_MEDIA
mkdir -p "$M"
gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=ball ! video/x-raw,width=640,height=480,framerate=30/1 \
  ! vp8enc deadline=1 keyframe-max-dist=60 target-bitrate=800000 ! avmux_ivf ! filesink location="$M/vp8.ivf" \
  && gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=smpte ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 \
  ! vp9enc deadline=1 cpu-used=8 keyframe-max-dist=60 target-bitrate=400000 ! avmux_ivf ! filesink location="$M/vp9.ivf" \
  && gst-launch-1.0 -q videotestsrc num-buffers=300 ! video/x-raw,width=640,height=480,framerate=30/1 \
  ! x264enc speed-preset=ultrafast bframes=0 key-int-max=60 ! video/x-h264,stream-format=byte-stream,profile=constrained-baseline \
  ! filesink location="$M/h264.h264" \
  && gst-launch-1.0 -q audiotestsrc num-buffers=500 wave=sine ! audio/x-raw,rate=48000,channels=2 \
  ! opusenc frame-size=20 ! oggmux max-page-delay=1 ! filesink location="$M/opus.ogg" \
  && gst-launch-1.0 -q audiotestsrc num-buffers=500 wave=sine ! audio/x-raw,rate=48000,channels=2 \
  ! opusenc frame-size=20 ! oggmux max-delay=500000000 max-page-delay=500000000 ! filesink location="$M/opus-multi.ogg" \
  && gst-launch-1.0 -q videotestsrc num-buffers=150 ! video/x-raw,width=640,height=480,framerate=30/1 \
  ! x264enc speed-preset=ultrafast bframes=0 key-int-max=30 option-string=slices=4 \
  ! video/x-h264,stream-format=byte-stream,profile=constrained-baseline ! filesink location="$M/h264-slices.h264" \
  && gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=ball ! video/x-raw,width=320,height=180,framerate=30/1 \
  ! vp8enc deadline=1 keyframe-max-dist=30 target-bitrate=120000 ! avmux_ivf ! filesink location="$M/vp8-q.ivf" \
  && gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=ball ! video/x-raw,width=640,height=360,framerate=30/1 \
  ! vp8enc deadline=1 keyframe-max-dist=30 target-bitrate=400000 ! avmux_ivf ! filesink location="$M/vp8-h.ivf" \
  && gst-launch-1.0 -q videotestsrc num-buffers=300 pattern=ball ! video/x-raw,width=1280,height=720,framerate=30/1 \
  ! vp8enc deadline=1 keyframe-max-dist=30 target-bitrate=1000000 ! avmux_ivf ! filesink location="$M/vp8-f.ivf" \
  || { echo "fixture generation failed"; exit 1; }
# H.265 and AV1 for the browser matrix. An encoder the image's GStreamer lacks leaves its file
# out; the interop specs then report those cells na-env with this log as the citation.
gst-launch-1.0 -q videotestsrc num-buffers=300 ! video/x-raw,width=640,height=480,framerate=30/1 \
  ! x265enc speed-preset=ultrafast tune=zerolatency key-int-max=60 \
  ! video/x-h265,stream-format=byte-stream ! filesink location="$M/h265.h265" \
  > "$A/fixture-h265.log" 2>&1 || { echo "no H.265 fixture (see fixture-h265.log)" | tee -a "$A/run.log"; rm -f "$M/h265.h265"; }
gst-launch-1.0 -q videotestsrc num-buffers=300 ! video/x-raw,width=640,height=480,framerate=30/1 \
  ! av1enc usage-profile=realtime cpu-used=8 end-usage=cbr target-bitrate=600 keyframe-max-dist=60 \
  ! av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu ! avmux_ivf ! filesink location="$M/av1.ivf" \
  > "$A/fixture-av1.log" 2>&1 || { echo "no AV1 fixture (see fixture-av1.log)" | tee -a "$A/run.log"; rm -f "$M/av1.ivf"; }
ls -l "$M" | tee -a "$A/run.log"

# `cargo test` output is summarised as "N passed; M failed; K ignored" per binary.
summarise() {
  awk '/^test result:/ { p+=$4; f+=$6; i+=$8 } END { printf "%d passed, %d failed, %d ignored\n", p, f, i }' "$1"
}

# RTC_TESTENV_UNIT_SHARD=k/n (n >= 2) runs one part of the unit stage, for CI's parallel jobs
# (test-env.yml): every shard builds what `cargo test --workspace` builds (--no-run), so each
# part runs with the same features and target set as the whole. Shard 1 runs the library and
# binary unit tests, the doc tests and the layer tests; shards 2..n share the integration test
# targets that build listed. The targets in UNIT_HEAVY (minutes each) go one to a shard first,
# then the rest round robin in name order. Unset: the whole stage in one `cargo test`.
UNIT_HEAVY="circuit_breaker_reordering_rtc2rtc capacity_cap_video_rtc2rtc capacity_instrument"

unit_shard_targets() {
  local k=$1 n=$2 json=$3
  # Integration test targets (kind "test") of the default `cargo test --workspace` set; a name
  # two packages share is one entry (`--workspace --test <name>` runs both).
  local all
  all=$(jq -r 'select(.reason == "compiler-artifact" and .profile.test and (.target.kind | index("test"))) | .target.name' "$json" | sort -u)
  local heavy=() rest=() t h
  for t in $all; do
    h=0
    for x in $UNIT_HEAVY; do [ "$t" = "$x" ] && h=1; done
    if [ $h = 1 ]; then heavy+=("$t"); else rest+=("$t"); fi
  done
  local i=0 parts=$((n - 1))
  for t in "${heavy[@]}" "${rest[@]}"; do
    [ $((i % parts + 2)) -eq "$k" ] && echo "$t"
    i=$((i + 1))
  done
}

stage_unit() {
  local shard=${RTC_TESTENV_UNIT_SHARD:-}
  local k='' n='' label=unit
  if [ -n "$shard" ]; then
    if [[ ! "$shard" =~ ^([0-9]+)/([0-9]+)$ ]] || [ "${BASH_REMATCH[2]}" -lt 2 ] \
      || [ "${BASH_REMATCH[1]}" -lt 1 ] || [ "${BASH_REMATCH[1]}" -gt "${BASH_REMATCH[2]}" ]; then
      echo "## unit: bad RTC_TESTENV_UNIT_SHARD '$shard' (expected k/n, 1 <= k <= n, n >= 2)" >> "$REPORT"
      return 1
    fi
    k=${BASH_REMATCH[1]} n=${BASH_REMATCH[2]} label="unit (shard $k/$n)"
  fi
  local rc
  if [ -z "$k" ]; then
    log "stage unit: cargo test --workspace (every test the environment does not need)"
    cargo test --workspace --no-fail-fast > "$A/unit.log" 2>&1
    rc=$?
  else
    log "stage unit, shard $k/$n: cargo test --workspace --no-run, then this shard's part"
    cargo test --workspace --no-run --message-format=json-render-diagnostics \
      > /tmp/unit-build.json 2> "$A/unit-build.log"
    rc=$?
    if [ $rc -ne 0 ]; then
      tail -50 "$A/unit-build.log" > "$A/unit.log"
      echo "## $label: the build failed (exit $rc; unit-build.log)" >> "$REPORT"
      return $rc
    fi
    if [ "$k" -eq 1 ]; then
      cargo test --workspace --no-fail-fast --lib --bins > "$A/unit.log" 2>&1
      rc=$?
      cargo test --workspace --no-fail-fast --doc >> "$A/unit.log" 2>&1 || rc=$?
    else
      local targets=() t
      for t in $(unit_shard_targets "$k" "$n" /tmp/unit-build.json); do targets+=(--test "$t"); done
      echo "shard $k/$n: $(( ${#targets[@]} / 2 )) integration test targets" | tee -a "$A/run.log"
      if [ ${#targets[@]} -eq 0 ]; then
        echo "## $label: no integration test target falls to this shard" >> "$REPORT"
        return 0
      fi
      cargo test --workspace --no-fail-fast "${targets[@]}" > "$A/unit.log" 2>&1
      rc=$?
    fi
  fi
  echo "## $label: $(summarise "$A/unit.log") (exit $rc)" >> "$REPORT"
  grep -E '^test .* (FAILED|ignored, )' "$A/unit.log" | sed 's/^/    /' >> "$REPORT"
  # Shards 2..n leave the layer tests to shard 1.
  if [ -n "$k" ] && [ "$k" -ne 1 ]; then return $rc; fi
  local lrc
  stage_layers
  lrc=$?
  [ $rc -eq 0 ] && rc=$lrc
  return $rc
}

# The layer interop tests (scripts/test-env/peers/layers): rtci-dtls against dimpl, rtci-ice
# against librice's rice-proto, in a crate outside the workspace. A stage of its own
# (`run.sh layers`; the workflow's `layers` job on pull requests), and the end of the `unit`
# stage (its first shard).
stage_layers() {
  log "stage layers: scripts/test-env/peers/layers (dimpl, rice-proto)"
  cargo test --locked --manifest-path "$HERE/peers/layers/Cargo.toml" --target-dir "${CARGO_TARGET_DIR:-/target}/peers" \
    --no-fail-fast > "$A/layers.log" 2>&1
  local lrc=$?
  echo "## layers (dimpl, rice-proto): $(summarise "$A/layers.log") (exit $lrc)" >> "$REPORT"
  grep -E '^test .* FAILED' "$A/layers.log" | sed 's/^/    /' >> "$REPORT"
  return $lrc
}

stage_env() {
  log "stage env: real networks (NAT matrix, TURN, mDNS) and netem impairment"
  cargo test --test testenv_ice --test testenv_mdns --test testenv_impairment \
    --test testenv_turn --test testenv_turn_client --test testenv_turn_server --test testenv_dtls --test testenv_ice_tcp --test testenv_turn_streams \
    --test testenv_media_fixtures \
    --no-fail-fast -- --ignored --nocapture > "$A/env.log" 2>&1
  local rc=$?
  echo "## env: $(summarise "$A/env.log") (exit $rc)" >> "$REPORT"
  # The reference driver end to end: two peer connections over loopback TCP, a data channel
  # (examples/stream-driver-loopback, what a first-time user runs).
  if cargo run --quiet --example stream-driver-loopback > "$A/stream-driver-loopback.log" 2>&1; then
    echo "stream-driver-loopback example: $(tail -1 "$A/stream-driver-loopback.log")" >> "$REPORT"
  else
    echo "stream-driver-loopback example FAILED (see stream-driver-loopback.log)" >> "$REPORT"; rc=1
  fi
  if cargo run --quiet --example stream-file > "$A/stream-file.log" 2>&1; then
    echo "stream-file example: $(tail -1 "$A/stream-file.log")" >> "$REPORT"
  else
    echo "stream-file example FAILED (see stream-file.log)" >> "$REPORT"; rc=1
  fi
  grep -E '^test .* FAILED' "$A/env.log" | sed 's/^/    /' >> "$REPORT"
  { echo; echo '### NAT matrix'; grep -E '^NAT-MATRIX' "$A/env.log" | sort; } >> "$REPORT"
  { echo; echo '### impairment'; grep -E '^(NETEM|RTP over|unreliable:|VP8:|GCC target)' "$A/env.log"; } >> "$REPORT"
  { echo; echo '### TURN, DTLS, ICE-TCP, fixtures'; grep -E '^(TURN stale nonce|TURN client|wrong fingerprint|ICE-TCP|Ogg:|H.264:)' "$A/env.log"; } >> "$REPORT"
  cp /run/rtc-env/turnserver-client.log "$A/" 2>/dev/null || true
  local n438
  n438=$(grep -c '438' /run/rtc-env/turnserver-stale.log 2>/dev/null) || true
  echo "short-nonce coturn log lines with 438: ${n438:-0}" >> "$REPORT"
  # What the tests received, decoded by GStreamer (an independent decoder).
  decode() {
    local file=$1 what=$2; shift 2
    [ -f "$M/$file" ] || return 0
    if gst-launch-1.0 -q filesrc location="$M/$file" ! "$@" ! fakesink sync=false > "$A/gst-decode-$file.log" 2>&1; then
      echo "received $what decodes with GStreamer" >> "$REPORT"
      cp "$M/$file" "$A/"
    else
      echo "received $what does NOT decode with GStreamer (see gst-decode-$file.log)" >> "$REPORT"; rc=1
    fi
  }
  decode received-vp8.ivf "VP8 (vp8dec)" ivfparse ! vp8dec
  decode received-opus-multi.ogg "Opus from multi-packet pages (opusdec)" oggdemux ! opusparse ! opusdec
  decode received-h264-slices.h264 "multi-slice H.264 (avdec_h264)" h264parse ! avdec_h264
  return $rc
}

stage_interop() {
  log "stage interop: Chromium, Firefox, WebKit (Playwright) and the non-browser peers (scripts/test-env/peers) against the Rust peer"
  if [ ! -x "$HERE/interop/run.sh" ]; then echo "## interop: not present" >> "$REPORT"; return 1; fi
  "$HERE/interop/run.sh" > "$A/interop.log" 2>&1
  local rc=$?
  echo "## interop (exit $rc)" >> "$REPORT"
  [ -f "$A/interop-matrix.md" ] && cat "$A/interop-matrix.md" >> "$REPORT"
  [ -f "$A/interop-gate.txt" ] && { echo; echo '```'; cat "$A/interop-gate.txt"; echo '```'; } >> "$REPORT"
  return $rc
}

for s in "${STAGES[@]}"; do
  if ! "stage_$s"; then FAILED+=("$s"); fi
done
echo >> "$REPORT"
if [ ${#FAILED[@]} -eq 0 ]; then echo "ALL STAGES PASSED (${STAGES[*]})" | tee -a "$REPORT"; else echo "FAILED STAGES: ${FAILED[*]}" | tee -a "$REPORT"; fi
cat "$REPORT"
[ ${#FAILED[@]} -eq 0 ]
