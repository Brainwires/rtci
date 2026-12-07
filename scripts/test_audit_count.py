#!/usr/bin/env python3
"""Unit tests for scripts/audit-count.py's status check (`readme_count_errors`):
docs/conformance-status.md's status figures against COUNTS.md and the number of audited specifications; and its check of a
`conflict` between two clauses of one specification (`check_internal_conflict`, RULES.md as
amended 2026-11-29).

    python3 scripts/test_audit_count.py

The tree's own status page and COUNTS.md agree; the same page with one figure changed fails,
naming the line and both figures.
"""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
spec = importlib.util.spec_from_file_location("audit_count", HERE / "audit-count.py")
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

COUNTS = (ROOT / "docs/conformance/audit/COUNTS.md").read_text(encoding="utf-8")
README = (ROOT / "docs/conformance-status.md").read_text(encoding="utf-8")


def specifications() -> int:
    import re

    return len(set(re.findall(r"^\| `([^`]+\.md)` \|", COUNTS, re.M)))


class ReadmeCounts(unittest.TestCase):
    def errors(self, readme: str) -> list[str]:
        return gate.readme_count_errors(COUNTS, specifications(), readme)

    def test_the_tree_agrees(self):
        self.assertEqual(self.errors(README), [])

    def test_a_changed_open_must_count_is_named(self):
        import re

        m = re.search(r"(\d+) MUST rows are open", README)
        changed = README.replace(m.group(0), f"{int(m.group(1)) + 5} MUST rows are open", 1)
        errors = self.errors(changed)
        self.assertEqual(len(errors), 1, errors)
        self.assertRegex(errors[0], r"^docs/conformance-status\.md:\d+: ")
        self.assertIn(f"{int(m.group(1)) + 5} MUST rows are open", errors[0])
        self.assertIn(f"{m.group(1)} MUST rows are open", errors[0])

    def test_a_changed_status_table_figure_is_named(self):
        import re

        m = re.search(r"^\| SHOULD \| (\d+) \|", README, re.M)
        changed = README.replace(m.group(0), f"| SHOULD | {int(m.group(1)) - 1} |", 1)
        errors = self.errors(changed)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("COUNTS.md gives", errors[0])
        self.assertIn(f"| SHOULD | {m.group(1)} |", errors[0])

    def test_a_changed_specification_count_is_named(self):
        import re

        m = re.search(r"against (\d+) specifications", README)
        changed = README.replace(m.group(0), f"against {int(m.group(1)) - 2} specifications", 1)
        errors = self.errors(changed)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(f"{int(m.group(1)) - 2} specifications, the audit has {specifications()}", errors[0])

    def test_a_missing_sentence_is_reported(self):
        changed = README.replace("MUST rows are open", "MUST rows remain")
        self.assertTrue(any("no open-MUST sentence" in e for e in self.errors(changed)))


ISSUES = {
    "26": "| 26 | erratum-pending | RFC 6347 4.2.1 | ... | RFC6347-4.2.1-8, RFC6347-4.2.1-3 |\n",
    "14": "| 14 | contradiction | RFC 6184 7.2.2 against RFC 6184 5.5 | ... | RFC6184-7.2.2-1 |\n",
}
GOOD = (
    "Default differs: RFC 6347 4.2.1 governs by its MUST sentence (spec-issues.md row 26). "
    "Evidence: a MUST outranks a SHOULD of the same section; no draft work says otherwise."
)


class InternalConflict(unittest.TestCase):
    def errors(self, note: str, governing: str = "RFC 6347 4.2.1", file_name: str = "rfc6347.md",
               row: str = "RFC6347-4.2.1-3") -> list[str]:
        errors: list[str] = []
        gate.check_internal_conflict(note, governing, file_name, row, errors, "x", ISSUES)
        return errors

    def test_a_note_meeting_the_conditions_passes(self):
        self.assertEqual(self.errors(GOOD), [])

    def test_the_spec_issues_row_is_required(self):
        errors = self.errors(GOOD.replace(" (spec-issues.md row 26)", ""))
        self.assertTrue(any("spec-issues.md row N" in e for e in errors), errors)

    def test_a_missing_spec_issues_row_is_named(self):
        errors = self.errors(GOOD.replace("row 26", "row 99"))
        self.assertTrue(any("has no row 99" in e for e in errors), errors)

    def test_the_spec_issues_row_must_name_the_audit_row(self):
        errors = self.errors(GOOD.replace("row 26", "row 14"))
        self.assertTrue(any("does not name RFC6347-4.2.1-3" in e for e in errors), errors)

    def test_the_evidence_is_required(self):
        errors = self.errors(GOOD.split(" Evidence:")[0])
        self.assertTrue(any("Evidence:" in e for e in errors), errors)

    def test_a_conflict_with_another_specification_is_not_held_to_it(self):
        self.assertEqual(self.errors("no row, no evidence", governing="RFC 9429 5.2.2"), [])
        self.assertEqual(self.errors("no row, no evidence", governing="W3C webrtc-pc 5.4"), [])

    def test_the_tree_has_its_spec_issues_rows(self):
        self.assertIn("26", gate.spec_issue_rows())


if __name__ == "__main__":
    unittest.main()
