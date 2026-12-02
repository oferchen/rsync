"""Guards for the Windows GNU cross-check job's mingw-w64 download.

The gcc-mingw-w64-x86-64 package depends on both the posix and the win32
compiler (111 MB on Ubuntu resolute). On 2026-11-18 a cold cache miss fetched
that set from a slow mirror and ran out the job's 20 minutes on the last
package. One variant (63 MB) is enough because the job only runs
`cargo check`: nothing links, and build scripts only compile C. If the job
starts linking, the variant choice has to be revisited, so that premise is
checked too.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
CI_YML = REPO / ".github" / "workflows" / "ci.yml"


def _job() -> dict:
    return yaml.safe_load(CI_YML.read_text())["jobs"]["windows-gnu-cross-check"]


def _run(name: str) -> str:
    return next(s["run"] for s in _job()["steps"] if s.get("name") == name)


class MingwDownloadTests(unittest.TestCase):
    def test_only_the_posix_compiler_is_downloaded(self) -> None:
        commands = "\n".join(line for line in _run("Install mingw-w64").splitlines()
                             if not line.lstrip().startswith("#"))
        packages = re.findall(r"\bgcc-mingw-w64-x86-64[\w-]*", commands)
        self.assertTrue(packages, "the install step names no mingw-w64 compiler")
        self.assertEqual(set(packages), {"gcc-mingw-w64-x86-64-posix"},
                         "download one compiler variant, not the metapackage that "
                         "pulls both posix and win32")

    def test_the_job_never_links(self) -> None:
        self.assertRegex(_run("Check compilation"), r"^cargo check\b")


if __name__ == "__main__":
    unittest.main()
