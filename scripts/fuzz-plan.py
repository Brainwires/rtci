#!/usr/bin/env python3
"""The jobs of ``.github/workflows/fuzz.yml``: which targets each runs, for how long.

Reads the crate matrix of fuzz.yml (one JSON list of ``{"crate", "key", "stateful",
"parsers"}``, the ``MATRIX`` of the ``plan`` job), the fuzz crates' ``[[bin]]`` lists and the keys
the change reaches (``scripts/fuzz-crates-changed.py``), and prints the ``include`` list of the
``fuzz`` job: one entry per shard, each ``{"crate", "key", "dir", "name", "runs", "build_all",
"timeout"}``, where ``runs`` is ``target:seconds`` pairs separated by spaces.

Modes:

* ``stateful`` (an ordinary pull request, a dispatch's default before the gate): the crate's
  ``stateful`` targets for ``--duration`` seconds and its ``parsers`` for at most 60;
* ``gate`` (the release gate: a push to master, a tag, a dispatch, a pull request from a
  ``train/``, ``rel/`` or ``release/`` branch): EVERY target of every reached crate, the
  stateful ones for ``--duration`` seconds, the parsers for at most 60, every other target for
  ``--gate-seconds`` (30); each shard builds all of its crate's targets first;
* ``all`` (a dispatch): every target, the stateful ones for ``--duration``, the others for at
  most 60; with ``--long-minutes`` every target for that many minutes.

A crate's targets are packed into shards of at most ``--shard-seconds`` (600) of fuzzing each,
longest first (LPT), so the wall time of the run is about one shard's, whatever the crate; a
run of long minutes packs into shards of at most 300 minutes (the job limit is 350). A crate
whose runs fit one shard keeps the job name it had (``rtci-sctp``); otherwise the shards are
``rtci-sctp 1/3`` and so on.

Usage: ``python3 scripts/fuzz-plan.py --mode gate --keys '["sctp"]' [--matrix JSON]``
(``--matrix`` defaults to the one in fuzz.yml). Tests: ``python3 scripts/test_fuzz_plan.py``.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FUZZ_YML = ROOT / ".github" / "workflows" / "fuzz.yml"

PARSER_CAP_SECONDS = 60
GATE_OTHER_SECONDS = 30
SHARD_SECONDS = 600
LONG_SHARD_SECONDS = 300 * 60
# Building a crate's targets (all of them on the gate) and the corpus set-up, per job.
BUILD_MARGIN_MINUTES = 30


def fuzz_dir(crate: str) -> str:
    """The fuzz crate's directory, relative to the root: ``fuzz`` for the `rtci` crate."""
    return "fuzz" if crate == "rtci" else f"{crate}/fuzz"


def bins(crate: str, root: Path = ROOT) -> list[str]:
    """The ``[[bin]]`` names of a fuzz crate, in manifest order."""
    text = (root / fuzz_dir(crate) / "Cargo.toml").read_text(encoding="utf-8")
    out = []
    for block in re.split(r"^\[\[bin\]\]\s*$", text, flags=re.M)[1:]:
        name = re.search(r'^name\s*=\s*"([^"]+)"', block, flags=re.M)
        if name:
            out.append(name.group(1))
    return out


def matrix_from_yml(text: str) -> list[dict]:
    """The crate matrix of fuzz.yml: its one single-quoted JSON list."""
    tables = [json.loads(m) for m in re.findall(r"'(\[\{.*?\}\])'", text)]
    if len(tables) != 1:
        raise SystemExit(f"fuzz.yml: expected one crate matrix, found {len(tables)}")
    return tables[0]


def runs_of(entry: dict, mode: str, targets: list[str], duration: int, long_minutes: int,
            gate_seconds: int) -> list[tuple[str, int]]:
    """``(target, seconds)`` for one crate in one mode."""
    stateful = entry.get("stateful", "").split()
    parsers = entry.get("parsers", "").split()
    parser_seconds = min(duration, PARSER_CAP_SECONDS)
    if mode == "stateful":
        chosen = stateful + [t for t in parsers if t not in stateful]
    else:
        chosen = targets
    out = []
    for target in chosen:
        if long_minutes > 0:
            seconds = long_minutes * 60
        elif target in stateful:
            seconds = duration
        elif target in parsers or mode == "all":
            seconds = parser_seconds
        else:
            seconds = min(gate_seconds, parser_seconds)
        out.append((target, seconds))
    return out


def shards(runs: list[tuple[str, int]], budget: int) -> list[list[tuple[str, int]]]:
    """``runs`` packed into the fewest shards of about ``budget`` seconds: as many shards as the
    total needs (a run longer than the budget gets one of its own), filled longest first, each
    run to the shard with the least so far. Within a shard the runs keep their given order."""
    if not runs:
        return []
    count = max(1, math.ceil(sum(s for _, s in runs) / budget))
    count = min(count, len(runs))
    loads = [0] * count
    members: list[list[int]] = [[] for _ in range(count)]
    order = sorted(range(len(runs)), key=lambda i: (-runs[i][1], i))
    for i in order:
        k = min(range(count), key=lambda j: (loads[j], j))
        loads[k] += runs[i][1]
        members[k].append(i)
    return [[runs[i] for i in sorted(m)] for m in members if m]


def plan(matrix: list[dict], keys: list[str], mode: str, duration: int, long_minutes: int,
         gate_seconds: int = GATE_OTHER_SECONDS, root: Path = ROOT) -> list[dict]:
    budget = LONG_SHARD_SECONDS if long_minutes > 0 else SHARD_SECONDS
    out = []
    for entry in matrix:
        if entry["key"] not in keys:
            continue
        crate = entry["crate"]
        runs = runs_of(entry, mode, bins(crate, root), duration, long_minutes, gate_seconds)
        parts = shards(runs, budget)
        for i, part in enumerate(parts, start=1):
            seconds = sum(s for _, s in part)
            out.append({
                "crate": crate,
                "key": entry["key"],
                "dir": fuzz_dir(crate),
                "name": crate if len(parts) == 1 else f"{crate} {i}/{len(parts)}",
                "runs": " ".join(f"{t}:{s}" for t, s in part),
                "build_all": mode == "gate",
                "timeout": math.ceil(seconds / 60) + BUILD_MARGIN_MINUTES,
            })
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0])
    parser.add_argument("--mode", required=True, choices=["stateful", "gate", "all"])
    parser.add_argument("--keys", required=True, help="JSON list of matrix keys")
    parser.add_argument("--matrix", help="the crate matrix as JSON (default: fuzz.yml's)")
    parser.add_argument("--duration", type=int, default=60)
    parser.add_argument("--long-minutes", type=int, default=0)
    parser.add_argument("--gate-seconds", type=int, default=GATE_OTHER_SECONDS)
    args = parser.parse_args(argv)
    if args.duration <= 0 or args.long_minutes < 0 or args.gate_seconds <= 0:
        parser.error("durations are positive whole numbers")
    matrix = json.loads(args.matrix) if args.matrix else matrix_from_yml(
        FUZZ_YML.read_text(encoding="utf-8"))
    keys = json.loads(args.keys)
    entries = plan(matrix, keys, args.mode, args.duration, args.long_minutes, args.gate_seconds)
    for entry in entries:
        print(f"{entry['name']}: {len(entry['runs'].split())} targets, "
              f"timeout {entry['timeout']} min", file=sys.stderr)
    print(json.dumps(entries, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
