"""Compares a local copy by several oc-rsync builds on Windows.

    python windows_copy_compare.py table NAME=EXE...
    python windows_copy_compare.py speed ROUNDS NAME=EXE...
    python windows_copy_compare.py volumes NAME=EXE...
    python windows_copy_compare.py create
    python windows_copy_compare.py streams
    python windows_copy_compare.py dedup NAME=EXE...
    python windows_copy_compare.py readonly NAME=EXE...
    python windows_copy_compare.py mounts NAME=EXE...
    python windows_copy_compare.py linkdest NAME=EXE...
    python windows_copy_compare.py loops
    python windows_copy_compare.py calls NAME=EXE...

`table` copies one file of each kind and prints what the copy is like. `speed`
runs the builds in turn and compares each with the first one; a build with the
name `control` has to be the first one again, and the last build is held to the
gate. `volumes` copies to other file systems, to a share and over an existing
file. `create` creates files relative to an open directory with each attribute.
`mounts` copies into a destination with a mounted folder, with a mount point
made by hand and with a junction; the names `robocopy` and `msys` stand for
those programs. `linkdest` prints what a second run with --link-dest shows.
`loops` times ways to copy 200 files of 4 MiB. `calls` counts the calls into the
file system for 1,000 files. Temporary, not for master.
"""

import collections
import csv
import ctypes
import math
import os
import shutil
import statistics
import struct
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
SYSTEM = {}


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


def row(exe, options, kind, base, share, dest=None, old=None):
    source, dest = base / "src", dest or base / "dst"
    source.mkdir(parents=True)
    dest.mkdir()
    if old:
        (dest / "f").write_bytes(b"old")
        KINDS[old](dest / "f")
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


def make_volume(root, system, name=None):
    name = name or system
    disk, script, mount = root / f"{name}.vhdx", root / f"{name}.txt", root / name
    mount.mkdir()
    script.write_text(
        f'create vdisk file="{disk}" maximum=4096 type=expandable\nattach vdisk\n'
        f'create partition primary\nformat fs={system} quick\nassign mount="{mount}"\n'
    )
    tool("diskpart", "/s", str(script))
    return mount


def places():
    root = Path(tempfile.mkdtemp(prefix="vol", dir=os.environ["RUNNER_TEMP"]))
    shared = root / "shared"
    shared.mkdir()
    tool("powershell", "-Command", f"New-SmbShare -Name {root.name} -Path '{shared}' -FullAccess Everyone")
    found = {"ntfs": root / "ntfs", "share": Path(rf"\\localhost\{root.name}")}
    found["ntfs"].mkdir()
    for system in ("fat32", "exfat", "refs"):
        try:
            found[system] = make_volume(root, system)
        except RuntimeError as error:
            print(f"{system}: no volume: {str(error)[-300:]!r}", flush=True)
    for place, directory in found.items():
        system, flags = ctypes.create_unicode_buffer(64), wintypes.DWORD()
        top = str(directory) + "\\" if place not in ("ntfs", "share") else None
        done = top and K.GetVolumeInformationW(top, None, 0, None, None, ctypes.byref(flags), system, 64)
        shown = f"{system.value}, flags {flags.value:#x}" if done else "not asked" if not top else "no answer"
        SYSTEM[place] = system.value or "not asked"
        print(f"place | {place} | {shown}", flush=True)
    return root, found


def volumes(builds):
    root, found = places()
    number = 0
    rows = [(["-rt"], kind, place, None) for place in found for kind in KINDS]
    rows += [(["-rtX"], kind, place, None) for place in found for kind in ("plain", "Zone.Identifier")]
    rows += [(["-rtP"], kind, "ntfs", None) for kind in ("hidden", "encrypted")]
    rows += [(["-rt"], kind, "ntfs", "plain") for kind in ("hidden", "not indexed", "encrypted", "compressed")]
    rows += [(["-rt"], "plain", "ntfs", old) for old in ("hidden", "system", "encrypted", "compressed")]
    updates = ([], ["--inplace"], ["--delay-updates"], ["--backup"], ["--no-whole-file"], ["--partial"])
    rows += [(["-rt", *more], kind, "ntfs", "encrypted") for more in updates for kind in ("encrypted", "plain")]
    for options, kind, place, old in rows:
        for name, exe in builds:
            number += 1
            result = row(exe, options, kind, root / f"r{number}", False, found[place] / f"d{number}", old)
            over = f" over {old}" if old else ""
            print(f"{' '.join(options)} | {kind}{over} | to {place} ({SYSTEM[place]}) | {name} | {result}", flush=True)


class Name(ctypes.Structure):
    _fields_ = [("Length", wintypes.USHORT), ("Maximum", wintypes.USHORT), ("Buffer", wintypes.LPCWSTR)]


