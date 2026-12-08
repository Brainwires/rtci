#!/usr/bin/env python3
"""Summarises the folded stacks `profile.sh` wrote (issue #121): where the samples of each
scenario went, as Markdown.

For each ``<scenario>.folded`` (inferno-collapse-perf output: ``frame;frame;...;leaf count``,
kernel frames marked ``_[k]``) in ``--dir``, with the driver's ``<scenario>.json`` beside it:

* the driver's figures for the run (the run was profiled, so they are slower than unprofiled);
* self time by component, from each sample's leaf frame: the stream driver, each engine crate,
  tokio, the channels, the allocator, memcpy, crypto, the kernel, the rest;
* inclusive time of the paths that separate the driver from the engine (a sample counts once
  for each path any of its frames is on);
* the hottest leaf functions.

Usage: ``profile_summary.py --dir DIR [--top N]``.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

# Leaf frame -> component, first match wins.
COMPONENTS: list[tuple[str, re.Pattern[str]]] = [
    ("kernel", re.compile(r"_\[k\]$")),
    ("allocator", re.compile(r"^(?:__libc_)?(?:malloc|free|cfree|realloc|calloc)$|^_int_(?:malloc|free|realloc)|"
                             r"^__rust_(?:alloc|dealloc|realloc)|^alloc::alloc::|^tcache|^malloc_consolidate|^unlink_chunk")),
    ("memcpy/memset", re.compile(r"^__mem(?:move|cpy|set|cmp)|^mem(?:move|cpy|set|cmp)|_erms$|_avx")),
    ("crypto", re.compile(r"^ring::|^ring_core_|^aws_lc|^GFp_|^aes_|^gcm_|^sha1_|^sha256_|^ChaCha|^chacha|^poly1305|aesni|_ghash|^bn_")),
    ("tokio", re.compile(r"^tokio::")),
    ("channels", re.compile(r"^async_channel::|^event_listener|^concurrent_queue|^futures_core|^parking")),
    ("stream-driver", re.compile(r"^rtci_stream_driver::|<rtci_stream_driver::")),
    ("sctp", re.compile(r"rtci_sctp::")),
    ("dtls", re.compile(r"rtci_dtls::")),
    ("srtp", re.compile(r"rtci_srtp::")),
    ("interceptor", re.compile(r"rtci_interceptor::")),
    ("ice/stun", re.compile(r"rtci_ice::|rtci_stun::|rtci_mdns::")),
    ("rtp/rtcp", re.compile(r"rtci_rtp::|rtci_rtcp::")),
    ("datachannel", re.compile(r"rtci_datachannel::")),
    ("engine (rtci)", re.compile(r"^<?rtci::|rtci_shared::|rtci_sansio::|sansio::")),
    ("bench driver", re.compile(r"bench_rtci::|bench_common::")),
    ("std/core", re.compile(r"^<?(?:core|std|alloc|hashbrown|bytes)::")),
]

# Inclusive paths: name -> predicate over one frame.
PATHS: list[tuple[str, re.Pattern[str]]] = [
    ("driver: PeerTask::run", re.compile(r"PeerTask::run")),
    ("driver: PeerDriver::step", re.compile(r"PeerDriver::step")),
    ("driver: PeerDriver::flush", re.compile(r"PeerDriver::flush")),
    ("driver: socket read loop", re.compile(r"rtci_stream_driver::peer::read_loop")),
    ("pc: handle_read", re.compile(r"RTCPeerConnection.*::handle_read$")),
    ("pc: handle_timeout", re.compile(r"RTCPeerConnection.*::handle_timeout$")),
    ("pc: poll_timeout", re.compile(r"RTCPeerConnection.*::poll_timeout$")),
    ("pc: poll_write", re.compile(r"RTCPeerConnection.*::poll_write$")),
    ("pc: poll_event", re.compile(r"RTCPeerConnection.*::poll_event$")),
    ("pc: poll_read", re.compile(r"RTCPeerConnection.*::poll_read$")),
    ("pc: flush_writes", re.compile(r"::flush_writes$")),
    ("pc: pump_reads", re.compile(r"::pump_reads")),
    ("RTP sender write_rtp", re.compile(r"RTCRtpSender.*::write_rtp")),
    ("data channel send", re.compile(r"RTCDataChannel.*::send$")),
    ("interceptor chain", re.compile(r"rtci_interceptor::")),
    ("SCTP", re.compile(r"rtci_sctp::")),
    ("DTLS", re.compile(r"rtci_dtls::")),
    ("SRTP", re.compile(r"rtci_srtp::")),
    ("crypto provider", re.compile(r"^ring::|^aws_lc|ring_core_")),
    ("tokio scheduler", re.compile(r"^tokio::runtime::")),
    ("async-channel", re.compile(r"^async_channel::")),
    ("kernel: send", re.compile(r"sendmsg|sendto|sendmmsg|udp_send", re.I)),
    ("kernel: receive", re.compile(r"recvmsg|recvfrom|recvmmsg|udp_recv", re.I)),
    ("kernel: epoll / futex", re.compile(r"epoll|futex", re.I)),
    ("allocator", COMPONENTS[1][1]),
]


def read_folded(path: Path) -> list[tuple[list[str], int]]:
    out = []
    for line in path.read_text(errors="replace").splitlines():
        stack, _, count = line.rpartition(" ")
        if not stack or not count.isdigit():
            continue
        # The first frame is the thread's name.
        out.append((stack.split(";")[1:] or [stack], int(count)))
    return out


def component(leaf: str) -> str:
    for name, pattern in COMPONENTS:
        if pattern.search(leaf):
            return name
    return "other"


def summarise(name: str, stacks: list[tuple[list[str], int]], figures: dict | None, top: int) -> str:
    total = sum(n for _, n in stacks)
    lines = [f"## {name}", ""]
    if figures:
        metrics = figures.get("metrics") or {}
        lines.append(f"Driver: `{json.dumps(figures.get('params', {}))}` → status {figures.get('status')}, "
                     + ", ".join(f"{k} {v}" for k, v in metrics.items()))
        lines.append("")
    if total == 0:
        lines += ["No samples.", ""]
        return "\n".join(lines)
    lines.append(f"{total} samples.")
    lines.append("")
    by_component: Counter[str] = Counter()
    by_leaf: Counter[str] = Counter()
    by_path: Counter[str] = Counter()
    for frames, n in stacks:
        leaf = frames[-1]
        by_component[component(leaf)] += n
        by_leaf[leaf] += n
        for label, pattern in PATHS:
            if any(pattern.search(f) for f in frames):
                by_path[label] += n
    pct = lambda n: f"{100.0 * n / total:.1f}"  # noqa: E731
    lines += ["| self time by component | % |", "|---|---:|"]
    lines += [f"| {c} | {pct(n)} |" for c, n in by_component.most_common()]
    lines += ["", "| inclusive path | % |", "|---|---:|"]
    lines += [f"| {label} | {pct(by_path[label])} |" for label, _ in PATHS if by_path[label]]
    lines += ["", f"| hottest leaf functions (top {top}) | % |", "|---|---:|"]
    for leaf, n in by_leaf.most_common(top):
        shown = leaf if len(leaf) <= 140 else leaf[:137] + "..."
        lines.append(f"| `{shown.replace('|', '/')}` | {pct(n)} |")
    lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--top", type=int, default=30)
    args = parser.parse_args(argv)
    folded = sorted(args.dir.glob("*.folded"))
    if not folded:
        print("No folded stacks found.", file=sys.stderr)
        return 1
    print("# bench-rtci profile\n")
    print("Samples of the whole process (every thread), from the end of the warm-up. Self time is "
          "the leaf frame's; inlined functions count as their caller.\n")
    for path in folded:
        scenario = path.stem
        figures = None
        js = path.with_suffix(".json")
        if js.exists() and js.read_text().strip():
            try:
                figures = json.loads(js.read_text())
            except json.JSONDecodeError:
                figures = None
        print(summarise(scenario, read_folded(path), figures, args.top))
    return 0


if __name__ == "__main__":
    sys.exit(main())
