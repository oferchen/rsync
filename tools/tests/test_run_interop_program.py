"""Tests for the program that tools/ci/run_interop.sh takes.

The harness uses an oc-rsync that is already in target/dist without building it
again. A local run could test the program of an older commit and report its
results for the current one.
"""
from __future__ import annotations

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "tools" / "ci" / "run_interop.sh"


def _function_source(name: str) -> str:
    match = re.search(rf"^{name}\(\) \{{\n.*?^\}}\n", SCRIPT.read_text(), re.M | re.S)
    if match is None:
        raise AssertionError(f"{name} not found in {SCRIPT}")
    return match.group(0)


class ProgramRevisionTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self._git("init", "-q")
        self.old, self.new = (self._commit(name) for name in ("old", "new"))

    def _git(self, *args: str) -> str:
        env = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull}
        return subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
            cwd=self.repo, env=env, capture_output=True, text=True, check=True).stdout.strip()

    def _commit(self, name: str) -> str:
        self._git("commit", "-q", "--allow-empty", "-m", name)
        return self._git("rev-parse", "--short", "HEAD")

    def _check(self, version: str, root: Path | None = None,
               given: bool = False) -> subprocess.CompletedProcess:
        program = self.root / "oc-rsync"
        program.write_text(f"#!/bin/sh\necho '{version}'\necho 'more lines'\n")
        program.chmod(0o755)
        env = {k: v for k, v in os.environ.items() if k != "OC_RSYNC_BIN"}
        if given:
            env["OC_RSYNC_BIN"] = str(program)
        body = _function_source("check_program_revision")
        return subprocess.run(
            ["bash", "-c", f'set -euo pipefail\n{body}\nworkspace_root=$1\n'
             'check_program_revision "$2"', "_", str(root or self.repo), str(program)],
            env=env, capture_output=True, text=True, check=False)

    def _banner(self, revision: str) -> str:
        return f"oc-rsync v0.6.4 (revision #{revision}) protocol version 33"

    def test_the_program_of_the_checkout_is_named_and_taken(self) -> None:
        result = self._check(self._banner(self.new))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{self.root / 'oc-rsync'} (revision {self.new})", result.stdout)

    def test_a_program_of_an_older_commit_is_refused(self) -> None:
        result = self._check(self._banner(self.old))
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"was built from {self.old}", result.stderr)

    def test_a_program_without_a_known_revision_is_refused(self) -> None:
        for version in (self._banner("unknown"), "oc-rsync v0.6.4"):
            self.assertEqual(self._check(version).returncode, 1, version)

    def test_a_program_given_on_purpose_is_only_named(self) -> None:
        result = self._check(self._banner(self.old), given=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"revision {self.old}", result.stdout)

    def test_a_tree_without_git_cannot_be_compared_and_says_so(self) -> None:
        plain = self.root / "plain"
        plain.mkdir()
        result = self._check(self._banner(self.old), root=plain)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("no git checkout", result.stdout)

    def test_the_checked_program_is_the_one_the_scenarios_run(self) -> None:
        lines = SCRIPT.read_text().splitlines()
        check = lines.index('check_program_revision "$oc_program"')
        self.assertLess(lines.index("ensure_workspace_binaries"), check)
        self.assertLess(check, lines.index('oc_client="$oc_program"'))
        self.assertLess(check, lines.index('oc_binary="$oc_program"'))


if __name__ == "__main__":
    unittest.main()
