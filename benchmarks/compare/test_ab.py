#!/usr/bin/env python3
"""Unit tests for benchmarks/compare/ab.py."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import ab  # noqa: E402


def make_run(stack: str, scenario: str, label: str, run: int, metrics: dict, status: str = "ok") -> dict:
    return {
        "stack": stack,
        "scenario": scenario,
        "label": label,
        "run": run,
        "status": status,
        "metrics": metrics,
    }


class TestAbHarness(unittest.TestCase):
    def test_round_order_alternates_base_and_head(self) -> None:
        self.assertEqual(ab.round_order(0, ["str0m", "webrtc-rs"]),
                         ["rtci-base", "rtci-head", "str0m", "webrtc-rs"])
        self.assertEqual(ab.round_order(1, ["str0m", "webrtc-rs"]),
                         ["rtci-head", "rtci-base", "str0m", "webrtc-rs"])
        self.assertEqual(ab.round_order(2, []), ["rtci-base", "rtci-head"])
        self.assertEqual(ab.round_order(3, []), ["rtci-head", "rtci-base"])

    def test_base_regression_timing_lower_is_better(self) -> None:
        row = ab.TargetRow("media", "m", "cpu_us_per_packet", "media", False, 2, target_vs_str0m=0.90)
        # Same within noise
        self.assertEqual(ab.is_base_regression(row, [90.0, 92.0, 91.0], [91.5, 92.5, 90.5])[0], False)
        # Separated and >5% slower -> regression
        self.assertEqual(ab.is_base_regression(row, [90.0, 91.0, 92.0], [97.0, 98.0, 99.0])[0], True)
        # >10% slower median even if overlapping -> regression
        self.assertEqual(ab.is_base_regression(row, [90.0, 90.0, 105.0], [100.0, 100.0, 102.0])[0], True)
        # Faster -> not regression
        self.assertEqual(ab.is_base_regression(row, [90.0, 91.0, 92.0], [30.0, 31.0, 32.0])[0], False)

    def test_base_regression_timing_higher_is_better(self) -> None:
        row = ab.TargetRow("throughput", "t", "mbit_s", "tp", True, 1, target_vs_str0m=1.10)
        # Faster throughput
        self.assertEqual(ab.is_base_regression(row, [500.0, 510.0, 505.0], [700.0, 710.0, 705.0])[0], False)
        # Separated and >5% lower -> regression
        self.assertEqual(ab.is_base_regression(row, [500.0, 510.0, 505.0], [470.0, 475.0, 472.0])[0], True)

    def test_base_regression_alloc_and_memory(self) -> None:
        alloc_row = ab.TargetRow("media", "m", "allocs_per_packet", "allocs", False, 1,
                                 target_abs_max=1.0, kind="alloc")
        self.assertEqual(ab.is_base_regression(alloc_row, [52.0, 52.1], [52.2, 52.2])[0], False)
        self.assertEqual(ab.is_base_regression(alloc_row, [52.0, 52.0], [52.5, 52.5])[0], True)

        mem_row = ab.TargetRow("idle", "100 pairs", "rss_bytes_per_pc", "rss", False, 0,
                               target_abs_max=72 * 1024, kind="memory")
        self.assertEqual(ab.is_base_regression(mem_row, [200_000.0], [204_000.0])[0], False)
        self.assertEqual(ab.is_base_regression(mem_row, [200_000.0], [210_000.0])[0], True)

    def test_evaluate_gates_and_delivery_sanity(self) -> None:
        results = {
            "profile": "quick",
            "runs_per_cell": 2,
            "base_label": "v0.6.13",
            "head_label": "head",
            "refs": ["str0m"],
            "environment": {"cpu": "TestCPU"},
            "runs": [
                make_run("rtci-base", "media", "1 conn x 1000 pps x 1200 B", 0,
                         {"cpu_us_per_packet": 90.0, "delivered": 1.0}),
                make_run("rtci-head", "media", "1 conn x 1000 pps x 1200 B", 0,
                         {"cpu_us_per_packet": 20.0, "delivered": 1.0}),
                make_run("str0m", "media", "1 conn x 1000 pps x 1200 B", 0,
                         {"cpu_us_per_packet": 25.0, "delivered": 1.0}),
                make_run("rtci-base", "media", "1 conn x 1000 pps x 1200 B, allocations", 0,
                         {"allocs_per_packet": 55.0}),
                make_run("rtci-head", "media", "1 conn x 1000 pps x 1200 B, allocations", 0,
                         {"allocs_per_packet": 0.8}),
                make_run("str0m", "media", "1 conn x 1000 pps x 1200 B, allocations", 0,
                         {"allocs_per_packet": 2.4}),
            ],
        }
        md, failures = ab.evaluate_and_render(
            results, check_base=True, require_beat_base=True, check_targets=True
        )
        self.assertEqual(failures, [])
        self.assertIn("Gate: **PASS**", md)
        self.assertIn("0.80x", md)

        # Delivery drop on head must fail even if CPU is fast.
        bad = json.loads(json.dumps(results))
        bad["runs"][1]["metrics"]["delivered"] = 0.50
        _, bad_failures = ab.evaluate_and_render(bad, check_base=True)
        self.assertTrue(any("delivered" in f for f in bad_failures))

        # Target miss fails only when check_targets=True.
        slow_vs_str0m = json.loads(json.dumps(results))
        slow_vs_str0m["runs"][1]["metrics"]["cpu_us_per_packet"] = 24.0  # 0.96x str0m (> 0.90x)
        _, f_base = ab.evaluate_and_render(slow_vs_str0m, check_base=True, check_targets=False)
        self.assertEqual(f_base, [])
        _, f_target = ab.evaluate_and_render(slow_vs_str0m, check_base=True, check_targets=True)
        self.assertTrue(any("missed target" in f for f in f_target))

    def test_report_only_cli(self) -> None:
        results = {
            "profile": "quick",
            "runs_per_cell": 1,
            "base_label": "v0.6.13",
            "head_label": "v0.6.13",
            "refs": ["str0m"],
            "environment": {},
            "runs": [
                make_run("rtci-base", "rtt", "200 B", 0, {"p50_us": 200.0, "p99_us": 300.0}),
                make_run("rtci-head", "rtt", "200 B", 0, {"p50_us": 200.0, "p99_us": 300.0}),
                make_run("str0m", "rtt", "200 B", 0, {"p50_us": 80.0, "p99_us": 120.0}),
            ],
        }
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "ab-results.json"
            p.write_text(json.dumps(results), encoding="utf-8")
            rc_ok = ab.main(["--report-only", str(p), "--check-base", "--out", td])
            self.assertEqual(rc_ok, 0)
            self.assertTrue((Path(td) / "ab-report.md").is_file())
            rc_fail = ab.main(["--report-only", str(p), "--check-base", "--check-targets"])
            self.assertEqual(rc_fail, 1)


if __name__ == "__main__":
    unittest.main()
