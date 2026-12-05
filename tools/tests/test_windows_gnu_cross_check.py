"""Guards for the Windows GNU cross-check job's mingw-w64 download.

The gcc-mingw-w64-x86-64 package depends on both the posix and the win32
compiler (111 MB on Ubuntu resolute). On 2026-11-18 a cold cache miss fetched
that set from a slow mirror and ran out the job's 20 minutes on the last
package. One variant (63 MB) is enough because the job only runs
`cargo check`: nothing links, and build scripts only compile C. If the job
starts linking, the variant choice has to be revisited, so that premise is
checked too.

A cold download is also bounded on its own (issue #9007): a stalled mirror
fails the install step instead of running out the job's timeout, which
cancels the job with no cause on record.

The job also builds rustdoc for the Windows target (issue #8802). rustdoc
resolves intra-doc links per target, so a broken link in `#[cfg(windows)]`
code is invisible to the Linux rustdoc-links job: 63 such links had
accumulated before this build was added.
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


def _step(name: str) -> dict:
    return next(s for s in _job()["steps"] if s.get("name") == name)


def _run(name: str) -> str:
    return _step(name)["run"]


def _commands(name: str) -> str:
    return "\n".join(line for line in _run(name).splitlines()
                     if not line.lstrip().startswith("#"))


class MingwDownloadTests(unittest.TestCase):
    def test_only_the_posix_compiler_is_downloaded(self) -> None:
        commands = _commands("Install mingw-w64")
        packages = re.findall(r"\bgcc-mingw-w64-x86-64[\w-]*", commands)
        self.assertTrue(packages, "the install step names no mingw-w64 compiler")
        self.assertEqual(set(packages), {"gcc-mingw-w64-x86-64-posix"},
                         "download one compiler variant, not the metapackage that "
                         "pulls both posix and win32")

    def test_the_download_has_a_timeout_shorter_than_the_jobs(self) -> None:
        step = _step("Install mingw-w64")
        self.assertIn("timeout-minutes", step, "bound the download step on its own")
        self.assertLess(step["timeout-minutes"], _job()["timeout-minutes"],
                        "a step timeout at or above the job's never fires first")

    def test_the_download_goes_through_the_checked_install_script(self) -> None:
        commands = _commands("Install mingw-w64")
        self.assertIn("bash tools/ci/ensure_apt_packages.sh gcc-mingw-w64-x86-64-posix", commands)
        self.assertNotRegex(commands, r"\bapt-get\b",
                            "apt runs only inside tools/ci/ensure_apt_packages.sh")

    def test_cached_packages_are_unpacked_only_on_a_hit(self) -> None:
        self.assertEqual(_step("Unpack cached mingw-w64 packages").get("if"),
                         "steps.mingw-cache.outputs.cache-hit == 'true'")

    def test_the_job_never_links(self) -> None:
        cargo = [line.strip() for step in _job()["steps"] if "run" in step
                 for line in _commands(step["name"]).splitlines()
                 if line.strip().startswith("cargo ")]
        self.assertTrue(cargo, "the job runs no cargo command")
        for command in cargo:
            self.assertRegex(command, r"^cargo (check|doc)\b",
                             "only check and doc builds avoid the mingw linker")


WINDOWS_TARGET = "--target x86_64-pc-windows-gnu"
DOC_STEPS = {
    "Build rustdoc (all features, no deps)": "--all-features",
    "Build rustdoc (default features, no deps)": None,
}


def _rustdoc_links_flags() -> str:
    jobs = yaml.safe_load(CI_YML.read_text())["jobs"]
    return jobs["rustdoc-links"]["env"]["RUSTDOCFLAGS"]


class WindowsRustdocLinksTests(unittest.TestCase):
    def test_rustdoc_builds_for_windows_with_both_feature_sets(self) -> None:
        for name, features in DOC_STEPS.items():
            command = _commands(name).strip()
            self.assertRegex(command, r"^cargo doc\b", name)
            self.assertIn(WINDOWS_TARGET, command,
                          f"{name}: a host build never sees cfg(windows) links")
            self.assertIn("--workspace", command, name)
            if features:
                self.assertIn(features, command, name)
            else:
                self.assertNotIn("--all-features", command, name)
                self.assertNotIn("--no-default-features", command, name)

    def test_broken_and_private_links_fail_the_step(self) -> None:
        flags = _rustdoc_links_flags()
        self.assertIn("-D rustdoc::broken_intra_doc_links", flags)
        self.assertIn("-D rustdoc::private_intra_doc_links", flags)
        for name in DOC_STEPS:
            step = _step(name)
            self.assertEqual(step.get("env", {}).get("RUSTDOCFLAGS"), flags,
                             f"{name}: deny the same lints as the rustdoc-links job")
            self.assertNotIn("continue-on-error", step, name)
            self.assertNotIn("if", step, f"{name} must run on every change")


if __name__ == "__main__":
    unittest.main()