class Object(ctypes.Structure):
    _fields_ = [
        ("Length", wintypes.ULONG),
        ("Root", wintypes.HANDLE),
        ("Name", ctypes.POINTER(Name)),
        ("Attributes", wintypes.ULONG),
        ("Security", ctypes.c_void_p),
        ("Quality", ctypes.c_void_p),
    ]


def create():
    """The access, options and share mode are those of `win_at::create`."""
    root, found = places()
    nt = ctypes.WinDLL("ntdll")
    nt.NtCreateFile.restype = ctypes.c_ulong
    K.CreateFileW.restype = wintypes.HANDLE
    K.WriteFile.argtypes = [wintypes.HANDLE, ctypes.c_char_p, wintypes.DWORD, ctypes.c_void_p, ctypes.c_void_p]
    K.CopyFileExW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR] + [ctypes.c_void_p] * 3 + [wintypes.DWORD]
    secret = root / "secret"
    secret.write_bytes(DATA)
    KINDS["encrypted"](secret)
    asked = {"none": 0x80, "hidden": 0x2, "system": 0x4, "hidden+system": 0x6, "not-indexed": 0x2000,
             "encrypted": 0x4000, "encrypted+hidden+system+not-indexed": 0x6006}
    for place, directory in found.items():
        held = K.CreateFileW(str(directory), 0x1 | 0x20 | 0x80 | 0x100000, 7, None, 3, 0x02000000, None)
        for number, (label, bits_asked) in enumerate(asked.items()):
            leaf = f"n{number}"
            name = Name(len(leaf) * 2, len(leaf) * 2, leaf)
            what = Object(ctypes.sizeof(Object), held, ctypes.pointer(name), 0x40, None, None)
            handle, status = wintypes.HANDLE(), (ctypes.c_size_t * 2)()
            code = nt.NtCreateFile(
                ctypes.byref(handle), wintypes.DWORD(0x120089 | 0x120116 | 0x10000), ctypes.byref(what),
                ctypes.byref(status), None, wintypes.DWORD(bits_asked), wintypes.DWORD(7), wintypes.DWORD(2),
                wintypes.DWORD(0x40 | 0x200000 | 0x4000 | 0x20), None, wintypes.DWORD(0),
            )
            result = f"status {code:#x}"
            if code == 0:
                wrote = wintypes.DWORD()
                done = K.WriteFile(handle, DATA, len(DATA), ctypes.byref(wrote), None)
                K.CloseHandle(handle)
                same = (directory / leaf).read_bytes() == DATA
                result += f", write {done}, data {'same' if same else 'DIFFERENT'}, {attributes(directory / leaf)}"
            print(f"create | {label} | {place} | {result}", flush=True)
        for flags in (0, 0x1000, 0x8):
            target = directory / f"c{flags}"
            done = K.CopyFileExW(str(secret), str(target), None, None, None, flags)
            error = 0 if done else ctypes.get_last_error()
            left = attributes(target) if target.exists() else "no file"
            print(f"CopyFileExW | encrypted, flags {flags:#x} | {place} | error {error}, {left}", flush=True)


def streams():
    """What listing and creating a named stream gives per file system."""
    root, found = places()
    K.CreateFileW.restype = wintypes.HANDLE
    K.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p] + [wintypes.DWORD] * 2 + [wintypes.HANDLE]
    K.GetFileInformationByHandleEx.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    nt = ctypes.WinDLL("ntdll")
    nt.NtCreateFile.restype = ctypes.c_ulong
    nt.RtlNtStatusToDosError.argtypes = [ctypes.c_ulong]
    for place, directory in found.items():
        (directory / "f").write_bytes(b"data")
        (directory / "empty").mkdir()
        for name in ("f", "empty"):
            held = K.CreateFileW(str(directory / name), 0x80, 7, None, 3, 0x02200000, None)
            buffer = ctypes.create_string_buffer(8192)
            done = K.GetFileInformationByHandleEx(held, 7, buffer, 8192)
            print(f"streams | list {name} | {place} | {done}, error {0 if done else ctypes.get_last_error()}", flush=True)
            for what, access, disposition in (("open", 0x120089, 1), ("create", 0x120116, 5)):
                leaf = ":s:$DATA"
                text = Name(len(leaf) * 2, len(leaf) * 2, leaf)
                named = Object(ctypes.sizeof(Object), held, ctypes.pointer(text), 0x40, None, None)
                handle, status = wintypes.HANDLE(), (ctypes.c_size_t * 2)()
                code = nt.NtCreateFile(
                    ctypes.byref(handle), wintypes.DWORD(access), ctypes.byref(named), ctypes.byref(status), None,
                    wintypes.DWORD(0x80), wintypes.DWORD(7), wintypes.DWORD(disposition),
                    wintypes.DWORD(0x200000 | 0x4000 | 0x20), None, wintypes.DWORD(0),
                )
                print(f"streams | {what} a stream of {name} | {place} | status {code:#x}, error {nt.RtlNtStatusToDosError(code)}", flush=True)
                if code == 0:
                    K.CloseHandle(handle)
            K.CloseHandle(held)


