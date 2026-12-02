"""Tests for tools/bench/ab_compare.py and tools/oracle/wire_tap.py.

ab_compare must time the same transfer for both binaries, alternate which one
runs first, and parse strace tables; wire_tap must deliver every byte the
sender writes to both the receiver and the capture.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

from tools.bench import ab_compare
from tools.oracle import wire_tap

STRACE_TABLE = """\
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ----------------
 40.00    0.004000          10       400           write
 30.00    0.003000           5       600        12 openat
 30.00    0.003000           3      1000           read
------ ----------- ----------- --------- --------- ----------------
100.00    0.010000           5      2000        12 total
"""


class AbCompareTest(unittest.TestCase):
    def test_remote_modes_put_the_loopback_host_on_the_right_side(self):
        src, dest, rsh = Path("/s"), Path("/d"), Path("/w/rsh")
        local = ab_compare.transfer_argv("oc", "local", src, dest, rsh, ["-a"])
        push = ab_compare.transfer_argv("oc", "push", src, dest, rsh, ["-a"])
        pull = ab_compare.transfer_argv("oc", "pull", src, dest, rsh, ["-a"])
        self.assertEqual(local, ["oc", "-a", "/s/", "/d/"])
        self.assertEqual(push[-2:], ["/s/", "localhost:/d/"])
        self.assertEqual(pull[-2:], ["localhost:/s/", "/d/"])
        self.assertIn("--rsync-path=oc", push)

    def test_rounds_alternate_which_binary_runs_first(self):
        self.assertEqual([ab_compare.round_order(i) for i in range(3)], [(0, 1), (1, 0), (0, 1)])

    def test_stats_report_median_and_iqr(self):
        result = ab_compare.stats([1.0, 2.0, 3.0, 4.0, 100.0])
        self.assertEqual(result.median, 3.0)
        self.assertGreater(result.iqr, 0)
        with self.assertRaises(ValueError):
            ab_compare.stats([1.0])

    def test_strace_table_rows_with_and_without_errors_are_parsed(self):
        counts = ab_compare.parse_strace_counts(STRACE_TABLE)
        self.assertEqual(counts, {"write": 400, "openat": 600, "read": 1000, "total": 2000})

    def test_largest_differences_exclude_the_total_and_rank_by_size(self):
        diffs = ab_compare.largest_differences({"read": 10, "write": 5, "total": 15},
                                               {"read": 11, "write": 50, "total": 61}, 5)
        self.assertEqual(diffs, [("write", 5, 50), ("read", 10, 11)])


class WireTapTest(unittest.TestCase):
    def test_server_argv_places_the_role_seed_and_paths(self):
        self.assertEqual(wire_tap.server_argv("rsync", True, "7", ["-r"], "src/"),
                         ["rsync", "--server", "--sender", "--checksum-seed=7", "-r", ".", "src/"])
        self.assertNotIn("--sender", wire_tap.server_argv("rsync", False, "7", [], "dst/"))

    def test_both_directions_are_captured_and_delivered(self):
        sender = [sys.executable, "-c",
                  "import os, sys; os.write(1, b'hello'); os.close(1);"
                  " assert sys.stdin.buffer.read() == b'ack'"]
        receiver = [sys.executable, "-c",
                    "import sys; assert sys.stdin.buffer.read() == b'hello';"
                    " sys.stdout.buffer.write(b'ack'); sys.stderr.write('note')"]
        forward, backward, codes, errors = wire_tap.tap(sender, receiver)
        self.assertEqual((forward, backward), (b"hello", b"ack"))
        self.assertEqual(codes, [0, 0])
        self.assertEqual(errors[1], b"note")

    def test_a_failing_end_is_reported_in_the_exit_codes(self):
        ok = [sys.executable, "-c", "pass"]
        bad = [sys.executable, "-c", "raise SystemExit(3)"]
        self.assertEqual(wire_tap.tap(ok, bad)[2], [0, 3])


if __name__ == "__main__":
    unittest.main()
