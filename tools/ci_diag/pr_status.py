#!/usr/bin/env python3
"""One line per open pull request: mergeability and check tallies.

Uses a single `gh pr list` call with `statusCheckRollup`, so it is cheap
enough to run in a loop.  Failed check names are listed under their PR.

    python3 tools/ci_diag/pr_status.py
    python3 tools/ci_diag/pr_status.py --base master --limit 50
"""

from __future__ import annotations

import argparse
import sys
from collections import Counter
from collections.abc import Sequence
from typing import Any

if __package__ in (None, ""):
    sys.path.insert(0, str(__import__("pathlib").Path(__file__).resolve().parents[2]))
from tools.ci_diag import gh

FAILED = {"FAILURE", "TIMED_OUT", "CANCELLED", "ERROR", "STARTUP_FAILURE", "ACTION_REQUIRED"}
PASSED = {"SUCCESS", "NEUTRAL", "SKIPPED"}


def check_state(check: dict[str, Any]) -> str:
    """Collapse a CheckRun or StatusContext into pass, fail or pending."""
    value = (check.get("conclusion") or check.get("state") or "").upper()
    if value in FAILED:
        return "fail"
    if value in PASSED:
        return "pass"
    return "pending"


def tally(rollup: Sequence[dict[str, Any]]) -> tuple[Counter, list[str]]:
    counts: Counter = Counter()
    failed = []
    for check in rollup:
        state = check_state(check)
        counts[state] += 1
        if state == "fail":
            failed.append(check.get("name") or check.get("context") or "?")
    return counts, sorted(failed)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", help="only PRs into this branch")
    parser.add_argument("--limit", type=int, default=30)
    args = parser.parse_args(argv)

    query = ["pr", "list", "--repo", gh.repo(), "--state", "open", "--limit", str(args.limit),
             "--json", "number,title,mergeable,headRefOid,statusCheckRollup"]
    if args.base:
        query += ["--base", args.base]
    prs = gh.gh_json(query)
    if not prs:
        print("no open pull requests")
    for pr in prs:
        counts, failed = tally(pr["statusCheckRollup"] or [])
        print(f"#{pr['number']} {pr['headRefOid'][:10]} {pr['mergeable']:11} "
              f"pass={counts['pass']} fail={counts['fail']} pending={counts['pending']}  {pr['title']}")
        for name in failed:
            print(f"    FAIL {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
