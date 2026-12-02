"""Benchmark sections survive every order in which the tag workflows write the notes.

v0.6.4 lost its "## Benchmark Results" section because Release-cross rewrote
the body after Benchmark had appended it. These tests pin the three rules that
prevent that: an append replaces its own section, Release-cross keeps the
sections it finds, and an append waits while Release-cross is still running.
"""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "ci"))

import release_notes  # noqa: E402
import verify_release_assets  # noqa: E402

TEMPLATE = "## oc-rsync 0.6.5\n\n### Install\n\nbrew install oc-rsync\n"
BENCH = "## Benchmark Results\n\n### Highlights\n\n---\n\n| a | b |\n|---|---|\n"
CRIT = "## Criterion Microbenchmarks\n\nchecksums time: 1 ns\n"


def count(body: str, heading: str) -> int:
    return body.splitlines().count(heading)


class AppendTests(unittest.TestCase):
    def test_append_adds_the_section_after_a_rule(self) -> None:
        body = release_notes.append(TEMPLATE, BENCH)
        self.assertTrue(body.startswith(TEMPLATE.rstrip() + "\n\n---\n\n## Benchmark Results"))

    def test_a_rerun_replaces_the_section_instead_of_duplicating_it(self) -> None:
        once = release_notes.append(TEMPLATE, BENCH)
        twice = release_notes.append(once, BENCH.replace("| a | b |", "| c | d |"))
        self.assertEqual(count(twice, "## Benchmark Results"), 1)
        self.assertIn("| c | d |", twice)
        self.assertNotIn("| a | b |", twice)

    def test_appends_in_either_order_give_the_same_body(self) -> None:
        bench_first = release_notes.append(release_notes.append(TEMPLATE, BENCH), CRIT)
        crit_first = release_notes.append(release_notes.append(TEMPLATE, CRIT), BENCH)
        self.assertEqual(bench_first, crit_first)

    def test_rules_and_subheadings_inside_a_section_stay_in_it(self) -> None:
        body = release_notes.append(release_notes.append(TEMPLATE, BENCH), CRIT)
        _, sections = release_notes.split_sections(body)
        self.assertEqual(sections["## Benchmark Results"], BENCH.strip())

    def test_a_section_under_an_unknown_heading_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            release_notes.append(TEMPLATE, "## Something Else\n")


class CarryTests(unittest.TestCase):
    def test_release_cross_keeps_sections_appended_before_it(self) -> None:
        published = release_notes.append(release_notes.append(TEMPLATE, BENCH), CRIT)
        rerendered = release_notes.carry(TEMPLATE.replace("brew", "brew-new"), published)
        self.assertIn("brew-new", rerendered)
        for heading in release_notes.BENCHMARK_SECTIONS:
            self.assertEqual(count(rerendered, heading), 1, heading)

    def test_carry_onto_a_body_without_sections_is_the_template(self) -> None:
        self.assertEqual(release_notes.carry(TEMPLATE, ""), TEMPLATE)

    def test_the_verifier_checks_the_headings_this_script_writes(self) -> None:
        self.assertIs(verify_release_assets.BENCHMARK_SECTIONS, release_notes.BENCHMARK_SECTIONS)


def run(status: str, created: str = "2026-12-02T10:00:00Z", sha: str = "abc") -> dict:
    return {"workflowName": "Release-cross", "event": "push", "headSha": sha,
            "status": status, "conclusion": "success" if status == "completed" else "",
            "createdAt": created}


class ReleaseCrossStateTests(unittest.TestCase):
    def test_running(self) -> None:
        self.assertEqual(release_notes.release_cross_state([run("in_progress")], "abc"), "running")

    def test_queued_counts_as_running(self) -> None:
        self.assertEqual(release_notes.release_cross_state([run("queued")], "abc"), "running")

    def test_done(self) -> None:
        self.assertEqual(release_notes.release_cross_state([run("completed")], "abc"), "done")

    def test_the_newest_run_decides(self) -> None:
        runs = [run("completed"), run("in_progress", created="2026-12-02T11:00:00Z")]
        self.assertEqual(release_notes.release_cross_state(runs, "abc"), "running")

    def test_runs_for_another_commit_are_ignored(self) -> None:
        self.assertEqual(release_notes.release_cross_state([run("in_progress", sha="old")], "abc"),
                         "absent")


def steps(workflow: str, job: str) -> list[dict]:
    data = yaml.safe_load((ROOT / ".github" / "workflows" / workflow).read_text(encoding="utf-8"))
    return data["jobs"][job]["steps"]


def code(step: dict) -> str:
    return "\n".join(l for l in step.get("run", "").splitlines() if not l.strip().startswith("#"))


class WorkflowTests(unittest.TestCase):
    def test_release_cross_carries_sections_right_before_publishing(self) -> None:
        names = [s.get("name") for s in steps("release-cross.yml", "release-artifacts")]
        upload = names.index("Upload to GitHub Release")
        carry = steps("release-cross.yml", "release-artifacts")[upload - 1]
        self.assertIn("release_notes.py carry", code(carry))

    def test_both_benchmark_workflows_write_notes_through_the_shared_action(self) -> None:
        for workflow, job in (("benchmark.yml", "publish-release-notes"),
                              ("benchmark-release.yml", "publish")):
            job_steps = steps(workflow, job)
            uses = [s.get("uses") for s in job_steps]
            self.assertIn("./.github/actions/release-notes-section", uses, workflow)
            for step in job_steps:
                self.assertNotIn("gh release edit", code(step), f"{workflow}: {step.get('name')}")
