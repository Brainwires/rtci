# OSS-Fuzz build files

The files an [OSS-Fuzz](https://github.com/google/oss-fuzz) enrolment submits as
`projects/rtci/` (how: `docs/oss-fuzz.md`). The project is not enrolled yet.

- `project.yaml`: the project file; `primary_contact` is filled in the submitted copy only.
- `Dockerfile`: the build image, on `gcr.io/oss-fuzz-base/base-builder-rust`.
- `build.sh`: builds every target of every fuzz crate into `$OUT`, with seed corpora and
  options. It lists every fuzz crate (`FUZZ_CRATES`), which `scripts/check-fuzz-registry.py`
  checks against the fuzz directories and `.github/workflows/fuzz.yml`.

Security reports go through the repository's private vulnerability reporting (`SECURITY.md`).
