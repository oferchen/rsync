"""Unit tests for the two-owner unsafe-code gate.

The lexer tests pin what is NOT code: comments, strings, raw strings and char
literals never count, while lifetimes survive so the code after them is still
scanned.  The scan tests pin what counts and where: every `unsafe` keyword
use, `unsafe_code` relaxed by allow/expect/warn but not deny/forbid, owners
exempt, and per-target scope keys.  The gate tests pin the baseline contract -
exact counts, a rise or an unlisted scope as loud as a stale row - plus one
behavioural non-vacuity check: planting an unsafe block in a clean crate reds
the gate, and removing it greens it again.
"""

from __future__ import annotations

import io
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

from tools.ci.unsafe_owner_sites import (
    parse_baseline,
    run_gate,
    scan,
    scan_source,
    strip_non_code,
    tally,
)


def kinds(src: str) -> list[str]:
    return [s.kind for s in scan_source(strip_non_code(src), "demo", "x.rs")]


class LexerTests(unittest.TestCase):
    def test_comments_and_doc_comments_do_not_count(self) -> None:
        src = "// unsafe { a }\n/// unsafe fn\n/* outer /* unsafe */ unsafe */\nfn f() {}\n"
        self.assertEqual(kinds(src), [])

    def test_string_and_raw_string_literals_do_not_count(self) -> None:
        src = 'let a = "unsafe { }";\nlet b = r#"say "unsafe" here"#;\nlet c = b"unsafe";\n'
        self.assertEqual(kinds(src), [])

    def test_a_quote_inside_a_char_literal_does_not_open_a_string(self) -> None:
        self.assertEqual(kinds("let q = '\"';\nunsafe { f() }\n"), ["block"])

    def test_a_lifetime_does_not_swallow_the_code_after_it(self) -> None:
        self.assertEqual(kinds("fn f<'a>(x: &'a u8) { unsafe { g(x) } }\n"), ["block"])

    def test_line_numbers_survive_blanked_multiline_comments(self) -> None:
        src = "/*\n\n*/\nunsafe { f() }\n"
        sites = scan_source(strip_non_code(src), "demo", "x.rs")
        self.assertEqual([s.line for s in sites], [4])


class SiteKindTests(unittest.TestCase):
    def test_every_unsafe_keyword_form_is_counted(self) -> None:
        src = (
            "unsafe fn a() {}\n"
            "unsafe impl Send for T {}\n"
            "unsafe trait U {}\n"
            'unsafe extern "C" { fn b(); }\n'
            "#[unsafe(no_mangle)] static S: u8 = 0;\n"
            "fn c() { unsafe { a() } }\n"
        )
        self.assertEqual(kinds(src), ["fn", "impl", "trait", "extern", "attribute", "block"])

    def test_relaxing_unsafe_code_counts_but_tightening_does_not(self) -> None:
        src = (
            "#[allow(unsafe_code)] fn a() {}\n"
            "#[expect(dead_code, unsafe_code)] fn b() {}\n"
            "#![cfg_attr(test, warn(unsafe_code))]\n"
            "#![deny(unsafe_code)]\n"
            "#![forbid(unsafe_code)]\n"
        )
        self.assertEqual(kinds(src), ["lint:allow", "lint:expect", "lint:warn"])

    def test_identifiers_containing_unsafe_are_not_the_keyword(self) -> None:
        self.assertEqual(kinds("let unsafe_link = is_unsafe(x);\n"), [])


