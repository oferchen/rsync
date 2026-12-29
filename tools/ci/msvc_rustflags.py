#!/usr/bin/env python3
"""Print RUSTFLAGS with the MSVC flags of .cargo/config.toml added.

Cargo takes extra compiler flags from one source only: when RUSTFLAGS is set, the
`target.*.rustflags` of the config file are ignored. The workflows set it to deny
warnings, so a Windows job has to add the flags of the config file to it. They
are read from there, so that file alone decides how the program is linked.

Usage: msvc_rustflags.py >> "$GITHUB_ENV"

Prints nothing when RUSTFLAGS is not set: the config file applies then.
"""

from __future__ import annotations

import os
import sys
import tomllib
from collections.abc import Mapping
from pathlib import Path

CONFIG = Path(__file__).resolve().parents[2] / ".cargo/config.toml"
TARGET = "x86_64-pc-windows-msvc"


def assignment(environment: Mapping[str, str], config: str) -> str:
    """The `RUSTFLAGS=` line for the job, or an empty string."""
    flags = environment.get("RUSTFLAGS")
    if flags is None:
        return ""
    wanted = " ".join(tomllib.loads(config)["target"][TARGET]["rustflags"])
    if wanted in flags:
        return ""
    return f"RUSTFLAGS={flags} {wanted}\n"


if __name__ == "__main__":
    # GITHUB_ENV takes "\n", also from Python on Windows.
    sys.stdout.buffer.write(assignment(os.environ, CONFIG.read_text("utf-8")).encode())
