#!/usr/bin/env python3
"""Write the Homebrew formulas a release tag publishes.

A release `vN.N.N` updates `oc-rsync` (stable toolchain), `oc-rsync@beta` and
`oc-rsync@nightly`. A release candidate `vN.N.N-rcN` writes only `oc-rsync-rc`,
built from the stable-toolchain tarballs and keg-only, so it installs beside
the stable formula instead of replacing its `oc-rsync` link; the stable
formulas stay on the last release.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import sys
from dataclasses import dataclass
from pathlib import Path

ARCHES = (("on_intel", "x86_64"), ("on_arm", "aarch64"))
RC_KEG_REASON = "it is a release candidate installed beside the stable oc-rsync formula"


@dataclass(frozen=True)
class Formula:
    """One formula: file name, Ruby class, tarball suffix and description suffix."""

    name: str
    class_name: str
    toolchain_suffix: str
    desc_suffix: str
    keg_only: bool = False

    @property
    def filename(self) -> str:
        return f"{self.name}.rb"


STABLE = Formula("oc-rsync", "OcRsync", "", "")
BETA = Formula("oc-rsync@beta", "OcRsyncATBeta", "-beta", " (beta toolchain)")
NIGHTLY = Formula("oc-rsync@nightly", "OcRsyncATNightly", "-nightly", " (nightly toolchain)")
RC = Formula("oc-rsync-rc", "OcRsyncRc", "", " (release candidate)", keg_only=True)


def formulas_for(prerelease: bool) -> tuple[Formula, ...]:
    """The formulas a tag of this kind publishes."""
    return (RC,) if prerelease else (STABLE, BETA, NIGHTLY)


def tarball_name(version: str, arch: str, formula: Formula) -> str:
    """Release asset name, as listed in tools/ci/release_assets.txt."""
    return f"oc-rsync-{version}-darwin-{arch}{formula.toolchain_suffix}.tar.gz"


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def render(formula: Formula, version: str, download_url: str, upstream_version: str,
           digests: dict[str, str]) -> str:
    """Ruby source of `formula`; `digests` maps each arch to its tarball sha256."""
    lines = [
        f"class {formula.class_name} < Formula",
        f'  desc "Pure-Rust rsync {upstream_version}-compatible implementation{formula.desc_suffix}"',
        '  homepage "https://github.com/oferchen/rsync"',
        f'  version "{version}"',
        '  license "GPL-3.0-or-later"',
        "",
    ]
    if formula.keg_only:
        lines += [f'  keg_only "{RC_KEG_REASON}"', ""]
    lines.append("  on_macos do")
    for n, (block, arch) in enumerate(ARCHES):
        if n:
            lines.append("")
        lines += [
            f"    {block} do",
            f'      url "{download_url}/{tarball_name(version, arch, formula)}"',
            f'      sha256 "{digests[arch]}"',
            "    end",
        ]
    lines += [
        "  end",
        "",
        "  def install",
        '    bin.install "bin/oc-rsync"',
        "  end",
        "",
        "  test do",
        '    system "#{bin}/oc-rsync", "--version"',
        "  end",
        "end",
    ]
    return "\n".join(lines) + "\n"


def write_formulas(dist: Path, out: Path, version: str, download_url: str,
                   upstream_version: str, prerelease: bool) -> list[Path]:
    """Render every formula for the tag into `out`; fail if a tarball is missing."""
    out.mkdir(parents=True, exist_ok=True)
    written = []
    for formula in formulas_for(prerelease):
        digests = {}
        for _, arch in ARCHES:
            tarball = dist / tarball_name(version, arch, formula)
            if not tarball.is_file():
                raise SystemExit(f"missing {tarball} for {formula.name}")
            digests[arch] = sha256(tarball)
        path = out / formula.filename
        path.write_text(render(formula, version, download_url, upstream_version, digests),
                        encoding="utf-8")
        written.append(path)
    return written


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dist", type=Path, required=True, help="directory holding the macOS tarballs")
    parser.add_argument("--out", type=Path, required=True, help="Formula directory to write")
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repository", required=True, help="owner/repo")
    parser.add_argument("--upstream-version", required=True)
    parser.add_argument("--prerelease", choices=("true", "false"), required=True)
    parser.add_argument("--output", type=Path, default=os.environ.get("GITHUB_OUTPUT"),
                        help="file to append files=<space-separated names> to")
    args = parser.parse_args(argv)

    url = f"https://github.com/{args.repository}/releases/download/{args.tag}"
    written = write_formulas(args.dist, args.out, args.version, url, args.upstream_version,
                             args.prerelease == "true")
    names = " ".join(p.name for p in written)
    print(f"wrote {names}")
    if args.output is not None:
        with args.output.open("a", encoding="utf-8") as fh:
            fh.write(f"files={names}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
