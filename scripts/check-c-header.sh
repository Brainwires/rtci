#!/usr/bin/env bash
# Verifies that the committed C header rtci-c/include/rtci.h matches what cbindgen generates
# from rtci-c/src/lib.rs using rtci-c/cbindgen.toml.
#
# Usage:
#   scripts/check-c-header.sh          # check for drift (default, what CI runs)
#   scripts/check-c-header.sh --write  # regenerate rtci-c/include/rtci.h in place
set -euo pipefail

cd "$(dirname "$0")/.."

if ! command -v cbindgen >/dev/null 2>&1; then
    echo "error: cbindgen not found in PATH (install via cargo install --locked cbindgen or brew install cbindgen)" >&2
    exit 2
fi

HEADER="rtci-c/include/rtci.h"
CONFIG="rtci-c/cbindgen.toml"

if [ "${1:-}" = "--write" ]; then
    mkdir -p "$(dirname "$HEADER")"
    cbindgen --config "$CONFIG" --crate rtci-c --output "$HEADER"
    echo "Regenerated $HEADER"
    exit 0
fi

TMP="$(mktemp "${TMPDIR:-/tmp}/rtci-h.XXXXXX")"
trap 'rm -f "$TMP"' EXIT

cbindgen --config "$CONFIG" --crate rtci-c --output "$TMP"

if ! diff -u "$HEADER" "$TMP"; then
    echo "" >&2
    echo "error: $HEADER is out of date with rtci-c/src/lib.rs." >&2
    echo "Regenerate with: scripts/check-c-header.sh --write" >&2
    exit 1
fi

echo "C header up to date: $HEADER matches cbindgen output."
