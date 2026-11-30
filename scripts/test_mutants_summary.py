#!/usr/bin/env python3
"""Unit tests for scripts/mutants-summary.py, on outcomes files written to a temporary
directory in the shape cargo-mutants 27 writes them (src/outcome.rs, src/mutant.rs).

    python3 scripts/test_mutants_summary.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("mutants_summary", HERE / "mutants-summary.py")
summary = importlib.util.module_from_spec(spec)
sys.modules["mutants_summary"] = summary
spec.loader.exec_module(summary)


def mutant(file: str, line: int, replacement: str, outcome: str) -> dict:
    name = f"{file}:{line}:9: replace f -> bool with {replacement}"
    return {
        "scenario": {
            "Mutant": {
                "name": name,
                "package": "rtci-stun",
                "file": file,
                "function": {
                    "function_name": "f",
                    "return_type": "-> bool",
                    "span": {"start": {"line": line, "column": 1}, "end": {"line": line + 3, "column": 2}},
                },
                "span": {"start": {"line": line, "column": 9}, "end": {"line": line, "column": 13}},
                "replacement": replacement,
                "genre": "FnValue",
            }
        },
        "summary": outcome,
        "log_path": "log/x.log",
        "diff_path": "diff/x.diff",
        "phase_results": [],
    }


BASELINE_OK = {"scenario": "Baseline", "summary": "Success", "phase_results": []}
BASELINE_FAILED = {"scenario": "Baseline", "summary": "Failure", "phase_results": []}


def outcomes(*entries: dict) -> dict:
    return {
        "outcomes": list(entries),
        "total_mutants": sum(1 for e in entries if e["scenario"] != "Baseline"),
        "cargo_mutants_version": "27.1.0",
    }


def run(data: object, raw: str | None = None) -> tuple[int, str, str]:
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "outcomes.json"
        path.write_text(raw if raw is not None else json.dumps(data), encoding="utf-8")
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = summary.main(["mutants-summary.py", str(path)])
        return status, out.getvalue(), err.getvalue()


class Summary(unittest.TestCase):
    def test_counts_table_and_missed_list(self):
        status, out, _ = run(
            outcomes(
                BASELINE_OK,
                mutant("rtci-stun/src/a.rs", 10, "true", "CaughtMutant"),
                mutant("rtci-stun/src/a.rs", 20, "false", "MissedMutant"),
                mutant("rtci-stun/src/b.rs", 5, "true", "MissedMutant"),
                mutant("rtci-stun/src/b.rs", 7, "false", "MissedMutant"),
                mutant("rtci-stun/src/c.rs", 1, "true", "Timeout"),
                mutant("rtci-stun/src/c.rs", 2, "false", "Unviable"),
            )
        )
        self.assertEqual(status, 0)
        self.assertIn("## cargo-mutants 27.1.0: 6 mutants", out)
        self.assertIn("caught 1, missed 3, timeout 1, unviable 1; baseline passed", out)
        rows = [line for line in out.splitlines() if line.startswith("| `")]
        # The file with the most missed mutants first.
        self.assertEqual(
            rows,
            [
                "| `rtci-stun/src/b.rs` | 2 | 0 | 2 | 0 | 0 |",
                "| `rtci-stun/src/a.rs` | 2 | 1 | 1 | 0 | 0 |",
                "| `rtci-stun/src/c.rs` | 2 | 0 | 0 | 1 | 1 |",
            ],
        )
        self.assertIn("### Missed mutants (3)", out)
        missed = [line for line in out.splitlines() if line.startswith("- `")]
        self.assertEqual(
            missed,
            [
                "- `rtci-stun/src/a.rs:20:9: replace f -> bool with false`",
                "- `rtci-stun/src/b.rs:5:9: replace f -> bool with true`",
                "- `rtci-stun/src/b.rs:7:9: replace f -> bool with false`",
            ],
        )

    def test_nothing_missed(self):
        status, out, _ = run(outcomes(BASELINE_OK, mutant("x.rs", 1, "true", "CaughtMutant")))
        self.assertEqual(status, 0)
        self.assertIn("caught 1, missed 0, timeout 0, unviable 0; baseline passed", out)
        self.assertIn("### Missed mutants (0)\n\nNone.", out)

    def test_a_failed_baseline_is_reported(self):
        status, out, _ = run(outcomes(BASELINE_FAILED))
        self.assertEqual(status, 0)
        self.assertIn("## cargo-mutants 27.1.0: 0 mutants", out)
        self.assertIn("baseline failed", out)
        self.assertNotIn("| File |", out)

    def test_without_a_baseline(self):
        _, out, _ = run(outcomes(mutant("x.rs", 1, "true", "MissedMutant")))
        self.assertIn("baseline not run", out)

    def test_unclassified_outcomes_get_their_own_count(self):
        _, out, _ = run(
            outcomes(
                BASELINE_OK,
                mutant("x.rs", 1, "true", "Success"),
                mutant("x.rs", 2, "true", "Failure"),
            )
        )
        self.assertIn("caught 0, missed 0, timeout 0, unviable 0, other 2; baseline passed", out)
        self.assertIn("| `x.rs` | 2 | 0 | 0 | 0 | 0 |", out)

    def test_a_missing_file_is_an_error(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            status = summary.main(["mutants-summary.py", "/nonexistent/outcomes.json"])
        self.assertEqual(status, 2)
        self.assertIn("no such file", err.getvalue())

    def test_not_json_is_an_error(self):
        status, out, err = run(None, raw="{not json")
        self.assertEqual(status, 2)
        self.assertEqual(out, "")
        self.assertIn("not JSON", err)

    def test_another_json_file_is_an_error(self):
        status, _, err = run({"mutants": []})
        self.assertEqual(status, 2)
        self.assertIn("not a cargo-mutants outcomes.json", err)


if __name__ == "__main__":
    unittest.main()
