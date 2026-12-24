"""Temporary: proves on Windows that each part of the link check has a test.

windows_link_reverts.py --check             every edit still matches the tree
windows_link_reverts.py --compile           every edit compiles for Windows (on Linux)
windows_link_reverts.py --shard I N         run the I-th of N shares (from 0)

The tests run unchanged first and must pass. Then one edit at a time is applied,
the tests run again, and the files are written back. PROVEN: a test failed.
OPEN: no test failed. NO VERDICT: the build failed or no test ran.
The script fails on an edit that does not match, on NO VERDICT and on OPEN.
"""
import os
import re
import subprocess
import sys

WALK = 'crates/fast_io/src/win_dest_walk.rs'
PLACE = 'crates/fast_io/src/confinement.rs'
POINT = 'crates/fast_io/src/reparse_point.rs'
CALLS = 'crates/fast_io/src/destination_at.rs'
DELETE = 'crates/engine/src/delete/emitter/fs.rs'
COPY = 'crates/engine/src/local_copy/'
ATTRS = COPY + 'executor/directory/recursive/dir_metadata.rs'
CLEANUP = COPY + 'executor/cleanup.rs'


def lookup(file, argument):
    """The lookup of an entry as before: by its path, links followed."""
    return [(file, f'fast_io::destination_at::entry_metadata({argument})',
             f'std::fs::symlink_metadata({argument}).map(fast_io::EntryMetadata::Std)', 1)]


def removal(function, call):
    head = f'fn {function}(&self, path: &Path) -> io::Result<()> {{\n        '
    return [(DELETE, f'{head}{call}(fast_io::destination_at::resolve_entry(path)?)', f'{head}{call}(path)', 1)]


BACKUP = '''        #[cfg(windows)]
        if let Err(error) = fast_io::destination_at::resolve_entry(path)
            && fast_io::is_symlink_refusal(&error)
        {
            return Ok(step_over_delete_failure(
                context,
                false,
                entry_relative,
                &error,
            ));
        }
'''
RESOLVED = '        #[cfg(windows)]\n        let path = &*resolve_directory(path)?;\n'
LEAF = '    let is_dir = file_type.is_dir();\n\n    // upstream: delete.c:228 - back up an extraneous file before deletion only\n'
OTHER = 'LinkTarget::Relative(_) | LinkTarget::Other => return Err(refused()),'

