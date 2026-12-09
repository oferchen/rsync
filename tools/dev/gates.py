#!/usr/bin/env python3
"""Run every pre-push gate from CONTRIBUTING.md in one pass.

Each gate runs even after an earlier one fails, so a single pass reports every
problem instead of the first.  Gate output goes to a log file; stdout gets one
line per gate.  A gate whose prerequisite is missing (the upstream source tree
for `surface_diff.sh`) is reported as SKIPPED, never as passed.

Run one instance at a time: every cargo step takes the build-directory lock.

    python3 tools/dev/gates.py                         # lint and repository gates
    python3 tools/dev/gates.py -p engine -p transfer   # plus nextest on two crates
    python3 tools/dev/gates.py -E 'test(/delete/)'     # plus a nextest filter
    python3 tools/dev/gates.py --ndf-crate core        # no-default-features clippy on one crate
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
UPSTREAM_TREE = ROOT / "target/interop/upstream-src/rsync-3.5.2"
WINDOWS_GNU = "x86_64-pc-windows-gnu"
CLIPPY_DENY = ("--", "-D", "warnings")


@dataclass(frozen=True)
class Gate:
    """One named command; `skip_reason` set means it cannot run here."""

    name: str
    argv: tuple[str, ...]
    skip_reason: str | None = None


@dataclass(frozen=True)
class Outcome:
    gate: Gate
    status: str  # "ok", "FAIL" or "SKIPPED"
    seconds: float


def workspace_crates() -> list[str]:
    """Every workspace package, sorted.

    The same list the `clippy (no default features)` job in ci.yml loops over:
    `cargo metadata --no-deps` package names.
    """
    out = subprocess.run(
        ("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"),
        cwd=ROOT, capture_output=True, text=True, check=True,
    ).stdout
    return sorted(package["name"] for package in json.loads(out)["packages"])


# Builds every binary a test spawns: `oc-rsync` (root `bin` package) and the
# remote-shell stubs of `test-support`. They have to match the tree under test,
# and a package-scoped nextest run builds neither: a test that finds its stub
# missing prints a SKIP line and passes.
TEST_BINARIES_BUILD = ("cargo", "build", "--locked", "-p", "bin", "-p", "test-support", "--bins")


def no_default_features_clippy(crate: str) -> Gate:
    """Clippy on one crate alone with no default features, as the CI job runs it.

    A lint can fire only when a feature-gated item is compiled out (a wildcard
    arm that covers one variant less), which the all-features gate never sees.
    """
    return Gate(
        f"clippy-ndf:{crate}",
        ("cargo", "clippy", "--locked", "-p", crate, "--no-default-features", "--all-targets",
         "--no-deps", *CLIPPY_DENY),
    )


def build_gates(
    crates: Sequence[str],
    filter_expr: str | None,
    windows_gnu: bool,
    upstream_tree: Path = UPSTREAM_TREE,
    ndf_crates: Sequence[str] = (),
) -> list[Gate]:
    """The gate list, in the order CONTRIBUTING.md gives it."""
    py = sys.executable
    clippy = ("cargo", "clippy", "--locked", "--workspace", "--all-targets")
    gates = [
        Gate("fmt", ("cargo", "fmt", "--all", "--", "--check")),
        Gate("rustfmt-all", (py, "tools/ci/check_rustfmt_all.py")),
        Gate("clippy", (*clippy, "--all-features", "--no-deps", *CLIPPY_DENY)),
    ]
    if windows_gnu:
        gates.append(
            Gate("clippy-windows-gnu", (*clippy, "--target", WINDOWS_GNU, "--no-deps", *CLIPPY_DENY))
        )
    gates += [no_default_features_clippy(crate) for crate in ndf_crates]
    gates += [
        Gate("no-placeholders", ("cargo", "run", "--locked", "-q", "-p", "xtask", "--", "no-placeholders")),
        Gate("unsafe-owner-deps", (py, "tools/ci/unsafe_owner_deps.py", "gate")),
        Gate("unsafe-owner-sites", (py, "tools/ci/unsafe_owner_sites.py", "gate")),
        Gate("dead-code-census", (py, "tools/ci/dead_code_census.py", "gate")),
        Gate(
            "surface-diff",
            ("bash", "tools/ci/surface_diff.sh", "--check"),
            None if upstream_tree.is_dir() else f"needs {upstream_tree}",
        ),
        Gate("citations", ("cargo", "run", "--locked", "-q", "-p", "xtask", "--", "citations")),
        Gate("citation-drift", (py, "tools/ci/citation_drift_audit.py", "--ratchet")),
    ]
    if crates or filter_expr:
        nextest = ["cargo", "nextest", "run", "--locked", "--all-features", "--no-fail-fast"]
        for crate in crates:
            nextest += ["-p", crate]
        if not crates:
            nextest.append("--workspace")
        if filter_expr:
            nextest += ["-E", filter_expr]
        gates.append(Gate("build-bin", (*TEST_BINARIES_BUILD, "--all-features")))
        gates.append(Gate("nextest", tuple(nextest)))
    return gates


def run_gates(gates: Sequence[Gate], run: Callable[[Gate], int]) -> list[Outcome]:
    """Run every gate in order; a failure never stops the ones after it."""
    outcomes = []
    for gate in gates:
        if gate.skip_reason:
            outcome = Outcome(gate, "SKIPPED", 0.0)
        else:
            start = time.monotonic()
            rc = run(gate)
            outcome = Outcome(gate, "ok" if rc == 0 else "FAIL", time.monotonic() - start)
        print(f"{outcome.status:7} {gate.name:24} {outcome.seconds:7.1f}s"
              + (f"  ({gate.skip_reason})" if gate.skip_reason else ""), flush=True)
        outcomes.append(outcome)
    return outcomes


def exit_code(outcomes: Sequence[Outcome]) -> int:
    return 1 if any(o.status == "FAIL" for o in outcomes) else 0


def summary(outcomes: Sequence[Outcome]) -> str:
    counts = {s: sum(o.status == s for o in outcomes) for s in ("ok", "FAIL", "SKIPPED")}
    return f"{counts['ok']} passed, {counts['FAIL']} failed, {counts['SKIPPED']} skipped"


def logging_runner(log: Path) -> Callable[[Gate], int]:
    def run(gate: Gate) -> int:
        with log.open("a") as out:
            out.write(f"== {gate.name}: {' '.join(gate.argv)}\n")
            out.flush()
            rc = subprocess.run(gate.argv, cwd=ROOT, stdout=out, stderr=subprocess.STDOUT).returncode
            out.write(f"== {gate.name}: exit {rc}\n")
        return rc

    return run


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("-p", "--package", dest="crates", action="append", default=[],
                        help="run nextest on this crate (repeatable)")
    parser.add_argument("-E", "--filter", dest="filter_expr", help="nextest filter expression")
    parser.add_argument("--no-windows-gnu", dest="windows_gnu", action="store_false",
                        help=f"skip the {WINDOWS_GNU} clippy gate")
    parser.add_argument("--ndf-crate", dest="ndf_crates", action="append", default=[],
                        help="run the no-default-features clippy gate on this crate only "
                             "(repeatable; default: every workspace crate)")
    parser.add_argument("--log", type=Path, default=ROOT / "target/gates.log",
                        help="gate output log (default: %(default)s)")
    args = parser.parse_args(argv)
    members = workspace_crates()
    unknown = sorted(set(args.ndf_crates) - set(members))
    if unknown:
        parser.error(f"--ndf-crate: not a workspace crate: {', '.join(unknown)}")

    args.log.parent.mkdir(parents=True, exist_ok=True)
    args.log.write_text("")
    plan = build_gates(args.crates, args.filter_expr, args.windows_gnu,
                       ndf_crates=args.ndf_crates or members)
    outcomes = run_gates(plan, logging_runner(args.log))
    print(f"{summary(outcomes)}; log: {args.log}")
    return exit_code(outcomes)


if __name__ == "__main__":
    sys.exit(main())
