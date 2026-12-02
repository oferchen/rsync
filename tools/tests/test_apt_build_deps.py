"""Tests for tools/ci/apt_build_deps.sh and the callers that rely on it.

The build-dependency list was copied into eleven workflow steps and the copies
drifted. The script now owns it; these tests check that it always prints the
base list, that extras are added once and in order, and that no workflow lists
a base package again (a copy is how the drift started).
"""

from __future__ import annotations

import re
import subprocess
import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "tools" / "ci" / "apt_build_deps.sh"


def _run(*extra: str) -> list[str]:
    out = subprocess.run(["bash", str(SCRIPT), *extra], check=True,
                         capture_output=True, text=True).stdout
    return out.split()


def _base() -> list[str]:
    return _run()


class AptBuildDepsTests(unittest.TestCase):
    def test_base_list_holds_what_the_upstream_build_links(self) -> None:
        # The upstream oracle fails to link without these (configure finds no
        # ACL/xattr support and the build of oc's metadata crates fails).
        for pkg in ("build-essential", "autoconf", "libacl1-dev", "libattr1-dev", "zlib1g-dev"):
            self.assertIn(pkg, _base())

    def test_extras_follow_the_base_once_in_order(self) -> None:
        base = _base()
        got = _run("strace", "libzstd-dev strace", base[0])
        self.assertEqual(got, base + ["strace", "libzstd-dev"])


class NoWorkflowCopiesTheBaseListTests(unittest.TestCase):
    BASE = re.compile(r"\b(build-essential|libacl1-dev|libattr1-dev|zlib1g-dev|libidn2-dev)\b")

    def test_package_inputs_name_only_extras(self) -> None:
        offenders = []
        for path in sorted((REPO / ".github").rglob("*.yml")):
            doc = yaml.safe_load(path.read_text()) or {}
            jobs = (doc.get("jobs") or {}).values() if "jobs" in doc else [doc.get("runs") or {}]
            for job in jobs:
                for step in job.get("steps", []):
                    w = step.get("with") or {}
                    for key in ("packages", "apt_packages"):
                        if self.BASE.search(str(w.get(key, ""))):
                            offenders.append(f"{path.relative_to(REPO)}: {step.get('name')}")
            if self.BASE.search(str(doc.get("env", ""))):
                offenders.append(f"{path.relative_to(REPO)}: env")
        self.assertEqual(offenders, [],
                         "list only extra packages; the base list lives in "
                         "tools/ci/apt_build_deps.sh")


if __name__ == "__main__":
    unittest.main()
