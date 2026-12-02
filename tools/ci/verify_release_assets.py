#!/usr/bin/env python3
"""Check a release against the asset contract in tools/ci/release_assets.txt.

`build` runs in Release-cross before the upload: the built files must be the
manifest's [build] names exactly. `published` runs after every tag workflow has
finished: the GitHub release must hold the [build] and [post-tag] names
exactly, carry each benchmark section in its notes once, and be marked a
pre-release exactly when its tag is one. Names are compared, not counted, so a
renamed, swapped, duplicated or extra asset fails.
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_kind import ReleaseKindError, parse_tag  # noqa: E402

MANIFEST = Path(__file__).with_name("release_assets.txt")
BUILD = "build"
POST_TAG = "post-tag"
PUBLISHED_SUFFIXES = (".tar.gz", ".deb", ".rpm", ".apk", ".zip")
# Headings benchmark.yml and benchmark-release.yml append to the release notes.
BENCHMARK_SECTIONS = ("## Benchmark Results", "## Criterion Microbenchmarks")


def expected_assets(version: str, sections: tuple[str, ...], manifest: Path = MANIFEST) -> set[str]:
    """Names listed under `sections` of the manifest, `{VERSION}` filled in."""
    names: set[str] = set()
    current = None
    for raw in manifest.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("[") and line.endswith("]"):
            current = line[1:-1]
        elif current is None:
            raise ValueError(f"{manifest}: asset {line} is outside a [section]")
        elif current in sections:
            names.add(line.replace("{VERSION}", version))
    return names


def built_assets(root: Path) -> Counter[str]:
    """Names of the files under `root` that the release upload would publish."""
    return Counter(
        path.name
        for path in root.rglob("*")
        if path.is_file() and path.name.endswith(PUBLISHED_SUFFIXES)
    )


def compare(expected: set[str], present: Counter[str]) -> list[str]:
    """One message per missing, unexpected or duplicated asset."""
    errors = [f"missing release asset: {name}" for name in sorted(expected - present.keys())]
    errors += [f"unexpected release asset: {name}" for name in sorted(present.keys() - expected)]
    errors += [
        f"release asset present {count} times: {name}"
        for name, count in sorted(present.items())
        if count > 1
    ]
    return errors


def check_published(tag: str, release: dict) -> list[str]:
    """Problems with a published release, given `gh release view --json`."""
    version, prerelease = parse_tag(tag)
    expected = expected_assets(version, (BUILD, POST_TAG))
    errors = compare(expected, Counter(asset["name"] for asset in release["assets"]))
    lines = release["body"].splitlines()
    for heading in BENCHMARK_SECTIONS:
        count = lines.count(heading)
        if count != 1:
            errors.append(f"release notes carry '{heading}' {count} times, expected once")
    if release["isPrerelease"] != prerelease:
        want = "a pre-release" if prerelease else "a full release"
        errors.append(f"{tag} must be published as {want}")
    return errors


def report(errors: list[str], expected_count: int) -> int:
    for error in errors:
        print(f"::error::{error}")
    if errors:
        print(f"{len(errors)} release asset problem(s); expected {expected_count} assets")
        return 1
    print(f"All {expected_count} release assets present, nothing extra")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    build = commands.add_parser("build", help="check built files before the upload")
    build.add_argument("--version", required=True, help="release version, e.g. 0.6.5")
    build.add_argument("--dir", type=Path, required=True, help="directory holding the built assets")
    published = commands.add_parser("published", help="check a published GitHub release")
    published.add_argument("--tag", required=True, help="release tag, e.g. v0.6.5")
    published.add_argument("--release-json", type=Path, required=True,
                           help="output of gh release view TAG --json assets,body,isPrerelease")
    args = parser.parse_args(argv)

    if args.command == "build":
        if not args.dir.is_dir():
            print(f"::error::asset directory not found: {args.dir}")
            return 2
        expected = expected_assets(args.version, (BUILD,))
        return report(compare(expected, built_assets(args.dir)), len(expected))

    try:
        version, _ = parse_tag(args.tag)
    except ReleaseKindError as err:
        print(f"::error::{err}")
        return 2
    release = json.loads(args.release_json.read_text(encoding="utf-8"))
    expected_count = len(expected_assets(version, (BUILD, POST_TAG)))
    return report(check_published(args.tag, release), expected_count)


if __name__ == "__main__":
    sys.exit(main())