# name: [(file, text, replacement, count)]
REVERTS = {
    'walk-off': [(WALK, 'if crate::confinement::session_optout_allowed() {',
                  'if crate::confinement::session_optout_allowed() || true {', 2)],
    'absolute-target': [(POINT, 'let relative = u32_at(16).is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);',
                         'let relative = u32_at(16).is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);\n'
                         '            if !relative {\n                return LinkTarget::Volume;\n            }', 1)],
    'target-from-drive-root': [(POINT, '''                .filter(|target| !target.has_root())
                .map(LinkTarget::Relative)''', '''                .map(|target| {
                    if target.has_root() {
                        LinkTarget::Volume
                    } else {
                        LinkTarget::Relative(target)
                    }
                })''', 1)],
    'junction': [(POINT, '.filter(|target| is_volume_root(target))', '.filter(|target| is_volume_root(target) || true)', 1)],
    'rise-above': [(WALK, 'if depth == 0 {\n                return Err(refused());\n            }',
                    'if depth == 0 {\n                current.pop();\n                continue;\n            }', 1)],
    'link-limit': [(WALK, OTHER, 'LinkTarget::Relative(_) => {}\n                LinkTarget::Other => return Err(refused()),', 1)],
    'links-never-followed': [(WALK, 'const MAX_LINKS: usize = 40;', 'const MAX_LINKS: usize = 0;', 1)],
    'full-path': [(PLACE, 'let full = full_path(path).ok()?;', 'let full = path.to_path_buf();', 1)],
    'identity': [(PLACE, '.or_else(|| remainder_by_identity(&entered.full, &full))',
                  '.or_else(|| remainder_by_identity(&entered.full, &full).filter(|_| false))', 1)],
    'entry-outside': [(WALK, 'Placement::Outside if outside == Outside::Refused => return Err(refused()),',
                       'Placement::Outside if outside == Outside::Refused && false => return Err(refused()),', 1)],
    'forget-earlier-destination': [('crates/core/src/client/run/mod.rs',
                                    '    fast_io::confinement::clear_entered_destination();', '    {}', 1)],
    'lookup-file': lookup(COPY + 'executor/file/copy/mod.rs', 'destination'),
    'lookup-directory': lookup(COPY + 'executor/directory/recursive/destination.rs', 'destination'),
    'lookup-checksum': lookup(COPY + 'executor/directory/recursive/checksum.rs', '&target_path'),
    'lookup-symlink': lookup(COPY + 'executor/special/mod.rs', 'destination'),
    'lookup-directory-attributes': lookup(COPY + 'executor/util.rs', 'path'),
    'lookup-implied-parent': lookup(COPY + 'executor/sources/orchestration.rs', '&destination_dir'),
    'lookup-implied-parent-time': lookup(ATTRS, '&dst_dir'),
    'delete-file': removal('unlink_file', 'fs::remove_file'),
    'delete-directory': removal('rmdir', 'fs::remove_dir'),
    'delete-symlink': removal('unlink_symlink', 'fs::remove_file'),
    'delete-device': removal('unlink_device', 'fs::remove_file'),
    'delete-special': removal('unlink_special', 'fs::remove_file'),
    'delete-tree': removal('remove_dir_all', 'fs::remove_dir_all'),
    'call-symlink-metadata': [(CALLS, 'std::fs::symlink_metadata(resolve_parent(path)?)', 'std::fs::symlink_metadata(path)', 1)],
    'call-metadata': [(CALLS, 'std::fs::metadata(resolve_parent(path)?)', 'std::fs::metadata(path)', 1)],
    'call-remove-file': [(CALLS, 'std::fs::remove_file(resolve_parent(path)?)', 'std::fs::remove_file(path)', 1)],
    'call-set-permissions': [(CALLS, RESOLVED + '        let mut permissions', '        let mut permissions', 1)],
    'call-set-mtime': [(CALLS, RESOLVED + '        crate::set_path_times', '        crate::set_path_times', 1)],
    'directory-attributes': [(ATTRS, '        && fast_io::is_symlink_refusal(&error)\n    {\n        #[cfg(feature = "acl")]',
                              '        && fast_io::is_symlink_refusal(&error)\n        && false\n    {\n        #[cfg(feature = "acl")]', 1)],
    'mode-compared': [(ATTRS, 'if acl_differs || mode_differs {', 'if acl_differs || mode_differs || metadata_options.permissions() {', 1)],
    'mode-reported': [(ATTRS, 'if acl_differs || mode_differs {', 'if acl_differs || (mode_differs && false) {', 1)],
    'acl-compared': [(ATTRS, 'preserve_acls && crate::local_copy::windows_acl_differs(source, destination)',
                      'preserve_acls || crate::local_copy::windows_acl_differs(source, destination)', 1)],
    'acl-reported': [(ATTRS, 'if acl_differs || mode_differs {', 'if (acl_differs && false) || mode_differs {', 1)],
    'backup-check': [(CLEANUP, BACKUP, '', 1)],
    'backup-check-in-dry-run': [(CLEANUP, BACKUP, '', 1),
                                (CLEANUP, LEAF, LEAF.replace('\n\n', '\n\n' + BACKUP, 1), 1)],
}
NEXTEST = ['cargo', 'nextest', 'run', '--locked', '--no-fail-fast', '--retries', '0']
# The unit tests of a crate run for the unchanged tree and for its own reverts.
TESTS = [
    ('', ['-p', 'bin', '--test', 'windows_keep_dirlinks']),
    ('crates/fast_io/', ['-p', 'fast_io', '--lib', '-E', 'test(win_dest_walk) + test(reparse_point)']),
    ('crates/engine/src/delete/emitter/', ['-p', 'engine', '--lib', '-E', 'test(windows_link)']),
    (COPY + 'executor/directory/recursive/checksum.rs', ['-p', 'engine', '--lib', '-E', 'test(windows_link)']),
]


def read(file):
    with open(file, encoding='utf-8', newline='') as handle:
        return handle.read()


def write(file, text):
    with open(file, 'w', encoding='utf-8', newline='') as handle:
        handle.write(text)


