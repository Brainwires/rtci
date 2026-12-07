#!/usr/bin/env python3
"""Unit tests for scripts/check-unsafe.py: where a `SAFETY:` comment may sit, what does not
count as unsafe (comments, strings, function pointer types), the `unsafe impl` exemption for
trait methods, and the crate-level forbid / deny rule.

    python3 scripts/test_check_unsafe.py
"""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_unsafe", HERE / "check-unsafe.py")
cu = importlib.util.module_from_spec(spec)
sys.modules["check_unsafe"] = cu
spec.loader.exec_module(cu)


def problems(source: str, lib: str | None = None) -> list[str]:
    """The problems of a one-crate workspace whose `src/lib.rs` is `lib` and `src/a.rs` is
    `source` (the root crate)."""
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        (root / "src").mkdir()
        (root / "Cargo.toml").write_text('[package]\nname = "x"\n')
        (root / "src" / "a.rs").write_text(source)
        (root / "src" / "lib.rs").write_text(
            lib if lib is not None else "#![deny(unsafe_op_in_unsafe_fn)]\nmod a;\n"
        )
        files = [root / "src" / "a.rs", root / "src" / "lib.rs"]
        return cu.check(root, files)[1]


class Comments(unittest.TestCase):
    def test_block_without_comment_fails(self):
        self.assertEqual(len(problems("fn f() { unsafe { g() } }\n")), 1)

    def test_comment_above(self):
        self.assertEqual(problems("// SAFETY: g has no precondition.\nunsafe { g() };\n"), [])

    def test_comment_on_the_same_line(self):
        self.assertEqual(problems("unsafe { g() }; // SAFETY: none.\n"), [])

    def test_comment_above_attributes(self):
        self.assertEqual(problems("// SAFETY: fine.\n#[allow(x)]\nunsafe { g() };\n"), [])

    def test_blank_line_breaks_the_block(self):
        self.assertEqual(len(problems("// SAFETY: fine.\n\nunsafe { g() };\n")), 1)

    def test_comment_above_the_statement(self):
        src = "// SAFETY: fine.\nlet x =\n    unsafe { g() };\n"
        self.assertEqual(problems(src), [])

    def test_unrelated_comment_does_not_count(self):
        self.assertEqual(len(problems("// Calls g.\nunsafe { g() };\n")), 1)


class WhatCounts(unittest.TestCase):
    def test_comments_and_strings_do_not_count(self):
        src = '// unsafe { x }\n/* unsafe { y } */\nconst S: &str = "unsafe { z }";\n'
        src += 'const R: &str = r#"unsafe {"#;\n'
        lib = "#![forbid(unsafe_code)]\nmod a;\n"
        self.assertEqual(problems(src, lib), [])

    def test_function_pointer_types_do_not_count(self):
        src = 'struct Api { f: unsafe extern "C" fn(i32) -> i32, g: unsafe fn() }\n'
        self.assertEqual(problems(src, "#![forbid(unsafe_code)]\nmod a;\n"), [])

    def test_char_literals_and_lifetimes(self):
        src = "fn f<'a>(x: &'a u8) -> char { let _ = '\"'; '{' }\nunsafe { g() };\n"
        self.assertEqual(len(problems(src)), 1)

    def test_unsafe_fn_needs_a_safety_section(self):
        self.assertEqual(len(problems("unsafe fn f() {}\n")), 1)
        self.assertEqual(problems("/// Does f.\n///\n/// # Safety\n///\n/// None.\nunsafe fn f() {}\n"), [])

    def test_methods_of_an_unsafe_impl_are_exempt(self):
        src = (
            "// SAFETY: forwards to System.\n"
            "unsafe impl GlobalAlloc for A {\n"
            "    unsafe fn alloc(&self, l: Layout) -> *mut u8 {\n"
            "        // SAFETY: the caller's layout.\n"
            "        unsafe { System.alloc(l) }\n"
            "    }\n"
            "}\n"
            "unsafe fn after() {}\n"
        )
        found = problems(src)
        self.assertEqual(len(found), 1)
        self.assertIn(":8:", found[0])

    def test_extern_blocks_and_attributes(self):
        src = 'unsafe extern "C" {\n    fn free(p: *mut u8);\n}\n#[unsafe(no_mangle)]\npub extern "C" fn f() {}\n'
        self.assertEqual(len(problems(src)), 2)
        src = (
            '// SAFETY: libc free.\nunsafe extern "C" {\n    fn free(p: *mut u8);\n}\n'
            '// SAFETY: unique name.\n#[unsafe(no_mangle)]\npub extern "C" fn f() {}\n'
        )
        self.assertEqual(problems(src), [])


class CrateLints(unittest.TestCase):
    def test_unsafe_free_crate_must_forbid(self):
        found = problems("fn f() {}\n", "mod a;\n")
        self.assertEqual(len(found), 1)
        self.assertIn("forbid(unsafe_code)", found[0])
        self.assertEqual(problems("fn f() {}\n", "#![forbid(unsafe_code)]\nmod a;\n"), [])

    def test_crate_with_unsafe_must_deny_unsafe_op_in_unsafe_fn(self):
        found = problems("// SAFETY: none.\nunsafe { g() };\n", "mod a;\n")
        self.assertEqual(len(found), 1)
        self.assertIn("unsafe_op_in_unsafe_fn", found[0])

    def test_inventory_table(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / "src").mkdir()
            (root / "Cargo.toml").write_text('[package]\nname = "x"\n')
            (root / "src" / "lib.rs").write_text("#![forbid(unsafe_code)]\n")
            counts, found = cu.check(root, [root / "src" / "lib.rs"])
            self.assertEqual(found, [])
            table = cu.table(root, counts)
            self.assertIn("| `rtci` (root) | 0 | 0 | `forbid(unsafe_code)` |", table)
            doc = f"x\n{cu.TABLE_START}\nold\n{cu.TABLE_END}\ny\n"
            self.assertIn(table, cu.doc_with_table(doc, table))


if __name__ == "__main__":
    unittest.main()
