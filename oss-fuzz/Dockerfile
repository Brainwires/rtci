# OSS-Fuzz build image for rtci: copy to projects/rtci/Dockerfile in google/oss-fuzz
# (docs/oss-fuzz.md). The image clones main_repo (below); for a local build against a checkout,
# `python3 infra/helper.py build_fuzzers rtci <path to this checkout>` mounts the checkout over
# $SRC/rtci.
FROM gcr.io/oss-fuzz-base/base-builder-rust

# cmake for AWS-LC (aws-lc-sys, where a target's dependency graph enables crypto-aws-lc-rs),
# libssl-dev and pkg-config for the system lookups of the -sys crates (as before enrolment).
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake \
    libssl-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN git clone --depth 1 https://github.com/Brainwires/rtci rtci
WORKDIR $SRC/rtci
COPY build.sh $SRC/
