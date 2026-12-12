# Platforms

Which targets rtci is built and tested for in CI, and how. Tiers:

- **tested**: the test suite runs on the target in CI.
- **tested, pure-Rust crates**: unit tests of the pure-Rust crates run on the target in CI.
- **builds**: CI checks the libraries for the target (`cargo check --lib`), with no tests run there.
- **builds, own code**: CI checks every library crate with its default features off, which
  leaves out the built-in crypto providers (ring and aws-lc-rs compile C, and cross-compiling C
  needs the target's sysroot or SDK). That checks every `target_os` branch of rtci's own Rust
  code; ring and aws-lc-rs build for these targets upstream, but CI does not build them here.
- **unknown**: not built in CI.

| Target | Tier | Where |
|---|---|---|
| `x86_64-unknown-linux-gnu` | tested | cargo.yml (every suite, feature set and profile), test-env.yml (browsers and other stacks), memory-safety.yml (Miri, sanitizers) |
| `aarch64-unknown-linux-gnu` | tested | platforms.yml `native`: workspace check plus unit/lib/bin/doc tests (`native-test`, `RTCI_EXPECT_HOST_MULTICAST=linux`) natively on our `linux-arm64` pool (`ubuntu-24.04-arm` fallback), on every pull request that touches Rust code, push to `master`/trains/releases, and dispatch |
| `aarch64-apple-darwin` | tested | cargo-macos.yml (the workspace suite and the key residue measurements on macOS arm64) |
| `x86_64-pc-windows-msvc` | tested | cargo.yml (`Test (Windows)` on the release gate; the build and the test compile on every pull request) |
| `wasm32-wasip1` | tested, pure-Rust crates | platforms.yml `cross`: `--lib` unit tests under `wasmtime` for the pure-Rust crates in the next section (every pull request that touches Rust code) |
| `wasm32-unknown-unknown` | builds, some crates | platforms.yml `cross`: the crates in the next section (every pull request that touches Rust code) |
| `aarch64-apple-ios`, `x86_64-apple-ios` | builds | platforms.yml `native`: the whole workspace with ring, on macOS with Xcode's iOS SDK (every pull request that touches Rust code, push, and dispatch) |
| `aarch64-linux-android` | builds, own code | platforms.yml `cross` (every pull request that touches Rust code) |
| `x86_64-unknown-freebsd` | builds, own code | platforms.yml `cross` (every pull request that touches Rust code) |
| `x86_64-apple-darwin`, `aarch64-pc-windows-msvc`, other targets | unknown | not built in CI |

`scripts/check-platforms.sh <wasm32|wasi-test|freebsd|android|ios|native|native-test>` runs the
same checks and tests on a developer's machine once the target is installed
(`rustup target add <target>`; `wasi-test` uses `wasmtime` or `CARGO_TARGET_WASM32_WASIP1_RUNNER`).

## WebAssembly (`wasm32-unknown-unknown` and `wasm32-wasip1`)

The sans-I/O protocol crates build for the browser's WebAssembly target (`wasm32-unknown-unknown`),
and the pure-Rust crates among them run their `--lib` unit tests under `wasmtime` on
`wasm32-wasip1`. On `wasm32-unknown-unknown`, an application picks getrandom's source (its
`wasm_js` feature in a browser, or a custom source); the CI check selects getrandom's custom
backend, which a library check accepts without linking one.

| Crate | Builds (`wasm32-unknown-unknown`) | Unit tests (`wasm32-wasip1`) | Note |
|---|---|---|---|
| rtci-sdp, rtci-rtp, rtci-rtcp, rtci-shared, rtci-simnet, rtci-media, rtci-interceptor, rtci-datachannel, rtci-whip, rtci-audio | yes | yes | default features; `--lib` unit tests run under `wasmtime` |
| rtci-sctp | yes | no | builds with default features; its dev-dependency `rtci-crypto/crypto-ring` compiles C/asm for State Cookie tests |
| rtci-capture | yes | no | builds with default features (`synthetic`); `SyntheticScreen` spawns an OS worker thread, which single-threaded `wasm32-wasip1` does not support |
| rtci-crypto, rtci-stun, rtci-srtp, rtci-sframe, rtci-turn | yes, without a built-in provider | no | `default-features = false`; the application brings a `CryptoProvider`. ring's wasm32 build needs its `wasm32_unknown_unknown_js` feature and a clang with the wasm target; rtci exposes neither yet |
| rtci-dtls | no | no | the certificate verifiers take the wall clock (`UnixTime::now`), which rustls-pki-types gives on wasm32-unknown-unknown only with its `web` feature |
| rtci-ice, rtci-mdns | no | no | rtci-mdns opens sockets through socket2, which has no wasm32-unknown-unknown support, and rtci-ice depends on it |
| rtci (the peer connection), rtci-sfu, rtci-stream-driver, rtci-video | no | no | through rtci-dtls and rtci-ice above; the stream driver owns sockets and a runtime |

## Not covered yet

- No tests run on iOS, Android or FreeBSD; an Android emulator or iOS simulator run of the
  loopback data channel (roadmap #109) is still to come.
- Android and FreeBSD are not built with the C crypto providers (the runners have no NDK or
  FreeBSD sysroot).
