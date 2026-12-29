"""Tests for tools/ci/pin_upstream_test_times.py and the harness step using it.

Upstream's link-dest-symlink-enotsup test writes the source and the basis one
after the other. When a second passes in between, rsync 3.5.2 itself copies the
file that the test expects to be hard-linked, which failed a required CI leg
once. These tests pin the fix: both sides get the same times, and the harness
sets them before the suite runs.
"""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path

from tools.ci import pin_upstream_test_times as pin

HARNESS = Path(__file__).resolve().parents[1] / "ci" / "run_upstream_testsuite.sh"

# The part of upstream's script that the step changes.
SCRIPT = """for d in (src, ldest):
    (d / 'reg').write_bytes(b'REGULAR-CONTENT')
    os.symlink('some-target', d / 'sym')

check()
"""


class PinTimesTest(unittest.TestCase):
    def test_both_sides_get_the_same_times(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            src, ldest = Path(root, "src"), Path(root, "ldest")
            src.mkdir()
            ldest.mkdir()
            names = {"os": os, "src": src, "ldest": ldest, "check": lambda: None}
            exec(pin.pin_times(SCRIPT), names)
            for name in ("reg", "sym"):
                times = {(d / name).lstat().st_mtime_ns for d in (src, ldest)}
                self.assertEqual(times, {10**18}, name)

    def test_the_rest_of_the_script_is_untouched(self) -> None:
        pinned = pin.pin_times(SCRIPT)
        self.assertEqual(pinned.replace(pin.SET_TIMES, ""), SCRIPT)

    def test_a_second_pass_changes_nothing(self) -> None:
        pinned = pin.pin_times(SCRIPT)
        self.assertEqual(pin.pin_times(pinned), pinned)

    def test_a_script_with_another_loop_is_an_error(self) -> None:
        # A rewritten test must fail the step, not keep its race with the step
        # reporting success.
        with self.assertRaises(ValueError):
            pin.pin_times("check()\n")


class HarnessTest(unittest.TestCase):
    def setUp(self) -> None:
        lines = HARNESS.read_text(encoding="utf-8").splitlines()
        self.code = [line for line in lines if not line.lstrip().startswith("#")]

    def test_the_harness_sets_the_times_of_the_link_dest_test(self) -> None:
        self.assertRegex(
            "\n".join(self.code),
            r"testsuite/link-dest-symlink-enotsup_test\.py\"\n"
            r"(?:.*\n){0,3}.*pin_upstream_test_times\.py\" \"\$test_file\"",
        )

    def test_the_step_runs_before_the_suite(self) -> None:
        mode = self.code.index("run_python_suite_mode() {")
        calls = [i for i, line in enumerate(self.code) if line.strip() == "pin_link_dest_times"]
        self.assertEqual(len(calls), 1)
        self.assertGreater(calls[0], mode)
        runner = next(i for i, line in enumerate(self.code) if i > mode and "runtests.py" in line)
        self.assertLess(calls[0], runner)


if __name__ == "__main__":
    unittest.main()