def dedup(builds):
    """Updates in place of a file that Data Deduplication has optimized."""
    shell = lambda text: subprocess.run(["powershell", "-Command", text], capture_output=True, text=True)
    done = shell("Install-WindowsFeature FS-Data-Deduplication | Format-List Success,RestartNeeded,ExitCode")
    print(f"dedup | install | {done.returncode} | {' '.join((done.stdout + done.stderr).split())[:300]}", flush=True)
    root = Path(tempfile.mkdtemp(prefix="dd", dir=os.environ["RUNNER_TEMP"]))
    disk, script = root / "d.vhdx", root / "d.txt"
    script.write_text(
        f'create vdisk file="{disk}" maximum=8192 type=expandable\nattach vdisk\n'
        "create partition primary\nformat fs=ntfs quick\nassign letter=Q\n"
    )
    tool("diskpart", "/s", str(script))
    old = os.urandom(1 << 20) * 4
    options = (["--inplace", "--no-whole-file"], ["--inplace", "--backup"], ["--append"], ["--no-whole-file"])
    volume = Path("Q:/")
    for name, _ in builds:
        for index in range(len(options)):
            directory = volume / f"{name}{index}"
            directory.mkdir()
            (directory / "f").write_bytes(old)
    for text in (
        "Enable-DedupVolume -Volume Q: -UsageType Default",
        "Set-DedupVolume -Volume Q: -MinimumFileAgeDays 0 -MinimumFileSize 32768",
        "Start-DedupJob -Volume Q: -Type Optimization -Wait -Priority High",
        "Get-DedupStatus -Volume Q: | Format-List OptimizedFilesCount,SavedSpace",
    ):
        done = shell(text)
        print(f"dedup | {text.split()[0]} | {done.returncode} | {' '.join((done.stdout + done.stderr).split())[:300]}", flush=True)
    new = old + b"more"
    source = root / "src"
    source.mkdir()
    (source / "f").write_bytes(new)
    for name, exe in builds:
        for index, extra in enumerate(options):
            directory = volume / f"{name}{index}"
            tag = subprocess.run(["fsutil", "reparsepoint", "query", str(directory / "f")], capture_output=True, text=True)
            before = attributes(directory / "f")
            done = subprocess.run([exe, "-r", *extra, f"{source}\\", f"{directory}\\"], capture_output=True, text=True)
            backup = directory / "f~"
            kept = "none" if not backup.exists() else "same" if backup.read_bytes() == old else "DIFFERENT"
            data = "same" if (directory / "f").read_bytes() == new else "DIFFERENT"
            print(
                f"dedup | {' '.join(extra)} | {name} | {' '.join(tag.stdout.split())[:60]}, {before} | exit {done.returncode}, "
                f"data {data}, backup {kept}, said: {done.stderr.strip()[:150]}",
                flush=True,
            )


def read_only(builds):
    """A second copy over a read-only file."""
    root = Path(tempfile.mkdtemp(prefix="ro", dir=os.environ["RUNNER_TEMP"]))
    for extra in ([], ["--inplace"], ["--backup"], ["--delay-updates"], ["--whole-file"]):
        for name, exe in builds:
            base = root / f"{name}{len(list(root.iterdir()))}"
            (base / "src").mkdir(parents=True)
            file = base / "src" / "f"
            codes = []
            for data in (b"old", b"newer data"):
                if file.exists():
                    K.SetFileAttributesW(str(file), 0x20)
                file.write_bytes(data)
                K.SetFileAttributesW(str(file), 0x21)
                done = subprocess.run([exe, "-rtp", *extra, f"{base}\\src\\", f"{base}\\dst\\"], capture_output=True, text=True)
                codes.append(done.returncode)
            content = (base / "dst" / "f").read_bytes()
            print(f"read-only | -rtp {' '.join(extra)} | {name} | exits {codes}, {content!r}, {attributes(base / 'dst' / 'f')}, {done.stderr.strip()[:260]}", flush=True)


