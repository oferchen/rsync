"""Temporary: counts the lookups of the Windows link check for each file.

A line is printed for each lookup, then the lines of a copy of 100 files are
counted. The tree is a throw-away checkout; nothing is written back.
"""
import os
import re
import subprocess
import sys
import tempfile

FILES = 100
EDITS = [
    ('crates/fast_io/src/win_dest_walk.rs', '        if std::fs::symlink_metadata(&next)?.is_symlink() {',
     '        eprintln!("#lookup");\n        if std::fs::symlink_metadata(&next)?.is_symlink() {'),
    ('crates/fast_io/src/win_dest_walk.rs', '            match link_target(&next)? {',
     '            eprintln!("#link");\n            match link_target(&next)? {'),
    ('crates/fast_io/src/same_fs.rs', '        let info = windows_file_info(path, true).ok()?;\n        Some((',
     '        eprintln!("#identity");\n        let info = windows_file_info(path, true).ok()?;\n        Some(('),
]
for file, old, new in EDITS:
    with open(file, encoding='utf-8', newline='') as handle:
        text = handle.read()
    if text.count(old) != 1:
        sys.exit(f'{file}: {text.count(old)} matches of:\n{old}')
    with open(file, 'w', encoding='utf-8', newline='') as handle:
        handle.write(text.replace(old, new))
subprocess.run(['cargo', 'build', '--locked', '-p', 'bin', '--bin', 'oc-rsync'], check=True)
program = os.path.abspath('target/debug/oc-rsync.exe')


def count(root, *args):
    done = subprocess.run([program, *args], cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    text = done.stderr.decode('utf-8', 'replace')
    rest = re.sub(r'(?m)^#(?:lookup|link|identity)\r?\n', '', text)
    if done.returncode or rest.strip():
        sys.exit(f'{args}: exit {done.returncode}\n{rest}')
    return [text.count(f'#{kind}') / FILES for kind in ('lookup', 'link', 'identity')]


print('| Depth | Case | Lookups per file | Links read per file | Opens for identity per file |')
print('|---|---|---|---|---|')
for depth in (1, 5, 10):
    parts = [f'd{level}' for level in range(depth)]
    # No link, a link inside at the first directory, and one at the last.
    for link in sorted({None, 0, depth - 1}, key=lambda level: -1 if level is None else level):
        with tempfile.TemporaryDirectory() as root:
            source = os.path.join(root, 'src', *parts)
            os.makedirs(source)
            for number in range(FILES):
                with open(os.path.join(source, f'f{number}'), 'w') as handle:
                    handle.write(str(number))
            os.mkdir(os.path.join(root, 'dest'))
            if link is not None:
                above = os.path.join(root, 'dest', *parts[:link])
                os.makedirs(os.path.join(above, 'real'))
                os.symlink('real', os.path.join(above, parts[link]), target_is_directory=True)
            options = '-rt' if link is None else '-rtK'
            what = '' if link is None else f', directory {link + 1} is a link inside'
            rows = [('new', (options, 'src/', 'dest/')), ('unchanged', (options, 'src/', 'dest/'))]
            if link is None:
                rows += [('--link-dest, new destination', ('-rt', '--link-dest=../dest', 'src/', 'next/')),
                         ('--link-dest, unchanged', ('-rt', '--link-dest=../dest', 'src/', 'next/'))]
            for name, args in rows:
                print(f'| {depth} | {name}{what} | ' + ' | '.join(f'{value:.2f}' for value in count(root, *args)) + ' |', flush=True)
