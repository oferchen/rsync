"""The extracted upstream rsync tree that some tools tests read.

The `tools unit tests` CI job extracts it (fetch-upstream-rsync, VERSION
below, into target/interop/upstream-src). A test that needs it calls
require(): a local run without the tree skips, but a run under CI fails,
because a skip there reads as a pass while proving nothing.
"""

from __future__ import annotations

import os
import unittest
from pathlib import Path

VERSION = "3.5.2"
EXTRACT_DIR = "target/interop/upstream-src"
TREE = Path(__file__).resolve().parents[2] / EXTRACT_DIR / f"rsync-{VERSION}"


def require(case: unittest.TestCase, path: Path) -> None:
    """Skip `case` when `path` is absent, or fail it when running under CI."""
    if path.exists():
        return
    message = f"{path} is not extracted here"
    if os.environ.get("CI") == "true":
        case.fail(f"{message}; the CI job must extract upstream rsync {VERSION}")
    case.skipTest(message)
