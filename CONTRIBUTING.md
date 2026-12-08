# Contributing to rtci

Thank you for helping. Bug reports, interop reports, documentation fixes and pull requests are
all welcome. Security problems are not reported here: follow [SECURITY.md](SECURITY.md).

By taking part you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

## Reporting a bug or an interop problem

Open an issue with the bug template. The most useful reports have:

- the rtci version (or commit), the crates and features you build with, and the platform;
- the peer on the other side (browser and version, or the stack and version), and the
  `BehaviourProfile` you use;
- the descriptions both sides set (SDP), and a log at `debug` level from the `log` crate;
- for a parsing or state problem, a minimised input or a failing test.

## Before a pull request

1. **Open an issue first for anything larger than a fix**, so that the approach can be agreed
   before you write it.
2. **Every behaviour change comes with a test that fails without it.** The clause audit
   ([docs/conformance-status.md](docs/conformance-status.md),
   [docs/conformance/audit/RULES.md](docs/conformance/audit/RULES.md)) cites tests by name, and
   mutation testing ([docs/mutation-testing.md](docs/mutation-testing.md)) checks that they fail
   when the behaviour is taken out.
3. **The defaults follow the RFCs.** Where a browser or a deployed peer chooses differently, the
   other choice is a setting of `SettingEngineBuilder` (or `MediaEngine`, or the interceptor
   options) and a row of the behaviour profiles (`BehaviourProfile::Chrome` and the others,
   [docs/behaviour-profiles.md](docs/behaviour-profiles.md)), not a change of the default. Where
   the RFC text itself is in doubt, [docs/conformance/draft-work.md](docs/conformance/draft-work.md)
   records how it was decided.
4. **No I/O and no clock in the engine.** The protocol crates take every time as an `Instant`
   argument and never touch a socket; sockets and timers belong to the driver
   (`examples/stream-driver`) or the application.
5. **Add a line to `CHANGELOG.md` under `[Unreleased]`.** Released sections are never edited
   (CI compares them with the last release tag). A change that moves a measured figure (a
   benchmark, the capacity instrument, a CI job's time) also adds a row to
   [docs/performance.md](docs/performance.md) and a `Performance: <row id>` line.
6. **Keep the public API stable within a minor line.** While the version is `0.x`, a patch
   release never breaks the API; `semver.yml` (cargo-semver-checks) runs on every pull request
   ([docs/semver.md](docs/semver.md)).

## Building and checking

The minimum supported Rust version is 1.89; the crates use edition 2024. The default crypto
provider (ring) needs a C compiler.

```bash
cargo build --workspace
cargo test --workspace                          # the suite; CI runs it with cargo-nextest
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# The repository's own gates (Python 3, standard library only, no build)
python3 scripts/check-test-inventory.py --check   # no ignored, orphaned or hidden test
python3 scripts/audit-count.py --check            # the clause audit's counts
python3 scripts/check-changelog-released.py       # released CHANGELOG sections unchanged
python3 scripts/check-fuzz-registry.py            # every fuzz target built and run
```

Fuzzing needs a nightly toolchain and cargo-fuzz; each crate's `fuzz/` directory has its
targets and committed seeds ([fuzz/corpus/README.md](fuzz/corpus/README.md)). A crash input
dropped into `<crate>/fuzz/regressions/<target>/` is replayed by `cargo test -p <crate>`.

The browser and peer interop matrix runs in a Docker test environment on Linux
(`scripts/test-env/run.sh`, [docs/interop.md](docs/interop.md)); CI runs it on pull requests
from branches of this repository.

## Commits and licence

Write commit messages that say what changed and why. If a tool wrote part of a change, say so
with a `Co-Authored-By:` trailer, as this repository's commits do.

rtci is licensed under MIT or Apache-2.0, at your option. Unless you say otherwise, a
contribution you submit for inclusion is licensed the same way, without any additional terms or
conditions.
