"""Tests for the release asset contract and the workflows that enforce it.

Earlier releases were checked by counting files per type with "at least N",
so a renamed, swapped or extra asset was uploaded unnoticed; a run from a
branch could not build without publishing; a pre-release tag would have been
published as the latest release, Docker `latest` and a Homebrew formula; and
nothing checked that the tag's benchmark workflows put their files and notes
on the release. These tests pin each of those rules where it is decided.
"""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from collections import Counter
from contextlib import redirect_stdout
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "ci"))

import release_kind  # noqa: E402
import release_tag_runs  # noqa: E402
import verify_release_assets as assets  # noqa: E402

WORKFLOWS = REPO / ".github" / "workflows"
V064_ASSETS = Path(__file__).with_name("data") / "release_assets_v0.6.4.txt"


def _workflow(name: str) -> dict:
    data = yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))
    data["on"] = data.pop(True)  # YAML 1.1 reads the `on` key as a boolean
    return data


def _steps(job: dict) -> dict[str, dict]:
    return {step["name"]: step for step in job["steps"]}


def _quiet(fn, *args):
    with redirect_stdout(io.StringIO()) as out:
        code = fn(*args)
    return code, out.getvalue()


class ReleaseKindTest(unittest.TestCase):
    def test_final_and_pre_release_tags(self):
        self.assertEqual(release_kind.parse_tag("v0.6.5"), ("0.6.5", False))
        self.assertEqual(release_kind.parse_tag("v0.6.5-rc1"), ("0.6.5-rc1", True))
        self.assertEqual(release_kind.parse_tag("v1.10.0-rc12"), ("1.10.0-rc12", True))

    def test_malformed_tags_are_refused(self):
        # The owner's format is N.N.N-rcN: no dotted rc, no other pre-release names.
        for tag in ("0.6.5", "v0.6", "v0.6.5-", "v0.6.5.1", "v0.6.5 ", "release-0.6.5",
                    "v0.6.5-rc.1", "v0.6.5-rc", "v0.6.5-beta1", "v0.6.5-RC1", "v0.6.5-rc1a"):
            with self.subTest(tag=tag), self.assertRaises(release_kind.ReleaseKindError):
                release_kind.parse_tag(tag)

    def test_tag_run_publishes(self):
        kind = release_kind.resolve("tag", "v0.6.5", "0.6.5")
        self.assertEqual(kind.outputs(), {
            "version": "0.6.5", "tag": "v0.6.5", "publish": "true", "prerelease": "false"})

    def test_pre_release_tag_publishes_as_pre_release(self):
        kind = release_kind.resolve("tag", "v0.6.5-rc1", "0.6.5-rc1")
        self.assertTrue(kind.publish)
        self.assertTrue(kind.prerelease)

    def test_tag_must_equal_the_cargo_version_suffix_included(self):
        for tag, cargo in (("v0.6.5", "0.6.4"), ("v0.6.5-rc1", "0.6.5"), ("v0.6.5", "0.6.5-rc1")):
            with self.subTest(tag=tag, cargo=cargo), self.assertRaises(release_kind.ReleaseKindError):
                release_kind.resolve("tag", tag, cargo)

    def test_branch_and_pull_request_runs_are_dry_runs(self):
        # Only a tag publishes; an unset ref type (a local run) is a dry run too.
        for ref_type, ref in (("branch", "master"), ("branch", "8950/merge"), ("", "")):
            with self.subTest(ref_type=ref_type, ref=ref):
                kind = release_kind.resolve(ref_type, ref, "0.6.5")
                self.assertFalse(kind.publish)
                self.assertEqual((kind.version, kind.tag), ("0.6.5", "v0.6.5"))

    def test_main_writes_outputs_and_fails_loudly(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            out.touch()
            cargo = Path(tmp) / "Cargo.toml"
            cargo.write_text('[workspace.package]\nversion = "0.6.5"\n')
            code, _ = _quiet(release_kind.main, ["--ref-type", "tag", "--ref-name", "v0.6.5-rc1",
                                                 "--cargo-toml", str(cargo), "--output", str(out)])
            self.assertEqual(code, 1)
            self.assertEqual(out.read_text(), "")
            code, _ = _quiet(release_kind.main, ["--ref-type", "tag", "--ref-name", "v0.6.5",
                                                 "--cargo-toml", str(cargo), "--output", str(out)])
            self.assertEqual(code, 0)
            self.assertIn("publish=true\n", out.read_text())

    def test_reads_the_workspace_version(self):
        version = release_kind.cargo_version(REPO / "Cargo.toml")
        release_kind.parse_tag(f"v{version}")


class ManifestTest(unittest.TestCase):
    def test_build_set_reproduces_v064(self):
        published = {line for line in V064_ASSETS.read_text().splitlines()
                     if line and not line.startswith("#")}
        v064_build = {name for name in published if not name.startswith("benchmark")}
        self.assertEqual(assets.expected_assets("0.6.4", (assets.BUILD,)), v064_build)
        self.assertEqual(len(v064_build), 38)

    def test_post_tag_set_is_every_benchmark_file(self):
        post_tag = assets.expected_assets("0.6.4", (assets.POST_TAG,))
        self.assertEqual(post_tag, {"benchmark.png", "benchmark_results.json",
                                    "benchmark_transport.json", "benchmark_report.md",
                                    "criterion_output.txt"})

    def test_every_build_asset_carries_the_version(self):
        self.assertNotIn("0.0.0", "".join(assets.expected_assets("0.0.0", (assets.POST_TAG,))))
        for name in assets.expected_assets("9.9.9", (assets.BUILD,)):
            self.assertIn("9.9.9", name)

    def test_names_are_unique(self):
        lines = [line.strip() for line in assets.MANIFEST.read_text().splitlines()
                 if line.strip() and not line.startswith(("#", "["))]
        self.assertEqual(len(lines), len(set(lines)))
        self.assertEqual(len(lines), 43)

    def test_asset_outside_a_section_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "m.txt"
            manifest.write_text("oc-rsync-{VERSION}.zip\n")
            with self.assertRaises(ValueError):
                assets.expected_assets("1.0.0", (assets.BUILD,), manifest)


class BuildCheckTest(unittest.TestCase):
    def setUp(self):
        self.expected = assets.expected_assets("0.6.5", (assets.BUILD,))

    def test_exact_set_passes(self):
        self.assertEqual(assets.compare(self.expected, Counter(self.expected)), [])

    def test_missing_extra_duplicate_and_swapped_assets_fail(self):
        built = Counter(self.expected)
        built.pop("oc-rsync-0.6.5-linux-x86_64-musl-openssl.tar.gz")
        built["oc-rsync-0.6.5-linux-x86_64-musl-openssl-quic.tar.gz"] += 1
        built["oc-rsync_0.6.5-1_amd64.deb"] += 1
        errors = assets.compare(self.expected, built)
        self.assertEqual(errors, [
            "missing release asset: oc-rsync-0.6.5-linux-x86_64-musl-openssl.tar.gz",
            "unexpected release asset: oc-rsync-0.6.5-linux-x86_64-musl-openssl-quic.tar.gz",
            "release asset present 2 times: oc-rsync_0.6.5-1_amd64.deb",
        ])

    def test_main_reads_nested_artifact_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for i, name in enumerate(sorted(self.expected)):
                (root / f"dist-{i % 4}").mkdir(exist_ok=True)
                (root / f"dist-{i % 4}" / name).touch()
            (root / "dist-0" / "SHA256SUMS").touch()  # not a published suffix
            self.assertEqual(_quiet(assets.main, ["build", "--version", "0.6.5", "--dir", tmp])[0], 0)
            (root / "dist-1" / "oc-rsync-0.6.5-extra.zip").touch()
            self.assertEqual(_quiet(assets.main, ["build", "--version", "0.6.5", "--dir", tmp])[0], 1)
            self.assertEqual(_quiet(assets.main, ["build", "--version", "0.6.5",
                                                  "--dir", str(root / "absent")])[0], 2)


class PublishedCheckTest(unittest.TestCase):
    def release(self, tag="v0.6.5", **override):
        version, prerelease = release_kind.parse_tag(tag)
        names = assets.expected_assets(version, (assets.BUILD, assets.POST_TAG))
        release = {
            "assets": [{"name": name} for name in sorted(names)],
            "body": "## oc-rsync\n\n---\n\n## Benchmark Results\n...\n## Criterion Microbenchmarks\n...",
            "isPrerelease": prerelease,
        }
        release.update(override)
        return release

    def test_complete_release_passes(self):
        self.assertEqual(assets.check_published("v0.6.5", self.release()), [])
        self.assertEqual(assets.check_published("v0.6.5-rc1", self.release("v0.6.5-rc1")), [])

    def test_missing_benchmark_file_fails(self):
        release = self.release()
        release["assets"] = [a for a in release["assets"] if a["name"] != "criterion_output.txt"]
        self.assertEqual(assets.check_published("v0.6.5", release),
                         ["missing release asset: criterion_output.txt"])

    def test_benchmark_section_missing_or_repeated_fails(self):
        body = "## Benchmark Results\n## Benchmark Results\n"
        self.assertEqual(assets.check_published("v0.6.5", self.release(body=body)), [
            "release notes carry '## Benchmark Results' 2 times, expected once",
            "release notes carry '## Criterion Microbenchmarks' 0 times, expected once",
        ])

    def test_pre_release_flag_must_follow_the_tag(self):
        self.assertEqual(assets.check_published("v0.6.5-rc1", self.release("v0.6.5-rc1", isPrerelease=False)),
                         ["v0.6.5-rc1 must be published as a pre-release"])
        self.assertEqual(assets.check_published("v0.6.5", self.release(isPrerelease=True)),
                         ["v0.6.5 must be published as a full release"])

    def test_main_published(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "release.json"
            path.write_text(json.dumps(self.release()))
            self.assertEqual(_quiet(assets.main, ["published", "--tag", "v0.6.5",
                                                  "--release-json", str(path)])[0], 0)
            path.write_text(json.dumps(self.release(isPrerelease=True)))
            self.assertEqual(_quiet(assets.main, ["published", "--tag", "v0.6.5",
                                                  "--release-json", str(path)])[0], 1)
            self.assertEqual(_quiet(assets.main, ["published", "--tag", "0.6.5",
                                                  "--release-json", str(path)])[0], 2)


class TagRunsTest(unittest.TestCase):
    SHA = "a" * 40

    def run_(self, name, status="completed", conclusion="success", created="2026-12-02T10:00:00Z",
             sha=SHA, event="push"):
        return {"workflowName": name, "status": status, "conclusion": conclusion,
                "createdAt": created, "headSha": sha, "event": event}

    def all_success(self):
        return [self.run_(name) for name in release_tag_runs.TAG_WORKFLOWS]

    def test_ready_only_when_all_three_succeeded(self):
        self.assertEqual(release_tag_runs.readiness(self.all_success(), self.SHA), (True, []))

    def test_running_workflow_means_not_ready_without_error(self):
        runs = self.all_success()
        runs[1] = self.run_("Benchmark", status="in_progress", conclusion="")
        self.assertEqual(release_tag_runs.readiness(runs, self.SHA), (False, []))

    def test_failed_or_cancelled_workflow_fails_by_name(self):
        runs = self.all_success()
        runs[2] = self.run_("Criterion Benchmarks", conclusion="cancelled")
        self.assertEqual(release_tag_runs.readiness(runs, self.SHA), (False, [
            "Criterion Benchmarks concluded cancelled: the release is incomplete"]))

    def test_missing_workflow_fails(self):
        ready, errors = release_tag_runs.readiness(self.all_success()[:2], self.SHA)
        self.assertFalse(ready)
        self.assertEqual(errors, [f"Criterion Benchmarks has no run for {self.SHA}"])

    def test_newest_run_of_the_tag_commit_decides(self):
        # The list order must not matter: an older failed attempt comes first.
        runs = [self.run_("Benchmark", conclusion="failure", created="2026-12-01T10:00:00Z")] + self.all_success() + [
            self.run_("Benchmark", conclusion="failure", created="2026-12-03T10:00:00Z", sha="b" * 40),
            self.run_("Benchmark", conclusion="failure", created="2026-12-03T10:00:00Z", event="workflow_dispatch"),
        ]
        self.assertEqual(release_tag_runs.readiness(runs, self.SHA), (True, []))

    def test_main_writes_ready_and_fails_on_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            runs, out = Path(tmp) / "runs.json", Path(tmp) / "out"
            runs.write_text(json.dumps(self.all_success()))
            args = ["--runs-json", str(runs), "--head-sha", self.SHA, "--output", str(out)]
            self.assertEqual(_quiet(release_tag_runs.main, args)[0], 0)
            self.assertEqual(out.read_text(), "ready=true\n")
            runs.write_text(json.dumps(self.all_success()[:1]))
            self.assertEqual(_quiet(release_tag_runs.main, args)[0], 1)
            self.assertEqual(out.read_text(), "ready=true\nready=false\n")


class ReleaseCrossWiringTest(unittest.TestCase):
    PUBLISH = "needs.validate-version.outputs.publish == 'true'"
    FINAL = "needs.validate-version.outputs.prerelease == 'false'"

    @classmethod
    def setUpClass(cls):
        cls.wf = _workflow("release-cross.yml")
        cls.jobs = cls.wf["jobs"]

    def test_tag_runs_publish_and_pull_requests_dry_run(self):
        self.assertIn("tags", self.wf["on"]["push"])
        paths = self.wf["on"]["pull_request"]["paths"]
        for path in ("tools/ci/release_kind.py", "tools/ci/release_assets.txt",
                     "tools/ci/verify_release_assets.py", ".github/workflows/release-cross.yml",
                     "packaging/**", "Cross.toml"):
            self.assertIn(path, paths)

    def test_validate_version_classifies_through_release_kind(self):
        job = self.jobs["validate-version"]
        self.assertEqual(set(job["outputs"]), {"version", "tag", "publish", "prerelease"})
        self.assertEqual(_steps(job)["Classify the run"]["run"], "python3 tools/ci/release_kind.py")

    def test_build_check_compares_names(self):
        job = self.jobs["release-artifacts"]
        run = _steps(job)["Verify artifacts"]["run"]
        self.assertIn("tools/ci/verify_release_assets.py build", run)
        sparse = job["steps"][0]["with"]["sparse-checkout"].split()
        for path in sparse:
            self.assertTrue((REPO / path).is_file(), path)
        self.assertIn("tools/ci/release_kind.py", sparse)

    def test_every_side_effect_is_gated_on_publish(self):
        upload = _steps(self.jobs["release-artifacts"])["Upload to GitHub Release"]
        self.assertEqual(upload["if"], self.PUBLISH)
        self.assertEqual(upload["with"]["prerelease"], "${{ needs.validate-version.outputs.prerelease == 'true' }}")
        self.assertIn("'false'", upload["with"]["make_latest"])
        docker = _steps(self.jobs["docker"])
        self.assertEqual(docker["Log in to GHCR"]["if"], self.PUBLISH)
        build = docker["Build and push"]["with"]
        self.assertEqual(build["push"], "${{ " + self.PUBLISH + " }}")
        latest = [tag for tag in build["tags"].splitlines() if "latest" in tag]
        self.assertEqual(len(latest), 1)
        self.assertIn(self.FINAL, latest[0])
        # A release candidate publishes too: its keg-only oc-rsync-rc formula
        # (tools/ci/brew_formula.py decides which formulas a tag writes).
        for name in ("Commit and push formula branch", "Create pull request"):
            self.assertEqual(_steps(self.jobs["brew-formula"])[name]["if"], self.PUBLISH)

    def test_no_ungated_publishing_step_anywhere(self):
        markers = ("git push", "gh pr create", "gh release", "docker/login-action",
                   "action-gh-release", "docker push")
        for job_name, job in self.jobs.items():
            for step in job["steps"]:
                text = f"{step.get('uses', '')}\n{step.get('run', '')}"
                if any(marker in text for marker in markers):
                    with self.subTest(job=job_name, step=step["name"]):
                        self.assertIn(self.PUBLISH, step.get("if", ""))

    def test_write_permissions_only_on_publishing_jobs(self):
        self.assertEqual(self.wf["permissions"], {"contents": "read"})
        writers = {name for name, job in self.jobs.items()
                   if "write" in (job.get("permissions") or {}).values()}
        self.assertEqual(writers, {"release-artifacts", "brew-formula", "docker"})


class ReleaseVerifyWiringTest(unittest.TestCase):
    def test_runs_after_each_tag_workflow(self):
        wf = _workflow("release-verify.yml")
        triggers = wf["on"]["workflow_run"]["workflows"]
        self.assertEqual(tuple(triggers), release_tag_runs.TAG_WORKFLOWS)
        names = {_workflow(f)["name"] for f in ("release-cross.yml", "benchmark.yml", "benchmark-release.yml")}
        self.assertEqual(names, set(triggers))
        self.assertEqual(wf["jobs"]["published"]["if"], "needs.tag-runs.outputs.ready == 'true'")
        run = _steps(wf["jobs"]["published"])["Verify the published release"]["run"]
        self.assertIn("verify_release_assets.py published", run)
        self.assertNotIn("write", json.dumps(wf["permissions"]))

    def test_benchmark_workflows_append_the_checked_headings(self):
        # benchmark.yml appends benchmark_report.md, whose renderer prints the heading.
        producers = (REPO / ".github" / "scripts" / "benchmark_report.py", WORKFLOWS / "benchmark-release.yml")
        for producer, heading in zip(producers, assets.BENCHMARK_SECTIONS):
            with self.subTest(producer=producer.name):
                self.assertIn(heading, producer.read_text(encoding="utf-8"))

    def test_benchmark_workflows_upload_every_post_tag_asset(self):
        text = "".join((WORKFLOWS / f).read_text(encoding="utf-8")
                       for f in ("benchmark.yml", "benchmark-release.yml"))
        uploads = " ".join(line for line in text.splitlines() if "gh release upload" in line)
        for name in assets.expected_assets("0", (assets.POST_TAG,)):
            self.assertIn(name, uploads)


if __name__ == "__main__":
    unittest.main()
