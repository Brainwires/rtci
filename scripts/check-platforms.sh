#!/usr/bin/env bash
# Platform builds (roadmap #109, docs/platforms.md): `cargo check --lib` of the crates that build
# for a target, no tests. platforms.yml runs it; it runs the same on a developer's machine once
# the target is installed (`rustup target add <target>`).
#
#   scripts/check-platforms.sh wasm32            wasm32-unknown-unknown, the crates that build there
#   scripts/check-platforms.sh freebsd           x86_64-unknown-freebsd, every crate's own code
#   scripts/check-platforms.sh android           aarch64-linux-android, every crate's own code
#   scripts/check-platforms.sh ios               aarch64-apple-ios and x86_64-apple-ios, the workspace
#   scripts/check-platforms.sh native            the host (aarch64 Linux in CI), the workspace
#
# "Every crate's own code" is each library crate with its default features off, which leaves
# out the built-in crypto providers (ring and aws-lc-rs compile C, and cross-compiling C for
# FreeBSD or Android needs a sysroot or the NDK the runner does not have). That still checks
# every `target_os` branch of rtci's Rust code (rtci-shared's interface enumeration, the stream
# driver's sockets); ring and aws-lc-rs build for these targets upstream. The iOS check is the
# whole workspace with its default features (ring included): Xcode's iOS SDK is on macOS
# runners. Without the SDK it falls back to the crates' own code and says so.
#
# wasm32-unknown-unknown: getrandom has no default source there; an application picks one
# (getrandom's `wasm_js` feature in a browser, or a custom source). The check selects
# getrandom's custom backend, which a library check accepts without linking one.
set -euo pipefail

cd "$(dirname "$0")/.."

# The library crates (rtci-video is added where it builds: without default features it compiles no C).
LIBS=(
    -p rtci -p rtci-audio -p rtci-c -p rtci-capture -p rtci-crypto -p rtci-datachannel -p rtci-dtls -p rtci-ice -p rtci-interceptor
    -p rtci-interceptor-derive -p rtci-mdns -p rtci-media -p rtci-rtcp -p rtci-rtp -p rtci-sctp
    -p rtci-sdp -p rtci-sframe -p rtci-sfu -p rtci-shared -p rtci-simnet -p rtci-srtp -p rtci-stun -p rtci-turn -p rtci-whip
)

# The crates that build for wasm32-unknown-unknown (docs/platforms.md lists the others and why).
WASM_DEFAULT=(-p rtci-sdp -p rtci-rtp -p rtci-rtcp -p rtci-sctp -p rtci-shared -p rtci-simnet -p rtci-media -p rtci-interceptor -p rtci-datachannel -p rtci-whip -p rtci-audio -p rtci-capture)
# These depend on a crypto provider: checked without a built-in one (the application brings its
# own `CryptoProvider`, rtci-crypto's `custom` path).
WASM_NO_PROVIDER=(-p rtci-crypto -p rtci-stun -p rtci-srtp -p rtci-sframe -p rtci-turn)

run() {
    echo "==> $*"
    "$@"
}

own_code() {
    local target=$1
    run cargo check --lib --target "$target" --no-default-features "${LIBS[@]}" -p rtci-video
    # The stream driver's sockets and runtimes (its `peer` feature needs rtci's default provider).
    run cargo check --lib --target "$target" -p rtci-stream-driver --no-default-features --features runtime-tokio,runtime-smol
}

case "${1:-}" in
    wasm32)
        export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS='--cfg getrandom_backend="custom"'
        run cargo check --lib --target wasm32-unknown-unknown "${WASM_DEFAULT[@]}"
        run cargo check --lib --target wasm32-unknown-unknown --no-default-features "${WASM_NO_PROVIDER[@]}"
        ;;
    freebsd)
        own_code x86_64-unknown-freebsd
        ;;
    android)
        own_code aarch64-linux-android
        ;;
    ios)
        if xcrun --sdk iphoneos --show-sdk-path >/dev/null 2>&1; then
            for target in aarch64-apple-ios x86_64-apple-ios; do
                run cargo check --workspace --lib --target "$target"
            done
        else
            echo "::warning::no iOS SDK (xcrun --sdk iphoneos): checking the crates' own code only, without ring"
            for target in aarch64-apple-ios x86_64-apple-ios; do
                own_code "$target"
            done
        fi
        ;;
    native)
        run cargo check --workspace --lib
        ;;
    *)
        sed -n '2,24p' "$0"
        exit 2
        ;;
esac
