"""Unit tests for tools/ci/apt_update.sh.

The script reclassifies exactly two `apt-get update` failures as non-fatal -
index files that apt itself reports as ignored, and a repository apt skips
after the fetch of its own InRelease failed - and leaves every other failure
fatal. Both halves have to be tested, and the second half is the one that keeps
the first half honest: a script that simply swallowed exit 100 would pass every
test about the Chrome hash-sum case and quietly hide a lock conflict.

CI cannot exercise either path on demand. Whether a third-party repository
republishes its Release mid-fetch on a given run is not something the run
controls, so a green workflow proves the script is wired, never that it
classifies correctly. These tests are the only thing that does.

`sudo` is stubbed on PATH: `sudo apt-get` replays a canned transcript and any
other command runs unprivileged against a temporary APT_ETC, so the tests
install nothing, need no root, and run identically on a developer machine and a
runner.
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "tools" / "ci" / "apt_update.sh"

CLEAN = """\
Hit:1 http://azure.archive.ubuntu.com/ubuntu noble InRelease
Get:2 http://azure.archive.ubuntu.com/ubuntu noble-updates InRelease [126 kB]
Fetched 126 kB in 1s (126 kB/s)
Reading package lists...
"""

# Transcript captured verbatim from job 102552809625 of run 34376473178
# (2026-09-09), the failure this script exists for. The Ubuntu archive indexes
# all fetched; Google's Chrome repository republished its Release mid-fetch.
CHROME_HASH_MISMATCH = """\
Get:23 http://azure.archive.ubuntu.com/ubuntu noble-security/restricted Translation-en [334 kB]
Get:24 https://dl.google.com/linux/chrome-stable/deb stable/main amd64 Packages [1405 B]
Err:24 https://dl.google.com/linux/chrome-stable/deb stable/main amd64 Packages
  Hash Sum mismatch
  Hashes of expected file:
   - Filesize:1405 [weak]
   - SHA256:233e56de019b57db89238fa7bcc3647718dbbea3a40c2dc1c633a8c8952aa9e9
  Hashes of received file:
   - SHA256:bc1428ab27c6d76ee9bb76de07f1ded0ddb4aaabd958fc72855634ef5894a4b3
  Last modification reported: Wed, 09 Sep 2026 09:41:12 +0000
  Release file created at: Wed, 09 Sep 2026 17:16:59 +0000
Fetched 9436 kB in 1s (9511 kB/s)
Reading package lists...
E: Failed to fetch https://dl.google.com/linux/chrome-stable/deb/dists/stable/main/binary-amd64/Packages.gz  Hash Sum mismatch
   Hashes of expected file:
    - Filesize:1405 [weak]
E: Some index files failed to download. They have been ignored, or old ones used instead.
"""

LOCK_CONFLICT = """\
Reading package lists...
E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 4242
E: Unable to acquire the dpkg frontend lock (/var/lib/dpkg/lock-frontend), is another process using it?
"""

# The decisive mixed case: a real error arriving alongside the ignorable
# summary. Reclassifying on the summary alone would swallow the lock too.
IGNORED_PLUS_LOCK = """\
Reading package lists...
E: Failed to fetch https://dl.google.com/linux/chrome-stable/deb/dists/stable/main/binary-amd64/Packages.gz  Hash Sum mismatch
E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 4242
E: Some index files failed to download. They have been ignored, or old ones used instead.
"""

NO_DIAGNOSTIC = """\
Reading package lists...
"""

MICROSOFT_RELEASE = "https://packages.microsoft.com/ubuntu/26.04/prod/dists/resolute/InRelease"
CHROME_PACKAGES = (
    "https://dl.google.com/linux/chrome-stable/deb/dists/stable/main/binary-amd64/Packages.gz"
)

# Transcript captured verbatim from job 156366267657 of run 50674622589
# (2026-12-20), which failed `interop with upstream rsync` on master. Microsoft's
# repository answered 403 for its InRelease; two other jobs of the same run had
# fetched that file about 30 seconds earlier. The Ubuntu archive indexes fetched.
UNSIGNED_AFTER_FETCH_FAILURE = """\
Get:5 http://us-west-2.ec2.archive.ubuntu.com/ubuntu resolute-security InRelease [137 kB]
Err:6 https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease
  403  Forbidden [IP: 13.107.246.70 443]