def without_administrator(action):
    """Runs `action` with a token that has no privilege and no use of the group Administrators."""
    security = ctypes.WinDLL("advapi32", use_last_error=True)
    handle = ctypes.POINTER(wintypes.HANDLE)

    class Member(ctypes.Structure):
        _fields_ = [("Sid", ctypes.c_void_p), ("Attributes", wintypes.DWORD)]

    K.GetCurrentProcess.restype = wintypes.HANDLE
    security.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, handle]
    security.CreateWellKnownSid.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]
    security.CreateRestrictedToken.argtypes = [
        wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD, ctypes.POINTER(Member), wintypes.DWORD, ctypes.c_void_p,
        wintypes.DWORD, ctypes.c_void_p, handle,
    ]
    security.ImpersonateLoggedOnUser.argtypes = [wintypes.HANDLE]

    def need(done):
        if not done:
            raise ctypes.WinError(ctypes.get_last_error())

    own, less = wintypes.HANDLE(), wintypes.HANDLE()
    need(security.OpenProcessToken(K.GetCurrentProcess(), 0xF01FF, ctypes.byref(own)))
    sid, size = ctypes.create_string_buffer(68), wintypes.DWORD(68)
    need(security.CreateWellKnownSid(26, None, sid, ctypes.byref(size)))
    member = Member(ctypes.addressof(sid), 0)
    need(security.CreateRestrictedToken(own, 1, 1, ctypes.byref(member), 0, None, 0, None, ctypes.byref(less)))
    need(security.ImpersonateLoggedOnUser(less))
    try:
        if ctypes.WinDLL("shell32").IsUserAnAdmin():
            raise RuntimeError("the token still counts as an administrator")
        return action()
    finally:
        need(security.RevertToSelf())


def mount_by_hand(directory, target):
    """Writes the reparse data of a mount point to `target` onto the empty `directory`."""
    directory.mkdir(exist_ok=True)
    K.DeviceIoControl.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD] + [ctypes.c_void_p, wintypes.DWORD] + [ctypes.c_void_p] * 2
    name = target.encode("utf-16-le")
    names = struct.pack("<4H", 0, len(name), len(name) + 2, 0) + name + bytes(4)
    data = struct.pack("<IHH", 0xA0000003, len(names), 0) + names
    held = K.CreateFileW(str(directory), 0x40000000, 7, None, 3, 0x02200000, None)
    if held == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    done = K.DeviceIoControl(held, 0x900A4, data, len(data), None, 0, ctypes.byref(wintypes.DWORD()), None)
    error = ctypes.get_last_error()
    K.CloseHandle(held)
    if not done:
        raise ctypes.WinError(error)


def owner(directory):
    """The owner of `directory` itself, not of what it leads to."""
    security = ctypes.WinDLL("advapi32")
    pointer = ctypes.POINTER(ctypes.c_void_p)
    security.GetSecurityInfo.argtypes = [wintypes.HANDLE, ctypes.c_int, wintypes.DWORD] + [pointer] * 5
    security.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.LPWSTR)]
    held = K.CreateFileW(str(directory), 0x20000, 7, None, 3, 0x02200000, None)
    if held == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    sid, whole, text = ctypes.c_void_p(), ctypes.c_void_p(), wintypes.LPWSTR()
    code = security.GetSecurityInfo(held, 1, 1, ctypes.byref(sid), None, None, None, ctypes.byref(whole))
    K.CloseHandle(held)
    if code or not security.ConvertSidToStringSidW(sid, ctypes.byref(text)):
        raise RuntimeError(f"no owner of {directory}, error {code}")
    return text.value


