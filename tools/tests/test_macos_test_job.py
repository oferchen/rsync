"""Pins what the required macOS job in ci.yml runs.

test-support's ForkedServer forks every test daemon, and on macOS a child
forked from a thread that has already blocked in its parker traps in
libdispatch (#8999). Its regression tests only discriminate on macOS, so
dropping test-support from this job's crate list would leave them running
nowhere that can fail. A test process killed by a signal prints no panic, so
the job keeps the crash reports that name the faulting frame.
"""

from __future__ import annotations

import unittest
from pathlib import Path

import yaml

CI = Path(__file__).resolve().parents[2] / ".github" / "workflows" / "ci.yml"


def macos_steps() -> list[dict]:
    return yaml.safe_load(CI.read_text(encoding="utf-8"))["jobs"]["macos-test"]["steps"]


def step(name: str) -> dict:
    matches = [s for s in macos_steps() if s.get("name") == name]
    if len(matches) != 1:
        raise AssertionError(f"expected one macos-test step named {name!r}, found {len(matches)}")
    return matches[0]


class MacosTestJobTests(unittest.TestCase):
    def test_the_test_step_runs_test_support(self) -> None:
        run = step("Test")["run"]
        nextest = [line for line in run.splitlines() if "cargo nextest run" in line]
        self.assertEqual(len(nextest), 1, run)
        self.assertIn(" -p test-support ", f"{nextest[0]} ")

    def test_a_failed_run_keeps_its_crash_reports(self) -> None:
        names = [s.get("name") for s in macos_steps()]
        upload = step("Upload macOS crash reports")
        self.assertGreater(names.index(upload["name"]), names.index("Test"))
        self.assertTrue(upload["if"].startswith("failure() && "), upload["if"])
        self.assertIn("~/Library/Logs/DiagnosticReports/*.ips", upload["with"]["path"])


if __name__ == "__main__":
    unittest.main()