class Fixture(unittest.TestCase):
    def setUp(self) -> None:
        self._tempdir = tempfile.TemporaryDirectory()
        self.root = Path(self._tempdir.name)
        self.baseline = self.root / "baseline.tsv"
        self.baseline.write_text("", encoding="utf-8")

    def tearDown(self) -> None:
        self._tempdir.cleanup()

    def crate(self, name: str) -> Path:
        path = self.root / "crates" / name
        path.mkdir(parents=True, exist_ok=True)
        (path / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n', encoding="utf-8")
        return path

    def source(self, crate: str, rel: str, text: str) -> Path:
        path = self.crate(crate) / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def rows(self, *rows: str) -> None:
        self.baseline.write_text("".join(f"{r}\n" for r in rows), encoding="utf-8")

    def gate(self) -> tuple[int, str]:
        err = io.StringIO()
        with redirect_stdout(io.StringIO()), redirect_stderr(err):
            code = run_gate(self.root, self.baseline)
        return code, err.getvalue()


class ScopeTests(Fixture):
    def test_the_two_owner_crates_are_exempt_in_every_target(self) -> None:
        self.source("platform", "src/lib.rs", "unsafe fn a() {}\n")
        self.source("fast_io", "tests/t.rs", "fn t() { unsafe { a() } }\n")
        self.assertEqual(scan(self.root), [])

    def test_each_top_level_directory_is_its_own_scope(self) -> None:
        self.source("demo", "src/lib.rs", "unsafe fn a() {}\n")
        self.source("demo", "tests/t.rs", "fn t() { unsafe { a() } }\n")
        self.source("demo", "benches/b.rs", "#[allow(unsafe_code)] fn b() {}\n")
        self.source("demo", "build.rs", "unsafe fn c() {}\n")
        self.assertEqual(
            tally(scan(self.root)),
            {"demo": (1, 0), "demo (tests)": (1, 0), "demo (benches)": (0, 1), "demo (build)": (1, 0)},
        )

    def test_a_file_under_target_is_not_scanned(self) -> None:
        self.source("demo", "target/debug/build/out.rs", "unsafe fn a() {}\n")
        self.assertEqual(scan(self.root), [])


class BaselineParseTests(Fixture):
    def test_a_row_needs_four_fields_and_a_reason(self) -> None:
        self.rows("demo\t1\t0", "other\t1\t0\t ")
        _, errors = parse_baseline(self.baseline)
        self.assertEqual(len(errors), 2)
        self.assertIn("expected 4", errors[0])
        self.assertIn("empty reason", errors[1])

    def test_an_owner_crate_row_is_rejected(self) -> None:
        self.rows("platform (tests)\t1\t0\tno")
        _, errors = parse_baseline(self.baseline)
        self.assertIn("owner crate", errors[0])

    def test_zero_negative_duplicate_and_non_integer_rows_are_rejected(self) -> None:
        self.rows("a\t0\t0\tr", "b\t-1\t2\tr", "c\tx\t1\tr", "d\t1\t0\tr", "d\t1\t0\tr")
        _, errors = parse_baseline(self.baseline)
        self.assertEqual(len(errors), 4)
        self.assertIn("duplicate entry for d", errors[3])


class GateTests(Fixture):
    def test_unsafe_with_no_row_fails(self) -> None:
        self.source("demo", "src/lib.rs", "unsafe fn a() {}\n")
        code, err = self.gate()
        self.assertEqual(code, 1)
        self.assertIn("demo: 1 unsafe use(s)", err)

    def test_a_count_above_the_row_fails(self) -> None:
        self.source("demo", "src/lib.rs", "#[allow(unsafe_code)] unsafe fn a() {}\n")
        self.rows("demo\t1\t0\tlegacy")
        code, err = self.gate()
        self.assertEqual(code, 1)
        self.assertIn("exceeds the baseline", err)

    def test_a_count_below_the_row_fails_as_stale(self) -> None:
        self.source("demo", "src/lib.rs", "unsafe fn a() {}\n")
        self.rows("demo\t2\t0\tlegacy", "gone\t1\t0\tlegacy")
        code, err = self.gate()
        self.assertEqual(code, 1)
        self.assertIn("stale baseline row: demo is now 1 unsafe", err)
        self.assertIn("stale baseline row: gone is now 0 unsafe", err)

    def test_exact_counts_pass(self) -> None:
        self.source("demo", "src/lib.rs", "#[allow(unsafe_code)] unsafe fn a() {}\n")
        self.rows("demo\t1\t1\tlegacy")
        self.assertEqual(self.gate(), (0, ""))

    def test_planting_unsafe_in_a_clean_crate_reds_the_gate_and_removing_it_greens_it(self) -> None:
        lib = self.source("demo", "src/lib.rs", "pub fn f() {}\n")
        self.assertEqual(self.gate()[0], 0)
        lib.write_text("pub fn f() { unsafe { g() } }\n", encoding="utf-8")
        self.assertEqual(self.gate()[0], 1)
        lib.write_text("pub fn f() {}\n", encoding="utf-8")
        self.assertEqual(self.gate()[0], 0)


if __name__ == "__main__":
    unittest.main()
