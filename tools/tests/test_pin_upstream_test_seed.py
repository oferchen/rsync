"""Tests for tools/ci/pin_upstream_test_seed.py and the harness step using it.

Upstream's hashsearch-collision-skip test asserts exact matched and literal
byte counts from unseeded runs. About 1 seed in 17,800 makes rsync 3.5.2
itself send the file twice and report doubled counts, which failed a
required CI leg once. These tests pin the fix: every transfer of that test
runs with a fixed seed, and the harness applies it before the suite runs.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

from tools.ci import pin_upstream_test_seed as pin

HARNESS = Path(__file__).resolve().parents[1] / "ci" / "run_upstream_testsuite.sh"

SCRIPT = """from rsyncfns import (
    FROMDIR, run_rsync, test_fail,
)
proc1 = run_rsync('-a', '-I', '--no-whole-file', f'{src1}', f'{dst1}')
proc2 = run_rsync('-a', '-I', '--inplace',
                  f'{src2}', f'{dst2}')
"""


class PinSeedTest(unittest.TestCase):
    def test_every_transfer_gets_the_seed(self) -> None:
        pinned = pin.pin_seed(SCRIPT)
        calls = re.findall(r"run_rsync\(([^,]+),", pinned)
        self.assertEqual(calls, [pin.SEED_ARGUMENT, pin.SEED_ARGUMENT])

    def test_the_import_and_the_other_arguments_are_untouched(self) -> None:
        pinned = pin.pin_seed(SCRIPT)
        self.assertEqual(pinned.replace(f"{pin.SEED_ARGUMENT}, ", ""), SCRIPT)

    def test_a_second_pass_changes_nothing(self) -> None:
        pinned = pin.pin_seed(SCRIPT)
        self.assertEqual(pin.pin_seed(pinned), pinned)

    def test_a_script_with_no_transfer_is_an_error(self) -> None:
        # A renamed helper upstream must fail the step, not leave the test
        # unseeded with the step reporting success.
        with self.assertRaises(ValueError):
            pin.pin_seed("from rsyncfns import test_skipped\n")


class HarnessTest(unittest.TestCase):
    def setUp(self) -> None:
        lines = HARNESS.read_text(encoding="utf-8").splitlines()
        self.code = [line for line in lines if not line.lstrip().startswith("#")]

    def test_the_harness_seeds_the_collision_test(self) -> None:
        body = "\n".join(self.code)
        self.assertRegex(
            body,
            r"testsuite/hashsearch-collision-skip_test\.py\"\n"
            r"(?:.*\n){0,3}.*pin_upstream_test_seed\.py\" \"\$test_file\"",
        )

    def test_the_step_runs_before_the_suite(self) -> None:
        mode = self.code.index("run_python_suite_mode() {")
        calls = [i for i, line in enumerate(self.code) if line.strip() == "pin_hashsearch_seed"]
        self.assertEqual(len(calls), 1)
        self.assertGreater(calls[0], mode)
        runner = next(i for i, line in enumerate(self.code) if i > mode and "runtests.py" in line)
        self.assertLess(calls[0], runner)


if __name__ == "__main__":
    unittest.main()
