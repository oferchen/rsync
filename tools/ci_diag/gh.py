"""Thin `gh` CLI wrappers shared by the CI diagnosis scripts.

The repository comes from `GH_REPO` when set, otherwise from the checkout's
default remote via `gh repo view`.
"""

from __future__ import annotations

import functools
import json
import os
import re
import subprocess
from collections.abc import Sequence
from typing import Any

ANSI = re.compile(r"\x1b\[[0-9;]*m")
LOG_TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\dT[\d:.]+Z ")


def gh(args: Sequence[str]) -> str:
    out = subprocess.run(["gh", *args], capture_output=True, text=True)
    if out.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)}: {out.stderr.strip()}")
    return out.stdout


def gh_json(args: Sequence[str]) -> Any:
    return json.loads(gh(args) or "null")


@functools.cache
def repo() -> str:
    return os.environ.get("GH_REPO") or gh(["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"]).strip()


def api(path: str) -> Any:
    """GET a REST path relative to the repository, e.g. `actions/runs/1/jobs`."""
    return gh_json(["api", f"repos/{repo()}/{path}"])


def job_log(job_id: int | str) -> list[str]:
    """A job's log lines with the runner timestamps and colour codes removed.

    `gh api` refuses to print a body holding terminal escape sequences, and
    job logs carry colour codes, so they are allowed through and stripped here.
    """
    text = gh(["api", "--allow-escape-sequences", f"repos/{repo()}/actions/jobs/{job_id}/logs"])
    return [LOG_TIMESTAMP.sub("", ANSI.sub("", line)) for line in text.splitlines()]
