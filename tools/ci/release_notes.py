#!/usr/bin/env python3
"""Keep the benchmark sections of a release's notes, each exactly once.

A tag starts three workflows that write the same release body: Release-cross
renders it from .github/RELEASE_TEMPLATE.md, and Benchmark and Criterion
Benchmarks each append one section. A body rewrite drops whatever was appended
before it: on v0.6.4 the tag was moved, Benchmark appended its section, and
Release-cross finished two hours later and replaced the body with the template.

- `append` replaces the section under a heading (or adds it at the end), so a
  re-run never duplicates it.
- `carry` puts the sections already on the release under a freshly rendered
  template, so a Release-cross run keeps them.
- `release-cross` reports whether the tag's Release-cross run is still
  running, so an append waits until the body is no longer rewritten.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_tag_runs import latest_runs  # noqa: E402

# Headings benchmark.yml and benchmark-release.yml append to the release notes.
BENCHMARK_SECTIONS = ("## Benchmark Results", "## Criterion Microbenchmarks")
SEPARATOR = "---"


def split_sections(body: str) -> tuple[str, dict[str, str]]:
    """(text before the first benchmark section, {heading: section text}).

    A section runs from its heading line to the next benchmark heading, so
    rules and sub-headings inside it stay with it. The `---` rule written in
    front of an appended section belongs to that section, not to the text
    before it.
    """
    lines = body.splitlines()
    starts = [i for i, line in enumerate(lines) if line in BENCHMARK_SECTIONS]
    sections: dict[str, str] = {}
    for n, start in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else len(lines)
        sections[lines[start]] = "\n".join(_strip_separator(lines[start:end])).strip()
    head = lines[: starts[0]] if starts else lines
    return "\n".join(_strip_separator(head)).rstrip(), sections


def _strip_separator(lines: list[str]) -> list[str]:
    """`lines` without trailing blank lines and one trailing `---` rule."""
    end = len(lines)
    while end and not lines[end - 1].strip():
        end -= 1
    if end and lines[end - 1].strip() == SEPARATOR:
        end -= 1
    return lines[:end]


def join(head: str, sections: dict[str, str]) -> str:
    """`head` followed by each section in BENCHMARK_SECTIONS order."""
    parts = [head.rstrip()]
    parts += [sections[h] for h in BENCHMARK_SECTIONS if h in sections]
    return f"\n\n{SEPARATOR}\n\n".join(p for p in parts if p) + "\n"


def append(body: str, section: str) -> str:
    """`body` with `section` in place of any section under the same heading."""
    heading = section.lstrip().splitlines()[0] if section.strip() else ""
    if heading not in BENCHMARK_SECTIONS:
        raise ValueError(f"section must start with one of {BENCHMARK_SECTIONS}, got {heading!r}")
    head, sections = split_sections(body)
    sections[heading] = section.strip()
    return join(head, sections)


def carry(template: str, current: str) -> str:
    """The rendered `template` followed by the sections already in `current`."""
    head, _ = split_sections(template)
    _, sections = split_sections(current)
    return join(head, sections)


def release_cross_state(runs: list[dict], head_sha: str) -> str:
    """'running', 'done' or 'absent' for the tag's newest Release-cross run."""
    run = latest_runs(runs, head_sha).get("Release-cross")
    if run is None:
        return "absent"
    return "done" if run["status"] == "completed" else "running"


def _read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    add = commands.add_parser("append", help="print BODY with SECTION in place, once")
    add.add_argument("--body-file", type=Path, required=True)
    add.add_argument("--section-file", type=Path, required=True)
    keep = commands.add_parser("carry", help="print TEMPLATE with CURRENT's sections")
    keep.add_argument("--template", type=Path, required=True)
    keep.add_argument("--body-file", type=Path, required=True)
    state = commands.add_parser("release-cross", help="write state=running|done|absent")
    state.add_argument("--runs-json", type=Path, required=True,
                       help="gh run list --json workflowName,event,headSha,status,conclusion,createdAt")
    state.add_argument("--head-sha", required=True)
    state.add_argument("--output", type=Path, default=os.environ.get("GITHUB_OUTPUT"))
    args = parser.parse_args(argv)

    if args.command == "append":
        sys.stdout.write(append(_read(args.body_file), _read(args.section_file)))
    elif args.command == "carry":
        sys.stdout.write(carry(_read(args.template), _read(args.body_file)))
    else:
        if args.output is None:
            parser.error("--output is required outside GitHub Actions")
        value = release_cross_state(json.loads(_read(args.runs_json)), args.head_sha)
        with args.output.open("a", encoding="utf-8") as out:
            out.write(f"state={value}\n")
        print(f"Release-cross: {value}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
