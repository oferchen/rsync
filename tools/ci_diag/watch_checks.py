#!/usr/bin/env python3
"""Poll pull requests until no check is pending, printing each new failure once.

Exits 0 when every check passed, 1 if any failed.  `--timeout` bounds the wait
(exit 2 when it expires) so the watcher never hangs.

    python3 tools/ci_diag/watch_checks.py 8934 8935 --interval 60 --timeout 7200
"""

from __future__ import annotations

import argparse
import sys
import time
from collections.abc import Callable, Sequence

if __package__ in (None, ""):
    sys.path.insert(0, str(__import__("pathlib").Path(__file__).resolve().parents[2]))
from tools.ci_diag import gh
from tools.ci_diag.pr_status import check_state

Snapshot = dict[tuple[int, str], str]  # (pr, check name) -> pass / fail / pending


def snapshot(numbers: Sequence[int]) -> Snapshot:
    states: Snapshot = {}
    for number in numbers:
        pr = gh.gh_json(["pr", "view", str(number), "--repo", gh.repo(), "--json", "statusCheckRollup"])
        for check in pr["statusCheckRollup"] or []:
            states[(number, check.get("name") or check.get("context") or "?")] = check_state(check)
    return states


def new_failures(seen: set[tuple[int, str]], states: Snapshot) -> list[tuple[int, str]]:
    fresh = sorted(key for key, state in states.items() if state == "fail" and key not in seen)
    seen.update(fresh)
    return fresh


def watch(numbers: Sequence[int], interval: float, timeout: float,
          poll: Callable[[Sequence[int]], Snapshot] = snapshot,
          sleep: Callable[[float], None] = time.sleep,
          clock: Callable[[], float] = time.monotonic) -> int:
    deadline = clock() + timeout
    seen: set[tuple[int, str]] = set()
    while True:
        states = poll(numbers)
        for number, name in new_failures(seen, states):
            print(f"#{number} FAIL {name}", flush=True)
        if states and "pending" not in states.values():
            return 1 if seen else 0
        if clock() >= deadline:
            print(f"timed out with {sum(s == 'pending' for s in states.values())} checks pending")
            return 2
        sleep(interval)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("prs", type=int, nargs="+")
    parser.add_argument("--interval", type=float, default=60.0, help="seconds between polls")
    parser.add_argument("--timeout", type=float, default=4 * 3600.0, help="give up after this many seconds")
    args = parser.parse_args(argv)
    return watch(args.prs, args.interval, args.timeout)


if __name__ == "__main__":
    sys.exit(main())
