#!/usr/bin/env python3
"""Fail when a program in a Windows release archive needs the Visual C++ runtime.

The release is linked with the static C runtime. A program that imports
VCRUNTIME140.dll does not start on a Windows without the Visual C++
Redistributable. This check reads the import list of every .exe in the archives.

Usage: windows_runtime_check.py ARCHIVE...   (.zip or .tar.gz)
"""

from __future__ import annotations

import re
import struct
import sys
import tarfile
import zipfile
from pathlib import Path

RUNTIME = re.compile(r"(vcruntime|msvcp|msvcr|ucrtbase|concrt|api-ms-win-crt-).*\.dll", re.IGNORECASE)
PE32_PLUS = 0x20B


class RuntimeCheckError(Exception):
    """A program needs the runtime, or cannot be checked."""


def imports(program: bytes) -> list[str]:
    """The names of the DLLs that a PE program imports."""
    try:
        return _imports(program)
    except (struct.error, ValueError, UnicodeDecodeError) as err:
        raise RuntimeCheckError(f"not a readable PE program: {err}") from err


def _imports(program: bytes) -> list[str]:
    header = struct.unpack_from("<I", program, 0x3C)[0]
    if program[:2] != b"MZ" or program[header : header + 4] != b"PE\0\0":
        raise ValueError("no PE signature")
    section_count = struct.unpack_from("<H", program, header + 6)[0]
    optional_size = struct.unpack_from("<H", program, header + 20)[0]
    optional = header + 24
    magic = struct.unpack_from("<H", program, optional)[0]
    directories = optional + (112 if magic == PE32_PLUS else 96)
    table = struct.unpack_from("<I", program, directories + 8)[0]
    sections = [
        struct.unpack_from("<IIII", program, optional + optional_size + 40 * index + 8)
        for index in range(section_count)
    ]

    def offset(address: int) -> int:
        for virtual_size, start, raw_size, raw_start in sections:
            if start <= address < start + max(virtual_size, raw_size):
                return address - start + raw_start
        raise ValueError(f"address {address:#x} lies in no section")

    if not table:
        raise ValueError("no import table")
    names = []
    entry = offset(table)
    while name := struct.unpack_from("<I", program, entry + 12)[0]:
        start = offset(name)
        names.append(program[start : program.index(b"\0", start)].decode("ascii"))
        entry += 20
    return names


def programs(archive: Path) -> dict[str, bytes]:
    """The .exe files in `archive` by name."""
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as opened:
            names = [name for name in opened.namelist() if name.lower().endswith(".exe")]
            return {name: opened.read(name) for name in names}
    with tarfile.open(archive) as opened:
        members = [member for member in opened if member.isfile() and member.name.lower().endswith(".exe")]
        return {member.name: opened.extractfile(member).read() for member in members}


def check(archive: Path) -> list[str]:
    """One line per program; raise when one needs the runtime or none is there."""
    found = programs(archive)
    if not found:
        raise RuntimeCheckError("no .exe in the archive")
    lines = []
    for name, program in found.items():
        needed = imports(program)
        runtime = sorted(dll for dll in needed if RUNTIME.fullmatch(dll))
        if runtime:
            raise RuntimeCheckError(f"{name} needs the Visual C++ runtime: {', '.join(runtime)}")
        lines.append(f"{name}: {', '.join(sorted(needed))}")
    return lines


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    failed = False
    for archive in map(Path, argv[1:]):
        try:
            print("\n".join(f"{archive.name}: {line}" for line in check(archive)))
        except RuntimeCheckError as err:
            print(f"::error::{archive.name}: {err}", file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
