#!/usr/bin/env python3
"""Runs the comparison matrix (benchmarks/compare/README.md) and writes one JSON file.

Every cell of the matrix is one invocation of one driver (``bench-<stack> <scenario> ...``),
repeated ``--runs`` times, one after the other (never two drivers at once). A driver prints
one JSON object as the last line of its standard output; this script adds the run index and
the command, and writes all of them with a description of the machine to
``<out>/results.json``. ``report.py`` turns that file into the tables.

A run that times out, crashes or prints no JSON is recorded as ``status: error`` with the end
of its standard error; a driver that cannot do a scenario says ``status: na`` with its reason.
Nothing is retried.

Usage::

    harness.py --bin-dir build/bin --profile quick [--runs N] [--stacks rtci,pion]
               [--scenarios throughput,rtt] [--out results/<stamp>]
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import platform
import resource
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
STACKS = ["rtci", "str0m", "webrtc-rs", "rustrtc", "pion", "libdatachannel"]
SCENARIOS = ["throughput", "rtt", "media", "forward", "setup", "idle"]


@dataclass(frozen=True)
class Cell:
    """One cell of the matrix: a scenario with its arguments and the label of its table row."""

    scenario: str
    label: str
    args: tuple[str, ...] = ()
    # Seconds the run may take beyond its warm-up and window (connecting, tearing down).
    allowance: float = 120.0

    def argv(self, window: tuple[float, float]) -> list[str]:
        warmup, seconds = window
        out = [self.scenario, *self.args]
        if self.scenario in ("throughput", "media", "forward", "idle") and "--seconds" not in self.args:
            out += ["--seconds", str(seconds), "--warmup", str(warmup)]
        return out


def throughput(size: int, conns: int = 1, ordered: bool = True) -> Cell:
    label = f"{size} B, {'ordered' if ordered else 'unordered'}, N={conns}"
    args = ("--size", str(size), "--conns", str(conns)) + (() if ordered else ("--unordered",))
    return Cell("throughput", label, args)


def media(conns: int, pps: int = 1000, size: int = 1200, allocs: bool = False) -> Cell:
    label = f"{conns} conn x {pps} pps x {size} B" + (", allocations" if allocs else "")
    args = ("--conns", str(conns), "--pps", str(pps), "--size", str(size))
    return Cell("media", label, args + (("--count-allocs",) if allocs else ()), 120 + 0.3 * conns)


def forward(receivers: int, pps: int = 1000, size: int = 1200, allocs: bool = False) -> Cell:
    label = f"1 -> {receivers} x {pps} pps x {size} B" + (", allocations" if allocs else "")
    args = ("--receivers", str(receivers), "--pps", str(pps), "--size", str(size))
    return Cell("forward", label, args + (("--count-allocs",) if allocs else ()), 120 + 0.3 * receivers)


def idle(conns: int, seconds: float = 10) -> Cell:
    return Cell("idle", f"{conns} pairs", ("--conns", str(conns), "--seconds", str(seconds), "--warmup", "2"),
                120 + 0.3 * conns)


def alloc_throughput(size: int) -> Cell:
    return Cell("throughput", f"{size} B, ordered, N=1, allocations",
                ("--size", str(size), "--count-allocs"))


@dataclass
class Profile:
    runs: int
    window: tuple[float, float]  # warm-up, seconds
    cells: list[Cell] = field(default_factory=list)


PROFILES: dict[str, Profile] = {
    # A smoke pass: every scenario once, short windows (minutes per stack).
    "quick": Profile(1, (1.0, 5.0), [
        throughput(1024), throughput(16384), throughput(65536), throughput(200),
        Cell("rtt", "200 B", ("--size", "200", "--count", "500")),
        media(1),
        forward(1),
        Cell("setup", "offer to open", ("--count", "10")),
        idle(1, 5), idle(100, 5),
        media(1, allocs=True), alloc_throughput(1024),
    ]),
    # The published table (issue #100): five runs of every cell.
    "full": Profile(5, (2.0, 10.0), [
        throughput(1024), throughput(16384), throughput(65536),
        throughput(1024, ordered=False), throughput(1024, conns=10), throughput(200),
        Cell("rtt", "200 B", ("--size", "200", "--count", "2000")),
        Cell("rtt", "1024 B", ("--size", "1024", "--count", "2000")),
        media(1), media(10),
        forward(1), forward(10), forward(100),
        Cell("setup", "offer to open", ("--count", "50")),
        idle(1), idle(100), idle(1000),
        media(1, allocs=True), forward(10, allocs=True), alloc_throughput(1024), alloc_throughput(200),
    ]),
    # Scale and memory (issue #101): many connections in one process, fan-out to many.
    "scale": Profile(1, (5.0, 20.0), [
        idle(100, 20), idle(1000, 20), idle(5000, 20),
        media(100, pps=50, size=160), media(1000, pps=50, size=160),
        forward(10), forward(100), forward(1000, pps=300),
        media(100, pps=50, size=160, allocs=True), forward(100, allocs=True),
    ]),
}


def driver(bin_dir: Path, stack: str) -> Path:
    return bin_dir / f"bench-{stack}"


def raise_fd_limit() -> None:
    """Thousands of connections need thousands of sockets: the soft limit goes to the hard one."""
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = hard if hard != resource.RLIM_INFINITY else 1 << 20
    if soft < target:
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
        except (ValueError, OSError):
            pass


def run_one(binary: Path, argv: list[str], timeout: float) -> dict:
    cmd = [str(binary), *argv]
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                           preexec_fn=raise_fd_limit)
    except subprocess.TimeoutExpired as e:
        err = (e.stderr or b"")
        err = err.decode(errors="replace") if isinstance(err, bytes) else err
        return {"status": "error", "reason": f"timed out after {timeout:.0f} s", "stderr": err[-2000:]}
    lines = [l for l in p.stdout.splitlines() if l.startswith("{")]
    if not lines:
        return {"status": "error", "reason": f"exit {p.returncode}, no JSON", "stderr": p.stderr[-2000:]}
    try:
        out = json.loads(lines[-1])
    except json.JSONDecodeError as e:
        return {"status": "error", "reason": f"bad JSON: {e}", "stderr": p.stderr[-2000:]}
    if out.get("status") == "error":
        out["stderr"] = p.stderr[-2000:]
    return out


def read(path: str) -> str | None:
    try:
        return Path(path).read_text().strip()
    except OSError:
        return None


def command_output(cmd: list[str]) -> str | None:
    if not shutil.which(cmd[0]):
        return None
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=30).stdout.strip().splitlines()[0]
    except (subprocess.SubprocessError, IndexError):
        return None


def environment() -> dict:
    """What the figures depend on besides the code: the machine, its kernel and the toolchains."""
    cpu = None
    cpuinfo = read("/proc/cpuinfo")
    if cpuinfo:
        for line in cpuinfo.splitlines():
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    mem_kib = None
    meminfo = read("/proc/meminfo")
    if meminfo:
        mem_kib = int(meminfo.splitlines()[0].split()[1])
    rev = subprocess.run(["git", "-C", str(HERE), "describe", "--always", "--dirty", "--tags"],
                         capture_output=True, text=True).stdout.strip() or None
    return {
        "date": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "host": platform.node(),
        "os": platform.system(),
        "kernel": platform.release(),
        "arch": platform.machine(),
        "cpu": cpu or platform.processor() or None,
        "cores": os.cpu_count(),
        "memory_kib": mem_kib,
        "governor": read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "rtci_rev": rev,
        "github_run": os.environ.get("GITHUB_RUN_ID"),
        "rustc": command_output(["rustc", "-V"]),
        "go": command_output(["go", "version"]),
        "cc": command_output(["cc", "--version"]),
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin-dir", type=Path, default=HERE / "build" / "bin")
    ap.add_argument("--profile", choices=sorted(PROFILES), default="quick")
    ap.add_argument("--runs", type=int, help="runs of every cell (default: the profile's)")
    ap.add_argument("--stacks", default=",".join(STACKS))
    ap.add_argument("--scenarios", default=",".join(SCENARIOS))
    ap.add_argument("--out", type=Path)
    a = ap.parse_args(argv)

    profile = PROFILES[a.profile]
    runs = a.runs or profile.runs
    stacks = [s for s in a.stacks.split(",") if s]
    scenarios = {s for s in a.scenarios.split(",") if s}
    unknown = [s for s in stacks if s not in STACKS] + sorted(scenarios - set(SCENARIOS))
    if unknown:
        ap.error(f"unknown stack or scenario: {', '.join(unknown)}")
    out = a.out or HERE / "results" / dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out.mkdir(parents=True, exist_ok=True)

    cells = [c for c in profile.cells if c.scenario in scenarios]
    results = {"environment": environment(), "profile": a.profile, "runs_per_cell": runs, "runs": []}
    for stack in stacks:
        binary = driver(a.bin_dir, stack)
        for cell in cells:
            argv_ = cell.argv(profile.window)
            for run in range(runs):
                if binary.exists():
                    timeout = profile.window[0] + profile.window[1] + cell.allowance
                    r = run_one(binary, argv_, timeout)
                else:
                    r = {"status": "na", "reason": f"{binary.name} was not built"}
                r.update({"stack": stack, "label": cell.label, "run": run, "argv": argv_})
                r.setdefault("scenario", cell.scenario)
                results["runs"].append(r)
                print(f"{stack:15} {cell.scenario:10} {cell.label:40} run {run}: {r['status']}"
                      + (f" ({r.get('reason')})" if r["status"] != "ok" else ""), flush=True)
                # A driver that cannot do the cell will not on the next run either.
                if r["status"] == "na":
                    break
            (out / "results.json").write_text(json.dumps(results, indent=1) + "\n")
    (out / "results.json").write_text(json.dumps(results, indent=1) + "\n")
    print(out / "results.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
