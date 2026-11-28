#!/usr/bin/env python3
"""Pinned cross-rs images and cross release for the musl release builds, and their weekly refresh.

The release musl binaries are built by `cross` inside the images that
`docker/Dockerfile.<arch>-musl` derive from. Two things can move under a
release without a commit: the `ghcr.io/cross-rs/<arch>-unknown-linux-musl:main`
tag, and the `cross` release a workflow installs. Both broke or could break a
release, so both are pinned in the tree:

- each Dockerfile's FROM line names `:main@sha256:<index digest>`;
- `tools/ci/cross-pin.toml` names the `cross` release.

Workflows never name either. `.github/actions/install-cross` asks `resolve`
for the cross release, and `.github/workflows/cross-image-refresh.yml` runs
`refresh`, which rewrites the pins from the registry and the cross release
feed so a bump never touches `.github/workflows`.

    cross_images.py resolve
    cross_images.py refresh [--observed FILE] [--summary FILE]

`refresh` validates every response and computes every edit before it writes
anything. Each network read is one attempt under FETCH_TIMEOUT_SECS; a slow or
failing registry fails the run rather than being retried.
"""

from __future__ import annotations

import argparse
import dataclasses
import hashlib
import json
import os
import re
import sys
import tempfile
import tomllib
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
PIN_FILE = "tools/ci/cross-pin.toml"
ARCHES = ("x86_64", "aarch64")
FETCH_TIMEOUT_SECS = 60
USER_AGENT = "cross-image-refresh"

REGISTRY = "ghcr.io"
TOKEN_URL = "https://ghcr.io/token?scope=repository:{repository}:pull"
MANIFEST_URL = "https://ghcr.io/v2/{repository}/manifests/main"
RELEASE_URL = "https://api.github.com/repos/cross-rs/cross/releases/latest"
INDEX_MEDIA_TYPES = (
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
)

DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
VERSION = re.compile(r"\d+\.\d+\.\d+")

PIN_TEMPLATE = """\
# Pinned cross-rs/cross release for the musl release builds.
# Workflows install it through .github/actions/install-cross; the weekly
# cross-image-refresh workflow rewrites it with
# `python3 tools/ci/cross_images.py refresh`. The base images are pinned by
# digest in docker/Dockerfile.<arch>-musl.

[cross]
version = "{version}"
"""


class PinError(Exception):
    """A pin, Dockerfile or registry response is not in the expected shape."""


@dataclasses.dataclass(frozen=True)
class Pins:
    """The cross release and the index digest each arch's base image is pinned to."""

    cross: str
    digests: dict[str, str]


def repository(arch: str) -> str:
    return f"cross-rs/{arch}-unknown-linux-musl"


def dockerfile(arch: str) -> str:
    return f"docker/Dockerfile.{arch}-musl"


def from_line(arch: str) -> re.Pattern[str]:
    return re.compile(rf"^FROM {re.escape(REGISTRY)}/{re.escape(repository(arch))}:main@(?P<digest>sha256:[0-9a-f]{{64}})$", re.M)


def read_pins(root: Path) -> Pins:
    """Reads the cross release and both FROM-line digests from the tree."""
    try:
        table = tomllib.loads((root / PIN_FILE).read_text())
    except tomllib.TOMLDecodeError as error:
        raise PinError(f"{PIN_FILE} is not valid TOML: {error}") from error
    version = table.get("cross", {}).get("version")
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise PinError(f"{PIN_FILE}: [cross] version must be X.Y.Z, found {version!r}")
    digests = {}
    for arch in ARCHES:
        text = (root / dockerfile(arch)).read_text()
        found = from_line(arch).findall(text)
        if len(found) != 1 or len(re.findall(r"^FROM ", text, re.M)) != 1:
            raise PinError(
                f"{dockerfile(arch)}: expected exactly one `FROM {REGISTRY}/{repository(arch)}:main@sha256:...` line"
            )
        digests[arch] = found[0]
    return Pins(version, digests)


def index_digest(arch: str, body: bytes, header_digest: str | None) -> str:
    """The digest `:main` resolves to: sha256 of the index bytes, checked against the registry's header."""
    try:
        document = json.loads(body)
    except ValueError as error:
        raise PinError(f"{repository(arch)}:main is not JSON: {error}") from error
    media_type = document.get("mediaType") if isinstance(document, dict) else None
    if media_type not in INDEX_MEDIA_TYPES:
        raise PinError(f"{repository(arch)}:main is {media_type!r}, not an image index")
    if not any(
        m.get("platform", {}).get("os") == "linux" and m.get("platform", {}).get("architecture") == "amd64"
        for m in document.get("manifests", [])
    ):
        raise PinError(f"{repository(arch)}:main has no linux/amd64 image")
    digest = "sha256:" + hashlib.sha256(body).hexdigest()
    if header_digest is not None and header_digest != digest:
        raise PinError(f"{repository(arch)}:main body hashes to {digest}, registry says {header_digest}")
    return digest


def release_version(body: bytes) -> str:
    """The X.Y.Z of the latest cross release from the GitHub releases API response."""
    try:
        tag = json.loads(body).get("tag_name")
    except (ValueError, AttributeError) as error:
        raise PinError(f"cross release feed is not a release object: {error}") from error
    if not isinstance(tag, str) or not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        raise PinError(f"cross release tag {tag!r} is not vX.Y.Z")
    return tag[1:]


def fetch(url: str, headers: dict[str, str]) -> tuple[bytes, dict[str, str]]:
    """One GET under FETCH_TIMEOUT_SECS; any failure propagates."""
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, **headers})
    with urllib.request.urlopen(request, timeout=FETCH_TIMEOUT_SECS) as response:
        return response.read(), {k.lower(): v for k, v in response.headers.items()}


