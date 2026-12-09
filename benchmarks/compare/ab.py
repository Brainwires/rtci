#!/usr/bin/env python3
"""Same-job interleaved A/B harness for rtci 0.7 (base vs head + reference stacks).

Runs every target cell of the comparison matrix in alternating rounds on the same machine:
even rounds run ``rtci-base`` before ``rtci-head`` and odd rounds run ``rtci-head`` before
``rtci-base`` (with reference stacks such as ``str0m`` and ``webrtc-rs`` in every round), so
host and thermal drift falls symmetrically on base and head.

Outputs:
  * ``<out>/ab-results.json``: raw per-run driver outputs and machine metadata;
  * ``<out>/ab-report.md``: Markdown table with medians, ranges, ``head/base``, ``head/str0m``,
    the 0.7 targets, and per-row gate verdicts.

Gates (exit status 1 when violated, 2 on bad usage):
  * ``--check-base``: fail if any cell regresses vs base, errors, or drops >1% of packets;
  * ``--require-beat-base``: fail unless every cell strictly improves on base;
  * ``--check-targets``: fail unless every cell meets its 0.7 target row.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import statistics
import sys
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import harness  # noqa: E402

BASE_STACK = "rtci-base"
HEAD_STACK = "rtci-head"

# Minimum share of packets that must be delivered in media/forward cells so a broken build
# cannot appear faster by dropping packets.
MIN_DELIVERED = 0.99


@dataclass(frozen=True)
class TargetRow:
    """One tracked metric row in the A/B summary table."""

    scenario: str
    label: str
    metric: str
    title: str
    higher_is_better: bool
    decimals: int
    # Ratio target against str0m: if higher_is_better, head/str0m >= target_vs_str0m;
    # if lower_is_better, head/str0m <= target_vs_str0m.
    target_vs_str0m: float | None = None
    # Absolute upper bound (lower_is_better) when the target is not a ratio to str0m.
    target_abs_max: float | None = None
    # Classification for base-regression tolerance: "timing", "alloc", or "memory".
    kind: str = "timing"

    def target_text(self) -> str:
        if self.target_vs_str0m is not None:
            op = "≥" if self.higher_is_better else "≤"
            return f"{op} {self.target_vs_str0m:.2f}x str0m"
        if self.target_abs_max is not None:
            if self.kind == "memory":
                return f"≤ {self.target_abs_max / 1024:.0f} KiB"
            return f"≤ {self.target_abs_max:.1f}"
        return "-"


TARGET_ROWS: list[TargetRow] = [
    TargetRow("media", "1 conn x 1000 pps x 1200 B", "cpu_us_per_packet",
              "SRTP media CPU/pkt (µs)", False, 2, target_vs_str0m=0.90),
    TargetRow("media", "1 conn x 1000 pps x 1200 B, allocations", "allocs_per_packet",
              "SRTP media allocs/pkt", False, 1, target_abs_max=1.0, kind="alloc"),
    TargetRow("forward", "1 -> 1 x 1000 pps x 1200 B", "cpu_us_per_packet",
              "Forwarding CPU/pkt (µs)", False, 2, target_vs_str0m=0.90),
    TargetRow("rtt", "200 B", "p50_us",
              "DC RTT p50 (µs)", False, 0, target_vs_str0m=1.00),
    TargetRow("rtt", "200 B", "p99_us",
              "DC RTT p99 (µs)", False, 0, target_vs_str0m=1.00),
    TargetRow("throughput", "200 B, ordered, N=1", "mbit_s",
              "DC throughput 200 B (Mbit/s)", True, 1, target_vs_str0m=1.10),
    TargetRow("throughput", "1024 B, ordered, N=1", "mbit_s",
              "DC throughput 1 KiB (Mbit/s)", True, 1, target_vs_str0m=1.10),
    TargetRow("throughput", "16384 B, ordered, N=1", "mbit_s",
              "DC throughput 16 KiB (Mbit/s)", True, 1, target_vs_str0m=1.10),
    TargetRow("throughput", "65536 B, ordered, N=1", "mbit_s",
              "DC throughput 64 KiB (Mbit/s)", True, 1, target_vs_str0m=1.10),
    TargetRow("throughput", "200 B, ordered, N=1", "cpu_s_per_gbit",
              "DC CPU/Gbit 200 B (core-s)", False, 3, target_vs_str0m=0.90),
    TargetRow("throughput", "1024 B, ordered, N=1", "cpu_s_per_gbit",
              "DC CPU/Gbit 1 KiB (core-s)", False, 3, target_vs_str0m=0.90),
    TargetRow("throughput", "16384 B, ordered, N=1", "cpu_s_per_gbit",
              "DC CPU/Gbit 16 KiB (core-s)", False, 3, target_vs_str0m=0.90),
    TargetRow("throughput", "65536 B, ordered, N=1", "cpu_s_per_gbit",
              "DC CPU/Gbit 64 KiB (core-s)", False, 3, target_vs_str0m=0.90),
    TargetRow("throughput", "1024 B, ordered, N=1, allocations", "allocs_per_msg",
              "DC allocs/msg 1 KiB", False, 1, target_abs_max=4.0, kind="alloc"),
    TargetRow("setup", "offer to open", "p50_ms",
              "Setup offer→open p50 (ms)", False, 2, target_vs_str0m=1.00),
    TargetRow("setup", "offer to open", "p99_ms",
              "Setup offer→open p99 (ms)", False, 2, target_vs_str0m=1.00),
    TargetRow("idle", "100 pairs", "rss_bytes_per_pc",
              "Idle RSS/conn 100 pairs (B)", False, 0, target_abs_max=72 * 1024, kind="memory"),
    TargetRow("idle", "100 pairs", "pss_bytes_per_pc",
              "Idle PSS/conn 100 pairs (B)", False, 0, target_abs_max=72 * 1024, kind="memory"),
    TargetRow("idle", "1 pairs", "cpu_us_per_pc_s",
              "Idle CPU/conn 1 pair (µs/s)", False, 2, target_vs_str0m=1.00),
    TargetRow("idle", "100 pairs", "cpu_us_per_pc_s",
              "Idle CPU/conn 100 pairs (µs/s)", False, 2, target_vs_str0m=1.00),
]

AB_PROFILES: dict[str, harness.Profile] = {
    "ab": harness.Profile(5, (2.0, 10.0), [
        harness.throughput(200),
        harness.throughput(1024),
        harness.throughput(16384),
        harness.throughput(65536),
        harness.Cell("rtt", "200 B", ("--size", "200", "--count", "2000")),
        harness.media(1),
        harness.forward(1),
        harness.Cell("setup", "offer to open", ("--count", "30")),
        harness.idle(1, 10),
        harness.idle(100, 10),
        harness.media(1, allocs=True),
        harness.alloc_throughput(1024),
    ]),
    "quick": harness.Profile(2, (1.0, 5.0), [
        harness.throughput(200),
        harness.throughput(1024),
        harness.throughput(16384),
        harness.throughput(65536),
        harness.Cell("rtt", "200 B", ("--size", "200", "--count", "500")),
        harness.media(1),
        harness.forward(1),
        harness.Cell("setup", "offer to open", ("--count", "10")),
        harness.idle(1, 5),
        harness.idle(100, 5),
        harness.media(1, allocs=True),
        harness.alloc_throughput(1024),
    ]),
}


def round_order(round_idx: int, refs: list[str]) -> list[str]:
    """Interleaved stack order for a given round index."""
    if round_idx % 2 == 0:
        return [BASE_STACK, HEAD_STACK, *refs]
    return [HEAD_STACK, BASE_STACK, *refs]


def fmt_num(x: float, decimals: int) -> str:
    return f"{x:,.{decimals}f}"


def fmt_cell(values: list[float], decimals: int) -> str:
    if not values:
        return "-"
    med = statistics.median(values)
    if len(values) == 1:
        return fmt_num(med, decimals)
    return f"{fmt_num(med, decimals)} ({fmt_num(min(values), decimals)}-{fmt_num(max(values), decimals)})"


def fmt_ratio(num: float | None, den: float | None) -> str:
    if num is None or den is None or den == 0:
        return "-"
    return f"{num / den:.2f}x"


def is_base_regression(row: TargetRow, base_vals: list[float], head_vals: list[float]) -> tuple[bool, str | None]:
    """Return (regressed, reason) comparing head against base with noise-aware separation."""
    if not base_vals or not head_vals:
        return False, None
    base_med = statistics.median(base_vals)
    head_med = statistics.median(head_vals)
    if base_med <= 0:
        return False, None

    if row.kind == "alloc":
        if head_med > base_med + 0.25:
            return True, f"allocs {head_med:.2f} > base {base_med:.2f}"
        return False, None

    if row.kind == "memory":
        if head_med > base_med * 1.03 and (head_med - base_med) > 2048:
            return True, f"memory {head_med:.0f} B > base {base_med:.0f} B (+{(head_med / base_med - 1) * 100:.1f}%)"
        return False, None

    # Timing / CPU / throughput metrics: guard against single-round noise while catching real
    # regressions strictly.
    ratio = head_med / base_med
    if row.higher_is_better:
        separated = max(head_vals) < min(base_vals)
        if ratio < 0.90 or (ratio < 0.95 and separated):
            return True, f"median {ratio:.2f}x base (lower)"
        return False, None

    separated = min(head_vals) > max(base_vals)
    if ratio > 1.10 or (ratio > 1.05 and separated):
        return True, f"median {ratio:.2f}x base (slower)"
    return False, None


def beats_base(row: TargetRow, base_vals: list[float], head_vals: list[float]) -> bool:
    if not base_vals or not head_vals:
        return False
    base_med = statistics.median(base_vals)
    head_med = statistics.median(head_vals)
    if row.higher_is_better:
        return head_med > base_med
    return head_med < base_med


def meets_target(row: TargetRow, head_vals: list[float], str0m_vals: list[float]) -> tuple[bool | None, str]:
    """Return (passed_or_none_if_unmeasured, label)."""
    if not head_vals:
        return None, "missing"
    head_med = statistics.median(head_vals)
    if row.target_abs_max is not None:
        ok = head_med <= row.target_abs_max
        return ok, "TARGET" if ok else "miss"
    if row.target_vs_str0m is not None:
        if not str0m_vals:
            return None, "no str0m"
        str0m_med = statistics.median(str0m_vals)
        if str0m_med <= 0:
            return None, "no str0m"
        ratio = head_med / str0m_med
        ok = ratio >= row.target_vs_str0m if row.higher_is_better else ratio <= row.target_vs_str0m
        return ok, "TARGET" if ok else "miss"
    return True, "ok"


def evaluate_and_render(
    results: dict,
    *,
    check_base: bool = True,
    require_beat_base: bool = False,
    check_targets: bool = False,
) -> tuple[str, list[str]]:
    """Render Markdown report and return (markdown, failure_reasons)."""
    env = results.get("environment", {})
    base_label = results.get("base_label", "base")
    head_label = results.get("head_label", "head")
    refs = results.get("refs", [])
    runs = results.get("runs", [])

    # (scenario, label) -> stack -> list[run]
    grid: dict[tuple[str, str], dict[str, list[dict]]] = defaultdict(lambda: defaultdict(list))
    present_cells: set[tuple[str, str]] = set()
    for r in runs:
        key = (r.get("scenario"), r.get("label"))
        grid[key][r["stack"]].append(r)
        present_cells.add(key)

    failures: list[str] = []
    # Check hard errors and packet delivery sanity on head runs.
    for (scenario, label), by_stack in sorted(grid.items()):
        for stack_name in (BASE_STACK, HEAD_STACK):
            for r in by_stack.get(stack_name, []):
                if r.get("status") != "ok":
                    failures.append(
                        f"{stack_name} {scenario} ({label}) run {r.get('run')}: "
                        f"{r.get('status')} ({r.get('reason')})"
                    )
                elif stack_name == HEAD_STACK and scenario in ("media", "forward"):
                    delivered = (r.get("metrics") or {}).get("delivered")
                    if isinstance(delivered, (int, float)) and delivered < MIN_DELIVERED:
                        failures.append(
                            f"{HEAD_STACK} {scenario} ({label}) run {r.get('run')}: "
                            f"delivered {delivered:.3f} < {MIN_DELIVERED}"
                        )

    out: list[str] = [
        f"# rtci A/B benchmark: `{base_label}` vs `{head_label}`",
        "",
        f"Profile `{results.get('profile')}`, {results.get('runs_per_cell')} interleaved run(s)/cell "
        f"(even rounds: base→head; odd rounds: head→base).",
        "",
        "| Machine | Value |",
        "|---|---|",
    ]
    for k in ("date", "cpu", "cores", "memory_kib", "kernel", "arch", "governor", "github_run", "rustc"):
        out.append(f"| {k} | {env.get(k) if env.get(k) is not None else 'n/a'} |")
    out.append("")

    cols = [f"base (`{base_label}`)", f"head (`{head_label}`)"] + [f"`{r}`" for r in refs]
    header = "| Metric | " + " | ".join(cols) + " | head/base | head/str0m | Target | Status |"
    sep = "|---|" + "---:|" * len(cols) + "---:|---:|---|---|"
    out.extend([header, sep])

    for row in TARGET_ROWS:
        if (row.scenario, row.label) not in present_cells:
            continue

        def vals_of(stack: str) -> list[float]:
            rs = grid[(row.scenario, row.label)].get(stack, [])
            return [
                float(r["metrics"][row.metric])
                for r in rs
                if r.get("status") == "ok"
                and isinstance(r.get("metrics"), dict)
                and isinstance(r["metrics"].get(row.metric), (int, float))
            ]

        base_vals = vals_of(BASE_STACK)
        head_vals = vals_of(HEAD_STACK)
        str0m_vals = vals_of("str0m")

        base_med = statistics.median(base_vals) if base_vals else None
        head_med = statistics.median(head_vals) if head_vals else None
        str0m_med = statistics.median(str0m_vals) if str0m_vals else None

        regressed, reg_reason = is_base_regression(row, base_vals, head_vals)
        target_ok, target_status = meets_target(row, head_vals, str0m_vals)
        strict_beat = beats_base(row, base_vals, head_vals)

        status_parts: list[str] = []
        if regressed:
            status_parts.append("REGRESSION")
            if check_base:
                failures.append(f"base regression on {row.title}: {reg_reason}")
        elif strict_beat:
            status_parts.append("better")
        else:
            status_parts.append("same")
            if require_beat_base:
                failures.append(
                    f"did not beat base on {row.title}: head={head_med}, base={base_med}"
                )

        if target_ok is True:
            status_parts.append("target✓")
        elif target_ok is False:
            status_parts.append("target✗")
            if check_targets:
                failures.append(
                    f"missed target ({row.target_text()}) on {row.title}: "
                    f"head={head_med}, str0m={str0m_med}"
                )

        rendered_cols = [
            fmt_cell(base_vals, row.decimals),
            fmt_cell(head_vals, row.decimals),
        ] + [fmt_cell(vals_of(ref), row.decimals) for ref in refs]

        out.append(
            f"| {row.title} | "
            + " | ".join(rendered_cols)
            + f" | {fmt_ratio(head_med, base_med)}"
            + f" | {fmt_ratio(head_med, str0m_med)}"
            + f" | {row.target_text()}"
            + f" | {', '.join(status_parts)} |"
        )

    out.append("")
    if failures:
        out.append("## Gate failures")
        out.append("")
        out.extend(f"- {f}" for f in failures)
        out.append("")
    else:
        out.append("Gate: **PASS**")
        out.append("")

    return "\n".join(out), failures


def run_ab(args: argparse.Namespace) -> int:
    if args.report_only:
        results = json.loads(args.report_only.read_text(encoding="utf-8"))
        md, failures = evaluate_and_render(
            results,
            check_base=args.check_base,
            require_beat_base=args.require_beat_base,
            check_targets=args.check_targets,
        )
        if args.out:
            args.out.mkdir(parents=True, exist_ok=True)
            (args.out / "ab-report.md").write_text(md + "\n", encoding="utf-8")
        print(md)
        return 1 if failures else 0

    profile = AB_PROFILES[args.profile]
    runs = args.runs or profile.runs
    refs = [s for s in args.refs.split(",") if s]
    scenarios = {s for s in args.scenarios.split(",") if s}
    unknown = sorted(scenarios - set(harness.SCENARIOS))
    if unknown:
        print(f"unknown scenario(s): {', '.join(unknown)}", file=sys.stderr)
        return 2

    out = args.out or HERE / "results" / f"ab-{dt.datetime.now(dt.timezone.utc).strftime('%Y%m%dT%H%M%SZ')}"
    out.mkdir(parents=True, exist_ok=True)

    cells = [c for c in profile.cells if c.scenario in scenarios]
    results = {
        "environment": harness.environment(),
        "profile": args.profile,
        "runs_per_cell": runs,
        "base_label": args.base_label,
        "head_label": args.head_label,
        "refs": refs,
        "runs": [],
    }

    for cell in cells:
        argv_ = cell.argv(profile.window)
        timeout = profile.window[0] + profile.window[1] + cell.allowance
        for round_idx in range(runs):
            for stack in round_order(round_idx, refs):
                binary = args.bin_dir / f"bench-{stack}"
                if binary.exists():
                    r = harness.run_one(binary, argv_, timeout)
                else:
                    r = {"status": "na", "reason": f"{binary.name} was not built"}
                r.update({
                    "stack": stack,
                    "label": cell.label,
                    "run": round_idx,
                    "argv": argv_,
                })
                r.setdefault("scenario", cell.scenario)
                results["runs"].append(r)
                print(
                    f"[round {round_idx + 1}/{runs}] {stack:12} {cell.scenario:10} "
                    f"{cell.label:40}: {r['status']}"
                    + (f" ({r.get('reason')})" if r["status"] != "ok" else ""),
                    flush=True,
                )
        (out / "ab-results.json").write_text(json.dumps(results, indent=1) + "\n", encoding="utf-8")

    md, failures = evaluate_and_render(
        results,
        check_base=args.check_base,
        require_beat_base=args.require_beat_base,
        check_targets=args.check_targets,
    )
    (out / "ab-report.md").write_text(md + "\n", encoding="utf-8")
    print(md)
    print(f"wrote {out / 'ab-report.md'}", file=sys.stderr)
    return 1 if failures else 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin-dir", type=Path, default=HERE / "build" / "bin")
    ap.add_argument("--profile", choices=sorted(AB_PROFILES), default="ab")
    ap.add_argument("--runs", type=int, help="interleaved rounds per cell (default: profile's)")
    ap.add_argument("--refs", default="str0m,webrtc-rs", help="comma-separated reference stacks")
    ap.add_argument("--scenarios", default=",".join(harness.SCENARIOS))
    ap.add_argument("--base-label", default="base")
    ap.add_argument("--head-label", default="head")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--check-base", action=argparse.BooleanOptionalAction, default=True)
    ap.add_argument("--require-beat-base", action="store_true", default=False)
    ap.add_argument("--check-targets", action="store_true", default=False)
    ap.add_argument("--report-only", type=Path, help="re-render report and gates from an existing ab-results.json")
    return run_ab(ap.parse_args(argv))


if __name__ == "__main__":
    sys.exit(main())
