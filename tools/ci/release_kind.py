#!/usr/bin/env python3
"""Decide what a Release-cross run builds and whether it publishes.

A tag run publishes. Its tag must be `v` + the Cargo.toml version exactly, and
that version is either a release `N.N.N` or a release candidate `N.N.N-rcN`
(every N a number). A release candidate is published as a GitHub pre-release
that does not move `latest`, the Docker `latest` tag or the stable Homebrew
formula. Any other
run (a pull request or a manual run from a branch) is a dry run: it builds and
verifies every asset at the Cargo.toml version and publishes nothing.
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

TAG_PATTERN = re.compile(r"v(?P<core>\d+\.\d+\.\d+)(?P<rc>-rc\d+)?")
CARGO_VERSION_PATTERN = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)


class ReleaseKindError(ValueError):
    """The ref cannot be released: malformed tag or version mismatch."""


@dataclass(frozen=True)
class ReleaseKind:
    """Outputs shared by every job of a Release-cross run."""

    version: str
    tag: str
    publish: bool
    prerelease: bool

    def outputs(self) -> dict[str, str]:
        """The values written to `$GITHUB_OUTPUT`."""
        return {
            "version": self.version,
            "tag": self.tag,
            "publish": str(self.publish).lower(),
            "prerelease": str(self.prerelease).lower(),
        }


def parse_tag(tag: str) -> tuple[str, bool]:
    """Return the version a release tag names and whether it is a pre-release."""
    match = TAG_PATTERN.fullmatch(tag)
    if match is None:
        raise ReleaseKindError(f"tag {tag} is not vN.N.N or vN.N.N-rcN")
    return tag[1:], match["rc"] is not None


def resolve(ref_type: str, ref_name: str, cargo_version: str) -> ReleaseKind:
    """Classify a run from its ref and the workspace version."""
    if ref_type != "tag":
        _, prerelease = parse_tag(f"v{cargo_version}")
        return ReleaseKind(cargo_version, f"v{cargo_version}", publish=False, prerelease=prerelease)
    version, prerelease = parse_tag(ref_name)
    if version != cargo_version:
        raise ReleaseKindError(
            f"tag {ref_name} does not match Cargo.toml version {cargo_version}; "
            f"set version = \"{version}\" in Cargo.toml or tag v{cargo_version}"
        )
    return ReleaseKind(version, ref_name, publish=True, prerelease=prerelease)


def cargo_version(manifest: Path) -> str:
    """The first `version = "..."` in the workspace Cargo.toml."""
    match = CARGO_VERSION_PATTERN.search(manifest.read_text(encoding="utf-8"))
    if match is None:
        raise ReleaseKindError(f"no version in {manifest}")
    return match[1]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--ref-type", default=os.environ.get("GITHUB_REF_TYPE", ""))
    parser.add_argument("--ref-name", default=os.environ.get("GITHUB_REF_NAME", ""))
    parser.add_argument("--cargo-toml", type=Path, default=Path("Cargo.toml"))
    parser.add_argument("--output", type=Path, default=os.environ.get("GITHUB_OUTPUT"))
    args = parser.parse_args(argv)
    if args.output is None:
        parser.error("--output is required outside GitHub Actions")

    try:
        kind = resolve(args.ref_type, args.ref_name, cargo_version(args.cargo_toml))
    except ReleaseKindError as err:
        print(f"::error::{err}")
        return 1
    with args.output.open("a", encoding="utf-8") as out:
        for key, value in kind.outputs().items():
            out.write(f"{key}={value}\n")
    mode = "publishes" if kind.publish else "dry run, publishes nothing"
    kind_name = "pre-release" if kind.prerelease else "release"
    print(f"::notice::{kind.tag}: {kind_name}, {mode}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
