#!/usr/bin/env python3
"""Unsafe hygiene (roadmap #113, docs/memory-safety.md).

Fails when a committed Rust file (``git ls-files '*.rs'``):

* has an ``unsafe`` block, ``unsafe impl``, ``unsafe extern`` block or ``#[unsafe(...)]``
  attribute without a ``SAFETY:`` comment on the same line or in the comment lines right above
  it (attribute lines may sit between; when the line before is the start of the same expression,
  ending in ``=``, ``(``, ``=>`` or ``[``, the comment may sit above that line instead);
* declares an ``unsafe fn`` or ``unsafe trait`` without a ``# Safety`` section in its doc
  comment (or a ``SAFETY:`` comment), except an ``unsafe fn`` that implements a method of an
  ``unsafe impl`` (``GlobalAlloc::alloc``: the trait documents the contract) or is declared in
  an ``unsafe extern`` block (the block's comment covers it);

and when a library crate of the workspace (the root crate, each ``rtci-*`` crate, the stream
driver):

* has no ``unsafe`` in its ``src/`` and its ``src/lib.rs`` does not ``#![forbid(unsafe_code)]``;
* has ``unsafe`` in its ``src/`` and its ``src/lib.rs`` does not
  ``#![deny(unsafe_op_in_unsafe_fn)]``.

``unsafe`` inside comments and string literals does not count, nor does a function pointer
type (``unsafe extern "C" fn(...)``), which performs no unsafe operation.

``--inventory`` prints the per-crate counts (the table in docs/memory-safety.md); ``--check``
(the default) also fails when that table is not what the code says, and ``--write`` rewrites it.

Usage: ``python3 scripts/check-unsafe.py [--check | --inventory | --write]``.
"""

from __future__ import annotations

import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOC = ROOT / "docs" / "memory-safety.md"
TABLE_START = "<!-- unsafe-inventory:start (scripts/check-unsafe.py --write) -->"
TABLE_END = "<!-- unsafe-inventory:end -->"

