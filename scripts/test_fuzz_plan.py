#!/usr/bin/env python3
"""Unit tests of scripts/fuzz-plan.py (the shards of fuzz.yml), against the real fuzz crates."""

from __future__ import annotations

import importlib.util
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("fuzz_plan", HERE / "fuzz-plan.py")
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

MATRIX = module.matrix_from_yml(module.FUZZ_YML.read_text(encoding="utf-8"))
ALL_KEYS = [entry["key"] for entry in MATRIX]


def runs(entries: list[dict]) -> list[tuple[str, str, int]]:
    """(crate, target, seconds) of every run of a plan."""
    out = []
    for entry in entries:
        for pair in entry["runs"].split():
            target, seconds = pair.rsplit(":", 1)
            out.append((entry["crate"], target, int(seconds)))
    return out


class Gate(unittest.TestCase):
    def setUp(self) -> None:
        self.plan = module.plan(MATRIX, ALL_KEYS, "gate", 60, 0)

    def test_every_target_of_every_crate_runs_once(self) -> None:
        expected = {(e["crate"], t) for e in MATRIX for t in module.bins(e["crate"])}
        got = [(crate, target) for crate, target, _ in runs(self.plan)]
        self.assertEqual(len(got), len(set(got)), "a target runs twice")
        self.assertEqual(set(got), expected)
        self.assertGreaterEqual(len(expected), 167)

    def test_stateful_targets_get_the_duration_and_the_others_the_gate_time(self) -> None:
        stateful = {(e["crate"], t) for e in MATRIX for t in e["stateful"].split()}
        parsers = {(e["crate"], t) for e in MATRIX for t in e["parsers"].split()}
        for crate, target, seconds in runs(self.plan):
            if (crate, target) in stateful or (crate, target) in parsers:
                self.assertEqual(seconds, 60, target)
            else:
                self.assertEqual(seconds, module.GATE_OTHER_SECONDS, target)

    def test_no_shard_fuzzes_much_longer_than_the_budget(self) -> None:
        for entry in self.plan:
            seconds = sum(int(p.rsplit(":", 1)[1]) for p in entry["runs"].split())
            self.assertLessEqual(seconds, module.SHARD_SECONDS + 60, entry["name"])
            self.assertTrue(entry["build_all"])
            self.assertLessEqual(entry["timeout"], 45)

    def test_the_large_crates_are_sharded_and_named_by_shard(self) -> None:
        names = [e["name"] for e in self.plan if e["crate"] == "rtci-sctp"]
        self.assertGreater(len(names), 1)
        self.assertEqual(names[0], f"rtci-sctp 1/{len(names)}")
        self.assertEqual([e["name"] for e in self.plan if e["crate"] == "rtci-mdns"], ["rtci-mdns"])

    def test_the_dir_is_the_fuzz_crate(self) -> None:
        dirs = {e["crate"]: e["dir"] for e in self.plan}
        self.assertEqual(dirs["rtci"], "fuzz")
        self.assertEqual(dirs["rtci-dtls"], "rtci-dtls/fuzz")


class Stateful(unittest.TestCase):
    def test_an_ordinary_pull_request_runs_the_stateful_and_parser_lists_of_reached_crates(self) -> None:
        plan = module.plan(MATRIX, ["sctp"], "stateful", 60, 0)
        self.assertEqual([e["name"] for e in plan], ["rtci-sctp"])
        entry = next(e for e in MATRIX if e["key"] == "sctp")
        expected = entry["stateful"].split() + entry["parsers"].split()
        self.assertEqual([t for _, t, _ in runs(plan)], expected)
        self.assertFalse(plan[0]["build_all"])

    def test_no_key_no_job(self) -> None:
        self.assertEqual(module.plan(MATRIX, [], "stateful", 60, 0), [])

    def test_parsers_are_capped_at_sixty_seconds(self) -> None:
        plan = module.plan(MATRIX, ["dtls"], "stateful", 300, 0)
        entry = next(e for e in MATRIX if e["key"] == "dtls")
        for _, target, seconds in runs(plan):
            self.assertEqual(seconds, 300 if target in entry["stateful"].split() else 60)


class LongRuns(unittest.TestCase):
    def test_long_minutes_give_every_target_that_time_within_the_job_limit(self) -> None:
        plan = module.plan(MATRIX, ["rtp"], "all", 60, 30)
        self.assertEqual({s for _, _, s in runs(plan)}, {1800})
        for entry in plan:
            self.assertLessEqual(entry["timeout"], 350)


class Shards(unittest.TestCase):
    def test_longest_first_balances_and_keeps_order_within_a_shard(self) -> None:
        parts = module.shards([("a", 60), ("b", 30), ("c", 30), ("d", 60)], 90)
        self.assertEqual(len(parts), 2)
        self.assertEqual(sorted(sum(s for _, s in p) for p in parts), [90, 90])
        for part in parts:
            names = [t for t, _ in part]
            self.assertEqual(names, sorted(names))

    def test_one_run_longer_than_the_budget_is_a_shard_of_its_own(self) -> None:
        self.assertEqual(module.shards([("a", 1000)], 600), [[("a", 1000)]])


if __name__ == "__main__":
    unittest.main(verbosity=2)
