#!/usr/bin/env bash
# Pins down the illegal instruction the key_residue_portable pass hit (run 46317007025): every test
# binary died at start-up under `qemu-x86_64 -cpu max,-aes,...` while plain `-cpu max` ran.
#
#   bash scripts/dev/qemu-sigill-diagnose.sh
#
# 1. Builds the smallest test binary (rtci-crypto's portable_paths, with the AWS-LC provider)
#    with debug symbols.
# 2. Under the failing CPU and under the named model that failed first (Nehalem), runs it with
#    qemu's gdbstub and prints, from gdb, the faulting instruction, the bytes at the faulting
#    address and the backtrace (symbols: Rust, AWS-LC's C, ring's C, glibc).
# 3. Bisects: `max` minus ONE feature at a time, and `max` minus the whole list but one feature
#    added back at a time, each run reported pass / SIGILL.
# 4. Prints the CPUID leaves 1 and 7 the guest sees under the failing CPU (a tiny probe built with
#    the same toolchain), so an inconsistent subtraction (a sub-feature still advertised after its
#    parent was removed) shows.
set -uo pipefail

sudo apt-get update -qq && sudo apt-get install -y -qq qemu-user gdb jq binutils >/dev/null
qemu-x86_64 --version | head -1

export CARGO_PROFILE_RELEASE_DEBUG=true
bin=$(cargo test --release -p rtci-crypto --features crypto-aws-lc-rs --test portable_paths --no-run \
    --message-format=json 2>/dev/null |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "portable_paths" and .executable != null) | .executable' |
    tail -1)
echo "binary: $bin"
[ -x "$bin" ] || { echo "no binary"; exit 2; }

feats="aes pclmulqdq sha-ni vaes vpclmulqdq avx avx2 fma f16c avx512f avx512dq avx512bw avx512vl"
full="max$(printf ',-%s' $feats)"

run() { # cpu -> prints pass / SIGILL / exit N
    qemu-x86_64 -cpu "$1" "$bin" >/dev/null 2>&1
    case $? in 0) echo pass ;; 132) echo SIGILL ;; *) echo "exit $?" ;; esac
}

for cpu in "$full" Nehalem; do
    echo "== gdb under -cpu $cpu"
    qemu-x86_64 -g 1234 -cpu "$cpu" "$bin" >/tmp/qemu-gdb.out 2>&1 &
    qpid=$!
    sleep 2
    timeout 120 gdb -q -batch -nx \
        -ex 'set pagination off' -ex 'set confirm off' \
        -ex 'target remote :1234' -ex 'continue' \
        -ex 'info registers rip' -ex 'x/8i $pc' -ex 'x/16xb $pc' \
        -ex 'info symbol $pc' -ex 'bt 30' \
        "$bin" 2>&1 | grep -v '^warning: ' | tail -70
    kill $qpid 2>/dev/null
    wait $qpid 2>/dev/null
done

echo "== bisect: max minus one feature"
for f in $feats; do echo "max,-$f: $(run "max,-$f")"; done
echo "== bisect: the full subtraction with one feature added back"
for f in $feats; do
    cpu="max"
    for g in $feats; do [ "$g" = "$f" ] || cpu="$cpu,-$g"; done
    echo "all but -$f: $(run "$cpu")"
done
echo "== control: max: $(run max); Nehalem: $(run Nehalem); Westmere: $(run Westmere); qemu64: $(run qemu64)"

echo "== CPUID the guest sees under the full subtraction"
cat > /tmp/cpuid.rs <<'EOF'
fn main() {
    use std::arch::x86_64::{__cpuid, __cpuid_count};
    let l1 = unsafe { __cpuid(1) };
    let l7 = unsafe { __cpuid_count(7, 0) };
    let l71 = unsafe { __cpuid_count(7, 1) };
    println!("leaf1 ecx={:#010x} edx={:#010x}", l1.ecx, l1.edx);
    println!("leaf7.0 ebx={:#010x} ecx={:#010x} edx={:#010x}", l7.ebx, l7.ecx, l7.edx);
    println!("leaf7.1 eax={:#010x}", l71.eax);
    println!("osxsave={} avx={} aes={} pclmul={} gfni={} avx512f={} avx512vl={} vaes={} sha={}",
        l1.ecx >> 27 & 1, l1.ecx >> 28 & 1, l1.ecx >> 25 & 1, l1.ecx >> 1 & 1,
        l7.ecx >> 8 & 1, l7.ebx >> 16 & 1, l7.ebx >> 31 & 1, l7.ecx >> 9 & 1, l7.ebx >> 29 & 1);
}
EOF
rustc -O -o /tmp/cpuid /tmp/cpuid.rs
for cpu in max "$full"; do echo "-cpu $cpu"; qemu-x86_64 -cpu "$cpu" /tmp/cpuid; done
exit 0
