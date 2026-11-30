#!/usr/bin/env python3
"""The published test-vector sets the engine runs, registered with their case counts.

`docs/conformance/vectors.tsv` has one line per vector set: an id, the source, the section, the
number of cases, the test that runs it (``path/to/file.rs::test_name``), how that test declares
its count, the vendored data file (or ``-``) and the licence. Lines starting with ``#`` are
comments (the sets deliberately not run are listed there with the reason).

Fails when, for a registered set:

* the test file does not exist, or has no ``fn <test_name>`` carrying ``#[test]`` (or
  ``#[tokio::test]``) in the attributes right above it: the test is missing from the inventory;
* the count the test declares differs from the registered count. A declaration is one of:

  - ``const:NAME``: the test file has ``const NAME: usize = <n>;`` and uses ``NAME`` again (in
    the assertion);
  - ``literal:EXPR``: the test file has ``assert_eq!(EXPR, <n>)``;
  - ``entry:KEY``: the test file has ``"KEY", <n>`` (a row of a table such as the Wycheproof
    file list, whose counts the test asserts);
  - ``marker``: the test file has ``// vector-set <id>: <n> case`` / ``cases`` (a declaration
    the test itself does not assert; used where each vector is its own assertion);

* the data file does not exist or holds another number of cases (a Wycheproof JSON file's
  ``numberOfTests``; a NIST ``.rsp`` file's ``COUNT =`` lines);
* the line is malformed, an id repeats, or the licence is empty.

Usage: ``python3 scripts/check-vector-registry.py [--check] [--root DIR]``. Without ``--check``
it prints the registry with the total number of cases; with it, it prints only problems.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REGISTRY = Path("docs") / "conformance" / "vectors.tsv"
COLUMNS = ["id", "source", "section", "cases", "test", "declared", "data", "licence"]
SET_ID = re.compile(r"^[a-z0-9][a-z0-9._-]*$")
TEST_ATTR = re.compile(r"^\s*#\[\s*(?:tokio::)?test\b")


@dataclass
class Entry:
    line: int
    id: str
    source: str
    section: str
    cases: int
    test_path: str
    test_name: str
    declared: str
    data: str
    licence: str


def parse(root: Path) -> tuple[list[Entry], list[str]]:
    entries: list[Entry] = []
    problems: list[str] = []
    path = root / REGISTRY
    if not path.exists():
        return entries, [f"{REGISTRY}: missing"]
    header_seen = False
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if not raw.strip() or raw.startswith("#"):
            continue
        cells = raw.split("\t")
        if not header_seen:
            header_seen = True
            if cells != COLUMNS:
                problems.append(f"{REGISTRY}:{number}: the header must be {' / '.join(COLUMNS)}")
            continue
        where = f"{REGISTRY}:{number}"
        if len(cells) != len(COLUMNS):
            problems.append(f"{where}: {len(cells)} columns, expected {len(COLUMNS)}")
            continue
        set_id, source, section, cases, test, declared, data, licence = (c.strip() for c in cells)
        if not SET_ID.match(set_id):
            problems.append(f"{where}: malformed id {set_id!r}")
            continue
        if not cases.isdigit() or int(cases) == 0:
            problems.append(f"{where}: {set_id}: the case count must be a positive number, not {cases!r}")
            continue
        if "::" not in test:
            problems.append(f"{where}: {set_id}: the test must be path/to/file.rs::test_name, not {test!r}")
            continue
        test_path, test_name = test.rsplit("::", 1)
        if not licence:
            problems.append(f"{where}: {set_id}: no licence")
            continue
        entries.append(Entry(number, set_id, source, section, int(cases), test_path, test_name, declared, data, licence))
    if not header_seen:
        problems.append(f"{REGISTRY}: no header line")
    seen: set[str] = set()
    for entry in entries:
        if entry.id in seen:
            problems.append(f"{REGISTRY}:{entry.line}: duplicate id {entry.id}")
        seen.add(entry.id)
    return entries, problems


def has_test(text: str, name: str) -> bool:
    """`fn name` defined with a test attribute among the attribute / doc / comment lines right
    above it."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if not re.match(rf"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+{re.escape(name)}\s*\(", line):
            continue
        j = i - 1
        while j >= 0 and re.match(r"^\s*(#\[|///|//)", lines[j]):
            if TEST_ATTR.match(lines[j]):
                return True
            j -= 1
    return False


def declared_count(text: str, entry: Entry) -> tuple[int | None, str]:
    """The count the test file declares for `entry`, or None and why not."""
    kind, _, arg = entry.declared.partition(":")
    if kind == "const":
        found = re.findall(rf"\bconst\s+{re.escape(arg)}\s*:\s*usize\s*=\s*(\d+)\s*;", text)
        if len(found) != 1:
            return None, f"no single `const {arg}: usize = <n>;`"
        if len(re.findall(rf"\b{re.escape(arg)}\b", text)) < 2:
            return None, f"`{arg}` is declared but never used"
        return int(found[0]), ""
    if kind == "literal":
        found = re.findall(rf"assert_eq!\(\s*{re.escape(arg)}\s*,\s*(\d+)\s*\)", text)
        if not found:
            return None, f"no `assert_eq!({arg}, <n>)`"
        if len(set(found)) != 1:
            return None, f"`assert_eq!({arg}, ...)` with different counts {sorted(set(found))}"
        return int(found[0]), ""
    if kind == "entry":
        found = re.findall(rf"\"{re.escape(arg)}\"\s*,\s*(\d+)", text)
        if len(found) != 1:
            return None, f"no single `\"{arg}\", <n>` entry"
        return int(found[0]), ""
    if kind == "marker" and not arg:
        found = re.findall(rf"//\s*vector-set\s+{re.escape(entry.id)}:\s*(\d+)\s+cases?\b", text)
        if len(found) != 1:
            return None, f"no single `// vector-set {entry.id}: <n> cases` marker"
        return int(found[0]), ""
    return None, f"unknown declaration {entry.declared!r} (const:NAME, literal:EXPR, entry:KEY or marker)"


def data_count(path: Path) -> tuple[int | None, str]:
    if path.suffix == ".json":
        try:
            value = json.loads(path.read_text(encoding="utf-8"))
        except ValueError as error:
            return None, f"not JSON: {error}"
        count = value.get("numberOfTests") if isinstance(value, dict) else None
        if not isinstance(count, int):
            return None, "no numberOfTests"
        return count, ""
    if path.suffix == ".rsp":
        text = path.read_text(encoding="utf-8", errors="replace")
        return len(re.findall(r"^COUNT = \d+\s*$", text, flags=re.M)), ""
    return None, "a data file must be .json (Wycheproof) or .rsp (NIST CAVP)"


def check(root: Path) -> tuple[list[Entry], list[str]]:
    entries, problems = parse(root)
    for entry in entries:
        where = f"{REGISTRY}:{entry.line}: {entry.id}"
        test_file = root / entry.test_path
        if not test_file.is_file():
            problems.append(f"{where}: test file {entry.test_path} does not exist")
            continue
        text = test_file.read_text(encoding="utf-8")
        if not has_test(text, entry.test_name):
            problems.append(f"{where}: no test `{entry.test_name}` in {entry.test_path}")
        count, why = declared_count(text, entry)
        if count is None:
            problems.append(f"{where}: {entry.test_path}: {why}")
        elif count != entry.cases:
            problems.append(f"{where}: registered {entry.cases} cases, the test declares {count}")
        if entry.data != "-":
            data = root / entry.data
            if not data.is_file():
                problems.append(f"{where}: data file {entry.data} does not exist")
                continue
            count, why = data_count(data)
            if count is None:
                problems.append(f"{where}: {entry.data}: {why}")
            elif count != entry.cases:
                problems.append(f"{where}: registered {entry.cases} cases, {entry.data} holds {count}")
    return entries, problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--check", action="store_true", help="print only problems")
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    entries, problems = check(args.root)
    if not args.check:
        for entry in entries:
            print(f"{entry.id:40} {entry.cases:6}  {entry.test_path}::{entry.test_name}")
        print(f"{len(entries)} vector sets, {sum(e.cases for e in entries)} cases")
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f"{len(problems)} problem(s) in {REGISTRY}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
