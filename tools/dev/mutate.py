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

Before every nextest run the tool builds `oc-rsync` and the test stub binaries:
a package-scoped nextest run never rebuilds them, so a test that spawns the
binary would otherwise run the unmutated program, or fail only on the stale
binary check.  Each run's build and test output is kept in its own log file,
so a KILLED verdict can be traced to the assertion that failed.

Exit status 0 only when every mutant is KILLED.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tomllib
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
if __package__ in (None, ""):
    sys.path.insert(0, str(ROOT))

from tools.dev.gates import TEST_BINARIES_BUILD  # noqa: E402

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


def run_mutants(mutants: Sequence[Mutant], run: Callable[[Sequence[str], str], int]) -> dict[str, str]:
    """Apply, test and restore each mutant in turn; the source is restored even on error.

    `run` gets the nextest arguments and a label that is unique per mutant.
    """
    results = {}
    for index, mutant in enumerate(mutants, 1):
        original = mutant.file.read_text()
        mutated = apply(mutant, original)
        try:
            mutant.file.write_text(mutated)
            results[mutant.name] = verdict(run(mutant.nextest, f"{index:02}-{mutant.name}"))
        finally:
            mutant.file.write_text(original)
        print(f"{results[mutant.name]:12} {mutant.name}", flush=True)
    return results


def run_child(argv: Sequence[str], cwd: Path = ROOT, log: Path | None = None) -> int:
    """Run one command against the mutated tree, writing no Python bytecode.

    Output is appended to `log`, or discarded without one.

    Python trusts a cached .pyc whose recorded source size and whole-second
    mtime still match. A same-length mutant restored within the same second
    would leave behind a .pyc of the mutant that every later normal run loads.
    """
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    if log is None:
        return subprocess.run(argv, cwd=cwd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode
    with log.open("a") as out:
        out.write(f"== {' '.join(argv)}\n")
        out.flush()
        rc = subprocess.run(argv, cwd=cwd, env=env, stdout=out, stderr=subprocess.STDOUT).returncode
        out.write(f"== exit {rc}\n")
    return rc


def build_then_test(args: Sequence[str], run: Callable[[Sequence[str]], int]) -> int:
    """Build the binaries the tests spawn from the current tree, then run nextest.

    A build that fails is reported as BUILD-FAILED and nextest is not run: its
    tests would spawn the binaries of an earlier tree.
    """
    if run([*TEST_BINARIES_BUILD, "--all-features"]) != 0:
        return NEXTEST_BUILD_FAILED
    return run(["cargo", "nextest", "run", "--locked", "--all-features", "--no-fail-fast", *args])


def log_path(log_dir: Path, label: str) -> Path:
    return log_dir / (re.sub(r"[^A-Za-z0-9]+", "-", label).strip("-") + ".log")


def logging_check(log_dir: Path, child: Callable[..., int] = run_child) -> Callable[[Sequence[str], str], int]:
    """A `run_mutants` runner that writes one fresh log per label under `log_dir`."""
    log_dir.mkdir(parents=True, exist_ok=True)

    def check(args: Sequence[str], label: str) -> int:
        log = log_path(log_dir, label)
        log.write_text("")
        return build_then_test(args, lambda argv: child(argv, log=log))

    return check


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("spec", type=Path, help="TOML mutant spec")
    parser.add_argument("--no-baseline", dest="baseline", action="store_false",
                        help="skip the unmutated run (only when it is known green)")
    parser.add_argument("--log-dir", type=Path, default=ROOT / "target/mutate",
                        help="directory for the per-run logs (default: target/mutate)")
    args = parser.parse_args(argv)

    try:
        mutants = load_spec(args.spec)
        for mutant in mutants:
            apply(mutant, mutant.file.read_text())
    except SpecError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    check = logging_check(args.log_dir)
    if args.baseline:
        for index, spec_args in enumerate(dict.fromkeys(m.nextest for m in mutants), 1):
            rc = check(spec_args, f"baseline-{index}")
            if rc != 0:
                print(f"error: baseline {' '.join(spec_args)} exits {rc}; fix it first", file=sys.stderr)
                return 2
    results = run_mutants(mutants, check)
    killed = sum(v == "KILLED" for v in results.values())
    print(f"{killed}/{len(results)} killed; logs in {args.log_dir}")
    return 0 if killed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
