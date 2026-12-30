"""Tests for the ACL and xattr legs of tools/ci/run_interop.sh.

The version jobs run in parallel, and each one used to create, test and delete
the same probe file. A job whose file another one deleted took the host for one
without ACLs or xattrs, skipped its leg and stayed green. The probe now runs
once, before the jobs, and a leg that cannot run fails the job in CI.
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
KNOWN_FAILURES = REPO / "tools" / "ci" / "known_failures.conf"
PROBE = "detect_host_acl_xattr_support"
HELPERS = (
    "upstream_supports_acl",
    "upstream_supports_xattr",
    "attribute_leg_gap",
    "report_attribute_leg_gap",
)


def _function_source(name: str) -> str:
    match = re.search(rf"^{name}\(\) \{{\n.*?^\}}\n", SCRIPT.read_text(), re.M | re.S)
    if match is None:
        raise AssertionError(f"{name} not found in {SCRIPT}")
    return match.group(0)


def _bash(script: str, *args: str, ci: bool = False) -> subprocess.CompletedProcess:
    env = {k: v for k, v in os.environ.items() if k != "GITHUB_ACTIONS"}
    if ci:
        env["GITHUB_ACTIONS"] = "true"
    functions = "".join(_function_source(name) for name in HELPERS)
    return subprocess.run(
        ["bash", "-c", f"set -euo pipefail\n{functions}\n{script}", "_", *args],
        capture_output=True, text=True, env=env, check=False,
    )


class ProbeRunsOnceTests(unittest.TestCase):
    def test_the_only_call_comes_before_the_version_jobs(self) -> None:
        lines = SCRIPT.read_text().splitlines()
        calls = [i for i, line in enumerate(lines)
                 if re.search(rf"(^|[\s;&|(]){PROBE}(\s|;|$)", line.split("#", 1)[0])]
        self.assertEqual(len(calls), 1, "the probe must run once, not once per job")
        # At the start of the line: in the main shell, in no function or loop.
        self.assertEqual(lines[calls[0]], PROBE)
        workdir = lines.index("workdir=$(mktemp -d)")
        jobs = lines.index("version_pids=()")
        self.assertTrue(workdir < calls[0] < jobs)


class LegGapTests(unittest.TestCase):
    def _gap(self, proto: int, host_ok: int, banner: str, peer_test: str) -> str:
        with tempfile.TemporaryDirectory() as tmp:
            peer = Path(tmp) / "rsync"
            peer.write_text(f"#!/bin/sh\necho '{banner}'\n")
            peer.chmod(0o755)
            result = _bash('attribute_leg_gap "$@"', str(proto), str(host_ok), peer_test, str(peer))
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_a_leg_that_can_run_has_no_gap(self) -> None:
        self.assertEqual(self._gap(30, 1, "append, ACLs, xattrs,", "upstream_supports_acl"), "")
        self.assertEqual(self._gap(33, 1, "append, ACLs, xattrs,", "upstream_supports_xattr"), "")

    def test_each_missing_part_is_named(self) -> None:
        full = "append, ACLs, xattrs,"
        self.assertIn("protocol 29", self._gap(29, 1, full, "upstream_supports_acl"))
        self.assertIn("host", self._gap(33, 0, full, "upstream_supports_acl"))
        without = "append, no ACLs, no xattrs,"
        self.assertIn("built without", self._gap(33, 1, without, "upstream_supports_acl"))
        self.assertIn("built without", self._gap(33, 1, without, "upstream_supports_xattr"))


class SkipIsAFailureInCiTests(unittest.TestCase):
    def _report(self, proto: int, ci: bool) -> subprocess.CompletedProcess:
        return _bash('report_attribute_leg_gap acls 3.5.3 "$1" "the reason"', str(proto), ci=ci)

    def test_ci_fails_the_leg(self) -> None:
        result = self._report(33, ci=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("UNEXPECTED SKIP: acls vs upstream 3.5.3: the reason", result.stdout)

    def test_elsewhere_the_leg_is_skipped_with_its_line(self) -> None:
        result = self._report(33, ci=False)
        self.assertEqual(result.returncode, 0)
        self.assertIn("skipping acls vs upstream 3.5.3: the reason", result.stdout)

    def test_an_old_protocol_is_no_failure_in_ci(self) -> None:
        self.assertEqual(self._report(29, ci=True).returncode, 0)

    def test_the_case_counts_the_failure_for_both_legs(self) -> None:
        body = _function_source("run_comprehensive_interop_case")
        for leg in ("acls", "xattrs"):
            self.assertRegex(
                body,
                rf"elif ! report_attribute_leg_gap {leg} [^\n]*; then\n"
                r"\s+total=\$\(\(total \+ 1\)\)\n\s+unexpected=\$\(\(unexpected \+ 1\)\)\n",
            )
        # A later reset would drop the count.
        self.assertEqual(body.count("unexpected=0"), 1)
        self.assertLess(body.index("unexpected=0"), body.index("report_attribute_leg_gap"))


class AclFailuresCountTests(unittest.TestCase):
    """A failed ACL leg is known only where rsync has no ACLs on the wire."""

    def _known(self, direction: str, forced_protocol: str) -> bool:
        script = 'source "$1"; is_known_failure_from_conf "$2" acls "$3"'
        result = subprocess.run(
            ["bash", "-c", script, "bash", str(KNOWN_FAILURES), direction, forced_protocol],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.stderr, "")
        return result.returncode == 0

    def test_a_failure_from_protocol_30_on_is_reported(self) -> None:
        for direction in ("up", "oc"):
            for protocol in ("", "30", "33"):
                with self.subTest(direction=direction, protocol=protocol):
                    self.assertFalse(self._known(direction, protocol))

    def test_protocol_29_has_no_acls(self) -> None:
        self.assertTrue(self._known("up", "29"))


if __name__ == "__main__":
    unittest.main()
