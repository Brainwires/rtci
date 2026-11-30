#!/usr/bin/env python3
"""A cargo-mutants run, summarised: counts, a table per source file and the missed mutants.

    python3 scripts/mutants-summary.py [mutants.out/outcomes.json]

Reads the `outcomes.json` that `cargo mutants` writes into its output directory
(`mutants.out/`, see docs/mutation-testing.md) and prints Markdown: one line of counts (caught,
missed, timeout, unviable, and whether the unmutated baseline passed), a table with one row
per source file, worst first, and the list of missed mutants as cargo-mutants names them
(`file:line:column: replace ... with ...`). `.github/workflows/mutants.yml` appends it to the
run's summary.

It is a measurement: missed mutants are reported, not failed on. The exit status is 0 when
the file was read, 2 when it is missing or not a cargo-mutants outcomes file.
"""

from __future__ import annotations

import json
import sys
from collections import defaultdict
from pathlib import Path

# cargo-mutants' SummaryOutcome values (src/outcome.rs), as the columns name them.
COLUMNS = {
    "CaughtMutant": "caught",
    "MissedMutant": "missed",
    "Timeout": "timeout",
    "Unviable": "unviable",
}
# A mutant whose tests passed although they were not run is "Success"; one that failed in a
# way cargo-mutants does not classify is "Failure". Both are counted, in their own column.
OTHER = "other"


class OutcomesError(Exception):
    """The input is not an outcomes file this script understands."""


def load(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as err:
        raise OutcomesError(f"{path}: no such file") from err
    except json.JSONDecodeError as err:
        raise OutcomesError(f"{path}: not JSON ({err})") from err
    if not isinstance(data, dict) or not isinstance(data.get("outcomes"), list):
        raise OutcomesError(f"{path}: no `outcomes` list: not a cargo-mutants outcomes.json")
    return data


def mutants(data: dict) -> list[dict]:
    """Each mutant's outcome: file, line, name and summary, in the order they were tested."""
    out = []
    for outcome in data["outcomes"]:
        scenario = outcome.get("scenario")
        if not isinstance(scenario, dict) or "Mutant" not in scenario:
            continue  # the baseline
        mutant = scenario["Mutant"]
        span = mutant.get("span") or {}
        line = (span.get("start") or {}).get("line", 0)
        out.append(
            {
                "file": mutant.get("file", "?"),
                "line": line,
                "name": mutant.get("name") or f"{mutant.get('file', '?')}:{line}",
                "summary": outcome.get("summary", "Failure"),
            }
        )
    return out


def baseline(data: dict) -> str:
    """`passed`, `failed` or `not run` (the run used `--baseline=skip`)."""
    for outcome in data["outcomes"]:
        if outcome.get("scenario") == "Baseline":
            return "passed" if outcome.get("summary") == "Success" else "failed"
    return "not run"


def per_file(rows: list[dict]) -> list[tuple[str, dict[str, int]]]:
    """Counts per file, the files with the most missed mutants first, then by name."""
    table: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    for row in rows:
        counts = table[row["file"]]
        counts["total"] += 1
        counts[COLUMNS.get(row["summary"], OTHER)] += 1
    return sorted(table.items(), key=lambda item: (-item[1]["missed"], item[0]))


def render(data: dict) -> str:
    rows = mutants(data)
    totals: dict[str, int] = defaultdict(int)
    for row in rows:
        totals[COLUMNS.get(row["summary"], OTHER)] += 1
    version = data.get("cargo_mutants_version", "?")
    lines = [
        f"## cargo-mutants {version}: {len(rows)} mutants",
        "",
        f"caught {totals['caught']}, missed {totals['missed']}, timeout {totals['timeout']}, "
        f"unviable {totals['unviable']}"
        + (f", other {totals[OTHER]}" if totals[OTHER] else "")
        + f"; baseline {baseline(data)}",
        "",
    ]
    if rows:
        lines += [
            "| File | Mutants | Caught | Missed | Timeout | Unviable |",
            "|---|---:|---:|---:|---:|---:|",
        ]
        for file, counts in per_file(rows):
            lines.append(
                f"| `{file}` | {counts['total']} | {counts['caught']} | {counts['missed']} | "
                f"{counts['timeout']} | {counts['unviable']} |"
            )
        lines.append("")
    missed = sorted(
        (row for row in rows if row["summary"] == "MissedMutant"),
        key=lambda row: (row["file"], row["line"], row["name"]),
    )
    lines.append(f"### Missed mutants ({len(missed)})")
    lines.append("")
    if missed:
        lines += [f"- `{row['name']}`" for row in missed]
    else:
        lines.append("None.")
    return "\n".join(lines) + "\n"


def main(argv: list[str]) -> int:
    path = Path(argv[1]) if len(argv) > 1 else Path("mutants.out/outcomes.json")
    try:
        data = load(path)
    except OutcomesError as err:
        print(f"mutants-summary: {err}", file=sys.stderr)
        return 2
    sys.stdout.write(render(data))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
