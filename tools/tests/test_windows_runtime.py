"""The released Windows program must start without the Visual C++ Redistributable.
v0.6.4 needed VCRUNTIME140.dll: RUSTFLAGS in the workflows switched off the
static runtime of .cargo/config.toml, and no check looked at the program."""

import contextlib
import io
import struct
import tarfile
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path

import yaml

from tools.ci import msvc_rustflags, windows_runtime_check

REPO = Path(__file__).resolve().parents[2]
ACTION = REPO / ".github/actions/rust-toolchain/action.yml"
RELEASE = REPO / ".github/workflows/release-cross.yml"
CONFIG = (REPO / ".cargo/config.toml").read_text()
STATIC = "-C target-feature=+crt-static"
SECTION_ADDRESS, SECTION_OFFSET = 0x1000, 0x200


def program(*dlls: str) -> bytes:
    """A PE32+ file with one section, which holds an import table for `dlls`."""
    names_at = 20 * (len(dlls) + 1)
    table, names = b"", b""
    for dll in dlls:
        table += struct.pack("<5I", 1, 0, 0, SECTION_ADDRESS + names_at + len(names), 1)
        names += dll.encode() + b"\0"
    section = table + bytes(20) + names
    header = b"MZ" + bytes(0x3A) + struct.pack("<I", 0x40)
    header += b"PE\0\0" + struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 240, 0x22)
    header += struct.pack("<H", 0x20B) + bytes(110) + bytes(8)
    header += struct.pack("<II", SECTION_ADDRESS, len(table) + 20) + bytes(240 - 128)
    header += b".rdata\0\0" + struct.pack("<4I", len(section), SECTION_ADDRESS, len(section), SECTION_OFFSET)
    return header.ljust(SECTION_OFFSET, b"\0") + section


class RuntimeCheckTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def archives(self, files: dict[str, bytes]) -> list[Path]:
        packed = [self.root / "a.zip", self.root / "a.tar.gz"]
        with zipfile.ZipFile(packed[0], "w") as archive:
            for name, data in files.items():
                archive.writestr(name, data)
        with tarfile.open(packed[1], "w:gz") as archive:
            for name, data in files.items():
                member = tarfile.TarInfo(name)
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        return packed

    def test_a_program_that_needs_the_runtime_fails(self):
        for dll in (
            "VCRUNTIME140.dll",
            "VCRUNTIME140_1.dll",
            "MSVCP140.dll",
            "ucrtbase.dll",
            "api-ms-win-crt-heap-l1-1-0.dll",
        ):
            for archive in self.archives({"d/oc-rsync.exe": program("KERNEL32.dll", dll)}):
                with self.subTest(dll=dll, archive=archive.name):
                    with self.assertRaisesRegex(windows_runtime_check.RuntimeCheckError, dll):
                        windows_runtime_check.check(archive)

    def test_every_program_of_an_archive_is_checked(self):
        files = {"oc-rsync.exe": program("KERNEL32.dll"), "rsync.exe": program("VCRUNTIME140.dll")}
        for archive in self.archives(files):
            # Kept out of the log, where CI would show it as an error.
            with contextlib.redirect_stderr(io.StringIO()) as shown:
                self.assertEqual(windows_runtime_check.main(["check", str(archive)]), 1, archive.name)
            self.assertIn("rsync.exe needs", shown.getvalue())

    def test_libraries_of_windows_pass(self):
        files = {"oc-rsync.exe": program("KERNEL32.dll", "api-ms-win-core-synch-l1-2-0.dll"), "README": b"text"}
        for archive in self.archives(files):
            self.assertEqual(
                windows_runtime_check.check(archive),
                ["oc-rsync.exe: KERNEL32.dll, api-ms-win-core-synch-l1-2-0.dll"],
            )

    def test_what_cannot_be_checked_does_not_pass(self):
        for files in ({"README": b"text"}, {"oc-rsync.exe": b"text"}, {"oc-rsync.exe": program("KERNEL32.dll")[:0x210]}):
            for archive in self.archives(files):
                with self.subTest(files=list(files)), self.assertRaises(windows_runtime_check.RuntimeCheckError):
                    windows_runtime_check.check(archive)