FORBID = "#![forbid(unsafe_code)]"
DENY_OP = "#![deny(unsafe_op_in_unsafe_fn)]"
CHAR_LITERAL = re.compile(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.)|[^\\'\n])'")
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
CONTINUES = ("=", "(", "=>", "[")


@dataclass
class Line:
    code: str = ""
    comment: str = ""


@dataclass
class Site:
    line: int
    kind: str  # block, impl, extern, attribute, fn, trait
    in_unsafe_impl: bool = False  # inside an `unsafe impl` or an `unsafe extern` block


@dataclass
class Scan:
    lines: list[Line] = field(default_factory=list)
    sites: list[Site] = field(default_factory=list)


def scan(text: str) -> Scan:
    """Splits `text` into code and comment per line (string and char literals blanked) and finds
    each `unsafe` keyword in code with what it introduces."""
    out = Scan()
    cur = Line()
    i, n = 0, len(text)
    depth_block_comment = 0
    while i < n:
        c = text[i]
        if c == "\n":
            out.lines.append(cur)
            cur = Line()
            i += 1
            continue
        if depth_block_comment:
            if text.startswith("*/", i):
                depth_block_comment -= 1
                i += 2
            elif text.startswith("/*", i):
                depth_block_comment += 1
                i += 2
            else:
                cur.comment += c
                i += 1
            continue
        if text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            cur.comment += text[i:j]
            i = j
            continue
        if text.startswith("/*", i):
            depth_block_comment = 1
            i += 2
            continue
        raw = re.match(r'b?r(#*)"', text[i:])
        if raw and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            end = '"' + raw.group(1)
            j = text.find(end, i + raw.end())
            j = n if j < 0 else j + len(end)
            for ch in text[i:j]:
                if ch == "\n":
                    out.lines.append(cur)
                    cur = Line()
            cur.code += '""'
            i = j
            continue
        if c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                if text[j] == "\\":
                    j += 1
                elif text[j] == "\n":
                    out.lines.append(cur)
                    cur = Line()
                j += 1
            cur.code += '""'
            i = j + 1
            continue
        if c == "'":
            m = CHAR_LITERAL.match(text, i)
            if m:
                cur.code += "' '"
                i = m.end()
                continue
        cur.code += c
        i += 1
    out.lines.append(cur)

    # The `unsafe` keywords, with brace depth to know when a fn sits in an `unsafe impl`.
    depth = 0
    impl_depths: list[int] = []
    pending_impl = False
    for number, line in enumerate(out.lines, 1):
        code = line.code
        pos = 0
        while pos < len(code):
            ch = code[pos]
            if ch == "{":
                depth += 1
                if pending_impl:
                    impl_depths.append(depth)
                    pending_impl = False
                pos += 1
                continue
            if ch == "}":
                if impl_depths and impl_depths[-1] == depth:
                    impl_depths.pop()
                depth -= 1
                pos += 1
                continue
            if ch == ";" and pending_impl:
                pending_impl = False
            m = WORD.match(code, pos)
            if not m:
                pos += 1
                continue
            pos = m.end()
            if m.group() != "unsafe" or (m.start() > 0 and code[m.start() - 1] in "._"):
                continue
            rest = code[pos:].lstrip() or next_code(out.lines, number)
            if rest.startswith("{"):
                kind = "block"
            elif rest.startswith("("):
                kind = "attribute"
            elif rest.startswith("impl"):
                kind = "impl"
                pending_impl = True
            elif rest.startswith("trait"):
                kind = "trait"
            elif rest.startswith("fn"):
                kind = "fnptr" if re.match(r"fn\s*\(", rest) else "fn"
            elif rest.startswith("extern"):
                after = re.sub(r'^extern\s*(""\s*)?', "", rest)
                if re.match(r"fn\s*\(", after):
                    kind = "fnptr"
                elif after.startswith("fn"):
                    kind = "fn"
                else:
                    kind = "extern"
                    pending_impl = True
            else:
                kind = "block"
            if kind == "fnptr":
                continue  # a function pointer type: no unsafe operation, nothing to document
            out.sites.append(Site(number, kind, bool(impl_depths)))
    return out


def next_code(lines: list[Line], number: int) -> str:
    """The first non-blank code after line `number` (1-based)."""
    for line in lines[number:]:
        if line.code.strip():
            return line.code.strip()
    return ""


def comment_above(lines: list[Line], index: int) -> str:
    """The comments right above line `index` (0-based): comment-only and attribute lines."""
    texts = []
    j = index - 1
    while j >= 0:
        code = lines[j].code.strip()
        if code and not code.startswith("#["):
            break
        if not code and not lines[j].comment:
            break  # a blank line ends the block
        texts.append(lines[j].comment)
        j -= 1
    return "\n".join(texts)


def documented(lines: list[Line], site: Site) -> bool:
    index = site.line - 1
    marker = "SAFETY:"
    texts = [lines[index].comment, comment_above(lines, index)]
    j = index
    # The comment may sit above the start of the expression the unsafe block is part of.
    while j > 0 and lines[j - 1].code.rstrip().endswith(CONTINUES) and index - j < 3:
        j -= 1
        texts.append(lines[j].comment)
        texts.append(comment_above(lines, j))
    text = "\n".join(texts)
    if site.kind in ("fn", "trait"):
        return "# Safety" in text or marker in text
    return marker in text


def tracked_rust_files() -> list[Path]:
    try:
        listed = subprocess.run(
            ["git", "ls-files", "--", "*.rs"], cwd=ROOT, check=True, capture_output=True, text=True
        ).stdout.split()
        return sorted(ROOT / p for p in listed)
    except (OSError, subprocess.CalledProcessError):
        return sorted(p for p in ROOT.rglob("*.rs") if "target" not in p.parts)


def library_crates(root: Path) -> list[Path]:
    """The workspace's library crates: the root crate, each `rtci-*` crate, the stream driver."""
    dirs = [root] + sorted(p for p in root.glob("rtci-*") if (p / "Cargo.toml").is_file())
    dirs.append(root / "examples" / "stream-driver")
    return [d for d in dirs if (d / "src" / "lib.rs").is_file()]


def crate_of(path: Path, root: Path) -> str:
    """The directory of the package that owns `path`, relative to `root` (`.` for the root)."""
    d = path.parent
    while d != root and d != d.parent:
        if (d / "Cargo.toml").is_file():
            return d.relative_to(root).as_posix()
        d = d.parent
    return "."


def check(root: Path, files: list[Path]) -> tuple[dict[str, dict[str, int]], list[str]]:
    """Per-crate counts ({crate: {"src": n, "other": n}}) and the problems found."""
    counts: dict[str, dict[str, int]] = {}
    problems: list[str] = []
    for path in files:
        rel = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if "unsafe" not in text:
            continue
        result = scan(text)
        if not result.sites:
            continue
        crate = crate_of(path, root)
        crate_dir = root if crate == "." else root / crate
        part = "src" if path.is_relative_to(crate_dir / "src") else "other"
        counts.setdefault(crate, {"src": 0, "other": 0})[part] += len(result.sites)
        for site in result.sites:
            if site.kind == "fn" and site.in_unsafe_impl:
                continue
            if not documented(result.lines, site):
                what = {
                    "block": "an unsafe block without a `// SAFETY:` comment",
                    "impl": "an `unsafe impl` without a `// SAFETY:` comment",
                    "extern": "an `unsafe extern` block without a `// SAFETY:` comment",
                    "attribute": "an `#[unsafe(...)]` attribute without a `// SAFETY:` comment",
                    "fn": "an `unsafe fn` without a `# Safety` doc section",
                    "trait": "an `unsafe trait` without a `# Safety` doc section",
                }[site.kind]
                problems.append(f"{rel}:{site.line}: {what}")
    for crate_dir in library_crates(root):
        crate = "." if crate_dir == root else crate_dir.relative_to(root).as_posix()
        lib = crate_dir / "src" / "lib.rs"
        lib_text = "\n".join(line.code for line in scan(lib.read_text(encoding="utf-8")).lines)
        attrs = re.sub(r"\s+", "", lib_text)
        has_unsafe = counts.get(crate, {}).get("src", 0) > 0
        librel = lib.relative_to(root).as_posix()
        if not has_unsafe and re.sub(r"\s+", "", FORBID) not in attrs:
            problems.append(f"{librel}: the crate has no unsafe code but does not {FORBID}")
        if has_unsafe and re.sub(r"\s+", "", DENY_OP) not in attrs:
            problems.append(f"{librel}: the crate has unsafe code but does not {DENY_OP}")
    return counts, problems


def table(root: Path, counts: dict[str, dict[str, int]]) -> str:
    rows = [
        "| Crate | `unsafe` in the library | in tests, benches, examples | Library lint |",
        "|---|---:|---:|---|",
    ]
    libs = {("." if d == root else d.relative_to(root).as_posix()) for d in library_crates(root)}
    total_src = total_other = 0
    for crate in sorted(set(counts) | libs, key=lambda c: (c != ".", c)):
        c = dict(counts.get(crate, {"src": 0, "other": 0}))
        if crate in libs:
            lint = "`deny(unsafe_op_in_unsafe_fn)`" if c["src"] else "`forbid(unsafe_code)`"
        else:
            # A benchmark or test helper package: none of it is in a published library.
            lint = "not a library"
            c = {"src": 0, "other": c["src"] + c["other"]}
        name = "`rtci` (root)" if crate == "." else f"`{crate}`"
        if crate == "examples/stream-driver":
            name = "`rtci-stream-driver` (examples/stream-driver)"
        rows.append(f"| {name} | {c['src']} | {c['other']} | {lint} |")
        total_src += c["src"]
        total_other += c["other"]
    rows.append(f"| **Total** | **{total_src}** | **{total_other}** | |")
    return "\n".join(rows)


def doc_with_table(doc: str, new_table: str) -> str | None:
    start, end = doc.find(TABLE_START), doc.find(TABLE_END)
    if start < 0 or end < start:
        return None
    return doc[: start + len(TABLE_START)] + "\n" + new_table + "\n" + doc[end:]


def main(argv: list[str]) -> int:
    mode = argv[1] if len(argv) > 1 else "--check"
    if mode not in ("--check", "--inventory", "--write"):
        print(__doc__)
        return 2
    counts, problems = check(ROOT, tracked_rust_files())
    new_table = table(ROOT, counts)
    if mode == "--inventory":
        print(new_table)
        return 0
    doc = DOC.read_text(encoding="utf-8") if DOC.is_file() else ""
    updated = doc_with_table(doc, new_table)
    if updated is None:
        problems.append(f"{DOC.relative_to(ROOT)}: no {TABLE_START} ... {TABLE_END} block")
    elif mode == "--write":
        DOC.write_text(updated, encoding="utf-8")
    elif updated != doc:
        problems.append(
            f"{DOC.relative_to(ROOT)}: the unsafe inventory is stale "
            "(python3 scripts/check-unsafe.py --write)"
        )
    if problems:
        print("Unsafe check failed:\n")
        for p in problems:
            print(f"  {p}")
        return 1
    total = sum(c["src"] + c["other"] for c in counts.values())
    print(f"Unsafe: {total} sites, each documented; unsafe-free library crates forbid unsafe code.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
