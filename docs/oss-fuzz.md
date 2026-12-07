# OSS-Fuzz

rtci's fuzzing has two halves. `.github/workflows/fuzz.yml` is the per-change and per-release
smoke run: an ordinary pull request fuzzes the stateful and round-trip parser targets of the
crates it reaches for 60 s each, and the release gate (a push to master, a tag, a dispatch, a
pull request from a `train/`, `rel/` or `release/` branch) builds every one of the 167 targets
and runs each for 30 to 60 s, in shards of at most ten minutes of fuzzing
(`scripts/fuzz-plan.py`). Neither finds what only hours of fuzzing find. That is the other half:
[OSS-Fuzz](https://github.com/google/oss-fuzz), which runs every target continuously on Google's
machines, at no cost to our runner pools, once the project is enrolled.

The project is **not enrolled yet**. `oss-fuzz/` holds the three files an enrolment submits:

| File | What it is |
|---|---|
| `oss-fuzz/project.yaml` | the project: homepage, repository, language `rust`, libFuzzer with AddressSanitizer, the contact (see below) |
| `oss-fuzz/Dockerfile` | the build image, on `gcr.io/oss-fuzz-base/base-builder-rust`; clones `main_repo` |
| `oss-fuzz/build.sh` | builds every target of every fuzz crate (`FUZZ_CRATES`) with `cargo fuzz build --release --debug-assertions` into `$OUT` as `<crate>_<target>` (`rtci_sctp_packet_roundtrip`), with a seed corpus (`<fuzzer>_seed_corpus.zip`: the committed `corpus/<target>` and `regressions/<target>` inputs) and an options file (`malloc_limit_mb = 512`, the CI's bound) |

`scripts/check-fuzz-registry.py` (the `Test inventory` job) fails when a fuzz crate is missing
from `build.sh` or from `fuzz.yml`, so the three stay in step as targets are added.

## Submitting

1. Fill `primary_contact` in a copy of `oss-fuzz/project.yaml` with the maintainer's address
   (a Google account, for ClusterFuzz's dashboard and the reports; add others to `auto_ccs`).
   The address is deliberately not committed here: `SECURITY.md` routes reports through
   GitHub's private vulnerability reporting.
2. Build and check locally with OSS-Fuzz's helper, against this checkout:

       git clone https://github.com/google/oss-fuzz && cd oss-fuzz
       mkdir projects/rtci && cp <rtci>/oss-fuzz/{project.yaml,Dockerfile,build.sh} projects/rtci/
       python3 infra/helper.py build_image rtci
       python3 infra/helper.py build_fuzzers --sanitizer address rtci <rtci>
       python3 infra/helper.py check_build rtci
       python3 infra/helper.py run_fuzzer rtci rtci_sctp_packet_roundtrip -- -max_total_time=60

   `check_build` runs each target briefly and fails on one that crashes at once or was built
   without the sanitizer.
3. Open a pull request against google/oss-fuzz adding `projects/rtci/` (their
   [new project guide](https://google.github.io/oss-fuzz/getting-started/new-project-guide/)
   and its Rust page). OSS-Fuzz accepts projects with a significant user base or critical to
   the global IT infrastructure; say what depends on rtci in the pull request.
4. After acceptance: reports arrive at the contact address and on the ClusterFuzz dashboard,
   private until fixed (OSS-Fuzz's disclosure deadline: 90 days, or 30 days after the fix).
   A crash is fixed as any other: the input goes into `<crate>/fuzz/regressions/<target>/`
   (replayed by the crate's ordinary tests, `fuzz/corpus/README.md`), and the advisory follows
   `SECURITY.md`. Update `docs/conformance.md`, `docs/conformance/w7.md` and
   `oss-fuzz/README.md`, which say the project is not enrolled.

## Keeping the build working

`build.sh` is not run by our CI (an OSS-Fuzz image build is about 30 minutes and its base image
moves). What CI does check is that every target builds with cargo-fuzz: the release gate of
`fuzz.yml` runs `cargo fuzz build` over every target of every crate. Run step 2 before
submitting, and after a change to the fuzz crates' layout, their features or the toolchain.
