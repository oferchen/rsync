"""The glibc ceiling check keeps release packages runnable on the glibc that
v0.6.4 supported; a runner image upgrade must fail the release, not ship."""

import unittest
from pathlib import Path

import yaml

from tools.ci import glibc_ceiling

WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/release-cross.yml"

DUMP_239 = """
0000000000000000      DF *UND*  0000000000000000 (GLIBC_2.2.5) memcpy
0000000000000000      DF *UND*  0000000000000000 (GLIBC_2.34) pthread_create
0000000000000000      DF *UND*  0000000000000000 (GLIBC_2.39) pidfd_spawnp
0000000000000000  w   D  *UND*  0000000000000000  Base        __gmon_start__
"""


class GlibcCeilingTest(unittest.TestCase):
    def test_newest_version_is_compared_numerically(self):
        # 2.39 > 2.4 numerically; a string compare would get this wrong.
        dump = DUMP_239 + "0 DF *UND* 0 (GLIBC_2.4) x\n"
        self.assertEqual(glibc_ceiling.required_glibc(dump), (2, 39))

    def test_at_ceiling_passes(self):
        self.assertEqual(glibc_ceiling.check(DUMP_239, "2.39"), (2, 39))

    def test_above_ceiling_fails(self):
        dump = DUMP_239 + "0 DF *UND* 0 (GLIBC_2.42) newer\n"
        with self.assertRaisesRegex(glibc_ceiling.CeilingError, "GLIBC_2.42"):
            glibc_ceiling.check(dump, "2.39")

    def test_binary_without_glibc_versions_fails(self):
        # A static or non-glibc binary must not pass silently.
        with self.assertRaises(glibc_ceiling.CeilingError):
            glibc_ceiling.check("0 DF *UND* 0 Base foo\n", "2.39")

    def test_malformed_ceiling_is_refused(self):
        for bad in ("2", "2.x", "", "v2.39"):
            with self.subTest(bad=bad), self.assertRaises(glibc_ceiling.CeilingError):
                glibc_ceiling.check(DUMP_239, bad)



class ReleaseWorkflowPinTest(unittest.TestCase):
    """The glibc packages build on a pinned image and are checked after build."""

    def setUp(self):
        self.job = yaml.safe_load(WORKFLOW.read_text())["jobs"]["linux-gnu"]

    def test_every_leg_runs_on_a_pinned_image(self):
        # ubuntu-latest moved to 26.04 and raised the glibc floor; a floating
        # label is how that reached the release.
        self.assertEqual(self.job["runs-on"], "${{ matrix.runner }}")
        runners = {row["arch"]: row["runner"] for row in self.job["strategy"]["matrix"]["include"]}
        self.assertEqual(runners, {"amd64": "ubuntu-24.04", "arm64": "ubuntu-24.04-arm"})

    def test_ceiling_is_checked_after_the_build(self):
        names = [step.get("name") for step in self.job["steps"]]
        self.assertLess(names.index("Build binary"), names.index("Check glibc ceiling"))
        self.assertLess(names.index("Check glibc ceiling"), names.index("Build .deb package"))
        self.assertEqual(self.job["env"]["GLIBC_CEILING"], "2.39")

    def test_no_multiarch_cross_setup_remains(self):
        text = "\n".join(str(step.get("run", "")) for step in self.job["steps"])
        self.assertNotIn("dpkg --add-architecture", text)
        self.assertNotIn(":arm64", text)


if __name__ == "__main__":
    unittest.main()
