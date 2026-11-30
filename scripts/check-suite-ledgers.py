#!/usr/bin/env python3
"""Checks the ledgers of mined external test suites (docs/external-suites/*.md).

Each ledger has a ``Test purposes: N`` line and one table row per purpose:
``| `id` | status | tests or reason | title |`` with status ``have``, ``added``, ``n/a`` or
``port``. The check fails when the row count is not N, an id repeats, a status is unknown, a
``port`` row remains, a ``have`` / ``added`` row names no test or a test that is no ``fn`` in
the tracked Rust sources, or an ``n/a`` row gives no reason.
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LEDGERS = ROOT / "docs" / "external-suites"
STATUSES = {"have", "added", "n/a", "port"}


def rust_fns():
    out = subprocess.run(
        ["git", "grep", "-h", "-E", r"fn [a-z0-9_]+", "--", "*.rs"],
        cwd=ROOT, capture_output=True, text=True, check=True,
    ).stdout
    return set(re.findall(r"fn ([a-z0-9_]+)", out))


def check(path, fns):
    errors = []
    text = path.read_text()
    declared = re.search(r"^Test purposes: (\d+)$", text, re.M)
    if not declared:
        return [f"{path.name}: no 'Test purposes: N' line"]
    rows = [l for l in text.splitlines() if re.match(r"^\| `[^`]+` \|", l)]
    seen = set()
    for row in rows:
        cells = [c.strip() for c in row.strip().strip("|").split("|")]
        if len(cells) != 4:
            errors.append(f"{path.name}: {row[:60]}: expected 4 cells")
            continue
        ident, status, evidence, _ = cells
        if ident in seen:
            errors.append(f"{path.name}: {ident} twice")
        seen.add(ident)
        if status not in STATUSES:
            errors.append(f"{path.name}: {ident}: unknown status {status!r}")
        elif status == "port":
            errors.append(f"{path.name}: {ident}: still to port")
        elif status == "n/a":
            if len(evidence) < 10:
                errors.append(f"{path.name}: {ident}: n/a without a reason")
        else:
            names = re.findall(r"`([a-z0-9_]+)`", evidence)
            if not names:
                errors.append(f"{path.name}: {ident}: names no test")
            errors += [f"{path.name}: {ident}: `{n}` is no fn" for n in names if n not in fns]
    if len(rows) != int(declared.group(1)):
        errors.append(f"{path.name}: {len(rows)} rows, {declared.group(1)} declared")
    return errors


def main():
    fns = rust_fns()
    ledgers = sorted(LEDGERS.glob("*.md"))
    errors = [e for path in ledgers for e in check(path, fns)]
    for e in errors:
        print(e, file=sys.stderr)
    if not errors:
        print(f"{len(ledgers)} suite ledger(s) consistent")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
