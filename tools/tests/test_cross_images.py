"""Tests for tools/ci/cross_images.py, the cross-rs image and cross release pins.

The release musl images broke when `cross-rs/<arch>-unknown-linux-musl:main`
moved under an unchanged tree. These tests pin what keeps that from happening
silently again: the tree's FROM lines name a digest, the refresh rewrites only
those lines and the cross pin, a malformed registry answer is refused without
writing anything, and each registry read is one bounded attempt.
"""

from __future__ import annotations

import hashlib
import io
import json
import re
import shutil
import tempfile
import unittest
import urllib.error
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

import yaml

from tools.ci import cross_images as ci

REPO = Path(__file__).resolve().parents[2]
OLD = {"x86_64": "sha256:" + "1" * 64, "aarch64": "sha256:" + "2" * 64}
NEW = {"x86_64": "sha256:" + "3" * 64, "aarch64": "sha256:" + "4" * 64}


def index(*platforms: tuple[str, str]) -> bytes:
    manifests = [
        {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:" + "a" * 64,
         "platform": {"os": os_, "architecture": arch}}
        for os_, arch in platforms
    ]
    return json.dumps({"schemaVersion": 2, "mediaType": ci.INDEX_MEDIA_TYPES[0], "manifests": manifests}).encode()


class FakeResponse:
    def __init__(self, body: bytes, headers: dict[str, str] | None = None) -> None:
        self.body, self.headers = body, headers or {}

    def read(self) -> bytes:
        return self.body

    def __enter__(self) -> "FakeResponse":
        return self

    def __exit__(self, *_exc: object) -> None:
        return None


