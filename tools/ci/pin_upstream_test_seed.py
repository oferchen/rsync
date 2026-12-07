#!/usr/bin/env python3
"""Give every run_rsync() call of an upstream testsuite script a fixed seed.

A test that asserts exact --stats numbers from a delta transfer depends on
the checksum seed: on a rare seed a truncated strong sum matches the wrong
block, the file is sent again, and both passes are counted. Without
--checksum-seed each run draws a new seed, so such a test fails now and
then for rsync itself as well. Pinning the seed keeps the assertions and
removes the draw.

Usage: pin_upstream_test_seed.py TEST_FILE
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

SEED_ARGUMENT = "'--checksum-seed=1'"
_CALL = re.compile(r"\brun_rsync\(")


def pin_seed(source: str) -> str:
    """Return `source` with the seed as the first argument of every call.

    A script that already carries the seed is returned unchanged, so the
    harness can run twice over one extracted tree.
    """
    if SEED_ARGUMENT in source:
        return source
    pinned, calls = _CALL.subn(f"run_rsync({SEED_ARGUMENT}, ", source)
    if calls == 0:
        raise ValueError("no run_rsync() call to seed")
    return pinned


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    path = Path(argv[1])
    try:
        path.write_text(pin_seed(path.read_text(encoding="utf-8")), encoding="utf-8")
    except ValueError as error:
        print(f"{path}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
