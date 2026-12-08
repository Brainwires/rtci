#!/usr/bin/env python3
"""Allocation sites per packet, by the deepest rtci frame (the 0.7 packet-path work, #123).

Reads the folded allocation stacks ``profile.sh --heap`` writes (``heaptrack_print
--print-flamegraph ... --flamegraph-cost-type allocations``, demangled by ``rustfilt``: one
``frame;frame;...;leaf calls`` line per stack, the root first) and attributes each stack's
allocation calls to its deepest frame in an rtci crate (``rtci::``, ``rtci_interceptor::``,
``<rtci_rtp::... as ...>::``, ...): the engine function that asked for the memory, whatever
``alloc``, ``Vec`` or ``Box`` frames lie below it. A stack with no rtci frame (the bench driver,
tokio, the standard library on its own) counts as outside the engine.

heaptrack's command line records a whole run; it cannot start at the end of the warm-up. So the
measured window is taken by subtraction: ``--baseline`` is the same scenario run with a window of
zero seconds (connecting, the warm-up and the teardown alone), and what it allocated at each site
is taken off the full run's. The difference is divided by ``--packets``, the packets sent in the
window. Two runs of a real-time scenario differ a little, so a site can come out slightly
negative; those are shown as they are.

Usage: ``heap_sites.py --full F.folded [--baseline B.folded] --packets N [--top N]``
"""

from __future__ import annotations

import argparse
import re
import sys
from collections import Counter
from pathlib import Path

# A frame in an rtci crate: a path that starts with `rtci::` or `rtci_<crate>::`, at the start
# of the frame or after `<`, `&`, `(`, a space or a comma (trait impls, references, tuples).
RTCI = re.compile(r"(?:^|[<&(, ])rtci(?:_[a-z0-9_]+)?::")
# The comparison harness's own driver, which is not the engine whatever it calls into.
BENCH = re.compile(r"(?:^|[<&(, ])bench_(?:rtci|common)::")
# A legacy-mangled symbol's hash, and heaptrack's "in <module>" or source suffixes.
NOISE = re.compile(r"::h[0-9a-f]{16}$|\s+\(in [^)]*\)$|\s+at [^;]*$")


def read_folded(path: Path) -> list[tuple[list[str], int]]:
    stacks = []
    for line in path.read_text(errors="replace").splitlines():
        stack, _, count = line.rpartition(" ")
        if not stack or not count.lstrip("-").isdigit():
            continue
        stacks.append((stack.split(";"), int(count)))
    return stacks


def site(frames: list[str]) -> str | None:
    """The deepest frame of an rtci crate, without its hash; `None` when there is none."""
    for frame in reversed(frames):
        if BENCH.search(frame):
            return None
        if RTCI.search(frame):
            return NOISE.sub("", frame.strip())
    return None


def by_site(stacks: list[tuple[list[str], int]]) -> Counter[str]:
    sites: Counter[str] = Counter()
    for frames, calls in stacks:
        sites[site(frames) or "(outside rtci: the bench driver, tokio, std)"] += calls
    return sites


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--full", type=Path, required=True)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--packets", type=int, required=True)
    parser.add_argument("--top", type=int, default=40)
    args = parser.parse_args()
    if args.packets <= 0:
        print("--packets must be positive", file=sys.stderr)
        return 2

    full = by_site(read_folded(args.full))
    window = Counter(full)
    if args.baseline and args.baseline.is_file():
        base = by_site(read_folded(args.baseline))
        window.subtract(base)
        how = (f"the full run less a run with a window of zero seconds (`{args.baseline.name}`: "
               "connecting, warm-up and teardown), divided by the packets sent in the window")
    else:
        how = ("the whole run divided by the packets sent in the window: no zero-window run to "
               "subtract, so connecting, the warm-up and the teardown are included")

    outside = "(outside rtci: the bench driver, tokio, std)"
    engine = sum(n for s, n in window.items() if s != outside)
    print(f"Allocation calls by the deepest rtci frame, per packet sent ({args.packets} packets): "
          f"{how}.")
    print()
    print(f"In the engine: {engine / args.packets:.2f} per packet; outside it: "
          f"{window[outside] / args.packets:.2f}.")
    print()
    print("| calls / packet | calls | deepest rtci frame |")
    print("|---:|---:|---|")
    shown = [(s, n) for s, n in window.most_common() if s != outside][: args.top]
    for name, calls in shown:
        cell = name.replace("|", "\\|")
        print(f"| {calls / args.packets:.3f} | {calls} | `{cell}` |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
