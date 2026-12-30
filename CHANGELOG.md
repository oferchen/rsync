# Changelog

All notable changes to oc-rsync are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project adheres
to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

oc-rsync speaks rsync protocols 28 through 33. Its reference version is upstream
rsync 3.5.3. Release tags are mirrored on GitHub at
<https://github.com/oferchen/rsync/releases>.

## [Unreleased]

<!-- One entry is one line, at most about three lines on the screen: what changes for the user, then the
     numbers. Put it into the subsection that fits, by severity, and do not edit other entries. -->

Read **Data loss and wrong data** and **Changed** before you upgrade from 0.6.4. Some entries say
"as rsync 3.5.2 does": the behaviour was compared with that version. "0.6.4" is oc-rsync 0.6.4.

### Upstream rsync 3.5.3

- The reference version is now upstream rsync 3.5.3; oc-rsync 0.6.4 followed rsync 3.4.4. The protocol stays 33. An entry that names 3.5.1 or 3.5.2 was compared with that version (#7305, #7321, #7331, #7607, #7994, #8383, #8384, #8386, #9774)
- Taken over from 3.5.3: the three daemon login fixes, among them CVE-2026-155834 and CVE-2026-155835 (#9778). `use pam = yes` refuses the module, because oc-rsync has no PAM support (#9779). Two 3.5.3 fixes were already in: a refused `chmod` is tolerated without `-p` and `-E` (#8703), and a `--read-batch` file without a resend gives exit 23 (#8776)
- Option checks of 3.5.3 (part of #9777): a size without a digit, such as `--bwlimit=` or `--max-size=`, is refused with exit 1. It was read as 0, so an empty `--bwlimit=` lifted the limit and an empty `--max-size=` left out every file. A `--stop-at` field that is too large is refused, `--bwlimit` stops at 2 TiB/s, a bad `--sockopts` value is reported and left out, and `--files-from` with a source and no destination lists the entries (#9792)
- **Not there yet, exit codes and messages:** a backup below a `--backup-dir` directory without write permission fails, where 3.5.3 opens the directory for a moment (#9788), `--read-batch` does not say why a file was not written (#9785), a copied symlink backup has no munge prefix (#9791), and a push or pull with `--inplace --backup` stops with exit 11 at a backup that cannot be written, where 3.5.3 goes on and exits 23 (#9789)
- **Options of 3.5.3 that oc-rsync does not know:** `--fuzzy-tree`, `--ignore-non-existing-directory`, `--skip-dir-with`, `--update-links`, `--compare-dest-per-dir`, `--copy-dest-per-dir`, `--file-transfer-budget`, `--placement-log`, `--chmod-dest`, `--stream-source`, `--preserve-nodump` and `--time-only`. The SHA-3 and SHA-256 transfer checksums, `TCP_CONGESTION` in `--sockopts` and `unix:` host rules are missing too
- CI: the interop matrix includes 3.5.3. References to rsync's source name lines of 3.5.3. The eight runs of rsync's own test suite, the benchmarks and the comparison tests still use 3.5.2 (#9774)

### Security

**CVE index.** Of the 33 CVEs of rsync 3.5.0, 23 are fixed, 7 are partially fixed, 1 does not make oc-rsync vulnerable and 2 do not apply. "Partially fixed" means that the reported path is closed and a related one is still open. The CVE of rsync 3.5.2 and the two of 3.5.3 are fixed. [SECURITY.md](./SECURITY.md) has the evidence and the open issues; this table lists the merged PRs.

| CVE | Status | PRs |
|---|---|---|
| CVE-2026-53783 | Not applicable | - |
| CVE-2026-53784 | Fixed | #7304, #8904 |
| CVE-2026-53785 | Fixed | #7393, #7415, #7565 |
| CVE-2026-53786 | Fixed | #8223, #8227 |
| CVE-2026-53788 | Fixed | #7346, #7682 |
| CVE-2026-53789 | Fixed | #7446 |
| CVE-2026-53790 | Fixed | #7430, #7445, #7465 |
| CVE-2026-53791 | Fixed | #7303, #7648, #8077 |
| CVE-2026-53792 | Fixed | #7646 |
| CVE-2026-53793 | Fixed | #7585, #8010 |
| CVE-2026-53794 | Fixed | #7285, #7693, #8011 |
| CVE-2026-53795 | Partially fixed | #7393, #7398, #7404, #7415, #7419, #7421, #7422, #7423, #7424, #7425, #7426, #7439, #7441, #7442, #7443, #7459, #7463 |
| CVE-2026-53796 | Partially fixed | #8071, #8201, #8207, #8228, #8233, #8712, #8758, #8768, #8770, #8890, #8899 |
| CVE-2026-53797 | Partially fixed | #8120, #9666 |
| CVE-2026-53798 | Fixed | #8108 |
| CVE-2026-53799 | Partially fixed | #8167, #8201 |
| CVE-2026-53800 | Partially fixed | #7564, #9549 |
| CVE-2026-53801 | Partially fixed | #7654 |
| CVE-2026-53802 | Partially fixed | #7421, #7422, #7423, #7424, #7425, #7426, #7442 |
| CVE-2026-53803 | Fixed | #7439, #7441, #7442, #7443, #8108 |
| CVE-2026-70452 | Fixed | #7314 |
| CVE-2026-70453 | Fixed | #7293, #7878 |
| CVE-2026-70454 | Not applicable | - |
| CVE-2026-70455 | Fixed | - |
| CVE-2026-70456 | Fixed | #8186 |
| CVE-2026-70457 | Not vulnerable | - |
| CVE-2026-70458 | Fixed | #8173 |
| CVE-2026-70459 | Fixed | #7625 |
| CVE-2026-70460 | Fixed | #7493, #7498, #7538 |
| CVE-2026-70461 | Fixed | #8897 |
| CVE-2026-70462 | Fixed | #7347 |
| CVE-2026-70463 | Fixed | #7345 |
| CVE-2026-70464 | Fixed | #7688, #7754, #8002 |
| CVE-2026-119741 | Fixed | #8383, #8399 |
| CVE-2026-155834 | Fixed | #9778 |
| CVE-2026-155835 | Fixed | #9778 |

#### Symlinks and paths outside the tree

- A directory of the destination that is swapped for a symlink during a push, a pull or a local copy can no longer redirect most file creation, renames, links and attribute changes out of the destination. The receiver holds each directory open and works beneath it. A local copy that clones a file (reflink) does so too (#6808, #6823, #7349, #7393, #7415, #7541, #7545, #7548, #7565, #7727, #8010, #8207, #8228, #8233, #9061)
- The same holds for most of what is read there: the delta basis, `--fuzzy`, `--partial-dir`, `--copy-dest`, `--link-dest`, the backup copy, the default ACL on Linux, and a `--read-batch` replay. Some metadata calls still go by path, so CVE-2026-53796 stays partially fixed (#8071, #8072, #8201, #8712, #8768, #9080)
- A source directory swapped for a symlink no longer makes the sender read file contents from outside the source: files are opened beneath the held source root, without following a symlink, and a device in place of a file is refused. This covers a local copy of a bare name such as `c`, and the `clonefile` path on macOS (#7092, #7653, #8120, #8291, #8296, #9607, #9610)
- A local copy with `--keep-dirlinks` no longer writes, replaces or deletes files behind a destination symlink that leaves the destination. Such an entry is refused with exit 23 and the rest is copied, as with rsync 3.5.2. `--insecure-links` still follows the symlink (#9002, #9613, #9704)
- On Windows the same applies to a local copy with `--keep-dirlinks`: absolute links, links that rise above the destination and every junction are refused. With `--delete` it deleted the files there, exit 0. A push, a pull and a link changed during the run are not covered yet (#9603)
- On Linux without `openat2` (before 5.6, or blocked by a system-call filter) a push or pull no longer deletes, replaces or creates entries behind a symlink that leaves the destination. The name is refused, exit 23. With `-H` a pull can still replace a file outside (#9493)
- Sockets, FIFOs and devices are created beneath the held destination directory on every route (#7872, #9635)
- A local copy with `-H` makes its hard links between two directories that it holds open beneath the destination, as rsync 3.5.3 does. It used full paths: when a directory was replaced by a symlink during the run, an outside file could be deleted, an outside file got a name in the destination, or a copied file got a name outside, exit 0 (#9894)
- `--copy-dest`, `--link-dest` and `--compare-dest` never follow a symlink in place of a basis file, and a copied basis reaches its place through a temp file beneath the destination. A pull no longer creates a file at the target of a dangling destination symlink (#7418, #7419, #7421, #7463, #7651, #8840, #9080, #9081)
- A backup that is copied, with `--inplace` or to a `--backup-dir` on another filesystem, is created for its writer only and gets its owner first and its mode last, as in rsync 3.5.3. It was created with the mode of the old file, so while root wrote it, the backup of another user's setuid file was a setuid file of root. `--chmod` no longer changes its mode (#9863)
- With `--inplace --backup`, and with `--temp-dir` in a local copy, a symlink at the name of a new file no longer sends its contents outside the destination (#9916)
- A copied backup keeps the owner, times and mode of the old file when `--backup-dir` leads through a symlink of the user or contains `..`, as in rsync 3.5.3. The step was refused there: a local copy exited 23, a push or pull exited 0 and gave the backup the time of the run (#9863)
- Linux: a local copy to a file system that takes a file without a name (`O_TMPFILE`) but refuses to link it gives the file its owner, group, times and mode. It exited 0 and left mode 644, also for a private source. Not in 0.6.4, which refused the file with exit 23. Without `/proc`, as in a bare chroot, a local copy copied no file and exited 24; it works now (#9942)
- Linux: a file of a local copy is private (mode 600) until its owner and mode are set, as a temporary file of rsync is. For a moment a private file had mode 644 under its final name. The temporary files of `--temp-dir` and `--partial` still follow the umask (part of #9077)
- A relative `--partial-dir` that leads out of the destination (`../out`, or a symlink) is never used as a basis, and a file there is no longer overwritten or removed. With `--delay-updates`, moving a file there fails with exit 23; `--insecure-links` keeps the move. A daemon refuses such a partial file with exit 2 (#7483, #7704, #8758, #9103, #9106)
- `--temp-dir`, `--backup-dir`, `--log-file`, `--password-file`, `--files-from`, `--early-input`, filter and batch files, and the daemon's config, motd, secrets and lock files are refused when a symlink owned by another user is on the path. Symlinks of root or of the running user are followed (#7398, #7404, #7422, #7424, #7425, #7426, #7439, #7441, #7442, #7443, #7493, #7494, #7496, #7740, #9091, #9108)
- `--delay-updates` staging and `--backup` copies, also with `--inplace` and across filesystems, are confined to the destination, and so are the final rename and the time set on a kept partial file (#7535, #7538, #7659, #7808, #7812, #8137, #8233, #9099, #9108)
- `--remove-source-files` removes beneath the source directory that was entered (CVE-2026-53800, #7564, #9709). A server with `--confine-root` can still delete through a symlink to another directory of the same root (#9586)
- **Still open:** some steps can still follow a directory that is swapped during the run, or a symlink below `--partial-dir`, `-K` or `-H` (#9074, #9082, #9199, #9240, #9242, #9430, #9481, #9492, #9495, #9520, #9521, #9539, #9586, #9589, #9600, #9611, #9612, #9621, #9623, #9627, #9640, #9705, #9708). Do not copy into or from a tree that an untrusted user can change during the run
- A push or pull whose destination lies below a symlink of another user is refused with exit 3 before anything is created (#8201, #8899)
- A push over a remote shell or to a daemon resolves `--files-from` names through the same ownership check: a name behind another user's symlink is refused with exit 23. It was sent (#8233, #9326)
- A local copy with `--files-from` takes a line such as `h::m` or `rsync://h/m` as a file name. It connected to the host that the list named (#9491)
- A local copy with `--inplace`, `--append`, `--append-verify` or `--write-devices` replaces a symlink, FIFO or socket at a file's name. It wrote through the symlink, or waited on the FIFO (#9329)
- A push or pull with `--delete-before`, or with `--delete-after --ignore-existing`, no longer deletes files behind a destination symlink that has the name of a source directory. With `--insecure-links` that reached files outside the destination (#9730, #9796)
- A local copy no longer changes the mode of a directory outside the destination when a destination directory is replaced by a symlink during the run. A private directory (700) could become readable by others (#9763, #9798)
- A push or pull with `--xattrs` no longer changes the time of the file a symlink points at. When the extended attributes of a symlink arrived, the receiver followed the symlink and set the time of a file outside the destination, also with `--omit-link-times`; with `--perms` the run then ended with exit 23. Only the symlink itself gets its attributes now, as with rsync 3.5.3 (#9843)
- `-K` changes no attributes of a directory behind a destination symlink, as in rsync. Mode, time and owner of a directory outside the destination could change on every route, also through a daemon without a chroot. A mode that differs is reported, exit 23. With `--insecure-links` the mode still changes (#9538, #9645, part of #9159)

#### Input from the other side

- **CVE-2026-119741, CVE-2026-70453:** The work a peer can cause with blocks whose weak checksums collide is bounded, as in rsync 3.5.2 (#7293, #7878, #8383)
- Sizes and counts sent by a peer are checked before use: xattrs, filter rules, compressed tokens, file sizes, block lengths, checksum lengths, file indexes, hard-link numbers and message lengths. A bad value ends the transfer with rsync's message and exit code (#6827, #6842, #6848, #7084, #7096, #7297, #7365, #7377, #7630, #8039, #8046, #8056, #8057, #8172, #8173, #8199, #8232, #8921, #9060)
- `--max-alloc` applies to what the peer sends, including the file list, with exit 22. `0` means the largest limit, as in rsync 3.5.1 (CVE-2026-53794, #7285, #7693, #8011, #8171, #8251)
- A pull and a push check every name and directory the sender lists: no unrequested name, no wider `--delete`, no `.` that is not a directory, no transfer of a special file, and no incremental recursion that was not agreed (CVE-2026-53789, CVE-2026-70459, #7224, #7446, #7625, #7744, #7975, #8914)
- On Windows a pull also refuses names with `\`, a drive or a UNC prefix, exit 4. A sender could write a file outside the destination, exit 0. A `:` elsewhere in a name is stored as U+F03A, as rsync under Cygwin does (#9429)
- Symlink targets are cleaned when munging is off, each `--files-from` line is cleaned, and merge files may not nest without limit (#7333, #7432, #7460)
- Control characters in names are escaped in terminal, error and log output, and the text of a peer's filter rules is not shown in diagnostics (#7296, #7357, #7384, #7662, #7933, #8911)
- Received xattrs, and on Linux ACLs, are written to the file that was checked, not to its path. Some cases are still open (#9240, #9539, #9623). macOS and the BSDs apply ACLs by path, as rsync does (CVE-2026-53799, #8167, #8201)
- `--copy-as` gives up its privileges for good, works on a push and a pull, and then ignores `--super` and `--fake-super`. A user or group that does not exist is refused with exit 1 (#7073, #8998, #9000)
- A proxy `CONNECT` request or header that is too long is refused, and the peer's `io_error` flags are masked (#7291, #7650)
- `RSYNC_CONNECT_PROG` quotes the host name it inserts, and the generated batch replay script quotes its arguments (CVE-2026-53790, #7430, #7445)
- Dependencies were updated for published advisories: `rustls-webpki` (RUSTSEC-2026-0382), `crypto-bigint`, `ctutils` and `zstd` (RUSTSEC-2026-0385, 0387, 0391, 0398, 0403, 0410), `url` (RUSTSEC-2026-0592), `curve25519-dalek` (RUSTSEC-2026-0620), `p521` (RUSTSEC-2026-0662) and `ecdsa` (RUSTSEC-2026-0675) (#8228, #8245, #8719, #8920, #9152)

#### Daemon

- **CVE-2026-155834, CVE-2026-155835:** `auth users` rules with `@group` can no longer be stepped around. A login name spelled differently from the system account is refused, groups are looked up by login name and not by uid, and a login whose groups cannot be read is refused, as in rsync 3.5.3 (#9778)
- A module with `use pam = yes` (new in rsync 3.5.3) is refused, with the reason in the log, because oc-rsync has no PAM support. The setting was ignored and the module served without the check (#9779)
- `pre-xfer exec`, `post-xfer exec` and `name converter` start before the module's chroot, as in rsync 3.5.2. Inside a chroot, a program in the module could run as the hook. **Check your hooks:** without a chroot they now run as the daemon's user, which is root on a daemon started by root, and no longer as the module's user (#9652)
- `pre-xfer exec` and `name converter` get the client's whole request in `RSYNC_REQUEST`, for example `m/private/file`. It held only the module name, so a hook that refuses some paths let every client in. `RSYNC_ARG0` is now `rsyncd`, which moves the other arguments up by one (#9654)
- A daemon refuses a hidden directory as `--copy-dest`, `--link-dest` or `--compare-dest` by the directory it would open. A client could copy hidden files to a visible name. If a rule includes a directory below a hidden one, include the parents too; see `docs/differences-from-rsync-3.5.2.md` (#7450, #7455, #7467, #7724, #7725, #9606)
- A module `filter`, `include` or `exclude` rule with a slash inside, such as `exclude = hid/f`, applies at every depth, as in rsync 3.5.2. Only a leading `/` ties it to the module root. Rules with a slash now also hold on a push, where a client could overwrite the hidden file, exit 0. A pull that names a hidden file exits 23, not 0 (#8805, #9154)
- `refuse options` and `auth users` are read as rsync 3.5.2 reads them: `refuse options = H` refuses `-H` and no longer `-h`, and `alice:Deny` or `alice:RO` deny and restrict. They gave the default access. **Separate `refuse options` with spaces:** a comma is no longer a separator (#9065)
- `refuse options` can no longer be bypassed by other spellings of an option, and `refuse options = delete` also refuses `--remove-source-files` and `--remove-sent-files` (#7262, #7427, #7448, #8074, #8705)
- An empty `incoming chmod`, `outgoing chmod`, `refuse options`, `auth digest`, `secrets file`, `uid`, `gid`, `exclude`, `include`, `filter` or `log format` in a module replaces the global value, as in rsync 3.5.2. The global value stayed in force; an empty `secrets file` now refuses every login (#9070, #9748, #9782)
- `hosts deny` no longer lets a client in when a host name does not resolve or the peer's address cannot be read, and the real peer address is used behind inetd and a remote shell (CVE-2026-70452, #7303, #7314, #8400)
- **Security:** a daemon under inetd on a socket for IPv6 and IPv4 applies `hosts deny` and `hosts allow` rules for IPv4 addresses. A client that `hosts deny` names by its IPv4 address got in, and one that `hosts allow` names was refused (#9928)
- Only a host listed in `proxy protocol hosts` may send a PROXY header; an unset list allows nobody (CVE-2026-53791, #7648, #7686, #7852, #8077)
- A client can no longer change module settings with an `@RSYNCD: OPTION` line (#7754, #8002)
- Each connection runs in its own process, so a chroot or the module's user cannot carry over to the next one. An asynchronous daemon refuses to start as root for this reason (#7711, #7718, #7719, #8027, #8028)
- `max connections` counts on every entry point and across processes (#7440, #7917)
- Rules that hide files from a client also hold for filter files a client names, for `-M` filter options and for names that are not UTF-8. `-M` filter options are applied; they were dropped (CVE-2026-53786, #7495, #7512, #7517, #8035, #8223, #8227, #8233, #8353, #8394)
- **Still open:** in some cases a daemon still serves or changes files that a module's `filter` or `exclude` hides, or shows data about files outside a module without a chroot. Keep private files outside the module (#9145, #9319, #9410, #9424, #9427, #9441, #9475, #9572)
- A module root is opened as configured and only the client's part of the path is confined; it is held before the daemon gives up its privileges (#7304, #7503, #7567, #7605)
- A module with `fake super = yes` limits `-XX` to `-X`, so a client cannot plant a stored owner or mode (#8231)
- Shell characters are refused in the values that hooks receive, and control characters in a name-converter request (CVE-2026-53788, CVE-2026-53790, #7346, #7465, #7682)
- A name converter that answers with nothing or with text gives an unknown name, not id 0 (CVE-2026-53798, #8108)
- A leading comma in `auth users` and `gid` means what rsync says it does (CVE-2026-70463, #7345), and the secrets file's mode is checked only with `strict modes` (#7468)
- The handshake has a fixed time limit, a silent transfer ends at `timeout`, and a malformed client can no longer stop the listener (CVE-2026-70464, #7579, #7590, #7688, #7689)
- Client arguments and the lines before login have fixed size limits and are not logged as sent; newlines in option values are escaped (CVE-2026-70456, #7633, #7882, #7884, #7889, #8186)
- Login challenges, the peer address of a remote-shell daemon, the check of a peer's host name and the login rules follow rsync 3.5.1 (#8190)
- A module `temp dir` stays inside the module, and a `--files-from` list on the daemon too (#8078, #8103)
- Symlink munging follows rsync 3.5.2: it refuses to run while `/rsyncd-munged` is a directory, and a daemon whose chroot is not available munges symlinks as a module without a chroot must (#7080, #7518, #8747)
- One operator switch turns off both kernel sandboxes, Landlock and seccomp, and with `-K` the server's sandbox allows only reading behind a symlink that leaves the destination, unless `--insecure-links` is given (#7546, #7547, #9637)
- On Windows a privilege drop that does nothing gives a warning (#7165)
- A wildcard in a request no longer finds names that the module hides with `exclude` or `filter`. `host::m/hid/*` sent the files of a hidden directory, and `host::m/*` told the client the names of hidden files (part of #9475)
- A module's `exclude` and `filter` rules hide everything below a hidden directory on a pull. With `exclude = d`, the sources `m/d/`, `m/d/x` and `m/d/./x` and a `--files-from` line below `d` sent the hidden files, exit 0; now they fail like missing ones, exit 23. A list whose base directory is hidden is refused with exit 3 (#9143)
- A rule is compared with the path as the client names it, as in rsync. **A rule for the target of a visible symlink does not hide the files behind the symlink; exclude the symlink too.** Such files were left out without a message, and a rule for the symlink's own name hid nothing (#9465)

### Data loss and wrong data

#### Push, pull and local copy

- Windows: a push, or a pull from an oc-rsync server on Windows, no longer risks sending wrong bytes for a file of 1 MiB or more, with exit 0. The fault was found by reading the code: a read could take the completion of an earlier read for its own. The sender now reads files on Windows as on every other platform (#9823)
- Windows: after a write error the receiver waits for its other writes to end. After five seconds it reused their memory, although Windows could still read it (#9823)
- A push with `--bwlimit` to an oc-rsync server writes to the destination. The server took the option for the destination: on macOS the files went into a new directory named after it, such as `--bwlimit=500`, exit 0. On Linux the copy failed with exit 12 and wrote nothing (#7160)
- `--remove-source-files` and `--remove-sent-files` no longer delete files of another directory when the source directory is replaced, or a symlink to it is re-pointed, during the run. (#7581, #9243, #9251, #9370)
- With both options a source file is removed only if it is still the file that was copied, by device and inode number; otherwise it stays, with exit 23. rsync 3.5.2 compares size and time only. On FUSE size and time still decide, and some network filesystems may keep every source file (#9243)
- An empty `--files-from` list copies nothing, as in rsync 3.5.2. The whole source directory was copied, and with `--remove-source-files` files that nobody listed were deleted (#9175)
- An interrupted copy keeps the partial file with `-P --no-progress`, `--partial-dir=.` and `--partial-dir=DIR --no-partial`. It was deleted. `--inplace` or `--append` together with one of the last two is now refused with exit 1, as in rsync 3.5.2. `RSYNC_PARTIAL_DIR` no longer makes `--inplace` and `--append` fail (#9755, #9780)
- `--iconv` and a daemon module's `charset` use the system's `iconv`, as rsync does. ISO-8859-1, US-ASCII and some others were read as the larger Windows code pages: names were stored wrongly with exit 0, and `--delete` could remove the files rsync keeps. CP437, CP850 and all other charsets of the system work now (#9273, #9224)
- `--iconv` with the same charset on both sides, such as `UTF-8,UTF-8`, refuses a name that is not valid, exit 23, as rsync does. It was copied (#9220)
- A local copy with one charset, `--iconv=ISO-8859-1`, uses it for both sides, as rsync does. It converted every name to UTF-8. `--iconv=.` uses the charset of the locale, not always UTF-8, and so does an empty part, as in `--iconv=UTF-8,`, which was refused with exit 1 (#9273)
- With `--iconv`, a name that cannot be converted is skipped, exit 23. With `--delete`, `--force` or `-H` it could remove files at the destination, or all of it. The same holds for a symlink target (#9160, #9200, #9223, #9266)
- A push with `-R` or `--files-from` and `--delete` below protocol 30 keeps the other files of the parent directories a name implies, and `-d` no longer empties directories it only lists (#9162, #9325)
- A source file that shrinks or grows while it is read, or that gives a read error, is reported and sent again or left out. It was never complete at the destination, exit 0 (#6948, #7052, #7403, #7472, #7706, #7710, #7751)
- `-H` links a new name only to a file this run copied, found up to date or took from `--link-dest` or `--copy-dest`. With `--update`, `--ignore-existing`, `--max-size` or `--min-size`, new names could be linked to old data (#8408, #8708)
- With `-H` below protocol 30, a file whose other hard links are not part of the transfer is copied. It was skipped, exit 0 (#9209)
- A push or pull of `x/d/` with `-d -R` copies the entries of the directory. They were left out, and with `--delete` removed at the destination (#9665)
- `--partial` never replaces a file with a temp file that holds no new data, and a failed check followed by a second try works over a daemon connection, too (#7221, #7234, #7235, #7261, #8233)
- A file that fails its check keeps its backup, and with `--inplace` it keeps the time of the write, so a later run does not skip a damaged file (#6853, #7236, #9066)
- With `--append` the file ends where the received data ends, and `--write-devices` never empties the device (#6834, #7583, #7796, #9066)
- A staged file whose backup fails is not renamed into place, `--remove-source-files --delay-updates` waits for the final rename, and a failed `close()` of a received file ends the run with exit 11 (#7531, #8232)
- An unreadable `--partial-dir` or temp directory, or a failed rename, is reported for that file, and the rest is still copied, exit 23 (#8284, #8285, #8290)
- A source file that cannot be opened is skipped and the rest is copied, exit 23, on a push, a pull and with a daemon. The transfer could end with exit 11 or 12 before the later files (from protocol 30 on; older protocols are still affected) (#8398, #9251)
- A push or pull goes on after a symlink that may not be created behind a destination symlink, exit 23. A push ended there and left out later files (#9625)
- A push, pull or `--read-batch` with `-r --ignore-existing` no longer leaves out a source directory without a message when something else has its name in the destination. New files below it are copied through a symlink that stays inside the destination, or reported with exit 23 (#9768, #9796). A local copy still leaves them out (#9577)
- A pull with several `quic://` sources refuses a source on another host or port or of another user, exit 1, as for `rsync://`. It read all of them from the first host, exit 0, and `--remove-source-files` deleted files there that nobody had named. `::module/path` is accepted after a `quic://` source, and the case of the scheme does not matter (#9740)
- `--remove-source-files` with `--relative`, or with `--files-from` and `-L`, `-k` or `--copy-unsafe-links`, keeps a file that was copied through a symlink out of the directory the symlink is in, exit 23. It was deleted, exit 0 (#9709)
- A push with `-R` obeys `/./` in a source name that is not valid UTF-8. The files went to the wrong directory, and `--delete` removed others, exit 0 (#9463)
- A push or pull obeys `-/ /full/path` in the filter file of a subdirectory, anchors the rules of a filter file that another one names at its own directory, reads a file named with a path (`: /.g`) in the directories above too, and with `--delete` obeys the `/` of `:/ .f`. Excluded files were copied and protected files deleted, exit 0. With `:/ .f`, `- /x` in `d/.f` means `/x`, so `--delete` now removes a `d/x` that it kept (#9494, #9498)
- `--files-from` with `--delete-missing-args` keeps the destination's copy of a name below a directory that a module's rule or the client's `--exclude` leaves out. It was deleted, or the run ended with exit 4 (#9143)
- One source directory copied by a push, pull or `--read-batch` to a name that does not exist lands where rsync puts it: an empty directory becomes that name (`oc-rsync -r host:src/empty out/new`), not `out/new/empty` (#9144)
- A push, pull or `--read-batch` onto an existing file, or a symlink to one, with more than one entry or a directory is refused with rsync's line and exit code, and the file is kept, also with `-n`, `--force` and `-b`. `src/empty/` pushed to a daemon replaced the file with a directory, exit 0 (#9144)
- A push, pull or `--read-batch` onto a symlink that points nowhere does what rsync does: one empty directory takes its place, and more than one entry ends with `mkdir "..." failed: File exists (17)`, exit 11. It was refused with a message of our own, exit 3 (#9950)

#### Local copy only

- A local copy with `--inplace --ignore-times` no longer empties a file that is source and destination at once, for example through a hard link or a symlink. An interrupted `--inplace` copy keeps the rest of the old file. With `--sparse` rsync 3.5.2 loses data here, oc-rsync does not (#9567)
- `-m` (`--prune-empty-dirs`) obeys an exclude rule that matches a directory, as rsync 3.5.2 does. The excluded directory was copied, and with `--delete` or `--remove-source-files` files in it were removed. **Changed result:** `-m --include='*.x' --exclude='*'` now needs `--include='*/'` first (#9350)
- With `-r --delete`, an entry stays when the source has a symlink, FIFO, socket or device of its name that the options leave out. It was deleted, exit 0. A push or pull now keeps it too when the source has a FIFO, socket or device, and prints `skipping non-regular file` (#8883, #9435)
- A directory at the name of a file that `--max-size` or `--min-size` leaves out stays. `--delete` or `--force` removed it with its contents (#9225)
- `-r c/ c dst/` copies both the contents of `c` and `c` itself. Only the first was copied, and with `--delete` an older `dst/c` was removed (#9254)
- When one source has a file and another a directory of the same name, the directory and its contents are copied, as with rsync 3.5.2. A local copy kept the first source's file, and a push or pull ended with exit 23 or 2 (#9046, #9047)
- With several sources and a delete option, a source that cannot be read is noticed before anything is deleted that rsync 3.5.2 keeps. A filter file that cannot be parsed ends such a copy with exit 1 first, too. An unreadable directory below a single source is still noticed late with `--delete-before --no-inc-recursive` (#9301, #9308, #9411)
- With several sources, `--delete` no longer removes files that an earlier source just copied (#7765)
- With `--append` below protocol 30 the data already at the destination is checked. The file could end up as a mix of old and new data, exit 0 (#9756, #9780)
- `--inplace --sparse` no longer writes wrong data after a block that ends in zeros (#7983, #7984)
- A local copy into a destination that is a symlink to a directory writes into that directory. On Windows nothing was copied (#9574)
- With `--inplace --remove-source-files` the source stays when the length of the destination file cannot be set; rsync 3.5.2 removes it (#9567)
- With several sources, a file whose name is a directory at the destination is no longer skipped without a message: an empty directory is replaced, others are reported with exit 23. With `-R`, `--files-from`, `-L`, `-k` or `--copy-unsafe-links` it is still skipped (#9201)
- `--force FILE DIR` writes `DIR/FILE`, as rsync does. A local copy of a single file, symlink, device or FIFO deleted `DIR` with everything in it and put the entry in its place, exit 0; oc-rsync 0.6.4 does so too (#9832)
- An existing file is no longer replaced by a directory when the copy would put more than one entry there; exit 3 (#8410)
- `--relative` works below a parent directory whose owner may not read, write or search it. Nothing below it was copied, exit 23, and with `--perms` and a read-only parent in the source only the first of several sources arrived (#9752, #9761, #9798)
- With `--files-from`, `--delay-updates` and `--remove-source-files`, every copied file is removed from the source again when the lines have different `/./` directories. When such a directory cannot be entered any more, its files stay, with a message and exit 23 (#9710)

#### Deletion

- A listing or dry run never changes the destination: `--list-only` and `-n` ran the delete pass on a push or pull (#8095, #9132)
- `-x --delete` lists only the directories rsync 3.5.2 lists. It deleted files inside filesystems mounted below the destination. Clearing a directory for a file, and `--delete-missing-args`, follow the same rule (#8222, #8267, #9128, #9129, #9202, #9259)
- `--delete` keeps files that a filter protects inside a directory it removes, and reads that directory's own filter files first (#8279, #8280)
- `--delete-excluded` keeps files that a receiver-side (`-r`) rule protects (#8258, #8277)
- A local copy with `-R` or `--files-from` and a delete option obeys the filter files of the directories above each source at the destination. It deleted files that a rule there protects, exit 0 (#9746, #9793)
- A local copy with a delete option copies all files when a filter file at the destination cannot be opened. It stops deleting, names the file and exits 23; before, it could leave out the whole directory. rsync deletes there without the rules (#9759, #9793)
- With `--backup-dir` and a suffix, a name that is both a directory and a suffixed backup is refused, as in rsync 3.5.3: exit 11 for a file that would be replaced, 23 for a deletion. The older backup was lost, exit 0 (#9787, #9794)
- A local copy with `--inplace --backup` keeps the old file, exit 23, when closing its backup fails, as some filesystems report a full disk only there (#9789, #9794)
- With `--inplace --backup` or `--append-verify --backup`, a push, pull or replayed batch keeps the backup of a file that fails its check and is sent again. A second backup replaced the old contents with the wrong ones, exit 0 (#9846)
- Every `--delete` option stops deleting once a destination directory cannot be listed, unless `--ignore-errors` is given (#8950, #9669)
- **Still open:** a push or pull with `--delete` can delete files that a filter file at the destination, or a negated rule, protects (#9395, #9479, #9695, #9698). When a remote-shell server's own sandbox denies it a filter file, the run now ends with exit 11 and deletes nothing (#9478, #9784)
- Deletions are held back after a source read error or an incomplete file list (#7082, #7828, #8332)
- Files inside a directory that `--delete --backup` removes are backed up, and extra files on a push or pull are backed up before they are deleted (#6854, #6911)
- A push or pull with `--delete --backup` saves a deleted file in a `--backup-dir` on another filesystem and then deletes it, as rsync 3.5.3 does. It did neither, exit 23. The same holds on a filesystem that has no rename, and for a file that a symlink or a device replaces (#9866)
- `--delete-missing-args` keeps a directory that is not empty, unless `--delete` or `--force` is given (#8162, #8706)
- A push or pull with `--delete-before` passes over a file, FIFO or symlink that has the name of a source directory, as rsync does. It exited 23 and stopped deleting. An extra tree deeper than 1,024 levels is now kept, with one line and exit 23, as in rsync (#9452, #9796)
- A filter file that opens but cannot be read, such as a directory or a file with a disk error, ends the run with `failed to read filter file PATH: REASON` and exit 11, as in rsync 3.5.3. It was ignored, exit 0, and with `--delete` files that its rules protect were removed. This covers `--exclude-from`, `--include-from`, merge files, per-directory files and `$HOME/.cvsignore` (#9775)
- A push or pull with `-H --delete` keeps extra files when a source directory within the next 500 entries cannot be read, as rsync does. The oc-rsync receiver deleted them before it knew of the error; both exit 23. `-H --delete` now waits for those entries, which takes longer on a link with a long delay; it does not wait with `--ignore-errors` (#9337)

#### Batch files

- `--read-batch` with `-n` or `--list-only` leaves the destination alone. It overwrote, created and backed up files. The exit code is that of rsync 3.5.2, also where a directory that is not empty is in the way of a file (23) (#9165, #9227)
- `--read-batch` builds each file from the basis the batch names, and `--append` batches of rsync 3.5.2 are written after the kept part of the file. The file could be wrong, exit 0 (#8809, #9068)
- A replay keeps files that are newer, already present or outside the size limits, as rsync 3.5.2 does. It rewrote them from the batch (#8746)
- `--read-batch` with `--no-inc-recursive` refuses a batch that was recorded with incremental recursion, as rsync does, before anything is written (#9144)

#### Daemon

- A module's `filter = : /.rules` also counts when a client asks for a subdirectory. A pull got files that the rules hide, and a push with `--delete` removed files they protect, exit 0. The client and a local copy do not read filter files above the source or destination yet (#9479, #9784)
- A push with `--force` keeps a directory that holds files the module hides, exit 23. It was replaced by a file, and the hidden files were lost (#9783, #9784)
- A push to a daemon at protocol 28 or 29 goes to the directory it names. Without an option that has a short letter it wrote to the module's root and overwrote files there, exit 0 (#9753, #9767)
- A daemon obeys the options in every word a client sends, the last one winning. It read the letters of the first word only: a push with `-M-n --delete` changed files, and `-a` from the rsync of macOS (openrsync) copied nothing (#9711)
- A client that uses `-s` at protocol 28 or 29 gets only the paths it names. The daemon sent the whole module, and with `--remove-source-files` emptied it (#9732)
- A module with `charset` no longer swaps the contents of files when the client gives no `--iconv`. oc-rsync 0.6.4 is affected on a push into a module whose charset is not UTF-8: copy such files again with `--checksum` (#9174)
- A push to a daemon with a wildcard in the destination writes to the first directory that matches, as rsync does. `src/ host::m/d*` made a new directory named `d*`, exit 0. Spaces at the start and the end of a requested path are kept; a push to `m/x ` wrote into `m/x` (#9672)
- `host::m/*/` copies the contents of the matching directories and no files, as in rsync. It copied the directories themselves, and a file could overwrite one of the same name. A `/./` before the wildcard is obeyed, and a name that is not valid UTF-8 is found (#9476)
- A daemon splits a `-R` source such as `./d/./f` at the `/./` after `d`. It sent `d/f`, and the client ended with exit 4 and copied nothing (#9448)

#### Attributes and ACLs

- A pull with `-X` receives long attribute values in full. oc-rsync 0.6.4 lost every value longer than 32 bytes, exit 0. Unchanged files, new directories and special files get them too (#7091, #7122, #9044)
- With `-A`, every file of a transfer gets its own ACL, and `--fake-super` stores ACLs. They could be dropped, exit 0 (#6860, #7497, #7520, #7524, #8281, #9094)
- A root receiver keeps attributes such as `security.*` and `trusted.*` (#8004)
- A destination path with a symlink in it, such as `/data/backup` with `/data -> /disk1`, works for every kind of entry. Times and owners of symlinks, FIFOs and devices were not set, exit 23, and with `--backup-dir` and `--delete` the backup of a deleted private directory (700) got mode 755, exit 0 (#9355)

#### Windows

- A push or pull keeps a name that ends in a dot or a space apart from the same name without it. `--inplace`, `--delete` and `--remove-source-files` changed the other file. A file named `NUL` or `CON` is now created under that name; Explorer cannot open it, but `del "\\?\C:\dir\NUL"` removes it. A local copy still confuses these names (#9467, #9468, #9469, #9470, #9471, #9472, #9482)
- A `--files-from` line or a `-R` operand of a local copy can no longer lead out of the source (`C:\x`, `\x`, `a\..\..\x`). The outside file was copied, or deleted. With a source written `./src`, listed files land where rsync 3.5.2 puts them (#9148, #9488, #9568)

### Changed

#### Options

- `-N` (`--crtimes`) is refused where creation times cannot be set (Linux, BSD), by the client, a remote server and a daemon, as by rsync 3.5.2. It was accepted and did nothing. A macOS or Windows client that uses `-N` with a Linux server now gets the refusal (#9592)
- A local copy with `-R` refuses a source with `..` in the part that becomes its name, such as `a/../b`, with exit 1. `a/.././b` is still accepted. A push and a pull do not refuse it yet (#9148)
- `--parallel-delta-scan` is now `--parallel-delta` and is on by default; `--no-parallel-delta` turns it off. It also works on a push over a remote shell, where it was ignored (#8263, #8382)
- Options follow rsync's rules more closely: unknown options are refused on a server and with `-M`, `--` ends the options, `--tmp-dir`, `--no-b` and `--no-fake-super` are refused, and `--port` with a bad number, `--contimeout` without a daemon and `--dparam` without `--daemon` give an error (#8002, #8011, #8113, #8126, #8130, #8133, #8154, #8916)
- When two options of a pair are given, such as `--devices` and `--no-devices` or `-4` and `-6`, the later one wins. `-l` or `--no-links` together with `-L` is accepted; it was refused (#8888, #8912)
- `--protocol` accepts 34 to 40 on a push or pull and uses the peer's version; other values are refused with rsync's text (#8916)
- `--inplace` with `--partial-dir` is refused; `--append` and `--write-devices` imply `--inplace` (#7117, #7243, #7260)
- A `--backup-dir` that names the destination itself, without `--suffix`, is refused with exit 1 (#8744)
- A copy from one remote host to another is refused, `--fsync` covers regular files only, a directory is emptied before it is removed, and a broken pipe is reported as a write error (#8197)
- Host names that begin with a dash, and options that the negotiated protocol cannot carry, are refused before the transfer starts (#8119, #8125, #8148)
- `--compress-level=0` leaves the choice to the negotiated method. Levels above 9 or below 1 are brought into the range of zlib when zlib is used; above 9 the sender aborted (#7140, #9754, #9767)
- `--skip-compress` is handled as in rsync 3.5.2: any value is accepted and passed to the remote sender, and no file is left uncompressed because of its name. A local copy with `-z` skipped a built-in list of suffixes, and some values were refused (#9029)
- `--bwlimit` limits what the sender writes to the socket, in whole KiB, as rsync does (#6897, #7129, #7146)
- `-c` with a `none` file checksum exits 4. It used MD4, exit 0 (#8262, #8319)
- `--safe-links` is judged by the receiver only (#7763, #7777)
- `--super` and `--no-super` decide whether owner and group are changed (#9067)
- `--old-args` can be given twice, `--quiet` silences information output whatever `-v` says, and `--existing` and `--ignore-existing` also apply to symlinks, devices and directories (#7090, #7277, #8168)
- `DISPLAY` is dropped unless `SSH_ASKPASS` is set, `RSYNC_OLD_ARGS` is read before `RSYNC_PROTECT_ARGS`, and `RSYNC_PORT` for a remote shell or connect program follows rsync 3.5.2 (#8710)
- Batch replay always uses zlib for compressed data (#7168)

#### Remote shell

- `ssh` may ask for a key passphrase: `-oBatchMode=yes` is no longer added. Its messages reach the terminal at once and unchanged (#7145, #7167, #8224)
- `RSYNC_RSH` no longer sends daemon transfers (`host::module`, `rsync://`) through the remote shell; oc-rsync connects to the daemon's port, as rsync does. Use `-e` to reach a daemon through a remote shell (#9058)
- Embedded `ssh://` transfers read `ssh_config` as OpenSSH 10.0p1 does. Unknown keywords, empty values and bad values are refused with OpenSSH's message, for example `ConnectTimeout 1.5`. Algorithm lists, `RekeyLimit`, `Tag`, `Match` and host name canonicalization are honoured. The changes are listed in `docs/ssh-config-embedded.md` (#8329)
- An embedded `ssh://` transfer that cannot connect prints what `ssh` prints and exits 255, not 5 (#8345)
- Tuning options that only oc-rsync knows are no longer sent to the remote server (#7029)

#### Daemon

- `%` in daemon settings works as in rsync: only `%NAME%` is replaced. Replace `%MODULE%` and `%m` with `%RSYNC_MODULE_NAME%`, `%ADDR%` and `%a` with `%RSYNC_HOST_ADDR%`, `%DIFFHOST%` and `%h` with `%RSYNC_HOST_NAME%`, `%P` with `%RSYNC_MODULE_PATH%`, and `%u` with `%RSYNC_USER_NAME%`. `%p` has no replacement (use `$RSYNC_PID` in the hook), and `%%` is no longer an escape (#8080)
- **Check `hosts allow` and `hosts deny`:** `all` and names that begin with a dot, such as `.example.com`, no longer stand for every host or a whole domain; rsync reads both as plain host names. Write `*` and `*.example.com`. With `forward lookup = no`, an old `hosts deny = all` or `.example.com` now refuses nobody. A dot at the end of a host name is no longer cut off (#9031, #9035)
- `%VAR%` is replaced in every setting that rsync 3.5.2 expands, at the moment rsync reads it: for most settings per connection, for booleans, numbers and the listener's settings from the daemon's own environment (#8416, #9070)
- A relative `&include` or `&merge` path is taken from the daemon's working directory, not from the directory of the config file. Use absolute paths (#9070)
- Rules in a module's `filter`, `include` and `exclude` are parsed like the client's: `merge`, `dir-merge`, `!`, `-C` and short prefixes work, a repeated setting replaces the earlier one, and a malformed rule or unreadable file refuses the client (#7729, #7732, #7736, #7737, #7738, #7741, #7742, #7743, #7747, #7750, #7757, #7795, #7804, #7807, #7813, #7826, #7833, #7850, #7862, #8353)
- A daemon acts on `--remove-source-files`, which 0.6.4 ignored, and refuses it on a read-only module before any file is listed (#7532, #8705)
- A daemon with a module that has `uid = 0`, or with an unknown `daemon uid` or `daemon gid`, starts and refuses the client instead. A bad `address` is reported when the listener binds, exit 10 (#8082, #9070, #9073, #9749, #9782)
- Startup, command line and listener settings follow rsync 3.5.1: `--sockopts` is honoured and `--module` keys use rsync's names (#8083, #8084, #8086, #8140, #8141, #8158)
- A module's `log file` is used only after access check and login. Refusals go to the daemon's log, and a refused client no longer creates the module's log file (#9070)
- On a pull a daemon writes its error messages about files, such as one it cannot open, to its log too, and tells the client which name or symlink `--iconv` left out. The client saw only exit 23 for such a name (#9193, #9273)
- Error messages of a push about files on the client show control characters in a name as `\#ooo`, as rsync does (#9273)
- `open noatime = no` in a module turns off a client's `--open-noatime` (#9070)
- The daemon picks the strongest login digest that both sides know. It took the first one the client listed (#8416)
- A daemon's transfer process exits with the code of the transfer, and a daemon run over a remote shell exits like rsync when it refuses a client: 255, 4, 1 or 12 instead of 0 (#8360, #8829, #8835, #8848)
- A daemon run over a remote shell reports a refusal on its own error output. A pull that is refused this way exits 12 instead of 4 or 1, and so does a push at protocol 30 or older (#8849)
- A daemon limits each `--info` and `--debug` level to the module's `max verbosity` (#8198)

#### Transfer

- A peer with a newer protocol is answered with 33 instead of refused; a peer outside 28 to 40 is refused with exit 2 (#7916, #8209)
- A pull asks for incremental recursion by default, as rsync does, except with `--delete-before` or `--delete-after`. `OC_RSYNC_PULL_INC_RECURSE=0` turns it off (#8038, #8041, #8062, #8091, #8217)
- A push to oc-rsync uses incremental recursion too, and files are deleted directory by directory during the run (#7539, #7965, #7968, #8090, #8169)
- A tree deeper than 1023 levels stops there with exit 23 on a push or pull, as with rsync 3.5.1 (#8269)
- Without `-p` and `-E`, a destination that refuses `chmod` (vfat, exfat, a mount of another user) no longer fails the copy, as in rsync 3.5.3; rsync 3.5.2 exits 23 (#6936, #8703)
- `-d` without `-r` lists the contents of a directory only when its name ends in a slash or is `.`, and `-x` sends a mount point without its contents; `-xx` leaves it out (#9130)
- QUIC uses the `aws-lc-rs` crypto library, so a build with QUIC needs a C compiler. A client offers the post-quantum key exchange `X25519MLKEM768` first and still works with older builds (#9064)
- A local copy that writes a batch records incremental recursion, in the layout rsync 3.5.1 uses (#8261)
- A push or pull with `-i` or `-v` and `--mkpath` prints `created N directories for ...`, and a dry run prints `created directory ...`, as rsync does. `Number of created files` no longer counts a destination that was made to hold a source directory (#9144)
- A dry run of a push or pull with `-i` shows a file that replaces a symlink, FIFO or device as new, as the real run does (#9144)

### Added

- Protocol 33 from rsync 3.5.1, with the `--stats` line `Number of 4 KiB logical blocks touched`. oc-rsync 0.6.4 cannot copy to or from a protocol 33 peer over a remote shell, or as a client of such a daemon (#8003, #8014)
- `--nice=SPEC` and `--no-nice` set the CPU priority and, on Linux, the I/O priority, as in rsync 3.5.2 (#8383)
- `--delay-symlinks` and `--no-delay-symlinks` create symlinks after the other files, from protocol 29 on, as in rsync 3.5.2 (#8383)
- `--confine-root` keeps a server inside a directory, `--insecure-links` and `--no-insecure-links` switch the symlink checks off and on, and `--drop-D` and `--no-drop-D` leave out devices and special files, as in rsync 3.5.0 (#7299, #7388, #7396, #7417, #7459, #7598, #7695, #7734, #8012, #9130)
- `--out-format` works on a push, a pull and with a daemon (#6917, #6918, #6919, #6921, #6923)
- `-i` shows changed xattrs and ACLs on a push and a pull (#6913, #7012)
- `--read-batch=-` reads the batch from standard input (#7081)
- `--chmod` accepts permission copies such as `u=g` (#7295)
- `--fake-super` is accepted by a server and with `-M` (#7497, #7520, #7524)
- International host names work, through the `idn` build feature, which is on by default (#8104, #8118, #8124)
- `--info=stats3` prints heap statistics, `--debug=flist` and `--debug=deltasum` print their traces, and `-vvv` traces the roles of a local copy (#7550, #7775, #7782, #8364)
- `--help` is grouped by subject with a section for oc-rsync's own options, `--daemon --help` lists the daemon's options, and `--version` lists the build features (#7110, #7444, #7616, #8201, #8396)
- A warning for a `--compare-dest`, `--copy-dest` or `--link-dest` that does not exist or is not a directory (#7453, #7454)
- Symlink modes are set on macOS, and creation times of symlinks (#7021, #7094)
- The limit of open files is raised at startup, and a warning is given when it is reached (#7323, #7324, #7534)
- The embedded `ssh://` transport reads `ssh_config`: `Match`, `Include`, `ProxyCommand`, `ProxyJump`, host key and login settings, and token expansion (#7829, #7849, #7863, #7865, #7880, #7896, #7909, #7913, #7915, #7922)
- QUIC transport, in the default build (feature `quic`): `quic://`, `--quic`, a daemon listener, mutual TLS, `--quic-cipher`, and `--bwlimit`. `--quic-ca` is required and is the only trust anchor; without it the client refuses with exit 5 (#7103, #7104, #7108, #7109, #7113, #7135, #7136, #7141, #7143, #7151, #7859, #7866, #7898, #7903, #7906, #8069, #8195, #8229)
- The QUIC daemon has `quic address` for its own listen addresses and `quic retry = auto|always|never` against floods of forged connections. It limits waiting connections to `max connections` (128 if unlimited), and does not start when key and certificate do not match (#8229)
- Daemon settings `auth digest`, `insecure links` and `proxy protocol hosts` (#7350, #7484, #7648)
- The daemon honours `open noatime` in a module and accepts `--log-file-format` (#6850, #8047)
- The daemon finds out whether it may use chroot, and splits a module path at `/./` (#6862)
- `parallel delta scan = yes` in a module, or `OC_RSYNC_PARALLEL_DELTA_SCAN=1` for a remote-shell server, turns on the parallel scan for pulls (#8289)
- Wildcards in source names (`*`, `?`, `[...]`) are expanded on Windows, because `cmd.exe` and PowerShell do not do it (#8206)
- `-X` sends NTFS alternate data streams on a push or pull, and a local copy without `-X` warns once that streams were left out (#8214)
- `-H` keeps hard links on Windows, in a local copy and when sending (#8387, #8414)
- `--zero-copy` turns on io_uring zero-copy sends on Linux, for a client, a daemon (`--daemon --zero-copy`) or with `OC_RSYNC_ZERO_COPY`. It is off by default and never sent to the peer. When memory cannot be locked, the data is sent with a copy (#8183, #8713)
- `OC_CONSECUTIVE_MATCH=1` on two oc-rsync peers makes block matching ask for two matching blocks in a row, which shortens the checksum lists. It is off by default and has no effect with rsync (#7065, #7077, #8715)
- `OC_RSYNC_LAZY_FLIST` lets the sender build its file list one directory at a time. It is off by default (#7947, #7949, #8415)
- `OC_RSYNC_DISK_COMMIT_CHANNEL_CAP`, `OC_RSYNC_PIPELINE_WINDOW` and `OC_RSYNC_PARALLEL_STAT_THRESHOLD` tune the receiver (#7032, #7053)
- `--debug=seccomp`, `--debug=landlock` and `--debug=sandbox` show what the kernel sandbox of a server does. `-vvv` does not turn them on (#8203, #8206, #8709)
- `docs/differences-from-rsync-3.5.2.md` lists where oc-rsync differs from rsync 3.5.2 on purpose (#8434)

### Removed

- The filter rule `exclude-if-present`, which rsync does not have. It is refused as an unknown rule, exit 1 (#8239)
- rsyncd.conf settings that rsync does not have; they are logged and ignored: `bwlimit` (use the daemon's `--bwlimit`), `motd` (use `motd file`), `acceptor threads`, `rsync port` (use `port`), `incoming-chmod` and `outgoing-chmod` (write them with a space) (#8087)
- `RSYNC_SKIP_COMPRESS`; use `--skip-compress` (#8197)
- `--spill-dir`, `--spill-threshold-bytes`, `--no-spill`, the `OC_RSYNC_SPILL_*` variables and the build feature `spill-compression`. They had no effect (#8197)
- Exit code 6, which rsync does not define (#8197)
- The variables `OC_RSYNC_BWLIMIT_BACKEND`, `OC_RSYNC_WINDOWS_RIO`, `OC_RSYNC_ADAPTIVE_BASIS_DISPATCH`, `OC_RSYNC_ADAPTIVE_QUEUE`, `OC_RSYNC_REORDER_RING_CAP`, `OC_RSYNC_DASHMAP_SHARDS`, `RSYNC_MAX_CONCURRENT` and the unused `OC_RSYNC_FALLBACK` hint (#7030, #8220, #8229, #8236, #8909)
- The build features `parallel-receive-delta`, `adaptive-basis-dispatch` and `ssh-socketpair-stderr`. Drop them from your build command (#8220, #8224, #8909)
- Library API without a user: the captured-stderr functions of the SSH transport, `AsyncBatchCopier`, `IncrementalFileListReceiver`, `checksums::strong::strategy`, the Windows Registered I/O functions and the unused receive-delta pipeline (#8220, #8224, #8236, #8238, #8358, #8909)
- `--windows-acls`, `--audit-acls` and `--fail-on-windows-acl-loss` from the manual; the program never had them (#8236)
- The per-directory filter alias that rsync does not have (#6846)

### Performance

- The sender of 1 million files peaks at 145 MB instead of 350 MB on a pull (rsync 3.5.1: 71 MB) (#8359)
- The receiver of 1 million files without incremental recursion peaks at 127 MB instead of 461 MB (rsync 3.5.1: 71 MB) (#8355)
- On Linux, oc-rsync does not use transparent huge pages. On a host where they are always on, a pull of 100,000 files peaks at about 24 MiB instead of 61 to 66 MiB (#8342)
- File lists use less memory: directory names are shared, finished parts are released, metadata is carried per file, and each distinct ACL is kept once (#7216, #7229, #7756, #7973, #7977, #8063, #9089)
- An update over a slow link no longer waits once per directory: a push of 10,000 unchanged files in 100 directories with 2 ms delay takes 0.14 s instead of 0.69 s (#9004)
- `-X` no longer writes attributes again that have not changed: an unchanged `-aX` push of 10,000 files takes 0.133 s instead of 0.206 s (rsync 3.5.2: 0.164 s), and the change time of the files stays (#9131)
- A receiver no longer spins while the disk is the slower side: user CPU for 100,000 small files falls from about 5 s to about 2 s (#8896)
- `--checksum` hashes files in parallel, on a local copy and on the sender (#8249, #8312)
- `--sparse` writes the data between holes in one piece: a 64 MiB file without holes takes 512 writes instead of 65,536 on a local copy, and 264 instead of 582 on a pull (#8714)
- `-H`: a pull of 50,000 hard-link groups takes 1.60 s instead of 2.09 s (#8411, #8412)
- Push and pull need far fewer system calls and allocations for matched blocks, checksums and small files (#7009, #7038, #7069, #8065, #8210, #8246, #8299, #8306)
- `--copy-dest` copies 10,000 files 21% faster than before (#8840)
- A long `--files-from` list is read in linear time: 20,000 files in as many directories take 0.3 s of CPU, not a minute (#9130)
- A local copy with `-z` compresses the data once instead of up to three times, and a local `--write-batch` reads each new file once (#8843, #8868)
- `--inplace --backup` uses the old file for delta transfer (#7752, #8821)
- A daemon that logs every file no longer looks up a source path for each log line (#9725)
- SHA-256 and SHA-512 use the processor's instructions on Apple silicon, and MD4 is probed once per process (#8064, #8231)
- Block lookup stays fast for a large basis file, and the internal queues and the daemon's listener wait instead of spinning (#7033, #7035, #7203, #7790)
- Less work per file for attributes, copy-on-write checks, directory handles, xattr lookups and io_uring (#6826, #7071, #7072, #7099, #7593, #7600, #7610, #7877, #8067)

### Fixed

#### Transfer

- **Several sources in one pull:** `rsync://h/mod/a rsync://h/mod/b` copies every source. Only the first was copied, exit 0. Sources that do not belong together are refused with exit 1 (#8861)
- **A push or pull that updates many changed files ends.** With about 40 changed files of 1 MiB or more, both sides could wait for each other forever and no file was updated. It happened when oc-rsync received, also from rsync, on Linux and Windows (#9970)
- A client of a daemon (`rsync://`, `host::module`, also over a remote shell) reads the daemon's output while it waits to write, as rsync does. So a pull asks for more changed files ahead over a connection with a delay, and a large request no longer stops it while the daemon writes a file list. **Still open:** `quic://`, `ssh://` and Windows (part of #9991)
- `--timeout` no longer counts the time in which the program worked on its own files or was stopped, for example with Ctrl-Z. A copy could end with exit 30 although the other side had only waited for it
- The timeout of a daemon ends a pull from it with exit 30 and the line of rsync, also without `--timeout` on the client (part of #9924)
- **Hangs:** a push or pull no longer hangs on per-file errors, an empty file list, a FIFO used as a basis, many hard links, a server with a failing receiver, or a disk error on a daemon push (#6945, #6955, #7594, #8229, #8352, #8406)
- SIGINT, SIGTERM and SIGHUP stop a transfer that waits for its peer, with exit 20. A server stops at the next message and keeps a partial file only with `--partial` or `--partial-dir` (#6961, #8321, #8404)
- `--timeout` is enforced by a remote-shell server, exit 30, and keepalive messages follow rsync 3.5.2 (#7347, #8306, #8409, #8707)
- Options of the receiving side work on a pull: `--link-dest`, `--backup-dir`, `--chmod`, `--ignore-existing`, `--temp-dir`, `-O`, `-J`, `-E`, `-C`, `--mkpath`, `--modify-window` with `--update`, and `--ignore-times` (#6792, #6794, #6798, #6799, #6805, #6807, #6810, #6811, #6820, #7004, #7013, #7112, #7183, #7195)
- `--remove-source-files` on a push or pull also removes files that were already up to date, symlinks and special files, as rsync 3.5.2 does. A refused removal is reported (#7576, #7581, #8237, #8705)
- `--link-dest`, `--copy-dest` and `--compare-dest`: a remote server may read them outside the destination, a relative directory is taken from the destination, a missing file is built from the first directory that has it, and a refused hard link falls back to a copy (#7327, #7435, #7451, #7458, #7464, #7479, #8325, #8326, #8828, #8916)
- `--backup-dir` and an absolute `--partial-dir` outside the destination work on a push. A directory that cannot be created ends the run with exit 11, and `--backup-dir=..` works. A `--backup-dir` that is not a directory is refused with exit 1 before the transfer (#8326, #8882, #8916, #9021)
- `--partial-dir`: the partial file is updated in place and renamed, wins over the destination as the basis, and the directory gets mode 700 (#6815, #7120, #7499, #7500, #7599, #8156, #8304, #8325, #8770)
- `--delay-updates` stages files in the right directory and moves them in rsync's order (#7271, #7475, #7476, #7556, #7557, #7868)
- `--temp-dir` on another filesystem works, and a relative one is taken from the destination (#7159, #7397, #7995)
- Backups keep owner, times, mode and ACLs, do not switch off the check for unchanged files, and are copied when a rename or a hard link is not possible (#6831, #6858, #6941, #7115, #7152, #7364, #7622, #7825, #8821)
- A destination file that cannot be read is sent whole, with a message, on every route. A push or pull used another basis without a message, and a local copy with `--no-whole-file` left the file out (#8916)
- `--inplace` recovers a read-only file on the destination, creates new files with mode 600 until the end, and skips blocks that are already in place (#7485, #8284, #9066)
- `--sparse` keeps the time and works with `--preallocate` and `--append` (#6803, #6828, #7429)
- A directory in the way of a file, or a file in the way of a directory, is replaced or reported as rsync 3.5.2 does it (#7416, #7602, #7625, #7701, #8273, #8318, #8401)
- `--relative` with `--no-implied-dirs` leaves the parent directories alone, a `/./` in a source is honoured on every route, and an absolute source is shown with its leading slash (#6800, #7461, #7510, #7516, #7652, #7698, #7700, #7707, #7709, #7714, #7728, #8270, #8916)
- Without `-p`, a new file gets the mode rsync computes, also when it is built from a partial, fuzzy or `--copy-dest` file (#6804, #7258, #8299)
- A file reached through a directory symlink inside the destination gets its mode and time. It kept mode 600, exit 23 (#8648, #9102)
- `-B` works on every route, `--checksum-seed` is signed, `--append` skips files that are complete, and a time within `--modify-window` is not set again (#7301, #7561, #7606, #8053, #8055, #8109)
- `--delete` sends the counts of deleted files in both directions, and `--stop-at` and `--stop-after` are not sent to the server (#7986, #8001, #8112)
- The server's arguments are built as rsync builds them, so spaces, quotes, wildcards and `~/` in option values reach the server intact (#6857, #6880, #6881, #6887, #6926, #6927, #6938, #6979, #7085, #7399, #8037, #8114, #8232)
- A push with nothing to send to a destination that does not exist exits 0, or 23 for a missing source, not 3 (#9179)
- A pull or push whose destination cannot be used stops with exit 3 or 11 and rsync's message before any transfer, also with `-n` (#8287, #8344, #8404)

#### Working with other rsync versions

- `--checksum-choice=sha1` between oc-rsync and rsync matches blocks again; every block was sent as new data (#9067)
- Checksum and compression methods are negotiated as rsync does it, by the server's preference, and a failed negotiation prints both lists (#6894, #6895, #6939, #7048, #7059, #7114, #8328)
- Repeated blocks, the short last block and `--inplace` files match as well as with rsync, so less data is sent (#7093, #7238, #7244, #8009, #8210, #8399, #8405, #8818)
- `-z`: the data is cut and ordered as in rsync, and one zstd decoder serves the whole transfer, and zstd data in a format older than v0.5 is refused (#7434, #7436, #8094, #8315, #9049)
- `-H` with incremental recursion no longer ends an rsync client with an error, and hard links between special files are kept (#7842, #7854, #7982, #7997, #8050, #8051, #8052)
- File lists are sent in rsync's order and form, with duplicate directories, names that are not UTF-8 and trees of any reading order (#6844, #6976, #7098, #7223, #7654, #7687, #8206, #8236, #8274, #8309)
- Incremental recursion follows rsync at the end of each part, after a read error, with `--existing`, with a repeated file and in filter files of parent directories (#8063, #8107, #8129, #8166, #8193, #8240, #8282, #8295)
- Protocol 28 and 29: sorting, filter rules, keepalives, refusals and a server call without option letters work (#6974, #7100, #7771, #7974, #7979, #7988, #8048, #8301, #8361)
- `-m` on a push to an rsync daemon no longer ends with `buffer overflow: recv_rules` (#8232)
- The peer's exit code and messages are passed on: errors of a server reach the client, and a run that the peer ends exits with the peer's code (#6935, #6940, #6951, #6960, #7366, #7371, #7609, #7869, #8298, #8357, #8360, #8362)
- Read errors of the sender reach the receiver in every form of the file list, so `--delete` stops where it should (#7300, #7302, #7309, #7326, #7359, #7363, #7414, #8282)
- `--iconv`: file order on pulls, names that cannot be converted, a charset that cannot be opened (exit 4) and the server's messages follow rsync. A `--files-from` list that goes to the other side is converted only with `-s` (#7311, #7867, #7961, #8874, #8880, #9266)
- Capabilities, version and login digests are announced as rsync announces them (#6847, #6984, #6986, #7005)
- Unexpected indexes, block matches without a basis and a closed connection end with rsync's message and exit code 2, 10 or 12 (#7641, #7642, #8016, #8075, #8237, #8283, #8302, #8921, #9067, #9089, #9165)

#### Local copy

- A local copy with several sources, a missing source or an unreadable directory goes on, reports each error once and exits 23 (or 25 at `--max-delete`). With `--progress` it copied nothing (#7521, #8222, #8228, #8285, #8337, #8916)
- A local copy into a directory whose owner, mode or time may not be changed copies the contents, reports each refusal and exits 23. It stopped at the first one. A push or pull reports them, too; it could exit 0 (#7506, #7552, #7582, #7991, #7999, #8007, #8921, #8922, #8924, #8925, #8926, #9745, #9781)
- `-M` options of a local copy apply to the receiving half only (#8365)
- `--no-whole-file` uses the negotiated checksum, resends a file whose check fails, and prints the same counts as rsync 3.5.1 (#8246, #8265)
- A FIFO, socket or device that already matches is kept, and special files are created with the same calls as rsync, also on macOS (#7513, #7966, #8969)
- A socket below the destination that the system cannot create is skipped, not an error (#7675)
- `--relative` no longer changes the time of the destination directory for `src/./f`, and a private directory behind a symlink is created with its own mode, not the default one (#8233, #9312)
- Copies on macOS with `clonefile` end with the same times, xattrs and ACLs as other copies (#8215)
- A dry run creates no directories, and a file at the place of a source directory no longer makes it fail in most cases; a few with `--delete`, `-R --no-implied-dirs` or `--existing` still differ (#6947, #7992, #9226)
- `--copy-links`, `--copy-unsafe-links`, `--safe-links` and symlink loops are handled for each entry as in rsync (#7356, #8032, #8042, #8111, #8332)
- Temp files are named as rsync names them, and a second interrupt removes the temp file (#6852, #6905, #7478, #8321)
- `--fake-super` with `--backup` keeps the type of a replaced FIFO, socket or device in a backup on another filesystem (#9436)
- `--no-zero-copy` and `--no-whole-file` are honoured by the copy, and io_uring reports short writes (#7482, #7537, #7749)
- A missing directory without a default ACL no longer gives a warning about the umask (#8903)

#### Deletion

- **`--delete` removes files it kept before:** when a source directory cannot be read, extra files in the directories listed before it are deleted, as in rsync 3.5.2 (#9323)
- A missing source no longer stops the deletions of a local copy with several sources, and an unreadable one still does (#9420)
- A deletion that fails is reported and the rest of the directory is still cleaned, exit 23 (#8228, #8846)
- `--max-delete` counts what is removed to make room for a file, works with `0` over a remote shell and with `--delete-delay`, and exits 25 unless there was another error (#8218, #8222, #8706)
- `--delete-delay` deletes after the transfer in every case, and late deletions still run after a read error (#8092, #8093, #8706)
- `--delete-missing-args` removes a missing source below another source, counts its entries, and shows a row for each. A missing implied parent is reported as vanished, exit 24. A source below a directory that cannot be entered does not count as missing: nothing is deleted for it, exit 23 (#8043, #8706, #8761, #9051, #9259)
- With `-x`, no deletion enters a mounted filesystem, and `-xx` no longer skips a source that is a mount point itself (#9130, #9259)
- Read-only directories of the user are made writable to delete their contents, and a refused deletion exits 23 (#6877, #6910)

#### Filters and file lists

- A source directory that can be read but not searched (mode 400) fails with one message and exit 23, as with rsync 3.5.1; with `-L`, `-k` or `--files-from` its entries are reported one by one (#8338)
- **`--files-from=-`** works on a push and on a pull. A push hung and a pull copied nothing (#8913, #9507)
- `--files-from` lines are read as rsync 3.5.2 reads them: `d/.`, `d/sub/..`, `d/./`, names that end in a slash, symlinks to directories, a line below an earlier line, and a source argument that is a symlink (#6801, #6972, #6975, #9130, #9137, #9138, #9591)
- When one line of a list is missing, excluded, unreadable or replaced during the run, only that line is left out, with a message, exit 23 or 24. An empty list on the receiving host no longer ends a push with exit 12 (#8862, #9130, #9618)
- Below protocol 30 or without incremental recursion, a listed file whose parent directory was not sent is handled as in rsync 3.5.2: refused with exit 2 before any change, or skipped below a directory that is skipped (#8745, #8761)
- Filter patterns match as in rsync: bytes, `**`, `***`, `[...]`, a trailing `/***`, negated rules and names without wildcards. An unclosed `[` matches nothing instead of failing the run (#6830, #7169, #7171, #7178, #7196, #7198, #7288, #7292, #7298, #7383, #7830, #7907, #7918, #7987, #8277, #8375, #8844)
- The `/` modifier compares with the absolute path, a rule with both sides (`-sr`) keeps them, and `!` clears the whole list it stands in (#7313, #7811, #8239, #8271, #8277, #8353)
- `-C` and `.cvsignore`: rules come after all other rules, the list is built once, `C` works on ordinary rules, and words are split at plain spaces only (#7078, #7079, #7182, #8239, #8271, #9071)
- Per-directory filter files: name, anchor, nesting and modifiers follow rsync, a file that names itself no longer loops, and rules of a file no longer reach later directories (#6908, #6925, #7362, #7372, #7373, #7374, #7376, #7805, #7810, #7816, #9071)
- A socket or a file without read permission at the name of a per-directory filter file adds no rules on a push or pull. A receiver deleted protected files (#9458)
- A FIFO at the name of a per-directory filter file stops the run with exit 11 on every route. A push or pull waited on it, and a local copy ignored it and with `--delete` removed files that its rules would protect. rsync waits (#9451, #9502)
- A local copy copies the files of a source directory whose filter file cannot be opened; it left out the whole directory. With a delete option it then stops deleting, names the filter file and exits 23, where rsync deletes without the rules (#9310, #9502)
- Rules that rsync refuses are refused with its message and exit 1: unknown modifiers, a tab after the rule letter, a missing pattern, and a side inside a one-sided file (#7361, #7375, #7378, #7379, #7380, #7663, #7671, #7672, #7673, #7674, #7676, #7678, #7708, #7712, #7713, #7938, #8239, #8392, #8393, #8407, #8873)
- Filter files are read to the end of each line, spaces included, and deletions use one pass over all rules (#6896, #7107, #7381, #7382, #7699, #7705, #7735, #7739, #7810)

#### Batch files

- Batches written by a local copy can be replayed by rsync 3.5.2. They now hold hard links, ACLs, xattrs, checksums, owner names, change flags, parent directories of `--relative`, entries of several sources, and the basis of each delta (#7596, #7928, #7929, #7957, #7959, #7970, #7972, #8266, #8281, #8288, #8812, #9069, #9187, #9191, #9195, #9306, #9339)
- `--read-batch` obeys `--delete`, `-b`, `-i`, `--max-delete` (exit 25), `--inplace` and an interrupt (exit 20), and replays large incremental batches of rsync (#7139, #7144, #7838, #7897, #8250, #8261, #9088, #9165)
- A recorded file that fails its check is replaced by its recorded resend. Without one the run goes on and exits 23, as in rsync 3.5.3; rsync 3.5.2 can hang (#8776)
- An incomplete or damaged batch ends with exit 12 or 2 and rsync's message; a batch from a newer protocol is refused with exit 2 (#6843, #7149, #7515, #7684, #8152, #9165, #9582)
- The batch file and its `.sh` script follow rsync: header, options, quoting, filter rules and trailer. `-n` writes no batch (#6906, #6932, #6937, #6944, #6949, #6967, #6985, #7124, #7134, #7355, #8036, #8250)
- `--only-write-batch` never writes to the destination, also not on a push to a daemon, skips a file it cannot open, and shows and records every changed entry (#8406, #8879)
- A forced `--checksum-choice` or `--compress-choice` that a batch file cannot hold is refused while a batch is written, as in rsync 3.5.2. The batch was written, exit 0, but could not be replayed correctly (#8872)
- A replay of a protocol 28 batch shows `>f?????????`, because the batch does not hold what changed (#9234)

#### Daemon

- A module with `use chroot` starts with a user or group name: `uid` and `gid` are looked up before the chroot, the default group is `nobody` or `nogroup`, and a module below a directory the daemon's user may not enter is served (#6888, #7316, #7342, #7585, #8079)
- Options sent by a client are honoured: `--timeout`, `--partial-dir`, `--backup-dir`, `--max-size`, `--min-size`, `--log-file`, `--drop-D`, `--temp-dir` and `--only-write-batch` (#7449, #7498, #7501, #7507, #7508, #7511, #7532, #7559, #7577, #7584)
- `rsyncd.conf` is parsed as rsync does: section names, repeated settings, `&include` and `&merge`, defaults, an empty `hosts allow`, a negative `max connections` (#6825, #6924, #6929, #6930, #6933, #7088, #7519, #7685, #8000, #8013)
- Login: groups of the user (also Windows local groups), the greeting and an empty digest list are handled as in rsync (#6928, #6971, #6981, #7086, #7190, #7241)
- A refused client gets the reason, for a failed change of user or group the step that failed, a refused option exits 4, and the connection is closed cleanly (#6963, #7457, #7466, #7563, #7587, #8073, #8076, #8231, #8272, #9033)
- A module with `use chroot = yes` stores symlink targets as they were sent. `/etc/passwd` became `etc/passwd` (#8764)
- `post-xfer exec` also runs when the transfer is cut off or its process is killed (`RSYNC_EXIT_STATUS` is then -1). A name converter can finish its work, and what hooks write to standard error reaches the daemon's (#6878, #7470, #7471, #9652, #9653)
- A client that reaches the daemon through a remote shell exits with the remote shell's status, and the daemon's messages appear once (#8773, #8775, #8808)
- Client paths with `..`, a backslash or a trailing slash or `/.`, and relative module paths, are resolved as in rsync (#7343, #7409, #7411, #7635, #7669, #7788)
- A daemon refuses a pushed symlink, device or hard link that the module's filter excludes, exit 23 (#8233)
- A missing motd or lock file no longer stops the daemon, and the connection and a failed name converter are told apart from an unknown name (#7629, #7670)
- `hosts allow = NAME` admits an IPv4 client when the daemon's resolver prefers IPv6. The daemon called the client's address spoofed and refused it. It now checks a client's name in the address family of the client, as rsync 3.5.3 does (#9876)
- Log: rsync 3.5.2's lines for connections, logins, refusals, transfers and deletions, each written in one piece, with all `log format` codes and the peer's address as given (#7060, #7395, #7677, #7679, #7680, #7697, #7892, #7936, #8058, #8059, #8123, #8135, #8136, #8138, #8147, #8155, #8159, #8160, #8165, #8217, #8226, #8272, #8400, #8787)
- `daemon-seccomp` builds: the filter allows `getgroups`, `mknodat` and `readlink`, so group changes, special files and `--link-dest` symlinks work (#7547, #7589, #8201, #8917)
- inetd mode uses the socket on standard input for both directions and writes nothing else to it (#8011, #8272)
- **The systemd service of the deb and rpm packages works.** It stopped right after the start, and with its capability set every module was refused. It now starts like rsync's own. **Changed protection:** modules below `/home` and `/tmp` are served, new files without `--perms` get the usual mode (it was 600), and settings that go beyond rsync's service file are gone; add them with `systemctl edit oc-rsyncd.service` if you want them (#9929)
- A failed `accept` no longer ends the daemon with the `macos-kqueue` feature, and Windows no longer lets a second process use the daemon's port (#8300, #8340)

#### Attributes and ACLs

- `--usermap`, `--groupmap` and ACL entries follow rsync 3.5.2, also with `--numeric-ids` and a name converter, and an invalid ACL index is refused with exit 12 (#6882, #7360, #9067)
- `-X` and `-A`: a source entry whose attributes or ACL cannot be read is left out, exit 23. A value that changed since the list was built is read again (#8288, #8332, #9089)
- `-X` works on read-only files, `-XX` and attribute filters work on both sides, and macOS provenance data is ignored (#6943, #6959, #6965, #6968, #7002, #7083, #7274)
- `--fake-super` stores and compares owner, mode, type and device number as rsync does, keeps symlinks on Linux and creates placeholders for devices. A damaged record ends the run with exit 11 (#6845, #6879, #7502, #7937, #8226, #8231, #8251, #8332, #8348)
- `--chmod` without `-p`, symlink and directory modes, `a+s` and set-ID bits follow rsync (#7287, #7655, #7748, #7755, #7760, #7766, #7773, #7774)
- Times are set before modes, creation and access times are kept as in rsync, also for directories, and a time that cannot be set is reported (#7087, #7250, #7259, #7656, #7746, #7832, #7946, #8089, #8922)
- Whether oc-rsync acts as root is decided from its real identity, `-E` applies to unchanged files, and symlinks above the destination are followed (#6994, #7003, #7462, #7562, #7574, #7981)

#### Output and exit codes

- `--stats`, the `sent` and `received` totals, speed and file counts match rsync 3.5.1 and 3.5.2. A deeper tree can differ by a few bytes between runs, as rsync's own do. A server sends the names of deleted files only when the client shows them (#6899, #7046, #7062, #7172, #7180, #8217, #8232, #8282, #8327, #8392, #8788, #9069)
- Numbers with `-h`, `--progress` and in file counts look as in rsync 3.5.2 (`48.8Mi`, `782,448B`) (#8383)
- `-i`: rows on a push, a pull and a local copy match rsync for the top directory, deletions, hard links, symlinks, special files, times and dry runs (#6790, #6813, #6907, #6912, #6920, #6922, #6952, #6969, #6983, #6996, #7007, #7020, #7037, #7039, #7043, #7047, #7058, #7076, #7111, #7119, #7170, #7177, #7179, #7193, #7207, #7209, #7215, #7225, #7344, #7353, #7400, #7401, #7505, #8095, #8099, #8406)
- `-v` and `--progress` print rsync's lines in rsync's order: names, banners, `created directory`, `is uptodate`, skip notices, and the count of files still to check (#6786, #6789, #6791, #6793, #6802, #6814, #7407, #7433, #7580, #7627, #7992, #8008, #8116, #8122, #8236, #8324, #8355, #8363)
- `--out-format` and `--log-file-format`: `%b` and `%c` give the bytes sent or received for each file on a push or pull; they gave `0` and `16`. A local copy still prints the file length for `%b`. `%C`, widths and `%%` work (#6829, #6832, #6914, #6915, #6916, #8916)
- `--quiet` also silences the listing, rows, statistics and the daemon's motd (#8117, #8151, #8161)
- `--list-only` prints the listing on a push, does not look at the destination, and works with a remote source (#7010, #7509, #8040, #8308, #9130, #9160)
- Exit codes follow rsync: the first error counts, 23 wins over 24 and 25, and a remote shell that dies or is killed gives 12 (#7106, #7768, #7871, #8110, #8218, #8231, #8283, #9088)
- Errors are printed as `cause` line and `rsync error:` line, with the system's error text and the role that failed. This includes refused values of size options, `--chmod`, `--info`, `--debug`, `--checksum-choice`, `--compress-choice` and `--iconv`, which exit as before (#7042, #7242, #7646, #7647, #7658, #8098, #8115, #8150, #8153, #8157, #8163, #8164, #8286, #8297, #8304, #8354, #8361, #8367, #8372, #8404, #8832, #8916, #8930, #8931, #8932, #8933, #8934)
- Names in messages: UTF-8 is printed as it is, other bytes and control characters as `\#ooo`, and paths are given as rsync gives them (#6806, #6942, #6954, #6977, #7022, #7024, #7063, #7158, #7733, #7780, #7864, #7923, #8034, #8397, #8911, #8922)
- `--debug` and `-vvv` print rsync 3.5.2's traces for the filter, receiver and generator, and the `-vv` totals line counts as rsync does (#7226, #7412, #7637, #8252, #8347, #8709, #8921)
- An unopenable source file is reported once, counted in `--stats` as rsync does, and no longer stops the deletions already decided (#6849, #6934, #7097, #8228)
- A push or pull over a remote shell exits with 23 when a source file vanished and another file could not be written, as rsync 3.5.3 does. A pull exited with 24, so a script that accepts 24 missed the failed file. The last line for exit 24 begins with `rsync warning:` (#9790)
- With `--delay-updates`, a file that stays old because its backup or its staging directory could not be made is named, and the run exits with 23, as in rsync 3.5.3. A push or pull exited 0. The other files are still updated, also when the `--backup-dir` itself cannot be made, where a local copy stopped with exit 11 (#9788)

#### Remote shell and connections

- A server's own `-M` option no longer makes it hang, and a server reads all its options and filter rules wherever they stand. It accepts with `-M` every long option that rsync 3.5.2 accepts there (#7402, #8188, #8353, #8893)
- Embedded `ssh://`: host patterns, identities, `~` and the login name follow OpenSSH, remote errors and `-i` rows are shown, `StrictHostKeyChecking accept-new` works, and the exit code of the remote rsync is used (#6859, #7205, #7783, #7791, #7792, #7803, #7814, #7836, #7856, #7951, #7952, #8225)
- A push over `ssh://` no longer stops for ever when the server sends much while the client is busy with a file, such as the lines of `--delete -v` for 60,000 files or the block sums of many files. When a server is more than 256 MiB ahead of what the client has read, the run ends with an error, exit 12. **Still open:** a pull over `ssh://` (#8605, #9850)
- `--port`, `--sockopts`, `--contimeout`, several addresses of a host and a refused `RSYNC_CONNECT_PROG` work on daemon connections, and connection errors read as in rsync (#6863, #6865, #7431, #7437, #7447, #7456, #8295)
- A host given as an IPv6 address in brackets, such as `[::1]:path`, goes to the remote shell. It was taken for a daemon and refused, exit 1 (#8895)
- `ssh://` or `quic://` in a build without it, and `ssh://` with `--rsh`, give a clear error (#7166, #7175, #7181, #7186)
- Names and option values for a remote host are recognised the same way everywhere (#7154, #7160, #7161, #7201, #7413, #7835, #7846)
- A server that cannot turn on its kernel sandbox reports it and goes on (#7761)

#### Windows

- `--list-only` and the notices about skipped files print names with `/`, and names that are not ASCII keep their `\#303` escapes with `-v`, `--delete` and `--progress` (#9792)
- A Windows sender skips OneDrive placeholders, sockets and other special reparse points with a message, exit 23. They were sent as empty symlinks (#8236)
- A local copy with `..` in an absolute source path no longer fails, and `-R` prints full paths with `/` (#9460)
- Read-only files, `--fsync` on directories, `--one-file-system` across volumes, and warnings for metadata that cannot be kept (#7054, #7163, #7164, #7210)
- The released program starts without the Visual C++ Redistributable. It needed `VCRUNTIME140.dll`, because the build ignored the setting for the static C runtime (#9701)
- Access lists: an inherited list stays inherited at the destination, and entries that rsync's format cannot hold are reported (#7267, #8214)

### Internal

- Every pull request runs rsync 3.5.2's own test suite on Linux and macOS, over a pipe and a TCP daemon, as root and as a normal user. rsync 3.5.0 to 3.5.3 are in the interop matrix. Tests that compare with rsync fail in CI when the rsync binary is missing (#7290, #7337, #7339, #7387, #7391, #7392, #7405, #7408, #7996, #8019, #8033, #8314, #8320)
- All Windows test suites run on every push to master, and CI is split into pull request, master and nightly workflows (#8376, #8377, #8378, #8379, #8385)
- Release benchmarks compare with rsync 3.5.2, 3.5.1 and 3.4.4 and report peak memory; `scripts/perf_gate.py` compares two builds (#7595, #8106, #8386, #8702)
- Building from source needs Rust 1.101, and works from a source archive without `.git` (#7919, #8908, #9772)
- Groundwork for a native Windows daemon; `--daemon` is still refused on Windows (#8229, #8236, #8341, #8349)

## [0.6.4] - 2026-07-18

This release rolls up every change merged since v0.6.3 (roughly 1,200 pull
requests). The entries below are grouped by area and highlight the notable,
user-facing work; consult the linked PRs for full detail.

### Added

**Daemon**
- Support `@netgroup` tokens and forward-resolve hostnames in `hosts allow`/`hosts deny` (#6640, #6595)
- Add per-module syslog tag and facility parameters (#6637)
- Wire per-connection verbosity into daemon log filtering (#6081)
- Replicate the listener across `N` acceptor threads via `SO_REUSEPORT` (#6166)
- Add a macOS `kqueue` accept engine with blocking fallback (#6217)
- Harden worker startup: drop unnecessary capabilities, set `PR_SET_NO_NEW_PRIVS`, log active LSMs, and add an opt-in seccomp BPF syscall filter

**Transfer & SSH**
- Honor `--timeout` with SSH stall detection (#6636)
- Compile the embedded SSH (`russh`) transport in by default (#6271)
- Implement `--copy-dirlinks` and correct `--keep-dirlinks` receiver behavior (#6499)
- Apply alt-dest handling to symlinks, devices, and specials (#6652)
- Copy to backup under `--inplace` to preserve the destination inode, with a basis-offset guard in the delta generator (#6630, #6629)
- Preallocate destination files on the receiver (#6620)
- Support `--only-write-batch` on the server receiver (#6535)
- Match upstream `--partial` temp naming and finalize partial files on interrupt (#6411)
- Deduplicate `INC_RECURSE` sub-lists and the received file list, with path-belongs validation (#6632, #6631)
- Perform implied recursive `--list-only` listing for a daemon source (#6160)
- Materialize symlinks on the Windows network receiver (#6489)
- Add `-vvv` receiver/flist trace messages and a `-vv` delta-transmission status line matching upstream (#6353, #6110)
- Add an experimental, default-off async receiver/sender pipeline (`tokio-transfer`) (#6460)

**Delta & matching**
- Emit `FNAMECMP_FUZZY` and basis xname for `--fuzzy` transfers (#6692)
- Add an opt-in parallel delta scan for large basis files (#6486)
- Wire `DeltaApplicator` into the receiver apply path with compressed-token and sparse-size support (#6212, #6211)
- Enable adaptive work-queue depth by default in the delta pipeline, with an opt-in AIMD grow/shrink controller (#6391, #6348)

**Compression**
- Thread signed compression levels so negative `zstd` levels reach the encoder (#6654)
- Advertise the `lz4` codec after wire-format validation (#6503)
- Honor `RSYNC_CHECKSUM_LIST`/`RSYNC_COMPRESS_LIST` and refuse env-excluded `--checksum`/`--compress-choice` (#6590, #6599)

**Metadata (ACL/xattr/ownership)**
- Preserve creation time on Windows via `SetFileTime` (#6157)
- Classify NTFS reparse points (symlink/junction/mount-point/cloud) and parse their target names into `FileEntry` generation
- Fall back to junctions for unprivileged Windows directory symlinks (#6484)
- Audit-trail unmappable SIDs on Windows DACL apply (#6466)
- Honor `--max-alloc` for xattr datum length (#6680)
- Add Windows long-path support via `to_extended_path` across ACL/xattr and reparse FFI boundaries

**Filters & deletion**
- Wire `MSG_DELETED` for server-side `--delete` output (#6622)
- Emit upstream non-empty-dir and IO-error skip notices during deletion (#6362)

**I/O (fast_io / io_uring)**
- Reflink basis ranges via `FICLONE`/`FICLONERANGE` in the local-copy executor and delta-apply COPY tokens, gated on same-fs (#5836, #5824, #6237, #6101)
- Take a `clonefile` fast path for plain `-a` on macOS, stripping cloned xattrs (#6099)
- Add runtime CoW filesystem detection on Linux (#5832)
- Create NTFS sparse files via `FSCTL_SET_SPARSE` (#6236)
- Dispatch Windows file reads through IOCP with std fallback (#6475)
- Add an `RWF_DONTCACHE` uncached bulk file writer and wire it into the receiver (#6148, #6149)
- Add TCP Fast Open on client connect and daemon accept, plus `TCP_NOTSENT_LOWAT`, `TCP_QUICKACK`, congestion/cork/`SO_REUSEPORT`, and `SO_BUSY_POLL` socket tuning (#6151, #6142, #6124, #6141, #6216)
- Mirror `--bwlimit` as an `SO_MAX_PACING_RATE` kernel hint (#6128)
- Wire io_uring `SEND_ZC` into the daemon sender behind opt-in `--zero-copy` (#6349)
- Add an opt-in Windows Registered I/O socket path (#5821)
- Make the buffer-pool memory cap and block size runtime-configurable via env (#6548, #6509)
- Anchor sandbox operations on the full parent path via `RESOLVE_BENEATH` to close a TOCTOU window (#6343)

**CLI & options**
- Add `--reflink=auto|always|never` mirroring upstream (#5823)
- Add `--checksum-threads` to activate parallel signature hashing (#6227)
- Add `--io-uring=sqpoll-off` (#131) and `--lsm-status` with an EACCES audit hint (#128)
- Port upstream filename octal escaping for output (#6355)
- Render `--list-only` atime/crtime columns with `-U`/`--crtimes` (#6162)
- Produce meaningful local-copy `--stats` (file-list size in sent bytes, I/O acceleration report) (#6096)
- Honor negative `--modify-window` for nsec-exact mtime comparison (#6517)

**Protocol**
- Forward out-format `%o` and `--remove-sent-files` in server args (#6677)

**Other**
- Emit per-directory itemize rows on receiver creation (#6007)

### Changed

- Removed the dormant async-pipeline and ack-batcher from the transfer path (#6676)
- Removed non-upstream in-binary TLS: the client-tls scaffold and deps (#6301) and the `daemon-tls` native TLS feature (#6139)
- Unified `rsyncd.conf` parsing on a single path (#6672); consolidated daemon config parsing into submodules (#6207, #6203)
- Decomposed the receiver and transfer setup into submodules (#6210, #6206), with lazy on-demand flist-segment fetch in the receiver, no behavior change (#6479)
- Split the client remote `ssh_transfer` (#6209) and `disk_commit` (#6208) into submodules
- Split CLI frontend argument and filter-rule parsing into submodules (#6195, #6202)
- Split engine `local_copy` buffer pool (#6199) and `concurrent_delta` parallel-apply (#6196) into submodules; collapsed the transitional `SlotBarrier` adapter (#6430)
- Split `fast_io` `at_syscalls` per syscall (#6189) and retired the dead `send_zc` `from_shared_ring` constructor (`IUC-4`) (#6200)
- Introduced sans-io compressed-token decoding, byte-identical and async-driver ready (#6226), and split the wire `zstd_codec` into submodules (#6204)
- Added the `AcceptEngine` trait to abstract accept-loop polling (#6165) and encapsulated generator sort behind a `DualFileList` API (#5782)
- Removed the flat-flist dead-weight dual path (#6137)
- Consolidated default sources: skip-compress suffixes (#6383) and CVS-ignore patterns (#6374)

### Performance

- **Engine/delta**: small-transfer fast path for the delete pass (`DML-4`) (#6550) and incremental destination filter stack for the delete pass (#6213)
- **Engine/delta**: gate spill zstd on compressibility to cut round-trip CPU (#6537)
- **Engine/delta**: parallelize local-copy delta basis-signature generation (#6182) with bounded-memory parallel signature generation (#6176)
- **Engine/delta**: eliminate per-file copy-buffer churn in local copy (#6312)
- **Engine/delta**: dedupe redundant destination `statx` in `--checksum` local copy (#6424); cache parent device id to drop redundant per-file `statx` (#6416)
- **Transfer & SSH**: track sparse offset in a variable, one `lseek` per hole (#6665)
- **Transfer & SSH**: default `mmap` for large-basis signature reads, byte-transparent (#6347)
- **Transfer & SSH**: intern per-source base instead of per-file full path (#6427)
- **Transfer & SSH**: cork around mux flush burst to coalesce delta-stream segments (`NBUF-2`) (#6235)
- **Transfer & SSH**: opt-in parallel basis signature generation (#6177)
- **fast_io / io_uring**: `RWF_DONTCACHE` basis-window reads (`UNCACHE-5`) (#6164) with version-gated writer selection (#6154)
- **fast_io / io_uring**: shared same-device helper, gate whole-file `FICLONE` on `st_dev` (#6163); skip `FICLONE` on cross-filesystem local copies (#6152)
- **fast_io / io_uring**: gate partial-range `FICLONERANGE` on same filesystem (#6153)
- **fast_io / io_uring**: apply `FILE_FLAG_SEQUENTIAL_SCAN` to basis reads on Windows (#6156)
- **Matching**: drop discarded per-block copies in the gated delta scan (#6658)
- **Matching**: chunked parallel sender-scan delta generator (#6183)
- **Daemon**: honor max connections in the async accept-loop worker cap (#6540)
- **Daemon**: `kqueue` socket-readiness for the macOS daemon accept path, default-off (#6329)
- **Protocol**: stream zstd token literals per `CHUNK_SIZE` (#6592)
- **Memory/RSS**: return freed pages promptly via jemalloc to bound RSS at scale (#6313)
- **Memory/RSS**: memoize uid/gid name lookups during flist build (#6422)
- **Other**: `kqueue` `EVFILT_TIMER` for sub-ms bandwidth sleeps on macOS (#5818)

### Fixed

- `$HOME/.cvsignore` is opened through the same ownership-checked open as every other merge file and read once per transfer session, as rsync 3.5.2's `get_cvs_excludes()` reads it once per process (`exclude.c:1494-1507`, `1680-1684`); a missing, unreadable or refused file still adds nothing
- In a merge file read without prefixes (`merge,-`, `:+`, `:w-` and the like), `!` and `clear` are literal patterns, as in rsync 3.5.2 (`exclude.c:1273-1275`); a local copy cleared the list on them and a top-level merge refused the file. Only a `C` rule's file lets a bare `!` clear the list, and that now also holds for the `.cvsignore` a server sender reads for `-C` and for the `:C` rule a `-C` push sends
- Word-split filter sources - a `w` or `C` merge file, a `.cvsignore`, `$HOME/.cvsignore`, `$CVSIGNORE` and a word-split `--filter` string - split only at C `isspace` characters (space, tab, newline, vertical tab, form feed, carriage return), as rsync 3.5.2 does (`exclude.c:1249-1255`, `1458-1462`, `1772`). A non-breaking space or another Unicode space now stays inside a pattern instead of ending it
**Daemon**
- Survive transient `accept(2)` errors (`ECONNABORTED`/`EMFILE`) under load instead of treating them as fatal (#6763)
- Enable `SO_KEEPALIVE` on accepted client sockets and align listener socket options with upstream (`SO_REUSEADDR` only by default, honor `--port 0`) (#6720, #6562)
- Hold `max-connections` slots with `fcntl` record locks and honor per-module reverse-lookup and lock-file directives (#6712, #6610)
- Resolve uid/gid names in `rsyncd.conf` (not just numeric) and emit `@ERROR: invalid uid` on resolution failure (#6675, #6691)
- Force numeric ids for an unset directive under `chroot`, and keep the uid/gid name-list on the wire for daemon-forced `numeric-ids` (#6699, #6468)
- Match upstream `rsyncd.conf` parsing: whitespace-insensitive param names, bool/int values, backslash continuation, `&include` scoping, and `path = /` modules (#6596, #6579, #6584, #5517)
- Apply previously-unhandled module directives (auth access-level, ignore-errors, numeric-ids, incoming/outgoing `chmod`) at transfer time (#6464, #6603)
- Enforce `refuse options` against client requests and expand the compress alias to all `-z` variants (#6270, #6529)
- Match upstream `secrets-file` handling: group-readable permission mask, `@group`/wildmatch auth-user matching, and reject strict-modes secrets with `@ERROR` (#6251, #6392, #6409)
- Refuse device options by default and reject out-of-module `--link-dest`/`--copy-dest` paths, confining alt-basis paths to the module root (#6463, #5778, #5540)
- Do not send `@RSYNCD: EXIT` after `@ERROR`; echo the `@ERROR` line verbatim before the structured error and emit MOTD with the correct trailing newline (#6381, #6372)
- Drain to peer EOF after half-close to avoid an abortive RST mid-download, and retry `EINTR`/`EWOULDBLOCK` in the teardown goodbye drain (#6556, #6564, #5718)
- Run `post-xfer exec` on refused transfers and scope `RSYNC_ARG*`/`RSYNC_REQUEST`/`RSYNC_RAW_STATUS` to match upstream (#6482, #6481, #6476)
- List all daemon modules regardless of host access, and forward-confirm reverse DNS for `hosts allow`/`deny` (#6616, #6339)
- Surface Landlock best-effort downgrade instead of hiding it, and widen the Landlock allowlist to validated `ref_dirs`/`temp_dir`/`partial_dir` (#6686, #6600)
- Emit deletions and `NDX_DEL_STATS` on daemon-receive uploads even without `--stats` (#6588, #6543)
- Default listener behavior corrected to upstream IPv4-only with per-family bind fallback (#5908, #5885, #5875)

**Transfer & receiver**
- Do not delete an `--inplace` destination on mid-transfer abort, preventing data loss (#6340)
- Verify the whole-file checksum before committing on the receiver (#6626)
- Defer `--remove-source-files` unlink until `MSG_SUCCESS`, and guard the sender-side unlink (#6668, #6580)
- Defer `--delete-delay`/`--delete-after` unlink until after transfer so per-directory filters protect at delete time (#6618, #6519)
- Back up existing specials/symlinks before the receiver replaces them, and create fifo/device specials on protocol receive (#6614, #6469)
- Dirfd-anchor receiver commit/backup rename and anchor Windows temp-create + rename against reparse-point TOCTOU (#6336, #6688)
- Drain the delta stream when a pipelined receiver temp-create fails (exit 23, no desync) (#6249, #6253)
- Resolve sent uid/gid names to local ids for file ownership, and honor `--numeric-ids` in name matching (#6500, #6296)
- Match upstream sparse hole granularity and `sparse_end` for network sparse writes (#6501, #6442)
- Gate receiver dest-path creation on `--mkpath` and auto-create the destination root only for multi-file transfers (#6257)
- `--update` transfers when the destination type differs from the source, and honors `--modify-window` in the quick-check (#6255, #6252)
- Full-content resend on the `--append` redo pass; verify the append-prefix checksum for protocol < 30 and skip a source shrunk below flist length (#6662, #6497, #6589)
- Validate received flist names against implied includes and re-filter them on the receiver (#6627, #6624)
- Fail-closed `INC_RECURSE` sub-list `dir_ndx` validation, and honor negotiated `CF_INC_RECURSE` on the receiver (#6619, #6495)
- Report the real "Total transferred file size" and reconstruct the `created_*` `--stats` breakdown on remote transfers (#6723, #6687, #6681)
- Surface delay-updates rename failure instead of silently skipping, and link hardlink followers after the delayed-updates rename (#6728, #6645)
- Handle receiver data-discard without panicking, and turn a buffered `map_file` out-of-range read into an `Err` (#6272, #6586)
- Grant transient `u+rwx` to read-only dirs during transfer and retry inplace open without `O_CREAT` on `EACCES` (#6494, #6104)
- Report signal aborts as `RERR_SIGNAL`, not a per-file partial (#6413)
- Protect mount points in the `--one-file-system` delete pass and scope the receiver root delete to content dirs (#6571, #6527)
- Use a partial-dir file as the delta basis on resume (`FNAMECMP_PARTIAL_DIR`) (#6506)
- Implement `--copy-devices` in the protocol sender and gate device server-args on sender direction (#6473, #6467)

**SSH transport**
- Thread `--timeout` into the SSH stall watchdog end-to-end and connect-timeout via `--contimeout` (expiry exit 35) (#6649, #6704)
- Auto-enable `blocking_io` for `rsh`/`remsh` remote shells and forward `--ipv4`/`--ipv6` to the ssh child as `-4`/`-6` (#6724, #6715)
- Surface async-runtime death on the sync bridge instead of hanging (#6278)
- Keep server stdio blocking and retry `WouldBlock` in the write loop; half-close/drain stdout in both server roles to break shutdown deadlocks (#5733, #5781, #5792)

**Delta & matching**
- Enforce inplace basis offset-monotonicity in the matcher and seek past in-place matched blocks at the same offset (#6625, #6603)
- Avoid read-after-write basis corruption with `--inplace` + delta and mirror upstream inplace matched-block copy for re-ordered content (#5889, #5862)
- Produce wire-identical parallel delta via spatial-split overlap merge and reset the consumed bitset before a chunked parallel scan (#6546, #6187)
- Match the trailing partial block in local-copy delta (#6333)
- Port upstream `fuzzy_distance` and compare fuzzy candidate names by raw bytes for `--fuzzy` basis selection (#6439, #6646)
- Select the best-match reference basis by `match_level`; copy a `link-dest` match-level-2 basis instead of hard-linking (#6441, #6401)
- Compute per-file flist checksums on the sender under `--checksum`, and use `xxh128` for local `--checksum` to match negotiation (#6520, #6415)

**Filters & exclude/delete**
- Per-dir `!` clears inherited ancestor merge rules, and scope `!` clears to the local merge context (#6701, #5905)
- Inherit ancestor per-dir-merge rules into subdirs for delete-protection timing, and gate dir-exclude descendants by ancestor first-match (#6513, #6559)
- Evaluate CLI filter rules in true command-line order, and protect excluded-dir children on the delete pass (#6405, #6034)
- First-match-wins for protect/risk rules, and honor receiver-side, exclude, and perishable rules in `--delete` (#6274, #6414)
- Isolate destination-deletion merge load from source filters and drop excluded entries from the keep-set when deletable (#6066, #6064)
- Port upstream `wildmatch dowild`, eliminating `**` divergences and normalizing bare interior `**` (#6079, #5751)
- Abort on a perishable rule sent to a proto<30 peer, and gate the `:C` CVS modifier per protocol (#6726, #6718)
- CVS handling: keep `-C` CVS rules local on the receiver, emit only `C` on the wire, and apply `no-inherit` per upstream (#6718, #6428, #5869)
- Case-sensitive long-form filter directive keywords and correct rule-separator/whitespace handling (#6588, #6576, #6448)
- Match upstream unknown-rule error text and exit code, and reject the `e` modifier on non-merge rules (#6352, #6292)
- Order the local delete plan by upstream traversal order, not a byte sort (#6446)
- Auto-exclude `--partial-dir` from transfer and deletion (#6505)
- Carry dir-merge `:s`/`:r` side onto the wire for delete-pass parity and inherit parent side flags in nested merges (#6075, #6065)

**Metadata (perms/ACL/xattr/ownership/times)**
- Restore setuid/setgid/sticky bits after applying ACLs and after `chown` (#6721, #6581)
- Preserve the transmitted ACL mask on the receiver (no narrowing to a named entry) and remap ACL user/group ids via id-list for cross-host `-A` (#6493, #6346)
- Resolve ACL named-entry id/name instead of dropping to root, and inherit the default ACL when computing destination file mode (#6127, #5841)
- Non-root `-X` sender transmits `security.*` xattrs; filter received xattrs on apply via `xattr_name_allowed` and drop non-user xattrs on a non-root receiver (#6722, #6682, #6591)
- Number wire xattrs ascending to match the receiver, and unseed the xattr-abbreviation checksum to match upstream (#6698, #6375)
- `--usermap`/`--groupmap` must match the sender-transmitted name; mirror upstream numeric-range parsing and warn-and-continue on unknown targets (#6696, #6574, #6344)
- Apply dir perms/setgid without `-p`, omit atime unless requested, and reject `--chmod` copy-syntax clauses like upstream (#6694, #6561)
- Match upstream `chmod.c` parse/apply semantics exactly, including permission-copy specs (#6373, #6265)
- Skip a `crtime` set when unchanged, tolerate the HFS+ root, and tolerate `ENXIO`/`EROFS`/`EOPNOTSUPP` when setting times on special files (#6725, #6113)
- Symmetric `--modify-window` mtime comparison matching upstream `same_time` (#6247)
- Read macOS resource forks past the 64 MiB `getxattr` ceiling (#6433)
- Correct `--fake-super` `%stat` xattr encode/decode and treat `ENODATA`/`ENOATTR` as success when removing fake-super metadata (#6268, #6487)
- Gate non-root `chown` by privilege to match upstream (#6067)
- Chmod through a dirfd to block a parent-symlink escape (#5732)

**Compression**
- `-z --skip-compress` keeps codec framing, and use the upstream `DEFAULT_DONT_COMPRESS` skip-compress suffix list (#6697, #6285)
- Stream compressed-token inflate to match upstream, fixing explicit-choice vstring desync and an all-literal pipeline deadlock (#6657, #6471)
- Clamp `--compress-level` to the codec range, allowing negative zstd levels down to `ZSTD_minCLevel` (#6403, #6648)
- Apply the negotiated compress level to the token encoder and honor daemon `dont-compress '*'` whole-stream store (#6578, #6602)

**Protocol & wire**
- Map bounded wire-read overruns and protocol violations to `RERR_PROTOCOL` (exit 2), with correct RERR codes for xattr/acl/nsec/multiplex overruns (#6633, #6594, #6635)
- Reject out-of-range ACL access bits, out-of-range hardlink reference index, and flist entries with invalid mode-type bits (#6661, #6644, #6575)
- Tombstone flist duplicates to keep `NDX` aligned, and gate `XMIT_*_NAME_FOLLOWS` on `inc_recurse` (#6670, #6498)
- Match upstream ACL/xattr wire caps and cap del-stat; gate xattr name-abbreviation encoding on protocol version (#6669, #6496)
- Preserve invalid bytes verbatim in iconv include-bad and honor negotiated symlink-target iconv gating with strict-failure semantics (#6674, #6641)
- Reject a 256-byte negotiation vstring and decode the sender xname as a vstring (not a varint) (#6299, #6298)
- Legacy rdev-major reset for proto 28-30 specials and legacy longint end-of-run stats for protocol < 30 (#6388, #6438)
- Proto-29 sender checksum seed and hardlink flist encoding, plus MD4 whole-file seed gated on protocol < 30 (#6434, #6700)
- Honor `--checksum-choice` during binary negotiation and clamp `s2length` to the negotiated digest width (#6421, #6660)
- Checked arithmetic on wire-derived indices, and guard `read_varint`/flist-name decode against integer/length overflow (#6085, #5874, #5764)
- Send `--delete` instead of `--delete-during` for bare delete mode (#6358)
- Add defense-in-depth wire bounds for flist names, ID lists, and timestamps, and bound the compressed-token decoder counters against overflow (#5511, #5509)

**CLI & options**
- Options after operands (popt order parity) and lone `-h` help / `--old`/`--secluded` conflict / `-a` flag ordering (#6474, #6729)
- Match upstream `--stats`/`--progress` output formatting, `progress2` TTY framing with 1s throttle, and thread human-readable mode into count fields (#6693, #6544, #6727)
- Honor upstream's 4 human-readable levels, `-hh` base-1024, and thousands-grouping of counts/rates/speedup (#6371, #6107, #6135, #6119)
- Transfer rate uses the wall-clock span, not summed per-file durations (#6123)
- Match upstream `parse_size_arg` for `--max-size`/`--min-size` and reject scientific notation in `--bwlimit` (#6389, #6404)
- `--max-delete` must not enable deletion, with option-validation parity (#6695)
- Forward the correct server-args over SSH: `-C`, `--skip-compress`, `-XX`/`-UU`, `--append`/`--append-verify`, `--debug=`, negation flags, and more `server_options()` long flags (#6667, #6492, #6587, #6524, #6528)
- Honor `--protocol=NUM` over ssh/remote-shell and align choice/protocol/empty-filter exit codes with upstream (#6514, #6526)
- Pass 8-bit filename bytes raw under `--8-bit-output`, and render listing/out-format dates in local time via `localtime_r` (#6384, #6130)
- Distinguish `%b`/`%c` transfer-byte direction and match upstream `%L` width, `%G` default, and skipping-directory output (#6293, #6363)
- `--progress` implies `--info=name` and silences per-file progress for up-to-date entries; normalize progress path separators to `/` on Windows (#6118, #6095, #6138)
- List symlinks and specials in `--list-only`, exit 0 for a successful local `--list-only`, and list a directory entry without a trailing slash (#6369, #6193, #6198)
- Reject invalid `--chmod` specs to match `parse_chmod`, accept copy-from-category and empty perm sets (#6256, #6408)
- Default recursive to false when neither `-r`, `-a`, nor `--files-from` is set, and only send `-W` when whole-file is explicitly requested (#5739)
- `--files-from` fixes: flatten under `--no-relative`, gate implied-dirs emission to protocol >= 30, and resolve a `localhost:` prefix as hybrid local-open + wire-forward (#6530, #6512, #5982)

**Batch**
- Honor `--checksum-seed` and enforce `MAX_BATCH_NAME_LEN`, and gate batch-file stats encoding on protocol version (#6717, #6453)
- Enforce iconv batch-flag match and honor `--from0` in the `.sh` wrapper; include pass-through options in `--write-batch .sh` (#6577, #6387)
- Never open a non-regular replay entry as a delta basis and preserve regular-file mode through symlink replay (#6031, #5881)
- Skip destination writes in `--only-write-batch` local-copy mode (#6598, #6027)

**Core / misc**
- Propagate raw child/remote exit codes like upstream and match upstream error role trailers (`[sender]`/`[generator]`) and text (#6378, #6341)
- Propagate the daemon rejection exit code instead of a fixed 23 (#6477)
- Match upstream `errno` suffix `(N)` in I/O error messages and align exit-code description strings with `rerr_names` (#6146, #6059)
- Validate `--temp-dir` exists before transferring, and exit 23 for a missing source while continuing the rest (#6523, #6132)
- Fold `--files-from` into the config `dirs()` resolver and honor `--delay-updates` on a daemon-pull receiver (#6710, #6647)
- Match upstream `server_options` arg forwarding on the SSH path and forward `--delete`/`--ignore-missing-args` to the daemon server (#6656, #6269)
- Stream the whole-file checksum via a read window rather than mmap (#6709)
- Unregister the temp path from the cleanup registry on guard drop to fix a leak (#6342)
- Validate sum-header wire fields to reject malformed input (DoS) and audit CVE-2026-43617 hostname ACL bypass with a regression test (#6338, #5508)
- Bound recursive copy depth to prevent stack overflow (#6048)
- Windows fast-copy: drain in-flight IOCP ops on mid-batch error (data-loss/UAF), honor `-X` and xattr filters, and correct the `COPY_FILE_NO_BUFFERING` flag value (#6331, #6325, #6121)

### Internal

- Systematic rustdoc and comment-cleanup campaign across every workspace crate: `filters`, `compress`, `checksums`, `metadata`, `protocol`, `daemon`, `engine`, `transfer`, `fast_io`, `rsync_io`, `xtask`, plus a batch of smaller crates (#6731, #6732, #6737, #6741, #6760)
- Per-submodule rustdoc tidy for hot paths: `local_copy` executor, `concurrent_delta`, `delete/`, generator, receiver, `disk_commit`, `io_uring` (#6776, #6743, #6738, #6745, #6744)
- Dropped decorative dividers, banners, debug-narration and restatement comments from tests and root modules while preserving upstream-reference notes (#6759, #6756, #6753, #6386)
- Corrected stale doc claims against actual code: buffer-pool clamp and memory cap, temp-file naming, `walk` default crate (`jwalk`), `statx`/`io_uring` behaviour, `InvalidFnameCmpType` (#6765, #6764, #6750, #6757, #6752)
- Fixed daemon stale connection-limit and Windows gid docs, and CLI out-format token / filter / progress rustdoc (#6771, #6768, #6767)
- Repaired unresolved rustdoc intra-doc links breaking the Pages build across the workspace (#6671, #6558, #6420, #6418, #5872, #5616, #5621)
- Refreshed the tracked upstream reference to rsync 3.4.4 in prose, comparisons and benchmarks (#6779, #6770)
- Aligned status docs with shipped code: incremental-recursion default-on, ACL interop receiver gap resolved, Windows symlink support in README (#6402, #6547, #6508)
- Upstream-fidelity and security audits: `.unwrap()` panic surface in hot paths, bare-slice indexing on attacker inputs, per-dir `:C` merge-modifier parse gap, non-trailing-slash sub-path behaviour (#5580, #5708, #142)
- UTS root-cause synthesis and audit trail: exclude-lsh deep audit, files-from hang, reverse-daemon-delta varint overflow, goodbye-flush regression, cross-cutting UTS-X triage (#5977, #5976, #5975, #5974, #5546)
- Windows Tier-2 support-matrix disclosure and stub inventory reconciled against shipped-vs-design audits (#5595, #5584, #5999)
- I/O-acceleration design and platform-parity docs: reflink dispatch, `TCP_NOTSENT_LOWAT`, TCP Fast Open, RIO, kqueue, io_uring buffer-ring sizing, cross-platform acceleration matrix (#5997, #5996, #5993, #5964, #5965, #6170)
- Design and roadmap records for delete/exclude parallelism (DECIDE/EXECUTE seam), ReorderBuffer ring sizing, async receiver scoping, flat-flist flip decision (#6089, #6051, #5987, #6231, #5827)
- Removed daemon-tls and flat-flist design/audit docs and scrubbed native TLS references after feature removal (#6143, #6140)
- Packaging and operator guidance: AppArmor profile and SELinux policy templates for `oc-rsyncd`, landlock build guidance, `rust-landlock` as preferred sandboxing primitive (#5602, #6215, #5549)
- Environment and infra notes: GHA IPv6 dual-stack listener quirk, SQPOLL in rootless containers, `Cargo.lock` maintenance discipline (#5956, #5896, #5753)

- Ported upstream testsuite edge cases to nextest in successive rounds, covering hardlinks INC_RECURSE, atimes/crtimes round-trip, delete-missing sentinels, chdir-symlink-race, compress-zlib-insert overflow (#6335, #6330, #6324, #5950, #5895)
- Added an upstream CLI-argument fidelity suite and pinned exclude-lsh six-leg sub-transfer and files-from dotdir-walk matrices (#6516, #5979, #5883)
- Interop-validated filter `protect`/`risk`/`hide`/`show` modifiers and `:C` bare-modifier wire bytes against upstream (#6273, #5980)
- Fuzz and differential coverage: seeded under-provisioned corpora, ancestor-directory exclusion in filter harnesses, `buffered_map` fuzz target plus UTS-18 regression corpus (#6429, #6023, #89)
- Property and bound tests: `bithash` false-positive bound and block-skip iteration count, zlib/zstd/lz4 decoder panic-freedom, zlib size monotonicity replacing a flaky speed check (#6488, #96, #6364)
- Determinism and stress hardening: reorder disk-reassembly under adversarial arrival, parallel-apply write/verify overlap, FICLONE concurrent same-fs clones, deterministic AIMD and adaptive-pool clocks (#6443, #6478, #6100, #6719, #6555)
- Deflaked and serialized global-state tests: buffer-pool singleton, `disk_commit` cleanup registry, reorder backpressure, Windows daemon-spawn negotiation (#6368, #6444, #6628, #6307)
- Platform-gated tests for cross-platform CI: Unix-only timestamp and POSIX-absolute reference cells, Windows-incompatible platform tests, SQPOLL integration gated to Linux (#5766, #5762, #5777, #5695)
- Windows metadata coverage: symlink/junction and ADS round-trips, reparse-point RAII fixtures, NTFS-path assertions (#94, #95, #85)
- Daemon and goodbye-phase regression coverage: daemon-gzip `-zz` goodbye flush, `path=/` with `use chroot=no`, goodbye timeout/disconnect, `NDX_DONE` contract (#6002, #5532, #5707, #93)
- Added shared test-support harnesses: `DirDiff` tree comparison, `OcRsyncCliRunner` + `LshRunnerStub`, self-skip prerequisite helpers (#6279, #6288, #6282)
- Security-focused coverage: hostname ACL resolution before chroot (GHSA-rjfm-3w2m-jf4f), `security.selinux` xattr round-trip, DirSandbox error contract (#5533, #98, #97)

- Made the upstream rsync testsuite a required check with reusable real+skip legs, and added root and non-root testsuite legs for the 3.4.4 gate (#6233, #6245)
- Added a standalone Upstream Testsuite workflow with README badge and surfaced per-test FAIL via annotations, summaries and XFAIL log detail (#6683, #6006, #5850, #6161)
- Added a one-shot validation workflow that re-runs a failing testsuite test against the upstream rsync binary (#5851)
- Pinned upstream rsync 3.4.4 across interop and remaining workflow matrices; promoted proto-29 RP28 legs to blocking (#5539, #5545, #6449)
- Introduced a fast PR gate against `--locked` removal from cargo invocations and shell helpers, auditing all workflow YAMLs (#5816, #5754, #5750)
- Added a suite of Windows nightly test cells: IOCP high-IOPS, daemon-crate, OpenSSH/`rsync_io`, NTFS ACL, reparse/symlink, ADS xattr, long-path `\\?\`, case-insensitive collision (#6323, #43, #45, #47, #49)
- Published workspace rustdoc to GitHub Pages and dropped `--cfg docsrs` from Pages RUSTDOCFLAGS to compile on stable (#5560, #5562)
- Benchmark workflows: published zsync matching benchmarks and pointed `benchmark.py` at upstream rsync 3.4.4 (#6542, #6043)
- Cargo.lock automation: auto-sync on Cargo.toml PRs, weekly `cargo-update` cron, regen-at-job-start, fork-PR diff comments (#5706, #5701, #5699, #6011)
- Reliability fixes for flaky infra: free disk space on Linux jobs, retry musl rustup fetch timeouts, retry interop smoke on daemon max-connections, tolerate cold-cache offline `cargo update` (#6201, #6300, #6309, #5729)
- Pinned the nightly toolchain around a `rustc_ast` ICE and tracked a non-required nightly 3.5.0dev testsuite cell (#6585, #6240)
- Grouped dependency bumps via the actions group and DRY'd release-binary builds into a composite action (#6320, #6186, #5797, #6035)

- Removed validated orphan and never-compiled source files, plus orphaned `set_tcp_congestion` helper and dead non-unix `sendfile`/`recv_fd` re-exports (#6749, #6144, #99)
- Dependency bumps: `russh` 0.62.1, `tikv-jemallocator` 0.7.0, `zlib-rs` 0.6.6, `cargo_metadata` 0.23.1, plus grouped minor-and-patch batches (#6321, #6322, #6419, #5512, #6551)
- Security advisory bump for `crossbeam-epoch` 0.9.20 (RUSTSEC-2026-0204) (#6328)
- Lockfile housekeeping: regenerate for upstream drift, pin `cargo-platform` 0.3.2 for rustc 1.88 compat, sync compress proptest dev-dep (#100, #101, #90)
- Formatting and hygiene: `cargo fmt --all` on master, import ordering in `filters/set.rs`, `inspect_err().ok()` for charset parse, master fmt+clippy hygiene (#5700, #5744, #6532, #5728)
- Version and template housekeeping: pin upstream rsync 3.4.4 (closes #4965), release-notes template reference, Homebrew formulas for v0.6.3 (#5538, #5776, #5506)

## [0.6.3] - 2026-06-05

### Security

- SEC-1 status promoted to MOSTLY FIXED reflecting `.f/.g/.h/.i/.j/.k/.l/.m/.n` ship state (#4691)
- Partial-mitigation status for CVE-2026-29518 / CVE-2026-43619 via SEC-1 `*at` chain (SEC-1.o-partial) (#4672)
- `renameat` sandbox helper for atomic in-sandbox renames (SEC-1.j) (#4693)
- `fchmodat`/`fchownat`/`utimensat` sandbox helpers for metadata application (SEC-1.i) (#4690)
- `mkdirat`/`symlinkat`/`linkat` sandbox helpers for create-path operations (SEC-1.h) (#4683)
- Replace `remove_file`/`remove_dir` with `unlinkat` in `fast_io` + `transfer` (SEC-1.g) (#4671)
- Replace `lstat`/`symlink_metadata` with `fstatat(AT_SYMLINK_NOFOLLOW)` (SEC-1.f) (#4668)

### Added

- `pre-xfer exec` / `post-xfer exec` daemon directives with `RSYNC_ARG#` env vars and stdout capture (#5503)
- `--password-command` option for daemon authentication (#5500)
- Forward `--stop-at` deadline to remote server in SSH transfers (#5499)
- Forward `--remote-option` (`-M`) args to remote rsync process (#5498)
- Wire `--compress-threads` through transfer pipeline to zstd encoder (#5496)
- Embed filter rules in batch replay scripts (#5495)
- Wire `--info` subcategory dispatch to thread-local verbosity config (#5494)
- Parse missing upstream `rsyncd.conf` directives and warn on unknown keys (#5489)
- `--delay-updates` final rename sweep in remote receiver (#5398)
- `--partial` / `--partial-dir` file retention on interrupt (#5388)
- `--info=progress2` sliding-window rate, format, and parsing (#5382)
- Wire progress tracker into daemon transfer pipeline (#5383)
- `--ignore-missing-args` and `--delete-missing-args` flags (#5384)
- Handle invalid byte sequences in `FilenameConverter` (#5385)
- Handle progress2 interaction with `--outbuf` and terminal detection
- Stamp `mtime=0` on retained partial files for plain `--partial` (#5430)
- Negate modifier (`!`) for filter rules (#5426)
- Daemon-over-remote-shell mode for SSH with `::` operands (#5364)
- `--server --daemon` remote-shell daemon mode over stdio (#5353)
- `flush_workers`/`drain_inflight` barrier API on `ParallelDeltaApplier` (FFB-2) (#4665)
- Warn when `rsync --compress` meets SSH `-C` (double-compression detection, SSC-1) (#4667)
- Warn on SSH stderr socketpair-to-pipe fallback (SSF-2) (#4663)
- Adaptive per-file basis-read dispatch in `fast_io` (SMR-3c) (#4441)
- mmap-to-io_uring size threshold dispatch in `fast_io` (SMR-3b) (#4435)
- Wire `SpillGranularity::PerItem` in spill write path (STN-5) (#4428)
- `--spill-dir` and `--spill-threshold-bytes` CLI flags (STN-11) (#4423)
- io_uring file reader behind `iouring-data-reads` feature (IUD-6) (#4410)
- Mark `ssh-socketpair-stderr` as opt-in feature with default-path test (SSE-5) (#4389)
- Env-var overrides for `SpillPolicy` (STN-8/9/10) (#4404)
- Graceful BGID exhaustion fallback with typed error (BGE-6) (#4391)
- Wire `--acls` to Windows DACL (#4388)
- `IORING_OP_SEND_ZC` behind `iouring-send-zc` feature (IUD-7) (#4422)
- `SpillCompression::Zstd` behind `spill-compression` feature (STN-7) (#4416)
- Page-aligned `BufferPool` for IOCP no-buffering (#4374)
- `SpillPolicy.reclaim`: `KeepInMemory` vs `RespillAfterRead` (STN-4) (#4400)
- Typed error variants for `Arc::try_unwrap` failure paths (#4357)
- Opt-in io_uring data-write dispatch for large files (IUD-5) (#4397)
- mmap-free-basis experimental feature in `fast_io` (SMR-3a) (#4438)
- RSS-aware spill trigger (STN-6) (#4421)
- Async stderr drain task for SSH socketpair (#4363)

### Changed

- Enable parallel receive-delta by default via Path B heuristic (PIP-3 + PIP-5) (#4666)

### Performance

- Add million-file RSS benchmark scaffold (#5478)
- Add DashMap concurrent-access benchmark scaffold (#5479)
- Add checksum wall-clock benchmark scaffold (#5476)
- Add daemon connection scaling benchmark scaffold (#5475)
- Add `copy_basis_range` benchmark scaffold (#5474)
- Add concurrent session scaling benchmark scaffold (#5473)
- Add bandwidth-constrained checksum benchmark scaffold (#5472)
- Add SEND_ZC zero-copy benchmark scaffold (#5477)
- Tune russh client config for faster SSH handshake (#5490)
- Optimize generator no-change scan path (#5466)
- Optimize no-change scan path for 100K-file scale (#5468)
- Eliminate redundant stat calls in metadata no-change path (#5492)
- Add `metadata_unchanged` fast-path for no-change generator scan (#5462)
- Unify multiplex flush discipline across transfer roles (#5464)
- Compact `FileEntry` from 88 to 80 bytes per entry (#5481)
- Reduce per-file overhead in SSH push no-change scan path (#5471)
- Eliminate redundant file reads in SSH push sender path (#5470)
- Eliminate redundant stat syscalls in SSH pull path (#5469)
- Implement remaining checksum overhead optimizations (#5465)
- Reclaim completed INC_RECURSE flist segments to reduce RSS (#5467)
- Increase checksum read buffer from 64KB to 256KB (#5460)
- Add BufReader wrapping for SSH pull read path (#5461)
- Remove intermediate BufReader from whole-file transfer (#5459)
- Tune mimalloc arena reservation and purge delay for lower RSS (#5488)
- Reuse readdir buffer across recursive directory traversal (#5484)
- Replace `Path::join` with `PathBuf::push/pop` in traversal (#5483)
- Eliminate heap allocations in `format_decimal_bytes` (#5486)
- Use move semantics for `ClientEvent` conversion (#5485)
- Pre-size `Vec<LocalCopyRecord>` to eliminate growth copies (#5482)
- Scaffold PIP-6 end-to-end parallel-vs-sequential bench harness (#4679)
- Scaffold BR-3j.f DashMap cores-vs-throughput re-bench harness (#4682)
- Scaffold IUS-3 SEND_ZC vs plain SEND bench harness (#4680)
- Keep rolling `s1`/`s2` in SIMD registers across stripe (CSP-2 F1) (#4451)
- **Delta matching**: incorporated four zsync-inspired internal optimizations
  to the receiver's block-match path. All four are pure refactors of the
  in-memory match index - wire bytes, capability flags, sum-head fields, and
  golden-byte fixtures are unchanged, and transfers against upstream rsync
  3.0.9 / 3.1.3 / 3.4.1 remain byte-identical.
  - **bithash prefilter** ([#3737](https://github.com/oferchen/rsync/pull/3737),
    commit `3d0391d8`): a 32-bit one-sided bit array gates the strong-checksum
    lookup so non-matching rolling-hash windows are rejected before any
    hashtable probe. Mirrors zsync's `librcksum/rsum.c` bithash gate and
    eliminates roughly seven of every eight post-tag-table misses on the hot
    path.
  - **sequential-match extension** ([#3751](https://github.com/oferchen/rsync/pull/3751),
    commit `6122b507`): after a confirmed block match the receiver attempts to
    extend the run by checking consecutive basis blocks directly, avoiding
    re-entry into the rolling-hash loop while a contiguous span of basis
    blocks keeps matching.
  - **matched-block pruning** ([#3748](https://github.com/oferchen/rsync/pull/3748),
    commit `aa7eb8a4`): once a basis block is consumed by a match it is
    removed from the lookup table so later windows skip duplicate probes.
    Mirrors zsync's `librcksum` post-match prune; duplicate basis blocks are
    handled by the existing strong-checksum gate.
  - **compact-key layout** ([#3994](https://github.com/oferchen/rsync/pull/3994),
    commit `58860a82`): replaces the pointer-chasing
    `FxHashMap<(u16, u16), Vec<usize>>` with a flat open-addressing table
    keyed by packed `(rsum_low, bucket_idx)` entries, giving sequential probes
    cache-friendly access and removing per-bucket heap allocations.

### Fixed

- Align daemon `@ERROR` responses with upstream rsync wording (#5504)
- Forward `--trust-sender` and `--checksum-seed` to remote server (#5501)
- Wire `--contimeout` to embedded SSH (russh) connection path (#5497)
- Increase default daemon listen backlog from 5 to 128 (#5487)
- Suppress descendant matchers for anchored wildcard filter patterns (#5441)
- Build delta signature before backup rename to prevent false vanished error (#5440)
- Skip parent directory preparation in dry-run mode (#5439)
- Re-apply directory mtimes after transfer to prevent clobbering by child writes (#5442)
- Emit directory records before children in itemize output (#5432)
- Apply umask masking for chmod clauses without explicit who-specifier (#5428)
- Implement `dest_mode()` computation for non-preserve-perms transfers (#5427)
- Deduplicate repeated source operands to prevent duplicate transfers (#5425)
- Handle embedded `/./` markers in `--files-from` entries (#5433)
- Follow symlinks when emitting implied parent directories (#5436)
- Preserve directory mtime after deferred deletions (#5431)
- Force dry-run mode for `--only-write-batch` local transfers (#5424)
- Allow `--rsync-path` on local copies to match upstream behavior
- Gracefully skip daemon scenarios when upstream rsync cannot bind
- Remove erroneous CAP assertion from daemon config test (#5367)
- Align daemon module listing protocol with upstream behavior (#5366)
- Remove stale SEC-1.j TODO comments from completed task (#5365)
- Use socketpair instead of pipes for RSYNC_CONNECT_PROG child stdin (#5363)
- Detect inetd/connect-program stdin socket in standalone daemon (#5359)
- Build tls/getgroups helpers for upstream testsuite and remove last known failures (#5358)
- Run daemon protocol over stdio for remote-shell and connect-program modes (#5357)
- Add `build_capability_string_suffix` and remove ssh-basic from known failures (#5356)
- Embed capability string in compact flag string for server mode (#5352)
- Prevent deadlock in sync bridge multi-chunk wire parity test (#5351)
- Add `.nojekyll` to prevent Liquid template errors in GitHub Pages (#5349)
- Upstream testsuite hardlinks test compatibility (#5346)
- Resolve relative `OC_RSYNC_BIN` path in upstream testsuite runner (#5345)
- Remove chmod-temp-dir from upstream testsuite known failures (#5344)
- Export `setfacl_nodef` in upstream testsuite harness for ACL tests (#5343)
- Apply metadata before rename to match upstream `finish_transfer` semantics (#5338)
- Parse secluded-args and capability string from compact server flag string (#5336)
- Inherit `P_LOCAL` directives from global `rsyncd.conf` section into module context (#5334)
- Update clap error message assertion for clap 4.6 wording (#5331)
- Preserve atime independently of mtime in local copy metadata path (#5328)
- Unlink destination before cross-device copy in temp-dir fallback (#5327)
- Widen `open_daemon_stream` visibility for cross-module re-export (#5323)
- Use explicit builder in `to_builder_allows_modification` test (#5322)
- Align debug flag level tests with upstream clamping behavior (#5321)
- Wire `--old-args` through client config to unblock upstream 00-hello test (#5320)
- Clamp `--debug` flag levels to `MAX_OUT_LEVEL` instead of rejecting (#5319)
- Preserve original wire NDX for INC_RECURSE gap echo-back (#5318)
- Support `RSYNC_CONNECT_PROG` and double-colon syntax in daemon transport (#5317)
- Implement `-VV` JSON output and remove atimes from known failures (#5316)
- Gate `kqueue_stub` `c_int` import on non-unix only (#4429)
- Import `FileReader` trait for `IoUringFileReader::open` (#4452)
- Clippy compliance in `nvme_data_path` bench (#4454)

### Internal

- Comment cleanup for daemon crate (#5362)
- Rename `apply_chunk_parallel` to `apply_one_chunk` for clarity (RJN-2) (#4660)
- Extract `spill/tempfile.rs` (SPL-3) (#4434)
- Channel-based drain shutdown for delete emitter (ATU-4) (#4401)
- MPE `traversal.rs` audit followup (#4380)
- Replace `lock().expect()` in `delete/emitter` (#4379)
- Replace `lock().expect()` in `delete/plan_map.rs` (#4375)
- Extract `spill/error.rs` (SPL-2) (#4345)
- Replace bare `io::ErrorKind::Other` with typed errors (#4377)

- IP/CIDR host ACL allow/deny validation tests (#5502)
- `--partial` interrupt parity interop tests (#5480)
- Wire-byte parity for batched generator flush (#5463)
- Validate progress2 output format matches upstream rsync (#5392)
- `--delay-updates` sweep tests for remote transfer path (#5397)
- Interop test for no-partial mid-transfer temp file removal
- `--partial-dir` mid-transfer interrupt interop tests (#5395)
- Verify `mtime=0` partial files are not skipped by `--update` (#5389)
- Interop tests for `--partial` mid-transfer kill retention
- `--iconv=utf8,latin1` filename round-trip integration test
- `CleanupManager` integration tests for disk commit thread
- FFV-5/6/7 tests for `--files-from` vanished file handling
- `--iconv` with non-ASCII filter rules interop tests
- `--delay-updates` interrupt leaves files in partial-dir
- Comprehensive symlink-swap attack regression for SEC-1 sandbox (SEC-1.m) (#4675)
- Legitimate symlink transfers must not regress under SEC-1 sandbox (SEC-1.n) (#4678)
- Socketpair-to-pipe fallback warning fires exactly once (SSF-4) (#4684)
- Re-enable stale ignored tests and remove obsolete entries (#4431)
- Windows source to Linux destination ACL round-trip (WAS-7) (#4420)
- Env-var driven E2E spill integration test (STN-14) (#4408)
- Byte-identical regression for io_uring data path (IUD-8) (#4395)
- Isolated unit tests per `SpillPolicy` knob (STN-13) (#4393)
- Fuzz targets for `rsyncd.conf`, auth response, incremental flist (FCV-3) (#4444)
- Thread panic recovery for delete pipeline (MPE-10) (#4376)
- 100K session BGID leak stress (#4373)
- Extend filter parser fuzz edge cases (#4371)
- `NegotiationPrologueSniffer` pre-auth fuzz target (FCV-3 P0) (#4367)
- Legacy greeting + version negotiation fuzz target (#4414)
- Daemon `@RSYNCD` greeting parser fuzz target (FCV-3 P0) (#4409)
- Extend varint decode fuzz target with round-trip (FCV-5) (#4405)

- User guide for partial file interrupt behavior (#5437)
- Document `--partial` interrupt semantics (#5399)
- Add interop compatibility status document (#5361)
- Publish interop compatibility status document (#5360)
- **SSH transport**: documented the opt-in `rsync_io/ssh-socketpair-stderr`
  Cargo feature - what it does (socketpair-backed SSH stderr instead of an
  anonymous pipe), why it exists (avoid deadlock when chatty remote children
  fill the 64 KiB pipe buffer), when to enable it, and platform constraints.
  Added `docs/ssh-transport.md` and cross-linked from the Cargo features
  table in `README.md` (#2377).
- Refresh spill layout and migration status (SPL-12) (#4394).
- Cross-platform CI hazard preflight audit (#4427).
- BR-6 beta-readiness sign-off check-in (#4692)
- Close WPG-1 as deferred to post-beta Windows hardware capture (#4688)
- Close PIP-4: interop suite exercises parallel-receive-delta path via PIP-5 default flip (#4689) [SUPERSEDED: PIP-7 (#4730) proved the dispatch scaffolding was a side-effect-only no-op; PIP-8 tore out the dead receiver-side wiring, and the proper integration is tracked by PIP-9]
- Close FFB-3/FFB-4/PIP-2 as satisfied by FFB-1 design + PIP-3+5 wire-up (#4677)
- Close RJN-4 as N/A after RJN-3 was rename-only (#4686)
- Defer RJN-3 (fanout) and RJN-4 (bench) as N/A after RJN-2 rename (#4676)
- Close ABW-3 as N/A pending per-file `Mutex` refactor (#4685)
- Defer ABW-2/3/4 pending BR-3j.f bench evidence (ABW-1 audit closure) (#4673)
- `apply_batch_parallel` verify-vs-write overlap audit (ABW-1) (#4670)
- Pre-frame IUS-4 SEND_ZC opt-in vs default-on decision (#4687)
- IORING_OP_SEND_ZC kernel compatibility matrix (IUS-2) (#4664)
- `--zero-copy` SEND_ZC build-time dependency note (IUS-1) (#4661)
- `flush_workers` barrier API design for `ParallelDeltaApplier` (FFB-1) (#4659)
- Token loop vs `ParallelDeltaApplier` migration surface audit (PIP-1) (#4657)
- `apply_chunk_parallel` call sites and per-chunk dispatch benefit audit (RJN-1) (#4656)
- SSH stderr socketpair-to-pipe fallback site audit (SSF-1) (#4658)
- Document `ssh-socketpair-stderr` feature and fallback warnings (SSF-3) (#4669)
- README warning for SSH+rsync double-compression (SSC-2) (#4655)
- Evaluate `ssh_config` parsers for SSC-3 double-compression detection (#4674)
- Formalize SEC-1.h `mknodat` deferral and document re-open triggers (#4694)
- Plan re-fold of SEC-1 `*at` helper modules post SEC-1.j ship (#4695)
- Runnable Windows IOCP vs MSYS2 profiling methodology (WPG-1) (#4442)
- SPL-8 still blocked until SPL-3/4 merge (#4439)
- Workspace dependency consolidation opportunities (#4425)
- Workspace rustdoc coverage audit (#4424)
- CI workflow hazards and quick wins (#4419)
- Catalogue ignored tests with re-enable recommendations (#4418)
- mmap-vs-SQPOLL decision framework (SMR-2) (#4417)
- SPL-10 enforce-limits audit (#4413)
- Record recent series completions in agents notes (#4411)
- FCV-3 protocol-parsing fuzz coverage gaps (#4407)
- Windows ACL behavior for `--acls` (WAS-8) (#4406)
- mmap-vs-SQPOLL status table and SHIPPED marker (SMR-5) (#4402)
- WAS-6 Windows hardlink ACL inheritance (#4399)
- Module-level rustdoc on spill submodules (SPL-11) (#4392)
- Add `///` on `pub mod` declarations, round 1 (#4437)
- SMR-4 regression strategy for SQPOLL-on-large-deltas test (#4433)
- Add `///` on remaining `pub mod` declarations, round 2 (#4449)
- Rolling SIMD checksum-sync regression hypothesis (CSP-1) (#4450)
- PRC-3a DACL-POSIX overlap analysis (#4453)

- Add iconv feature to CI test matrix (#5386)
- Install `libxxhash-dev` and guard grep pipeline in upstream testsuite (#5350)
- Add upstream rsync testsuite workflow with UPASS detection (#5342)
- Standardize cache keys and add missing `CARGO_TERM_COLOR` (#5341)
- Align ci-skip interop job names with `ci.yml` check names (#5340)
- Fix ci-skip path filters to avoid overlap with `ci.yml` (#5339)
- Add `--no-tests=warn` to async-wire-parity workflow (#5337)
- Add nextest `--profile ci`, `--locked`, and missing timeouts (#5335)
- Pin all GitHub Actions to SHA hashes (#5333)
- Standardize cache keys on `Cargo.lock` (#5332)
- Fix daemon bench workflows using wrong package name (#5330)
- Fix xargs flag conflict and proc/status race in daemon concurrency CI (#5329)
- Remove job-level `if` conditions that broke push-triggered CI runs (#5326)
- Reduce runner contention by limiting non-required jobs to schedule (#5324)
- Matrix benchmark-release and harden `parallel_determinism` (#4443)
- Apply top quick wins from workflow audit (#4432)
- Weekly fuzz coverage report workflow (FCV-9) (#4403)
- mmap vs read_fixed+SQPOLL basis-read characterization bench (SMR-1) (#4387)
- Production io_uring path vs stdlib baseline bench (IUD-9) (#4398)

- Triage environment-dependent upstream testsuite known failures (#5355)
- Triage environment-dependent upstream testsuite known failures as root (#5354)
- Format crtime test builder chain inline (#5325)
- Add SAFETY comments to the remaining 21 unsafe blocks (#4440)
- Consolidate cross-crate deps into `[workspace.dependencies]` (#4436)
- Gate Unix-only test modules and deny broken rustdoc links (#4430)

## Older releases

Releases before 0.6.3 are described on [GitHub Releases](https://github.com/oferchen/rsync/releases).

[Unreleased]: https://github.com/oferchen/rsync/compare/v0.6.4...HEAD
[0.6.4]: https://github.com/oferchen/rsync/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/oferchen/rsync/compare/v0.6.2...v0.6.3
