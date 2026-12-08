#!/usr/bin/env python3
"""Every criterion benchmark of the workspace has a name of its own, which starts with its crate.

The pull-request bench gate (`scripts/bench-compare.py`) and the benchmark history key every
figure by the benchmark's name alone. Two benchmarks with one name lose one of their figures:
`rtci-rtp` and `rtci-sdp` both named benchmarks "Benchmark Marshal" and "Benchmark Unmarshal ",
and RTP's were never compared. This reads the bench sources (nothing is built or run) and fails
when:

* a benchmark name does not start with its crate's name without ``rtci-`` and a ``/``, in any
  case (``RTP/...`` for `rtci-rtp`, ``SRTP/...`` for `rtci-srtp`, ``Interceptor/...`` for
  `rtci-interceptor`). With the prefix, two crates can never name a benchmark alike;
* two benchmarks of the workspace have the same literal name;
* a benchmark's name is not a string literal or a ``format!`` of one, or a group's name is not a
  literal (the name could not be checked), or a bench file uses a form this script does not
  read (``BenchmarkId``, ``bench_with_input``, more than one ``benchmark_group``).

A name built with ``format!`` is checked by its literal start; its placeholders are filled in only
when it runs, so two such names of one crate that come out alike are caught by the gate itself,
which refuses a name printed twice in a comparison (each crate's benchmarks run in one shard).

The bench targets are the ``[[bench]]`` entries of the root package's and of each workspace
member's `Cargo.toml` (a target
without criterion's ``bench_function`` is skipped: `congestion_control` prints a table). Names:
``<group>/<id>`` for a function called on a benchmark group (any receiver other than ``c`` or
``criterion``, the `Criterion` itself), ``<id>`` otherwise.

Usage: ``python3 scripts/check-bench-names.py [--root DIR] [--list]``.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# `receiver.bench_function(` then a literal or `format!(` and a literal.
BENCH_FUNCTION = re.compile(
    r"(?P<receiver>\b[A-Za-z_][A-Za-z0-9_]*)\s*\.\s*bench_function\s*\(\s*"
    r"(?:(?P<format>format!\s*\(\s*)?\"(?P<name>(?:[^\"\\]|\\.)*)\")?"
)
GROUP = re.compile(r"\.\s*benchmark_group\s*\(\s*(?:\"(?P<name>(?:[^\"\\]|\\.)*)\")?")
UNSUPPORTED = re.compile(r"\b(BenchmarkId|bench_with_input|benchmark_group_with)\b")
CRITERION_RECEIVERS = {"c", "criterion"}


@dataclass
class Bench:
    crate: str
    file: str
    line: int
    name: str
    formatted: bool


def strip_comments(text: str) -> str:
    """The source with `//` comments blanked (same length, so offsets keep their lines)."""
    out = []
    for line in text.split("\n"):
        in_string = False
        cut = len(line)
        i = 0
        while i < len(line):
            ch = line[i]
            if ch == "\\" and in_string:
                i += 2
                continue
            if ch == '"':
                in_string = not in_string
            elif not in_string and line.startswith("//", i):
                cut = i
                break
            i += 1
        out.append(line[:cut] + " " * (len(line) - cut))
    return "\n".join(out)


def bench_targets(root: Path) -> list[tuple[str, Path]]:
    """``(package name, bench source)`` for each ``[[bench]]`` of the root package (``rtci``,
    whose benchmarks are named ``RTCI/...``) and of the workspace members."""
    workspace = tomllib.loads((root / "Cargo.toml").read_text())
    members = workspace.get("workspace", {}).get("members", [])
    out = []
    manifests = [[root / "Cargo.toml"]] + [sorted(root.glob(f"{member}/Cargo.toml")) for member in members]
    for found in manifests:
        for manifest in found:
            data = tomllib.loads(manifest.read_text())
            package = data.get("package", {}).get("name")
            for bench in data.get("bench", []):
                source = manifest.parent / bench.get("path", f"benches/{bench['name']}.rs")
                out.append((package, source))
    return out


def prefix_of(crate: str) -> str:
    return crate.removeprefix("rtci-")


def read_benches(crate: str, source: Path, root: Path) -> tuple[list[Bench], list[str]]:
    """The benchmarks a bench source names, and the problems that keep a name from being read."""
    text = strip_comments(source.read_text())
    rel = source.relative_to(root).as_posix()
    problems = []
    line_of = lambda offset: text.count("\n", 0, offset) + 1  # noqa: E731
    if not BENCH_FUNCTION.search(text):
        return [], []
    for m in UNSUPPORTED.finditer(text):
        problems.append(f"{rel}:{line_of(m.start())}: `{m[1]}` is not read by this check; name the benchmark with bench_function")
    groups = list(GROUP.finditer(text))
    group = None
    for m in groups:
        if m["name"] is None:
            problems.append(f"{rel}:{line_of(m.start())}: a benchmark group whose name is not a string literal")
    names = {m["name"] for m in groups if m["name"] is not None}
    if len(names) > 1:
        problems.append(f"{rel}: more than one benchmark group ({', '.join(sorted(names))}); this check reads one per file")
    elif names:
        group = names.pop()
    out = []
    for m in BENCH_FUNCTION.finditer(text):
        line = line_of(m.start())
        if m["name"] is None:
            problems.append(f"{rel}:{line}: a benchmark whose name is not a string literal or a format! of one")
            continue
        on_group = m["receiver"] not in CRITERION_RECEIVERS
        if on_group and group is None:
            problems.append(f"{rel}:{line}: bench_function on `{m['receiver']}`, but the file creates no benchmark group")
            continue
        name = f"{group}/{m['name']}" if on_group else m["name"]
        out.append(Bench(crate, rel, line, name, m["format"] is not None))
    return out, problems


def check(root: Path) -> tuple[list[Bench], list[str]]:
    benches: list[Bench] = []
    problems: list[str] = []
    for crate, source in bench_targets(root):
        if not source.exists():
            problems.append(f"{crate}: bench source {source.relative_to(root)} does not exist")
            continue
        found, trouble = read_benches(crate, source, root)
        benches += found
        problems += trouble
    seen: dict[str, Bench] = {}
    for bench in benches:
        first = bench.name.split("/", 1)[0] if "/" in bench.name else None
        if first is None or "{" in first or first.lower() != prefix_of(bench.crate).lower():
            problems.append(
                f"{bench.file}:{bench.line}: benchmark {bench.name!r} does not start with "
                f"'{prefix_of(bench.crate).upper()}/' (its crate, {bench.crate})"
            )
        if bench.formatted:
            continue
        if bench.name in seen:
            other = seen[bench.name]
            problems.append(
                f"{bench.file}:{bench.line}: benchmark {bench.name!r} is named again "
                f"(first at {other.file}:{other.line})"
            )
        else:
            seen[bench.name] = bench
    return benches, problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--list", action="store_true", help="print every benchmark name read")
    args = parser.parse_args(argv)
    benches, problems = check(args.root.resolve())
    if args.list:
        for bench in benches:
            print(f"{bench.crate}\t{bench.name}{'  (format!)' if bench.formatted else ''}")
    for problem in problems:
        print(f"::error::{problem}")
    if not benches:
        print("::error::no benchmark found: the check read nothing")
        return 1
    if problems:
        return 1
    print(f"{len(benches)} benchmark names in {len({b.file for b in benches})} bench sources: each starts with its crate, none twice")
    return 0


if __name__ == "__main__":
    sys.exit(main())