def observe_digest(arch: str) -> str:
    body, _ = fetch(TOKEN_URL.format(repository=repository(arch)), {})
    try:
        token = json.loads(body)["token"]
    except (ValueError, KeyError, TypeError) as error:
        raise PinError(f"{REGISTRY} token response for {repository(arch)} has no token") from error
    body, headers = fetch(
        MANIFEST_URL.format(repository=repository(arch)),
        {"Authorization": f"Bearer {token}", "Accept": ", ".join(INDEX_MEDIA_TYPES)},
    )
    return index_digest(arch, body, headers.get("docker-content-digest"))


def observe_release() -> str:
    headers = {"Accept": "application/vnd.github+json"}
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    body, _ = fetch(RELEASE_URL, headers)
    return release_version(body)


def observe(observed: Path | None) -> Pins:
    """The pins the registry and release feed publish now, or those recorded in an `--observed` file."""
    if observed is None:
        return Pins(observe_release(), {arch: observe_digest(arch) for arch in ARCHES})
    try:
        data = json.loads(observed.read_text())
    except ValueError as error:
        raise PinError(f"{observed} is not JSON: {error}") from error
    pins = Pins(data.get("cross"), data.get("digests", {}))
    if not isinstance(pins.cross, str) or not VERSION.fullmatch(pins.cross):
        raise PinError(f"{observed}: cross must be X.Y.Z")
    for arch in ARCHES:
        if not isinstance(pins.digests.get(arch), str) or not DIGEST.fullmatch(pins.digests[arch]):
            raise PinError(f"{observed}: digests.{arch} must be sha256:<64 hex>")
    return pins


def plan_edits(root: Path, current: Pins, wanted: Pins) -> dict[Path, str]:
    """Returns the new contents of every file the move from `current` to `wanted` changes."""
    edits: dict[Path, str] = {}
    if current.cross != wanted.cross:
        edits[root / PIN_FILE] = PIN_TEMPLATE.format(version=wanted.cross)
    for arch in ARCHES:
        if current.digests[arch] != wanted.digests[arch]:
            path = root / dockerfile(arch)
            text, count = from_line(arch).subn(
                f"FROM {REGISTRY}/{repository(arch)}:main@{wanted.digests[arch]}", path.read_text()
            )
            if count != 1:
                raise PinError(f"{dockerfile(arch)}: expected one FROM line to rewrite, found {count}")
            edits[path] = text
    return edits


def write_all(edits: dict[Path, str]) -> None:
    """Writes every file through a sibling temp file, renaming only once all are staged."""
    staged: list[tuple[Path, Path]] = []
    try:
        for path, text in edits.items():
            fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
            with os.fdopen(fd, "w", newline="") as handle:
                handle.write(text)
            os.chmod(tmp, path.stat().st_mode & 0o7777)
            staged.append((Path(tmp), path))
    except BaseException:
        for tmp, _path in staged:
            tmp.unlink(missing_ok=True)
        raise
    for tmp, path in staged:
        os.replace(tmp, path)


def summarize(current: Pins, wanted: Pins) -> str:
    lines = [
        "Refreshes the cross-rs musl base images and the cross release used by the musl release builds.",
        "",
        "| Pin | Was | Now |",
        "|---|---|---|",
        f"| cross | {current.cross} | {wanted.cross} |",
    ]
    for arch in ARCHES:
        lines.append(f"| {repository(arch)}:main | `{current.digests[arch]}` | `{wanted.digests[arch]}` |")
    lines += [
        "",
        "The musl-release-images workflow on this pull request builds both images and a static",
        "oc-rsync in each with `cross build --profile dist`; merge only when it passes.",
    ]
    return "\n".join(lines) + "\n"


def write_github_output(**values: str) -> None:
    target = os.environ.get("GITHUB_OUTPUT")
    if target:
        with open(target, "a", encoding="utf-8", newline="") as handle:
            for key, value in values.items():
                handle.write(f"{key}={value}\n")


def cmd_resolve(args: argparse.Namespace) -> int:
    version = read_pins(args.root).cross
    write_github_output(version=version)
    print(f"version={version}")
    return 0


def cmd_refresh(args: argparse.Namespace) -> int:
    current = read_pins(args.root)
    wanted = observe(args.observed)
    edits = plan_edits(args.root, current, wanted)
    write_all(edits)
    if args.summary is not None:
        args.summary.write_text(summarize(current, wanted))
    changed = "true" if edits else "false"
    write_github_output(changed=changed)
    print(f"cross: {current.cross} -> {wanted.cross}")
    for arch in ARCHES:
        print(f"{arch}: {current.digests[arch]} -> {wanted.digests[arch]}")
    print(f"changed={changed}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", type=Path, default=REPO_ROOT, help=argparse.SUPPRESS)
    sub = parser.add_subparsers(dest="command", required=True)
    resolve = sub.add_parser("resolve", help="print the pinned cross release")
    resolve.set_defaults(run=cmd_resolve)
    refresh = sub.add_parser("refresh", help="move the pins to what the registry and release feed publish")
    refresh.add_argument("--observed", type=Path, help="read the published pins from a JSON file instead of fetching")
    refresh.add_argument("--summary", type=Path, help="write a pull-request body describing the change")
    refresh.set_defaults(run=cmd_refresh)
    args = parser.parse_args(argv)
    try:
        return args.run(args)
    except (PinError, OSError, UnicodeDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