def registered(volume):
    """The paths under which the mount manager lists `volume`."""
    K.GetVolumePathNamesForVolumeNameW.argtypes = [wintypes.LPCWSTR, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
    names, size = ctypes.create_unicode_buffer(32768), wintypes.DWORD()
    if not K.GetVolumePathNamesForVolumeNameW(volume, names, 32768, ctypes.byref(size)):
        raise ctypes.WinError(ctypes.get_last_error())
    return [name for name in names[: size.value].split("\0") if name]


def final_path(directory):
    """The path of `directory` itself as its handle gives it, or the error."""
    K.GetFinalPathNameByHandleW.argtypes = [wintypes.HANDLE, wintypes.LPWSTR, wintypes.DWORD, wintypes.DWORD]
    held = K.CreateFileW(str(directory), 0x80, 7, None, 3, 0x02200000, None)
    if held == wintypes.HANDLE(-1).value:
        return f"not opened, error {ctypes.get_last_error()}"
    path = ctypes.create_unicode_buffer(32768)
    found = K.GetFinalPathNameByHandleW(held, path, 32768, 0)
    error = ctypes.get_last_error()
    K.CloseHandle(held)
    return path.value.removeprefix("\\\\?\\") if found else f"no path, error {error}"


def show_registered(when, volume, made):
    """Whether each entry of `made` is listed, by its path and by the path of its handle."""
    listed = [name.rstrip("\\").lower() for name in registered(volume)]
    for label, sub in made.items():
        by_handle = final_path(sub)
        tag = os.lstat(sub).st_reparse_tag if os.path.lexists(sub) else 0
        print(
            f"registered | {when} | {label} | reparse tag {tag:#x} | listed {str(sub).lower() in listed}, "
            f"by the path of its handle {by_handle.lower() in listed} ({by_handle})",
            flush=True,
        )
    print(f"registered | {when} | whole list | {listed}", flush=True)


def reattach(root, name):
    """Takes a volume of `make_volume` away and brings it back."""
    script = root / f"{name}-again.txt"
    script.write_text(f'select vdisk file="{root / name}.vhdx"\ndetach vdisk\nattach vdisk\n')
    tool("diskpart", "/s", str(script))
    limit = time.monotonic() + 120
    while not (root / name / "marker").exists():
        if time.monotonic() > limit:
            raise RuntimeError(f"{name} did not come back within 120 s")
        time.sleep(0.2)


def makers(root, kinds, volume):
    """Who can make each kind of `sub`, and which of them the mount manager knows.

    The entries are on a volume of their own, because the mount manager can read
    the reparse points of a volume again when that volume arrives.
    """
    host = make_volume(root, "ntfs", "host")
    (host / "marker").touch()
    (root / "ntfs" / "marker").touch()
    shared = host / "shared"
    shared.mkdir()
    tool("icacls", str(shared), "/grant", "*S-1-1-0:(OI)(CI)F")
    made = {}
    for kind, (_, make) in kinds.items():
        for place in ("new directory", "directory of the administrator"):
            sub = shared / f"{place} {kind}"
            if place != "new directory":
                sub.mkdir()
                tool("icacls", str(sub), "/setowner", "*S-1-5-32-544")
            try:
                without_administrator(lambda: make(sub))
                result = "made"
            except OSError as error:
                result = f"refused, error {error.winerror}"
            made[f"{kind}, {place}, user"] = sub
            print(f"mounts | {kind} | by a user without administrator rights, {place} | {result}, owner {owner(sub)}", flush=True)
    show_registered("at once, before a real one", volume, made)
    real = shared / "real"
    mount(real, volume)
    (shared / "parent").mkdir()
    mount(shared / "parent" / "real", volume)
    (shared / "parent").rename(shared / "renamed")
    made |= {"real mounted folder": real, "real mounted folder, parent renamed": shared / "renamed" / "real"}
    show_registered("at once", volume, made)
    started = time.perf_counter()
    for _ in range(200):
        registered(volume)
    print(f"registered | cost of one list | {(time.perf_counter() - started) / 200 * 1e6:.0f} us", flush=True)
    for name in ("host", "ntfs"):
        reattach(root, name)
        show_registered(f"after {name} was away", volume, made)


def mount(directory, volume):
    directory.mkdir(exist_ok=True)
    if not K.SetVolumeMountPointW(f"{directory}\\", volume):
        raise ctypes.WinError(ctypes.get_last_error())


def mounts(builds):
    """Whether a copy leaves the destination through `dest\\sub`, and who can make such a `sub`."""
    K.CreateFileW.restype = wintypes.HANDLE
    K.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p] + [wintypes.DWORD] * 2 + [wintypes.HANDLE]
    K.CloseHandle.argtypes = [wintypes.HANDLE]
    root = Path(tempfile.mkdtemp(prefix="mnt", dir=os.environ["RUNNER_TEMP"]))
    top = make_volume(root, "ntfs")
    shown = ctypes.create_unicode_buffer(64)
    if not K.GetVolumeNameForVolumeMountPointW(f"{top}\\", shown, 64):
        raise ctypes.WinError(ctypes.get_last_error())
    volume, outside = shown.value, root / "outside"
    stored = "\\??\\" + volume.removeprefix("\\\\?\\")
    outside.mkdir()
    (top / "folder").mkdir()
    kinds = {
        "mounted folder": (top, lambda sub: mount(sub, volume)),
        "mount point by hand": (top, lambda sub: mount_by_hand(sub, stored)),
        "mount point by hand to a folder": (top / "folder", lambda sub: mount_by_hand(sub, f"{stored}folder")),
        "junction": (outside, lambda sub: mount_by_hand(sub, f"\\??\\{outside}")),
    }
    makers(root, kinds, volume)
    sources = {"with sub": root / "src", "without sub": root / "bare"}
    (sources["with sub"] / "sub").mkdir(parents=True)
    (sources["with sub"] / "sub" / "new").write_bytes(b"new")
    sources["without sub"].mkdir()
    (sources["without sub"] / "f").write_bytes(b"f")
    delete = ["--delete", "--exclude=System*"]
    number = 0
    for options, source_name in (
        (["-r"], "with sub"),
        (["-rK"], "with sub"),
        (["-r", *delete], "with sub"),
        (["-rK", *delete], "with sub"),
        (["-r", *delete], "without sub"),
        (["-rK", *delete], "without sub"),
        (["-r", "--insecure-links"], "with sub"),
        (["-rK", "--insecure-links"], "with sub"),
        (["-r", "--insecure-links", *delete], "without sub"),
    ):
        source = sources[source_name]
        for kind, (behind, make) in kinds.items():
            for name, exe in builds:
                if name == "robocopy" and options != ["-r"]:
                    continue
                number += 1
                dest = root / f"d{number}"
                dest.mkdir()
                behind.mkdir(exist_ok=True)
                (behind / "new").unlink(missing_ok=True)
                (behind / "old").write_bytes(b"old")
                make(dest / "sub")
                if name == "robocopy":
                    command = [exe, str(source), str(dest), "/E", "/R:0"]
                elif name == "msys":
                    paths = [f"/{path.drive[0].lower()}{path.as_posix()[2:]}/" for path in (source, dest)]
                    command = [exe, *options, *paths]
                else:
                    command = [exe, *options, f"{source}\\", f"{dest}\\"]
                done = subprocess.run(command, capture_output=True, text=True, errors="replace")
                left = (behind / "new").exists() or not (behind / "old").exists()
                there = "+".join(leaf for leaf in ("old", "new") if (behind / leaf).exists()) or "nothing"
                sub = dest / "sub"
                still = "gone" if not os.path.lexists(sub) else "a link or mount" if os.lstat(sub).st_reparse_tag else "a directory"
                said = "" if name == "robocopy" else " ".join(done.stderr.split())[:200]
                print(
                    f"mounts | {' '.join(options)}, source {source_name} | {kind} | {name} | exit {done.returncode}, "
                    f"{'CHANGED behind the mount' if left else 'nothing changed behind it'}, behind it: {there}, "
                    f"sub is {still}, said: {said}",
                    flush=True,
                )


