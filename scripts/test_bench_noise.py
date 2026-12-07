#!/usr/bin/env python3
"""Unit tests of scripts/bench-noise.py on a log laid out as bench-compare.sh prints it."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("bench_noise", HERE / "bench-noise.py")
module = importlib.util.module_from_spec(spec)
# Registered before exec_module: the module declares dataclasses, which look themselves up there.
sys.modules["bench_noise"] = module
spec.loader.exec_module(module)

T = "2026-12-07T10:00:00.0000000Z "


def group(name: str, lines: dict[str, int]) -> str:
    body = "".join(f"{T}test {b} ... bench:     {ns:,} ns/iter (+/- 3)\n" for b, ns in lines.items())
    return f"{T}##[group]{name}: {len(lines)} bench lines\n{body}{T}##[endgroup]\n"


LOG = (
    f"{T}base {'a' * 40}, head {'b' * 40}, 2 rounds, warm-up 1s, measurement 2s\n"
    + group("base-1.txt", {"X/a": 100, "X/b": 1000, "X/once": 5})
    + group("base-2.txt", {"X/a": 102, "X/b": 1010})
    + group("head-1.txt", {"X/a": 110, "X/b": 990, "X/once": 5})
    + group("head-2.txt", {"X/a": 112, "X/b": 1020})
)


class Spreads(unittest.TestCase):
    def test_separation_is_the_heads_fastest_over_the_bases_slowest(self) -> None:
        rows = {r.bench: r for r in module.spreads(LOG, "job")}
        self.assertAlmostEqual(rows["X/a"].sep, 110 / 102 - 1)
        self.assertAlmostEqual(rows["X/a"].ratio, 111 / 101)
        self.assertEqual(rows["X/a"].rounds, 2)
        self.assertLess(rows["X/b"].sep, 0, "overlapping rounds are not separated")

    def test_a_bench_with_one_round_is_left_out(self) -> None:
        self.assertNotIn("X/once", {r.bench for r in module.spreads(LOG)})

    def test_the_summary_counts_separations_over_the_threshold(self) -> None:
        text = module.summary(module.spreads(LOG), 0.05)
        self.assertIn("2 rounds: 2 benchmark measurements", text)
        self.assertIn("over 5%: 1", text)


if __name__ == "__main__":
    unittest.main(verbosity=2)