class FlagsTest(unittest.TestCase):
    def test_the_flags_of_the_config_file_are_added(self):
        line = msvc_rustflags.assignment({"RUSTFLAGS": "-D warnings"}, CONFIG)
        self.assertEqual(line, f"RUSTFLAGS=-D warnings {STATIC}\n")

    def test_nothing_is_changed_when_the_config_file_applies(self):
        for environment in ({}, {"RUSTFLAGS": f"-D warnings {STATIC}"}):
            self.assertEqual(msvc_rustflags.assignment(environment, CONFIG), "")

    def test_cmake_gets_the_runtime_file_for_every_msvc_target(self):
        config = tomllib.loads(CONFIG)
        targets = [target for target in config["target"] if target.endswith("-msvc")]
        self.assertTrue(targets)
        for target in targets:
            self.assertIn("target-feature=+crt-static", config["target"][target]["rustflags"])
            file = config["env"][f"CMAKE_TOOLCHAIN_FILE_{target}"]
            self.assertTrue(file["relative"])
            self.assertTrue((REPO / file["value"]).is_file())


class WorkflowTest(unittest.TestCase):
    def test_the_toolchain_action_adds_the_flags_on_windows_only(self):
        steps = yaml.safe_load(ACTION.read_text())["runs"]["steps"]
        users = [step for step in steps if "msvc_rustflags.py" in step.get("run", "")]
        self.assertEqual([step["if"] for step in users], ["runner.os == 'Windows'"])
        self.assertIn('>> "$GITHUB_ENV"', users[0]["run"])

    def test_every_windows_job_uses_the_toolchain_action(self):
        setups = {"./.github/actions/" + name for name in ("rust-toolchain", "ci-setup-linux", "ci-setup-windows")}
        checked = 0
        for path in sorted((REPO / ".github/workflows").glob("*.yml")):
            for name, job in yaml.safe_load(path.read_text())["jobs"].items():
                runners = str(job.get("runs-on")) + str(job.get("strategy", {}).get("matrix"))
                steps = job.get("steps", [])
                if "windows" in runners and any("cargo " in step.get("run", "") for step in steps):
                    checked += 1
                    self.assertTrue(setups & {step.get("uses") for step in steps}, f"{path.name}: {name}")
        self.assertGreater(checked, 5)

    def test_the_release_archives_are_checked_before_the_upload(self):
        steps = yaml.safe_load(RELEASE.read_text())["jobs"]["windows"]["steps"]
        check = [index for index, step in enumerate(steps) if "windows_runtime_check.py" in step.get("run", "")]
        zipped = [index for index, step in enumerate(steps) if "Compress-Archive" in step.get("run", "")]
        upload = [index for index, step in enumerate(steps) if "upload-artifact" in step.get("uses", "")]
        self.assertEqual([len(found) for found in (check, zipped, upload)], [1, 1, 1])
        self.assertLess(zipped[0], check[0])
        self.assertLess(check[0], upload[0])
        self.assertIn("*.tar.gz", steps[check[0]]["run"])
        self.assertIn("*.zip", steps[check[0]]["run"])

    def test_other_release_jobs_keep_their_flags(self):
        # Without RUSTFLAGS the config file would give the Linux packages
        # target-cpu=x86-64-v3, which a processor without AVX2 cannot run.
        release = yaml.safe_load(RELEASE.read_text())
        self.assertEqual(release["env"]["RUSTFLAGS"], "-D warnings")
        for name, job in release["jobs"].items():
            self.assertNotIn("RUSTFLAGS", job.get("env", {}), name)


if __name__ == "__main__":
    unittest.main()
