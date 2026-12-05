#!/usr/bin/env python3
"""Mutation check: prove that named tests fail when a fix is reverted.

A spec file lists mutants.  Each replaces one exact, unique text anchor in a
source file; the tool runs nextest, records whether the tests caught it, and
restores the file's original bytes (never `git checkout`, which would drop
uncommitted work).  A baseline run must pass first, or a kill proves nothing.

Spec (TOML):

    nextest = ["-p", "daemon", "-E", "test(/posix_path/)"]   # default for every mutant

    [[mutant]]
    name = "empty outer is not rooted"
    file = "crates/daemon/src/posix_path.rs"
    old = 'if outer.is_empty() { "/" } else { outer }'
    new = 'outer'
    # nextest = [...]   optional per-mutant override

Exit status 0 only when every mutant is KILLED.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tomllib
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# cargo-nextest exit codes: 100 = a test failed, 101 = the build failed.
NEXTEST_TEST_FAILED = 100
NEXTEST_BUILD_FAILED = 101


@dataclass(frozen=True)
class Mutant:
    name: str
    file: Path
    old: str
    new: str
    nextest: tuple[str, ...]


class SpecError(ValueError):
    pass


def load_spec(path: Path, root: Path = ROOT) -> list[Mutant]:
    spec = tomllib.loads(path.read_text())
    default = tuple(spec.get("nextest", ()))
    mutants = []
    for entry in spec.get("mutant", []):
        missing = {"name", "file", "old", "new"} - entry.keys()
        if missing:
            raise SpecError(f"mutant {entry.get('name', '?')!r} lacks {sorted(missing)}")
        args = tuple(entry.get("nextest", default))
        if not args:
            raise SpecError(f"mutant {entry['name']!r} has no nextest arguments")
        mutants.append(Mutant(entry["name"], root / entry["file"], entry["old"], entry["new"], args))
    if not mutants:
        raise SpecError(f"{path} defines no [[mutant]]")
    return mutants


def apply(mutant: Mutant, original: str) -> str:
    count = original.count(mutant.old)
    if count != 1:
        raise SpecError(f"{mutant.name}: anchor matches {count} times in {mutant.file}, need exactly 1")
    return original.replace(mutant.old, mutant.new)


def verdict(rc: int) -> str:
    if rc == 0:
        return "SURVIVED"
    if rc == NEXTEST_TEST_FAILED:
        return "KILLED"
    if rc == NEXTEST_BUILD_FAILED:
        return "BUILD-FAILED"
    return f"ERROR(exit {rc})"


def run_mutants(mutants: Sequence[Mutant], run: Callable[[Sequence[str]], int]) -> dict[str, str]:
    """Apply, test and restore each mutant in turn; the source is restored even on error."""
    results = {}
    for mutant in mutants:
        original = mutant.file.read_text()
        mutated = apply(mutant, original)
        try:
            mutant.file.write_text(mutated)
            results[mutant.name] = verdict(run(mutant.nextest))
        finally:
            mutant.file.write_text(original)
        print(f"{results[mutant.name]:12} {mutant.name}", flush=True)
    return results


def run_child(argv: Sequence[str], cwd: Path = ROOT) -> int:
    """Run one test command against the mutated tree, writing no Python bytecode.

    Python trusts a cached .pyc whose recorded source size and whole-second
    mtime still match. A same-length mutant restored within the same second
    would leave behind a .pyc of the mutant that every later normal run loads.
    """
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    return subprocess.run(argv, cwd=cwd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode


def nextest(args: Sequence[str]) -> int:
    return run_child(["cargo", "nextest", "run", "--locked", "--all-features", "--no-fail-fast", *args])


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("spec", type=Path, help="TOML mutant spec")
    parser.add_argument("--no-baseline", dest="baseline", action="store_false",
                        help="skip the unmutated run (only when it is known green)")
    args = parser.parse_args(argv)

    try:
        mutants = load_spec(args.spec)
        for mutant in mutants:
            apply(mutant, mutant.file.read_text())
    except SpecError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    if args.baseline:
        for spec_args in dict.fromkeys(m.nextest for m in mutants):
            rc = nextest(spec_args)
            if rc != 0:
                print(f"error: baseline {' '.join(spec_args)} exits {rc}; fix it first", file=sys.stderr)
                return 2
    results = run_mutants(mutants, nextest)
    killed = sum(v == "KILLED" for v in results.values())
    print(f"{killed}/{len(results)} killed")
    return 0 if killed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
