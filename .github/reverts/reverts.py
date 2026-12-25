"""Takes back one part of the fix at a time; each must make a test fail.

usage: reverts.py check | PART PARTS
"""
import re, subprocess, sys, time, os
R='crates/transfer/src/receiver/'
M=[
('apply under -n (the reported bug)',R+'transfer/replay.rs','            if self.config.flags.skip_dest_writes() {\n                files_transferred += 1;','            if false {\n                files_transferred += 1;'),
('no quick check for wants',R+'transfer/replay.rs','        if self.config.flags.dry_run {\n            self.retain_dry_run','        if false {\n            self.retain_dry_run'),
('list-only asks for updates',R+'transfer/replay.rs','        if self.config.flags.list_only {\n            return Ok(());','        if false {\n            return Ok(());'),
('no listing',R+'transfer/replay.rs','self.publish_list_only_entries(&mut stats, writer)?;','if false { self.publish_list_only_entries(&mut stats, writer)?; }'),
('list-only walks dirs',R+'transfer/replay.rs','let walk_dirs = !self.config.flags.skip_dest_writes();','let walk_dirs = !self.config.flags.dry_run;'),
('created not counted',R+'transfer/replay.rs','        if self.config.flags.skip_dest_writes()\n            && u32::from(attrs.iflags)','        if false\n            && u32::from(attrs.iflags)'),
('discarded data not counted, site 1',R+'transfer/replay.rs','                literal_data += discarded.literal_bytes;','                literal_data += 0 * discarded.literal_bytes;',0),
('discarded data not counted, site 2',R+'transfer/replay.rs','                literal_data += discarded.literal_bytes;','                literal_data += 0 * discarded.literal_bytes;',1),
('discarded matches not counted, site 1',R+'transfer/replay.rs','                matched_data += discarded.matched_bytes;','                matched_data += 0 * discarded.matched_bytes;',0),
('discarded matches not counted, site 2',R+'transfer/replay.rs','                matched_data += discarded.matched_bytes;','                matched_data += 0 * discarded.matched_bytes;',1),
('hard-link name dropped',R+'transfer/replay.rs','                        attrs.xname.as_deref(),\n                    )?;','                        None,\n                    )?;'),
('reference dirs ignored',R+'transfer/candidates.rs','            iflags & ItemFlags::ITEM_IS_NEW == 0\n                || !reference','            iflags & ItemFlags::ITEM_IS_NEW == 0\n                || iflags != 0\n                || !reference'),
('echo sets attributes under list-only',R+'transfer/echo_attrs.rs','|| flags.skip_dest_writes()','|| flags.dry_run'),
('echo sets attributes under -n',R+'transfer/echo_attrs.rs','|| flags.skip_dest_writes()','|| flags.list_only'),
('listing events replaced','crates/core/src/client/run/batch.rs','!events.is_empty() && !config.list_only()','!events.is_empty()'),
('xattr values read under -n',R+'transfer/replay.rs','self.config.flags.xattrs && !self.config.flags.dry_run','self.config.flags.xattrs'),
('passed lists stay live',R+'transfer/replay.rs','self.replay_freed_lists = freed_lists;','self.replay_freed_lists = 0;'),
('no read after the statistics',R+'transfer/replay.rs','            self.expect_end_of_batch(reader, ndx_read_codec)?;','            let _ = &ndx_read_codec;'),
('one goodbye index at 31',R+'transfer/replay.rs','self.protocol.supports_extended_goodbye()','false'),
('goodbye stage not set',R+'transfer/replay.rs','self.replay_stage = ReplayStage::Goodbye;','self.replay_stage = ReplayStage::Rows;'),
('sum head bounds dropped',R+'transfer/replay.rs','SumHead::read_echoed(reader, protocol_version, digest_len as u32)?','{ let _ = protocol_version; SumHead::read(reader)? }'),
('range checked after the names',R+'ndx_stream.rs','return Err(file_list_index_not_live(ndx, first, last, sink.role()));','return Err(match SenderAttrs::read_names(reader, iflags) {\n            Err(error) => error,\n            Ok(_) => file_list_index_not_live(ndx, first, last, sink.role()),\n        });'),
('name of 4096 accepted',R+'wire.rs','const MAX_XNAME_LEN: usize = 4095;','const MAX_XNAME_LEN: usize = 4096;'),
('literal buffered whole','crates/transfer/src/delta_apply/applicator.rs','scratch.resize(crate::constants::CHUNK_SIZE, 0);','scratch.resize(len, 0);'),
('attribute step silent',R+'transfer/replay.rs','                    self.report_refused_echo_attrs(writer, &entry, &attrs)?;\n',''),
('attribute step under -n',R+'transfer/echo_attrs.rs','            || flags.dry_run\n            || !flags.xattrs','            || !flags.xattrs'),
('chgrp not reported',R+'transfer/echo_attrs.rs','if new_owner || new_group {','if new_owner {'),
('times not reported',R+'transfer/echo_attrs.rs','if !times_kept && (new_mtime || new_atime) {','if false && !times_kept && (new_mtime || new_atime) {'),
('fake-super stat not reported',R+'transfer/echo_attrs.rs','steps.push(RefusedStep::FakeStat);','let _ = RefusedStep::FakeStat;'),
('obstacle ignored',R+'directory/obstacle.rs','        if emptied {\n            return Ok(true);','        if emptied || true {\n            return Ok(true);'),
('obstacle not emptied by --force',R+'directory/obstacle.rs','let emptied = if self.del_recurse() {','let emptied = if self.del_recurse() && !self.config.flags.dry_run {'),
('code 12 kept to the receiver','crates/core/src/client/run/batch.rs','error.at_goodbye() || code == ExitCode::StreamIo','error.at_goodbye()'),
('goodbye below 31 as above','crates/core/src/client/run/batch.rs','error.at_goodbye() && error.protocol() < 31','false && error.protocol() < 31'),
('list-only step writes',R+'transfer/echo_attrs.rs','        let lines: Vec<String> = match std::fs::symlink_metadata(entry.path()) {','        let _ = std::fs::set_permissions(entry.path(), std::os::unix::fs::PermissionsExt::from_mode(entry.mode() & 0o7777));\n        let lines: Vec<String> = match std::fs::symlink_metadata(entry.path()) {'),
('rows in walk order',R+'itemize.rs','self.replay_stage.past_file_list()','false'),
('skip notice before the rows',R+'transfer/replay.rs','            self.defer_itemize = false;','            self.defer_itemize = self.config.flags.list_only;'),
('late list accepted',R+'ndx_stream.rs','            if after_flist_eof\n','            if false && after_flist_eof\n'),
('late list refused by the receiver',R+'replay_error.rs','return Some(if stage == ReplayStage::ListForwardedTooLate {','return Some(if false && stage == ReplayStage::ListForwardedTooLate {'),
('end of the file list as before',R+'transfer/replay.rs','self.replay_stage = ReplayStage::FileList;','self.replay_stage = ReplayStage::Setup;'),
('end of the file list as in a row',R+'replay_error.rs','.then_some(ReplayStreamFault::EofInFileList)','.then_some(ReplayStreamFault::Eof)'),
('listing lost on failure','crates/core/src/client/run/batch.rs','list_only_entries: ctx.unfinished_listing()','list_only_entries: ctx.unfinished_listing().split_off(ctx.unfinished_listing().len())'),
('format rows lost on failure','crates/core/src/client/run/batch.rs','listing.with_events(rows)','{ let _ = rows; listing }'),
('sub-list listed too early',R+'transfer/replay.rs','        if !self.config.flags.list_only || self.replay_listed_lists == 0 {\n            return Vec::new();\n        }\n        let listed = &self.ndx_segments[..self.replay_listed_lists];\n        let end = self.segment_end(self.replay_listed_lists - 1);','        let listed = &self.ndx_segments[..];\n        let end = self.file_list.len();'),
('sub-list not listed after a transfer row',R+'transfer/replay.rs','                self.replay_listed_lists = self.ndx_segments.len();\n                wanted.take','                wanted.take'),
('sub-list not listed after a done list',R+'transfer/replay.rs','                self.replay_listed_lists = self.ndx_segments.len();\n                if inc_recurse','                if inc_recurse'),
('directory listed without its sub-list',R+'transfer/replay.rs','!self.file_list[*idx].is_dir() || heads.contains(idx)','!self.file_list[*idx].is_dir() || heads.contains(idx) || true'),
('listing in list order',R+'itemize.rs','let heads = self.sub_list_heads();','let heads: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();'),
('discarded token length refused','crates/transfer/src/delta_apply/applicator.rs','        TokenReader::read_token_of_any_length,','        TokenReader::read_token,'),
('end of the header as before','crates/core/src/client/run/batch.rs','if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>','if false && io_err.kind() == std::io::ErrorKind::UnexpectedEof =>'),
('end inside a written row as before',R+'transfer/replay.rs','self.replay_stage = ReplayStage::WrittenRows;','self.replay_stage = ReplayStage::Setup;'),
('negative xattr length as before',R+'wire.rs','    if raw_len < 0 {\n        // upstream: io.c:2135','    if false {\n        // upstream: io.c:2135'),
('long xattr value as before',R+'wire.rs','    if raw_len as usize > MAX_XATTR_VALUE_BYTES {\n        return Err(protocol','    if false {\n        return Err(protocol'),
('xattr number wraps',R+'wire.rs','    prior_req.checked_add(rel_pos).ok_or_else(|| {','    Some(prior_req.wrapping_add(rel_pos)).ok_or_else(|| {'),
('name refused with the old code',R+'wire.rs','        return Err(protocol::protocol_violation(format!(\n            "over-long','        return Err(io::Error::other(format!(\n            "over-long'),
('blocked file not reported under -n',R+'transfer/replay.rs','                && !self.dry_run_makes_way(','                && false && !self.dry_run_makes_way('),
('unknown flags as unchanged',R+'wire.rs','ItemFlags::ITEM_MISSING_DATA\n        };','0\n        };'),
('unknown flags at every protocol',R+'wire.rs','if protocol.supports_iflags() {\n            0','if false {\n            0'),
('client listing checks the destination','crates/core/src/client/run/mod.rs','    Some(if config.list_only() {\n        PathBuf::new()','    Some(if false {\n        PathBuf::new()'),
('one remote operand not checked','crates/core/src/client/run/mod.rs','config.list_only() && sources.is_empty()','false && sources.is_empty()'),
('server listing checks the destination',R+'transfer/setup/context.rs','let working_dir = if self.config.flags.list_only {','let working_dir = if false {'),
('daemon listing ignores the module root',R+'transfer/setup/context.rs','                .served_module_root()\n                .unwrap_or(Path::new(""))','                .served_module_root()\n                .filter(|_| false)\n                .unwrap_or(Path::new(""))'),
('deletion limit not settled',R+'transfer.rs','        self.settle_delete_limit(writer, stats);\n        self.touch_up_dirs(\n            dest_dir,\n            #[cfg(unix)]\n            sandbox.map','        if false {\n            self.settle_delete_limit(writer, stats);\n        }\n        self.touch_up_dirs(\n            dest_dir,\n            #[cfg(unix)]\n            sandbox.map'),
]
FIRST=['apply under -n (the reported bug)','list-only asks for updates','no quick check for wants','list-only walks dirs','echo sets attributes under list-only','echo sets attributes under -n','list-only step writes','attribute step under -n','obstacle not emptied by --force','obstacle ignored','blocked file not reported under -n','deletion limit not settled','created not counted','hard-link name dropped','reference dirs ignored','client listing checks the destination','one remote operand not checked','server listing checks the destination','daemon listing ignores the module root','listing events replaced','no listing']
TESTS = ['rsh_row_fields_push_pull', 'read_batch_dry_run', 'read_batch_dry_run_dest_shapes',
         'read_batch_dry_run_exit_codes', 'list_only_working_directory']
