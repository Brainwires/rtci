#!/usr/bin/env bash
# Repeats tests/dtls_secret_erasure.rs's process-memory test under the emulated CPU of cargo.yml's
# key_residue_portable cell that failed it on master run 46921082127 ("the live exported material
# is found" missed). Under qemu-user, /proc/self/maps is emulated and shows neighbouring mappings
# with the same permissions as one line, so a search that skipped "the mapping holding the test
# thread's stack" could skip a malloc arena's heap with it.
#
#   REPS=200 bash scripts/dev/maps-merge-reps.sh
#
# Prints one REP line per run, then a summary:
#   REPS <n> pass=<p> fail=<f> merged-runs=<m>
# merged-runs counts runs that printed a MERGED line (only commits with that diagnostic do).
# Exit status: non-zero when any run failed.
set -uo pipefail

reps=${REPS:-200}
cpu=${QEMU_CPU:-max,-aes,-pclmulqdq,-sha-ni,-vaes,-vpclmulqdq}
if ! command -v qemu-x86_64 >/dev/null 2>&1; then
    sudo apt-get update -qq && sudo apt-get install -y -qq qemu-user >/dev/null
fi
qemu-x86_64 --version | head -1
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="qemu-x86_64 -cpu $cpu"
args=(--release --package rtci --test dtls_secret_erasure)
cargo test "${args[@]}" --no-run || exit 1

log=$(mktemp)
pass=0 fail=0 merged=0
for i in $(seq 1 "$reps"); do
    if cargo test -q "${args[@]}" -- process_memory_tests --nocapture > "$log" 2>&1; then
        pass=$((pass + 1)); verdict=pass
    else
        fail=$((fail + 1)); verdict=fail
        grep -E "panicked|MERGED|UNREADABLE|^BEFORE" "$log" | head -20
    fi
    m=$(grep -c '^MERGED' "$log")
    [ "$m" -gt 0 ] && merged=$((merged + 1))
    echo "REP $i $verdict merged-lines=$m"
done
grep -m3 '^MERGED' "$log"
echo "REPS $reps pass=$pass fail=$fail merged-runs=$merged"
rm -f "$log"
[ "$fail" -eq 0 ]
