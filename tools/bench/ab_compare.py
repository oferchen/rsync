#!/usr/bin/env python3
"""Interleaved A/B wall-clock comparison of two oc-rsync (or rsync) binaries.

Runs the same transfer with binary A and binary B in alternating order
(ABBA...), removes the destination outside the timed region, drops warm-up
rounds and reports the median, the inter-quartile range and B's delta against
A.  `--syscalls` adds `strace -f -c` call counts (Linux): the total and the
syscalls whose counts differ most.

Modes: `local` copies SRC to a local destination; `push` and `pull` go through
a loopback remote shell that runs the other end with the same binary, so each
binary is measured against itself.

    python3 tools/bench/ab_compare.py --a base/oc-rsync --b head/oc-rsync \\
        --src /dev/shm/tree --mode push --rounds 21 --syscalls -- -a --delete
"""

from __future__ import annotations

import argparse
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

RSH_SHIM = '#!/bin/sh\nshift\nexec "$@"\n'
STRACE_ROW = re.compile(r"^\s*[\d.]+\s+[\d.]+\s+\d+\s+(\d+)\s+(?:\d+\s+)?(\w+)\s*$")


@dataclass(frozen=True)
class Stats:
    median: float
    iqr: float


def transfer_argv(binary: str, mode: str, src: Path, dest: Path, rsh: Path, flags: Sequence[str]) -> list[str]:
    """The command line for one transfer; `src` is copied as a directory's contents."""
    source, target = f"{src}/", f"{dest}/"
    if mode == "local":
        return [binary, *flags, source, target]
    remote = ["-e", str(rsh), f"--rsync-path={binary}"]
    if mode == "push":
        return [binary, *flags, *remote, source, f"localhost:{target}"]
    return [binary, *flags, *remote, f"localhost:{source}", target]


def round_order(index: int) -> tuple[int, int]:
    """Alternate which side goes first so neither always runs on a warmer cache."""
    return (0, 1) if index % 2 == 0 else (1, 0)


def stats(samples: Sequence[float]) -> Stats:
    if len(samples) < 2:
        raise ValueError("need at least two measured rounds")
    q1, _, q3 = statistics.quantiles(samples, n=4)
    return Stats(statistics.median(samples), q3 - q1)


def parse_strace_counts(text: str) -> dict[str, int]:
    """Per-syscall call counts from an `strace -c` table, with 'total' kept."""
    counts = {}
    for line in text.splitlines():
        match = STRACE_ROW.match(line)
        if match:
            counts[match.group(2)] = int(match.group(1))
    return counts


def largest_differences(a: dict[str, int], b: dict[str, int], limit: int) -> list[tuple[str, int, int]]:
    names = (set(a) | set(b)) - {"total"}
    ranked = sorted(names, key=lambda n: (-abs(b.get(n, 0) - a.get(n, 0)), n))
    return [(n, a.get(n, 0), b.get(n, 0)) for n in ranked[:limit]]


class Bench:
    def __init__(self, args: argparse.Namespace, work: Path):
        self.args = args
        self.dest = work / "dest"
        self.rsh = work / "rsh"
        self.rsh.write_text(RSH_SHIM)
        self.rsh.chmod(0o755)
        self.prefix = ["taskset", "-c", args.cpus] if args.cpus else []

    def argv(self, binary: str) -> list[str]:
        return transfer_argv(binary, self.args.mode, self.args.src, self.dest, self.rsh, self.args.flags)

    def fresh(self) -> None:
        shutil.rmtree(self.dest, ignore_errors=True)
        if self.args.mode != "local":
            self.dest.mkdir()

    def wall(self, binary: str) -> float:
        self.fresh()
        start = time.perf_counter()
        rc = subprocess.run(self.prefix + self.argv(binary), stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL).returncode
        elapsed = time.perf_counter() - start
        if rc != 0:
            raise SystemExit(f"error: {binary} exited {rc}: {' '.join(self.argv(binary))}")
        return elapsed

    def syscalls(self, binary: str, runs: int) -> dict[str, int]:
        samples = []
        trace = self.dest.parent / "strace.out"
        for _ in range(runs):
            self.fresh()
            subprocess.run(["strace", "-f", "-c", "-o", str(trace), *self.argv(binary)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
            samples.append(parse_strace_counts(trace.read_text()))
        names = set().union(*samples)
        return {n: int(statistics.median(s.get(n, 0) for s in samples)) for n in names}


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--a", required=True, help="baseline binary")
    parser.add_argument("--b", required=True, help="candidate binary")
    parser.add_argument("--src", required=True, type=Path, help="source tree (copied as contents)")
    parser.add_argument("--mode", choices=("local", "push", "pull"), default="local")
    parser.add_argument("--rounds", type=int, default=21, help="measured rounds per side")
    parser.add_argument("--warmup", type=int, default=2, help="rounds run and discarded first")
    parser.add_argument("--cpus", help="taskset CPU list, e.g. 2-5")
    parser.add_argument("--syscalls", type=int, nargs="?", const=3, default=0, metavar="RUNS",
                        help="also compare strace -c counts (median of RUNS, default 3)")
    parser.add_argument("--work", type=Path, help="scratch directory (default: a fresh temp dir)")
    parser.add_argument("flags", nargs="*", help="rsync flags, after --  (default: -a)")
    args = parser.parse_args(argv)
    args.flags = args.flags or ["-a"]
    args.src = args.src.resolve()
    binaries = [str(Path(b).resolve()) for b in (args.a, args.b)]

    base = Path("/dev/shm") if Path("/dev/shm").is_dir() else None
    with tempfile.TemporaryDirectory(prefix="ab-compare.", dir=args.work or base) as tmp:
        bench = Bench(args, Path(tmp))
        times: list[list[float]] = [[], []]
        for index in range(args.warmup + args.rounds):
            for side in round_order(index):
                elapsed = bench.wall(binaries[side])
                if index >= args.warmup:
                    times[side].append(elapsed)
        a, b = stats(times[0]), stats(times[1])
        print(f"{args.mode} {' '.join(args.flags)}: {args.rounds} rounds, {args.warmup} warm-up dropped")
        print(f"  A median {a.median:.4f}s (IQR {a.iqr:.4f})  {binaries[0]}")
        print(f"  B median {b.median:.4f}s (IQR {b.iqr:.4f})  {binaries[1]}")
        print(f"  B vs A {(b.median / a.median - 1) * 100:+.2f}%")
        if args.syscalls:
            ca, cb = (bench.syscalls(binary, args.syscalls) for binary in binaries)
            print(f"  syscalls total A={ca.get('total', 0)} B={cb.get('total', 0)}")
            for name, x, y in largest_differences(ca, cb, 10):
                print(f"    {name:18} A={x:>9} B={y:>9} {y - x:+d}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
