#!/usr/bin/env python3
"""Report which files a branch would conflict on when merged into a base.

Uses `git merge-tree --write-tree`, so nothing is checked out and no worktree
changes.  `--hunks` prints each conflicted file's marker regions, read from the
merge result tree.

    python3 tools/ci_diag/branch_conflicts.py origin/master feature/x feature/y
    python3 tools/ci_diag/branch_conflicts.py --hunks origin/master feature/x
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass


@dataclass(frozen=True)
class MergeResult:
    tree: str
    conflicts: tuple[str, ...]


def git(args: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["git", *args], capture_output=True, text=True)


def parse_merge_tree(stdout: str) -> MergeResult:
    """`git merge-tree --write-tree --name-only` output: tree id, then conflicted paths."""
    head, _, rest = stdout.partition("\n")
    paths = []
    for line in rest.splitlines():
        if not line:
            break  # a blank line separates the paths from the informational messages
        paths.append(line)
    return MergeResult(head.strip(), tuple(dict.fromkeys(paths)))


def conflict_hunks(text: str) -> list[str]:
    """The lines from each `<<<<<<<` marker through its `>>>>>>>` marker."""
    out, inside = [], False
    for line in text.splitlines():
        if line.startswith("<<<<<<<"):
            inside = True
        if inside:
            out.append(line)
        if line.startswith(">>>>>>>"):
            inside = False
    return out


def merge(base: str, branch: str) -> MergeResult:
    done = git(["merge-tree", "--write-tree", "--name-only", base, branch])
    if done.returncode not in (0, 1):  # 1 means the merge has conflicts
        raise SystemExit(f"error: merge-tree {base} {branch}: {done.stderr.strip()}")
    return parse_merge_tree(done.stdout)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hunks", action="store_true", help="print the conflict marker regions")
    parser.add_argument("base")
    parser.add_argument("branches", nargs="+")
    args = parser.parse_args(argv)

    conflicted = 0
    for branch in args.branches:
        result = merge(args.base, branch)
        print(f"{branch}: {'clean' if not result.conflicts else f'{len(result.conflicts)} conflicted'}")
        conflicted += bool(result.conflicts)
        for path in result.conflicts:
            print(f"  {path}")
            if args.hunks:
                for line in conflict_hunks(git(["cat-file", "-p", f"{result.tree}:{path}"]).stdout):
                    print(f"    {line}")
    return 1 if conflicted else 0


if __name__ == "__main__":
    sys.exit(main())
