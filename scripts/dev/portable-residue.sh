#!/usr/bin/env bash
# The key residue measurements on the providers' portable code paths, under emulated x86-64 CPUs
# (qemu-user), one leg per argument, each "<qemu -cpu value>|<instructions the CPU must lack>":
#
#   bash scripts/dev/portable-residue.sh 'Nehalem|aes,pclmulqdq,sha,avx,vaes,vpclmulqdq' \
#       'qemu64|aes,pclmulqdq,sha,avx,ssse3,vaes,vpclmulqdq'          # ubuntu-22.04
#   bash scripts/dev/portable-residue.sh 'max,-aes,-pclmulqdq,-sha-ni,-vaes,-vpclmulqdq|aes,pclmulqdq,sha,vaes,vpclmulqdq'   # ubuntu-latest
#
# Under each leg, EXACTLY the steps of cargo.yml's `key_residue_portable` job, with the same
# cargo arguments: the precondition (rtci-crypto tests/portable_paths.rs); and, unless the leg
# names nothing missing (the control), the depth probe (rtci-crypto record_stack_erasure_tests),
# the SRTP and DTLS key residue measurements and the freed-memory tests. Keep the two in step. Each step's raw output goes to a file of its own ($PORTABLE_OUT, default
# target/portable-residue); the lines that matter are printed IN FULL (whole lines, patterns in
# $PORTABLE_OUT/patterns); a step whose output has no "test result" line gets its last 60 raw
# lines printed instead. The exit status is non-zero when any step failed.
#
# PORTABLE_ONLY="<step names>" runs only those steps (a diagnostic: e.g. "precondition model
# freed-srtp"; `model` is the portable AES model's self-test alone, not a cargo.yml step).
# RTCI_HEAP_DIAG=1 makes key_schedule_erasure print a DIAG line per form found in freed memory.
set -uo pipefail

[ "$#" -ge 1 ] || { sed -n '2,16p' "$0" >&2; exit 2; }
out=${PORTABLE_OUT:-target/portable-residue}
mkdir -p "$out"
# A target directory of its own per OS image: a restored build cache from another image holds C
# objects compiled against that image's glibc headers, which do not link here (ubuntu-latest's
# `__isoc23_sscanf` on ubuntu-22.04, run 46325334013).
image=$( (. /etc/os-release 2>/dev/null; printf '%s-%s' "${ID:-os}" "${VERSION_ID:-unknown}") )
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target/portable-$image}
echo "target directory: $CARGO_TARGET_DIR"

if ! command -v qemu-x86_64 >/dev/null 2>&1; then
    sudo apt-get update -qq && sudo apt-get install -y -qq qemu-user >/dev/null
fi
qemu-x86_64 --version | head -1

patterns=$out/patterns
cat > "$patterns" <<'EOF'
(FORM|SUMMARY|LEFT|INVENTORY|NOTE|PORTABLE PASS)[ ]
STAGE .*[|][1-9][0-9]* key forms left
HEAP .*left in freed memory [1-9]
^DIAG
PORTABLE MODEL
TOO SHALLOW
RECORD DEPTH
CPU FEATURES
panicked at
assertion
left:
right:
test result:
^error
EOF

features=crypto-aws-lc-rs
status=0

# Build every test binary first, natively, so that a build failure shows as one.
for package in rtci-crypto rtci-srtp rtci-dtls rtci-sframe; do
    if ! cargo test --release --no-run -p "$package" --features "$features" > "$out/build-$package.log" 2>&1; then
        echo "== BUILD FAILED: $package"
        tail -60 "$out/build-$package.log"
        status=1
    fi
done
if ! cargo test --release --no-run -p rtci --test dtls_secret_erasure --test dtls_srtp_keying_material_erasure > "$out/build-rtci.log" 2>&1; then
    echo "== BUILD FAILED: rtci"
    tail -60 "$out/build-rtci.log"
    status=1
fi
[ "$status" -eq 0 ] || exit "$status"

step() { # name, then the cargo test arguments exactly as cargo.yml passes them
    local name=$1
    shift
    if [ -n "${PORTABLE_ONLY:-}" ] && ! [[ " $PORTABLE_ONLY " == *" $name "* ]]; then
        return
    fi
    local log=$out/$leg_file-$name.log
    echo "---- $leg: $name"
    cargo test --release "$@" > "$log" 2>&1
    local result=$?
    grep -a -E -f "$patterns" "$log"
    # A panic's message is on the lines after "panicked at".
    if grep -a -q 'panicked at' "$log"; then
        echo "(panic messages)"
        grep -a -A4 'panicked at' "$log" | grep -a -v -E '^--$|^note: run with'
    fi
    if ! grep -a -q 'test result:' "$log"; then
        echo "(no 'test result' line: the last 60 raw lines of $log)"
        tail -60 "$log"
    fi
    echo "---- $leg: $name: exit $result"
    [ "$result" -eq 0 ] || status=1
}

for arg in "$@"; do
    leg=${arg%%|*}
    missing=${arg#*|}
    [ "$missing" != "$arg" ] || missing=""
    leg_file=$(printf '%s' "$leg" | tr -c 'A-Za-z0-9.-' '_')
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="qemu-x86_64 -cpu $leg"
    export RTCI_EXPECT_PORTABLE_CRYPTO="$missing"
    echo "==== leg: -cpu $leg (must lack: ${missing:-nothing})"
    # cargo.yml key_residue_portable, step by step.
    step precondition --package rtci-crypto --features crypto-aws-lc-rs --test portable_paths -- --nocapture
    [ -n "$missing" ] || continue # the control runs the precondition only
    if [ -n "${PORTABLE_ONLY:-}" ]; then
        step model --package rtci-srtp --features crypto-aws-lc-rs --test key_residue the_portable_aes_model -- --nocapture
    fi
    step depth-probe --package rtci-crypto --features crypto-aws-lc-rs --lib record_stack_erasure_tests -- --nocapture
    step srtp-residue --package rtci-srtp --features crypto-aws-lc-rs --test key_residue -- --nocapture --test-threads=1
    step dtls-residue --package rtci-dtls --features crypto-aws-lc-rs --test key_residue -- --nocapture --test-threads=1
    step freed-srtp --package rtci-srtp --features crypto-aws-lc-rs --test key_erasure --test key_schedule_erasure
    step freed-sframe --package rtci-sframe --features crypto-aws-lc-rs --test key_erasure
    step freed-dtls --package rtci --test dtls_secret_erasure --test dtls_srtp_keying_material_erasure
done
unset CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER RTCI_EXPECT_PORTABLE_CRYPTO
echo "==== raw outputs: $out"
exit "$status"
