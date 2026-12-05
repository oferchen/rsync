#!/usr/bin/env python3
"""Check docs/oc-extension-env-reference.md against the variables the code reads.

The reference is the only user-facing list of oc-only environment variables,
and it drifted both ways: knobs read by the code with no row, and rows for
knobs the code had stopped reading. This gate fails on either:

- a production source names an `OC_*` variable the reference has no
  `### NAME` heading for (an undocumented knob);
- the reference has a `### NAME` heading for a variable no production source
  names (a dead row).

A read is an `"OC_..."` string literal in production code: every variable is
named that way, either at the `std::env::var` call or in the constant it uses.

Scope: `crates/*/src` and `src/` only. Build scripts (`build.rs`, such as the
compile-time `OC_RSYNC_BUILD_OVERRIDE`), xtask, tools, and the crates' tests,
benches and examples are out. Test code inside `src/` is out too, classified by
tools/ci/path_site_sweep.py: cfg(test) blocks, files reached only through a
cfg(test) `mod` declaration, `tests.rs`, and crates used only as
dev-dependencies. Comments are out, so a doc comment naming a variable is not
a read. Names in the reference's prose (the legacy section) are not headings
and do not count as documented.

A variable kept for planned work is documented as reserved in the reference,
never allowlisted here.
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from path_site_sweep import (  # noqa: E402
    SKIP_DIRS,
    dev_only_crates,
    production_lines,
    skip_file,
    test_only_files,
)

REFERENCE = Path("docs") / "oc-extension-env-reference.md"
_LITERAL = re.compile(r'"(OC_[A-Z0-9_]*[A-Z0-9])"')
_HEADING = re.compile(r"^### (OC_[A-Z0-9_]+)\s*$", re.MULTILINE)


def _source_roots(repo: Path) -> list[tuple[str, str]]:
    """Return (src dir, scan root) pairs; the scan root anchors the classifier."""
    roots = []
    crates = repo / "crates"
    if crates.is_dir():
        skip = dev_only_crates(str(crates))
        for entry in sorted(os.listdir(crates)):
            src = crates / entry / "src"
            if entry not in skip and src.is_dir():
                roots.append((str(src), str(crates)))
    if (repo / "src").is_dir():
        roots.append((str(repo / "src"), str(repo / "src")))
    return roots


def production_reads(repo: Path) -> dict[str, list[str]]:
    """Map each variable named in production code to its `path:line` sites."""
    reads: dict[str, list[str]] = {}
    gated: dict[str, set[str]] = {}
    for src, scan_root in _source_roots(repo):
        if scan_root not in gated:
            gated[scan_root] = test_only_files(scan_root)
        for dirpath, dirnames, filenames in os.walk(src):
            dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS)
            for filename in sorted(filenames):
                if not filename.endswith(".rs") or skip_file(dirpath, filename):
                    continue
                path = os.path.join(dirpath, filename)
                if path in gated[scan_root]:
                    continue
                for lineno, code in production_lines(path):
                    for name in _LITERAL.findall(code):
                        site = f"{os.path.relpath(path, repo)}:{lineno}"
                        reads.setdefault(name, []).append(site)
    return reads


def documented(reference_text: str) -> set[str]:
    """Return the variables the reference documents with a `### NAME` heading."""
    return set(_HEADING.findall(reference_text))


def problems(repo: Path) -> list[str]:
    """Return one message per undocumented read and per unread heading."""
    reads = production_reads(repo)
    rows = documented((repo / REFERENCE).read_text())
    found = [
        f"{name} is read at {', '.join(reads[name])} but has no "
        f"'### {name}' heading in {REFERENCE}"
        for name in sorted(reads.keys() - rows)
    ]
    found += [
        f"{REFERENCE} documents {name}, but no production source reads it"
        for name in sorted(rows - reads.keys())
    ]
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("gate", nargs="?", help="accepted for symmetry with the other gates")
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args()
    found = problems(args.repo)
    for message in found:
        print(f"::error::{message}")
    if found:
        return 1
    print(f"env reference: {len(documented((args.repo / REFERENCE).read_text()))} "
          "variables documented, each read by production code")
    return 0


if __name__ == "__main__":
    sys.exit(main())
