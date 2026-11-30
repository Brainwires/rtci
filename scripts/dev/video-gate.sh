#!/usr/bin/env bash
# The rtci-video gate for a branch: `cargo test -p rtci-video --all-features`, with the system
# libraries and Cisco's OpenH264 binary of the cargo workflow's job "rtci-video, every feature
# (codecs, isolation, system-library backends)" (.github/workflows/cargo.yml), so an agent-test
# dispatch runs every feature's tests and none fails with "dlopen failed":
#
#   scripts/dev/video-gate.sh
#
# On a GitHub-hosted Ubuntu runner it installs libvpx-dev and libdav1d-dev with sudo apt-get;
# where apt-get or sudo is missing it uses what the machine has. OPENH264_LIBRARY, when set,
# names an OpenH264 library to use instead of downloading one. Prints the failing tests and
# "video-gate=<exit>"; exits with cargo's status.
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 2

if command -v apt-get >/dev/null && command -v sudo >/dev/null && sudo -n true 2>/dev/null; then
  sudo apt-get update -qq
  sudo apt-get install -y --no-install-recommends libvpx-dev libdav1d-dev
  dpkg-query -W -f='tested against ${Package} ${Version}\n' libvpx-dev libdav1d-dev
else
  echo "video-gate: no sudo apt-get here; libvpx and libdav1d are whatever this machine has"
fi

# Cisco's binary, fetched for the test and never kept (the "separately downloaded" case of
# docs/video-pipeline.md 4.1): Cisco serves it over plain HTTP, and the backend loads a file only
# if its SHA-256 is one Cisco published.
if [ -z "${OPENH264_LIBRARY:-}" ] && [ "$(uname -s)-$(uname -m)" = Linux-x86_64 ]; then
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  if curl -sSf --retry 3 -o "$dir/libopenh264.so.bz2" \
    http://ciscobinary.openh264.org/libopenh264-2.6.0-linux64.8.so.bz2 \
    && bunzip2 -f "$dir/libopenh264.so.bz2"; then
    export OPENH264_LIBRARY=$dir/libopenh264.so
  else
    echo "video-gate: could not fetch Cisco's OpenH264 binary"
  fi
fi

cargo test --package rtci-video --all-features --no-fail-fast > video-gate.log 2>&1
rc=$?
grep -E '^test .*FAILED|panicked at|^test result' -A2 video-gate.log | head -120
echo "video-gate=$rc"
exit $rc
