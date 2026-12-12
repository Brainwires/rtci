#!/usr/bin/env bash
# Builds libdatachannel-peer offline against the pinned static libdatachannel v0.25.0
# installed under /usr/local in the test image (scripts/test-env/Dockerfile).
set -euo pipefail
OUT=$1
HERE=$(cd "$(dirname "$0")" && pwd)
g++ --version | head -1
g++ -std=c++17 -O2 -Wall -Wextra -DRTC_STATIC \
  -I/usr/local/include \
  "$HERE/main.cpp" \
  -L/usr/local/lib \
  -ldatachannel -ljuice -lusrsctp -lsrtp2 -lssl -lcrypto -lpthread \
  -o "$OUT/libdatachannel-peer"