COUNT = 29
CMD = ['cargo', 'nextest', 'run', '--color', 'never', '--locked', '--retries', '0', '--no-fail-fast', '--all-features']
for package in ('bin', 'protocol', 'transfer', 'core', 'cli'): CMD += ['-p', package]
for test in TESTS: CMD += ['--test', test]
CMD += ['-E', ' or '.join('binary(%s)' % test for test in TESTS)]
FAIL = re.compile(r'^ +(FAIL|TIMEOUT|SIG[A-Z]+|ABORT|LEAK-FAIL) \[.*?\] +(?:\( *\d+/\d+\) +)?(\S+) (\S.*?) *$', re.M)
PANIC = re.compile(r"thread '([^']+)'(?: \(\d+\))? panicked at ([^\n]*)\n *([^\n]*)")
# A test that skips itself; rsync's own `skipping ...` messages do not count.
SKIP = re.compile(r'^ *(?!skipping (?:file deletion|non-regular file|directory|mount-point dir)\b)'
                  r'(?:skip(?:ped|ping)?\b.*|not root\b.*)$', re.M | re.I)
OUT = 'revert-logs'

def verdict(text):
    """What one run proves, with the failing tests and their assertions."""
    if 'Nextest run ID' not in text: return 'NO-BUILD', []
    failed = sorted(set(FAIL.findall(text)))
    if not failed: return 'SURVIVED', []
    panics = {}
    for name, place, message in PANIC.findall(text): panics.setdefault(name, (place, message))
    rows = [(kind, binary, name) + panics.get(name, ('', '')) for kind, binary, name in failed]
    return ('CAUGHT' if any(row[0] == 'FAIL' and row[3] for row in rows) else 'LOOK'), rows

