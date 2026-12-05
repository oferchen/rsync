"""Tests for tools/tests/upstream_tree.py and the CI step that feeds it.

Tests that read a real upstream rsync tree used to skip when it was absent,
and the `tools unit tests` job never extracted one, so they reported a pass
on every run without reading anything. These tests pin both halves of the
fix: the job extracts the tree the helper names, and a missing tree fails
under CI instead of skipping.
"""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import yaml

from tools.tests import upstream_tree

CI_YML = Path(__file__).resolve().parents[2] / ".github" / "workflows" / "ci.yml"
FETCH = "./.github/actions/fetch-upstream-rsync"
RUN_TOOLS_TESTS = "bash tools/ci/run_tools_tests.sh"


class _Probe(unittest.TestCase):
    def runTest(self) -> None:
        pass


class RequireTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "rsync-x" / "testsuite"

    def outcome(self, ci: bool) -> str:
        # A SkipTest escaping into this test would mark it skipped, not
        # failed, so every outcome is turned into a value first.
        env = {k: v for k, v in os.environ.items() if k != "CI"}
        if ci:
            env["CI"] = "true"
        with mock.patch.dict(os.environ, env, clear=True):
            try:
                upstream_tree.require(_Probe(), self.path)
            except unittest.SkipTest:
                return "skip"
            except AssertionError as err:
                return f"fail: {err}"
        return "run"

    def test_a_missing_tree_fails_under_ci(self) -> None:
        self.assertRegex(self.outcome(ci=True), r"^fail: .*must extract upstream rsync")

    def test_a_missing_tree_skips_outside_ci(self) -> None:
        self.assertEqual(self.outcome(ci=False), "skip")

    def test_a_present_tree_runs_in_and_out_of_ci(self) -> None:
        self.path.mkdir(parents=True)
        self.assertEqual((self.outcome(ci=True), self.outcome(ci=False)), ("run", "run"))


class ToolsTestsJobTest(unittest.TestCase):
    def test_the_job_extracts_the_helpers_tree_before_the_tests_run(self) -> None:
        steps = yaml.safe_load(CI_YML.read_text())["jobs"]["tools-tests"]["steps"]
        fetch = [i for i, s in enumerate(steps) if s.get("uses") == FETCH]
        run = [i for i, s in enumerate(steps) if s.get("run", "").strip() == RUN_TOOLS_TESTS]
        self.assertEqual(len(fetch), 1, "tools-tests must fetch upstream rsync once")
        self.assertEqual(len(run), 1)
        self.assertLess(fetch[0], run[0], "the tree must exist before the tests run")
        inputs = steps[fetch[0]].get("with", {})
        self.assertEqual(str(inputs.get("version")), upstream_tree.VERSION)
        self.assertEqual(inputs.get("extract-dir"), upstream_tree.EXTRACT_DIR)


if __name__ == "__main__":
    unittest.main()
