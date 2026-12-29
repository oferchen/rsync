#!/usr/bin/env python3
"""Give the source and the basis of upstream's link-dest-symlink-enotsup equal times.

The test writes the same file into both directories, one after the other, and
expects rsync to hard-link it to the basis. rsync compares whole seconds. If a
second passes between the two writes the files differ, and rsync 3.5.2 itself
copies the file, so the test fails now and then. Equal times keep every
assertion and remove the race. The symlinks get them too: `-a` compares theirs.

Usage: pin_upstream_test_times.py TEST_FILE
"""

from __future__ import annotations

import sys
from pathlib import Path

LAST_WRITE = "    os.symlink('some-target', d / 'sym')\n"
SET_TIMES = (
    "    for name in ('reg', 'sym'):\n"
    "        os.utime(d / name, (1000000000, 1000000000), follow_symlinks=False)\n"
)


def pin_times(source: str) -> str:
    """Return `source` with fixed times set after the last write of its loop.

    A script that already sets them is returned unchanged, so the harness can
    run twice over one extracted tree.
    """
    if SET_TIMES in source:
        return source
    if source.count(LAST_WRITE) != 1:
        raise ValueError("the loop that writes both directories was not found")
    return source.replace(LAST_WRITE, LAST_WRITE + SET_TIMES)


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    path = Path(argv[1])
    try:
        path.write_text(pin_times(path.read_text(encoding="utf-8")), encoding="utf-8")
    except ValueError as error:
        print(f"{path}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