class TreeTestCase(unittest.TestCase):
    """Runs against a scratch tree holding copies of every file refresh edits."""

    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="cross-images-"))
        self.addCleanup(shutil.rmtree, self.root)
        for relative in [ci.PIN_FILE] + [ci.dockerfile(arch) for arch in ci.ARCHES]:
            (self.root / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(REPO / relative, self.root / relative)
        self.set_digests(OLD)
        (self.root / ci.PIN_FILE).write_text(ci.PIN_TEMPLATE.format(version="0.2.5"))

    def set_digests(self, digests: dict[str, str]) -> None:
        for arch in ci.ARCHES:
            path = self.root / ci.dockerfile(arch)
            text, count = ci.from_line(arch).subn(f"FROM ghcr.io/{ci.repository(arch)}:main@{digests[arch]}", path.read_text())
            self.assertEqual(count, 1)
            path.write_text(text)

    def snapshot(self) -> dict[str, str]:
        return {p: (self.root / p).read_text() for p in [ci.PIN_FILE] + [ci.dockerfile(a) for a in ci.ARCHES]}

    def observed(self, cross: str, digests: dict[str, str]) -> Path:
        path = self.root / "observed.json"
        path.write_text(json.dumps({"cross": cross, "digests": digests}))
        return path

    def run_cli(self, *argv: str) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = ci.main(["--root", str(self.root), *argv])
        return code, out.getvalue(), err.getvalue()


class RepoPinTests(unittest.TestCase):
    def test_the_tree_pins_both_images_by_digest_and_a_cross_release(self) -> None:
        pins = ci.read_pins(REPO)
        self.assertRegex(pins.cross, r"^\d+\.\d+\.\d+$")
        for arch in ci.ARCHES:
            self.assertRegex(pins.digests[arch], r"^sha256:[0-9a-f]{64}$")

    def test_no_dockerfile_pulls_a_cross_image_by_tag_alone(self) -> None:
        # The release broke on a moving :main; every cross-rs FROM must carry a digest.
        for path in sorted((REPO / "docker").glob("Dockerfile.*")):
            for line in path.read_text().splitlines():
                if line.startswith("FROM ") and "cross-rs/" in line:
                    with self.subTest(path=path.name):
                        self.assertRegex(line, r"@sha256:[0-9a-f]{64}$")


class ReadPinsTests(TreeTestCase):
    def test_a_tag_only_from_line_is_refused(self) -> None:
        path = self.root / ci.dockerfile("aarch64")
        path.write_text(re.sub(r"@sha256:[0-9a-f]{64}", "", path.read_text()))
        with self.assertRaises(ci.PinError):
            ci.read_pins(self.root)

    def test_a_second_from_line_is_refused(self) -> None:
        path = self.root / ci.dockerfile("x86_64")
        path.write_text(path.read_text() + "FROM alpine:3.21\n")
        with self.assertRaises(ci.PinError):
            ci.read_pins(self.root)

    def test_a_from_line_for_the_other_arch_is_refused(self) -> None:
        path = self.root / ci.dockerfile("x86_64")
        path.write_text(path.read_text().replace("x86_64-unknown-linux-musl:main", "aarch64-unknown-linux-musl:main"))
        with self.assertRaises(ci.PinError):
            ci.read_pins(self.root)

    def test_a_malformed_cross_version_is_refused(self) -> None:
        (self.root / ci.PIN_FILE).write_text('[cross]\nversion = "latest"\n')
        with self.assertRaises(ci.PinError):
            ci.read_pins(self.root)

    def test_resolve_prints_the_cross_pin_for_the_action(self) -> None:
        code, out, _ = self.run_cli("resolve")
        self.assertEqual(code, 0)
        self.assertEqual(out, "version=0.2.5\n")


class RefreshTests(TreeTestCase):
    def test_moved_digests_rewrite_only_the_from_lines(self) -> None:
        before = self.snapshot()
        code, out, _ = self.run_cli("refresh", "--observed", str(self.observed("0.2.5", NEW)))
        self.assertEqual(code, 0)
        self.assertIn("changed=true", out)
        after = self.snapshot()
        self.assertEqual(after[ci.PIN_FILE], before[ci.PIN_FILE])
        for arch in ci.ARCHES:
            old_lines = before[ci.dockerfile(arch)].splitlines()
            new_lines = after[ci.dockerfile(arch)].splitlines()
            changed = [(a, b) for a, b in zip(old_lines, new_lines) if a != b]
            self.assertEqual(len(old_lines), len(new_lines))
            self.assertEqual(changed, [(
                f"FROM ghcr.io/{ci.repository(arch)}:main@{OLD[arch]}",
                f"FROM ghcr.io/{ci.repository(arch)}:main@{NEW[arch]}",
            )])
        self.assertEqual(ci.read_pins(self.root), ci.Pins("0.2.5", NEW))

    def test_a_new_cross_release_rewrites_only_the_pin_file(self) -> None:
        before = self.snapshot()
        code, _, _ = self.run_cli("refresh", "--observed", str(self.observed("0.3.0", OLD)))
        self.assertEqual(code, 0)
        after = self.snapshot()
        self.assertEqual(ci.read_pins(self.root).cross, "0.3.0")
        for arch in ci.ARCHES:
            self.assertEqual(after[ci.dockerfile(arch)], before[ci.dockerfile(arch)])

    def test_unchanged_pins_write_nothing_and_report_unchanged(self) -> None:
        before = self.snapshot()
        code, out, _ = self.run_cli("refresh", "--observed", str(self.observed("0.2.5", OLD)))
        self.assertEqual(code, 0)
        self.assertIn("changed=false", out)
        self.assertEqual(self.snapshot(), before)

    def test_a_malformed_observation_writes_nothing(self) -> None:
        before = self.snapshot()
        bad = dict(NEW, aarch64="sha256:short")
        code, _, err = self.run_cli("refresh", "--observed", str(self.observed("0.3.0", bad)))
        self.assertEqual(code, 1)
        self.assertIn("digests.aarch64", err)
        self.assertEqual(self.snapshot(), before)

    def test_the_summary_names_old_and_new_digests_and_the_proof_workflow(self) -> None:
        summary = self.root / "body.md"
        self.run_cli("refresh", "--observed", str(self.observed("0.3.0", NEW)), "--summary", str(summary))
        body = summary.read_text()
        for arch in ci.ARCHES:
            self.assertIn(OLD[arch], body)
            self.assertIn(NEW[arch], body)
        self.assertIn("| cross | 0.2.5 | 0.3.0 |", body)
        self.assertIn("musl-release-images", body)


class RegistryResponseTests(unittest.TestCase):
    def test_the_digest_is_the_sha256_of_the_index_bytes(self) -> None:
        body = index(("linux", "amd64"))
        expected = "sha256:" + hashlib.sha256(body).hexdigest()
        self.assertEqual(ci.index_digest("x86_64", body, None), expected)
        self.assertEqual(ci.index_digest("x86_64", body, expected), expected)

    def test_a_header_that_disagrees_with_the_body_is_refused(self) -> None:
        with self.assertRaises(ci.PinError):
            ci.index_digest("x86_64", index(("linux", "amd64")), "sha256:" + "0" * 64)

    def test_responses_that_are_not_an_amd64_image_index_are_refused(self) -> None:
        single = json.dumps({"mediaType": "application/vnd.oci.image.manifest.v1+json"}).encode()
        cases = {
            "not json": b"<html>rate limited</html>",
            "single manifest": single,
            "no linux/amd64 entry": index(("linux", "arm64"), ("unknown", "unknown")),
        }
        for name, body in cases.items():
            with self.subTest(name):
                with self.assertRaises(ci.PinError):
                    ci.index_digest("aarch64", body, None)

    def test_the_cross_release_tag_must_be_semver(self) -> None:
        self.assertEqual(ci.release_version(b'{"tag_name": "v0.2.5"}'), "0.2.5")
        for body in (b'{"tag_name": "nightly"}', b"{}", b"[]", b"not json"):
            with self.subTest(body=body):
                with self.assertRaises(ci.PinError):
                    ci.release_version(body)


class FetchTests(unittest.TestCase):
    """Each network read is one attempt under FETCH_TIMEOUT_SECS, and a failure is not retried."""

    def test_every_read_carries_the_timeout(self) -> None:
        body = index(("linux", "amd64"))
        responses = {
            ci.TOKEN_URL.format(repository=ci.repository("x86_64")): FakeResponse(b'{"token": "t"}'),
            ci.MANIFEST_URL.format(repository=ci.repository("x86_64")): FakeResponse(
                body, {"Docker-Content-Digest": "sha256:" + hashlib.sha256(body).hexdigest()}
            ),
        }
        calls = []

        def urlopen(request, timeout=None):
            calls.append((request.full_url, timeout, request.get_header("Authorization")))
            return responses[request.full_url]

        with mock.patch.object(ci.urllib.request, "urlopen", urlopen):
            digest = ci.observe_digest("x86_64")
        self.assertEqual(digest, "sha256:" + hashlib.sha256(body).hexdigest())
        self.assertEqual([timeout for _url, timeout, _auth in calls], [ci.FETCH_TIMEOUT_SECS] * 2)
        self.assertEqual(calls[1][2], "Bearer t")

    def test_a_failed_read_is_raised_after_one_attempt(self) -> None:
        calls = []

        def urlopen(request, timeout=None):
            calls.append(request.full_url)
            raise urllib.error.URLError("timed out")

        with mock.patch.object(ci.urllib.request, "urlopen", urlopen):
            with self.assertRaises(urllib.error.URLError):
                ci.observe_digest("aarch64")
        self.assertEqual(len(calls), 1)


class WorkflowPinTests(unittest.TestCase):
    """Workflows take cross from the pin, never from their own text."""

    ACTION = ".github/actions/install-cross/action.yml"

    def files(self) -> list[Path]:
        return sorted((REPO / ".github").rglob("*.yml"))

    def test_only_the_pin_action_installs_cross(self) -> None:
        installer = re.compile(r"^\s*tool:\s*cross\b|cargo install[^\n]*\bcross\b", re.M)
        offenders = [
            str(p.relative_to(REPO)) for p in self.files()
            if installer.search(p.read_text()) and str(p.relative_to(REPO)) != self.ACTION
        ]
        self.assertEqual(offenders, [])

    def test_the_action_installs_the_resolved_pin_and_verifies_it(self) -> None:
        steps = yaml.safe_load((REPO / self.ACTION).read_text())["runs"]["steps"]
        resolve = next(s for s in steps if s.get("id") == "pin")
        self.assertIn('"$PIN_PYTHON" tools/ci/cross_images.py resolve', resolve["run"])
        install = next(s for s in steps if str(s.get("uses", "")).startswith("taiki-e/install-action@"))
        self.assertRegex(install["uses"], r"@[0-9a-f]{40}$")
        self.assertEqual(install["with"]["tool"], "cross@${{ steps.pin.outputs.version }}")
        self.assertIn("cross --version", steps[-1]["run"])

    def test_every_cross_build_job_installs_cross_through_the_action(self) -> None:
        for path in self.files():
            jobs = (yaml.safe_load(path.read_text()) or {}).get("jobs", {})
            for name, job in jobs.items():
                steps = job.get("steps", [])
                runs = "\n".join(str(s.get("run", "")) for s in steps)
                if re.search(r"\bcross (build|run)\b", runs):
                    with self.subTest(path=str(path.relative_to(REPO)), job=name):
                        self.assertIn("./.github/actions/install-cross", [s.get("uses") for s in steps])

    def test_the_proof_workflow_has_a_timeout_and_watches_every_pinned_input(self) -> None:
        workflow = yaml.safe_load((REPO / ".github/workflows/musl-release-images.yml").read_text())
        self.assertIsNotNone(workflow["jobs"]["build"].get("timeout-minutes"))
        # PyYAML reads the bare `on:` key as True.
        paths = set(workflow[True]["pull_request"]["paths"])
        for watched in ("docker/Dockerfile.*-musl", ci.PIN_FILE, "tools/ci/install_musl_libacl.sh",
                        "tools/ci/musl-libacl.sha256", "Cross.toml"):
            self.assertIn(watched, paths)
        self.assertEqual(paths, set(workflow[True]["push"]["paths"]))


if __name__ == "__main__":
    unittest.main()