Get:7 http://us-west-2.ec2.archive.ubuntu.com/ubuntu resolute-updates/main amd64v3 Packages [1021 kB]
Reading package lists...
E: Failed to fetch https://packages.microsoft.com/ubuntu/26.04/prod/dists/resolute/InRelease  403  Forbidden [IP: 13.107.246.70 443]
E: The repository 'https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease' is no longer signed.
"""

# Constructed. No failed fetch names this repository, so nothing shows that it
# merely stopped answering.
UNSIGNED_WITHOUT_FETCH_FAILURE = """\
Reading package lists...
E: The repository 'https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease' is no longer signed.
"""

# Constructed. The InRelease that failed belongs to one repository and the lost
# signature to another. The summary covers the download; it does not explain
# the signature.
UNSIGNED_BESIDE_ANOTHER_REPOSITORY = """\
Reading package lists...
E: Failed to fetch https://dl.google.com/linux/chrome-stable/deb/dists/stable/InRelease  403  Forbidden
E: The repository 'https://packages.microsoft.com/ubuntu/26.04/prod resolute InRelease' is no longer signed.
E: Some index files failed to download. They have been ignored, or old ones used instead.
"""

# Constructed. A different complaint about the repository beside the failed
# fetch of its InRelease. Only the measured "no longer signed" wording is
# reclassified; a source with no Release file is a broken source.
NO_RELEASE_FILE = """\
Reading package lists...
E: Failed to fetch https://packages.microsoft.com/ubuntu/26.04/prod/dists/resolute/InRelease  404  Not Found
E: The repository 'https://packages.microsoft.com/ubuntu/26.04/prod resolute Release' does not have a Release file.
"""

SKIPPED_PLUS_LOCK = (
    UNSIGNED_AFTER_FETCH_FAILURE
    + "E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 4242\n"
)

# A second download failed and apt printed no summary for it, so apt never
# declared that one ignorable.
SKIPPED_PLUS_UNCOVERED_DOWNLOAD = (
    UNSIGNED_AFTER_FETCH_FAILURE
    + f"E: Failed to fetch {CHROME_PACKAGES}  Hash Sum mismatch\n"
)

# Both measured failures in one run.
SKIPPED_AND_IGNORED = (
    UNSIGNED_AFTER_FETCH_FAILURE
    + f"E: Failed to fetch {CHROME_PACKAGES}  Hash Sum mismatch\n"
    + "E: Some index files failed to download. They have been ignored, or old ones used instead.\n"
)


class AptUpdateTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tempdir = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tempdir.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.apt_etc = self.tmp / "etc-apt"
        (self.apt_etc / "sources.list.d").mkdir(parents=True)
        (self.apt_etc / "apt.conf.d").mkdir()

    def tearDown(self) -> None:
        self._tempdir.cleanup()

    def _stub_sudo(self, transcript: str, exit_code: int) -> None:
        canned = self.tmp / "apt-output.txt"
        canned.write_text(transcript)
        stub = self.bin / "sudo"
        stub.write_text(
            "#!/bin/sh\n"
            'if [ "$1" != apt-get ]; then exec "$@"; fi\n'
            f'cat "{canned}"\n'
            f"exit {exit_code}\n"
        )
        stub.chmod(0o755)

    def _run(self) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        env["PATH"] = f"{self.bin}{os.pathsep}{env['PATH']}"
        env["APT_ETC"] = str(self.apt_etc)
        return subprocess.run(
            ["bash", str(SCRIPT)],
            capture_output=True,
            text=True,
            env=env,
            check=False,
        )

    @staticmethod
    def _warnings(result: subprocess.CompletedProcess[str]) -> list[str]:
        return [line for line in result.stdout.splitlines() if line.startswith("::warning::")]

    @staticmethod
    def _error(result: subprocess.CompletedProcess[str]) -> str:
        """The error annotation and what the script lists under it.

        apt's transcript is echoed before it, so only this part shows what the
        script itself held against the run.
        """
        return result.stdout.partition("::error::")[2]

    def test_clean_update_succeeds_silently(self) -> None:
        self._stub_sudo(CLEAN, 0)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("::warning::", result.stdout)
        self.assertNotIn("::error::", result.stdout)

    def test_ignored_index_download_is_not_fatal_and_is_announced(self) -> None:
        # The measured case. apt exits 100 having declared the failed indexes
        # ignored; the caller's `apt-get install` is what decides whether the
        # package it wants is resolvable.
        self._stub_sudo(CHROME_HASH_MISMATCH, 100)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout)
        (warning,) = self._warnings(result)
        self.assertIn("ignored 1 unreachable index file(s)", warning)
        # On the annotation itself: the echoed transcript names the URL too,
        # but the annotation is what the run summary shows.
        self.assertIn(CHROME_PACKAGES, warning)
        self.assertNotIn("::error::", result.stdout)

    def test_repository_skipped_after_its_release_fetch_failed_is_not_fatal(self) -> None:
        # The second measured case. apt names the one repository it could not
        # refresh and the fetch that failed; every other index was refreshed,
        # and the caller's `apt-get install` still decides whether its packages
        # are resolvable.
        self._stub_sudo(UNSIGNED_AFTER_FETCH_FAILURE, 100)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout)
        (warning,) = self._warnings(result)
        self.assertIn("ignored 1 unreachable index file(s)", warning)
        self.assertIn(MICROSOFT_RELEASE, warning)
        self.assertNotIn("::error::", result.stdout)

    def test_skipped_repository_and_ignored_index_are_both_announced(self) -> None:
        self._stub_sudo(SKIPPED_AND_IGNORED, 100)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout)
        (warning,) = self._warnings(result)
        self.assertIn("ignored 2 unreachable index file(s)", warning)
        self.assertIn(MICROSOFT_RELEASE, warning)
        self.assertIn(CHROME_PACKAGES, warning)

    def test_unsigned_repository_without_a_failed_fetch_stays_fatal(self) -> None:
        # The failed fetch is the whole excuse. Without it the script would
        # wave through a repository that dropped its signature.
        self._stub_sudo(UNSIGNED_WITHOUT_FETCH_FAILURE, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("did not report the failure as ignorable", self._error(result))

    def test_another_repository_failing_does_not_explain_an_unsigned_one(self) -> None:
        self._stub_sudo(UNSIGNED_BESIDE_ANOTHER_REPOSITORY, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("is no longer signed", self._error(result))

    def test_a_repository_without_a_release_file_stays_fatal(self) -> None:
        self._stub_sudo(NO_RELEASE_FILE, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("did not report the failure as ignorable", self._error(result))

    def test_a_real_error_alongside_a_skipped_repository_stays_fatal(self) -> None:
        self._stub_sudo(SKIPPED_PLUS_LOCK, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("Could not get lock", self._error(result))

    def test_a_download_apt_did_not_declare_ignored_stays_fatal(self) -> None:
        # A skipped repository explains its own InRelease and nothing else.
        self._stub_sudo(SKIPPED_PLUS_UNCOVERED_DOWNLOAD, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn(CHROME_PACKAGES, self._error(result))
        self.assertNotIn(MICROSOFT_RELEASE, self._error(result))

    def test_lock_conflict_stays_fatal(self) -> None:
        self._stub_sudo(LOCK_CONFLICT, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("::error::", result.stdout)
        self.assertIn("did not report the failure as ignorable", result.stdout)

    def test_a_real_error_alongside_the_ignorable_summary_stays_fatal(self) -> None:
        # Without this, the script would be a blanket swallow of exit 100
        # wearing a hash-sum-shaped excuse.
        self._stub_sudo(IGNORED_PLUS_LOCK, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("::error::", result.stdout)
        self.assertIn("beyond the ignored index downloads", result.stdout)
        self.assertIn("Could not get lock", result.stdout)

    def test_failure_without_any_diagnostic_stays_fatal(self) -> None:
        self._stub_sudo(NO_DIAGNOSTIC, 100)

        result = self._run()

        self.assertEqual(result.returncode, 100)
        self.assertIn("::error::", result.stdout)

    def test_apt_output_is_always_echoed(self) -> None:
        # The transcript is the diagnostic. Reclassifying the exit status must
        # not also hide what apt said.
        self._stub_sudo(CHROME_HASH_MISMATCH, 100)

        result = self._run()

        self.assertIn("Hash Sum mismatch", result.stdout)
        self.assertIn("Fetched 9436 kB", result.stdout)


    # Runner image sources, as shipped on ubuntu-24.04 (deb822 via the mirror
    # list) and on older images (one-line, geographic host named directly).
    def _write_source(self, name: str, text: str) -> Path:
        path = self.apt_etc / "sources.list.d" / name
        path.write_text(text)
        return path

    def test_mirror_list_source_keeps_its_failover(self) -> None:
        # The mirror list is what lets apt fall through from a failing mirror
        # to the next one; collapsing it onto one host made that host a single
        # point of failure for every apt step in CI.
        text = (
            "Types: deb\n"
            "URIs: mirror+file:/etc/apt/apt-mirrors.txt\n"
            "Suites: noble noble-updates noble-backports\n"
        )
        source = self._write_source("ubuntu.sources", text)
        self._stub_sudo(CLEAN, 0)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(source.read_text(), text)

    def test_geographic_mirror_host_is_left_alone(self) -> None:
        listed = self.apt_etc / "sources.list"
        text = (
            "deb http://azure.archive.ubuntu.com/ubuntu/ jammy main\n"
            "deb https://dl.google.com/linux/chrome/deb/ stable main\n"
        )
        listed.write_text(text)
        self._stub_sudo(CLEAN, 0)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(listed.read_text(), text)

    def test_every_mirror_wait_is_bounded(self) -> None:
        # A mirror that accepts the connection and then stalls must fail that
        # mirror instead of holding the job until its 45 minute timeout. Both
        # schemes need the bound: the image lists an http and an https mirror.
        self._stub_sudo(CLEAN, 0)

        result = self._run()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        conf = (self.apt_etc / "apt.conf.d" / "99-ci-mirror-timeout").read_text()
        self.assertEqual(
            conf,
            'Acquire::http::Timeout "30";\nAcquire::https::Timeout "30";\n',
        )

    def test_unwritable_timeout_fails_before_apt_runs(self) -> None:
        # Running apt-get update without the bound would silently reopen the
        # unbounded stall, so a failed write must stop the step.
        (self.apt_etc / "apt.conf.d").rmdir()
        self._stub_sudo(CLEAN, 0)

        result = self._run()

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not write the APT mirror timeout", result.stdout)
        self.assertNotIn("Fetched 126 kB", result.stdout)


if __name__ == "__main__":
    unittest.main()
