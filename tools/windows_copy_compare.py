"""Compares a local copy by several oc-rsync builds on Windows.

    python windows_copy_compare.py table NAME=EXE...
    python windows_copy_compare.py speed ROUNDS NAME=EXE...

`table` copies one file of each kind and prints what the copy is like. `speed`
runs the builds in turn and prints medians. Temporary, not for master.
"""

import ctypes
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes
from pathlib import Path

K = ctypes.WinDLL("kernel32", use_last_error=True)
K.GetFileAttributesW.restype = wintypes.DWORD
K.GetCompressedFileSizeW.restype = wintypes.DWORD
K.SetFileAttributesW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
BITS = {
    0x1: "readonly",
    0x2: "hidden",
    0x4: "system",
    0x20: "archive",
    0x100: "temporary",
    0x200: "sparse",
    0x800: "compressed",
    0x1000: "offline",
    0x2000: "not-indexed",
    0x4000: "encrypted",
}
PAST = 1_500_000_000
SHARE = r"\\localhost\cmp"
DATA = bytes(range(256)) * 1024


def attributes(path):
    value = K.GetFileAttributesW(str(path))
    return "+".join(name for bit, name in BITS.items() if value & bit) or "none"


def allocated(path):
    high = wintypes.DWORD()
    return K.GetCompressedFileSizeW(str(path), ctypes.byref(high)) + (high.value << 32)


def tool(*args):
    done = subprocess.run(args, capture_output=True, text=True)
    if done.returncode:
        raise RuntimeError(f"{args}: {done.stdout}{done.stderr}")


def bits(value):
    def set_bits(path):
        if not K.SetFileAttributesW(str(path), value):
            raise ctypes.WinError(ctypes.get_last_error())

    return set_bits


def sparse(path):
    tool("fsutil", "sparse", "setflag", str(path))
    with open(path, "r+b") as file:
        file.truncate(8 << 20)
    tool("fsutil", "sparse", "setrange", str(path), "1048576", "4194304")


def zone(path):
    with open(f"{path}:Zone.Identifier", "w") as stream:
        stream.write("[ZoneTransfer]\nZoneId=3\n")


KINDS = {
    "plain": lambda path: None,
    "no archive bit": bits(0x80),
    "read-only": bits(0x21),
    "hidden": bits(0x22),
    "system": bits(0x24),
    "hidden+system": bits(0x26),
    "not indexed": bits(0x2020),
    "compressed": lambda path: tool("compact", "/c", str(path)),
    "encrypted": lambda path: tool("cipher", "/e", "/a", str(path)),
    "sparse": sparse,
    "Zone.Identifier": zone,
}


def seconds(moment, reference):
    return "source" if abs(moment - reference) < 2 else "now"


def row(exe, options, kind, base, share):
    source, dest = base / "src", base / "dst"
    source.mkdir(parents=True)
    dest.mkdir()
    file = source / "f"
    file.write_bytes(DATA)
    try:
        KINDS[kind](file)
    except (RuntimeError, OSError) as error:
        return f"source not made: {str(error).strip().splitlines()[-1][:90]}"
    made = attributes(file)
    if made.find("readonly") < 0:
        os.utime(file, (PAST, PAST))
    before = file.stat()
    shown_source = f"{SHARE}\\{base.name}\\src" if share else source
    done = subprocess.run(
        [exe, *options, f"{shown_source}\\", f"{dest}\\"], capture_output=True, text=True
    )
    copied = dest / "f"
    if not copied.exists():
        return f"exit {done.returncode}, no file; {done.stderr.strip()[:120]}"
    after = copied.stat()
    try:
        with open(f"{copied}:Zone.Identifier") as stream:
            zone_kept = "kept" if stream.read() else "empty"
    except OSError:
        zone_kept = "none"
    same = copied.read_bytes() == file.read_bytes()
    text = (
        f"exit {done.returncode}, data {'same' if same else 'DIFFERENT'}, {made} -> {attributes(copied)}, "
        f"mtime {seconds(after.st_mtime, before.st_mtime)}, stream {zone_kept}, "
        f"allocated {allocated(file)} -> {allocated(copied)}"
    )
    return text + (f", said: {done.stderr.strip()[:110]}" if done.stderr.strip() else "")


def table(builds):
    root = Path(tempfile.mkdtemp(prefix="cmp", dir=os.environ["RUNNER_TEMP"]))
    local = root / "shared"
    local.mkdir()
    tool("powershell", "-Command", f"New-SmbShare -Name cmp -Path '{local}' -FullAccess Everyone")
    number = 0
    for options in (["-r"], ["-rtp"], ["-rtpX"]):
        for kind in KINDS:
            for place in ("local", "share"):
                results = {}
                for name, exe in builds:
                    number += 1
                    base = (local if place == "share" else root) / f"r{number}"
                    results[name] = row(exe, options, kind, base, place == "share")
                label = f"{' '.join(options)} | {kind} | {place}"
                if len(results) > 1 and len(set(results.values())) == 1:
                    print(f"{label} | all | {next(iter(results.values()))}", flush=True)
                else:
                    for name, result in results.items():
                        print(f"{label} | {name} | {result}", flush=True)


def speed(rounds, builds):
    root = Path(tempfile.mkdtemp(prefix="speed", dir=os.environ["RUNNER_TEMP"]))
    for label, count, size in (("1 x 1 GiB", 1, 1 << 30), ("200 x 4 MiB", 200, 4 << 20), ("10,000 x 4 KiB", 10_000, 4096)):
        source = root / "src"
        source.mkdir()
        block = os.urandom(min(size, 4 << 20))
        for index in range(count):
            directory = source / f"d{index // 100}"
            directory.mkdir(exist_ok=True)
            with open(directory / f"f{index}", "wb") as file:
                for _ in range(max(1, size // len(block))):
                    file.write(block)
        times = {name: [] for name, _ in builds}
        for turn in range(rounds + 1):
            order = builds if turn % 2 else builds[::-1]
            for name, exe in order:
                dest = root / "dst"
                started = time.perf_counter()
                subprocess.run([exe, "-rt", f"{source}\\", f"{dest}\\"], check=True)
                took = time.perf_counter() - started
                shutil.rmtree(dest)
                if turn:
                    times[name].append(took)
        first = statistics.median(times[builds[0][0]])
        for name, _ in builds:
            taken = sorted(times[name])
            middle = statistics.median(taken)
            print(
                f"{label} | {name} | median {middle:.3f} s | {middle / first:.3f} | "
                f"min {taken[0]:.3f} | max {taken[-1]:.3f} | runs {len(taken)}",
                flush=True,
            )
        shutil.rmtree(source)


def main():
    mode, *rest = sys.argv[1:]
    rounds = int(rest.pop(0)) if mode == "speed" else 0
    builds = [tuple(item.split("=", 1)) for item in rest]
    table(builds) if mode == "table" else speed(rounds, builds)


main()
