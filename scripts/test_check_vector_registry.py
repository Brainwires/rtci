#!/usr/bin/env python3
"""Unit tests for scripts/check-vector-registry.py, on small trees made in a temporary
directory.

    python3 scripts/test_check_vector_registry.py
"""

from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_vector_registry", HERE / "check-vector-registry.py")
cvr = importlib.util.module_from_spec(spec)
sys.modules["check_vector_registry"] = cvr
spec.loader.exec_module(cvr)

HEADER = "# a comment\nid\tsource\tsection\tcases\ttest\tdeclared\tdata\tlicence\n"

TEST_RS = """
const SET_CASES: usize = 3;

// vector-set marked: 2 cases
/// Doc.
#[test]
fn a_test() {
    assert_eq!(VECTORS.len(), 4);
    assert_eq!(seen, SET_CASES);
}

const FILES: &[(&str, usize)] = &[vectors("w.json", 5)];

#[test]
fn table_test() {}

fn not_a_test() {}
"""


def row(set_id="s", cases="3", test="t.rs::a_test", declared="const:SET_CASES", data="-", licence="MIT"):
    return "\t".join([set_id, "src", "sec", cases, test, declared, data, licence]) + "\n"


class Tree:
    def __init__(self, registry, files=None):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)
        files = {"t.rs": TEST_RS, **(files or {})}
        (self.root / "docs" / "conformance").mkdir(parents=True)
        (self.root / "docs" / "conformance" / "vectors.tsv").write_text(registry)
        for name, text in files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)

    def problems(self):
        try:
            return cvr.check(self.root)[1]
        finally:
            self.dir.cleanup()


class VectorRegistryTest(unittest.TestCase):
    def test_every_declaration_form_passes_when_the_counts_agree(self):
        registry = HEADER + row() + row("marked", "2", declared="marker") + row(
            "lit", "4", declared="literal:VECTORS.len()"
        ) + row("w", "5", test="t.rs::table_test", declared="entry:w.json", data="w.json")
        files = {"w.json": json.dumps({"numberOfTests": 5})}
        self.assertEqual(Tree(registry, files).problems(), [])

    def test_a_count_that_differs_from_the_declaration_fails(self):
        for declared, cases in [("const:SET_CASES", "4"), ("marker", "3"), ("literal:VECTORS.len()", "5")]:
            set_id = "marked" if declared == "marker" else "s"
            problems = Tree(HEADER + row(set_id, cases, declared=declared)).problems()
            self.assertTrue(any("the test declares" in p for p in problems), (declared, problems))

    def test_a_missing_test_or_file_fails(self):
        problems = Tree(HEADER + row(test="t.rs::gone")).problems()
        self.assertTrue(any("no test `gone`" in p for p in problems), problems)
        problems = Tree(HEADER + row(test="t.rs::not_a_test")).problems()
        self.assertTrue(any("no test `not_a_test`" in p for p in problems), problems)
        problems = Tree(HEADER + row(test="missing.rs::a_test")).problems()
        self.assertTrue(any("does not exist" in p for p in problems), problems)

    def test_a_declaration_that_is_absent_or_unused_fails(self):
        problems = Tree(HEADER + row(declared="const:OTHER")).problems()
        self.assertTrue(any("no single `const OTHER" in p for p in problems), problems)
        unused = TEST_RS.replace("assert_eq!(seen, SET_CASES);", "")
        problems = Tree(HEADER + row(), {"t.rs": unused}).problems()
        self.assertTrue(any("never used" in p for p in problems), problems)
        problems = Tree(HEADER + row(declared="guess")).problems()
        self.assertTrue(any("unknown declaration" in p for p in problems), problems)

    def test_a_data_file_with_another_count_fails(self):
        registry = HEADER + row("w", "5", test="t.rs::table_test", declared="entry:w.json", data="w.json")
        problems = Tree(registry, {"w.json": json.dumps({"numberOfTests": 6})}).problems()
        self.assertTrue(any("holds 6" in p for p in problems), problems)
        rsp = "# CAVS\n[AES-128]\n\nCOUNT = 0\nk = 1\n\nCOUNT = 1\nk = 2\n"
        registry = HEADER + row("r", "3", declared="const:SET_CASES", data="v.rsp")
        problems = Tree(registry, {"v.rsp": rsp}).problems()
        self.assertTrue(any("holds 2" in p for p in problems), problems)
        problems = Tree(HEADER + row(data="absent.json")).problems()
        self.assertTrue(any("does not exist" in p for p in problems), problems)

    def test_malformed_lines_and_duplicate_ids_fail(self):
        problems = Tree(HEADER + row() + row()).problems()
        self.assertTrue(any("duplicate id" in p for p in problems), problems)
        problems = Tree(HEADER + "s\tsrc\n").problems()
        self.assertTrue(any("columns" in p for p in problems), problems)
        problems = Tree(HEADER + row(cases="many")).problems()
        self.assertTrue(any("positive number" in p for p in problems), problems)
        problems = Tree(HEADER + row(licence="")).problems()
        self.assertTrue(any("no licence" in p for p in problems), problems)
        problems = Tree("id\tsource\n" + row()).problems()
        self.assertTrue(any("the header must be" in p for p in problems), problems)

    def test_the_repository_registry_passes(self):
        entries, problems = cvr.check(cvr.ROOT)
        self.assertEqual(problems, [])
        self.assertGreater(len(entries), 0)


if __name__ == "__main__":
    unittest.main()
