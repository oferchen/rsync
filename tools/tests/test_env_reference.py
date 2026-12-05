"""Unit tests for the env-reference gate.

The gate exists because docs/oc-extension-env-reference.md drifted in both
directions: knobs the code read with no row, and rows for knobs nothing read.
Each direction must be able to fail, and each reason a source line is NOT a
read (test code, a comment, a build script, reference prose) is pinned with its
control, so a rule that excludes too much cannot pass by accident.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from tools.ci.env_reference import REFERENCE, problems

READ = 'fn f() { std::env::var("OC_RSYNC_DEMO").ok(); }\n'


class EnvReferenceFixture(unittest.TestCase):
    def setUp(self) -> None:
        self._tempdir = tempfile.TemporaryDirectory()
        self.repo = Path(self._tempdir.name)
        self.document()

    def tearDown(self) -> None:
        self._tempdir.cleanup()

    def write(self, relative: str, text: str) -> None:
        path = self.repo / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def document(self, *names: str, prose: str = "") -> None:
        body = "".join(f"### {name}\n\nWhat it does.\n\n" for name in names)
        self.write(str(REFERENCE), f"# Reference\n\n{body}{prose}")

    def names_in(self, found: list[str]) -> str:
        return "\n".join(found)


class BothDirectionsTests(EnvReferenceFixture):
    def test_a_documented_read_passes(self) -> None:
        self.write("crates/demo/src/lib.rs", READ)
        self.document("OC_RSYNC_DEMO")
        self.assertEqual([], problems(self.repo))

    def test_an_undocumented_read_fails(self) -> None:
        self.write("crates/demo/src/lib.rs", READ)
        found = problems(self.repo)
        self.assertEqual(1, len(found))
        self.assertIn("OC_RSYNC_DEMO is read at crates/demo/src/lib.rs:1", found[0])

    def test_a_documented_name_nothing_reads_fails(self) -> None:
        self.document("OC_RSYNC_DEMO")
        found = problems(self.repo)
        self.assertEqual(1, len(found))
        self.assertIn("documents OC_RSYNC_DEMO, but no production source reads it",
                      found[0])

    def test_a_name_without_the_rsync_prefix_is_checked_too(self) -> None:
        """The reference documents OC_CONSECUTIVE_MATCH and similar names."""
        self.write("crates/demo/src/lib.rs", 'const E: &str = "OC_DEMO_MATCH";\n')
        self.assertIn("OC_DEMO_MATCH", self.names_in(problems(self.repo)))

    def test_the_top_level_src_directory_is_scanned(self) -> None:
        self.write("src/main.rs", READ)
        self.assertIn("OC_RSYNC_DEMO", self.names_in(problems(self.repo)))


class NotAReadTests(EnvReferenceFixture):
    """Each case leaves a documented name unread, so the row is flagged."""

    def assert_not_a_read(self) -> None:
        self.document("OC_RSYNC_DEMO")
        found = problems(self.repo)
        self.assertEqual(1, len(found), found)
        self.assertIn("no production source reads it", found[0])

    def test_a_read_in_a_test_module_is_not_a_read(self) -> None:
        self.write("crates/demo/src/lib.rs",
                   "#[cfg(test)]\nmod tests {\n    " + READ + "}\n")
        self.assert_not_a_read()

    def test_a_read_in_a_file_behind_a_gated_mod_is_not_a_read(self) -> None:
        self.write("crates/demo/src/lib.rs", "#[cfg(all(test, unix))]\nmod oracle;\n")
        self.write("crates/demo/src/oracle.rs", READ)
        self.assert_not_a_read()

    def test_a_doc_comment_naming_the_variable_is_not_a_read(self) -> None:
        self.write("crates/demo/src/lib.rs", '//! Set `"OC_RSYNC_DEMO"` to tune.\n')
        self.assert_not_a_read()

    def test_a_build_script_read_is_out_of_scope(self) -> None:
        self.write("crates/demo/Cargo.toml", "")
        self.write("crates/demo/build.rs", READ)
        self.assert_not_a_read()

    def test_a_module_named_build_rs_is_production(self) -> None:
        """Only a `build.rs` beside `Cargo.toml` is a build script."""
        self.write("crates/demo/Cargo.toml", "")
        self.write("crates/demo/src/build.rs", READ)
        self.assertIn("OC_RSYNC_DEMO", self.names_in(problems(self.repo)))

    def test_an_integration_test_read_is_out_of_scope(self) -> None:
        self.write("crates/demo/tests/it.rs", READ)
        self.write("crates/demo/src/tests/helper.rs", READ)
        self.assert_not_a_read()

    def test_a_read_after_a_gated_mod_declaration_still_counts(self) -> None:
        """The control for the two gate cases above."""
        self.write("crates/demo/src/lib.rs", "#[cfg(test)]\nmod tests;\n" + READ)
        self.document("OC_RSYNC_DEMO")
        self.assertEqual([], problems(self.repo))


class DocumentedTests(EnvReferenceFixture):
    def test_a_name_in_reference_prose_is_not_documented(self) -> None:
        """The legacy section names retired variables in prose, not headings."""
        self.write("crates/demo/src/lib.rs", READ)
        self.document(prose="`OC_RSYNC_DEMO` is no longer consulted.\n")
        self.assertIn("has no '### OC_RSYNC_DEMO' heading",
                      self.names_in(problems(self.repo)))


if __name__ == "__main__":
    unittest.main()