def run(extra, log):
    done = subprocess.run(CMD + extra, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors='replace')
    with open(os.path.join(OUT, log), 'w') as f: f.write(done.stdout)
    return done.returncode, done.stdout

def apply(path, old, new, site):
    parts = open(path).read().split(old); at = site[0] if site else 0
    if len(parts) - 1 != (2 if site else 1): return None
    return old.join(parts[:at + 1]) + new + old.join(parts[at + 1:])

names = [m[0] for m in M]
assert len(M) == 62 and len(set(names)) == 62 and set(FIRST) <= set(names)
order = [M[names.index(name)] for name in FIRST] + [m for m in M if m[0] not in FIRST]
if sys.argv[1] == 'check':
    bad = [m[0] for m in order if apply(m[1], m[2], m[3], m[4:]) is None]
    print(len(order), 'reverts, not applicable:', bad); sys.exit(bool(bad))

part, parts = int(sys.argv[1]), int(sys.argv[2]); os.makedirs(OUT, exist_ok=True)
code, text = run(['--success-output', 'immediate'], '00-unchanged.log')
passed = re.search(r'(\d+) tests? run: (\d+) passed', text); skips = SKIP.findall(text)
print('UNCHANGED exit', code, passed and passed.group(0), 'skip lines:', skips, flush=True)
if code or not passed or passed.groups() != (str(COUNT), str(COUNT)) or skips:
    print(text[-6000:]); sys.exit('the unchanged tree is not green with all %d tests' % COUNT)
