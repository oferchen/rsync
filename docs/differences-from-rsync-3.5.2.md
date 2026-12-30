# Differences from rsync 3.5.2

oc-rsync aims to behave exactly like rsync 3.5.2: the same options, wire bytes,
messages and exit codes. This page lists the places where it does not, on
purpose. Anything that differs and is not listed here is a defect; please
report it.

The page has four parts:

1. [Behaviour kept on purpose](#1-behaviour-kept-on-purpose)
2. [Upstream fixes adopted ahead of an rsync release](#2-upstream-fixes-adopted-ahead-of-an-rsync-release)
3. [oc-rsync extensions](#3-oc-rsync-extensions)
4. [Platform differences](#4-platform-differences)

Performance work that changes no output, exit code or wire byte (parallel
hashing, io_uring, reflinks, buffer pools) is not a difference in this sense
and is described in the [README](../README.md).

## 1. Behaviour kept on purpose

Each row says what oc-rsync does, why, and how to see it.

| What | Why | How to observe |
|---|---|---|
| Protocols 28 to 33 only. rsync 3.5.2 still accepts peers down to protocol 20. | Protocols below 28 belong to rsync releases older than 2.6.1 (2004) and are not tested against. | A connection that would run at protocol 27 or lower is refused. `--protocol=20` to `27` is still accepted on a local copy, where the value has no effect. |
| A daemon `hosts deny` rule that names an address refuses a peer whose address text cannot be parsed (for example `08.1.2.3`, taken from the environment of a daemon run over a remote shell). rsync 3.5.2 lets such a peer through, because the address never matches. | A deny rule that cannot be proved not to name the peer must refuse it. `hosts allow` still admits only a peer it can prove. | Run a daemon over a remote shell with `hosts deny = 8.1.2.3` and a peer reported as `08.1.2.3`: oc-rsync refuses the connection. |
| A daemon refuses a client's `--copy-dest`, `--link-dest` or `--compare-dest` when a rule hides a directory above the one it names. The exit code is 1 and can differ from rsync 3.5.2. | A rule that hides a directory hides everything below it, and the option must not give access to that. | The client prints `Your options have been rejected by the server.` |
| This holds also when another rule includes the named directory itself. A setup that uses `filter = + /a/b - /a` and `--copy-dest=/a/b` must include `/a` too: `filter = + /a + /a/b/*** - /a/***`. The exit code can differ from rsync 3.5.2. | As above: an include does not reach below a hidden directory. | With the second filter the option is accepted, with the first it is refused. |
| When another program removes the whole `--backup-dir` during a local copy or a pull, oc-rsync makes it again for the next file below a subdirectory, keeps the backup there and exits 0. rsync 3.5.3 does so for a file it deletes, but ends with exit 11 at a file it replaces. | Both programs make a missing subdirectory again, and the old file is safe either way. | Move the backup directory away while a large file is copied, with a later file in the same subdirectory changed in the source. |
| When another program removes the whole `--backup-dir` during a push over a remote shell, a file that `--delete` would remove stays, with `delete_file: make_backup(NAME) failed: Permission denied (13)` and exit 23. rsync 3.5.3 makes the directory again and deletes the file. | On Linux the server may write only below the directories that it was given at its start. A directory made later under the same name is not one of them. | As above, with `--delete-after` on a push. |
| On a push over a remote shell, a symlink to a directory inside the `--backup-dir` tree is replaced by a directory when it leads out of it, and the backup is written there, exit 0. rsync 3.5.3 keeps the symlink and writes the backup behind it, if the subdirectory that it needs exists there. | On Linux the server may write only below the directories that it was given at its start. A local copy and a pull keep the symlink like rsync 3.5.3. | Push a changed `a/b/f` with `-b --backup-dir=/bak`, where `/bak/a` is a symlink to a directory that contains `b`. |
| With `--delay-updates`, when the `--backup-dir` itself cannot be made, oc-rsync prints `backup mkdir "DIR" failed: ...` for each file that it therefore leaves alone, and exits 23. rsync 3.5.3 prints nothing and exits 0. | The files were not updated, and a script must be able to see that. The old files stay with both programs. | Not as root: `chmod 555 ro`, then `rsync -rb --delay-updates --backup-dir=$PWD/ro/bak src/ dst/` with a changed file. |
| A directory below `--backup-dir` that the user owns but may not write to is left as it is: the file keeps its old contents, and the run exits 23 with `--delay-updates` and 11 without it. rsync 3.5.3 makes the directory writable for a moment, makes the backup, and gives the mode back. | Not implemented yet. No data is lost: a file is never replaced without its backup. | Not as root: `chmod 555 bak/s`, then `rsync -rb --delay-updates --backup-dir=$PWD/bak src/ dst/` with a changed `s/f`. |
| When a backup file cannot be created, oc-rsync prints one line, `keep_backup failed: ...`. rsync 3.5.3 prints `open "NAME": ...` before it. With `--delay-updates`, a local copy that cannot make a backup leaves no copy of the new data in `.~tmp~`. | The one line names both files and the reason. A local copy makes the backup before it copies the file. | Not as root: `chmod 555 bak`, then `rsync -rb --delay-updates --backup-dir=$PWD/bak src/ dst/` with a changed file. |
| In a push into a subdirectory, a daemon judges a client's `--copy-dest`, `--link-dest` or `--compare-dest` that begins with `..` by the directory it leads to: refused when a rule hides that directory, accepted when none does. The exit code can differ from rsync 3.5.2. | The directory that the module's rules judge is always the one that is opened. | The exit code of the client, and the text above when it is refused. |
| A daemon module with `path = /`, or with `use chroot = yes` and no inner `/./`, removes `x/..` from a client's `--copy-dest`, `--link-dest` or `--compare-dest` before it opens the directory. rsync 3.5.2 leaves it to the operating system there, so a missing `x` makes it ignore the directory. | The directory that the module's rules judge is always the one that is opened. | `path = /`, no `/d/x`, and `rsync -t --copy-dest=/d/x/../open f host::m/d/`: oc-rsync uses `/d/open`. |
| When the client asks a dry run of the daemon alone (`-M-n` without `-n`), the daemon ends the session at the first file that would have to be sent. The daemon ends with exit code 2. Over TCP from protocol 31 on, the client does too, as with rsync 3.5.2, but a push of few files ends at once and does not wait. When the daemon is started with `--server --daemon`, as over a remote shell, a client that pulls over old files also ends with 2; with rsync 3.5.2 that message is lost and the client ends with 12. | A dry run sends no file data, so the client would wait for something that never comes. | `rsync -t -M-n f host::mod/` prints `Your options have been rejected by the server.` |
| A daemon `hosts deny` rule that names a host refuses a peer whose name could not be resolved. | oc-rsync applies `daemon chroot` once at startup, so a reverse lookup can fail inside a chroot that has no resolver configuration. Failing open there would disarm the rule. | With `hosts deny = bad.example.org` and reverse lookup unavailable, the connection is refused. |
| The daemon's default syslog tag is `oc-rsyncd`. rsync uses `rsyncd`. | Hosts that run both daemons keep their log entries apart. | `journalctl -t oc-rsyncd`. Set `syslog tag = rsyncd` to get rsync's tag. |
| `--version` prints an oc-rsync banner: the oc-rsync version and revision, a `Compatible with rsync ...` line, a `Source:` line where rsync prints `Web site:`, a toolchain line, and extra capability and optimization entries. | The banner must say which program is running and which rsync release it is compatible with. | `oc-rsync --version`. |
| A server built without ACL or xattr support that is asked for `-A` or `-X` drops the option, warns, and carries on. rsync 3.5.2 refuses the transfer. | The rest of the transfer is still useful, and the warning names what was not preserved. | Push `-A` to an oc-rsync built without the `acl` feature: the warning appears and the files are copied. |
| `--port` takes 0 to 65535 only; any other number is refused with `--port=70000: number too large or too small` and exit 1. rsync 3.5.2 checks no range: a negative port selects the default, and a larger one is handed to `getaddrinfo()`, which on glibc keeps its low 16 bits (`--port=70000` dials 4464). | The wrap is an accident of the C library, differs by platform, and silently dials a port that was not asked for. | `oc-rsync --port=70000 rsync://host/module/ dst/` is refused before anything is dialled. |
| A receiver that is not root creates every new subdirectory of a directory whose mode lacks owner write (for example 0555). With incremental recursion and without preserved directory times (no `-t`, or `-O`), rsync 3.5.2 creates only the first one, reports `mkdir ... failed: Permission denied (13)` for the others, skips their contents and exits 23. | rsync 3.5.2 puts the directory's mode back before the remaining subdirectories are created. The rsync project changed this after 3.5.2 (commit `17c055d108`, pull request 1214); oc-rsync already gives the result that change aims for. | `mkdir -p src/d/t src/d/x; touch src/d/t/a src/d/x/b; chmod 555 src/d; oc-rsync -r src/ dst/` as a normal user copies both files and exits 0. |
| With `-x`, no deletion enters a filesystem that is mounted inside something it removes: an extra directory, a missing source under `--delete-missing-args`, or a directory in the way of a file. | `-x` asks to stay on one filesystem. | The files in the mounted filesystem stay, and the exit code can differ. Pinned by the tests `a_delayed_replay_enters_no_mount_of_the_last_filesystem`, `a_missing_operand_on_a_mount_point_is_entered` and `a_directory_in_the_way_keeps_the_mount_inside_it`. |
| With `-x`, a mount point that stands at the name of a new file, symlink, device or special file is left as it is, with all its files. | `-x` asks to stay on one filesystem. The exit code is 23, as in rsync 3.5.2. Without `-x` there is no difference. | `oc-rsync -rx --force src/ dst/`, with a file `src/a` and a mount point `dst/a`: `could not make way for new regular file: a`, exit 23, and all files in `dst/a` are still there. |
| With `--delete --remove-source-files`, a local copy of several sources may delete nothing at all when a later source has a read error, however few files come before it. rsync 3.5.2 still deletes in the directories it has passed: it learns of the error early only while it waits for its receiver, which it does once 50 files are under way, or 10 files when they hold 128 KiB or more. | How far rsync has got depends on the number and size of the files. Keeping too much is the safe side. | `oc-rsync -rLR --delete --remove-source-files a b z dst/`, with a dangling symlink in `b`: the extra files in `dst/a` stay. rsync 3.5.2 deletes them when `a` holds fewer than 50 files. A dry run names them in both programs. |
| A pull over a remote shell exits with the code of the remote shell when that code is from 1 to 22, also when a file could not be written. rsync 3.5.3 exits 23 when its receiver process printed the error, for instance for a file it could not create, and with the code of the remote shell when its generator process did. | oc-rsync receives in one process. The code of a remote shell that was killed or failed says more than 23. | Pull a file into a read-only directory with `-e` naming a script that runs the command and then exits 20: oc-rsync exits 20. |
| A pull whose only source does not exist prints one line less. An rsync 3.5.2 client also prints `rsync: [Receiver] write error: Broken pipe (32)` over a remote shell, or `rsync: [Receiver] read error: Connection reset by peer (104)` when an rsync 3.5.2 daemon is the sender. | The line only says that rsync 3.5.2 wrote to, or read from, a connection that the other end had already closed. The error for the missing source is printed by both. | `oc-rsync -r host:/no/such/file dst/` prints the `link_stat` error and the final error line. The exit code (23) and the files are the same as with rsync 3.5.2. |
| `--remove-source-files` keeps a source file that is no longer the file that was copied, by device and inode number (Linux, macOS, BSDs), prints `ERROR: Skipping sender remove for changed file: NAME` and exits 23. rsync 3.5.2 compares only size and modification time, so it deletes another file with the same size and time and exits 0. This covers a source directory swapped during the transfer and a file renamed over the source after it was copied. | A file that was never copied must not be deleted. Limits: a swap between the check and the deletion, two system calls apart, is not seen; a file that got the inode number of a deleted one is not told apart if size and time match too; **on a FUSE file system a swapped file of equal size and time on the same mount is deleted, as in rsync 3.5.2**, because FUSE may give one file another inode number; other file systems whose inode numbers change while a file exists (some network mounts, not measured) keep the source file with exit 23. Windows compares size and time only. | During `oc-rsync -a --remove-source-files host:src/ dst/`, after `f` was sent, rename a file of the same size and time over `src/f`: it stays, exit 23. |
| Under `-X`, a push or pull of several sources goes on when a source directory can no longer be entered during the run, because it was moved away or, for a daemon, now leaves the module. It prints `change_dir NAME failed`, leaves out the entries of that directory that still needed an answer, copies the rest and exits 23. rsync 3.5.2 prints the same line, but stops reading in the middle of the request. | One lost directory should not cost the files of the other sources. No attribute value and no file is read from the place the name leads to now. | rsync 3.5.2 exits 12 on a pull and 2 on a push, and the files that follow are missing. oc-rsync exits 23 and they are copied. |
| Under `-X`, a sender that is not a daemon but runs with `--confine-root` checks the directory of every file whose attribute value it reads again during the run. If a directory now leads out of the root, oc-rsync prints `change_dir NAME failed: Too many levels of symbolic links (40)`, leaves out the files of that directory that still needed an answer, copies the rest and exits 23. rsync 3.5.2 does not print this message. | `--confine-root` promises that nothing outside the root is read. A directory that leads elsewhere inside the root is followed, as in rsync 3.5.2, with two exceptions: a link that belongs to another user is refused by the ownership rule for source paths, and when the source itself was moved too, it is not certain where a `..` leads. Without the option both programs follow the name. Limit: without `/proc`, and on Unixes other than Linux, the value is read by its path right after the check, so a directory replaced between these two steps is not noticed. | Pull `first/` and `op/` with `-X` and `-M--confine-root=ROOT`, and replace `op` with a symlink to a directory outside `ROOT` while `first/` is sent. A file whose attribute differs keeps its old value, and oc-rsync exits 23. |
| A daemon refuses a `--files-from` list whose base directory the module hides (`exclude = /d` and `host::mod/d`) as if the directory did not exist, also under `--ignore-missing-args` and `--delete-missing-args`. This differs from rsync 3.5.2. | The list must not be a way around the rule, and the answer must not tell the client that the hidden directory exists. | `rsync -r --files-from=list host::mod/d dst/` prints `change_dir "d" (in mod) failed: No such file or directory (2)` and exits 3, whatever the list holds. |
| A daemon applies a rule from a merged file (`filter = merge FILE`) to the path of a file in the module, from whichever directory of the module the client asks. | The administrator hides the file, and the directory a client starts from must not change that. | With `- /s/d/x` in `FILE`, the file `s/d/x` of the module is never sent, and `--delete-missing-args` keeps the copy of the client. |
| A daemon module whose root is `/`, as with `use chroot = yes` and no inner `/./` in its `path`, refuses every pull below a hidden directory. rsync 3.5.2 does not refuse every one. | Nothing below a hidden directory may be sent. | With `exclude = /hid`, `rsync -r host::mod/hid/b dst/` prints `change_dir ... failed: No such file or directory (2)` and exits 23. |
| A daemon module with `use chroot = no` whose `path` is itself a symlink applies the per-directory filter files in its directories. This differs from rsync 3.5.2. | The files apply as in any other module. | With `link -> mod`, `path = /srv/link` and `- stay` in `d/.f`, `rsync -r --filter=': .f' host::m/ dst/` leaves out `d/stay`. |
| Temporary: on a push with `--delete` into a directory below one that the module hides, a daemon keeps the extra files. This differs from rsync 3.5.2. | oc-rsync's delete pass lets a rule for a directory protect everything below it. To be removed with #9395. | With `alias -> d` and `exclude = /alias`, push `f` with `-r --delete` into `mod/alias/b/`, which also holds `x`: `x` stays, exit 0. |
| Temporary: on a pull with `--delete`, a rule that names a destination directory by its full path (`--filter='-/ /dst/link/d/'`, where `link` is a symlink) keeps an extra file below that directory that rsync 3.5.2 deletes. | The cause is the one in the row above. Before the rule was matched by the path as typed, it was ignored. To be removed with #9395. | Pull `d/` with `-r --delete` into `link/`, which also holds `d/extra`: `d/extra` stays, exit 0. |
| On macOS and the BSDs, a server with `--confine-root` refuses a `--files-from` source below a directory that may be searched but not read. rsync 3.5.2 enters it. | Each parent is opened without following a symlink, so that a directory swapped while the server enters it cannot lead out of the root. These systems open a directory for reading; Linux needs only search permission. | Pull with `--files-from` from a source whose parent has mode 0311: `change_dir "..." failed: Permission denied (13)`, and nothing is sent. |
| Under `--confine-root`, a `--files-from` source directory that is moved during the transfer is refused wherever it goes. rsync 3.5.2 goes on when it is still inside the root. | The held directory is compared with the one its recorded path names; that needs no way to ask for the path of an open directory. | Move the source directory to another place inside the root while the files are sent with `--remove-source-files`: `sender failed to secure-open-parent ...: Too many levels of symbolic links`, exit 23, and the files stay. |
| Under `--confine-root`, the run is refused when the `--files-from` source directory is replaced by a symlink while the server enters it. rsync 3.5.2 already stands in the old directory and copies the listed files from there. | The server resolves the path first and then opens the result without following a symlink, so a directory swapped in between cannot lead out of the root. | Replace the source directory by a symlink to a directory outside the root between the two steps: `change_dir "..." failed: Too many levels of symbolic links (40)`. The server ends with code 3, a client over a remote shell with 12, and no file is sent or removed. |
| A sender with `--files-from` leaves out a line when one of its parent directories cannot be sent, prints why, copies the other lines and exits 23 (24 when the parent vanished). Names to delete (`--delete-missing-args`) are treated as in rsync 3.5.2. In some of these cases rsync 3.5.2 ends the whole transfer. Without incremental recursion it sends a directory, or a file it can still look at, without the parent: exit 2. When the parent was replaced by a file during the run, it sends that file, which nobody listed: a pull ends with exit 4, a push writes the file. | One lost directory should not cost the other files of the list, and a file that was not listed must not be sent. | Pull the lines `d/up/root/in/f` and `d/ok` with `--no-inc-recursive` from a server with `--confine-root=/top/root`, where `/top/root/src/d/up` is a symlink to `../../..`: oc-rsync copies `d/ok` and exits 23. |
| A local copy with `-R --no-implied-dirs` and without incremental recursion reads the filter files of the directories above a source at the destination with every delete option. | A file that such a rule protects is kept whatever the delete option is. | `rsync -rR --no-implied-dirs --no-inc-recursive --delete --filter=': .rules' src/./a/sub dst/`, with `P old` in `dst/a/.rules`: `dst/a/sub/old` stays. |
| A local copy with a delete option stops deleting when a per-directory filter file of a source or at the destination exists but cannot be opened. It names the file, copies all files and exits 23. This also holds with `--ignore-errors`, for a filter file in a directory above a `-R` source, and for one in an extra directory, which then stays. A filter file that is another user's symlink is different: it is refused with a message and its rules do not count. | The rules in that file may protect files, and nobody can tell which. Files that should go can be removed later, deleted ones do not come back. | `rsync -r --delete --filter=': .rules' src/ dst/` with `chmod 000 dst/a/.rules`: `failed to read filter file "...dst/a/.rules": Permission denied (13)`, and `dst/a/old` stays. |
| A local copy with `--delete-delay` applies a rule that protects a name also inside a directory that is removed at the end of the run. The protected file stays, and so does the directory it is in. | The deletion is planned while the rule is in force, and a protected file should not depend on when the deletion happens. | `rsync -r --delete-delay --filter=': .rules' --filter='P .rules' src/ dst/`, with `P old` in `dst/a/.rules` and an extra directory `dst/a/sub/x` that holds `old` and `extra`: `extra` is deleted, `dst/a/sub/x/old` stays. |
| A local copy with `--files-from` and any `-M` option copies the listed files. rsync 3.5.2 exits 2 and copies nothing when the list is a file that names something; from standard input it depends on the names. | rsync 3.5.2 reads the client's options again in the receiver when `-M` is given (pipe.c:143-148). The receiver then opens the list too and sends it to the sender, which does not expect it. | `rsync -r -M-v --files-from=list src/ dst/` |
| A local copy with `--inplace --sparse` keeps a file that is source and destination at once (a hard link, a destination that is a symlink to the source, or a file copied onto itself). rsync 3.5.2 empties it before it has read all of it. | rsync 3.5.2 loses the data in both places. | `ln src/f dest/f`, then `-rIS --inplace src/ dest/` with a file of 3 MB: oc-rsync exits 0 and the file is unchanged. rsync 3.5.2 exits 23, and everything past the first 256 KiB is zeros. |
| A local copy with `--inplace --remove-source-files` keeps the source file, and its other names with `--hard-links`, when the final length of the destination file cannot be set (`ftruncate failed on`). The message, the file's attributes and exit code 23 are as in rsync 3.5.2. | rsync 3.5.2 removes the source, although the destination still ends with old data. | A source file of 5,000 bytes over a destination file of 8,000 bytes, `-rt --inplace --remove-source-files src/ dest/`, every `ftruncate` refused with `strace -e inject=ftruncate:error=EPERM`: oc-rsync keeps `src/f`. rsync 3.5.2 removes it, and `dest/f` holds the new data followed by 3,000 old bytes. |
| On a push or pull with `--ignore-existing` and `--delete`, `--delete-during` or `--delete-delay`, a destination symlink that has the name of a source directory is passed over by the deletion. Only the symlink itself is: with incremental recursion, a source directory below it is still swept through it. | Without `--keep-dirlinks` the symlink is an entry of its own, not the directory. | Source `sub/g` and `in/b`, destination `in/keep` and `sub -> in`: `oc-rsync -r --delete --ignore-existing --exclude=/in/keep src/ host:dest/` keeps `in/keep`. |
| On a push or pull with `--delete-before`, `--delete-after`, or any `--delete` option and `--no-inc-recursive`, the deletion also passes over a source directory that lies below such a symlink. | Behind the symlink the directory has another name, and the filter rules for that name apply to it. | Source `sub/x/g` and `in/x/b`, destination `in/x/keep` and `sub -> in`: `oc-rsync -r --delete-before --exclude=/in/x/keep src/ host:dest/` keeps `in/x/keep`. |
| On a push, a pull or `--read-batch` with `--ignore-existing`, a regular file that has the name of a source directory keeps its time. rsync 3.5.2 gives the file the time of the source directory with `-t`. With `--no-inc-recursive`, oc-rsync does so too. | The directory was not created, so its time does not belong to the file that stays. | Source `sub/g`, destination a file `sub` of another date: after `oc-rsync -rt --ignore-existing src/ host:dest/` the file `dest/sub` has its old date. |
| `--read-batch` of a batch file that was cut short in its file data ends with `connection unexpectedly closed` and exit 12, and keeps the files it had finished. If only the last byte of a protocol 31 or 32 batch is missing, it exits 0; every file is complete then. rsync 3.5.2 does not end in either case. When the cut is in the header or the file list, both programs exit 12. | rsync 3.5.2 waits for ever for input that cannot come. An error that ends the run is of more use, also to a script. | `mkdir src dst; seq 1 2000 > src/a; oc-rsync -r --only-write-batch=B src/ none/; head -c 1000 B > C; oc-rsync -r --read-batch=C dst/` exits 12. |
| With `--keep-dirlinks` and `--link-dest`, a local copy refuses a file behind a destination symlink that leaves the destination, like every other entry there: exit 23. rsync 3.5.2 exits 0. | Nothing outside the destination may be changed without `--insecure-links`. | The refusal names the file, and nothing behind the symlink changes. |
| On Windows, with `--keep-dirlinks` and `--acls`, a local copy compares the ACL of a directory behind a destination link that leaves the destination as text: owner, group and access list with its inheritance flags. If the text differs it prints one line, `failed to set permissions on`, and exits 23. rsync 3.5.2 compares the entries of a POSIX ACL and prints a line about the ACL before that one. | Windows ACLs have no POSIX form that keeps every entry. The directory is not changed in either case. | `oc-rsync -rAK src/ dest/` with `dest\sub` a link to a directory outside: exit 0 if the ACLs are the same, exit 23 after `icacls src\sub /grant *S-1-1-0:(RX)`. |
| A daemon module's `filter = : /.rules` is read in the directories above every source a client names, not only above the first one. This includes the directories that `-r --files-from` names. | What a module hides must not depend on how a client groups its sources. | `rsync -r host::m/d host::m/g out/` with `- secret` in the module's `.rules`: neither `d/secret` nor `g/secret` arrives. Test: `every_source_is_judged_by_the_rules_above_it`. |
| A push with `--delete` over a remote shell ends with `failed to open exclude file PATH: Permission denied (13)` and exit 11 when a filter file above the destination (`: /path/.rules`) exists but the server's Landlock sandbox denies it. | Without its rules the run would delete the files they protect. | Test: `a_rule_file_the_servers_own_sandbox_denies_ends_the_run`. |
| A FIFO at the name of a per-directory filter file (`: FILE`, `-F`, `-C`) ends the run with `failed to open exclude file PATH: it is a FIFO` and exit 11. rsync 3.5.2 waits until something writes to the FIFO, and then reads the rules from it. | Anyone who can create a file in a scanned directory could block every transfer of it. Going on without the rules could delete what they protect. | `mkfifo src/.rules; oc-rsync -r '--filter=: .rules' src/ dst/` exits 11. Only per-directory files are affected: a pipe that the user names, as in `--exclude-from=<(...)`, is read. |
| A per-directory filter file on which another process holds a lease ends the run with `failed to open exclude file PATH: Resource temporarily unavailable (11)` and exit 11 where `/proc` is not mounted, as in most daemon modules with `use chroot = yes`. rsync 3.5.2 waits for the lease to end and then reads the file. With `/proc` oc-rsync does the same. | The file is opened without waiting, so that a FIFO cannot block the run. To wait for a leased file and not for a FIFO put in its place, oc-rsync opens the file again through `/proc/self/fd`. | Hold a write lease (`fcntl(2)`, `F_SETLEASE`) on `.rules` in a module with `use chroot = yes`, then push to it with `--delete` and `'--filter=: .rules'`. |
| When a daemon stops at a per-directory filter file, its message names the file relative to the module, as in `failed to read filter file d/.rules: Is a directory (21)`. rsync 3.5.3 names it by its full path on the server. | A client must not learn where the module is. The daemon's log shows the same line. | Push with `--delete '--filter=: .rules'` to a module that has a directory named `d/.rules`. |
| When `-C` finds a `$HOME/.cvsignore` that cannot be read, the client's message says `[client]`. rsync 3.5.3 says `[sender]` or `[Receiver]`. | oc-rsync reads the file with the other filter options, before it connects. The file name, the reason and the exit code (11) are the same. | `mkdir ~/.cvsignore; oc-rsync -rC src/ dst/`. |
| When a per-directory filter file ends a push to a daemon that is still copying files, the client gets the error text and exits 11 at protocol 31 and later (exit 10 with the text at protocol 30). rsync 3.5.2 closes the connection with file data unread, so its client reports `Connection reset by peer`, does not show the reason, and exits 10. | oc-rsync finishes the files of the earlier directories before it reads the next directory's filter files, so no file data is waiting when it stops. The reason for the error is then not lost, and the earlier files are complete. | Push 6,000 files of 16 KiB in `a/` with `--delete` to a module that has `filter = : .rules` and a FIFO `z/.rules`. In 20 of 20 runs at each protocol from 31 to 33 the client exits 11 with the text and all 6,000 files are there. For rsync 3.5.2, use a `z/.rules` that contains `. missing`: exit 10 without the text in 20 of 20 runs, with at most 386 of the files copied. |
| With `-K` and only `-o` or only `-g`, a source directory that lands on a destination symlink to a directory changes only the id that was asked for on the symlink. rsync 3.5.2 also gives the symlink the other id of the directory it points to. With both options the results are equal. | The other id belongs to another entry and nobody asked for it. | As root: `src/d` owned by 1:2, `dst/d` a symlink (0:0) to `dst/real` (3:4). `-roK --numeric-ids src/ dst/` leaves the symlink at 1:0; rsync 3.5.2 sets 1:4. With `-rgK` it is 0:2 against 3:2. |
| On macOS, a file name is compared in Unicode NFC form when a destination directory is matched against the file list. rsync converts names only under `--iconv`. | APFS and HFS+ can return a name in a different normalization form than the sender used, which would make an existing file look new. | Names that differ only in normalization form are matched as the same file on a macOS destination. |
| With `-H --delete` on a push or pull, a read error of the source stops the deletion as soon as it has arrived. rsync 3.5.3 does not look at an error from a directory more than 500 entries further on, although it can have arrived with the answers to other requests, and deletes. | Deleting although the error is known would only lose files. Both programs exit 23. | Transfer with `-rtH --delete` from rsync a directory `a` with 496 files or more and an unreadable directory `zz` after it: an extra file in `a` can stay with an oc-rsync receiver and is deleted by rsync. An extra directory next to `a` is deleted by both. |
| With `--iconv`, the last letter of a name in a charset that builds letters from parts (CP1258, TCVN) is kept. | The conversion is ended properly, so the system hands over the letter it held back. | A file `na`, `oc-rsync -r --iconv=CP1258,UTF-8 src/ dst/`: `dst/na`. |
| With a charset that writes NUL bytes, such as UTF-16 or UCS-2, `--iconv` refuses a name that would hold one: `cannot convert filename`, exit 23, and nothing is deleted. | A name ends at a NUL byte, and two names could become one. | `--iconv=UTF-8,UCS-2`. |
| A release built with musl refuses a name that has a character the target charset lacks, as rsync does on other systems: `cannot convert filename`, exit 23. | musl's `iconv` stores `*` in place of the character and reports success, so two names could become one. | `n€` with `--iconv=UTF-8,ISO-8859-1`. |
| On macOS, `--iconv` stores the system's replacement for some characters that the target charset lacks, such as `fi` for `ﬁ`, as rsync does there. Other characters are refused: `cannot convert filename`, exit 23. | The charsets and their replacements are those of the system, and `iconv` does not report a replacement. | `ﬁ` with `--iconv=UTF-8,ISO-8859-1` is stored as `fi`; `€` is refused. |
| On Windows, `--iconv` uses built-in tables instead of a system library. CP437, CP850 and other names that are not in the WHATWG Encoding Standard cannot be opened, nor can UTF-16 and ISO-2022-JP. GB2312, EUC-KR and SHIFT_JIS stand for the larger Windows tables, so a few more characters convert than with rsync. | Windows has no `iconv`. | `--iconv=CP850` ends with `iconv_open("UTF-8", "CP850") failed` and exit 4. A daemon module with such a `charset` refuses every client. |
| `--debug=iconv` prints `[client] charset: NAME`, and `[LOCALE]` as the name for `--iconv=.`. rsync 3.5.3 prints `[sender]` or `[Receiver]` and the name of the locale's charset. | Only the debug text differs, not the conversion. | `oc-rsync -r --iconv=. --debug=iconv src/ dst/`: `[client] charset: [LOCALE]`. rsync 3.5.3: `[sender] charset: UTF-8`. |

## 2. Upstream fixes adopted ahead of an rsync release

These are fixes that the rsync project has accepted, or has open as a pull
request, and that are not in rsync 3.5.2.

- A filter file that opens but cannot be read ends the run with
  `failed to read filter file PATH: REASON` and exit 11, as in rsync 3.5.3
  (rsync pull request 1165). This holds for `--exclude-from`,
  `--include-from`, merge files, per-directory files and `$HOME/.cvsignore`.
  rsync 3.5.2 takes such a file, for example a directory, for one that ends
  there, exits 0, and with `--delete` removes files that its rules protect. When
  the contents of another filter file named the file, the message shows only
  where it was named.

Pending, not in this release:

- Permission changes the destination refuses become non-fatal when
  permissions were not asked for (rsync pull request 1178).
- When the sender declines the requested member of a hard-link group, another
  member is requested instead of leaving the group untouched (rsync pull
  request 1179).

## 3. oc-rsync extensions

Nothing in this part changes how oc-rsync talks to rsync. Every extension is
either local to the process that sets it, or is negotiated so that it stays
off against rsync.

### Options

`oc-rsync --help` lists these under their own heading, `oc-rsync extensions`,
after the options shared with rsync. They are never sent to an rsync peer.

| Group | Options |
|---|---|
| Connection | `--connect-program`, `--tcp-fastopen`, `--password-command` |
| Embedded SSH client (`ssh://`) | `--aes`, `--no-aes`, `--ssh-cipher`, `--ssh-connect-timeout`, `--ssh-keepalive`, `--ssh-identity`, `--ssh-no-agent`, `--ssh-strict-host-key-checking`, `--ssh-ipv6`, `--ssh-port`, `--jump-host` |
| QUIC transport (`quic://`) | `--quic`, `--quic-ca`, `--quic-cert`, `--quic-key`, `--quic-cc`, `--quic-window`, `--quic-cipher` |
| I/O backends | `--io-uring`, `--no-io-uring`, `--no-io-uring-sqpoll`, `--io-uring-depth`, `--zero-copy`, `--no-zero-copy`, `--cow`, `--no-cow`, `--reflink`, `--sparse-detect` |
| CPU and threads | `--simd`, `--parallel-delta`, `--no-parallel-delta`, `--rayon-threads`, `--checksum-threads`, `--tokio-threads` |
| macOS | `--apple-double-skip` |
| Status reports | `--io-uring-status`, `--lsm-status` |

The man page, [`oc-rsync.1.md`](./oc-rsync.1.md), describes each one.

### Transports

- **Embedded SSH client.** An `ssh://` operand connects with a built-in SSH
  client instead of running `ssh`. It reads `~/.ssh/config`. See
  [`ssh-transport.md`](./ssh-transport.md) and
  [`ssh-config-embedded.md`](./ssh-config-embedded.md). A `host:path` operand
  still runs the remote shell, as rsync does. A push over `ssh://` keeps up to
  256 MiB of what the server sends in memory until it is read; beyond that the
  run ends with exit 12.
- **QUIC.** A `quic://` operand, or `--quic`, reaches an oc-rsync daemon over
  QUIC. Only oc-rsync daemons listen on it. See
  [`quic-transport.md`](./quic-transport.md).

### Daemon configuration

These `oc-rsyncd.conf` parameters do not exist in rsync, which logs an unknown
parameter and ignores it:

- `parallel delta scan`
- `quic cert file`, `quic key file`, `quic client ca file`, `quic port`,
  `quic retry`, `quic address`

### Output

`--debug` accepts seven words that rsync does not have: `IOURING`, `CLONE`,
`SOCKOPT`, `IOCP`, `SECCOMP`, `LANDLOCK` and `PIPELINE`, plus `SANDBOX` as a
short form for `SECCOMP` and `LANDLOCK`. `-v` and `-vv` print exactly what
rsync prints. From `-vvv`, the `SECCOMP` and `LANDLOCK` lines are added.

### Sandboxing

On Linux, an oc-rsync server and daemon restrict themselves to the transfer's
directories with Landlock where the kernel supports it. A daemon built with
the `daemon-seccomp` feature also installs a system-call filter. rsync does
neither.
`OC_RSYNC_NO_LANDLOCK`, `OC_RSYNC_DAEMON_LANDLOCK`, `OC_RSYNC_NO_SECCOMP` and
`OC_RSYNC_DAEMON_SECCOMP` turn the layers off; `oc-rsync --lsm-status` reports
what is active.

Landlock changes one set of messages. A path that leaves the transfer's
directories is refused by the kernel with `Permission denied (13)` before
oc-rsync's own check runs; that check reports `Too many levels of symbolic
links (40)`, as rsync 3.5.2 does. It shows when a daemon receives with
`--delete -K` into a module where a directory symlink points outside the
module: oc-rsync prints `opendir "a" (in m) failed: Permission denied (13)`
where rsync 3.5.2 prints `delete_file: unlink(...) failed: Too many levels of
symbolic links (40)` for each entry. Both exit 23 and neither removes anything
outside the module. With `OC_RSYNC_NO_LANDLOCK=1` the lines equal rsync
3.5.2's.

Landlock also limits `--insecure-links` on a receiving server. With `-K` and
`--insecure-links`, rsync 3.5.2 writes through any directory symlink already in
the destination. An oc-rsync server allows the targets it finds in a walk of
the destination before the transfer; the walk goes 32 directory levels deep,
reads at most 100,000 entries and does not enter symlinked directories. A
write through a directory symlink the walk did not reach, or through a second
symlink inside a symlinked directory, fails with `mkstemp ... failed:
Permission denied (13)` and exit 23. The bound keeps a very large destination
from delaying the start of every transfer.

With `-K` alone the same walk gives the server only the right to read those
targets. rsync 3.5.2 lists the directory behind such a symlink with `--delete`
and refuses to change anything in it; so does oc-rsync. If the walk did not reach
the symlink, `opendir "l" failed: Permission denied (13)` is printed instead,
and that error stops the later deletions of the run; files that rsync 3.5.2
deletes then stay. Both exit 23.

### Environment variables

[`oc-extension-env-reference.md`](./oc-extension-env-reference.md) is the
reference: it gives each variable's values, default and scope. None of them is
read by rsync. Only `OC_CONSECUTIVE_MATCH`, described below, can change wire
bytes.

| Area | Variables |
|---|---|
| Buffer pool | `OC_RSYNC_BUFFER_POOL_SIZE`, `OC_RSYNC_BYTE_BUDGET`, `OC_RSYNC_BUFFER_POOL_MEMORY_CAP`, `OC_BUFFER_POOL_BLOCK_SIZE`, `OC_RSYNC_BUFFER_POOL_STATS` |
| Concurrency | `OC_RSYNC_DISK_COMMIT_CHANNEL_CAP`, `OC_RSYNC_PIPELINE_WINDOW`, `OC_RSYNC_PARALLEL_STAT_THRESHOLD`, `OC_RSYNC_PARALLEL_CHECKSUM`, `OC_RSYNC_PARALLEL_DELTA_SCAN` |
| I/O backends | `OC_RSYNC_DISABLE_IOURING`, `OC_RSYNC_ZERO_COPY`, `OC_RSYNC_MMAP_TO_SQPOLL_THRESHOLD_BYTES`, `OC_RSYNC_WIN_CHUNK_BYTES`, `OC_RSYNC_FORCE_ROOTLESS_CONTAINER` |
| Daemon | `OC_RSYNC_CONFIG`, `OC_RSYNC_SECRETS`, `OC_RSYNC_DAEMON_ADDRESS_FAMILY`, `OC_RSYNC_ASYNC_DAEMON`, and the four sandbox variables above |
| Transports | `OC_RSYNC_ASYNC_SSH`, `OC_RSYNC_QUIC_CC`, `OC_RSYNC_QUIC_WINDOW` |
| File list | `OC_RSYNC_LAZY_FLIST`, `OC_RSYNC_PULL_INC_RECURSE` |
| Branding | `OC_RSYNC_BRAND` |

### Consecutive-match delta (opt-in, oc-rsync to oc-rsync)

`OC_CONSECUTIVE_MATCH=1` is the one extension that changes wire bytes. It
shortens the per-block strong checksum by trusting a matched block only when
the next source window matches the next basis block. It engages only when both ends are oc-rsync and both set
the variable. It is off by default. Against rsync, or against an oc-rsync that
has not set it, the transfer is byte-identical to rsync's. Details are in the
[environment reference](./oc-extension-env-reference.md#oc_consecutive_match)
and in [`design/zsync-inspired-matching.md`](./design/zsync-inspired-matching.md).

To observe it, run the same transfer with and without the variable on both
ends and compare `--stats`: the bytes sent by the receiving side drop.

## 4. Platform differences

rsync 3.5.2 has no native Windows build; it runs there under Cygwin or MSYS2.
oc-rsync builds natively on Windows and macOS, and some features differ by
platform. The platform documents are the reference:

- [Platform support](./user/platform-support.md): tiers, I/O and metadata
  matrices, and the known limitations for Windows, macOS, Linux musl and
  aarch64.
- [Windows support matrix](./user/windows-support-matrix.md) and
  [Windows feature matrix](./user/windows-feature-matrix.md): what each option
  does on Windows.
- [ACLs and extended attributes across platforms](./user/xattr-acl-cross-platform.md).
- [Platform notes](./platform-notes.md): Windows behaviour in detail.
