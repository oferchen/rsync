#!/usr/bin/env python3
"""Decide whether every workflow a release tag starts has finished.

A release is complete only when Release-cross (binaries and packages),
Benchmark and Criterion Benchmarks (benchmark files and notes) have all
succeeded on the tag. Release-verify runs once per completed workflow; this
says whether the run it is in is the one that may check the release: it
writes ready=false while any of the three is still running, ready=true once
all have succeeded, and fails when the newest run of any of them did not
succeed, naming it.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

TAG_WORKFLOWS = ("Release-cross", "Benchmark", "Criterion Benchmarks")


def latest_runs(runs: list[dict], head_sha: str) -> dict[str, dict]:
    """The newest tag-push run of each release workflow for `head_sha`."""
    latest: dict[str, dict] = {}
    for run in runs:
        name = run["workflowName"]
        if name not in TAG_WORKFLOWS or run["event"] != "push" or run["headSha"] != head_sha:
            continue
        if name not in latest or run["createdAt"] > latest[name]["createdAt"]:
            latest[name] = run
    return latest


def readiness(runs: list[dict], head_sha: str) -> tuple[bool, list[str]]:
    """(ready, errors) for the tag's workflows."""
    latest = latest_runs(runs, head_sha)
    errors = [f"{name} has no run for {head_sha}" for name in TAG_WORKFLOWS if name not in latest]
    pending = False
    for name in TAG_WORKFLOWS:
        run = latest.get(name)
        if run is None:
            continue
        if run["status"] != "completed":
            pending = True
        elif run["conclusion"] != "success":
            errors.append(f"{name} concluded {run['conclusion']}: the release is incomplete")
    return not pending and not errors, errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--runs-json", type=Path, required=True,
                        help="gh run list --json workflowName,event,headSha,status,conclusion,createdAt")
    parser.add_argument("--head-sha", required=True)
    parser.add_argument("--output", type=Path, default=os.environ.get("GITHUB_OUTPUT"))
    args = parser.parse_args(argv)
    if args.output is None:
        parser.error("--output is required outside GitHub Actions")

    ready, errors = readiness(json.loads(args.runs_json.read_text(encoding="utf-8")), args.head_sha)
    for error in errors:
        print(f"::error::{error}")
    with args.output.open("a", encoding="utf-8") as out:
        out.write(f"ready={str(ready).lower()}\n")
    if errors:
        return 1
    print("all release workflows succeeded" if ready else "release workflows still running")
    return 0


if __name__ == "__main__":
    sys.exit(main())
