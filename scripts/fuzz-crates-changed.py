#!/usr/bin/env python3
"""Which fuzz crates a change reaches.

Reads changed paths (one per line) on stdin and prints a JSON list of the ``key`` values of
``.github/workflows/fuzz.yml``'s matrix (``dtls``, ``sctp``, the root crate's key, ...) whose
crate the change reaches: the crate whose directory a path is under, and every workspace crate that depends on
it (transitively, from ``cargo metadata --no-deps``: a change to ``rtci-shared`` reaches every
crate; ``rtci-crypto`` reaches the crates that forward its provider features and the engine).
The ``rtci`` crate's own fuzz crate (``./fuzz``, under the key the matrix gives it) is reached
by ``src/``, ``fuzz/`` and by any crate it depends on. Every key is printed when a path is global (this script, the
workflow, ``scripts/fuzz-plan.py``, ``oss-fuzz/``, the root ``Cargo.toml``, ``Cargo.lock``, ``rust-toolchain*``), when
``--all`` is given (a dispatch, or a file list that could not be read), or when ``cargo
metadata`` fails. Paths outside every crate (docs, other scripts) reach nothing.

Usage: ``git diff --name-only BASE...HEAD | python3 scripts/fuzz-crates-changed.py``
       ``python3 scripts/fuzz-crates-changed.py --all``
Tests: ``python3 scripts/test_fuzz_crates_changed.py``.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FUZZ_YML = ROOT / ".github" / "workflows" / "fuzz.yml"

# A change to any of these reaches every fuzz crate.
GLOBAL_PREFIXES = (
    ".github/workflows/fuzz.yml",
    "oss-fuzz/",
    "scripts/fuzz-crates-changed.py",
    "scripts/fuzz-plan.py",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
)
# Paths of the root crate (`rtci`), which has no directory of its own.
ROOT_CRATE_PREFIXES = ("src/", "fuzz/", "benches/", "tests/")


def matrix_keys(text: str) -> dict[str, str]:
    """Crate name -> matrix key, from the first JSON matrix of fuzz.yml."""
    matrices = [json.loads(m) for m in re.findall(r"'(\[\{.*?\}\])'", text)]
    keys: dict[str, str] = {}
    for matrix in matrices:
        for entry in matrix:
            keys[entry["crate"]] = entry["key"]
    return keys


def workspace_graph(metadata: dict) -> tuple[dict[str, str], dict[str, set[str]]]:
    """From ``cargo metadata --no-deps``: each workspace package's directory (relative to the
    root, "" for the root crate) and, for each package, the packages that depend on it."""
    dirs: dict[str, str] = {}
    dependents: dict[str, set[str]] = {}
    names = {p["name"] for p in metadata["packages"]}
    for package in metadata["packages"]:
        manifest = Path(package["manifest_path"])
        try:
            directory = manifest.parent.relative_to(ROOT).as_posix()
        except ValueError:
            directory = manifest.parent.as_posix()
        dirs[package["name"]] = "" if directory == "." else directory
        dependents.setdefault(package["name"], set())
        for dependency in package.get("dependencies", []):
            if dependency["name"] in names:
                dependents.setdefault(dependency["name"], set()).add(package["name"])
    return dirs, dependents


def reached(paths: list[str], dirs: dict[str, str], dependents: dict[str, set[str]]) -> set[str]:
    """The workspace packages a change to ``paths`` reaches: the owning package of each path
    and everything that depends on it, transitively."""
    touched: set[str] = set()
    for path in paths:
        if path.startswith(ROOT_CRATE_PREFIXES):
            touched.add("rtci")
        # The longest directory that is a prefix of the path owns it (rtci-video/interop is
        # under rtci-video, but is its own package).
        owner = None
        for name, directory in dirs.items():
            if directory and (path == directory or path.startswith(directory + "/")):
                if owner is None or len(directory) > len(dirs[owner]):
                    owner = name
        if owner is not None:
            touched.add(owner)
    out: set[str] = set()
    stack = list(touched)
    while stack:
        name = stack.pop()
        if name in out:
            continue
        out.add(name)
        stack.extend(dependents.get(name, ()))
    return out


def is_global(paths: list[str]) -> bool:
    return any(path.startswith(GLOBAL_PREFIXES) for path in paths)


def keys_for(paths: list[str], keys: dict[str, str], metadata: dict | None) -> list[str]:
    """The matrix keys to fuzz for ``paths``; every key when the change is global or the
    workspace graph is unknown."""
    if metadata is None or is_global(paths):
        return sorted(set(keys.values()))
    dirs, dependents = workspace_graph(metadata)
    packages = reached(paths, dirs, dependents)
    return sorted({keys[name] for name in packages if name in keys})


def cargo_metadata() -> dict | None:
    try:
        out = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"fuzz-crates-changed: cargo metadata failed ({error}); every crate", file=sys.stderr)
        return None
    return json.loads(out)


def main(argv: list[str]) -> int:
    keys = matrix_keys(FUZZ_YML.read_text(encoding="utf-8"))
    if "--all" in argv:
        print(json.dumps(sorted(set(keys.values()))))
        return 0
    paths = [line.strip() for line in sys.stdin if line.strip()]
    print(json.dumps(keys_for(paths, keys, cargo_metadata())))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
