"""Tests for the rules of tools/ci/known_failures.conf and their use.

The harness used to print a plain PASS for a cell that a rule excuses. So the
rules for zstd and lz4 below protocol 30 stayed long after their cells passed,
and those for ACLs and xattrs excused cells that are never run.
"""
from __future__ import annotations

import re
import subprocess
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "tools" / "ci" / "run_interop.sh"
RULES = REPO / "tools" / "ci" / "known_failures.conf"
BATCH_TEST = REPO / "tests" / "batch_interop_test.sh"
VERDICT_HELPERS = ("is_known_failure", "cell_verdict", "record_cell", "quic_record",
                   "run_standalone_test")


def _function_source(name: str) -> str:
    match = re.search(rf"^{name}\(\) \{{\n.*?^\}}\n", SCRIPT.read_text(), re.M | re.S)
    if match is None:
        raise AssertionError(f"{name} not found in {SCRIPT}")
    return match.group(0)


def _bash(script: str, *args: str) -> subprocess.CompletedProcess:
    functions = "".join(_function_source(name) for name in VERDICT_HELPERS)
    result = subprocess.run(
        ["bash", "-c", f'set -euo pipefail\nsource "$1"; shift\n{functions}\n{script}',
         "_", str(RULES), *args],
        capture_output=True, text=True, check=False,
    )
    if result.stderr:
        raise AssertionError(result.stderr)
    return result


def _known(*cell: str) -> bool:
    return _bash('is_known_failure "$@"', *cell).returncode == 0


class RulesTests(unittest.TestCase):
    def test_no_rule_for_a_cell_that_is_never_run(self) -> None:
        # Below protocol 30 the ACL and xattr legs are not run; from 30 on they
        # have to pass. A rule could only hide a fault.
        for leg in ("acls", "xattrs"):
            for direction in ("up", "oc"):
                for protocol in ("", "28", "29", "30", "33"):
                    with self.subTest(leg=leg, direction=direction, protocol=protocol):
                        self.assertFalse(_known(direction, leg, protocol))

    def test_compression_below_protocol_30_has_to_pass(self) -> None:
        for name in ("compress-zstd", "compress-lz4"):
            for protocol in ("28", "29"):
                with self.subTest(name=name, protocol=protocol):
                    self.assertFalse(_known("up", name, protocol))

    def test_every_dashboard_row_has_a_rule(self) -> None:
        rows = _bash(r'printf "%s\n" "${DASHBOARD_ENTRIES[@]}"').stdout.splitlines()
        self.assertTrue(rows)
        for row in rows:
            direction, name = row.split("|", 1)[0].split(":", 1)
            with self.subTest(row=f"{direction}:{name}"):
                # The oldest protocol and release that the rows speak of.
                self.assertTrue(_known(direction, name, "28", "3.4.4"))


class VerdictTests(unittest.TestCase):
    KNOWN = ("up", "merge-filter", "28")
    OTHER = ("up", "archive", "28")

    def _verdict(self, status: int, cell: tuple[str, ...]) -> tuple[int, str]:
        result = _bash('cell_verdict "$@"', str(status), *cell)
        return result.returncode, result.stdout.strip()

    def test_a_known_failure_that_passes_is_unexpected(self) -> None:
        code, line = self._verdict(0, self.KNOWN)
        self.assertEqual(code, 1)
        self.assertTrue(line.startswith("UNEXPECTED PASS: up:merge-filter (--protocol=28)"), line)
        self.assertIn("tools/ci/known_failures.conf", line)

    def test_the_other_verdicts(self) -> None:
        self.assertEqual(self._verdict(1, self.KNOWN), (2, "SKIP (known limitation)"))
        self.assertEqual(self._verdict(0, self.OTHER), (0, "PASS"))
        self.assertEqual(self._verdict(12, self.OTHER),
                         (1, "UNEXPECTED FAIL: up:archive (--protocol=28)"))

    def test_the_counters_follow_the_verdict(self) -> None:
        # Unexpected pass, known failure, pass, unexpected failure.
        cells = "\n".join(
            f"record_cell {status} {' '.join(cell)} >/dev/null"
            for status, cell in ((0, self.KNOWN), (1, self.KNOWN), (0, self.OTHER), (1, self.OTHER))
        )
        out = _bash(f"passed=0 known=0 unexpected=0\n{cells}\necho $passed $known $unexpected")
        self.assertEqual(out.stdout.split(), ["1", "1", "2"])

    def test_the_quic_counters_follow_the_verdict(self) -> None:
        out = _bash(
            'KNOWN_FAILURES=("quic:listed")\n'
            "quic_total=0 quic_passed=0 quic_known=0 quic_unexpected=0\n"
            "for ok in 0 1; do quic_record listed $ok; quic_record other $ok; done >/dev/null\n"
            "echo $quic_total $quic_passed $quic_known $quic_unexpected"
        )
        self.assertEqual(out.stdout.split(), ["4", "1", "1", "2"])

    def test_a_standalone_test_passes_its_release_to_the_rules(self) -> None:
        name = "upstream-compressed-batch-self-roundtrip"
        for release, status, want in (("3.5.2", "false", 2), ("3.5.2", "true", 1),
                                      ("3.5.3", "true", 0), ("3.5.3", "false", 1)):
            with self.subTest(release=release, status=status):
                out = _bash(f"standalone_upstream_version={release}\n"
                            f"run_standalone_test {name} {status}")
                self.assertEqual(out.returncode, want, out.stdout)

    def test_every_cell_goes_through_the_verdict(self) -> None:
        text = SCRIPT.read_text()
        self.assertEqual(len(re.findall(r"\bis_known_failure \"", text)), 1)
        body = _function_source("run_comprehensive_interop_case")
        self.assertEqual(
            re.findall(r'record_cell "\$status" "(\w+)" "([^"]+)" "\$fp"', body),
            [("up", "$name"), ("oc", "$name"), ("oc", "ssh-transfer")],
        )
        self.assertEqual(body.count("|| status=$?"), 3)
        self.assertEqual(len(re.findall(r"^\s+status=0$", body, re.M)), 3)


class BatchTestReleasesTests(unittest.TestCase):
    def test_every_release_from_3_0_9_on_is_tested(self) -> None:
        # The script has its own list, which had stopped at 3.5.1.
        built = re.search(r"^versions=\((.*)\)$", SCRIPT.read_text(), re.M)[1].split()
        tested = re.search(r"\$\{UPSTREAM_VERSIONS:-(.*?)\}", BATCH_TEST.read_text())[1].split()
        self.assertEqual(tested, [v for v in built if not v.startswith("2.")])


if __name__ == "__main__":
    unittest.main()