def linkdest(builds):
    """What the first and the second run with --link-dest print."""
    root = Path(tempfile.mkdtemp(prefix="link", dir=os.environ["RUNNER_TEMP"]))
    for number, options in enumerate((["-rti"], ["-rtii"], ["-rtvv"], ["-rtH", "-ii"], ["-rt", "--stats"])):
        for name, exe in builds:
            base = root / f"{number}{name}"
            (base / "src" / "d").mkdir(parents=True)
            (base / "src" / "d" / "f").write_bytes(b"f")
            os.link(base / "src" / "d" / "f", base / "src" / "d" / "g")
            for leaf, args in (
                ("basis", [options[0].rstrip("iv"), "src/", "basis/"]),
                ("first", [*options, "--link-dest=../basis", "src/", "dest/"]),
                ("second", [*options, "--link-dest=../basis", "src/", "dest/"]),
            ):
                done = subprocess.run([exe, *args], cwd=base, capture_output=True, text=True, errors="replace")
                if leaf == "basis":
                    continue
                shown = " / ".join(line for line in (done.stdout + done.stderr).splitlines() if line.strip())
                names = [os.stat(base / at / "d" / "f").st_ino for at in ("basis", "dest")]
                print(
                    f"linkdest | {' '.join(options)} | {leaf} run | {name} | exit {done.returncode}, "
                    f"one file {names[0] == names[1]} | {shown[:900]}",
                    flush=True,
                )


