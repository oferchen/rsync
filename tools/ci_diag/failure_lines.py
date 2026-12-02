#!/usr/bin/env python3
"""Print the lines that explain each failed CI job.

For every failed job of the given pull requests, runs or job ids, prints the
error lines (test failures, panics, compiler errors, timeouts, cargo-deny
advisories), the context after the first panic, or, when nothing matched, the
lines before the step's exit code.

    python3 tools/ci_diag/failure_lines.py --pr 8934
    python3 tools/ci_diag/failure_lines.py --run 46069879176
    python3 tools/ci_diag/failure_lines.py --job 140768625758
"""

from __future__ import annotations

import argparse
import re
import sys
from collections.abc import Iterable, Sequence

if __package__ in (None, ""):
    sys.path.insert(0, str(__import__("pathlib").Path(__file__).resolve().parents[2]))
from tools.ci_diag import gh

KEY_LINE = re.compile(
    r"FAIL \[|TIMEOUT|SIGSEGV|SIGABRT|panicked at|^error(\[|:)|Error:|Diff in |failed to |assertion"
    r"|error\[vulnerability\]"
)
# cargo-deny prints these fields under an advisory; elsewhere (`Version:` in the
# runner banner) they are noise.
ADVISORY_FIELD = re.compile(r"^\s*(ID|Crate|Version|Solution|Title):")
NOISE = re.compile(r"^warning:|##\[group\]")
EXIT_LINE = "Process completed with exit code"
PANIC_CONTEXT = 6
EXIT_CONTEXT = 12
MAX_KEY_LINES = 20


def step_output(lines: Sequence[str]) -> list[str]:
    """`lines` without the `##[group]Run` blocks, which echo each step's script
    and environment, so an `::error::` in a script's source is not taken for output."""
    out, in_script = [], False
    for line in lines:
        if line.startswith("##[group]Run "):
            in_script = True
        elif in_script and line.startswith("##[endgroup]"):
            in_script = False
        elif not in_script:
            out.append(line)
    return out


def explain(lines: Sequence[str]) -> list[str]:
    """The lines worth reading in one failed job's log."""
    lines = step_output(lines)
    key, in_advisory = [], False
    for line in lines:
        if NOISE.search(line):
            continue
        if KEY_LINE.search(line):
            key.append(line)
            in_advisory = "error[vulnerability]" in line
        elif in_advisory and ADVISORY_FIELD.search(line):
            key.append(line)
    key = key[:MAX_KEY_LINES]
    panic = next((i for i, line in enumerate(lines) if "panicked at" in line), None)
    if panic is not None:
        context = lines[panic + 1 : panic + 1 + PANIC_CONTEXT]
        return key + ["--- after the first panic:"] + list(context)
    if key:
        return key
    end = next((i for i, line in enumerate(lines) if EXIT_LINE in line), len(lines))
    return ["--- no error line matched; the lines before the exit:"] + list(lines[max(0, end - EXIT_CONTEXT) : end + 1])


def failed_jobs_of_pr(number: int) -> Iterable[tuple[str, str]]:
    for check in gh.gh_json(["pr", "checks", str(number), "--repo", gh.repo(), "--json", "name,bucket,link"]):
        if check["bucket"] == "fail" and "/job/" in check["link"]:
            yield check["name"], check["link"].rsplit("/", 1)[-1]


def failed_jobs_of_run(run_id: int) -> Iterable[tuple[str, str]]:
    for job in gh.api(f"actions/runs/{run_id}/jobs?per_page=100")["jobs"]:
        if job["conclusion"] in ("failure", "timed_out"):
            yield job["name"], str(job["id"])


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pr", type=int, action="append", default=[])
    parser.add_argument("--run", type=int, action="append", default=[])
    parser.add_argument("--job", action="append", default=[])
    args = parser.parse_args(argv)
    if not (args.pr or args.run or args.job):
        parser.error("give at least one --pr, --run or --job")

    jobs = [(f"job {job}", job) for job in args.job]
    for number in args.pr:
        jobs += [(f"#{number} {name}", job) for name, job in failed_jobs_of_pr(number)]
    for run_id in args.run:
        jobs += [(f"run {run_id} {name}", job) for name, job in failed_jobs_of_run(run_id)]
    if not jobs:
        print("no failed jobs")
    for label, job in jobs:
        print(f"===== {label} (job {job})")
        for line in explain(gh.job_log(job)):
            print(f"  {line}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
