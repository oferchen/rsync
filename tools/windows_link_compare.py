"""Temporary: compares the commit under test with master on Windows.

windows_link_compare.py TESTED.exe MASTER.exe

Each case copies 1,000 files with both programs in turn. The operations are the
counters that Windows keeps for the process; one lookup of a name is several.
"""
import ctypes
import os
import statistics
import subprocess
import sys
import tempfile
import time

FILES = 1000
ROUNDS = 7
PROGRAMS = {'tested': os.path.abspath(sys.argv[1]), 'master': os.path.abspath(sys.argv[2])}


class Counters(ctypes.Structure):
    _fields_ = [(name, ctypes.c_ulonglong) for name in (
        'reads', 'writes', 'others', 'read_bytes', 'write_bytes', 'other_bytes')]


def copy(program, root, *args):
    start = time.perf_counter()
    process = subprocess.Popen([program, *args], cwd=root, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    text = process.communicate()[0]
    wall = time.perf_counter() - start
    if process.returncode or text.strip():
        sys.exit(f'{program} {args}: exit {process.returncode}\n{text}')
    counters = Counters()
    if not ctypes.windll.kernel32.GetProcessIoCounters(ctypes.c_void_p(int(process._handle)), ctypes.byref(counters)):
        sys.exit('no counters')
    return wall * 1000, counters.others / FILES


print('| Depth | Case | Other operations per file, tested | master | Median ms, tested | master | Tested / master |')
print('|---|---|---|---|---|---|---|')
for depth in (1, 5, 10):
    parts = [f'd{level}' for level in range(depth)]
    results = {}
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as root:
        source = os.path.join(root, 'src', *parts)
        os.makedirs(source)
        for number in range(FILES):
            with open(os.path.join(source, f'f{number}'), 'w') as handle:
                handle.write(str(number))
        for turn in range(ROUNDS + 1):
            for name in (list(PROGRAMS) if turn % 2 else list(PROGRAMS)[::-1]):
                dest, linked, inside = (f'{kind}{turn}{name}' for kind in ('dest', 'linked', 'inside'))
                os.mkdir(os.path.join(root, dest))
                os.makedirs(os.path.join(root, inside, 'real'))
                os.symlink('real', os.path.join(root, inside, parts[0]), target_is_directory=True)
                for case, args in (
                        ('new', ('-rt', 'src/', f'{dest}/')),
                        ('unchanged', ('-rt', 'src/', f'{dest}/')),
                        ('--link-dest, new destination', ('-rt', f'--link-dest=../{dest}', 'src/', f'{linked}/')),
                        ('--link-dest, unchanged', ('-rt', f'--link-dest=../{dest}', 'src/', f'{linked}/')),
                        ('-K, new, first directory is a link inside', ('-rtK', 'src/', f'{inside}/')),
                        ('-K, unchanged, first directory is a link inside', ('-rtK', 'src/', f'{inside}/'))):
                    result = copy(PROGRAMS[name], root, *args)
                    if turn:  # the first turn warms the cache
                        results.setdefault(case, {}).setdefault(name, []).append(result)
    for case, both in results.items():
        wall = {name: statistics.median(value[0] for value in values) for name, values in both.items()}
        calls = {name: statistics.median(value[1] for value in values) for name, values in both.items()}
        print(f'| {depth} | {case} | {calls["tested"]:.2f} | {calls["master"]:.2f} | {wall["tested"]:.0f} | '
              f'{wall["master"]:.0f} | {wall["tested"] / wall["master"]:.2f} |', flush=True)
