"""A release candidate gets its own keg-only formula; a release keeps the three it had.

The owner's decision for 0.6.5: an rc is installed with `brew install
oc-rsync-rc` beside a stable `oc-rsync`, and an rc tag must not move the
stable, beta or nightly formula.
"""

from __future__ import annotations

import re
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "ci"))

import brew_formula  # noqa: E402

URL = "https://github.com/oferchen/rsync/releases/download/v0.6.5-rc1"


def make_dist(directory: Path, version: str, suffixes: tuple[str, ...]) -> None:
    for suffix in suffixes:
        for arch in ("x86_64", "aarch64"):
            (directory / f"oc-rsync-{version}-darwin-{arch}{suffix}.tar.gz").write_bytes(
                f"{arch}{suffix}".encode())


class CommittedFormulaTests(unittest.TestCase):
    """Moving the generator out of the workflow must not change a release's formulas."""

    def test_rendering_the_committed_values_reproduces_each_committed_formula(self) -> None:
        for formula in brew_formula.formulas_for(prerelease=False):
            committed = (ROOT / "Formula" / formula.filename).read_text(encoding="utf-8")
            version = re.search(r'version "([^"]+)"', committed)[1]
            upstream = re.search(r"rsync (\S+)-compatible", committed)[1]
            url = re.search(r'url "(.+)/[^/]+"', committed)[1]
            digests = dict(zip(("x86_64", "aarch64"), re.findall(r'sha256 "([0-9a-f]+)"', committed)))
            self.assertEqual(brew_formula.render(formula, version, url, upstream, digests), committed,
                             formula.filename)


class TagKindTests(unittest.TestCase):
    def write(self, prerelease: bool, version: str, suffixes: tuple[str, ...]) -> dict[str, str]:
        with tempfile.TemporaryDirectory() as tmp:
            dist, out = Path(tmp, "dist"), Path(tmp, "Formula")
            dist.mkdir()
            make_dist(dist, version, suffixes)
            paths = brew_formula.write_formulas(dist, out, version, URL, "3.5.2", prerelease)
            return {p.name: p.read_text(encoding="utf-8") for p in paths}

    def test_a_release_candidate_writes_only_the_rc_formula(self) -> None:
        written = self.write(True, "0.6.5-rc1", ("", "-beta", "-nightly"))
        self.assertEqual(list(written), ["oc-rsync-rc.rb"])

    def test_the_rc_formula_is_keg_only_so_it_installs_beside_stable(self) -> None:
        rc = self.write(True, "0.6.5-rc1", ("",))["oc-rsync-rc.rb"]
        self.assertIn("class OcRsyncRc < Formula", rc)
        self.assertRegex(rc, r'(?m)^  keg_only "[^"]+"$')
        self.assertIn('version "0.6.5-rc1"', rc)

    def test_the_rc_formula_uses_the_stable_toolchain_tarballs(self) -> None:
        rc = self.write(True, "0.6.5-rc1", ("", "-beta", "-nightly"))["oc-rsync-rc.rb"]
        self.assertIn(f"{URL}/oc-rsync-0.6.5-rc1-darwin-x86_64.tar.gz", rc)
        self.assertIn(f"{URL}/oc-rsync-0.6.5-rc1-darwin-aarch64.tar.gz", rc)
        self.assertNotIn("-beta", rc)

    def test_a_release_writes_stable_beta_and_nightly_and_none_is_keg_only(self) -> None:
        written = self.write(False, "0.6.5", ("", "-beta", "-nightly"))
        self.assertEqual(sorted(written), ["oc-rsync.rb", "oc-rsync@beta.rb", "oc-rsync@nightly.rb"])
        for name, text in written.items():
            self.assertNotIn("keg_only", text, name)

    def test_each_arch_gets_its_own_tarball_digest(self) -> None:
        rc = self.write(True, "0.6.5-rc1", ("",))["oc-rsync-rc.rb"]
        digests = re.findall(r'sha256 "([0-9a-f]+)"', rc)
        self.assertEqual(len(set(digests)), 2)

    def test_a_missing_tarball_fails_instead_of_writing_a_formula(self) -> None:
        with self.assertRaises(SystemExit):
            self.write(False, "0.6.5", ("",))


class WorkflowTests(unittest.TestCase):
    def steps(self) -> list[dict]:
        data = yaml.safe_load((ROOT / ".github" / "workflows" / "release-cross.yml").read_text(encoding="utf-8"))
        return data["jobs"]["brew-formula"]["steps"]

    def test_release_cross_generates_formulas_with_the_script(self) -> None:
        runs = "\n".join(s.get("run", "") for s in self.steps())
        self.assertIn("tools/ci/brew_formula.py", runs)
        self.assertNotIn("< Formula", runs)


if __name__ == "__main__":
    unittest.main()
