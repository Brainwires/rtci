#!/usr/bin/env python3
"""Unit tests for scripts/check-bench-names.py: the crate prefix, names given twice (train/38's
`rtci-rtp` and `rtci-sdp` "Benchmark Marshal"), group names, names the check cannot read.

    python3 scripts/test_check_bench_names.py
"""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_bench_names", HERE / "check-bench-names.py")
cbn = importlib.util.module_from_spec(spec)
sys.modules["check_bench_names"] = cbn
spec.loader.exec_module(cbn)


def tree(directory: Path, crates: dict[str, str]) -> Path:
    """A workspace whose members are `crates` (name -> source of benches/bench.rs)."""
    members = ", ".join(f'"{name}"' for name in crates)
    (directory / "Cargo.toml").write_text(f"[workspace]\nmembers = [{members}]\n")
    for name, source in crates.items():
        (directory / name / "benches").mkdir(parents=True)
        (directory / name / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\n\n[[bench]]\nname = "bench"\nharness = false\n'
        )
        (directory / name / "benches" / "bench.rs").write_text(source)
    return directory


def problems(crates: dict[str, str]) -> list[str]:
    with tempfile.TemporaryDirectory() as d:
        return cbn.check(tree(Path(d), crates))[1]


def names(crates: dict[str, str]) -> list[str]:
    with tempfile.TemporaryDirectory() as d:
        return [b.name for b in cbn.check(tree(Path(d), crates))[0]]


class Names(unittest.TestCase):
    def test_train_38s_rtp_and_sdp_marshal_benches_are_refused(self):
        found = problems(
            {
                "rtci-rtp": 'c.bench_function("Benchmark Marshal", |b| {});\n'
                'c.bench_function("Benchmark Unmarshal ", |b| {});\n',
                "rtci-sdp": 'c.bench_function("Benchmark Marshal", |b| {});\n',
            }
        )
        self.assertTrue(any("is named again" in p and "Benchmark Marshal" in p for p in found), found)
        self.assertTrue(any("does not start with 'RTP/'" in p for p in found), found)
        self.assertTrue(any("does not start with 'SDP/'" in p for p in found), found)

    def test_prefixed_names_pass(self):
        crates = {
            "rtci-rtp": 'c.bench_function("RTP/Marshal", |b| {});\n',
            "rtci-sdp": 'c.bench_function("SDP/Marshal", |b| {});\n',
        }
        self.assertEqual([], problems(crates))
        self.assertEqual(["RTP/Marshal", "SDP/Marshal"], names(crates))

    def test_the_prefix_is_the_crate_in_any_case(self):
        self.assertEqual([], problems({"rtci-interceptor": 'c.bench_function("Interceptor/Pacer", |b| {});\n'}))
        self.assertTrue(problems({"rtci-interceptor": 'c.bench_function("Pacer/x", |b| {});\n'}))
        self.assertTrue(problems({"rtci-rtp": 'c.bench_function("RTP", |b| {});\n'}), "no slash: no prefix")

    def test_a_group_names_the_benches_called_on_it(self):
        source = (
            'fn one(g: &mut BenchmarkGroup<WallTime>) { g.bench_function("Encrypt/RTP", |b| {}); }\n'
            'fn two(g: &mut BenchmarkGroup<WallTime>) {\n'
            '    g.bench_function(format!("Setup/{label}/{name}"), |b| {});\n}\n'
            'fn benches() { let mut c = Criterion::default(); let mut g = c.benchmark_group("SRTP"); }\n'
        )
        self.assertEqual(["SRTP/Encrypt/RTP", "SRTP/Setup/{label}/{name}"], names({"rtci-srtp": source}))
        self.assertEqual([], problems({"rtci-srtp": source}))
        self.assertTrue(problems({"rtci-dtls": source}), "SRTP/ is not rtci-dtls's prefix")

    def test_formatted_names_are_checked_by_their_start_only(self):
        source = (
            'fn f(g: &mut G) { g.bench_function(format!("Encrypt/{x}"), |b| {});\n'
            ' g.bench_function(format!("Encrypt/{x}"), |b| {}); }\n'
            'fn benches() { let mut g = criterion.benchmark_group("DTLS"); }\n'
        )
        self.assertEqual([], problems({"rtci-dtls": source}))
        self.assertTrue(problems({"rtci-dtls": 'c.bench_function(format!("{x}/y"), |b| {});\n'}))

    def test_names_the_check_cannot_read_are_refused(self):
        self.assertTrue(problems({"rtci-rtp": "let n = name(); c.bench_function(n, |b| {});\n"}))
        self.assertTrue(problems({"rtci-rtp": 'c.bench_with_input(BenchmarkId::new("RTP/x", 1), &1, |b, i| {});\n'
                                              'c.bench_function("RTP/y", |b| {});\n'}))
        self.assertTrue(problems({"rtci-rtp": 'g.bench_function("x", |b| {});\n'}), "a group receiver without a group")
        two = 'c.benchmark_group("RTP"); c.benchmark_group("RTP2"); g.bench_function("x", |b| {});\n'
        self.assertTrue(problems({"rtci-rtp": two}))

    def test_comments_are_not_read(self):
        source = '// c.bench_function("Benchmark Marshal", |b| {});\nc.bench_function("RTP/Marshal", |b| {}); // RTP\n'
        self.assertEqual(["RTP/Marshal"], names({"rtci-rtp": source}))

    def test_a_target_without_benchmarks_is_skipped(self):
        crates = {"rtci-interceptor": "fn main() { println!(\"a table\"); }\n", "rtci-rtp": 'c.bench_function("RTP/x", |b| {});\n'}
        self.assertEqual([], problems(crates))

    def test_the_root_packages_benches_are_read_with_its_prefix(self):
        with tempfile.TemporaryDirectory() as d:
            root = tree(Path(d), {"rtci-rtp": 'c.bench_function("RTP/x", |b| {});\n'})
            manifest = root / "Cargo.toml"
            manifest.write_text(
                '[package]\nname = "rtci"\n\n[[bench]]\nname = "pc"\nharness = false\n\n'
                + manifest.read_text()
            )
            (root / "benches").mkdir()
            (root / "benches" / "pc.rs").write_text(
                'let mut g = c.benchmark_group("RTCI");\ng.bench_function("media", |b| {});\n'
                'g.bench_function("media", |b| {});\n'
            )
            benches, found = cbn.check(root)
        self.assertIn("RTCI/media", [b.name for b in benches])
        self.assertTrue(any("is named again" in p and "RTCI/media" in p for p in found), found)


class Repository(unittest.TestCase):
    def test_this_repository_passes(self):
        benches, found = cbn.check(HERE.parent)
        self.assertEqual([], found)
        self.assertGreater(len(benches), 50)


if __name__ == "__main__":
    unittest.main(verbosity=2)
