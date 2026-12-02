"""Tests for the tools/ci_diag scripts' pure logic (no network, no gh).

Each script exists to answer one question about CI quickly; the tests pin the
parsing that turns gh/git output into that answer: which log lines explain a
failure, how a check rollup is tallied, which paths conflict, and that a
watcher reports each failure once and stops when nothing is pending.
"""

from __future__ import annotations

import contextlib
import io
import unittest

from tools.ci_diag import branch_conflicts, failure_lines, pr_status, watch_checks


class FailureLinesTest(unittest.TestCase):
    def test_key_lines_are_kept_and_warnings_dropped(self):
        log = ["Compiling x", "warning: unused import", "error[E0425]: cannot find value", "done"]
        self.assertEqual(failure_lines.explain(log), ["error[E0425]: cannot find value"])

    def test_a_panic_brings_the_lines_after_it(self):
        log = ["thread 'main' panicked at src/lib.rs:3:5:", "left: 1", "right: 2"]
        out = failure_lines.explain(log)
        self.assertIn("--- after the first panic:", out)
        self.assertEqual(out[-2:], ["left: 1", "right: 2"])

    def test_cargo_deny_advisory_fields_are_kept(self):
        log = ["error[vulnerability]: bad crate", "  ID: RUSTSEC-2026-0001", "  Solution: upgrade"]
        self.assertEqual(len(failure_lines.explain(log)), 3)

    def test_without_a_key_line_the_lines_before_the_exit_are_shown(self):
        log = [f"line {i}" for i in range(30)] + ["Process completed with exit code 2."]
        out = failure_lines.explain(log)
        self.assertEqual(out[-1], "Process completed with exit code 2.")
        self.assertEqual(out[1], "line 18")

    def test_advisory_fields_outside_an_advisory_are_noise(self):
        log = ["Runner Image", "  Version: 20261111.635", "##[error]Process completed with exit code 1."]
        self.assertEqual(failure_lines.explain(log)[0], "--- no error line matched; the lines before the exit:")

    def test_a_step_script_echo_is_not_taken_for_an_error(self):
        log = [
            "##[group]Run rustup toolchain install",
            '  echo "::error::rustup did not install within 900s"',
            "##[endgroup]",
            "Golden file not found for version 3.5.2",
            "##[error]Process completed with exit code 1.",
        ]
        out = failure_lines.explain(log)
        self.assertEqual(out[0], "--- no error line matched; the lines before the exit:")
        self.assertIn("Golden file not found for version 3.5.2", out)
        self.assertFalse(any("rustup" in line for line in out))


class PrStatusTest(unittest.TestCase):
    def test_check_runs_and_status_contexts_are_tallied(self):
        rollup = [
            {"name": "fmt", "conclusion": "SUCCESS"},
            {"name": "tests", "conclusion": "FAILURE"},
            {"name": "macos", "conclusion": "", "status": "IN_PROGRESS"},
            {"context": "legacy", "state": "ERROR"},
            {"name": "skipped", "conclusion": "SKIPPED"},
        ]
        counts, failed = pr_status.tally(rollup)
        self.assertEqual((counts["pass"], counts["fail"], counts["pending"]), (2, 2, 1))
        self.assertEqual(failed, ["legacy", "tests"])


class BranchConflictsTest(unittest.TestCase):
    def test_merge_tree_output_yields_the_tree_and_unique_paths(self):
        out = "abc123\na.rs\na.rs\nb.rs\n\nAuto-merging a.rs\nCONFLICT (content): a.rs\n"
        result = branch_conflicts.parse_merge_tree(out)
        self.assertEqual(result, branch_conflicts.MergeResult("abc123", ("a.rs", "b.rs")))

    def test_a_clean_merge_has_no_conflicts(self):
        self.assertEqual(branch_conflicts.parse_merge_tree("abc123\n").conflicts, ())

    def test_only_the_marker_regions_are_returned(self):
        text = "keep\n<<<<<<< a\nx\n=======\ny\n>>>>>>> b\nkeep\n"
        self.assertEqual(branch_conflicts.conflict_hunks(text),
                         ["<<<<<<< a", "x", "=======", "y", ">>>>>>> b"])


class WatchChecksTest(unittest.TestCase):
    def run_watch(self, snapshots, timeout=100.0):
        clock = iter(range(1000))
        polls = iter(snapshots)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = watch_checks.watch([1], 1.0, timeout, poll=lambda _: next(polls),
                                    sleep=lambda _: None, clock=lambda: float(next(clock)))
        return rc, out.getvalue()

    def test_each_failure_is_printed_once_and_the_run_fails(self):
        rc, out = self.run_watch([
            {(1, "a"): "fail", (1, "b"): "pending"},
            {(1, "a"): "fail", (1, "b"): "pending"},
            {(1, "a"): "fail", (1, "b"): "pass"},
        ])
        self.assertEqual(rc, 1)
        self.assertEqual(out.count("FAIL a"), 1)

    def test_all_passing_exits_zero(self):
        self.assertEqual(self.run_watch([{(1, "a"): "pending"}, {(1, "a"): "pass"}])[0], 0)

    def test_the_wait_is_bounded(self):
        rc, out = self.run_watch([{(1, "a"): "pending"}] * 10, timeout=2.0)
        self.assertEqual(rc, 2)
        self.assertIn("timed out with 1 checks pending", out)


if __name__ == "__main__":
    unittest.main()