def loops():
    """Ways to copy 200 files of 4 MiB: the size of a write, and space reserved before the first."""
    K.CreateFileW.restype = wintypes.HANDLE
    K.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p] + [wintypes.DWORD] * 2 + [wintypes.HANDLE]
    K.CloseHandle.argtypes = [wintypes.HANDLE]
    for call in (K.ReadFile, K.WriteFile):
        call.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p, ctypes.c_void_p]
    K.SetFileInformationByHandle.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    K.CopyFileExW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR] + [ctypes.c_void_p] * 3 + [wintypes.DWORD]
    root = Path(tempfile.mkdtemp(prefix="loop", dir=os.environ["RUNNER_TEMP"]))
    size, count = 4 << 20, 200
    (root / "src").mkdir()
    block = os.urandom(size)
    for index in range(count):
        (root / "src" / f"f{index}").write_bytes(block)

    def need(done):
        if not done:
            raise ctypes.WinError(ctypes.get_last_error())

    def opened(path, access, disposition):
        handle = K.CreateFileW(str(path), access, 7, None, disposition, 0, None)
        need(handle != wintypes.HANDLE(-1).value)
        return handle

    def looped(chunk, reserve):
        buffer, moved = ctypes.create_string_buffer(chunk), wintypes.DWORD()

        def copy(source, target):
            reader, writer = opened(source, 0x80000000, 3), opened(target, 0x40000000, 1)
            if reserve:
                # FileAllocationInfo: the space, not the length.
                need(K.SetFileInformationByHandle(writer, 5, ctypes.byref(ctypes.c_longlong(size)), 8))
            while True:
                need(K.ReadFile(reader, buffer, chunk, ctypes.byref(moved), None))
                if not moved.value:
                    break
                need(K.WriteFile(writer, buffer, moved.value, ctypes.byref(moved), None))
            K.CloseHandle(reader)
            K.CloseHandle(writer)

        return copy

    ways = {"CopyFileExW": lambda source, target: need(K.CopyFileExW(str(source), str(target), None, None, None, 0))}
    for chunk in (128 << 10, 256 << 10, 1 << 20, 4 << 20):
        for reserve in (False, True):
            ways[f"{chunk >> 10} KiB{', reserved' if reserve else ''}"] = looped(chunk, reserve)
    taken = {way: [] for way in ways}
    names = list(ways)
    for turn in range(-1, 2 * len(names)):
        shift = turn % len(names)
        order = names[shift:] + names[:shift]
        if turn // len(names) % 2:
            order.reverse()
        for way in order:
            (root / "dst").mkdir()
            started = time.perf_counter()
            for index in range(count):
                ways[way](root / "src" / f"f{index}", root / "dst" / f"f{index}")
            took = time.perf_counter() - started
            shutil.rmtree(root / "dst")
            if turn >= 0:
                taken[way].append(took)
    for way, times in taken.items():
        low, high = interval(times)
        print(f"loops | {way} | median {statistics.median(times) * 1000:.1f} ms ({low * 1000:.1f} to {high * 1000:.1f})", flush=True)


def calls(builds):
    """What the kernel is asked for with 1,000 files, per build and case.

    Events carry the number of the process. The program's is known, so the calls of other programs are left out.
    """
    root = Path(tempfile.mkdtemp(prefix="calls", dir=os.environ["RUNNER_TEMP"]))
    deep_source(root, 1, 1000)
    trace, table = root / "trace.etl", root / "trace.csv"
    logger = "NT Kernel Logger"
    for name, exe in builds:
        for case, dest, options in (
            ("new files", "dest", []),
            ("unchanged", "dest", []),
            ("--link-dest, new destination", "linked", ["--link-dest=../dest"]),
            ("--link-dest, unchanged", "linked", ["--link-dest=../dest"]),
        ):
            tool("logman", "start", logger, "-p", "Windows Kernel Trace", "0x06000001", "-nb", "64", "256", "-bs", "1024", "-o", str(trace), "-ets")
            try:
                run = subprocess.Popen([exe, "-rt", *options, "src/", f"{dest}/"], cwd=root)
                code = run.wait()
            finally:
                tool("logman", "stop", logger, "-ets")
            tool("tracerpt", str(trace), "-o", str(table), "-of", "CSV", "-y")
            seen = collections.Counter()
            with open(table, encoding="utf-8", errors="replace", newline="") as file:
                rows = csv.reader(file)
                process = [title.strip() for title in next(rows)].index("PID")
                for fields in rows:
                    if fields and fields[0].strip() == "FileIo" and int(fields[process].strip(), 16) == run.pid:
                        seen[fields[1].strip()] += 1
            counted = ", ".join(f"{event} {number}" for event, number in seen.most_common())
            print(f"calls | {case} | {name} | exit {code} | {counted}", flush=True)
            trace.unlink()
            table.unlink()
        for dest in ("dest", "linked"):
            shutil.rmtree(root / dest)


GATE = 0.03


def timed(exe, args, root):
    started = time.perf_counter()
    subprocess.run([exe, *args], cwd=root, check=True)
    return time.perf_counter() - started


