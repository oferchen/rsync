#!/usr/bin/env python3
"""Fail when an ELF binary needs a newer glibc than the release supports.

The GLIBC_x.y versions a dynamically linked binary references set the oldest
glibc it starts on. Release packages are built on a pinned runner image; this
check catches a silent image upgrade that would raise that floor for users.

Usage: glibc_ceiling.py BINARY CEILING   (CEILING like 2.39)
"""

from __future__ import annotations

import re
import subprocess
import sys

GLIBC_SYMBOL = re.compile(r"\bGLIBC_(\d+(?:\.\d+)+)\b")


class CeilingError(Exception):
    """The binary needs a glibc newer than the ceiling, or names none."""


def parse_version(text: str) -> tuple[int, ...]:
    """Turn "2.39" into (2, 39); raise CeilingError on anything else."""
    if not re.fullmatch(r"\d+(?:\.\d+)+", text):
        raise CeilingError(f"not a glibc version: {text!r}")
    return tuple(int(part) for part in text.split("."))


def required_glibc(objdump_output: str) -> tuple[int, ...]:
    """Newest GLIBC_x.y version referenced in `objdump -T` output."""
    versions = [parse_version(m) for m in GLIBC_SYMBOL.findall(objdump_output)]
    if not versions:
        raise CeilingError("no GLIBC_ symbol versions found; not a glibc binary?")
    return max(versions)


def check(objdump_output: str, ceiling: str) -> tuple[int, ...]:
    """Return the required version, or raise if it is above the ceiling."""
    needed = required_glibc(objdump_output)
    if needed > parse_version(ceiling):
        shown = ".".join(map(str, needed))
        raise CeilingError(f"binary needs GLIBC_{shown}, above the ceiling GLIBC_{ceiling}")
    return needed


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    binary, ceiling = argv[1], argv[2]
    dump = subprocess.run(
        ["objdump", "-T", binary], check=True, capture_output=True, text=True, timeout=60
    ).stdout
    try:
        needed = check(dump, ceiling)
    except CeilingError as err:
        print(f"::error::{binary}: {err}", file=sys.stderr)
        return 1
    print(f"{binary}: needs GLIBC_{'.'.join(map(str, needed))} (ceiling {ceiling})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
