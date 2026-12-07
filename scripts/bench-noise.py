#!/usr/bin/env python3
"""How far apart the bench gate's two trees come out, per benchmark, from its job logs.

`scripts/bench-compare.sh` prints every round's bencher lines in a group named
``base-<r>.txt`` / ``head-<r>.txt``, and the line ``base <sha>, head <sha>, ...`` before them.
This reads one or more job logs (``gh api repos/<owner>/<repo>/actions/jobs/<id>/logs``) and
prints, per benchmark of each log, what `scripts/bench-compare.py`'s separation rule looks at:
``sep`` = the head's fastest round over the base's slowest, less one (positive: every head round
slower than every base round), over how many rounds of each tree it was measured (two, or six
for a bench the gate measured again), and the ratio of the medians.

Run it on the logs of jobs whose base and head have the same code under the benches (a release
pull request that changed nothing the benches reach) and the figures are the gate's noise on that
runner kind: the separation threshold (``DEFAULT_SEPARATION``, 5 %) must stay above what they
reach over the confirmation rounds. ``--summary`` prints the distribution instead of the rows.

Usage: ``python3 scripts/bench-noise.py [--summary] LOG [LOG ...]``.
Tests: ``python3 scripts/test_bench_noise.py``.
"""

from __future__ import annotations

import argparse
import re
import statistics
import sys
from dataclasses import dataclass
from pathlib import Path

HEADER = re.compile(r"base (?P<base>[0-9a-f]{7,40}), head (?P<head>[0-9a-f]{7,40})")
GROUP = re.compile(
    r"##\[group\](?P<kind>base|head)-(?P<round>\d+)\.txt: \d+ bench lines\n(?P<body>.*?)##\[endgroup\]",
    re.S,
)
LINE = re.compile(r"test (?P<name>\S.*?) \.\.\. bench:\s+(?P<ns>[\d,]+(?:\.\d+)?) ns/iter")
TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\dT[\d:.]+Z ", re.M)


@dataclass
class Spread:
    log: str
    bench: str
    rounds: int
    ratio: float
    sep: float


def spreads(text: str, log: str = "") -> list[Spread]:
    """One `Spread` per benchmark measured in at least two rounds of each tree."""
    text = TIMESTAMP.sub("", text)
    figures: dict[str, dict[str, list[float]]] = {}
    for group in GROUP.finditer(text):
        for line in LINE.finditer(group["body"]):
            per_tree = figures.setdefault(line["name"], {"base": [], "head": []})
            per_tree[group["kind"]].append(float(line["ns"].replace(",", "")))
    out = []
    for bench, trees in sorted(figures.items()):
        base, head = trees["base"], trees["head"]
        if len(base) < 2 or len(head) < 2 or min(base) <= 0:
            continue
        out.append(Spread(
            log=log,
            bench=bench,
            rounds=min(len(base), len(head)),
            ratio=statistics.median(head) / statistics.median(base),
            sep=min(head) / max(base) - 1,
        ))
    return out


def summary(rows: list[Spread], threshold: float) -> str:
    lines = []
    for rounds in sorted({r.rounds for r in rows}):
        seps = sorted(r.sep for r in rows if r.rounds == rounds)
        over = sum(s > threshold for s in seps)
        lines.append(
            f"{rounds} rounds: {len(seps)} benchmark measurements, sep max {seps[-1]:+.3f}, "
            f"median {statistics.median(seps):+.3f}, over {threshold:.0%}: {over}"
        )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    parser.add_argument("logs", nargs="+", type=Path)
    parser.add_argument("--summary", action="store_true")
    parser.add_argument("--threshold", type=float, default=0.05)
    args = parser.parse_args(argv)
    rows: list[Spread] = []
    for path in args.logs:
        text = path.read_text(encoding="utf-8", errors="replace")
        found = spreads(text, path.name)
        if not HEADER.search(text) or not found:
            print(f"{path}: no bench-compare rounds", file=sys.stderr)
        rows.extend(found)
    if args.summary:
        print(summary(rows, args.threshold))
    else:
        print("log\tbench\trounds\tratio\tsep")
        for r in rows:
            print(f"{r.log}\t{r.bench}\t{r.rounds}\t{r.ratio:.4f}\t{r.sep:+.4f}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