bad = 0; lines = []
for m in order[part - 1::parts]:
    name, path, old, new = m[:4]; number = names.index(name) + 1; start = time.time()
    with open(path) as f: original = f.read()
    changed = apply(path, old, new, m[4:])
    if changed is None: result, rows, text = 'NOT-APPLIED', [], ''
    else:
        try:
            with open(path, 'w') as f: f.write(changed)
            text = run([], '%02d.log' % number)[1]
        finally:
            with open(path, 'w') as f: f.write(original)
        result, rows = verdict(text)
    lines.append('%s %02d %s (%d s)' % (result, number, name, time.time() - start))
    lines += ['      %s %s %s | %s | %s' % (*row[:4], row[4][:200]) for row in rows]
    print('\n'.join(lines[-1 - len(rows):]), flush=True)
    if result == 'NO-BUILD': print(text[-3000:], flush=True)
    bad += result != 'CAUGHT'
dirty = subprocess.run(['git', 'status', '--porcelain', '--untracked-files=no'], capture_output=True, text=True).stdout
lines.append('PART %d of %d: %d reverts, not caught: %d%s' % (part, parts, len(order[part - 1::parts]), bad, ', TREE CHANGED' if dirty else ''))
print(lines[-1])
if 'GITHUB_STEP_SUMMARY' in os.environ:
    with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as f: f.write('```\n' + '\n'.join(lines) + '\n```\n')
sys.exit(bool(bad or dirty))
