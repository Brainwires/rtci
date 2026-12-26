#!/bin/bash -eu
#
# OSS-Fuzz build script for rtci
# https://google.github.io/oss-fuzz/getting-started/new-project-guide/rust-lang/
#
# This script is run inside the OSS-Fuzz Docker container.
# $OUT is the output directory for fuzz target binaries.
# $LIB_FUZZING_ENGINE is the fuzzing engine flags.
# $CFLAGS / $CXXFLAGS / $RUSTFLAGS are set by the base image.

cd "$SRC/rtci"

# Build all fuzz targets for each crate.
# cargo-fuzz compiles with --release and links libFuzzer automatically
# when RUSTFLAGS contains the libfuzzer flags provided by oss-fuzz.

FUZZ_CRATES=(
    rtci-dtls
    rtci-sctp
    rtci-rtcp
    rtci-sdp
    rtci-stun
    rtci-rtp
    rtci-srtp
    rtci-ice
    rtci-turn
    rtci-mdns
    rtci-datachannel
    rtci-media
    rtci-shared
    rtci-sframe
    rtci-video
    rtci-ingest
    rtci-record
    rtci-moq
    rtci-terminal
    rtci-turn-ebpf
    rtci
)

for CRATE in "${FUZZ_CRATES[@]}"; do
    # The `rtci` crate is the workspace root, so its fuzz crate is ./fuzz.
    if [ "$CRATE" = rtci ]; then
        pushd fuzz
    else
        pushd "$CRATE/fuzz"
    fi

    # List all fuzz targets for this crate (fail build if cargo-fuzz is broken)
    TARGETS=$(cargo fuzz list)
    if [ -z "$TARGETS" ]; then
        echo "ERROR: No fuzz targets found for $CRATE" >&2
        exit 1
    fi

    for TARGET in $TARGETS; do
        cargo fuzz build \
            --fuzz-dir . \
            --release \
            --debug-assertions \
            "$TARGET"

        # Copy the compiled binary to $OUT, with its committed seeds and regressions as the
        # seed corpus OSS-Fuzz starts from (`<fuzzer>_seed_corpus.zip`).
        OUTPUT_PATH="$OUT/${CRATE//-/_}_$TARGET"
        # Flat, one name per file: an upstream crash case is in both directories, so the
        # regressions are prefixed.
        SEEDS=$(mktemp -d)
        if [ -d "corpus/$TARGET" ]; then
            find "corpus/$TARGET" -type f -exec cp {} "$SEEDS/" \;
        fi
        if [ -d "regressions/$TARGET" ]; then
            for FILE in "regressions/$TARGET"/*; do
                if [ -f "$FILE" ]; then cp "$FILE" "$SEEDS/regression-$(basename "$FILE")"; fi
            done
        fi
        if [ -n "$(ls -A "$SEEDS")" ]; then
            (cd "$SEEDS" && zip -q "${OUTPUT_PATH}_seed_corpus.zip" ./*)
        fi
        rm -rf "$SEEDS"
        # The CI's allocation bound (fuzz.yml): one allocation sized by a length field is a
        # finding, not an out-of-memory.
        printf '[libfuzzer]\nmalloc_limit_mb = 512\n' > "${OUTPUT_PATH}.options"
        if [ -f "target/x86_64-unknown-linux-gnu/release/$TARGET" ]; then
            cp "target/x86_64-unknown-linux-gnu/release/$TARGET" "$OUTPUT_PATH"
        elif [ -f "target/release/fuzzing/$TARGET" ]; then
            cp "target/release/fuzzing/$TARGET" "$OUTPUT_PATH"
        else
            echo "ERROR: Failed to locate built fuzz target binary for $CRATE/$TARGET" >&2
            exit 1
        fi
    done

    popd
done

echo "OSS-Fuzz build complete. Targets in $OUT:"
ls "$OUT/" | grep -v -e '\.options$' -e '_seed_corpus\.zip$' || true