def sized(root, label, count, size):
    """New files of one size."""
    block = os.urandom(min(size, 4 << 20))
    for index in range(count):
        directory = root / "src" / f"d{index // 100}"
        directory.mkdir(parents=True, exist_ok=True)
        with open(directory / f"f{index}", "wb") as file:
            for _ in range(max(1, size // len(block))):
                file.write(block)

    def measure(exe):
        took = timed(exe, ["-rt", "src/", "dest/"], root)
        shutil.rmtree(root / "dest")
        return {label: took}

    return measure


CASES = (
    ("new files", "unchanged", [], "dest"),
    ("--link-dest, new destination", "--link-dest, unchanged", ["--link-dest=../dest"], "linked"),
    ("-K, new files, link inside", "-K, unchanged, link inside", ["-K"], "inside"),
)


def deep_source(root, depth, count):
    """`count` small files in the deepest of `depth` directories."""
    directory = root.joinpath("src", *(f"d{level}" for level in range(depth)))
    directory.mkdir(parents=True)
    for index in range(count):
        (directory / f"f{index}").write_text(str(index))


def link_inside(root):
    (root / "inside" / "real").mkdir(parents=True)
    os.symlink("real", root / "inside" / "d0", target_is_directory=True)


def deep(root, depth):
    """1,000 files copied anew."""
    deep_source(root, depth, 1000)

    def measure(exe):
        link_inside(root)
        took = {}
        for first, _, options, dest in CASES:
            took[f"depth {depth} | {first}"] = timed(exe, ["-rt", *options, "src/", f"{dest}/"], root)
        for *_, dest in CASES:
            shutil.rmtree(root / dest)
        return took

    return measure


def unchanged(root, depth, exe):
    """10,000 files that are there already; `exe` copies them once."""
    deep_source(root, depth, 10_000)
    link_inside(root)
    for _, _, options, dest in CASES:
        timed(exe, ["-rt", *options, "src/", f"{dest}/"], root)

    def measure(exe):
        return {
            f"depth {depth} | {again}, 10,000 files": timed(exe, ["-rt", *options, "src/", f"{dest}/"], root)
            for _, again, options, dest in CASES
        }

    return measure


def interval(ratios):
    """Bounds that hold the true median with at least 95 %, by the sign test."""
    count, below, tail = len(ratios), 0, 0
    while 2 * (tail + math.comb(count, below)) <= 0.05 * 2**count:
        tail += math.comb(count, below)
        below += 1
    if not below:
        raise SystemExit("speed needs at least 6 rounds")
    ordered = sorted(ratios)
    return ordered[below - 1], ordered[-below]


def compare(label, builds, taken):
    """Prints a row per build and returns whether the last build is shown to be within the gate."""
    base, last = builds[0][0], builds[-1][0]
    ratios = {name: [mine / first for mine, first in zip(taken[name], taken[base])] for name, _ in builds}
    bounds = {name: interval(ratios[name]) for name, _ in builds}
    low, high = bounds["control"]
    steady = 1 - GATE <= low and high <= 1 + GATE
    verdict = "no claim, the control spreads more than the gate"
    if steady:
        low, high = bounds[last]
        verdict = "within the gate" if high <= 1 + GATE else "OVER the gate" if low > 1 + GATE else "not decided"
    for name, _ in builds:
        low, high = bounds[name]
        print(
            f"{label} | {name} | median {statistics.median(taken[name]) * 1000:.1f} ms | "
            f"ratio to {base} {statistics.median(ratios[name]):.3f} ({low:.3f} to {high:.3f}) | "
            f"rounds {len(ratios[name])}{f' | {verdict}' if name == last else ''}",
            flush=True,
        )
    return verdict == "within the gate"


def speed(rounds, builds):
    """The unchanged trees take twice the `rounds`.

    Every build has each place in the order equally often when `rounds` is a multiple of twice their number.
    """
    if "control" not in dict(builds):
        raise SystemExit("speed needs a build with the name control")
    root = Path(tempfile.mkdtemp(prefix="speed", dir=os.environ["RUNNER_TEMP"]))
    workloads = [(lambda depth=depth: unchanged(root, depth, builds[0][1]), 2 * rounds) for depth in (1, 5, 10)]
    workloads += [(lambda depth=depth: deep(root, depth), rounds) for depth in (1, 5, 10)]
    workloads += [
        (lambda: sized(root, "10,000 x 4 KiB", 10_000, 4096), rounds),
        (lambda: sized(root, "200 x 4 MiB", 200, 4 << 20), rounds),
        (lambda: sized(root, "1 x 1 GiB", 1, 1 << 30), rounds),
    ]
    missed = []
    for workload, turns in workloads:
        measure = workload()
        taken = {}
        for turn in range(-1, turns):
            shift = turn % len(builds)
            order = builds[shift:] + builds[:shift]
            if turn // len(builds) % 2:
                order.reverse()
            for name, exe in order:
                for label, took in measure(exe).items():
                    if turn >= 0:
                        taken.setdefault(label, {}).setdefault(name, []).append(took)
        missed += [label for label, times in taken.items() if not compare(label, builds, times)]
        for left in root.iterdir():
            shutil.rmtree(left)
    if missed:
        raise SystemExit(f"not shown to be within {GATE:.0%}: {'; '.join(missed)}")


def main():
    mode, *rest = sys.argv[1:]
    rounds = int(rest.pop(0)) if mode == "speed" else 0
    builds = [tuple(item.split("=", 1)) for item in rest]
    if mode == "speed":
        speed(rounds, builds)
    elif mode in ("create", "streams", "loops"):
        {"create": create, "streams": streams, "loops": loops}[mode]()
    else:
        {"table": table, "volumes": volumes, "dedup": dedup, "readonly": read_only, "mounts": mounts, "linkdest": linkdest, "calls": calls}[mode](builds)


main()