def edited(edits):
    """The changed text of each file; an edit that does not match ends the run."""
    texts = {}
    for file, old, new, count in edits:
        text = texts.get(file) or read(file)
        if text.count(old) != count:
            sys.exit(f'{file}: {text.count(old)} matches, {count} expected:\n{old}')
        texts[file] = text.replace(old, new)
    return texts


def command(args):
    environment = dict(os.environ)
    # The engine tests alone do not link on master either: the debug build of
    # zlib-ng wants isgraph() and no other object brings it in. This changes
    # only the link; the linker reads the variable LINK.
    if 'engine' in args:
        environment['LINK'] = '/INCLUDE:isgraph'
    done = subprocess.run(args, env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return done.returncode, re.sub(r'\x1b\[[0-9;]*m', '', done.stdout.decode('utf-8', 'replace')).replace('\r\n', '\n')


def run(name, files, tests=TESTS):
    failed = []
    for part, args in tests:
        if not any(file.startswith(part) for file in files):
            continue
        code, text = command(NEXTEST + args)
        summary = re.search(r'Summary \[.*?\] *(.*)', text)
        if not summary:
            print(text[-3000:])
            return 'NO VERDICT: the build failed or no test ran', []
        print(f'  {name}: {summary[1]}', flush=True)
        names = sorted(set(re.findall(r'(?:FAIL|TIMEOUT|ABORT)[A-Z0-9-]* \[.*?\] (?:\( *\d+/\d+\) )?\S+ (\S+)', text)))
        if bool(names) != bool(code):
            print(text[-3000:])
            return f'NO VERDICT: exit {code} with failed tests {names}', []
        for test in names:
            failed.append(test)
            message = re.search(r"thread '" + re.escape(test) + r"'[^\n]*panicked at ([^\n]*)\n((?:[^\n]*\n){1,4})", text)
            print(f'  {name} / {test}: ' + (message[1] + '\n' + '\n'.join(
                '      ' + line.strip()[:300] for line in message[2].splitlines()) if message else 'NO ASSERTION FOUND'), flush=True)
    return ('PROVEN' if failed else 'OPEN'), failed


def with_edit(changes, action):
    """Runs `action` on the changed files and writes them back."""
    before = {file: read(file) for file in changes}
    try:
        for file, text in changes.items():
            write(file, text)
        return action()
    finally:
        for file, text in before.items():
            write(file, text)


def main():
    changes = {name: edited(edits) for name, edits in REVERTS.items()}
    print(f'{len(changes)} reverts match the tree', flush=True)
    if sys.argv[1] == '--check':
        return
    if sys.argv[1] == '--compile':
        check = ['cargo', 'check', '--locked', '--target', 'x86_64-pc-windows-gnu', '-p', 'bin', '--bin', 'oc-rsync']
        bad = []
        for name, change in changes.items():
            code, text = with_edit(change, lambda: command(check))
            print(f'{name}: exit {code}', flush=True)
            if code:
                bad.append(name)
                print(text[-3000:])
        sys.exit(f'do not compile: {bad}' if bad else 0)
    share, shares = int(sys.argv[2]), int(sys.argv[3])
    # ONLY names the reverts to run again; empty runs all of them.
    names = os.environ.get('ONLY', '').split() or list(changes)
    if set(names) - set(changes):
        sys.exit(f'unknown: {set(names) - set(changes)}')
    red = []
    for part, args in TESTS:
        verdict, failed = run('unchanged', [part], [(part, args)])
        print(f'unchanged {" ".join(args)}: {"passed" if verdict == "OPEN" else verdict} {failed}', flush=True)
        if verdict != 'OPEN':
            red.append(args)
    if red:
        sys.exit(f'the unchanged tree must pass: {red}')
    verdicts = {}
    for name in names[share::shares]:
        verdict, failed = with_edit(changes[name], lambda: run(name, changes[name]))
        verdicts[name] = verdict
        print(f'{verdict} {name}: {", ".join(failed) or "none"}', flush=True)
    if subprocess.run(['git', 'diff', '--quiet']).returncode:
        sys.exit('the tree was not written back')
    bad = {name: verdict for name, verdict in verdicts.items() if verdict != 'PROVEN'}
    print(f'{len(verdicts) - len(bad)} of {len(verdicts)} proven')
    if bad:
        sys.exit(f'not proven: {bad}')


main()
