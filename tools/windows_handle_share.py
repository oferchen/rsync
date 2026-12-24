"""Temporary: what an open directory handle blocks on Windows.

windows_handle_share.py            the whole table
windows_handle_share.py ACTION ... one action, for the other process
"""
import ctypes
import os
import struct
import subprocess
import sys
import tempfile
from ctypes import wintypes

k = ctypes.WinDLL('kernel32', use_last_error=True)
nt = ctypes.WinDLL('ntdll')
H = wintypes.HANDLE
k.CreateFileW.restype = H
k.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, H]
k.CloseHandle.argtypes = [H]
k.MoveFileExW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD]
k.SetFileAttributesW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
k.SetFileInformationByHandle.argtypes = [H, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
INVALID = ctypes.c_void_p(-1).value
READ, WRITE, SHARE_DELETE = 1, 2, 4
LIST, TRAVERSE, ATTRIBUTES, SYNC, DELETE, WRITE_ATTR = 0x1, 0x20, 0x80, 0x100000, 0x10000, 0x100
BACKUP, NOFOLLOW = 0x02000000, 0x00200000


def open_directory(path, access, share):
    handle = k.CreateFileW(path, access, share, None, 3, BACKUP | NOFOLLOW, None)
    if handle == INVALID:
        raise ctypes.WinError(ctypes.get_last_error())
    return handle


def check(done):
    if not done:
        raise ctypes.WinError(ctypes.get_last_error())


def rename(source, target):
    check(k.MoveFileExW(source, target, 0))


def rename_posix(source, target):
    """FileRenameInfoEx (22) with REPLACE_IF_EXISTS | POSIX_SEMANTICS."""
    handle = open_directory(source, DELETE | SYNC, READ | WRITE | SHARE_DELETE)
    try:
        name = os.path.abspath(target).encode('utf-16-le')

        class Info(ctypes.Structure):
            _fields_ = [('flags', wintypes.DWORD), ('root', H), ('length', wintypes.DWORD),
                        ('name', ctypes.c_byte * (len(name) + 2))]
        info = Info(3, None, len(name))
        ctypes.memmove(info.name, name, len(name))
        check(k.SetFileInformationByHandle(handle, 22, ctypes.byref(info), ctypes.sizeof(info)))
    finally:
        k.CloseHandle(handle)


def replace_by_link(path, target):
    os.rmdir(path)
    os.symlink(target, path, target_is_directory=True)


def junction_in_place(path, target, access):
    """FSCTL_SET_REPARSE_POINT: an empty directory becomes a junction."""
    substitute, shown = ('\\??\\' + target).encode('utf-16-le'), target.encode('utf-16-le')
    names = substitute + b'\0\0' + shown + b'\0\0'
    data = struct.pack('<LHHHHHH', 0xA0000003, 8 + len(names), 0, 0, len(substitute), len(substitute) + 2, len(shown)) + names
    handle = open_directory(path, access, READ | WRITE | SHARE_DELETE)
    try:
        size = wintypes.DWORD()
        check(k.DeviceIoControl(H(handle), 0x900A4, data, len(data), None, 0, ctypes.byref(size), None))
    finally:
        k.CloseHandle(handle)


def children(path):
    """Create, rename over and delete a file in the directory."""
    for name in ('n1', 'n2'):
        with open(os.path.join(path, name), 'w') as handle:
            handle.write(name)
    os.replace(os.path.join(path, 'n1'), os.path.join(path, 'n2'))
    os.remove(os.path.join(path, 'n2'))
    os.mkdir(os.path.join(path, 'n3'))
    os.rmdir(os.path.join(path, 'n3'))


ACTIONS = {
    'rename': lambda root: rename(rf'{root}\p\a', rf'{root}\p\moved'),
    'rename, POSIX call': lambda root: rename_posix(rf'{root}\p\a', rf'{root}\p\moved'),
    'rename of the parent': lambda root: rename(rf'{root}\p', rf'{root}\moved'),
    'rename of the parent, POSIX call': lambda root: rename_posix(rf'{root}\p', rf'{root}\moved'),
    'delete (empty)': lambda root: os.rmdir(rf'{root}\p\a'),
    'delete, then a link at its name': lambda root: replace_by_link(rf'{root}\p\a', rf'{root}\out'),
    'junction in place, write access': lambda root: junction_in_place(rf'{root}\p\a', rf'{root}\out', 0x40000000),
    'junction in place, attribute access': lambda root: junction_in_place(rf'{root}\p\a', rf'{root}\out', WRITE_ATTR),
    'set read-only and back': lambda root: (check(k.SetFileAttributesW(rf'{root}\p\a', 0x11)),
                                            check(k.SetFileAttributesW(rf'{root}\p\a', 0x10))),
    'set the time': lambda root: os.utime(rf'{root}\p\a', (1e9, 1e9)),
    'create, replace, delete entries in it': lambda root: children(rf'{root}\p\a'),
    'open it for delete access': lambda root: k.CloseHandle(
        open_directory(rf'{root}\p\a', DELETE, READ | WRITE | SHARE_DELETE)),
    'open it without sharing delete': lambda root: k.CloseHandle(
        open_directory(rf'{root}\p\a', LIST, READ | WRITE)),
}


def attempt(action, root):
    try:
        ACTIONS[action](root)
        return 'ok'
    except OSError as error:
        return f'error {error.winerror}'


class Name(ctypes.Structure):
    _fields_ = [('length', wintypes.USHORT), ('maximum', wintypes.USHORT), ('buffer', wintypes.LPWSTR)]


class Attributes(ctypes.Structure):
    _fields_ = [('length', wintypes.ULONG), ('root', H), ('name', ctypes.POINTER(Name)),
                ('flags', wintypes.ULONG), ('security', ctypes.c_void_p), ('quality', ctypes.c_void_p)]


class Status(ctypes.Structure):
    _fields_ = [('status', ctypes.c_void_p), ('information', ctypes.c_void_p)]


def create_beneath(directory, leaf):
    """NtCreateFile of a new file relative to the held handle."""
    name = Name(len(leaf) * 2, len(leaf) * 2, leaf)
    attributes = Attributes(ctypes.sizeof(Attributes), directory, ctypes.pointer(name), 0x40, None, None)
    handle, status = H(), Status()
    code = nt.NtCreateFile(ctypes.byref(handle), wintypes.DWORD(0x40000000 | SYNC), ctypes.byref(attributes),
                           ctypes.byref(status), None, 0x80, READ | WRITE | SHARE_DELETE, 2, 0x20 | 0x40 | 0x200000,
                           None, 0)
    if code & 0xffffffff:
        return f'status {code & 0xffffffff:#x}'
    k.CloseHandle(handle)
    return 'ok'


def fixture():
    root = tempfile.mkdtemp()
    os.makedirs(rf'{root}\p\a')
    os.mkdir(rf'{root}\out')
    return root


def other_process(action, root):
    done = subprocess.run([sys.executable, __file__, action, root], capture_output=True, text=True)
    return done.stdout.strip() or f'failed: {done.stderr.strip()[-200:]}'


HELD = {
    'none': None,
    'list, share all': (LIST | TRAVERSE | ATTRIBUTES | SYNC, READ | WRITE | SHARE_DELETE),
    'list, no share delete': (LIST | TRAVERSE | ATTRIBUTES | SYNC, READ | WRITE),
    'attributes only, no share delete': (ATTRIBUTES | SYNC, READ | WRITE),
    'list, share read only': (LIST | TRAVERSE | ATTRIBUTES | SYNC, READ),
    'a file in it, as a copy has': 'file',
}


def hold(held, root):
    if held == 'file':
        handle = k.CreateFileW(rf'{root}\p\a\temp', 0x40000000, READ | WRITE | SHARE_DELETE, None, 2, 0x80, None)
        if handle == INVALID:
            raise ctypes.WinError(ctypes.get_last_error())
        return handle
    return held and open_directory(rf'{root}\p\a', *held)


def main():
    if len(sys.argv) == 3:
        print(attempt(sys.argv[1], sys.argv[2]))
        return
    print('| Action on the held directory `p\\a` | By | ' + ' | '.join(HELD) + ' |')
    print('|---' * (len(HELD) + 2) + '|')
    for action in ACTIONS:
        for who, act in (('this process', attempt), ('another process', other_process)):
            cells = []
            for held in HELD.values():
                root = fixture()
                handle = hold(held, root)
                cells.append(act(action, root))
                if handle:
                    k.CloseHandle(handle)
            print(f'| {action} | {who} | ' + ' | '.join(cells) + ' |', flush=True)
    print()
    print('A new file relative to the handle, after the directory was moved and a link to `out` took its name:')
    root = fixture()
    handle = open_directory(rf'{root}\p\a', *HELD['list, share all'])
    print('rename:', attempt('rename', root))
    os.symlink(rf'{root}\out', rf'{root}\p\a', target_is_directory=True)
    print('create:', create_beneath(handle, 'new'))
    print('in p\\moved:', os.listdir(rf'{root}\p\moved'), 'in out:', os.listdir(rf'{root}\out'))
    k.CloseHandle(handle)
    print('After the directory was deleted under the handle:')
    root = fixture()
    handle = open_directory(rf'{root}\p\a', *HELD['list, share all'])
    print('delete:', attempt('delete, then a link at its name', root), 'create:', create_beneath(handle, 'new'),
          'in out:', os.listdir(rf'{root}\out'))
    k.CloseHandle(handle)

    for held in ('list, share all', 'list, no share delete', 'list, share read only'):
        print(f'After the held directory became a junction to out in place ({held}):')
        root = fixture()
        handle = open_directory(rf'{root}\p\a', *HELD[held])
        print('  junction:', attempt('junction in place, attribute access', root),
              'create by handle:', create_beneath(handle, 'by-handle'))
        try:
            with open(rf'{root}\p\a\by-path', 'w'):
                pass
            print('  create by path: ok')
        except OSError as error:
            print('  create by path: error', error.winerror)
        print('  in out:', os.listdir(rf'{root}\out'))
        k.CloseHandle(handle)


main()
