# Changelog

All notable changes to oc-rsync are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project adheres
to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

oc-rsync speaks rsync protocols 28 through 33. Its reference version is upstream
rsync 3.5.2. Release tags are mirrored on GitHub at
<https://github.com/oferchen/rsync/releases>.

## [Unreleased]

This cycle moves the reference implementation to upstream rsync 3.5.2, by way of
3.5.0 and 3.5.1. It adopts the 3.5.0-3.5.2 option and directive surface, works
through the path-confinement and daemon CVE families (including CVE-2026-119741),
adds protocol 33, `--nice`, `--delay-symlinks`, and gates every pull request on
upstream's 3.5.2 test suite. One entry per change; see the linked PRs for detail.

### Upstream 3.5.2 Alignment

- **Data loss:** A local copy with `-R` (or `--files-from`) and a delete option reads the filter files of the directories above each source at the destination, as rsync 3.5.2 does (generator.c:417-420, :1965-1966, :2885-2886). It ignored them and deleted files that a rule there protects, exit 0. With a leading `./` the destination's own filter file counts too. A directory that is a symlink counts when the copy follows it, with `--keep-dirlinks` or `--no-implied-dirs`. When the same run replaces such a filter file, `--delete`, `--delete-before` and `--delete-delay` still use the new file, not the old one (#9746)
- A local copy with a delete option copies all files when a filter file at the destination cannot be opened. It stops deleting, names the file and exits 23. Before, it could leave out the whole directory that holds the filter file (#9759)
- A daemon starts when a module has `uid = 0` and the daemon may not take on that user. A client that selects the module gets `@ERROR: setuid failed`, exit 5, and the other modules are served, as with rsync 3.5.2 (clientserver.c:1127-1133). The daemon exited 10 and served nothing; the advice to grant `CAP_CHOWN` is now a line in the log file (#9749)
- **Option checks of rsync 3.5.3:** A size without a digit (`--block-size=`, `--min-size=`, `--max-size=`, `--bwlimit=`, `--max-alloc=`) is refused with exit 1; it was read as 0, so an empty `--bwlimit=` lifted the limit and an empty `--max-size=` left out every file. A `--stop-at` field above the largest `int` is refused; it became another date, or ended a debug build with a panic. `--bwlimit` stops at 2 TiB/s and the refusal names that maximum. A `--sockopts` or `socket options` value that is not an integer, or that the option does not take, is reported and the option left out. `--files-from` with a source and no destination lists the named entries; without any argument it prints the usage and exits 1. Sizes with units keep three digits after rounding (`10.0K`, not `10.00K`), also in `--out-format` and the daemon's `log format`. Part of #9777.
- On Windows, `--list-only` and the notices about skipped files print names with `/`, as rsync does and as `-v` and `-i` already did. With `-v`, `--delete` and `--progress` a name that is not ASCII keeps its escapes: `caf\#303\#251`, not `caf/#303/#251`
- `-N` / `--crtimes` is refused where creation times cannot be set (Linux, BSD), by the client, a remote-shell server and a daemon, with the text and exit code of rsync 3.5.2 (options.c:1108-1125). It was accepted, did nothing there, and exited 0. `--no-crtimes` is still accepted, and macOS and Windows still preserve creation times. A macOS or Windows client that uses `-N` with a server on Linux now gets the refusal, as from rsync 3.5.2. `--version` on Windows now lists `crtimes` (#9592)
- **Bug fix (data loss):** A push to a daemon that speaks protocol 28 or 29 goes to the directory it names when no option with a short letter is given, as with rsync 3.5.2 (options.c:2971-2972). It wrote to the root of the module and overwrote files there, exit 0. A pull failed with exit 12 (#9753)
- **Bug fix:** `--compress-level` above 9 or below 1 is brought into the range of zlib when the two sides use zlib, as in rsync 3.5.2 (token.c:55-104). Above 9 the sender, also a daemon, aborted and copied nothing; `-1` and lower values sent the data uncompressed (#9754)
- **Security (CVE-2026-119741):** After four consecutive offsets whose weak-checksum candidates all fail the strong check, the sender and the local copy skip a block's length less one byte as literal data, as rsync 3.5.2's `hash_search()` does, so repeated collisions no longer force a strong checksum at every byte; duplicate-chain exhaustion in `hash_search` is fixed too (#8383)
- **Enhancements:** Added `--nice=<SPEC>` / `--no-nice` (CPU nice via `rustix` and Linux I/O priority), `--delay-symlinks` / `--no-delay-symlinks` (deferring symlink creation until after file transfers, protocol >= 29), and 3.5.2 human-readable (`48.8Mi`, `782,448B`, `113,295B/s`) and `--stats` / `--max-delete` thousands-separator formatting (#8383)
- **Bug fix:** A push, pull or `--read-batch` with `-r --ignore-existing` no longer leaves out a source directory without a message, exit 0, when something else has its name in the destination. As in rsync 3.5.2 (generator.c:1821-1841), only that name is skipped: new files below it are copied through a symlink that stays inside the destination, and are reported, exit 23, below a file, a FIFO or a symlink that leaves it. `--no-inc-recursive` already did so, but with `-H` it also left out the other names of a file, and it reported blocked files that `--max-size` or `--min-size` leaves out. The size options and the reference directories are now looked at before a destination that cannot be read is reported, with or without incremental recursion, as in rsync 3.5.2 (generator.c:2159-2264). With `-H`, each name that is not delivered gets a line (#9768, #9577)
- **Bug fix:** A push or pull with `-K` goes on after a symlink that belongs behind a destination symlink which leaves the destination, as rsync 3.5.2 does: one error line, exit 23. It stopped with exit 11, so later files were not copied and `--delete` left extra files. Part of #9625.
- **Bug fixes:** Fixed interrupted `--append` / `--inplace` trailing buffer duplication, `EMLINK` hard-link fallback recovery, password files with an empty first line, Unix-socket stdin daemon activation, `--files-from` daemon subdirectory confinement, `--max-alloc` delete-queue overflow and quiet-daemon `MSG_DELETED` suppression, terminal control-character escaping, and daemon `--delete -i` upload itemization (#8383)

### Security

- An rsync daemon module can switch off a global `incoming chmod`, `outgoing chmod` or `refuse options` with an empty value, as in rsync 3.5.2 (loadparm.c:347-348). The global value was used, so `incoming chmod =` below a global `a+rwx` still gave a private file mode 777. An empty `auth digest` in a module now also replaces the global one. An empty global value of these four parameters or of `secrets file` above a module is no longer replaced by a later global value (#9748)
- **CVE-2026-155834, CVE-2026-155835:** Three gaps in a daemon's `auth users` rules with `@group` are closed, as in rsync 3.5.3. A login name spelled differently from the system account is refused when an `@group` rule is reached; it could step around a `name:deny` or `name:ro` rule where the user database ignores case. Groups are looked up by the login name, not through the uid, so an account that shares its uid gets its own groups. A login whose groups cannot be read is refused; it was treated as a member of no group, which skipped `@group:deny`.
- A daemon module with `use pam = yes` (new in rsync 3.5.3) is refused, with the reason in the log, because oc-rsync has no PAM support. The setting was ignored and the module served without the check.
- A push or pull with `--delete-before`, or with `--delete-after --ignore-existing`, no longer deletes files behind a destination symlink that has the name of a source directory; with `--insecure-links` that reached files outside the destination. A symlink, a regular file or a FIFO at that name is now passed over without a message, as in rsync 3.5.2, so the run no longer exits 23 and later directories are swept. `--read-batch` with `--delete-before` now deletes before it creates the first directory, like a push or pull. A directory below the symlink is spared as well by `--delete-before`, `--delete-after` and `--no-inc-recursive`; `--delete`, `--delete-during` and `--delete-delay` with incremental recursion still sweep it. `-K` still sweeps through the symlink. Without `--insecure-links`, an extra directory tree deeper than 1,024 levels is now kept, with one error line and exit 23, the exit code of rsync 3.5.2; before, it was deleted, exit 0. (#9730, #9452)
- A push or pull with `-K --fake-super` no longer writes a symlink's stand-in file through a destination symlink that leaves the destination. A file there was overwritten, exit 0. The entry is refused and the run exits 23, as with rsync 3.5.2 (syscall.c:1007-1053). A local copy of a device no longer follows a directory that is swapped for such a symlink during the run (#9704)

**CVE index.** Of the 33 rsync 3.5.0 CVEs, 30 are fixed, 1 is partially fixed and 2 do not apply. Status and evidence per CVE are in [SECURITY.md](./SECURITY.md); this table lists the merged PRs.

| CVE | Status | PRs |
|---|---|---|
| CVE-2026-53784 | Fixed | #7304 |
| CVE-2026-53785 | Fixed | #7393, #7415, #7565 |
| CVE-2026-53786 | Fixed | #8223, #8227 |
| CVE-2026-53788 | Fixed | #7346, #7682 |
| CVE-2026-53789 | Fixed | #7446 |
| CVE-2026-53790 | Fixed | #7430, #7445, #7465 |
| CVE-2026-53791 | Fixed | #7303, #7648, #8077 |
| CVE-2026-53792 | Fixed | #7646 |
| CVE-2026-53793 | Fixed | #7585, #8010 |
| CVE-2026-53794 | Fixed | #7285, #7693, #8011 |
| CVE-2026-53795 | Fixed | #7393, #7398, #7404, #7415, #7419, #7421-#7426, #7439, #7441-#7443, #7459, #7463 |
| CVE-2026-53796 | Partially fixed | #8071, #8201, #8207, #8228, #8233, #8712, #8758, #8768 |
| CVE-2026-53797 | Fixed | #8120 |
| CVE-2026-53798 | Fixed | #8108 |
| CVE-2026-53799 | Fixed | #8167, #8201 |
| CVE-2026-53800 | Fixed | #7564 |
| CVE-2026-53802 | Fixed | #7421-#7426 |
| CVE-2026-53803 | Fixed | #7439, #7441, #7443, #8108 |
| CVE-2026-70452 | Fixed | #7314 |
| CVE-2026-70453 | Fixed | #7293, #7878 |
| CVE-2026-70456 | Fixed | #8186 |
| CVE-2026-70458 | Fixed | #8173 |
| CVE-2026-70459 | Fixed | #7625 |
| CVE-2026-70462 | Fixed | #7347 |
| CVE-2026-70463 | Fixed | #7345 |
| CVE-2026-70464 | Fixed | #7688, #7754, #8002 |

The other seven have no PR to list: CVE-2026-53801, 70455, 70457 and 70460 are fixed, with their upstream testsuite cells passing; CVE-2026-53783 and 70454 do not apply; CVE-2026-70461 is fixed, with its testsuite cell unable to run against oc-rsync (its only oracle is an AddressSanitizer report) and Rust cells pinning the escaping instead.

**Path confinement (CVE-2026-53795 family)**
- Confine destination writes and source reads against symlink races through one shared per-component resolver (#7393, #7349)
- Never follow a symlinked alt-dest basis entry, and stat it through the ownership walk instead of opening it (#7419, #7418, #7421, #7463)
- Resolve absolute operator rename endpoints, `--log-file`, `--temp-dir` and `--backup-dir` through the ownership walk (#7398, #7404, #7493, #7494, #7496)
- Decide each `--relative` implied parent on its own, and create implied parents through the confined wrapper (#7415, #7565)
- Route every operator-named auxiliary file through the ownership walk: daemon config, motd, secrets, `lock file`, `--password-file`, `--log-file`, `--files-from`, `--early-input`, `--*clude-from`, merge files and batch files (#7422, #7439, #7424, #7441, #7442, #7426, #7425, #7443)
- Open a daemon module root plainly and confine only the peer-supplied tail (#7304)
- Honour `--confine-root` on the server and apply the daemon filter to the destination argument (#7388, #7417)
- Confine `--delay-updates` staging, the `--partial-dir` reuse probe and the partial-basis cleanup unlink (#7659, #7483, #7704)
- Confine the backup ladder at every tier, including the `--inplace` backup copy (#7535, #7538, #7808, #7812)
- Anchor the `--remove-source-files` unlink to a confined parent dirfd (CVE-2026-53800, #7564)
- Bound a peer-named merge file by `--confine-root` (#7598)
- Confine receiver FIFO and device-node creation to the destination dirfd (#7872)
- Create a socket beneath the confined parent directory on every route, as rsync 3.5.2 does. A socket replaced a file outside the destination, exit 0, when a destination directory was swapped for a symlink during a local copy or a pull, or with `-K` and a symlink that leaves the destination; with `--fake-super` the file was emptied. Without `openat2`, a push or pull also created FIFOs and devices behind such a symlink (#9635)
- On macOS, a file, symlink or FIFO at the name of a nested socket stays when the socket is skipped (`skipping socket (creation unsupported here)`), as with rsync 3.5.2 (generator.c:2512-2562). It was removed first and then nothing took its place, exit 0. A directory is still removed, as rsync 3.5.2 does. Linux creates such sockets and is not affected
- On a Linux kernel without `openat2` (before 5.6, or refused by a system-call filter) a push or pull no longer follows a symlink out of the destination, neither one that replaced a directory during the run nor, with `-K`, one that was there before. It deleted, replaced or created entries outside the destination, with exit code 0; `-K --delete` was enough for that. Such a name is now refused with `Too many levels of symbolic links` and exit code 23, as in rsync 3.5.2 (syscall.c:3032-3106 `ds_descend()`) (#9493)
- Confine a peer-supplied alternate-basis name to its basedir (#7651)
- Refuse `--files-from` entries on a local sender that resolve outside `--confine-root`, walking each one from the files-from base (#8012)
- Apply the destination root's attributes through its own descriptor, and enter a daemon destination beneath the module root as upstream's `secure_relative_dirfd()` does (#8010)
- Refuse a staging directory the module filter excludes, confine the filter-file open, and honour the admin symlink opt-out at the sender root (#7495, #7512, #7517)
- Stop confining a client's own destination on a daemon pull (#7503)
- Anchor ownership and timestamp writes against parent symlink swaps (#6808)
- Hold the confined parent across leaf pins, pin the destination root as `.` under its trusted descriptor, and list and grant xattrs through the pinned descriptor (CVE-2026-53796, #8207)
- Open sender source files confined and `O_NOFOLLOW`, with a device guard (#7092); the macOS `clonefile` fast path inherits the confined open (#7653)
- Honour `--insecure-links` inside the walk, at the destination sandbox and at the DOTDIR follow (#7459, #7695, #7734)
- Let the walk run under Landlock and seccomp, falling back to confined wrappers (#7541, #7545, #7548), and anchor nested receiver operations with the portable confined walk off Linux (#7727)
- Anchor the pipelined commit rename for destination subdirectories (#6823)
- Never follow a leaf symlink on the `--partial-dir` basis and staging opens (#8072)
- Every non-daemon receiver walks its destination, refuses an untrusted destination symlink with exit 3 and upstream's diagnostic, and keeps the walked directory pinned for data writes. Metadata calls after a swap are still path-based, so CVE-2026-53796 stays partially fixed (#8071, #8201)
- Anchor the receiver's directory, link and special probes, basis and destination opens, backup, listing and partial-dir cleanup, and destination stats through the held destination parent, with one held parent shared by the sandbox and metadata apply (CVE-2026-53796, #8228)
- Open sender file content beneath the held source root, and refuse a replaced root with `ELOOP` (CVE-2026-53797, #8120)
- A local copy of a directory named without a slash (`c` instead of `./c` or a full path) no longer follows a subdirectory that is replaced by a symlink during the run. Before, files from outside the source were copied, exit 0. With `--delete`, an empty source directory named this way that may be read but not searched (mode 400 or 600) is now an error (exit 23) and the old files are kept, as in rsync 3.5.2 (#9610, #9607)

**Daemon**
- **Data loss:** A daemon obeys the options of every word the client sends, the last one winning (options.c:1526). It read the letters of the first word only, so options from `-M` were ignored with exit code 0: a push with `-M-n --delete` overwrote and deleted files, and `-M-u`, `-M-p` and `-M--no-times` did nothing. The rsync of macOS (openrsync) sends each letter in a word of its own, so its `-a` copied nothing. `--no-force` and `--no-inplace` are obeyed too, and a last `--bwlimit=0` or `--no-bwlimit` lifts an earlier limit of the client. A dry run asked of the daemon alone (`-M-n` without `-n`) is refused at the first file that would have to be sent, with the exit code of rsync 3.5.2, and an unknown letter in any word is refused with exit code 4
- **Hang:** A dry run (`-n`) with the stock rsync of macOS (openrsync) on the sending side no longer hangs, neither as a push to an oc-rsync server nor as a pull. openrsync answers a row only once it has read the next one or the end mark, and the receiver waited for each answer first. The rows now go out ahead of the answers, up to 4 KiB, and the end mark follows the last row at once, as in rsync 3.5.2 (generator.c:2917-2919). A dry run no longer costs one round trip per file either
- **Security:** A daemon refuses a hidden directory as `--copy-dest`, `--link-dest` or `--compare-dest` by the directory it would open (main.c:1261-1288). It checked only the text of the option, so with `exclude = /secret` a client could name `/secret`, or `secret` in a push into a subdirectory with `exclude = /sub/secret`, and copy hidden files to a visible name. A directory below a hidden one is refused too, also when a rule includes it: with `filter = + /a/b - /a`, include `/a` as well. Where this differs from rsync 3.5.2 is listed in `docs/differences-from-rsync-3.5.2.md`. A visible `sub/secret` is no longer refused because of a rule for `/secret`. `/open` is no longer refused with `filter = + /open/*** - *`. The client is told `Your options have been rejected by the server.`, also for an absolute `--partial-dir` (#9606)
- A QUIC daemon sends a stateless Retry once 100 handshakes are in flight, so a spoofed handshake flood cannot make it hold state; the `quic retry = auto|always|never` directive selects the policy (#8229)
- A QUIC daemon bounds the connection attempts it holds before accepting them to `max connections` (128 when unlimited), 64 KiB each, instead of quinn's 65536 attempts and 100 MiB (#8229)
- A QUIC daemon refuses to start when `quic key file` does not match `quic cert file`, and a Windows daemon refuses QUIC directives instead of ignoring them (#8229)
- A `fake super = yes` module caps `-XX` at `-X`, so a client cannot plant its own `rsync.%stat` (#8231)
- `proxy protocol hosts` gates who may send a PROXY header, on TCP and inetd sessions, and fails closed when unset (CVE-2026-53791, #7648, #7852, #8077)
- Resolve the real peer address on the inetd and remote-shell entry points instead of `127.0.0.1` (#7303)
- `hosts deny` no longer fails open when a hostname does not resolve (CVE-2026-70452, #7314)
- A daemon run over a remote shell reads a leading-zero peer address such as `REMOTE_HOST=010.1.2.3` the way the C library does, so on Linux `hosts deny = 8.1.2.3` refuses it as rsync 3.5.2 does; it was read as `0.0.0.0` and admitted. A peer string that cannot be read as an address now matches every `hosts deny` address rule and no `hosts allow` one (#8400)
- Refuse shell metacharacters in `pre-xfer exec` / `post-xfer exec` hook variables (CVE-2026-53790, #7465)
- Validate and quote the `RSYNC_CONNECT_PROG` `%H` substitution (#7430)
- Close two injections in the generated batch replay script (#7445)
- Honour the leading-comma form in `auth users` and `gid` (CVE-2026-70463, #7345)
- A peer can no longer override module settings with an `@RSYNCD: OPTION` line; one sent before the module name is answered as an unknown module, as upstream does (#7754, #8002)
- Fork one process per connection so chroot and per-module state cannot leak between sessions (#7719, #7718, #7711)
- Serve each QUIC session in its own forked child behind a sandboxed QUIC front process, so a `use chroot` / `uid` module reached over QUIC no longer chroots or drops privileges for the whole daemon; the async daemon refuses to start as root for the same reason (#8027, #8028)
- Enforce `max connections` on every entry point and across forked sessions (#7440, #7917)
- Close three `refuse options` bypasses, and refuse `--remove-source-files` under `refuse options = delete` (#7262, #7448, #7427)
- A daemon refuses `--remove-source-files` and `--remove-sent-files` on a read-only module, with rsync 3.5.2's `cannot be used with a read-only module` error, before any file is listed; until now a client could delete the files it pulled from a `read only` module. `refuse options = delete` now refuses the `--remove-sent-files` spelling as well (#8705)
- A daemon reads `refuse options` and `auth users` the way rsync 3.5.2 does. `refuse options` rules were lowercased when the config was read, so `refuse options = H` refused `-h` instead of `-H` and left `--hard-links` allowed (the same for `-O`, `-L`, `-D`, `-K`); rules are now kept as written, split on spaces only, and applied in order with no de-duplication, so a later `!rule` or repeat takes effect. An `auth users` entry is cut at its first `:` and its option letter is read without regard to case, so `alice:Deny` and `alice:RO` now deny and restrict where they used to grant the default access; names that differ only in case are separate rules, and a list holding only separators matches no one instead of failing the config load. **Behaviour change:** a comma in `refuse options` is no longer a separator (`refuse options = delete, compress` refuses `--compress` and a rule spelled `delete,`), exactly as in 3.5.2 - separate rules with spaces
- Pin the module root before the privilege drop, and the Landlock root after `chroot` (#7605, #7567)
- With `-K`, a receiving server's Landlock sandbox no longer allows writes to the directories behind symlinks that leave the destination, only reading, which `--delete` needs. Only `--insecure-links` needs to write there; the path checks already refused such writes without it, as rsync 3.5.2 does (#9637)
- One operator opt-out governs both Landlock and seccomp; seccomp admits `mknodat` (#7546, #7547)
- A malformed client can no longer stop the accept loop (#7579, #7590)
- Confine an absolute alternate-basis destination to the module root (#7725, #7724)
- Refuse control bytes in a name-converter request (CVE-2026-53788, #7346), and report a refused token instead of swallowing it (#7682)
- Apply the module `exclude` to the destination and alt-basis arguments, and clamp an alt-dest basis into the module (#7450, #7455, #7467)
- Match module `exclude` and `filter` rules on raw name bytes, so a non-UTF-8 pushed name no longer bypasses them (#8035)
- Gate the secrets-file mode check on `strict modes` (#7468)
- Treat a backslash in a requested path as a filename byte, and keep wildmatch escapes in the glob expander (#7409, #7788)
- Bound the client argument vector and stop logging it verbatim (#7633)
- Escape newlines and non-UTF-8 bytes in daemon option values (#7884, #7882, #7889)
- Reject a pre-existing munged-symlink directory in the module root (#7080), and resolve munged symlinks before the chroot path rewrite (#7518)
- Warn when a Windows privilege drop is a no-op (#7165)
- Symlink munging follows rsync 3.5.2's safety checks: a client given `--munge-links` refuses to run while `/rsyncd-munged` is a directory (`Symlink munging is unsafe when a /rsyncd-munged directory exists.`, exit 4); a `munge symlinks` module checks `/rsyncd-munged` - the jail's entry when chrooted, the host's otherwise - instead of a `rsyncd-munged` directory inside the module (#7080); and a rootless daemon whose chroot probe fails takes its `munge symlinks` and `numeric ids` defaults from the probed `use chroot`, so it munges symlinks as an unchrooted module must (#8747)
- Bound the handshake with upstream's absolute deadline, and end a silent transfer at the reconciled `io_timeout` (#7688, #7689)
- Resolve a module `temp dir` inside the module, as upstream does (#8078)
- Refuse the option combinations that upstream's `refuse options` patterns cover (#8074)
- Read a name-converter answer strictly, so an empty or non-numeric answer is an unknown name rather than id 0, and open `--motd-file` and the `pid file` the way upstream does (CVE-2026-53798, CVE-2026-53803, #8108)
- Mirror upstream's auth challenge randomness, rsh peer address, PTR forward-confirmation and auth-user rules (#8190)
- A client's per-directory merge rule can no longer make the daemon read a file its module filter hides, on a push or a pull; the gate matches the module-relative path as upstream does (CVE-2026-53786, #8223)
- Filter options a client forwards to a daemon with `-M` (`--filter`, `--exclude`, `--include`, `--exclude-from`, `--include-from`, `-F`) are now applied like upstream instead of being silently dropped: argv rules rank ahead of the client filter list, so a push with `--delete -M--exclude=x` no longer deletes `x`. Every file they name is sanitized to the module, opened only beneath its root and treated as absent when the module hides it, and a hidden `-from` file rejects the options with upstream's message (#8227).

**Peer-supplied input**
- Bound the equal-weak-checksum chain in the matcher (CVE-2026-70453, #7293, #7878)
- Bound peer-supplied xattr bytes, filter-rule records and the CONNECT host (#7297, #7377)
- Bound compressed-token literal length and reject zero run counts and index overflow (#6842, #6827, #6848)
- Reject a `sum_head` strong-sum length wider than the negotiated digest (#7084)
- Abort on malformed multiplex control payloads (#7096)
- Reject stray negative or overflowing NDX values (#7365, #7630)
- Sanitize and re-filter INC_RECURSE sub-list entries on the receiver (#7224)
- Parse `--max-alloc` on the wire as well as locally; `0` resolves to the bounded maximum, as in rsync 3.5.1 (CVE-2026-53794, #7285, #7693, #8011)
- Mask peer `io_error` to the defined bits (#7291)
- Reject a non-directory encoding of the `.` transfer root (CVE-2026-70459, #7625)
- Sanitize received symlink targets when munging is off (#7333)
- Clamp every `--files-from` line through `sanitize_path` (#7460)
- Stop a sender widening the receiver's `--delete` scope through an implied parent (CVE-2026-53789, #7446)
- Bound merge-file nesting by depth (#7432)
- Refuse an `ITEM_TRANSFER` request for a non-regular file (#7744)
- Refuse a hard-link group number that points before the current file-list segment, as upstream `match_gnums()` does (#8039)
- Refuse a peer's unrequested INC_RECURSE under `--delete-before`, `--delete-after`, `--delay-updates` or `-m`, as upstream does (#7975)
- Refuse over-long proxy CONNECT requests and headers (#7650)
- Escape control characters in log-file output and before terminal writes (#7296, #7357, #7933)
- Redact peer rule text in filter diagnostics (#7384, #7662)
- Drop to the `--copy-as` user permanently (#7073)
- Reject a `MSG_ERROR_EXIT` payload of 1-3 or 5+ bytes and a `MSG_NOOP` frame with a payload (#8057, #8056)
- Cap a sender `sum_head` block length at `MAX_BLOCK_SIZE` (#8046)
- Confine the receiver's symlink and special-file backups (#8137), and the daemon `--files-from` list open to the module (#8103)
- Read daemon client arguments and pre-authentication lines into upstream's fixed buffers (CVE-2026-70456, #8186)
- Bound received file lists by `--max-alloc`, exiting 22 as upstream `my_alloc()` does (#8171)
- Refuse a negative hard-link reference and bound the live xattr count (CVE-2026-70458, #8173)
- Step the zstd token decoder through a fixed output buffer (#8172)
- Refuse a compressed-token index above `MAX_TOKEN_INDEX`, and a run that would pass it before any of its blocks is used, with rsync 3.5.2's `invalid token number in compressed stream` and exit 2 (#8921)
- Write received xattrs through a leaf pinned beneath the destination root, and on Linux ACLs too, special files included; macOS and the BSDs apply ACLs by path, as upstream does (CVE-2026-53799, #8167, #8201)
- Bump `rustls-webpki` to 0.103.16, which rejects certificate paths through the distrusted emSign intermediates (RUSTSEC-2026-0382, #8228)
- Bump `crypto-bigint`, `ctutils` and the `zstd` crates for RUSTSEC-2026-0385, 0387, 0391, 0398, 0403 and 0410; the bundled libzstd stays 1.5.7, so compressed bytes on the wire are unchanged (#8245)
- Bump `url` to 2.5.9 for RUSTSEC-2026-0592 (#8719)
- A destination swapped after the receiver entered it no longer redirects the remaining path-based reads: the `--inplace --backup` pre-image (and the stat taken from it), the `--partial-dir`, `--fuzzy` and backup basis opens, the `--fuzzy` directory scan, the local copy's delta-basis reads and, on Linux, the default-ACL read open beneath the pinned destination; without `/proc/self/fd` the default ACL is read through a descriptor opened beneath the pin, and an unreadable default ACL prints rsync 3.5.2's `falling back on umask` warning (CVE-2026-53796, #8712)
- A relative `--partial-dir` is resolved through the secure walk, as rsync 3.5.2's `secure_relative_open()` does: a partial dir that is a symlink to an absolute path or above the destination is no basis, a refused basis open falls back to a whole-file transfer instead of exiting 11, and the partial-dir entry is removed only when it was the basis (CVE-2026-53796, #8758)
- A `--read-batch` replay opens each basis once, beneath the destination sandbox, and reads it through that descriptor; it no longer checks the basis by path and then reopens it by path, so a parent directory swapped in between cannot redirect the read outside the destination (CVE-2026-53796, #8768)
- A pull with `--copy-dest` or `--link-dest` no longer creates a file through a dangling destination symlink, including for a `-H` follower whose earlier group members were skipped: the receiver lstats the destination as rsync 3.5.2 does (generator.c:1782, flist.c:514-526) and replaces the symlink with a regular file inside the destination. Since v0.6.4 or earlier, a pull wrote the file at the link's target; push and daemon receivers did the same with the Landlock layer off.
- An alternate-basis copy (`--copy-dest`, or `--link-dest` when the attributes differ) is written to a temp file beneath the destination and renamed into place through the destination directory, as rsync 3.5.2's `copy_altdest_file()` does, so a parent swapped for a symlink cannot redirect it; `--inplace` unlinks the old name and creates the new one with `O_EXCL|O_NOFOLLOW`. The `--link-dest` hard link resolves both ends as 3.5.2 does for the role: a non-daemon receiver follows a parent symlink owned by root or itself and refuses any other, a daemon anchors the new name beneath the module, and the opt-out links by path. The delta transfer's temp file is created beneath the destination with the strict resolver; an operator `--temp-dir` keeps the ownership walk. When the destination stat fails with an error other than ENOENT, the alternate directories are now tried before `recv_generator: failed to stat` is printed, as rsync 3.5.2 does (#9080)
- A relative `--partial-dir` that climbs out of the destination with a `..` component (`--partial-dir=../out`) no longer touches a file outside the destination. Before, a local copy, remote-shell pull or daemon pull used an unrelated `../out/f` as the basis, then removed it or moved the new file over it, and exited 23 with the destination file missing. As rsync 3.5.2 does, the partial file under such a dir is never the basis (receiver.c:1083-1087, syscall.c:3377-3381), it is removed after the commit only when it was the basis (receiver.c:1307), and a move into it (`--delay-updates` staging, the partial kept at an abort) creates the dir, then fails with `Invalid argument` and unlinks the temp file (syscall.c:2090-2091, rsync.c:916-926); `--insecure-links` keeps the move. A sender cannot bypass this either: when it names the partial file as the basis, the receiver opens a relative partial entry with the same confined walk, `--insecure-links` or not, and receives the file with no basis when that open is refused (receiver.c:1083-1123). A partial entry that was not the basis, such as a symlink or a FIFO under an in-tree partial dir, now stays in place. A push to a daemon module with `use chroot = yes` or `insecure links = yes` no longer overwrites or removes a partial file that `..` or a symlink reaches but the receiver may not open: the daemon refuses with `refusing unconfined partial basis for f` and exit 2, as rsync 3.5.2 does at protocol 30 and later (syscall.c:117-131, :3356, receiver.c:1110-1122). A partial file that exists but cannot be read is now reported with `failed to open ..., continuing` on a push and a pull, and a daemon refuses it the same way (generator.c:2213-2216, :2355-2368). A block match that arrives with no basis no longer ends the run when the output file could not be created: the receiver discards the file's data, reports the `mkstemp` error and exits 23 (receiver.c:604-624, :1249-1255) (#9106)
- With an absolute `--temp-dir` outside the destination, the rename into the destination (network receiver, `--read-batch` replay and local copy), the time stamp on a partial kept after an abort, and the directory a network receiver sets a completed file's owner, times and mode in are resolved through the ownership walk. A temp-dir symlink owned by another user is refused with ELOOP, as rsync 3.5.2 does (rsync.c:616-634, syscall.c:2126-2141), so it can no longer move or re-time a file it points at; one owned by root or the receiving user is followed, where a push or pull used to leave mode 600 and the current time and exit 23. The rename also confines its destination side: a destination directory replaced during the transfer by a symlink that leaves the destination no longer receives the file. A pull or local copy could write it there and exit 0, and with `--remove-source-files` then delete the source, leaving the only copy outside the destination (a local copy did so in v0.6.4); an interrupted run left the partial there (#9108, #9091)

### Added

- Local `-vvv` role traces and the oc-only `PIPELINE` debug word (#8364)
- On Windows, wildcard source operands (`*`, `?`, `[...]`) are expanded as a POSIX shell would, since `cmd.exe` and PowerShell do not glob (#8206)
- Protocol 33 from rsync 3.5.1: `MSG_BLOCK_STATS` and the `--stats` line `Number of 4 KiB logical blocks touched`; newer peers clamp to 33, 3.5.0 and older negotiate down (#8003, #8014)
- `--confine-root`, `--insecure-links` / `--no-insecure-links` and `--drop-D` / `--no-drop-D` from rsync 3.5.0 (#7396, #7299)
- Daemon directives `auth digest` (#7350), `insecure links` (#7484) and `proxy protocol hosts` (see Security)
- The daemon accepts `--log-file-format`, as upstream does (#8047)
- A pulling client advertises incremental recursion by default, as upstream does, except under `--delete-before` or `--delete-after`; `OC_RSYNC_PULL_INC_RECURSE=0` opts out (#8038, #8062, #8091, #8217)
- `quic address = <ip> [<ip> ...]` binds the QUIC listener on literal IPv4/IPv6 addresses independent of the TCP `address`, for example `127.0.0.1 ::1` for loopback only; unset, QUIC stays dual-stack on the TCP addresses (#8229)
- QUIC transport behind the `quic` feature, on by default (#8229): `quic://` and `--quic`, daemon listener, mutual TLS, `--quic-cipher`, BBR/Cubic congestion control and `--bwlimit` pacing. `--quic-ca` is required and is the only trust anchor: no trust on first use and no system trust store, and a client without it refuses with exit 5 (#7103, #7104, #7108, #7109, #7113, #7135, #7136, #7141, #7143, #7151, #7859, #7866, #7898, #7903, #7906, #8195)
- Embedded `ssh_config` reader: `Match`, `Include`, `ProxyCommand` / `ProxyJump`, host-key and authentication families, token expansion, and OpenSSH precedence (#7829, #7849, #7863, #7865, #7880, #7896, #7909, #7913, #7915, #7922)
- `--out-format` on SSH and daemon transfers (#6917, #6918, #6919, #6921, #6923)
- Itemize xattr and ACL differences on remote transfers (#6913, #7012)
- `--read-batch=-` reads the batch from stdin (#7081)
- `--fake-super` stores ACLs instead of dropping them, and is accepted in a server argv and via `-M` (#6860, #7497, #7520, #7524)
- `--chmod` accepts permission copies such as `u=g` (#7295)
- `--info=stats3` heap statistics (#7550)
- `--debug=flist` and `--debug=deltasum` reach the real trace sites (#7775, #7782)
- `--help` is grouped by subject, with a section for oc-rsync extensions (#7110)
- `--version` names the `quic`, `sd-notify`, `vmsplice` and `send_zc` build features (#7616), and reports `ACL-at` and the `none` list entries in upstream 3.5.1's text and JSON layout (#8201)
- oc-only `--debug` words `SECCOMP` and `LANDLOCK`, plus a `sandbox` alias, for the daemon and `--server` sandbox decisions; a failed `getgroups` is also traced at `--debug=seccomp` (#8203, #8206)
- Daemon auto-probes chroot capability and splits `/./` module paths (#6862)
- Abbreviated xattr lists resolve against the basis file (#7091, #7122)
- Apply symlink modes on macOS (#7021)
- Raise the soft file-descriptor limit at startup (#7324, #7323)
- Warn on a missing or non-directory `--compare-dest` / `--copy-dest` / `--link-dest` (#7453, #7454)
- Tuning environment variables `OC_RSYNC_DISK_COMMIT_CHANNEL_CAP`, `OC_RSYNC_PIPELINE_WINDOW` and `OC_RSYNC_PARALLEL_STAT_THRESHOLD` (#7032, #7053)
- Internationalized host names are converted to IDNA A-labels, as rsync 3.5.1 does, behind the default-on `idn` feature (#8104, #8118, #8124)
- A server or daemon receiver negotiates incremental recursion, so a push into oc-rsync uses it (#8169)
- Per-directory deletion during an incremental-recursion walk (#8090)
- Zero-copy socket writes (io_uring `SEND_ZC`) are built by default but stay off unless the local node asks: `--zero-copy` on a client, `oc-rsync --daemon --zero-copy`, or `OC_RSYNC_ZERO_COPY`. The setting is never forwarded to the peer (#8183)
- On Windows, `-X` sends NTFS alternate data streams as xattrs on network transfers too, and a local copy without `-X` warns once that streams were dropped. The warning is oc-only; upstream has no ADS concept (#8214)
- Opt-in consecutive-match block matching between two oc-rsync peers that both set `OC_CONSECUTIVE_MATCH=1`; off by default and inert against upstream (#7065, #7077)
- The daemon honours the `open noatime` module directive (#6850)
- Pulls can use the parallel delta scan, which their clients never forward: the daemon module parameter `parallel delta scan = yes` turns it on for a module, and `OC_RSYNC_PARALLEL_DELTA_SCAN=1` for a remote-shell server (#8289)
- `--version` lists every compiled cargo feature on its `Build features` line, including `zlib-ng`, which the default compression backend links (#8396)
- The sender can build its incremental-recursion file list on demand, one directory at a time as upstream's `send_extra_file_list()` does, instead of walking the whole tree first; staged behind `OC_RSYNC_LAZY_FLIST` and off by default (#7949)
- Groundwork for a native Windows daemon: each accepted connection is served in its own `oc-rsync --daemon-session` process that inherits only its own socket and re-reads the configuration, as upstream's per-connection fork does; `--daemon` itself is still refused on Windows (#8341)
- On Windows, a daemon session's `use chroot` anchors it below the module path as rsync 3.5.1 under Cygwin does, as a path prefix rather than a jail; a missing target fails as not-found and a non-directory as not-a-directory (#8349)
- `scripts/perf_gate.py`: same-run A/B of oc-rsync against rsync 3.5.2 (and an optional third side) per cell and transport, recording wall, CPU, peak RSS, `--stats` wire bytes and `strace -c` syscall counts as TSV, with a 1/100-scale `--self-test` (#8702)

### Changed

- `-vvv` and `-vvvv` no longer turn on the oc-only Landlock and seccomp trace lines, which rsync 3.5.2 does not print; `--debug=landlock`, `--debug=seccomp` or `--debug=sandbox` still show them (#8709)
- Renamed `--parallel-delta-scan` to `--parallel-delta` (with `--no-parallel-delta` to opt out) and enabled it by default (#8382)
- Split CI into dedicated PR (`ci.yml`), master-push (`ci-master.yml`), and nightly (`ci-nightly.yml`) workflows with shared composite setup actions, and aligned `README.md` badges (#8376, #8377, #8378, #8379)
- Converted remaining `//` doc comments on `pub` items to `///` rustdoc across workspace crates and removed ASCII divider banners (#8380)
- Embedded `ssh://` ssh_config parity is now gated on a corpus (bastions with `ProxyJump` and `Match`, `Include` directories, token expansion, algorithm lists, `Tag`, canonicalization) diffed against OpenSSH 10.0p1 `ssh -G`, and the user-visible behaviour changes are listed in `docs/ssh-config-embedded.md` (#8329)
- A recursive local `--write-batch` records incremental recursion, as 3.5.1 does (header `81 ff`), and writes its file list in the incremental layout: the top level, then one sub-list per directory, placed among the file data by 3.5.1's 1000-entry lookahead. rsync 3.5.1 replays these batches, and `--delete-before`, `--delete-after`, `--delay-updates`, `-m`, `--qsort` and `--no-inc-recursive` still record a flat list (#8261)
- The upstream reference is rsync 3.5.2, reached through 3.5.0 and 3.5.1 (#7305, #7321, #7331, #7607, #7994, #8383); `--version` reports it, and the docs, benchmarks, interop matrix and rustdoc cite it (#8384, #8386)
- The cross-implementation oracle tests (block-size grammar, empty size values, daemon auth username, hosts-allow sentinels, daemon log host rendering, daemon filter-file whitespace, filter-file open failures, local progress order, and the three upstream read-batch cells) run against an rsync 3.5.1 binary instead of 3.5.0 (#8314)
- The path-confinement, rrsync and filter-provenance design notes and the legacy-oracle build script cite rsync 3.5.1, including its `--files-from` ownership walk, `/dev/fd` pins and rrsync root-relative paths (#8314)
- The remaining design notes, comparison docs and code comments that cited rsync 3.5.0 as the source of truth now cite 3.5.1 (protocol 33, `MSG_BLOCK_STATS`), and the `refuse options` drift test reads 3.5.1's `options.c` (#8314)
- A peer that advertises a newer protocol than oc-rsync's is negotiated down to 33 instead of refused, and a peer outside 28-40 is refused with exit 2 after `@RSYNCD: OK`, as upstream does (#7916, #8209)
- Every pull request is gated on upstream's 3.5.2 test suite, on Linux and macOS, over a pipe and a TCP daemon, as root and non-root (#7387, #7339, #7405, #7408, #7392, #7391, #7996, #8019, #8383)
- The cross-implementation oracle tests fail in CI when their upstream binary is missing instead of skipping, and the interop job runs every oracle cell (#8320)
- All six Windows validation suites run on every master push (#8385)
- Daemon `%` expansion matches upstream's `expand_vars()`: only `%NAME%` references expand, and the oc-only tokens are removed. Replace `%MODULE%`/`%m` with `%RSYNC_MODULE_NAME%`, `%ADDR%`/`%a` with `%RSYNC_HOST_ADDR%`, `%DIFFHOST%`/`%h` with `%RSYNC_HOST_NAME%`, `%P` with `%RSYNC_MODULE_PATH%` and `%u` with `%RSYNC_USER_NAME%`; `%p` has no hook-template equivalent (use `$RSYNC_PID` in the hook's shell), and `%%` is no longer an escape (#8080)
- rsync 3.5.0 and 3.5.1 join the interop matrix as gating peers, with an upstream-baseline oracle in the harness (#7290, #7337, #8033)
- Release benchmarks compare against rsync 3.5.2, 3.5.1 and 3.4.4 on Linux and macOS, and report peak RSS for every mode (#7595, #8106, #8386)
- The remote shell's stderr is inherited, as upstream `piped_child()` leaves it (`pipe.c:48-97`): ssh's messages reach the terminal byte for byte, as soon as they are written and once, instead of being captured and re-printed by oc-rsync (#8224)
- `daemon-seccomp` is reachable from the `oc-rsync` binary; it stays opt-in (#7589)
- `--safe-links` is evaluated on the receiver only, as upstream does (#7763, #7777)
- Module filter rules follow upstream parsing: `merge`, `dir-merge`, `!`, `-C`, short prefixes and provenance; they are parsed before the chroot and privilege drop, a filter file is read through the ownership walk and stored verbatim, a repeated directive replaces the previous one, and malformed rules are refused with upstream's exit code and `<rule from FILE line N>` provenance (#7729, #7732, #7736, #7737, #7738, #7740, #7741, #7742, #7743, #7747, #7750, #7757, #7795, #7804, #7807, #7813, #7826, #7833, #7850, #7862)
- The SSH remote shell may prompt for a key passphrase; `-oBatchMode=yes` is no longer injected (#7145, #7167)
- Oc-specific tuning flags are no longer forwarded to the remote server (#7029)
- `--bwlimit` follows upstream's model, throttles the sender's socket writes and quantizes to whole KiB (#6897, #7129, #7146)
- `--compress-level=0` defers to the negotiated codec, as upstream does (#7140)
- Building from source needs Rust 1.89.0 (#7919)
- `--inplace` with `--partial-dir` is always rejected, as upstream does (#7117)
- `--append` implies `--inplace`, and `--write-devices` implies `--inplace` on every path (#7243, #7260)
- `--old-args` is a counter so level 2 works (#7090)
- Batch replay pins compression to zlib (#7168)
- `--quiet` suppresses info output regardless of `-v` (#7277)
- Diagnostics are routed by log code rather than always to stdout (#7242, #7042)
- The INC_RECURSE receiver is selected at runtime from the negotiated flags, and the sender sizes its lookahead window (#7965, #7968, #7539)
- Follow rsync 3.5.1 option and startup rules: `--contimeout` needs a daemon connection and bounds a daemon-over-`--rsh` handshake, which now also accepts `rsync://` operands; the daemon enters inetd mode only for an `AF_INET`/`AF_INET6` stream on stdin (#8011)
- The client no longer sends `@RSYNCD: OPTION` lines, and `--dparam` without `--daemon` is refused with upstream's message (#8002)
- The spawned SSH child's stdin and stdout are `AF_UNIX` socketpairs, as upstream creates them, with a fallback to pipes; the embedded SSH bridge no longer copies each chunk (#8183)
- The compression choice is forwarded the way rsync 3.5.1 does (#8114)
- Option parsing follows popt: unknown long options in a server argv or via `-M` are refused, unknown client options are reported in popt's format, a leading `--` ends option parsing, and `--tmp-dir`, `--no-b` and `--no-fake-super` are rejected (#8126, #8133, #8130, #8154, #8113)
- Dash-led host names and protocol-gated options are refused before the transfer starts, and the server names the unsupported protocol (#8148, #8119, #8125)
- Daemon startup and configuration follow upstream: a command line with a daemon option is re-parsed, `--sockopts` is honoured, a listening daemon reads its own settings as the startup load does, `--module` keys use upstream parameter names, empty `lock file` and `syslog tag` values are stored, and daemon-mode option errors print like upstream (#8083, #8084, #8086, #8140, #8141, #8158)
- A server sends all `--info` and `--debug` output to the client as `MSG_INFO`; the client forwards only `--info=`, and a daemon caps each flag at the module's `max verbosity` (#8198)
- Follow upstream for `--fsync` (regular files only), delete order (a directory is emptied before removal), `SIGPIPE` (ignored, so a broken pipe is a write error) and remote-to-remote transfers (refused) (#8197)
- Daemon logging follows upstream: timestrings, per-file `%b`, `%c` and `%C`, deletions, module-relative file names, server diagnostics, the contents of a directory cleared to make room, a peer `MSG_INFO`, a syslog fallback when the log file cannot be opened, and the reverse-DNS name in its original case, and width, alignment and human-readable modifiers in `log format` (#7892, #8135, #8136, #8138, #8147, #8160, #8159, #8165, #8123, #8155)
- Embedded `ssh://` transfers read ssh_config keywords as OpenSSH 10.0p1 does: a keyword OpenSSH does not know is refused once the whole file has been read, with every bad line reported; `IgnoreUnknown` is honoured; a keyword with no value is refused; and every keyword OpenSSH accepts still loads, including the ones the embedded transport does not act on (#8329)
- Embedded `ssh://` transfers honour ssh_config `Ciphers`, `MACs`, `KexAlgorithms`, `HostKeyAlgorithms` and `RekeyLimit` as OpenSSH 10.0p1 reads them: lists are validated when read, `+`, `-` and `^` compose against the transport defaults, names the transport cannot negotiate are left out, and a list with nothing negotiable fails the connection (#8329)
- Embedded `ssh://` transfers read ssh_config `Tag` and evaluate `Match tagged` as OpenSSH 10.0p1 does, and `Match !final` now requests the final pass like `Match final`; `CanonicalizeHostname`, `CanonicalDomains`, `CanonicalizeMaxDots`, `CanonicalizeFallbackLocal` and `CanonicalizePermittedCNAMEs` are validated, the host is canonicalized by suffix and the configuration re-read for `Match canonical` blocks, and a final-pass `HostName` no longer replaces the host (#8329)
- Embedded `ssh://` transfers check the value of every ssh_config keyword the transport does not act on, as OpenSSH 10.0p1's `readconf.c` does, and refuse the file with OpenSSH's own message when it is bad. This covers forwarding specs, multistate options, key-type lists, the log, environment and timeout options, the GSSAPI and PKCS#11 keywords, and extra arguments. The keywords the transport acts on get the same checks: empty values, `Port` (service names such as `Port ssh` now resolve), `IdentitiesOnly`, `IdentityAgent` and the 100-file key limit. Time values use 10.0p1's whole-second `convtime`, so `ConnectTimeout 1.5` is now refused (#8329)
- Embedded `ssh://` transfers close the remaining ssh_config gaps with OpenSSH 10.0p1: `Match host` and `Match user` lists split on commas only; numeric hosts such as `127.1` are rewritten as `resolve_addr` rewrites them; host-key types already in `known_hosts` are offered first; an algorithm list that cannot be composed warns and falls back as OpenSSH does instead of failing; `CanonicalizePermittedCNAMEs` CNAMEs are followed and an unresolvable bare host is refused; time-based re-keying happens only when `RekeyLimit` names an interval; and the unresolvable-host refusal carries the `ssh:` prefix (#8329)
- `docs/differences-from-rsync-3.5.2.md` lists in one place where oc-rsync differs from rsync 3.5.2 on purpose: behaviour it keeps, upstream fixes adopted early, its extensions, and platform differences; the README links it (#8434)
- QUIC uses the rustls `aws-lc-rs` crypto provider instead of `ring`, which rustls 0.23.48 deprecates. A `quic` build now needs a C compiler. A client offers the hybrid post-quantum key exchange `X25519MLKEM768` first and still connects to, and accepts, builds that used `ring`

### Performance
- A message no longer looks up its own source file on disk to print the path in its trailer. A daemon that logs every file made up to nine `readlink` calls for each log row; it now makes none, as rsync 3.5.2. The printed text is the same
- An up-to-date file or directory no longer has its xattr list applied again on every `-X` resync, as in rsync 3.5.2 (generator.c:2288 and :1932, rsync.c:715), so its ctime stays put; xattrs that differ are still applied. An all-up-to-date `-aX` push of 10,000 files makes 16 `fsetxattr` calls instead of 10,016 (3.5.2: 9), and its median wall time drops from 0.206 s to 0.133 s (3.5.2: 0.164 s)
- An incremental-recursion receiver no longer waits for the sender to echo each finished directory's `NDX_DONE` before it continues: the echo is absorbed by whichever later read meets it, as rsync 3.5.2's `recv_files` does (receiver.c:858-864). The bytes on the wire are unchanged; a push of 10,000 up-to-date files in 100 directories over a remote shell with 2 ms of added one-way latency drops from 0.69 s to 0.14 s.
- A network receiver no longer spins while its disk-commit thread is the slower stage: the full queue parks the receiver until half of it has drained, instead of waking it for every freed slot. Receiver user CPU on 100,000 small files drops from 5.07 s to 2.27 s on a daemon pull and from 4.99 s to 1.77 s on a daemon push, with wall time unchanged and large-file transfers within noise (#8896).

- A local copy with `-z` compresses each literal byte once, like rsync 3.5.2: one token stream per run writes the `--write-batch` tokens, and `--stats`, `--bwlimit` and the per-file compressed count read its output length, where up to three separate compressor streams ran before. `--bwlimit` is now charged the token bytes (io.c:977-980 `sleep_for_bwlimit(n)`). The unreachable `adaptive_compress` local-copy option is removed (#8868)
- **`--sparse` write coalescing:** sparse writes no longer go out one per 1,024-byte window. Holes follow rsync 3.5.2's rule (`fileio.c:130-189`) on the local copy and the network receiver alike: a chunk's leading and trailing zero runs at any length, interior runs from 1,024 bytes. The data between holes is written in one go, and the network receiver keeps it in its 256 KiB write buffer: a hole-free 64 MiB file takes 512 writes on a local copy (was 65,536) and 264 on a pull (was 582; rsync 3.5.2: 2,048), and a hole costs one `lseek` instead of two on a local copy. The run scan is shared in `fast_io::zero_detect::sparse_spans`. (#8714)
- A receiver stats a new hard-link name once and its group's leader not at all: the same pull 1.74 s to 1.60 s, `newfstatat` calls 300,791 to 200,791 (#8412)
- Hard links into a nested directory reuse the held parent directory and name the leader beneath the pinned destination root: `openat2` calls on the same pull 55,148 to 5,146, and 1.82 s to 1.76 s (#8411)
- A receiver links a new hard-link name with one stat and the link, without first checking the group's leader and the parent directory again: a pull of 50,000 hard-link groups without incremental recursion 2.09 s to 1.82 s (#8411)
- Local `--checksum` compares source and destination through the parallel checksum service: same-size pairs of a directory are hashed in one rayon batch, and files of 8 MiB or more as 4 MiB block vectors in parallel; decisions and output are unchanged against rsync 3.5.1 (#8249)
- A `--checksum` sender hashes the regular files of each file list and INC_RECURSE sub-list in one parallel batch through the same service; each sum is the exact negotiated whole-file digest, and the file-list bytes are unchanged against rsync 3.5.1 (#8312)
- A sender keeps owner names in its id list instead of on every file entry, looking a name up only when it goes on the wire, as rsync 3.5.1 does (uidlist.c add_uid/add_gid): sender peak RSS on a 1M-file pull drops from 350 MB to 145 MB (3.5.1: 71 MB) with the file-list bytes unchanged (#8359)
- A non-incremental receiver decides its file list 8192 entries at a time as the request window drains, as upstream's generator decides each entry while the receiver works, instead of building every candidate before the first request: receiver peak RSS on a 1M-file pull drops from 461 MB to 127 MB (3.5.1: 71 MB) with the wire bytes unchanged (#8355)
- Probe OpenSSL MD4 once per process, as upstream does, instead of on every hasher; on OpenSSL 3 builds without the legacy provider this drops a failing `EVP_DigestInit_ex` per block (#8231)
- The receiver no longer stats each destination before committing it under `--perms` (so every `-a` transfer): only `dest_mode()` reads that stat, and upstream runs `dest_mode()` only without `--perms`. This drops one lookup per file, a failing one for every new file (#8299)
- Batch network sender writes to match upstream's cadence (#7009)
- Stop waiting for the `SEND_ZC` notification, and write small batches positionally instead of through io_uring (#7593, #7600, #7610)
- Batch QUIC UDP I/O (#8069)
- Park the SPSC pipeline and block the daemon accept loop instead of spinning (#7033, #7035)
- Carry file metadata per file instead of cloning the file list, and own the in-flight window (#7216, #7229)
- Share one dirname allocation per directory and one empty dirname (#7756, #7973)
- Share the destination-parent dirfd across metadata appliers (#7877)
- Cache the CoW probe per directory and the effective identity per process (#7071, #7072)
- Drop per-file io_uring setup for hard links and disk batches (#7038, #7069)
- Truncate to zero for `--inplace --sparse` whole-file writes (#7099)
- O(1) xattr wire-cache lookup (#6826)
- Count file types and sizes as the list arrives (#7977)
- `--inplace --backup` uses the pre-image as the delta basis (#7752)
- Release finished INC_RECURSE segments on pulls (#8063)
- Batch sender whole-file source reads through io_uring (#8065)
- Hold the per-file parent dirfd on the receiver and sender (#8067)
- SHA-256 and SHA-512 use the ARMv8 hardware path on macOS aarch64 again (#8064)
- Skip the sender seek between adjacent matched blocks and batch receiver signature buffers: daemon push 282K to 158K syscalls and 0.536 s to 0.472 s, pull 361K to 208K and 0.491 s to 0.419 s (#8210)
- Reuse the sender delta buffers across files and read block sums without a per-block allocation: daemon push of 50 x 8 MiB files 152K to 6K client allocations, 2,000 x 16 KiB files 160K to 82K (#8246)
- On Linux, oc-rsync opts out of transparent huge pages at startup. On a host with THP set to `always`, the kernel backed jemalloc extents with 2 MiB pages, adding about 40 MiB to peak memory and making it swing from run to run: a 100k-file pull now peaks at about 24 MiB instead of 61-66 MiB, and a 1 GiB delta pull at 30 MiB (client) and 93 MiB (server) instead of 67-71 MiB and 133-141 MiB, with CPU unchanged (#8342)

### Fixed
- **Files not copied:** a local copy into an existing directory of another user, writable through its group or other bits only, copies the contents again. When the chmod of the directory was refused, everything below it was left out and `--delete` removed nothing there, exit 23. The refusal is now one line (`failed to modify permissions on ...`, or `failed to set permissions on ...` with `-p`), the contents are copied and the run exits 23, as in rsync 3.5.2 (generator.c:1941-1949). v0.6.4 copied the contents (#9745)
- A push or pull without `-p` into an existing directory of another user whose owner bits lack `rwx` reports the refused chmod and exits 23, as rsync 3.5.2 does. It copied the contents, printed nothing and exited 0 (#9745)
- On Windows, a local copy to a new file no longer fails when an absolute source path contains `..`, for example `C:\s\q\..\b\k`. It ended with `list extended attributes ... (os error 123)`, also without `-X`.
- **Data loss:** On Windows, a `--files-from` line or a `-R` operand of a local copy can no longer lead out of the source directory. A line such as `C:\x`, `\x` or `\\server\share\x` copied the outside file with exit 0, and `a\..\..\x` could delete it. Such a name now counts as missing: exit 23, and nothing is read, created or removed for it. A `..` in a `-R` operand ends the run with exit 1 (#9148). rsync 3.5.2 cleans each line as well (flist.c:2822) (#9568). With a source directory written `./src` or `x/./src`, the listed files now land where rsync 3.5.2 puts them, on Windows only (part of #9488)
- **Data loss:** On Windows, a push or pull keeps a name that ends in a dot or a space apart from the same name without it, as rsync does there under Cygwin (path.cc:467-501) (#9467, #9468, #9469, #9470, #9471, #9472, #9482). Windows drops those characters from an ordinary path, so oc-rsync took `victim.` for `victim`, mostly with exit 0: `--inplace` wrote into the wrong file, `--delete` and `--remove-source-files` removed it, `--backup-dir=o.` and `--partial-dir=o.` used the directory `o`, and a file named `...` could remove an empty destination directory. oc-rsync now opens these paths in the `\\?\` form, which Windows takes as it stands; messages, logs and the names sent to a peer keep the text the user wrote. **Changed results:** a transferred file named `NUL` or `CON` becomes a file of that name, and an operand such as `d.` or `s.` names that directory, not `d` or `s`. Explorer and most programs cannot open such names; `del "\\?\C:\dir\victim."` removes one. **Not covered yet:** a local copy still confuses these names. Linux and macOS are unchanged
- On Windows, a push with `-R` and a full path such as `C:\src\f` prints the name with `/` (`C:/src/f`), like every other name and as it is sent. `-v` and `-i` printed `\`
- **Security:** On Windows, a daemon module's rules now judge a client's `--copy-dest`, `--link-dest` or `--compare-dest` by the directory that is opened. `x\..\secret` and `C:secret` opened `secret`, but a rule for `/secret` did not match them. The command line still refuses to run a daemon on Windows; only programs that use the library could reach this
- **Data loss:** a daemon sends a client that uses `-s` at protocol 28 or 29 only the paths it names, as rsync 3.5.2 does. It also sent the whole module, exit 0, and with `--remove-source-files` the module was empty afterwards. `RSYNC_REQUEST` of a hook held the paths twice (#9732)
- **Wrong data:** A local copy with `--append` below protocol 30 (`--protocol=29`) checks the data that is already at the destination, as `--append-verify` does and as rsync 3.5.2 does (compat.c:665-667). When it differed from the source, the file ended up as a mix of old and new data, exit 0 (#9756)
- **Data loss:** A local copy with `--backup-dir` keeps the old file when its backup directory is removed during the run. The directory is now looked at for every backup, as in rsync 3.5.3 (backup.c `copy_valid_path()`), and made again, on a push and pull too. When no backup can be made, the old file stays: exit 11 for a file that would be replaced, exit 23 for one that would be deleted. The file was deleted or overwritten without a backup, exit 0. No release has this error (#9786)
- **Data loss:** With `--backup-dir` and a suffix that is not empty, a name that is both a directory and a suffixed backup is refused, as in rsync 3.5.3 (backup.c `backup_suffix_collision()`): one line, `backup path "bak/a.d" is both a directory and a suffixed backup name`, nothing removed, exit 11 for a file that would be replaced and exit 23 for a deletion, a symlink or `--delay-updates`. The older backup was removed, exit 0 (#9787)
- **Data loss:** A local copy with `--inplace --backup` checks the close of the finished backup, where some filesystems report a failed write. On an error the old file stays, with `close failed on "f~": ...` and exit 23, as in rsync 3.5.3 (util1.c `copy_file_from_fd()`). The error was ignored and the old file overwritten, exit 0. Part of #9789
- **Data loss:** An interrupted copy keeps the partial file with `-P --no-progress`, `--partial-dir=.` (or an empty value) and `--partial-dir=DIR --no-partial`, as rsync 3.5.2 does (options.c:2658-2667). It was deleted. `-P --no-partial` still shows progress. `RSYNC_PARTIAL_DIR` no longer makes a run with `--inplace`, `--append` or `--write-devices` fail, and a push with one of them no longer sends `--partial` to the server. **Changed result:** `--inplace` or `--append` with `--partial-dir=.`, with an empty `--partial-dir=` or with `--partial-dir=DIR --no-partial` is now refused with exit 1, as in rsync 3.5.2; it copied before (#9755)
- **Files not copied:** a local copy with `--relative` works below a parent directory whose owner may not read, write or search it. With such a mode at the destination (600, for example) nothing below it was copied, and `--delete` removed nothing there. With a read-only parent in the source and `--perms`, only the first of several sources arrived. Both ended with exit 23. A parent without the owner's write bit gets its mode back at the end of the run (#9752, #9761)
- **Security:** a local copy no longer changes the mode of a directory outside the destination when a destination directory without full owner permissions is replaced by a symlink during the run. The outside directory got the mode of the replaced one, so a private directory (700) could become readable by others (#9763)
- **Data loss:** A `--files-from` list that names nothing (an empty file, blank lines, only comments; on a pull a comment line is the name of a file, as in 3.5.2, flist.c:2763-2768) now transfers nothing, as in rsync 3.5.2 (flist.c:2798-2821). Before, oc-rsync took the source argument itself as the source: with `-r` a local copy, a push and an oc-rsync server on a pull copied the whole directory, `--remove-source-files` then deleted files nobody had listed, and without `-r` a `skipping directory` line was printed. The source argument must still be a directory that can be entered; if not, the run ends with `change_dir "..." failed` and exit 3. `--files-from=:list` with two local operands also copied the whole source and is now refused with exit 1 (main.c:1529-1533) (#9175)
- A push with `--files-from=-` reads the list from the client's standard input. It waited for the list on the connection and hung (#9507)
- A push with an empty list on the receiving host (`--files-from=:LIST`) no longer ends with exit 12. An oc-rsync server ended an empty list with two NUL bytes where rsync 3.5.2 writes one (io.c:464), and the second broke the next message: with an rsync 3.5.2 client at protocol 28 to 30, with an oc-rsync client at every protocol (#9130)
- A push over a remote shell with nothing to send (an empty `--files-from` list, a missing source) to a destination that does not exist or is a file no longer ends with `change_dir#3 ... failed` and exit 3. The oc-rsync server enters the parent directory, as rsync 3.5.2 does (main.c:845-872): exit 0, or 23 for the missing source, and the destination is neither created nor changed (#9179)
- **Security:** A server with `--confine-root` no longer deletes a file outside the root when the source directory of a `--files-from` pull with `--remove-source-files` is replaced by a symlink while the server enters it. The physical path is now opened without following any symlink, so the directory that is held is always the one the path names. A source directory moved away during the transfer is refused as well (`sender failed to secure-open-parent ...`, exit 23); its files were deleted where it had gone. rsync 3.5.2 reads its working directory for every name (syscall.c:449-462). No release is affected (#9555)
- **Security:** A `--files-from` pull from a server with `--confine-root` no longer gets the mode and time of a directory outside the root. A source argument that a symlink leads out of the root, with a line such as `./f`, set them on the destination, and a line through the directory above the root (`up/root/f`) sent that directory. Each is now refused like the names behind it, as in rsync 3.5.2 (syscall.c:449-462, flist.c:2501-2505), for a relative and an absolute source argument (#9590)
- When a parent directory of a `--files-from` line vanishes, can no longer be entered or is replaced by a file while the list is built, only the lines below it are left out, with a message and exit 24 or 23. With `--delete-missing-args` and without incremental recursion, a name to delete below a missing directory is still sent and deleted, as in rsync 3.5.2, and the run now reports the directory and exits 24 instead of 0. The sender left out the parent without a message and sent the line, and the receiver ended the whole transfer with exit 2 or 4. rsync 3.5.2 still ends it that way in some cases (without incremental recursion for a directory, or for a file that can still be read; for a parent replaced by a file), which is not copied. A parent with a corrupt `%stat` attribute under `--fake-super` now ends the run with the message and exit code 11 of rsync 3.5.2 (#9130)
- With `--confine-root` and an absolute source argument, a `--files-from` pull reads files and symlinks behind a symlink that stays inside the root. It listed them and then failed to open them, exit 23 (#9130)
- A `--files-from` copy whose source argument is itself a symlink to a directory copies the line `./`: a local copy, a push and a pull over a remote shell and a push to a daemon ended with exit 23 and copied nothing. In a push, and in a pull over a remote shell, the line `./f` also gives the destination the directory's mode and time (#9591)
- A file or directory of a `--files-from` list that is replaced while the sender looks at it is copied, as in rsync 3.5.2, which looks once (flist.c:403-436). It was reported as missing and not copied, exit 23. On macOS and the BSDs a local copy still reports it (#9618)
- **Data loss:** A local copy with `--files-from` and `-vvv`, `--debug=genr`, `--nice` or another option that starts a separate receiver takes its files from the list again. It took the first listed name for the source directory: it copied nothing, or copied files nobody listed and removed them with `--remove-source-files`. The sender now gets the source argument and reads the list once, as in rsync 3.5.2 (main.c:672, flist.c:2798-2803) (#9282)
- A push or pull with `--list-only` no longer looks at the destination. A push ended with exit 3 when the destination or its parent did not exist or was a file, a pull of a single file when the parent did not exist or was a file (exit 11 with `--mkpath` below a file); rsync 3.5.2 prints the listing (main.c:725-726) (#9130)
- **Security, data loss:** a local copy with `--keep-dirlinks` no longer changes anything behind a destination symlink that leaves the destination. It created symlinks, FIFOs, sockets and devices there and replaced files and directories of the same name, exit 0. With `--checksum --inplace` it overwrote a regular file there, exit 0, and with `--checksum --backup` it created the backup there. With `--relative` or `--files-from` it created parent directories there and replaced a file in their place. Such an entry is now refused with rsync 3.5.2's message and exit code 23, and the rest is copied. `--insecure-links` still follows the symlink. A parent directory's place that holds a dangling symlink is now replaced, as in rsync 3.5.2; before, the copy stopped (generator.c:1782-1783, 1873-1887) (#9613)
- `--delete-delay`: a push or pull stops choosing files to delete once a destination directory cannot be listed, like rsync 3.5.2, a local copy and the other `--delete` options. It went on and deleted files in later directories that rsync 3.5.2 keeps. The run still exits 23, and now also prints `IO error encountered -- skipping file deletion`. `--ignore-errors` still deletes them (#9669)
- **`--delete` now removes files that it kept before:** when the sender cannot read a source directory, a pull, a push or a `--read-batch` replay with incremental recursion now deletes the extra files in the directories listed before that one, as rsync 3.5.2 does (generator.c:2925-2926). oc-rsync kept them if it had already taken in the later lists, for example because a destination directory had another time than the source's. From the directory with the error on, nothing is deleted, and the exit code stays 23 (#9323)
- **Data loss:** `--remove-source-files` and `--remove-sent-files` with one source written with a trailing slash (`op/`) no longer delete files of another directory when `op` is replaced, or is a symlink that is re-pointed, during a push, a remote-shell pull or a local copy. A push to a daemon now also reads from the source directory it listed; before, it copied and removed files of the replacement. A local copy also no longer copies from, or removes in, a second source replaced while the first is copied. The sender removes relative to the directory it entered, as rsync 3.5.2 does (sender.c:404-470 `successful_send()`). **Safer than rsync 3.5.2 on purpose:** on Linux, macOS and the BSDs a source file is removed only if it is still the file that was copied, by device and inode number. If its directory was swapped, or another file was renamed over it after the copy, oc-rsync keeps it, prints `ERROR: Skipping sender remove for changed file: NAME` and exits 23, even when size and time are equal; rsync 3.5.2 compares only size and time, deletes the file and exits 0. **On a FUSE file system a swapped file of equal size and time on the same mount is still deleted, as in rsync 3.5.2:** FUSE may give one file another inode number, so where the numbers differ there, size and time decide. Other file systems with changing inode numbers (some network mounts, not measured) can keep every source file with exit 23, which v0.6.4 and rsync 3.5.2 do not. Windows is unchanged: size and time only. A symlink below the source that leaves it is still refused, and a local `--copy-links` copy now removes the link it copied. Because it no longer reports such a link as changed, a local `-aL --remove-source-files` copy onto an up-to-date destination now exits 0 (23 before, 24 in rsync 3.5.2), although it still keeps the up-to-date source files, which rsync 3.5.2 removes (#9370). With two sources `first/ op/`, oc-rsync on both ends and `op` replaced while a large file of `first/` is copied, a push to a daemon now stops with exit 11 and deletes nothing, but no longer delivers that file; before, it exited 0 after it copied and deleted files of the wrong directory. rsync 3.5.2 delivers the file and exits 23 (#9251) (#9243)
- **Security:** a push to a daemon with `--files-from` no longer follows a symlink of another user in a listed name. It sent the file behind the link, exit 0; now it refuses the name and exits 23, as rsync 3.5.2 and a remote-shell push do (syscall.c:149-154 `filesfrom_owner_walk_active()`) (#9326)
- **Security:** A local copy with `--inplace`, `--append`, `--append-verify` or `--write-devices` no longer writes through a symlink at a file's name into the file it points to, and no longer hangs on a FIFO there: like rsync 3.5.2, it removes a symlink, FIFO or socket (or moves it to the backup) and creates the file. The row is `>f+++++++++` and `--stats` counts a created file, with or without these options (#9329)
- A local copy with `--fake-super`, `--backup` and a `--backup-dir` on another filesystem keeps the backup of a FIFO, socket or device that a regular file replaces; it was dropped without a message (#9436, local copy)
- **Security, data loss:** A daemon module's `filter = : /.rules` now also counts when a client asks for a subdirectory. The file at the module's root, and in every directory from there down to the requested one, was not read: a pull of `host::m/d/` delivered the files it hides, and a push into `host::m/d/` with `--delete` removed those it protects, exit 0. A name below the root (`: /d/.rules`) starts there, and nothing above the module is read. The same rule sent by an rsync 3.5.2 client is applied by an oc-rsync daemon and remote-shell sender. The rules are read again for each source a client names. An oc-rsync client and a local copy do not read the files above the source or the destination yet (part of #9479). When a remote-shell server's own sandbox denies it such a file, a push with `--delete` now ends with exit 11 and deletes nothing (#9478)
- **Data loss:** A daemon module's `exclude` and `filter` rules now also protect files when a push with `--force`, but without `--delete`, replaces a directory by a file. The directory was removed with the hidden files in it, exit 0. It stays, exit 23, as with rsync 3.5.3 (#9783).
- **Security:** A FIFO at the name of a per-directory filter file (`: FILE`, `-F`, `-C`) no longer blocks a transfer (#9451). With `--delete`, one FIFO in a daemon module blocked every push that read it, and the daemon process stayed after the client had gone. The run now stops with `failed to open exclude file PATH: it is a FIFO` (a daemon names PATH relative to the module) and exit 11, and deletes nothing in that directory or after it. rsync 3.5.2 waits for a writer. oc-rsync 0.6.4 went on without the rules when the module's configuration named the filter file, and also waited when the client named it. A local copy also stops now; before, it ignored the FIFO, exited 0, and with `--delete` deleted files that its rules would protect. Files that the user or the module configuration names (`--exclude-from`, `. FILE`) can still be pipes. The run also stops with exit 11 at a per-directory filter file on which another process, such as a file server, holds a lease, but only where `/proc` is not mounted, as in most `use chroot = yes` modules; elsewhere it waits for the lease to end, as rsync 3.5.2 does everywhere
- A directory, a socket, a symlink to itself or an unreadable file at the name of a per-directory filter file adds no rules, as in rsync 3.5.2 (exclude.c:1703-1722, :1765). Before, a sender stopped with exit 11 at a directory, and a receiver also dropped the directory's other filter files and with `--delete` deleted files that they protect (#9458)
- A local copy copies the files of a source directory whose filter file cannot be opened, as rsync 3.5.2 does; it left out the whole directory, exit 23 (#9310). With a delete option it then stops deleting, names the filter file and exits 23, because the rules in it may protect files at the destination
- **Data loss:** A local copy with `-m` (`--prune-empty-dirs`) obeys an exclude rule that matches a directory, as rsync 3.5.2 does (flist.c:1735-1739) (#9350). Before, only a rule with a trailing slash worked: with `--exclude=secret`, or `- secret` in a `.rsync-filter` file, the copy still entered `secret`, copied its files, overwrote the ones in the destination, deleted others there with `--delete`, removed the sources with `--remove-source-files`, and exited 0. oc-rsync 0.6.4 is affected; a push and a pull are not. **Changed result:** `-m --include='*.x' --exclude='*'` now collects only the top level, because `*` excludes the directories too. Add `--include='*/'` first, as with rsync 3.5.2 and with an oc-rsync push or pull.
- **Security:** On Windows, a native oc-rsync receiver checks file names from the sender for `\` and for drive names too (#9429). Before, the file-list check knew only `/`, so it accepted `..\x`, `\x`, `C:\x` and `\\server\share\x`, also with `--trust-sender`. A sender that also listed the drive root could write a file outside the destination, exit 0. Such a name now ends the transfer with `ABORTING due to unsafe pathname from sender` and exit code 4. A `:` elsewhere in a name is stored as U+F03A, as Cygwin's rsync does, so `keep:x` arrives as a file of its own, not as a data stream of `keep`. A directory really named `C:` with files in it is refused too. A Windows sender does not turn U+F03A back into `:` yet. Unix receivers are unchanged
- **Security, data loss (Windows):** a local copy with `--keep-dirlinks` no longer writes, replaces or deletes anything behind a directory link in the destination that leaves it: a symlink that is absolute, starts at the root of the drive or rises above the destination, and every junction. With `--delete` it deleted the files there, exit 0. Such an entry is now refused with rsync 3.5.2's message and exit code 23, and the rest is copied. A relative symlink that stays below the destination is still followed, and `--insecure-links` still follows all of them. A push, a pull and a link that is changed during the run are not covered yet (syscall.c:3103-3177) (#9603)
- **Data loss:** A local copy with `-r --delete` no longer deletes the destination's file or directory when the source has a symlink, FIFO, socket or device of the same name that the options leave out, for example a symlink without `-l`. oc-rsync printed `skipping non-regular file` and deleted what the destination held under that name, with exit 0, for every delete mode, and moved it to a backup name with `-b`. As in rsync 3.5.2 (generator.c:378-381) the name now protects the entry, and such an entry no longer counts against `--max-delete`. oc-rsync 0.6.4 is affected, there also on a push or pull when the source has a FIFO (#9435)
- A daemon run over a remote shell (`host::module` with `-e`) reports a refusal made after `@RSYNCD: OK` on its own stderr, as rsync 3.5.2 does: a refused option, a failed `pre-xfer exec`, a push into a read-only module, a pull from a write-only module and source removal from a read-only module (#8849). Before, oc-rsync sent the message to the client in the stream. A pull that is refused this way now exits 12 instead of 4 or 1, and so does a push with protocol 30 or older; a push with protocol 31 or newer still exits with the daemon's code. `--no-msgs2stderr` on the daemon's command line sends the message to the client as before. The daemon's log now also holds the refusal and its `rsync error:` line. A listening daemon is unchanged.
- A push with `--delete` (any timing) to a daemon no longer fails when a filter rule passed with `-M`, such as `-M--exclude=f`, matches a file that is sent. The daemon refused the file list and copied nothing, with exit 4 (12 at protocol 29); as in rsync 3.5.2 (options.c:2730-2731) a server now trusts its client's filtering. A client that pulls still refuses a name its own rules exclude, and a module's own `exclude` still refuses the file (#9375)
- **Data corruption:** A daemon module with `charset` no longer swaps the contents of files when the client sends no `--iconv` (#9174). As in rsync 3.5.2 the daemon then drops the module's converter (clientserver.c:1279-1290). Before, it numbered the files in a different order than the client, so a push or pull stored contents under the wrong names and exited 0, with rsync 3.5.2 clients too. oc-rsync 0.6.4 is affected on a push into a module with a charset other than UTF-8. A client that does send `--iconv` is now refused with exit code 4 when the daemon cannot open the module's charset; before, that also mixed up contents. A remote-shell server does the same for the charset in `--iconv=LOCAL,REMOTE`. Files transferred that way should be copied again with `--checksum`.
- **Security:** A local copy with `--files-from` takes every listed line as a file name, as rsync 3.5.2 does (flist.c:2820-2822). Before, a line such as `h:x`, `h::m` or `rsync://h/m` was taken for a remote host: oc-rsync connected to the host that the list named, or copied nothing and exited 1 when the list had other names too (#9491)
- **Data loss:** A push with `-R` or `--files-from` and `--delete` below protocol 30 no longer deletes the other files of the parent directories a name implies, for example `a/kept` for `src/./a/b/c`. oc-rsync marked every implied parent as a directory to delete in, exit 0; rsync 3.5.2 sends the mark only from protocol 30 on, where a second bit cancels it (flist.c:735-743) (#9325)
- Regression since v0.6.4: `-aR --write-batch=FILE src/./a/b/c dst/` exited 23 with `parent directory is missing from the file list: a/b/c` after it had made the copy. A batch recorded by a local copy with `--relative` now lists the parent directories its operands imply, as rsync 3.5.2 does (flist.c:2455-2513, generator.c:1735-1758). With `--no-inc-recursive` or below protocol 30 recording exited 0, but no replay of the batch worked: `ABORTING due to invalid path from sender: a/b/c`, exit 2. An operand with a slash at the end (`src/./a/b/`) failed the same way and is now listed by its name (flist.c:2893-2907) (#9339). The `sent` and `received` totals of a local `--relative` copy now count these directories too (#9306)
- A local `--relative` copy whose operand has a symlink to a directory on its way (`src/./link/b`, or `link/././b`) gives the created directory the mode and time of the directory the link names, as rsync 3.5.2 does (flist.c:2506). Before, a private directory (700) was created with the default mode, and `link/././b` printed no `./` row (#9312)
- Two operands that hold the same directory no longer break an incremental file list. A local `--write-batch` of `one/ two/` that both hold `c/` could not be replayed at protocol 30 and above, by oc-rsync or by rsync 3.5.2: `refusing flist for cleared dir_ndx N`, exit 2. The contents of both directories now go out in one list under the first, as in rsync 3.5.2 (flist.c:2683-2697) (#9195)
- A batch recorded by a local copy of two or more operands that hold the same name can be replayed by rsync 3.5.2. Two `dir/` operands always share the name `.`. The reader clears one of the two entries, and oc-rsync no longer writes a record that names the cleared one (receiver.c:890-898). Before, rsync 3.5.2 stopped with `refusing transfer of cleared file index N` and exit 2 (#9195)
- A batch recorded by a local copy at `--protocol=28` can be replayed when a directory sorts before a file beside it (`d/b` and `new`). Each record now names its file by the order rsync 3.5.2 sorts such a list in, where a directory is compared as a plain name (flist.c:3796-3814). Before, the replay stopped with `received request to transfer non-regular file` and exit 2, in oc-rsync and in rsync 3.5.2, and wrote no files (#9191)
- **Data loss:** The replay of a batch recorded by a local copy with `--dirs --delete` (without `--recursive`) no longer deletes the files inside the subdirectories. The copy lists such a directory without its contents and leaves them alone, but the batch did not say so from protocol 30 on, and at no protocol for a directory named without a slash at the end (`-d sub`). Both oc-rsync and rsync 3.5.2 then deleted them, exit 0. The batch now marks such a directory, as in rsync 3.5.2 (flist.c:735-741), also a mount point under a single `--one-file-system`. Regression since v0.6.4. Batches recorded that way must be recorded again (#9733)
- A local `--write-batch` or `--only-write-batch` run with `--checksum` records the checksum of every regular file in the batch's file list, as rsync 3.5.2 does (flist.c:986-994): MD5, or MD4 below protocol 30. Before, the sums were zero, so a replay asked for files that were already up to date and reported `(No batched update for "NAME")` with exit 23, and rsync 3.5.2 could hang on the same batch (#9187)
- **Data loss:** Below protocol 30, an oc-rsync receiver keeps the files of directories the sender listed without their contents. With `--delete` at protocol 28 or 29 it swept every received directory: a `-R` push or `--read-batch` replay deleted the siblings under the implied parents of its operands (`a/c` for `-rR a/b`), and `-d` emptied directories it had only listed, all with exit 0. The receiver now derives the scope from `XMIT_TOP_DIR` and the entry order, as rsync 3.5.2 does (flist.c:1486-1505 `recv_file_entry()`)
- **Data loss:** `-x --delete` lists only the directories that rsync 3.5.2 lists, on a push, a pull, a daemon and a local copy (generator.c:351-361, flist.c:1719-1729). Before, a receiving oc-rsync deleted files inside directories mounted below a source argument's directory, and a local copy did not sweep a source argument's directory that was itself a mount point. Clearing a directory for a file of its name, and `--delete-missing-args`, follow the same rule (delete.c:144-152); they could empty a mounted directory too. With `-x`, a mount point at the very name of a new file is left as it is, exit 23. With `-xx` a mount point is not listed at all, so a dry run counts the directories above it as deleted, as rsync 3.5.2 does (flist.c:1719-1727). A destination symlink that is pointed at another directory during the run no longer lets the pass empty a mounted directory in the destination it entered, and a directory whose filesystem cannot be read is reported and kept (main.c:777, flist.c:1696-1699) (#9128, #9129, #9202)
- **Data loss:** A local copy that names a directory twice, once with a trailing slash and once without, such as `-r c/ c dst/`, copies both, as rsync 3.5.2 does: the contents of `c` into `dst` and `c` itself as `dst/c`. Before, it copied only the first of the two, exit 0, and with `--delete` it removed the `dst/c` of an earlier copy (flist.c:2837-2845). With `-R` both spellings give the same name, and nothing changes for `-r` (#9254)
- **Data loss:** A local copy keeps the directory at the name of a file that `--max-size` or `--min-size` leaves out, as rsync 3.5.2 does (generator.c:2159-2174). Before, `--delete` or `--force` removed the directory with its contents and wrote nothing in its place, and an empty directory was removed without any option (#9225)
- A local copy with two or more sources no longer skips a file in silence when the destination has a directory of its name. As in rsync 3.5.2 an empty directory is replaced, a non-empty one is replaced under `--delete` or `--force`, and otherwise the run reports it and exits 23 (generator.c:2189-2194). With `-R`, `--files-from`, `-L`, `-k` or `--copy-unsafe-links` the file is still skipped, exit 0 (#9201)
- **Bug fix:** A local copy with `-R --delete-missing-args` deletes a missing source that lies below another source, such as `b/x` in `b b/x`, as rsync 3.5.2 does (flist.c:2962-2966, generator.c:1786-1793). Before, it passed over it without a message, exit 0, unless `--delete` removed it with the other extra files. With `-x --delete`, a source directory below another one, such as `a/c` in `a a/c`, is now swept also when it is on another filesystem in the destination, as in rsync 3.5.2 (flist.c:3631). With `-x`, no deletion enters a filesystem mounted inside something it removes, on a local copy, a push or a pull, because `-x` asks to stay on one filesystem; the exit code can differ from rsync 3.5.2
- **Data loss:** A local copy of several sources with `--delete`, `--delete-before` or `--delete-delay` notices a source that cannot be read before it deletes anything that rsync 3.5.2 keeps (generator.c:339-347). Before, it deleted in the directories of the earlier sources first, for example with `b q/b` or `b/ q/b/` and an unreadable `q/b`, or with `-R b q/x` and a closed `q`. With `-R`, a source such as `no/./b` whose part before `/./` does not exist now counts as unreadable too, exits 23 in every missing-arguments mode and stops the deletions (flist.c:2874-2881, flist.c:2927-2938); with `--ignore-missing-args` or `--delete-missing-args` it was passed over with exit 0. An unreadable directory below a single source, or below sources that share no directory, is still noticed late with `--delete-before` and `--no-inc-recursive` (#9301). A copy such as `b q/b --delete` whose per-directory filter file in `q/b` cannot be parsed now ends with exit 1 before anything is deleted or copied, as rsync 3.5.2 does in a small tree (exclude.c:136); before, `b` was swept and its files were copied first, and they are no longer copied. The same holds when that filter file names a missing file (exclude.c:1719), but there the exit code is still 24, not 11 (#9308). With `--ignore-errors`, `b` is still swept and copied first (#9301). With `-R`, or with both `a` and `b/` among the sources, a filter file that cannot be parsed ends a copy with `--delete` before the first file is copied wherever it lies below any of the sources, not only in a directory that they share; the same holds for sources such as `a/ b/` with `-x` or a batch being written. A tree so large that rsync 3.5.2 starts to copy before it reads `q/b` was not measured. **Changed result:** with `-R`, or with `--delete-delay`, files in the directories that sort before the unreadable one are now deleted, as rsync 3.5.2 does; before, the copy kept them. For example, `-r --delete-delay a m z` with an unreadable `z/sub` now deletes the extra files in `a` and in `z`; the exit code is still 23. With `--remove-source-files` as well, such a copy keeps them, because rsync 3.5.2 hears of the error earlier there (io.c:1371-1386); a dry run still names them. The same holds with `--hard-links`, for which rsync 3.5.2 waits for 500 entries before it deletes (generator.c:2858-2864): a copy of several sources reads them ahead and deletes nothing when a directory in one of them cannot be read. In a tree of more than 500 entries it then keeps files that rsync 3.5.2 deletes, with exit code 23 on both sides (#9301) (#9411)
- **Changed result:** A local copy with `-R` refuses a source with a `..` directory in the part that becomes its name, such as `a/../b` or `src/./a/../b`, as rsync 3.5.2 does (flist.c:2909-2918): `found ".." dir in relative path: a/../b`, exit code 1, and nothing is deleted or copied, not even for the other sources. Before, oc-rsync copied such a source, or reported it as missing, and with `--delete` it still deleted in the directories of the other sources. A `..` ahead of a `/./`, as in `a/.././b`, is still accepted, and `--files-from` lines are not affected. A push and a pull do not refuse it yet (#9148)
- **Bug fix:** A local copy with `--delete` still deletes when a source argument does not exist, as rsync 3.5.2 does; the exit code stays 23 (flist.c:2951-2955). Before, it deleted nothing. A read error below another source still stops the deletions, also with `--delete-before`, `--no-inc-recursive` or `-H`; with `-H` in a tree of more than about 500 entries oc-rsync then keeps files that rsync 3.5.2 deletes (generator.c:2858-2864) (#9420)
- A local copy no longer applies a per-directory merge file's rules to the directories after it when another merge file in the same directory cannot be read. Before, the rules of the file it had read stayed in force, with or without `-x`, so files in later directories were left out of the copy (exclude.c:1703-1721). The directory that holds the unreadable merge file is still skipped (#9310)
- **Bug fix:** A local copy with `-n` no longer fails when a destination file is in the way of a source directory that holds directories. It ended with exit code 23, or with 24 and `file has vanished` when `--force` was given, although the real run succeeds; rsync 3.5.2 exits 0 (generator.c:1882-1886). Five shapes still differ from rsync 3.5.2, which exits 0 in all of them. Four still end with exit code 23, or some of them with 24 when `--force` or `-K` is given: with `--delete`, where the `opendir ... Not a directory` error remains; when a symlink or a FIFO lies directly in that source directory, where the row of the symlink or FIFO is missing too; and with `-R --no-implied-dirs`, which prints no rows. With `--existing` the exit code is 0, but two rows too many are printed (#9226).
- **Security:** rsyncd.conf: a module `filter`, `include`, `exclude`, `include from` or `exclude from` rule with a slash inside the pattern, such as `exclude = hid/f`, now applies at every depth, as in rsync 3.5.2 (exclude.c:297-306, :1041-1050). Before, oc-rsync anchored it at the module root, so `x/hid/f` was served and could be written. Only a leading `/` anchors a rule. Such rules now cover more paths than before; write `/hid/f` to name the module root's file alone (#9154)
- **Data loss:** `--read-batch` with `-n` or `--list-only` leaves the destination alone, as rsync 3.5.2 does (receiver.c:997-1002, generator.c:1675-1681). Before, the replay ignored both options: it overwrote, created, backed up and hard-linked destination files from the batch. `--list-only` also set modes, times and xattrs on files that needed no transfer, even without `-X` on the command line, because the batch header turns it on. A dry-run replay now lists the updates a real replay would make, and `--list-only` prints the listing (#9165).
- A `--read-batch` replay with `-n` or `--list-only` ends with the exit code and messages of rsync 3.5.2, also where 3.5.2 fails. When a recorded row holds xattr values, `-n` does not read them (receiver.c:913-915), so the run ends with 2 or 12 and, for example, `Invalid checksum count -5 [receiver]`; `--list-only` reports the attribute step it cannot take (receiver.c:921-923) and ends with 23. The destination stays unchanged. A non-empty directory in the way of a file now makes `-n` exit 23, as the real replay does (generator.c:2189-2194, part of #9227). A batch that ends inside a row, where 3.5.2 waits for ever, ends with 12 (#9165)
- `--read-batch` of an incomplete batch file prints `connection unexpectedly closed` and exits 12, as rsync 3.5.2 does when the header or the file list is cut (io.c:299-303). Before, it printed an internal read error and exited 1. When the file data is cut, rsync 3.5.2 waits for ever; oc-rsync ends with 12 (#9582)
- Damaged sizes in a received row are refused with the text and exit code of rsync 3.5.2: an over-long basis name (io.c:2226-2230) and an xattr value length or number out of range (xattrs.c:728-787) exit 2, not 12. A basis name of 4096 bytes is now refused, as in 3.5.2 (#9165)
- A `--read-batch` replay of a protocol 28 batch prints `>f?????????` for a transferred file, as rsync 3.5.2 does. The batch does not record what changed (rsync.c:384-385, log.c:853-857); before, oc printed `>f.........`, which says that nothing did (part of #9234)
- A `--read-batch` replay reports the deletions that `--max-delete` refused and ends with 25, as rsync 3.5.2 does (generator.c:2996-3001), with and without `-n`. Before, it printed nothing and exited 0 (#9165)
- `--list-only` looks for a relative `--temp-dir` or `--backup-dir` in the working directory, on a push in the server's, as rsync 3.5.2 does (main.c:725-726). Before, it looked in the destination, which a listing never enters, so it refused a directory that exists or accepted one that does not. Local copies, pushes, pulls, daemons and `--read-batch` were affected (#9348)
- **Data loss:** A name that a receiver cannot convert under `--iconv` no longer touches the destination. An oc-rsync receiver joined the emptied name to the destination root: with `--delete` or `--force`, one unconvertible top-level file or symlink removed everything in the destination, and an unconvertible directory did so with `--delete --ignore-errors`, on a push, a `--trust-sender` pull and a `--read-batch` replay. Without either option, a hard-linked partner of such an entry was removed or not copied under `-H`, and a `--trust-sender` pull into an empty destination removed the destination directory or put the FIFO or symlink in its place. A replay whose batch holds a row for such an entry ends with exit 2, as in 3.5.2 (receiver.c:887). Such an entry now keeps its index and is skipped by every pass, as rsync 3.5.2 does (generator.c:2892), and a daemon that sanitizes paths refuses a non-directory one with `ERROR: rejecting non-directory transfer-root entry: .` and exit 2 and takes a directory for the module root (flist.c:1086). On such a daemon `--delete --ignore-errors` therefore still empties the module, as in 3.5.2, including files written in the same run; 3.5.2 then exits 23, oc-rsync exits 0 (#9200) (#9160)
- A `--list-only` pull or push with `-R --no-implied-dirs` lists the entries in rsync 3.5.2's order. The rows were numbered after the implied parents had been left out, so a directory could be listed away from its contents: `p/d p/e p/e/f p/d/f` instead of `p/d p/d/f p/e p/e/f` (generator.c:1677) (#9160)
- **Data loss:** A symlink whose target a receiver cannot convert under `--iconv` no longer removes what the destination has under that name, and no longer stops the transfer with exit 3 or creates a symlink to `/rsyncd-munged/`. The entry is skipped and the run exits 23, as in rsync 3.5.2 (flist.c:1544-1552). The message now names the symlink as 3.5.2 does, with its directory or its daemon module (#9223)
- With `-H` below protocol 30, a file whose other hard links are not part of the transfer, or cannot be named, is copied. It was skipped without a message and with exit 0 (hlink.c:176-182) (#9209)
- A dry-run push or pull whose sources share a name no longer ends with exit 2 or 12: the receiver requested the duplicate it had cleared (#9206)
- A server receiver sends its `cannot convert filename` line to the client instead of printing it on its own stderr (flist.c:1070), and below protocol 31 it flushes its queued messages before it exits on an error (cleanup.c:257-258)
- **Data loss:** A listing never changes the destination. With incremental recursion off (`-d`, `--no-inc-recursive`, `--delete-before`, `--delete-after`, `--delay-updates`, `-m`, `--protocol=29`), an oc-rsync receiver ran its `--delete` pass during `--list-only` and during the one-operand pull, which lists into the current directory: it deleted, backed up and re-stamped destination entries on a pull client and on a remote-shell or daemon push server. Every delete mode, `--max-delete`, `--backup` and `--backup-dir` were affected. As in rsync 3.5.2 (generator.c:405-407 `do_delete_pass()`), the delete pass now returns at once under `--list-only` (#9132)
- Under `-A`, a sender keeps one copy of each distinct ACL it read for the whole run, as rsync 3.5.2 does (acls.c:452-474), instead of one copy per entry whose ACL differs from its mode.
- ACL cache lookups compare the permission objects and each entry's id and access bits, like rsync 3.5.2's `rsync_acl_equal()` (acls.c:180-202); entry names no longer split one ACL into two cache entries.
- **Data loss:** A push or pull with `-d -R` and a directory name that ends in a slash (`-dR src/./d/`) copies the entries of the directory, as rsync 3.5.2 does (flist.c:3003-3018). They were left out, exit 0, and with `--delete` the destination's copies of them were removed. A local copy that names `d` before `d/` still leaves them out (#9665)
- `-d` / `--dirs` without `-r` lists a directory with its contents only when the operand ends in a slash or is `.`, as rsync 3.5.2 does (flist.c:3003-3021); its subdirectories go out without contents (flist.c:2762). Before, the oc-rsync sender marked every listed directory a content directory, so `-d --delete` (and `--files-from` naming a directory without a slash) made an oc-rsync or rsync 3.5.2 receiver delete the contents of each subdirectory.
- A `-x` sender no longer crosses mount points, as in rsync 3.5.2 (flist.c:1716-1731, :3000-3001): a directory on another filesystem below an operand is sent without its contents, and with `-xx` it is left out with `[sender] skipping mount-point dir NAME` at `--info=mount`. Before, the network sender sent the mount point's contents. A local copy now creates a `-x` mount-point directory empty instead of dropping it (with `-m` it is still left out, flist.c:3677-3741), `-xx` no longer skips an operand that is itself a mount point, and a local `-xx -v` copy no longer prints an oc-only `skipping mount point "NAME"` line.
- A `--files-from` entry ending in a slash is read once, as rsync 3.5.2 reads it (flist.c:3017-3018). Before, the oc-rsync sender read it a second time, so every child was stat'd twice and under `-r` the whole subtree was read twice.
- `--files-from` lines are resolved like rsync 3.5.2: `sanitize_path()`, then the `/./` split, then `clean_fname()` with the trailing `.` dropped (flist.c:2822, :2874-2908). A line `d/.` or `d/sub/..` now sends `d` and its contents under `d/`. Before, `d/.` put d's contents at the top of the destination and `d/sub/..` sent nothing, and with `--delete` the receiver removed files rsync 3.5.2 keeps (#9137). A slash-ending line is no longer taken for a dot dir, so `--old-dirs` and other filter rules apply to it as in 3.5.2 (flist.c:2969-2972, #9138). A slash-ending or dot-dir line naming a symlink to a directory follows the link, as rsync 3.5.2 does (flist.c:2948); before, the oc-rsync sender sent the symlink itself. A daemon sender still does not follow such a link when another user owns it, where 3.5.2 lists the contents of a directory inside the module.
- A `--files-from` line's directory part is entered like rsync 3.5.2's `change_pathname()` before the name is looked at (flist.c:2927-2938, :661-702). A daemon sender no longer follows a module symlink out of the module in the directory part: it prints `rsync: [sender] change_dir "<dir>" (in <module>) failed: Too many levels of symbolic links (40)`, sends nothing for the line and exits 23, as 3.5.2 does. A missing or non-directory directory part is reported as `change_dir ... failed` instead of `link_stat ... failed`, and the implied `.` of a `d/././f` line carries the attributes of `d`, not of the transfer root (flist.c:2940-2942). That `.` is sent at the line that needs it: with the lines `d/./` and `./f`, the destination root keeps the mode of `d`; before, a private `d` could give a root readable by others.
- A `-R` `--files-from` line sends its implied parent directories only when the line itself is sent, as in rsync 3.5.2 (flist.c:2948-2998). Before, the oc-rsync sender sent the parents of a line that was missing, excluded by the client or under a directory the daemon module hides: `--ignore-missing-args` with `d/nofile` created `d` on the receiver where 3.5.2 sends nothing, and a daemon module with `exclude = /d` sent the hidden directory's name, mode and mtime for a line `d/f`.
- Every `--files-from` line that passes its checks is sent, as in rsync 3.5.2 (flist.c:2948-3018). Before, the oc-rsync sender dropped a line naming a directory that an earlier line had already implied, so `-rL` with `link/f` and `link` left out everything else below `link` and exited 0. A shared parent directory is sent again once another line intervened (flist.c:2477-2494), which the file count of `--stats` shows. The work per line no longer grows with the number of lines: reading a list of 20,000 files in as many directories took the sender about a minute of CPU time and now takes 0.3 seconds.
- An oc-rsync receiver under `--no-implied-dirs` sets the attributes of a directory that has its own `--files-from` line even when another line implies it, as rsync 3.5.2 does (flist.c:3628-3632). Before, the lines `d/f` and `d` left `d` with a default mode and the transfer time.
- A `--files-from` line whose directory part may not be searched fails with `change_dir ... Permission denied (13)` and the next line is sent, as in rsync 3.5.2 (flist.c:690). Before, a line `nox/./` gave the destination root the mode of `nox`, and the files of later lines could not be created.
- A `--fake-super` receiver given `-A` and `-X` keeps the ACL it stores in `user.rsync.%aacl` / `%dacl`. It wrote the ACL first and then applied the received xattr list, which removed the stash, so the ACL was lost on every new, updated and up-to-date file, and on directories with `--no-inc-recursive`. The list is now applied before the ACL, as rsync 3.5.2 does (rsync.c:716 before rsync.c:801, xattrs.c:1087) (#9094)
- A receiver now sets the mode and modification time of a file whose destination directory is reached through a directory symlink inside the destination, as rsync 3.5.2 does (#8648, #9102). Before, a push, pull or daemon transfer with `-R --no-implied-dirs`, `--files-from --no-implied-dirs` or `--copy-dest` left the file at mode 600 and the transfer time and exited 23 with `failed to set times ... Too many levels of symbolic links (40)`. The followed directory is held for the run of files in it, like 3.5.2's held-directory cache (syscall.c:3812-3883), so the attribute step does not follow a link re-pointed outside the tree after the walk, and a link that leaves the destination is still refused (syscall.c:3135)
- `--write-batch` with `--append` or `--append-verify` records what rsync 3.5.2 records: a sum head describing the destination's kept prefix and only the source tail after it (generator.c:824-830, sender.c:362-366, match.c:441-469). Before, oc-rsync wrote a count-0 head and the whole file, so a 300,000-byte source over a 100,000-byte destination gave a 300,134-byte batch where 3.5.2 writes 200,122. The `-v` and `--stats` byte counts of a local `--append` copy, with or without a batch, now count only the tail
- rsyncd.conf: an empty string value is a set value, as in rsync 3.5.2 (loadparm.c:382-385). An empty module `secrets file` now refuses every login with `no secrets file` instead of using the global file, an empty module `uid` or `gid` drops the global one (a root daemon runs the module as nobody), an empty `exclude`, `include` or `filter` clears the global rules, and an empty `log format` writes no per-file rows. An empty global value likewise replaces the built-in default and any earlier global value.
- rsyncd.conf: a relative `&include` or `&merge` path names a file under the daemon's working directory, as in rsync 3.5.2 (params.c:419), not beside the including config. A config that relied on config-relative includes must use absolute paths or start the daemon from the config's directory.
- rsyncd.conf: an `address` (or `--address`) that does not resolve no longer aborts the config load. As in rsync 3.5.2 the daemon starts and fails when the listener binds, with `getaddrinfo: bind address NAME: REASON` and exit 10 (socket.c:574-578). A badly formed boolean prints 3.5.2's `Badly formed boolean in configuration file: "VALUE".` line (loadparm.c:491).
- rsyncd.conf: `%VAR%` references in boolean, integer and enum parameters (`read only`, `list`, `use chroot`, `timeout`, `max connections`, `port`, `syslog facility`, ...) expand from the daemon's environment while the config loads, as in rsync 3.5.2 (loadparm.c:525-534). They were parsed as written before.
- rsyncd.conf: `open noatime = no` now turns off a client's `--open-noatime` for the module, as in rsync 3.5.2 (clientserver.c:1175-1177). An unset `open noatime` still keeps the client's choice.
- rsyncd.conf: a module's `log file` takes over only after the access check, authentication, the uid/gid and path checks and the daemon filter parse, as in rsync 3.5.2 (clientserver.c:960 `log_init(1)`). Access refusals and authentication failures now go to the daemon's log, and a refused or unauthenticated peer no longer opens or creates the module log. `log file` and `syslog tag` expand `%RSYNC_USER_NAME%` and `%RSYNC_MODULE_PATH%`.
- Under `-A`, a sender whose ACL read fails with an error rsync does not treat as "no ACL support" prints `rsync: [sender] get_acl: sys_acl_get_file(<name>, ACL_TYPE_ACCESS): <error> (<errno>)`, leaves the entry (and, for a directory, everything below it) out of the file list and exits 23, as rsync 3.5.2 does, instead of sending the ACL the mode implies. A `--fake-super` sender drops an entry whose stashed ACL is corrupt without a message, and keeps an empty ACL when the stash is missing or unreadable. Each ACL is read once, as the entry is built, after `--chmod` is applied.
- A sender answers an abbreviated-xattr request with the value the entry holds at that moment, like rsync 3.5.2 (xattrs.c:686-697), where oc answered from the value it read for the file list. Every entry type is re-read, the entry itself and never a symlink's target (3.5.2 reads with `lgetxattr` by path, xattrs.c:199-200), and no read permission is needed. A directory below the operand that became a symlink during the run is followed, as in 3.5.2, except with `--confine-root` (below). The operand's own directory is entered once and held until an entry of another operand is handled, as 3.5.2 stays in the directory it changed into (flist.c:660-703), so replacing it does not redirect the read; on Linux this needs `/proc`, and without it, and on other Unixes, the path is resolved at each read. A daemon serving a module no chroot guards that cannot enter an operand again, because it now leaves the module, prints `change_dir NAME failed`, leaves out that entry, copies the rest and exits 23. **Different from rsync 3.5.2 on purpose:** 3.5.2 leaves the request unread there (sender.c:579), so the run ends with exit 12 (2 on a push) and the other files are missing. **Also different on purpose:** a sender run with `--confine-root` does the same for every directory that now leads out of the root. A value that several files share is no longer lost for the later ones when the first of them vanishes or becomes unreadable during the run. A value of any size is read in full, on macOS too. A value that can no longer be read prints upstream's `get_xattr_data: lgetxattr(...) failed` and `failed to re-read xattr NAME for FILE` lines with the attribute's local name, as 3.5.2 prints `rxa->name`, is sent with length 0, and the run ends with exit 23. Under `-L` the file list also reads a symlink's own xattrs rather than its target's, as 3.5.2's `llistxattr` does (flist.c:2066).
- A sender that receives an abbreviated-xattr request for an item it does not have, for a value it sent in full, or for an item it already answered (for this file or for another file sharing the same list) ends the transfer with exit 2, like rsync 3.5.2 (xattrs.c:729-735, 762-771): `[sender] could not find xattr #N for FILE` or `[sender] internal abbrev error on FILE (NAME, len=N)!`. oc skipped an unknown item and answered the others, so the receiver could keep a value it never got. The overflow message now ends in ` [sender]` as upstream's does.
- `--super` and `--no-super` now decide whether the receiver changes owner and group, like rsync 3.5.2 (options.c:671-672, rsync.c:655, uidlist.c:284). Before, the oc-rsync receiver looked only at the effective uid: `--super` as a non-root user skipped the chown that 3.5.2 attempts and reports (exit 23), and `--no-super` as root still applied the sender's owner and group on a pull
- A negative ACL index from the peer ends the transfer like rsync 3.5.2, with `recv_acl_index: ACL_TYPE_ACCESS ACL index -1 > N` and exit code 12 (acls.c:966-970). Before, oc-rsync read it as the start of a literal ACL and parsed the following bytes as ACL data. The out-of-range message now also prints the wire index and the `ACL_TYPE_*` name as upstream does
- Named ACL entries follow `--usermap` and `--groupmap` like rsync 3.5.2: the rules are matched on the sender's id and the name it sent before that name is resolved locally (uidlist.c:243-294), and a name sent with the entry is resolved when no rule matches. Before, an oc-rsync receiver resolved the name first and matched the rules against the local id, so a rule written for the sender's id could miss
- `--usermap` and `--groupmap` now apply under `--numeric-ids` as in rsync 3.5.2: numeric rules and `*` remap file owners and groups (uidlist.c:488-495), and named ACL entries follow 3.5.2's split - both kinds without incremental recursion, only group entries of a non-root receiver with it (acls.c:945-951). Before, `--numeric-ids` switched the maps off on an oc-rsync receiver
- Interop: `--checksum-choice=sha1` delta transfers between oc-rsync and rsync 3.5.2 match blocks again. The per-block SHA-1 sum now hashes the 4 little-endian checksum-seed bytes before the block when the seed is non-zero, as `get_checksum2()` does (checksum.c:331-334); before, every block was sent as literal data in both directions
- A network receiver keeps `--backup` for a file that fails verification and is resent by the redo pass, as rsync 3.5.2 does: the redo commit backs up the original (receiver.c:949-952 turns backups off in the redo only under `--partial` without a partial-dir), and under plain `--partial` the original is backed up before the failed file is kept over it (rsync.c:897-900). Before, no backup was left at all.
- An `--inplace` file that fails verification keeps the mtime its writes gave it instead of taking the sender's mtime (rsync.c:911-912, :937-938 `ok_to_set_time`), so a run that ends before the redo no longer leaves a damaged file that a later quick check skips.
- `--inplace --backup` seeks past a matched block already at its own offset instead of rewriting it, as rsync 3.5.2 does when the basis is the backup copy (receiver.c:1156-1157 `fnamecmp_type == FNAMECMP_BACKUP`). Before, every matched block of the file was written again; a 1 MiB file with one changed block now seeks past 1023 of its 2047 chunks, the same count as 3.5.2, where oc seeked past none. The `--read-batch` replay of such a row does the same.
- An `--append` transfer truncates the destination to the length it received, as rsync 3.5.2 does (receiver.c:668-671), instead of the file-list length. When the source grew or shrank after the file list was sent, the verified tail was cut off or zero padding was added.
- `--read-batch` replays a batch written by rsync 3.5.2 under `--append` or `--append-verify` as 3.5.2 does: the recorded tail is written after the destination's kept prefix and the file is truncated to that end (receiver.c:524-545, :668-671). Before, oc wrote the tail at offset 0 under `--append`, and under `--append-verify` rebuilt only the tail, so the replayed file differed from the source while the run exited 0. `--append-verify` now also feeds the kept prefix into the whole-file checksum, so a prefix that differs from the sender's fails verification. A batch oc writes under `--append-verify` records only the `--append-verify` stream flag, not `--append` as well, as 3.5.2 does (batch.c:101-102)
- A network receiver stops at the first file whose commit fails fatally, as rsync 3.5.2's `exit_cleanup()` does (receiver.c:658-660, cleanup.c:103): files the disk thread had queued behind it are no longer written.
- When a network receiver's connection fails while file commits are still queued, their per-file lines are still printed and a queued fatal commit error decides the exit code, since it came first in rsync 3.5.2's order (cleanup.c:113-117).
- A server's exit code now goes through the exit latch, so an interrupt that arrives after the run has decided its code no longer replaces it, as rsync 3.5.2 keeps the first exit code (cleanup.c:113-117).
- A `--read-batch` replay temp file is removed when a second interrupt aborts the run, as rsync 3.5.2's `_exit_cleanup()` unlinks it (cleanup.c:201-202). The unlink goes through the directory the replay opened the temp in, like 3.5.2's `do_unlink_at()` (syscall.c:866-896), and once the abort has started the replay opens no new temp. Unlike 3.5.2 under `--partial` (cleanup.c:159-185), the replay temp is never kept as a partial file. An unused duplicate `engine::cleanup` module was removed.
- The first interrupt stops a `--read-batch` replay with exit code 20, as rsync 3.5.2's `sig_int()` does in a process that is neither a server nor a receiver (rsync.c:868-874). Before, the replay ran to the end of the batch and exited 0.
- A daemon receiver that negotiated in-place partial updates exits with code 2 and `rsync: refusing unconfined partial basis for NAME` when the sender names a partial-dir basis that does not open, as rsync 3.5.2 does (receiver.c:1109-1123). Other receivers fall back to the destination name with no basis open. A partial-dir basis now resolves to the partial-dir file (including the `.~tmp~` dir of `--delay-updates`), not the receiver's local basis choice.
- FIFOs and sockets are created as rsync 3.5.2's `do_mknod()` creates them (syscall.c:1393-1431): `mknod` first on every Unix, then `mkfifo` for a FIFO or a socket `bind` for a socket when `mknod` fails. Linux used to give up after `mknod`, and macOS never tried it. A socket path that does not fit `sun_path` is now refused with `ENAMETOOLONG` before any existing entry is unlinked (#8969)
- A local copy whose destination refuses a chmod, chown or utimes (`-p`, `-t`, `-a` onto files owned by another user, say) now prints one `rsync: [generator|receiver] failed to set permissions on "<path>": <error> (<errno>)` line per entry, also `failed to set times on` and `chown ... failed`, and goes on to exit 23, as rsync 3.5.2's `set_file_attrs()` does (rsync.c:685-688, 784-785, 814-817). Before, the first refusal stopped the copy with one `failed to preserve ...` abort line. A `dest_mode()` chmod refused under `-E` reads the same way (#8922)
- Setting the times of a device, FIFO or socket that fails with `ENXIO`, `EROFS` or `EOPNOTSUPP` is now reported as `failed to set times on "<path>"` and exits 23, as in rsync 3.5.2, whose `set_times()` tolerates no errno for any file type (util1.c:125-185, rsync.c:783-785); before, oc passed it silently (#8922)
- The same per-entry report now covers the implied parent directories of a `-R` copy and the attributes a `--backup` copy places on its backup (backup.c:420, generator.c:2489): a refused step prints its `[generator]` or `[receiver]` line and the copy goes on to exit 23, where before it stopped at the first one (#8924)
- A local copy sets a directory's attributes before copying its contents, as rsync 3.5.2's `recv_generator()` does (generator.c:1932), so a refused `failed to set times on` line for a directory now prints before the lines for anything inside it; the closing touch-up pass still re-sets the times the contents changed (#8925)
- A push or pull receiver reports a directory whose times, owner or group cannot be set with rsync 3.5.2's `set_file_attrs()` line (`failed to set times on`, `chown ... failed`, `chgrp ... failed`) and exits 23; it reported only a refused chmod before, so a refused directory time passed silently with exit 0 (rsync.c:685-687, :784) (#8926)
- A pull prints rsync 3.5.2's `--debug=FILTER3` trace, `[Receiver] add_implied_include(<pattern>)` for each implied-include rule it records (#8921)

- A receiving server whose delete pass outgrows `--max-alloc` while queueing `MSG_DELETED` names now prints `[generator] exceeded --max-alloc=N setting (file=ifuncs.h, line=30)` like rsync 3.5.2, whose delete pass runs in the generator and grows the message buffer through `realloc_xbuf()` (io.c:1127, ifuncs.h:30, util2.c:78); before, the line said `[receiver]` and `file=io.c, line=1190`. The exit code stays 22 (#8921)
- A push or a pull with `-p` that cannot raise a directory lacking owner `rwx` to `u+rwx` for the transfer (a directory owned by another user, say) now prints `rsync: [generator] failed to modify permissions on "<dir>": <error> (<errno>)` and exits 23, as rsync 3.5.2 does (generator.c:1941-1949). The raise is now its own chmod after the directory's attributes are set, as in 3.5.2; before, it was folded into the `-p` chmod, so the line was never printed and, with incremental recursion, the refusal passed silently with exit 0 (#8921)
- A `--relative` pull no longer accepts a parent directory that rsync 3.5.2 refuses when two source args spell a parent with the same pattern text but one arg is a wildcard and the other is not (`'\\/a'` with `'\/a*'`). The implied-include parent walk now runs deepest-first and stops at the first parent whose pattern text is already listed, as upstream's `strcmp` does (exclude.c:594-608), so the second arg's parent directory is refused as an unrequested name. (#8914)
- A pull from a daemon or over a remote shell with `--files-from=-` now transfers the files listed on standard input. rsync 3.5.2 has one reader for that list, the forwarding to the sender (options.c:2678-2679, main.c:1432-1435). oc read standard input twice, once while parsing the options and again to forward it, so the sender got an empty list and the pull exited 0 having copied nothing (#8913)
- A push, or a pull over a remote shell, with `-R` and an absolute source (`oc-rsync -aiR /home/u/src/ host:dst/`) now sends the names with their leading slash, as rsync 3.5.2 does (flist.c:2887-2888, :3070): `/home`, `/home/u/src/f`. The client of a push prints them that way under `-i`, `-v` and `--out-format` `%n` (`cd+++++++++ /home/`), and the receiver strips the slash after its sort (flist.c:3316-3319, :3662-3674), so the files still land in `dst/home/u/src/`. Before, oc sent and printed `home/...`, and an oc receiver sorted a list from rsync 3.5.2 that mixed an absolute and a relative operand (`-R /abs/a rel/b`) differently from its sender, which ended in `ABORTING due to invalid path from sender` (exit 4) or `received request to transfer non-regular file` (exit 2). A source with a `/./` pivot, a `--files-from` entry and a daemon module path send no leading slash, in 3.5.2 as in oc (#8916)
- A local copy with `--progress` or `--info=progress2` and a source operand that does not exist (`oc-rsync --progress a missing dst/`) now reports the operand once, copies the others with their progress lines and exits 23, as rsync 3.5.2 does (flist.c:2950-2957, cleanup.c:218-219); before, it exited 23 having copied nothing. The same holds for a tree with an unreadable directory (`opendir ... failed` once, the rest copied, exit 23) and for a run that stops at `--max-delete`: it transfers, deletes up to the limit, prints `Deletions stopped due to --max-delete limit (N skipped)` once and exits 25. The sender's `opendir`, `readlink_stat`, `symlink has no referent`, `file has vanished`, `directory has vanished`, `send_files failed to open`, `get_acl` and xattr lines and the generator's create-failure lines of a local copy now escape non-printable bytes in names as `\#ooo`, like rsync 3.5.2's `filtered_fwrite()` (log.c:295-344) (#8916)
- A destination file that exists but cannot be opened as the delta basis (mode 000, say) is now reported and sent whole, as rsync 3.5.2 does (generator.c:2355-2368): `rsync: [generator] failed to open "<file>", continuing: Permission denied (13)`, exit 0. Before, a push or a pull printed nothing and took a `--link-dest`, `--compare-dest`, `--copy-dest` or `--fuzzy` file as the basis instead, which rsync 3.5.2 consults only for a missing destination (generator.c:2196, 2222), and a local copy with `--no-whole-file` stopped with `failed to read existing destination` and exit 23 (#8916)
- `--out-format` and `--log-file-format` `%b` and `%c` on a push or a pull now print the bytes the logging side moved for the file, as rsync 3.5.2 does (log.c:789-796, counted from sender.c:645 / receiver.c:995), instead of `0` and `16`. A push prints what the sender wrote (the echoed index and flags, the sum head, the token stream and the file sum) for `%b` and the checksum data it read for `%c`; a pull prints what the receiver read for `%b` and `0` for `%c`; under `-z` the token stream is the compressed one, so `%b` drops well below `%l`; and a dry run prints `0` for both, on a local copy too (sender.c:645-648). For a 2435595-byte file: `2435934` and `16` on a push, `2435931` and `0` on a pull. `%l` is unchanged, and a local copy still prints the file length for `%b` and `16` for `%c`, where 3.5.2 prints the sender's counts. One push and pull case still differs from 3.5.2: an oc sender's compressed stream is not byte-identical to 3.5.2's (`226323` against `227494` for that file with zlib), so its `-z` `%b` differs by that much (#8916)
- `--out-format` and `--log-file-format` `%b` and `%c` now print the bytes the logging side moved for the file, as rsync 3.5.2 does (log.c:789-796, counted from sender.c:645 / receiver.c:995), instead of `0` and `16` on every push and pull and the bare file length on a local copy. A push prints what the sender wrote (the echoed index and flags, the sum head, the token stream and the file sum) for `%b` and the checksum data it read for `%c`; a pull prints what the receiver read for `%b` and `0` for `%c`; under `-z` the token stream is the compressed one, so `%b` drops well below `%l`; and a dry run prints `0` for both. For a 2435595-byte file: `2435934` and `16` on a push or local copy, `2435931` and `0` on a pull. `%l` is unchanged. Two cases still differ from 3.5.2: a local copy does not compress, so `-z` there prints the uncompressed count where 3.5.2 prints the compressed one, and an oc sender's compressed stream is not byte-identical to 3.5.2's (`226323` against `227494` for that file with zlib), so its `-z` `%b` differs by that much (#8916)
- A receiving server that fails before its transfer starts - a remote-shell `--server` or a daemon module refusing `--fuzzy --protocol=28`, for one - ends its report with `[Receiver=<version>]` like rsync 3.5.2, whose receiving side is one process named `Receiver` until `do_recv()` forks it into `generator` and `receiver` (rsync.c:987-995, main.c:1077). Before, the trailer said `[generator=<version>]`. The same holds for a local copy's refused `-M` option (pipe.c:149) and for a missing or unusable `--temp-dir` or `--backup-dir` on a local copy or a pull (main.c:1036-1074), which said `[receiver=<version>]`, and a server receiver's fatal write, close or backup failure now ends `[receiver=<version>]` (receiver.c:660) where it said `[server=<version>]`. One mapping of side and phase to upstream's `who_am_i()` now serves the remote-shell server, the daemon and the client (#8916)
- A relative `--link-dest`, `--copy-dest` or `--compare-dest` beside a destination directory that the run creates (`oc-rsync -a --link-dest=../basis src/ dst/`) no longer prints `--link-dest arg does not exist: <dst>/../basis` before linking against that same directory. The directory is checked after the destination has been created and entered, as rsync 3.5.2 does (main.c:1259, main.c:1446), on a local copy, a pull and an rsh `--server` receiver. A dry run, which creates no destination, drops one leading `../` first (main.c:900-908) (#8916)
- A local copy with `-R` and an absolute source (`oc-rsync -aiR /home/u/src/ dst/`) now prints the names with their leading slash, as rsync 3.5.2 does: `cd+++++++++ /home/` and `>f+++++++++ /home/u/src/f` under `-i`, and the same names under `-v`, `--progress` and `--out-format` `%n`. The sender keeps the slash in its file list and only the receiver strips it (flist.c:2887-2888, :3070, :3316-3319). Before, these lines read `home/` and `home/u/src/f`. A source with a `/./` pivot, `%f`, `*deleting` and `is uptodate` lines print no leading slash, in 3.5.2 as in oc, and the files still land in `dst/home/u/src/` (#8916)
- A local copy with `--backup-dir=..` (or `../`, `../..`) now makes the backup above the destination and exits 0 like rsync 3.5.2, whose `make_path()` accepts the `EEXIST` of a trailing `..` (util1.c:244-246); before, it failed with `failed to create backup directory '...': Invalid argument (22)` and exit 23. A `--backup-dir` that cannot be created when the first replaced file needs backing up - `/` (also spelled `.//`), a missing directory followed by `..`, or a directory below one that is not writable - now ends the run with exit 11 on the `error in file IO` line alone, as rsync 3.5.2 does (backup.c:206-208, rsync.c:898-900), instead of exit 23 or 24 with an oc-only message. A `..` that leaves a `--confine-root` is still refused (#8916)
- A push or pull whose receiver cannot create the `--backup-dir` - `/` (also spelled `.//`), a missing directory followed by `..`, or a directory below one that is not writable - now ends on the `error in file IO (code 11)` exit line alone, like rsync 3.5.2, whose `get_backup_name()` fails without a message (backup.c:206-208); before, the receiver also printed a `keep_backup failed: ... -> ...` line
- A local copy reports its source operands like rsync 3.5.2 (flist.c:2948-2977): a missing operand given twice prints its `link_stat ... failed` line twice, a directory skipped without `-r` and given twice prints `skipping directory NAME` twice, and both kinds of line follow command-line order, ahead of any transferred name. Before, a repeated operand was reported once, the lines came in sorted order, and with stdout and stderr read together a `link_stat` line preceded the `skipping directory` line of an earlier operand (#8916)
- A basis directory option an old protocol cannot carry is refused with rsync 3.5.2's line, which names the option that was given: `--link-dest with --inplace requires protocol 29 or higher (negotiated 28).` and `Using more than one --copy-dest option requires protocol 29 or higher (negotiated 28).` (compat.c:700-714, options.c:1468). Before, both lines named `--compare-dest/--copy-dest/--link-dest` whichever option was used (#8916)
- A `--protocol` value outside the supported range is refused with rsync 3.5.2's lines and trailer role instead of `invalid protocol version 'N': ...` under `[client=...]`: a local copy prints `protocol version mismatch -- is your shell clean?` and `(see the rsync manpage for an explanation)` below 20 or above 40, and `--protocol must be no more than 33 on the Client.` for 34 to 40; a push or pull prints `--protocol must be at least 20 on the Client.` below 20, each followed by the `protocol incompatibility (code 2)` trailer as `[sender=...]` or `[Receiver=...]` (compat.c:622-640). A push or pull with `--protocol=34` to `40` now runs at the peer's version and exits 0, as rsync lowers the value to it (compat.c:609-610); before, it was refused. The value is read as popt reads an `int` (popt.c:1081-1096), so `0x1e` is 30, an empty or negative value is refused as a version rather than as a syntax error, and `abc` prints `rsync: --protocol=abc: invalid numeric value` with exit 1. A push or pull with `--protocol=41` or more still exits 2 before connecting, where rsync 3.5.2 exits 12 once the peer has refused it (#8916)
- A push to a daemon with `--remove-source-files` or `--remove-sent-files` and `--link-dest` or `--compare-dest` no longer removes a source symlink whose identical twin is in the alternate directory; rsync 3.5.2 keeps it. On x86_64 the daemon worker's seccomp filter refused the legacy `readlink` syscall that `std::fs::read_link` issues, so the twin never matched, the link was made again and it was confirmed to the sender. The filter now admits `readlink` beside `readlinkat` (#8917)
- A push or pull into a destination below a symlink owned by another user is now refused before anything is created, with rsync 3.5.2's `change_dir#1`, `change_dir#2` or `change_dir#3` line and exit 3. The network receivers walk the destination through the ownership walk (util1.c:1363-1392) and pin the walked directory. Before, a new destination was made with a plain mkdir that followed the symlink, and the refusal printed `failed to access destination directory`, which rsync never prints. Unlike rsync 3.5.2, which runs that mkdir first and then refuses (main.c:817, :836-839), oc creates nothing below the symlink, as the local copy already does (#8899)
- A local copy without `--perms` into a new relative destination (`oc-rsync -r src/ dst/`) no longer prints `default_perms_for_dir: sys_acl_get_file(, ACL_TYPE_DEFAULT): No such file or directory, falling back on umask`. The default ACL of the destination's parent is read as `.`, as rsync 3.5.2 reads a missing directory name (acls.c:1460-1461). The default ACL is also read once per directory instead of once per file, as 3.5.2's generator and receiver do (generator.c:1729-1733, receiver.c:1201-1205) (#8903)
- A control byte in a name is now escaped as `\#ooo` in every stderr diagnostic, as rsync 3.5.2 does: the local-copy error lines (`symlink has no referent`, `opendir`, `send_files failed to open`, vanished files, delete and make-way failures and others), an oc `--server` process's own refusal and cause lines, and a daemon's stderr copy of a refused filter rule (#8911)
- The `cannot convert filename` and `cannot convert symlink data for` lines escape the name the way every other diagnostic does, as rsync 3.5.2 does: `-8` and a UTF-8 locale now print the name raw where 3.5.2 does, and a literal `\#ddd` in a name prints as `\#134#ddd` (#8922)
- Paired options that rsync 3.5.2 resolves by position now let the later one win instead of being refused as a conflict: `-H`/`--no-hard-links` (and `-HH`, sent to the server as `HH`), `--devices`/`--no-devices`, `--write-devices`/`--no-write-devices`, `--specials`/`--no-specials`, `-S`/`--no-sparse`, `-4`/`-6` and `--iconv`/`--no-iconv` (options.c:682-729, :843-846, :1716-1717, :1831-1834, :2909-2913). Repeated `--stop-after`, `--time-limit` and `--stop-at` options are each validated and the last one sets the stop time (options.c:2035-2058) (#8912)
- A name the filters exclude, given through `--files-from` or as a `-R` operand, no longer puts its parent directories into the file list. rsync 3.5.2 skips an excluded operand before it sends the implied parents (flist.c:2969-2972). Before, an rsync 3.5.2 client pulling such names from an oc server aborted with `ERROR: rejecting excluded file-list name` (exit 4), an oc-to-oc pull failed the same way, and a push left empty parent directories on the destination. The network sender and the local copy now share one rule (#8862)
- A daemon started through a remote shell (`--server --daemon .`) now exits like rsync 3.5.2 when it refuses the requested module, instead of exiting 0: 255 after `hosts allow`/`hosts deny`, `max connections` or its lock file, an authentication failure, an invalid `uid` or `gid`, a module without `path`, a failed chdir or chroot, or a failed `early exec` (clientserver.c:787-1134); 4 after a refused option or a failed `pre-xfer exec` (clientserver.c:1276); 1 after a push into a read-only module (main.c:1203). The bytes sent to the client are unchanged. A forked TCP session child exits with the same status (#8848)
- A filter rule written with a trailing slash and a `/***` suffix, such as `- **/***/` or `- d/***/`, no longer matches regular files. rsync 3.5.2 matches only directories with such a rule (exclude.c:1037-1038), so a file is left out only when its directory is excluded. Before, `- **/***/` excluded every file, `--files-from` and `-R` dropped files named under `- d/***/`, and `P`, `H` and `R` rules of that shape protected, hid or exposed files rsync 3.5.2 treats the other way (#8844)
- A daemon pull naming several sources (`rsync://h/mod/a rsync://h/mod/b` or `h::mod/a h::mod/b`, over TCP or a remote shell) copies every source, as rsync 3.5.2 does; it copied only the first and exited 0. A missing first source under `--ignore-missing-args` or `--delete-missing-args` no longer hides the rest. Sources that do not belong together are refused with 3.5.2's text and exit 1: another host, another port, a single-colon or local source after a daemon source, and a remote source after a local one (main.c:1588-1610, clientserver.c:354-392) (#8861)
- A daemon run over a remote shell (`--server --daemon`) exits like rsync 3.5.2 when it ends before a transfer: 255 when the client closes before its request line, sends a malformed greeting, an invalid `#early_input=` length, an unknown `#` command or an unknown module (including `@RSYNCD: EXIT` as the request line, now answered `@ERROR: Unknown module`), and 12 with `connection unexpectedly closed (0 bytes received so far) [Receiver]` when the client closes inside the `#early_input=` payload; these exited 0, or 10 with oc's own text (#8829, #8835)
- **Security:** A local `--copy-dest` copy (and a match-level-2 `--link-dest` copy) opens the alt file beneath the directory its ownership-walk check opened, with `O_NOFOLLOW`, instead of opening the path again: a name swapped between the check and the open is no longer followed, and with `-L` a symlink planted at the alt file no longer copies the bytes it points to. When that open fails, the file is transferred from the source with 3.5.2's `open "NAME"` line and exit 23, instead of not being created. Each candidate is now walked once, so a copy taken entirely from `--copy-dest` is 21% faster than before and 7% faster than rsync 3.5.2 on 10,000 files (#8840)
- A receiving server (push over a remote shell, a daemon push, and the receiving half of a local copy) now sends each deleted name to the client only when the client asked for per-item output (`-v`, `-i`, `--out-format`, `--info=del` or `--info=name`), following rsync 3.5.2 (log.c:997-1006). Without one of those, `--delete` no longer adds 4 bytes plus the name per deletion to `Total bytes received`, so `--stats` totals match rsync 3.5.2. A daemon module's `max verbosity` no longer drops names the client asked for with `-v` (#8788)
- `--read-batch` applies only the recorded updates the destination needs, like rsync 3.5.2: a file that is up to date, newer under `-u`, already present under `--ignore-existing`, or outside `--max-size`/`--min-size` is left alone and announced with `(Skipping batched update for "NAME")`, instead of being rewritten from the batch. A replay no longer checks the recorded file list against its own `--exclude` rules, so it completes instead of aborting with `rejecting excluded file-list name`. Deliberate difference from rsync 3.5.2: when a skipped `-z` (zlib) delta has block matches, 3.5.2 discards it without feeding those blocks to the inflater and aborts with `inflate returned -3` (exit 12); oc keeps the inflater history in step and completes the replay. Read side only, no wire change (#8746)
- A `--read-batch` update that fails verification no longer aborts the replay with exit 1: it is discarded and the recorded resend is applied, as rsync 3.5.2 does, with its `WARNING: NAME failed verification -- update discarded (may try again).` under `-v` or `-i`. A resend the replay did not ask for prints `(Skipping batched update for resend of "NAME")`. A file the replay asks for that the batch never updates, or that failed and has no resend, prints `(No batched update for "NAME")` or `(No batched update for resend of "NAME")` and the run exits 23. `--stats` on a replay now shows the recorded byte totals and file-list times, and counts the files in every incremental sub-list. Deliberate difference from rsync 3.5.2: with incremental recursion, 3.5.2 hangs after a `(No batched update for "NAME")` line; oc completes with exit 23 (#8776)
- `--read-batch` applies each recorded delta to the basis it was made from, like rsync 3.5.2: a `--partial-dir` file, the `--inplace --backup` copy or a `--compare-dest`/`--copy-dest`/`--link-dest` file, instead of the destination file, which failed verification or aborted with `block reference 0 without basis file`. A row whose basis is missing on the replay, or whose `--partial-dir` basis is refused, now ends with `got a block match with no basis file for "PATH" [receiver]` (exit 2), and a row naming a basis directory the replay was not given with `invalid basis_dir index: N.` (exit 2), as in 3.5.2 (#8809)
- A local `--write-batch` records the basis each delta was built against, like rsync 3.5.2: a `--partial-dir` file or a `--fuzzy` match is now named in the batch row (with the fuzzy file's name), and blocks already in place under `--inplace` or a `--partial-dir` resume are recorded as matches. Before, rsync 3.5.2 hung replaying such a batch and oc's own replay refused it or wrote the wrong file while exiting 0 (#8812)
- A network sender splits a long run of literal data into 32 KiB pieces from the previous match, like rsync 3.5.2, instead of sending a block-length piece after every 32 KiB; the wire stream and a `--write-batch` file recorded over a remote shell or a daemon no longer carry 4 extra bytes per 32 KiB of literal data (#8818)
- A local `--inplace --backup` delta is built against the backup copy, like rsync 3.5.2: blocks that moved to a lower offset now match, so a shifted 300,000-byte file sends 101,774 bytes instead of the whole file, and `--write-batch` names the backup basis in the row. A backup name that cannot be cleared or created skips the file with rsync 3.5.2's `unlink` or `open` error line and exit 23, and an existing backup is replaced like the upstream `O_EXCL` create. A network receiver's `--inplace --backup` copy now replaces a symlink at the backup name the same way, instead of writing through it (a link out of a daemon module failed the push with exit 11; a link inside it overwrote its target) (#8821)
- A pull over a remote shell whose sender dies mid-transfer reports the failed write as the generator's, like rsync 3.5.2: `[generator] write error: Broken pipe (32)` and exit 10, or the remote shell's status (such as 22) once it has exited, after the receiver's `connection unexpectedly closed` line; oc used to tag the write `[receiver]` and exit 12 (#8832)
- A local copy with delta transfer on (`--no-whole-file`, or a `--write-batch` run) builds a missing destination against the first `--compare-dest`, `--copy-dest` or `--link-dest` directory that holds a regular file of that name, like rsync 3.5.2, instead of sending the whole file: a 300,000-byte file whose alt copy is shifted by 100 bytes sends 101,773 bytes instead of 300,166, and `--write-batch` names that basis directory in the row. The alt file is opened through the ownership walk and is never a symlink. The default whole-file local copy is unchanged (#8828)
- A `--delete` removal that fails on a remote-shell or daemon receiver is reported like rsync 3.5.2 and no longer abandons the rest of the directory: a kept directory prints `cannot delete non-empty directory`, any other failure prints `delete_file: rmdir|make_backup|unlink(...) failed` and exits 23, and each directory is walked in 3.5.2's reverse sorted order, so a non-empty `--backup-dir` among the victims no longer stops later deletions (#8846)
- A local `--write-batch` reads each new file once, like rsync 3.5.2: the batch's literal tokens and file checksum come from the copy's own read instead of two more reads of the source after the copy, and "Total bytes sent" no longer counts the file twice (a 1 GiB file reported 2,147,877,008 bytes; now 1,073,938,564, where 3.5.2 reports 1,074,004,084). While a batch is written the kernel copy paths that move data unread (`copy_file_range`, the io_uring copy, `CopyFileExW`) are not used; a reflink clone still is, followed by its one capture read. The batch file is unchanged (#8843)
- `--backup-dir` naming the destination itself (`.`, `./`, `././` or empty) without `--suffix` is refused with `--suffix cannot be empty when --backup-dir is the same as the dest dir` (exit 1) instead of backing each file up onto itself, like rsync 3.5.2; an oc server receiver given such a `--backup-dir` refuses it the same way instead of deleting each destination file (#8744)
- Without incremental recursion, a receiver now aborts with `ABORTING due to invalid path from sender: <dir>/<name>` and the code-2 `[generator=...]` trailer, exit 2 (12 from a daemon below protocol 31, which closes the connection after the report), when the sender lists an entry whose parent directory is not in the file list, as rsync 3.5.2's generator does; it used to keep going and fail later with exit 23. oc checks the whole list before generating anything, so the destination is left untouched, where 3.5.2 has already run `--delete-before` and created the directories that sort before the bad entry. As in 3.5.2, `--list-only` is not checked, a dry run skips entries below a directory the destination lacks, and under `--delete-missing-args` a missing argument below an absent directory prints `WARNING: parent dir is absent in the file list: <dir>` instead (#8745)
- An entry whose missing parent sits below a listed directory no longer aborts when rsync 3.5.2 skips it: below a directory `--existing` skips, or one whose mkdir fails, it is skipped as in 3.5.2 (exit 0, or exit 23 with `*** Skipping any contents from this failed directory ***`). Such an entry is now decided when the directory pass reaches it, so when it does abort, the directories before it already exist, as in 3.5.2 (#8761)
- Under `--delete-missing-args`, a missing argument below a missing directory no longer makes that directory on the receiver, and the sender reports the missing implied parent as `file has vanished: "<path>"` and exits 24, or `symlink has no referent` (exit 23) for a dangling symlink, as rsync 3.5.2 does; it used to be skipped silently with exit 0. A local copy still skips it silently (#8761)
- A daemon module chrooted to its own root (`use chroot = yes`, no `/./` in the path) with symlink munging off now stores pushed symlink targets as sent, as rsync 3.5.2 does: `/etc/passwd` and `../escape` used to land as `etc/passwd` and `escape`. Targets are still sanitized for a module outside a chroot or one split by `/./`, the only modules where rsync 3.5.2 sets `sanitize_paths` (#8764)
- A client that reaches a daemon through a remote shell (`host::module` with `-e`) now exits with the remote shell's exit status whenever it is non-zero, as rsync 3.5.2's `client_run()` does: a push whose daemon failed a file exits 23 instead of 0, and a remote shell's own failure status wins over the client's partial-transfer code 23 on both push and pull. The plain remote-shell path and this one share one reaper. A daemon reached through `RSYNC_CONNECT_PROG` is unchanged (#8773).
- A daemon reached through a remote shell (`host::module` with `-e`) no longer writes its own `rsync error: ... [daemon=...]` trailer to stderr after a transfer that ended with an error, as rsync 3.5.2's does not, and a refusal's trailer is printed once instead of wrapped in a second one (#8775).
- Daemon log lines are no longer torn when several connections log at once. Each line - timestamp, pid prefix, message and newline - now reaches the `O_APPEND` log file in one write, as rsync 3.5.2's `logit()` does (log.c:142-144); before, the prefix and the message were separate writes, so concurrent connections could splice their lines together. This affected every daemon log file, global and per-module (#8787).
- Daemon refusals during module setup now read like rsync 3.5.2. A failed secret check logs `auth failed on module M from H (A) for USER: REASON` with `check_secret()`'s reason (`no secrets file`, `ignoring secrets file`, `invalid username`, `secret not found` or `password mismatch`) after the strict-modes rule line when that check refused, and a malformed response logs `: invalid challenge response`. A missing module path sends `@ERROR: chdir failed` instead of the absolute path, and logs `rsync: [Receiver] chdir PATH failed: ...`. The max-connections, lock file and early exec refusals log upstream's lines, a successful early exec logs nothing, and a module filter that does not parse logs its cause and a `syntax or usage error` trailer tagged `[Receiver=...]`, and a daemon run over a remote shell prints both lines on stderr. The `rsync allowed access` line now comes before the connection slot is claimed (#8787).
- A daemon reached through a remote shell no longer logs `rsync allowed access on module`, which rsync 3.5.2 logs only from a listening daemon. A peer name lookup that falls back to `UNKNOWN` now logs upstream's reason first (`name lookup failed for ADDR: REASON`, `forward name lookup for NAME failed: REASON`, or a `spoofed address?` line), on every daemon transport; the `0.0.0.0` placeholder of a remote-shell daemon with no client variable logs nothing. When the client variable holds no valid address, a remote-shell daemon reads the peer of its stdin as rsync 3.5.2 does: a pipe stdin logs `getpeername on fd0 failed` and exits 10 with an `error in socket IO` trailer in the log and on stderr, and a socket peer that is not an IP address is rendered by the C library's `getnameinfo` (`localhost` on glibc) and logged as `malformed address TEXT: ...` (#8808).
- A daemon module with `use chroot = yes` whose path is missing is refused at the chroot, as rsync 3.5.2 does: the client reads `@ERROR: chroot failed` and the log has `rsync: [Receiver] chroot("PATH") failed: ...`. With a `/./` split, a missing inner half is refused at the chdir and named as the jail sees it. A failed chroot logs upstream's line instead of an oc-formatted error. A module path that is a regular file is refused at the chdir (`Not a directory`) without `use chroot`, and at the chroot with it (#8787).
- `--delete-missing-args` now removes what a missing operand names the way upstream's `delete_item()` does: a trailing-slash operand under `--relative` is a missing argument like any other on a local copy, `--delete` / `--force` empty a directory leaf by leaf with one itemized row per entry and the `--max-delete` cap applied inside it, a remote receiver itemizes the removal instead of printing an absolute path, and `--dry-run` reports the rows instead of ending in a protocol error (#8706)
- `--delete-delay` now holds its deletions until the transfer is over under `--max-delete` and `--one-file-system` too, spending the cap in replay order as upstream does. A subdirectory left non-empty at the cap counts as skipped, a kept directory is named relative to the destination at any verbosity (twice below the cap, as upstream's failed rmdir does), and a daemon no longer ignores a pushed `--max-delete=0` (#8706)
- A network receiver (push, pull and daemon) resuming from a `--partial-dir` file now rewrites that file in place and renames it onto the destination, as rsync 3.5.2 does under the negotiated `I` capability, and opens it through the ownership walk. A partial dir reached through a symlink owned by neither root nor the receiver's uid is refused with `refusing to follow a symlink owned by an untrusted user` and `open "<partial>" failed`, the file is left alone and the run exits 23; it used to write a temp file beside the destination and never check the partial-dir path (#8770)
- io_uring zero-copy sends (`--zero-copy`) no longer fail a transfer with `Out of memory` when the user's locked-memory budget (`RLIMIT_MEMLOCK`) cannot pin the pages: the kernel's `ENOMEM` or `ENOBUFS` refusal is answered by sending the same bytes with an ordinary copying send, counted in the `--io-uring-status` SEND_ZC counters (#8713)
- `OC_CONSECUTIVE_MATCH`: the sender trusts a matched block only when the next window matches the next basis block, as zsync's `seq_matches` does; it used to accept any matching block, which let the halved strong sum pass up to 2^27 times more false matches than rsync 3.5.2's full one. The wire is unchanged (#8715)
- Client and daemon environment follow rsync 3.5.2: `DISPLAY` is dropped unless `SSH_ASKPASS` is set; a daemon reached over a remote shell gets `RSYNC_PORT` as the named port or 0, not 873, and a `RSYNC_CONNECT_PROG` program gets no `RSYNC_PORT`; `RSYNC_OLD_ARGS` is read before `RSYNC_PROTECT_ARGS`; `RSYNC_ICONV` applies on a client even with `-s`; daemon exec hooks and the name converter run through `$RSYNC_SHELL -c`, else `/bin/sh -c` (#8710)
- A local `-vvv` copy prints `recv_files finished` and `generate_files finished` before the run ends, as rsync 3.5.2 does (#8709)
- An oc server receiver prints `server_recv(N) starting pid=N` under `--debug=recv`, like rsync 3.5.2 (#8709)
- `--debug=recv` prints `renaming <temp> to <name>` for each file the receiver moves into place, like rsync 3.5.2 (#8709)
- `generator starting pid=N` and the `delta-transmission` line print after the receiver has read the file list, as in rsync 3.5.2 (#8709)
- `--debug=recv` names every entry the receiver reads as `recv_files(<name>)`, directories and symlinks included, like rsync 3.5.2 (#8709)
- A destination that refuses chmod (vfat, exfat, a mount owned by another user) no longer fails a transfer that did not ask for permissions: without `-p` and `-E`, an `EPERM` or `EACCES` from the final mode update is ignored and the copy exits 0. This follows upstream PR 1178 (unreleased) and differs from rsync 3.5.2, which reports `failed to set permissions on` and exits 23. Under `-p` or `-E` the failure is still reported and the copy exits 23. Errors other than a refusal are handled as before: the local copy reports them, the network receiver ignores them (#8703)
- `-H` links a new name only to a member of its group that the run transferred, found up to date or took from `--link-dest` / `--copy-dest`. A member that merely existed at the destination was linked to before, so `--update`, `--ignore-existing`, `--max-size`, `--min-size` and a failed transfer left new names holding old data, some of them on an exit 0. A group whose first member is skipped is now transferred through its next member, as rsync 3.5.2 does, and an identical `--compare-dest` file no longer leaves the whole group uncreated (#8708)
- Daemon: `%VAR%` references are expanded in every string parameter at the point rsync 3.5.2 first reads it - `uid`, `gid`, `hosts allow`, `hosts deny`, `auth users`, `auth digest`, `lock file`, `charset`, `log format`, `filter`, `include`, `exclude`, `incoming chmod`, `outgoing chmod`, `refuse options`, `dont compress` and `syslog tag` per connection, and `comment`, module names, `address`, `pid file`, `motd file`, `socket options`, `daemon uid`, `daemon gid`, `daemon chroot` and `proxy protocol hosts` from the daemon environment (#8416)
- **Security:** a daemon starts `pre-xfer exec`, `post-xfer exec` and `name converter` before it enters the module's chroot and changes to the module's user, as rsync 3.5.2 does (clientserver.c:968-1035). Before, with a chroot their shell was looked up inside the module, so a program inside the module could run as the hook, and otherwise the hook did not run at all. Without a chroot the hooks ran as the module's user; they now run as the daemon's user, which is root on a daemon started by root, as in rsync 3.5.2. Check hooks that relied on the lower rights (#9652)
- **Security:** `pre-xfer exec` and `name converter` see the client's whole request in `RSYNC_REQUEST`, such as `m/private/file`, as in rsync 3.5.2. Before, it held only the module's name, so a hook that refuses some paths let every client in. `RSYNC_ARG0` is now `rsyncd`, which moves every other argument up by one, and the paths in `RSYNC_ARG<n>` come without the module's name and with wildcards expanded (#9654)
- A daemon runs `post-xfer exec` also when the transfer process is killed; `RSYNC_EXIT_STATUS` is then -1. A daemon started by inetd or a remote shell exits with the status of the transfer, and with 4 instead of 0 when a hook text is refused (#9653)
- A daemon's `name converter` gets the `RSYNC_*` variables and is no longer killed at the end of the session: its pipes are closed and it can finish its work. It also starts for a client that `pre-xfer exec` refuses (#9652)
- What `early exec`, `post-xfer exec` and `name converter` write to their standard error reaches the daemon's standard error, which a remote shell shows to the user (#9652)
- A daemon picks the strongest auth digest it shares with the client, as rsync 3.5.2 does, instead of the first name the client lists; a client that lists `md5` before `sha512` is now challenged with SHA-512 (#8416)
- A sender using the lazy incremental file-list producer reports a refused directory (`opendir ... failed`, past the 1024-deep descriptor stack) before the sub-list, like 3.5.2 (#8415)
- A rule refused out of a per-directory merge file prints its text on its own line above the `syntax or usage error` trailer, as rsync 3.5.2 does, on a push and a local copy; a local copy refuses an operand directory's bad merge file before creating the destination (#8407)
- Local copy: an existing file is no longer replaced by a directory when the copy would put more than one entry, or a lone directory, in its place (`-r src/dir file`, also under `--force`); it is left alone and the copy exits 3 like rsync 3.5.2. The destination's role now follows the file list's entry count, not the operand count, so a missing operand no longer makes it a directory and `-R` implied directories do; a missing parent of a single-file destination exits 3 (`change_dir#3`), a failed destination mkdir exits 11, and a symlink to a directory is entered without `--keep-dirlinks` (#8410)
- Report OS errors as `strerror (errno)` like 3.5.1's `rsyserr` (#8354)
- Poll the remote shell with `WNOHANG` on a failed exit and signal it (#8372)
- Match upstream `**+/***` `wild2` prefix in filter compilation (#8375)
- A remote-shell `--server` at protocol 28 or older queues its fatal report for the client instead of printing it on its own stderr, as rsync 3.5.1 does with `msgs2stderr` clear; after a client refuses `-FF` at protocol 28 the terminal shows only the client's lines (#8367)
- A compressed stream that fails to decompress, or to compress, ends the run with exit 12 like rsync 3.5.1, instead of 11, and a remote-shell pull whose receiver fails no longer waits forever on a server still reading its input (#8352)
- A compressed stream that fails to decode or encode is reported as rsync 3.5.1 reports it: a pull prints the codec line, such as `ZSTD decomp returned -10 (0 bytes)` or `inflate returned -3 (0 bytes)`, instead of the compression library's own message, and a push prints the server generator's `connection unexpectedly closed` line instead of the server receiver's report (#8352)
- A protocol refusal, such as `filter rules are too modern for remote rsync.` at protocol 28, now prints its line bare and then the `protocol incompatibility (code 2)` trailer, as rsync 3.5.1 does; the index, checksum-header, goodbye and hard-link refusals carry 3.5.1's exact text and `[sender]`/`[receiver]` tag (#8361)
- A daemon session now exits with the code its transfer ended on, as rsync 3.5.1's per-connection child does: 23 for a partial transfer, the RERR code of a fatal error, or the peer's `MSG_ERROR_EXIT` code. Before, a forked session always exited 0. The daemon log now records a fatal error's cause and `rsync error:` trailer instead of the invented `transfer failed to HOST` line, and writes the `sent ... received ... total size` line only for a clean exit or a sender, as log_exit() does (#8360).
- When a client's wait for the daemon's exit fails, its `read error` or `io timeout` line now prints after the client's `rsync error:` trailer instead of before it, as in rsync 3.5.1 (#8362).
- A process that receives its peer's `MSG_ERROR_EXIT` answers it as rsync 3.5.1 does: an empty frame from a sender or the not-yet-forked receiver, and the code from a forked receiver at protocol 31 and later. Over a daemon socket it then reads until the peer closes, answering a further frame, and prints upstream's `read error` or `io timeout` line if that wait fails. RERR_PARTIAL (23) now ends the transfer like any other code; the `daemon refused` lines behind it are read during the wait. A 3.5.1 client no longer reports `read error: Connection reset by peer` against an oc daemon, and a 3.5.1 pull from an oc daemon no longer stalls for about 5 seconds before exiting (#8357).
- A pull's `--progress` counts `to-chk=M/N` down by file-list position over every received entry, as rsync 3.5.1 does (progress.c:79-82), instead of over the files being transferred: `xfr#3, to-chk=2/7` where oc printed `xfr#3, to-chk=0/3` (#8355)
- A transfer whose destination directory cannot be created (a missing directory under a read-only parent, or a failed `--mkpath`) now ends like rsync 3.5.1 on every path: a local copy, an rsh push and a daemon push print `[Receiver] mkdir "..." failed: <error>` (module-relative, `"dir" (in module)`, from a daemon) and an `error in file IO (code 11)` trailer naming the unforked receiver, and exit 11 (`main.c:817-821`). A local copy exited 23 with a generic message, and a push or daemon push exited 3; the server's report is written before its exit frame, so a 3.5.1 client that kills its remote shell on that frame still shows it, and below protocol 31 the client keeps exiting 12 as upstream's does. A local copy now creates the destination directory up front exactly when rsync 3.5.1 does, when the first file list holds more than one entry after filtering (`main.c:808`): `-d src/` and a file given twice now do, and a `src/` whose every child is excluded no longer does (#8344)
- A server picks the checksum and compression names it ranks best among those both sides offer, as rsync 3.5.1 does, instead of the client's first acceptable one; only the `v` capability letter turns on that negotiation, and the pre-release `V` sets only the varint flags encoding (#8328)
- A sender scanning a directory it can read but not search (mode 0400) now matches rsync 3.5.1. A plain push or local copy fails it with `opendir ... failed: Permission denied` and exits 23. Under `--copy-links`, `--copy-unsafe-links`, `-k`, `--insecure-links` or a module's `insecure links`, and with `--files-from`, it lists the directory and reports each entry as `readlink_stat(...) failed`. `-d` without `-r` never opens it (#8338).
- An oc server whose own argv carries `-M`/`--remote-option` (for example `--rsync-path="oc-rsync -M--fake-super"`) now ignores it, as 3.5.1 does; it used to take the value for its flag string and hang. A value without a leading dash is refused with 3.5.1's `Remote option must start with a dash`, and a server given a stray `-s` whose argument list carries no operands now exits with a syntax error instead of hanging (#8353, #8383)
- An oc server now parses its whole argv as 3.5.1 single popt pass does: short options are honoured wherever they sit, an option ahead of `--server` counts twice as it does upstream (the pass restarts at `--server`), `-B`/`-T`/`-@` short forms are honoured, and an unknown short or long option is refused with 3.5.1 text and role (`[client=...]` ahead of `--server`, `on remote machine:` and `[server=...]` after it) instead of being ignored or misparsed (#8353, #8383)
- Filter options on a server argv are honoured as 3.5.1 honours them: a remote-shell server applies `-f`, `-F`, `--filter`, `--exclude`, `--include`, `--exclude-from` and `--include-from` from its own argv ahead of the client's filter list (those ahead of `--server` apply twice, as upstream's restarted pass applies them), with upstream's error text and exit for a bad rule or a missing file; a daemon reads `-M` filter options through the same pass, so a filter inside a short cluster (`-M-rf- x`) is no longer missed (#8353, #8383)
- A daemon module's `filter`, `include`, `exclude`, `include from` and `exclude from` directives are parsed by the same filter parser as the client's options, as 3.5.1 parses them through one `parse_filter_str`. The daemon's own parser ignored `!` (negate) and anchored `/` rules, so a module served files 3.5.1 hides; a refused directive now ends the session before `@RSYNCD: OK` with the cause in the daemon log only, where oc sent an invented `@ERROR` line (#8353)
- A `!` read from a merge file or an `--exclude-from`/`--include-from` file empties the whole rule list it is parsed into, the rules ahead of it included, as 3.5.1 does; oc cleared only that file's own rules. A bad record in an `-from` file is reported as `<rule from FILE line N>`, a merge name without a slash opens from the current directory, and a `:p` dir-merge carries `p` on the wire (#8353)
- An embedded `ssh://` transfer that cannot connect now fails as rsync 3.5.1 does over a failing `ssh`: ssh 10.0p1's own messages, CRLF-terminated (an unresolvable host, a refused or timed-out dial, a stalled or closed banner, an unknown, changed or revoked host key, and a rejected login each print exactly what `ssh` prints), then `connection unexpectedly closed (0 bytes received so far)`, and exit code 255 instead of 5 (#8345)
- A local `-vv` copy, with or without `--progress`, now prints its `is uptodate` and skip notices interleaved with the transferred names as rsync 3.5.1 does: each notice as the generator checks the entry, and the names a list holds back when the generator reaches a list the sender has not sent yet (#8324).
- An rsh `--server` handles SIGINT, SIGTERM and SIGHUP like upstream: it stops at the next protocol frame instead of being killed outright or finishing the file, keeps the received prefix under `--partial` / `--partial-dir` and unlinks the temp otherwise, prints `received SIGINT, SIGTERM, or SIGHUP (code 20)` and its client exits 20; a local copy forced to exit by a second signal unlinks its in-flight temp even without `--partial` (#8321)
- A receiver that cannot create its temp file, open an `--inplace` destination, or rename (or, across devices, copy) a file into place now skips that file with upstream's `FERROR_XFER` line and exits 23 for every errno, not only `EACCES`; an `--inplace` failure reads `open "%s" failed` instead of `mkstemp` (#8284)
- An `--inplace` destination the receiver creates is owner-only (0600) until its final mode is applied, as upstream's `O_CREAT, 0600` open makes it (#8284)
- A local copy that cannot create its temp file, open an `--inplace` destination, or rename a file into place now prints the same per-file line as a network receiver, skips that file and exits 23, instead of aborting after the first file with its own wording or calling a missing `--inplace` target vanished (exit 24) (#8285)
- A receiver that cannot create the `--delay-updates` / `--partial-dir` staging directory for a completed file now prints upstream's `Unable to create partial-dir for %s -- discarding completed file.`, drops that file and carries on without failing the run, instead of aborting on the first file (exit 23 locally, exit 3 on a push) (#8290)
- A server over a remote shell writes its error and warning lines to its own stderr, which the remote shell hands to the client, instead of framing them into the protocol stream; it frames them, as rsync 3.5.1 does, under `--no-msgs2stderr`, at protocol 28 and older, and from a daemon not run over a remote shell. `--msgs2stderr` now also takes info lines off the wire, and a protocol 29 peer receives `MSG_ERROR` as `MSG_ERROR_XFER` (#8297)
- A receive that fails to write, sync or position the received file now prints rsync 3.5.1's own line for that site - `write failed on`, `fsync failed on`, `lseek of ... returned`, or `lseek returned` before `write failed on` for an in-place skip - at its upstream level, and ends on the bare `error in file IO (code 11)` trailer instead of a `transfer failed:` or `server error:` cause, on pulls, pushes and daemon pulls (#8304)
- An rsh `--server` accepts an argv with no flag string (`--server . DEST`), which rsync 3.5.1 sends for a push with no short option at protocol 28 and 29; it was refused with "missing rsync server flag string" and the client exited 12 (#8301)
- A local copy that fails to write a destination file now prints rsync 3.5.1's receiver line, `write failed on` naming the destination, and ends on `error in file IO (code 11)` with the `[receiver=]` role instead of `transfer failed:`; an `--inplace` or `--append` copy keeps the partial file as 3.5.1 does (#8337)
- A `--fake-super` rerun compares the destination's `%stat` record, not its owner-writable real mode, so 0444, setuid and setgid files no longer itemize `.f...p.....`, locally or on a pull (#8251)
- A destination `%stat` that does not parse ends a `--fake-super` copy or pull with upstream's `Corrupt ... xattr attached to` line and exit 11 instead of exit 0, and the local copy prints the cause and the `error in file IO` trailer as two lines with an absolute path, as upstream does (#8251)
- A remote-shell server sender that fails no longer sends `MSG_ERROR_EXIT`, so its client exits 12 like upstream's; a daemon sender over a socket still delivers its own exit code (#8251)
- A server sender honours a forwarded `--max-alloc` when it reads the receiver's block checksums, ending with exit 22 where upstream's `receive_sums()` refuses the allocation (#8251)
- `--fake-super` reads a `%stat` record's file type and device number as well as its mode and ids, on the source and the destination, so device, FIFO and socket placeholders rerun silently, itemize `.D..t......` when only the time changed and are recreated as `cDc` when the device number changes, locally and on a pull, as upstream does; a local copy no longer drops a placeholder's record (#8251)
- A local `--write-batch -A` now carries each file's own ACL, named user and group entries and a directory's default ACL included, and names those ids as upstream does, so 3.5.1 replays it like its own batch; the batch used to carry only the ACL the mode implies (#8281)
- With oc as the receiver of an incremental-recursion `-A` transfer (the default for pulls), every file listed after the first directory now gets its own ACL; it used to keep only what its parent's default ACL gave it and the run still exited 0. An oc replay of an incremental batch is fixed the same way (#8281)
- A local `--write-batch -X` now carries each entry's xattrs, with values over 32 bytes after the entry's itemize bits as upstream writes them, so 3.5.1 and oc replay it like a 3.5.1 batch; it used to carry none. `--read-batch` now applies those long values, a directory's included, which it dropped even from 3.5.1's batches (#8288)
- A sender whose xattr read fails for a file now drops that file with upstream's `get_xattr_names`/`get_xattr_data` message and exits 23, and reads device and special-file xattrs only under `-D`, as 3.5.1 does (#8288)
- A local copy now reads each entry's ACL and xattrs once, while the directory is listed, as 3.5.1's file-list build does. A read failure drops that entry and exits 23, and `--delete` then skips deletion ("IO error encountered -- skipping file deletion"); it used to delete in that directory. Xattrs are read from a symlink itself, never its referent, matching 3.5.1's `lgetxattr` under `-L` (#8332)
- `--fake-super -A` now stores an `%aacl`/`%dacl` xattr only when the ACL differs from what the destination holds, and a fake-super sender (a local copy, or the client side of a push) sends only the source's stash, never its real ACL, as 3.5.1 does. A local copy of files with plain permission bits therefore writes no ACL xattrs, and a `--fake-super -A` push no longer carries real named ACL entries. `--copy-unsafe-links` without `-l` now copies an escaping link as its referent, operand or not, and a skipped non-regular entry prints only its `skipping non-regular file` notice, with no itemized row (#8332)
- A local copy now applies its `-M` options to the receiver half only, as 3.5.1's forked receiver does: the sender keeps the client's own options. `-d -M-r` no longer recurses, `-r -M--no-r` and `-r -M-R` send the tree as `-r` alone does, a `-M` exclude protects destination files from `--delete` without hiding source files, and under `-M--fake-super` the sender reads a source's real ACL and stat, not its `%aacl`/`%stat` record (#8365)
- A `--fake-super` receiver now stashes every received ACL in `%aacl`/`%dacl` instead of applying it, for directories, devices, specials and up-to-date files as well as transferred files, as 3.5.1 does. The stored access ACL also keeps a `group::` entry that differs from the mask; it used to be dropped when the ACL arrived over the wire (#8348)
- `--read-batch` replays batches of more than 1000 files recorded with incremental recursion, including 3.5.1's. It failed with "unexpected per-file NDX while fetching file-list segment", because the sub-lists of such a batch arrive among the file data (#8261)
- A local `--write-batch` now replays in upstream rsync as upstream's own batch does: each updated file carries its itemize bits (`>f.st......`, not `>f.........`) and the transfer root its `.d`/`cd` row; protocol 28-29 batches write the `io_error` word after the id lists and sum files with seeded MD4, where 3.5.1 aborted with "File-list index ... not in -1 - N"; the id lists name every owner and group; and an unreadable source directory sets `io_error` on the list it belongs to, so a replay no longer deletes inside it (#8266)
- Under incremental recursion a sender names each user and group once per transfer, as a file owner or in a named ACL entry, as 3.5.1 does; oc named a returning id again in every sub-list (#8274)
- A daemon sender that fails sends its cause and `rsync error:` trailer to the client ahead of `MSG_ERROR_EXIT`, naming the file module-relative with `(in MODULE)`, as upstream does (#8272)
- An inetd-mode daemon reads and writes the socket on stdin instead of writing to stdout, as upstream's `start_daemon(STDIN_FILENO, STDIN_FILENO)` does (#8272)
- A daemon receiver that fails, such as on a corrupt `--fake-super` record at the destination, sends its cause and `[generator]` trailer to the client, then closes the connection without reading the client's remaining data, so the client sees the same reset as from upstream (#8272)
- An inetd-mode daemon points stdout and stderr at `/dev/null` before it reads `rsyncd.conf`, so its config diagnostics no longer reach the descriptors inetd left, as upstream's `daemon_main()` does; a bad command-line option is still reported on stderr (#8272)

**Data integrity**
- A local copy with `--inplace --ignore-times` no longer empties a file that is source and destination at once: a hard link of the source, a destination that is a symlink to the source, or a file copied onto itself. Before, the data was lost in both places (exit 23, in v0.6.4 often exit 0). The file is no longer cut when it is opened, only at the end, so an interrupted `--inplace` copy also keeps the rest of the old file, as in rsync 3.5.2. **Difference from rsync 3.5.2:** with `--sparse` as well, rsync 3.5.2 loses everything past the first 256 KiB of such a file (exit 23); oc-rsync keeps it. (#9567)
- A local copy with `--sparse --no-whole-file --partial-dir` no longer leaves old bytes of an existing partial entry where the new file has zeros. Before, the file was wrong and the exit code was 0; oc-rsync v0.6.4 was not affected. (#9569)
- A local copy into a destination that is a symlink to a directory keeps the link and writes into that directory with `--insecure-links` too, as rsync 3.5.2 does. Before, the link was replaced by a new directory and the directory behind it got nothing, exit 0. On Windows this happened without the option: nothing was copied, exit 23. (#9574)
- **Difference from rsync 3.5.2:** a local copy with `--inplace --remove-source-files` keeps the source file, and its other names with `--hard-links`, when the final length of the destination file cannot be set. The destination then still ends with old data. rsync 3.5.2 removes the source. The message and exit code 23 are the same. (#9567)
- With `--inplace` the sender picks the same basis blocks as rsync 3.5.2: the block at the same offset, zero runs realigned onto a block boundary, and blocks the scan has passed left alone, so the delta is no larger than upstream's; the transferred file was already correct (#8405)
- On a push or pull, a weak-checksum collision skip that lands on the file's short final block now sends that block as literal data, as rsync 3.5.2 does; the transferred file was already correct (#8399)
- The delta sender opens each source file once and reads its matched blocks from that descriptor, as 3.5.1 does: a source renamed between oc's two opens could deliver a different file than the one scanned. It also fstats the descriptor, so a source swapped for a device is refused with exit 2 without `--copy-devices` (oc sent it as an empty file) and a failed fstat ends the transfer with exit 11 (#8291)
- Without `--perms`, a received file takes its mode from the delta basis the receiver opened, as 3.5.1's `dest_mode()` does: a `--partial-dir` file, a `--fuzzy` match or a `--compare-dest` / `--copy-dest` / `--link-dest` file lends its own permission bits. oc re-statted the destination name instead, so a new file took the umask-masked source mode (#8299)
- An rsh `--server` receiver reuses an up-to-date `--copy-dest` or `--link-dest` file as 3.5.1 does, copying or hard-linking it instead of receiving it again, and opens a `--compare-dest` / `--copy-dest` / `--link-dest` basis outside the destination at all; its Landlock sandbox now grants those directories read access (and link-source access for `--link-dest`), never the right to create or remove anything. A relative basis directory is anchored on the destination, as upstream's `check_alt_basis_dirs()` does, instead of on the server's working directory (#8326)
- An rsh `--server` receiver writes a `--backup-dir`, or uses an absolute `--partial-dir`, outside the destination as 3.5.1 does: the backup used to fail with `keep_backup failed: Permission denied` and leave the destination un-updated, and a partial file there was never consumed (#8326)
- Under `--whole-file`, and for an existing destination with a `--partial-dir` file, the receiver picks its basis as 3.5.1's generator does: a partial file wins over the destination, and a partial, `--fuzzy` or alt-dest basis is still chosen, named on the wire and opened under `--whole-file`, with no block sums. oc skipped the basis under `-W` and preferred the destination over a partial, so the file's mode and the generator's request bytes differed from 3.5.1 (#8325)
- A whole-file sender that follows symlinks (`-L`, `--copy-unsafe-links`) on a remote-shell push or pull opens files of 1 MiB or more through the sender's one open and fstat, as 3.5.1 does. The io_uring reader that served them reopened the path itself and skipped the device check, so a source swapped for a device was read until the file failed verification (exit 23) instead of being refused with exit 2 (#8296)
- `--delete-excluded` on a pull or push no longer deletes destination files that a receiver-side (`-r`) rule protects; the flag only turns un-modified include/exclude rules into sender-side ones when they are parsed, as upstream `exclude.c:1479` does (#8258)
- A local `--no-whole-file` delta sizes its block strong sums like upstream `sum_sizes_sqroot()` (2 bytes on the first pass for most files) instead of a fixed 16, checks each file with whole-file sums, and resends a file whose short sum matched the wrong block once with full sums, printing upstream wording such as `failed verification -- update discarded (will try again)`; `--stats` and the `-vv` lines count both passes as 3.5.1 does, and a discarded pass reads "discarded" under `--partial` and `--partial-dir` too (#8265)
- `--delete -x` no longer deletes inside a destination directory that sits on another filesystem; like upstream `generator.c:316-326`, a directory on a device no top directory lives on is not scanned, on local copies and on transfers (#8267)
- `--relative --no-implied-dirs` no longer replaces a destination parent that is a symlink leading out of the destination, on a pull or a push: the receiver leaves every implied parent the sender flags alone, as 3.5.1 does (`generator.c:1640`, `:1811`, `:2586`), so it is neither created, listed, named by `-v`, itemized nor re-timed; an entry below an unusable parent is reported (`recv_generator: failed to stat`, `recv_generator: mkdir ... failed`) and the run exits 23. A local copy reports the same lines per entry instead of aborting (#8270)
- A directory the receiver cannot create is reported and skipped, as 3.5.1 does (`generator.c:1873-1887`): every mkdir failure, not only EACCES, prints `recv_generator: mkdir "..." failed: <strerror> (<errno>)` and `*** Skipping any contents from this failed directory ***` once, nothing below it is attempted, and the run carries on to exit 23. Before, `--no-inc-recursive` pulls and pushes aborted with exit 3, incremental ones exited 23 with no message, a `--relative` parent below the failed directory was reported a second time, and a local copy printed its own `failed to create directory` or `failed to inspect destination directory` text. A local `-rR --no-implied-dirs` directory operand below a symlinked parent no longer aborts with `cannot replace non-directory destination with directory` (#8273)
- A confinement refusal (a symlink or `..` leading out of the destination) is reported as `Too many levels of symbolic links (40)`, as 3.5.1 does (`syscall.c:2920-2931`), not as `Invalid cross-device link (18)`. Linux `openat2(RESOLVE_BENEATH)` and the sandbox walk still use EXDEV internally; only the reported stat and mkdir lines change (#8286)
- A local `--no-whole-file` delta hashes blocks with the checksum upstream negotiates (xxh128, or the `--checksum-choice` transfer component), seeded like `get_checksum2()`, instead of a fixed unseeded MD4; `--debug=nstr` names that checksum, including a split `a,b` choice (#8246)
- An INC_RECURSE sender that fails to read a directory mid-transfer now reports it in that sub-list's trailer, so `--delete` stops at the same directory as with an upstream sender (#8282)
- Directories read on demand by the INC_RECURSE sender honour every ancestor's dir-merge filter file, not only their own (#8282)
- A pushing client's `--stats` "Number of files" counts every INC_RECURSE sub-list it sent (#8282)
- The sender prints rsync 3.5.1's `--debug=FILTER2` scope trace, `pushing local filters for DIR/` for each directory it enters and `popping local filters` for each per-dir merge scope it leaves; the INC_RECURSE sender now pushes the transfer root's scope once and keeps it, as 3.5.1 does, instead of popping and re-pushing it (#8347)
- A disk error on one file (`ENOSPC`, a failed open, backup or `--append-verify` prefix) drains that file's queued data before reporting it, so a daemon worker no longer deadlocks its network thread and a QUIC push no longer stalls into a timeout, as upstream's `discard_receive_data()` does (`receiver.c:1254-1261`) (#8229)
- `--remove-source-files` over a remote shell or a daemon now removes every source rsync 3.5.2 removes, not only the files whose data was sent: files, symlinks and FIFOs already in place, symlinks and FIFOs the receiving side makes, and files found in a `--link-dest`, `--copy-dest` or `--compare-dest` directory. `--remove-sent-files` keeps its narrower upstream meaning (#8705)
- `--remove-source-files --delay-updates` no longer lets the sender delete a source whose staged copy failed its final rename; the confirmation is sent only after the rename lands, as upstream does (#8232)
- The network receiver creates the `--partial-dir` / `--delay-updates` staging directory 0700, as upstream `handle_partial_dir()` does, instead of 0777 less the umask; an existing staging directory keeps its mode (#8304)
- A received file whose `close()` fails (where NFS-like filesystems report a failed write) now aborts with exit 11 and upstream's `close failed on` message instead of being committed (#8232)
- An INC_RECURSE sender no longer mis-segments directories whose names are not valid UTF-8; an upstream receiver aborted with "invalid path from sender" (exit 4) (#8236)
- `--inplace --sparse` local copies could write wrong content after a block ending in zeros (#7983); a related io_uring relative-seek defect is fixed and the network receiver is pinned unaffected (#7984)
- Multi-source `--delete` no longer removes files an earlier source just copied (#7765)
- A local copy whose source shrinks or grows mid-read is diagnosed or redone, never committed short (#7403, #7472, #7706, #7751, #7710)
- Read the basis through windowed I/O to survive concurrent truncation (#7052)
- Poison the file checksum after a source read error (#6948)
- Never truncate the target under `--write-devices` (#6834, #7583, #7796)
- Recover the phase-2 verify redo over a daemon transport, against the retained basis (#7221, #7234, #7235)
- Keep `--partial` from committing a matched-only temp (#7261)
- Carry hard links through `--write-batch` and `--read-batch`, in upstream's member order (#7596, #7928, #7959)
- Skip the delayed rename when the backup fails (#7531)
- A root network receiver keeps non-`user.*` xattrs such as `security.*` and `trusted.*` (#8004)
- Non-UTF-8 names stay byte-exact on the network receiver (#8034)

**Upstream testsuite divergences**
- Backup error naming, directory crtimes, macOS set-group-ID, the sender scan anchor, trailing `/.` handling, cleared `dir_flist` slots and upstream error wording (#7635, #7641, #7642, #7646, #7647, #7652, #7654, #7655, #7656, #7658)

**Interop**
- A remote shell that dies before the protocol handshake exits 12 with upstream's message in either ordering; a failed version write exited 5 (#8283)
- A failed pull reports from the process upstream would: `[Receiver]` before the file list is in, then the receiver and the generator, each with its own byte count. A daemon pull exits by error class (end of stream 12, reset socket 10, `--timeout` 30, an uncreatable destination root 11 with upstream's `mkdir ... failed` line) instead of 23 (#8287)
- A run the peer ends with `MSG_ERROR_EXIT` exits with the peer's code and prints no exit trailer of its own, as upstream; a `--log-file` run without `--info=stats` keeps it (#8298)
- `-z` with zlib or zlibx now cuts DEFLATED_DATA pieces where upstream's 16383-byte output buffer fills, instead of after every deflate call, so the token stream is framed exactly as 3.5.1 frames it; remaining size differences come from zlib-ng and are documented in docs/UPSTREAM_COMPARISON.md (#8315)
- Without incremental recursion the receiver ends its request phase with `NDX_DONE` as soon as the last request is out, as upstream does, instead of after every reply; a push that redoes a file with a new hard-link follower no longer desyncs (#8295)
- The receiver ends the redo and delay phases as upstream does: once the sender has ended the request phase, without waiting for each answer, and `--delay-updates` holds back only the delay phase. `NDX_DEL_STATS` follows the delay phase's `NDX_DONE`, and a late delete's counters wait for the sender's stats, so 3.5.1 sees the same bytes in the same order (#8295)
- A redo request carries the item flags upstream's generator gives it: `ITEM_IS_NEW` when the destination is still absent, the size and time report bits when it exists, instead of a bare `ITEM_TRANSFER` (#8295)
- A receiver refuses a peer file-list index that no live list owns, including one in an incremental-recursion sub-list it has already freed, with upstream's `File-list index %d not in %d - %d (read_ndx_and_attrs)` error and exit 2 (#8240)
- A `-m` push to an upstream daemon sends the filter list the receiver reads, so 3.5.1 no longer aborts with `buffer overflow: recv_rules` (#8232)
- A basis block matches every repeat of its content, as upstream does: repeated data (zero runs in sparse or VM images) went out as literals where upstream sends copy tokens, changing the wire and the `--stats` Literal/Matched split (#8009)
- Upstream clients pulling with `-H` under INC_RECURSE no longer abort on hard links that span directories (#7982)
- The entry after an abbreviated hard-link follower is encoded against the right previous entry (#7997)
- A block match with no basis file exits 2, and a daemon stream closed mid-transfer exits 12, with upstream's messages (#8016)
- A connection reset before multiplexed I/O starts is upstream's `safe_read failed to read N bytes` and exit 12, not `read error` and exit 10 (#8302)
- A daemon connection that fails reports each address as upstream's `failed to connect to HOST (ADDR)` from the dialling process, an unresolvable host as `getaddrinfo: HOST PORT: ...`, and a `--contimeout` expiry with the trailer alone (#8295)
- An out-of-range block index in a delta stream, live or replayed with `--read-batch`, exits 2 with upstream's `Invalid block index` message (#8237)
- The receiver resolves block-match tokens through the sum head the sender echoed, as upstream does, so a match against a basis it could not open ends on `got a block match with no basis file` (#8237)
- A sender refuses a peer file-list index that no live list owns with upstream's `File-list index %d not in %d - %d` error and exit 2, for itemize-only items as well as transfer requests (#8237)
- A sender sends its closing `MSG_IO_ERROR` before the `send files finished` and `total:` lines, in upstream's order (#8237)
- `--remove-source-files` under incremental recursion unlinks every confirmed source and exits 0; a peer `MSG_SUCCESS` naming a gap, freed or out-of-range index is refused with exit 2 instead of unlinking another file (#8237)
- `--stop-at` and `--stop-after` are no longer forwarded to the server (#8001)
- `--stats` file list times reach upstream clients (#7986)
- Cap the `v` letters in the server flag string at nine, as upstream `server_options()` does (#8037)
- Honour `-B` / `--block-size` on every wire transport (#7301)
- Send the server exit code via `MSG_ERROR_EXIT` and honour the peer's (#7609, #6935)
- Surface `MSG_NO_SEND`, and tolerate an out-of-order decline (#7371, #7869)
- Frame server warnings and errors to the peer, and have an rsh `--server` receiver or sender forward a peer `MSG_INFO`, `MSG_ERROR`, `MSG_ERROR_XFER` or `MSG_WARNING` to the client as a frame instead of writing it raw to the protocol stream (#7366, #6940, #6951, #6960, #8232)
- Peer frames follow upstream `read_a_msg()`: a text or `MSG_DELETED` frame of `BIGPATHBUFLEN` (5120) bytes or more ends the transfer with `multiplexing overflow`, and a `MSG_LOG`, `MSG_CLIENT`, `MSG_ERROR_SOCKET` or `MSG_ERROR_UTF8` frame is an `invalid multi-message`, both with exit 12 (#8232)
- A daemon `MSG_IO_TIMEOUT` of 0 no longer disables `--timeout` (CVE-2026-70462, #7347)
- Protocol 28 and 29 fixes: sort order, keep-alive frames, filter rules and `RERR_PROTOCOL` exits (#6974, #7771, #7974, #7979, #7988)
- Match upstream checksum and compression negotiation, including unknown names (#7048, #7114, #6894, #6939)
- Preserve non-UTF-8 bytes through operands, filter rules and `--files-from` (#7169, #7178, #7196, #7198)
- Match upstream `--iconv` file-list order on pulls, and skip unconvertible operands (#7961, #7867)
- Stop sender hangs on per-file errors and after an empty file list (#6945, #6955)
- Write the pending token run before literals in the zlib and lz4 encoders (#7434, #7436)
- Gate the end-of-flist `io_error` on both encodings, fold and order `io_error` like `cleanup.c`, and carry `--ignore-errors` to local transfers (#7300, #7302, #7309, #7326, #7359, #7363, #7414)
- Ignore hardlink wire flags without `-H` (#7842, #7854)
- Render the info channel byte-faithfully (#7864)
- Treat a trailing `..` operand as a DOTDIR, keep the `--relative` pivot on module operands, and keep the leading slash for a module rooted at `/` (#7707, #7709, #7714, #7728)
- Frame server `-vv` notices and the sender's match-totals line as `MSG_INFO` (#7780, #7923)
- End a filter-file record at a carriage return, and word the file-name overflow refusal as upstream does (#7708, #7712, #7713)
- A sender `NDX_DONE` ends the phase as upstream `recv_files()` does, instead of an exit 23 (#8075)
- Forward `--files-from` names unmultiplexed below protocol 31, and read protocol 30 names unframed on the sender (#7100, #8048)
- Match the basis's short final block on the sender and in local copies (#7238, #7244)
- MD5 block sums with a checksum seed of 0 hash the data only, and the zlib token offset advances by protocol version (#6895, #7093)
- Build the server argument string as upstream `server_options()` does: flag-letter order, sender-role gating, `--protocol=N`, secluded-args flags and `--iconv`, no `--munge-links`, explicit `-r` and no compact `d` under `--files-from`, the `--ignore-missing-args` direction, `--no-W` for an in-place sparse push, and option values escaped and split like `safe_arg()`, so spaces, quotes, wildcards and `~/` paths in `--backup-dir`, `--partial-dir`, `--usermap`, `-M` and similar reach the server intact (#6857, #6887, #6979, #6880, #6881, #6926, #6927, #6938, #7085, #8232)
- Advertise capabilities as upstream does: server symlink-times and iconv from its own capability, INC_RECURSE only with recursion, and the daemon client's own version, subprotocol and digests in its greeting (#6847, #6984, #7005, #6986)
- Print `Server list:` and `Client list:` on a negotiation failure (#7059)
- File-list fidelity: pace INC_RECURSE sub-lists against receiver progress, keep duplicate sender directories with `FLAG_DUPLICATE`, merge `TOP_DIR` into a surviving duplicate, and emit the leading `./` transfer-root entry in position (#6976, #7098, #6844, #7223)
- Decode hard-link follower echoes with the transfer loop's NDX state, and group hard-linked non-regular files below protocol 30 (#8050, #8052)
- Keep one zstd decoder across INC_RECURSE sub-lists (#8094)
- Flush the file list once, after the id lists and the end marker, as upstream `send_file_list()` does (#8206)

**Remote pulls and pushes**
- At protocol 30 and later, a push, pull or daemon transfer into an oc-rsync receiver no longer ends with exit 11 and the files after it missing when the sender cannot open a file that follows one of 64 KiB or more; the file is skipped, all others are copied and the run exits 23, as rsync 3.5.2 does (#9251)
- A push to an oc-rsync server no longer ends with exit 11 and nothing transferred when the sender cannot open a source file while the server awaits the echo of an itemized entry that is not transferred (`-ai`, `-vv` and above); the file is skipped and the run exits 23, as rsync 3.5.2 does (#8398)
- SIGINT, SIGTERM or SIGHUP now stops a transfer whose writer is blocked on a peer that stopped reading, with exit 20 and "received SIGINT, SIGTERM, or SIGHUP" as in rsync 3.5.2; a push client or a pulled-from server used to keep waiting until SIGKILL (#8404)
- A push client stopped by SIGINT, SIGTERM or SIGHUP now ends on rsync's bare `received SIGINT, SIGTERM, or SIGHUP (code 20)` line, without the `transfer failed: ` prefix (#8404)
- A dry-run push to a daemon that refuses its destination now exits with the daemon's code instead of 0, as rsync 3.5.2 does (#8404)
- A pull or push now vets its destination in rsync 3.5.2's order, under -n too: a lone file whose parent cannot be entered stops with `change_dir#3 "<dir>" failed` and exit code 3 instead of a mkstemp error and exit 23, and --mkpath reports its failed mkdir (exit 11) before the stat refusal (#8404)
- A pull or push whose destination cannot be statted for a reason other than a missing path (for example a path through a file) now stops with `ERROR: cannot stat destination "<dest>/": <error>` and exit code 3 before transferring anything, as rsync 3.5.2 does (#8404)
- A client that aborts on its own error now prints that error on its own line, then rsync's `rsync error: <description> (code N)` trailer, instead of `transfer failed: <error>` folded into the trailer; a refused filter rule now prints its message above the code-1 trailer, as rsync 3.5.2 does (#8404)
- A pull or push whose write to its peer fails now reports rsync's `[sender] write error: <reason> (<errno>)` line (`[Receiver]` or `[generator]` for those roles) and exits 10, instead of a protocol data stream error with exit 12, as rsync 3.5.2 does (#8404)
- A receiving server run with `--timeout` (the server of a push) now checks for a keepalive after its first file-list entry and then every `allowed_lull * 5` entries, as rsync 3.5.2's generator does, so it flushes the first entry's record on its own as rsync does, and with `--delete-before` it sends rsync's empty `MSG_DATA` keepalive before the delete pass (#8707)
- A sending server run with `--timeout` (the server of a pull, and a daemon below protocol 31) now opens its output with rsync's empty `MSG_DATA` keepalive, as rsync 3.5.2 does (#8409)
- `--parallel-delta` (then named `--parallel-delta-scan`) now engages on remote-shell (ssh) pushes; the flag was accepted and silently ignored there (#8263)
- A pull or push of a tree deeper than 1023 levels stops where rsync 3.5.1 stops, at its secure-walk depth (`syscall.c:2940` `DS_MAXDEPTH`): the sender refuses the 1024th level with `opendir ... failed: Cannot allocate memory (12)`, and under `-L` the receiver refuses a file or directory below 1024 parents with `recv_generator: failed to stat` / `mkdir ... failed`, both exit 23. oc used to copy every level (#8269)
- An rsh `--server` now enforces `--timeout`: a client that goes silent ends the server with `[sender]`/`[Receiver] io timeout after N seconds -- exiting` and exit 30, where it used to wait forever. Its stdio is polled as upstream's `perform_io()` polls it (`io.c:229-268` `check_timeout()`) (#8306)
- An oc sender frames its output as rsync 3.5.1 does: buffered output goes out when a write does not fit, when the sender is about to wait for input, or at upstream's explicit flushes (`io.c:766-768`, `main.c:1005-1011`), no longer after every file and `NDX_DONE` echo. Its frames, and so its `Total bytes sent`, now equal 3.5.1's (#8306)
- A remote shell killed by a signal before the handshake exits 12 like upstream, not 16 (#8231)
- Apply receiver options on remote pulls: `--link-dest`, `--backup-dir`, `--chmod`, `--ignore-existing`, `--temp-dir`, `--omit-dir-times`, `-J`, `-E`, `--mkpath` (#6792, #6794, #6798, #6799, #6805, #6810, #6811, #6820)
- Remote output fidelity: `--progress`, `-v` / `-vi` names, banners, `--stats` breakdown and dry-run itemize (#6786, #6789, #6791, #6793, #6802, #6814, #7062, #7172)
- Preserve mtime on remote `--sparse`, and apply `dest_mode` without `-p` (#6803, #6804)
- Apply `--chmod` on the sender for pushes (#6807)
- Honour `-O`, `-J` and `-C` in the server argument decoder (#7183, #7195)
- Honour `--modify-window` in the `--update` skip (#7112)
- A remote push names each entry once, lists its directories, and reports module-relative `created directory` lines and per-file progress sizes like upstream (#8008)
- A remote-shell server sender honours `--copy-unsafe-links` (#8032)
- The server sets its stderr blocking after protocol setup, as upstream `start_server()` does (`main.c:1356-1364`) (#8224)
- Itemize rows on remote transfers match upstream: the transfer root from its pre-mkdir stat, one deletion line under `-vi`, atime changes, metadata-only rows forwarded to a pushing client, replaced and mtime-only symlinks, the `=>` hard-link leader, up-to-date hard-link followers, `?` for a pre-29 peer, created directories on a push, specials in file-list order, the root `./` row, the sending-flist banner, restored itemize flags, the xattr bit on a push, and dry-run rows and counts (#6790, #6813, #6912, #6996, #7043, #7058, #7037, #7111, #6969, #7076, #6920, #6922, #7047, #7039, #6983, #7020, #7119, #6952)
- Verbose remote output matches upstream: no sender file-list debug lines on a push, log-file-only banners kept off stdout, forwarded errors printed once, unquoted paths in sender diagnostics, the hard-link leader in `%L` on a pull, and daemon paths relative to the module root, including `--relative` operands (#6806, #6977, #7022, #7024, #7063, #6942, #6954, #7698, #7700)
- `--files-from` subdirectory entries are accepted on a daemon pull, and implied parent directories follow symlinks and are not filtered (#6801, #6972, #6975)
- Keep the `/./` pivot in embedded `ssh://` URL paths, and pass the login to ssh as `-l user` (#6800, #6859)
- Partial and redo handling: a `--partial-dir` resume is relocated on interrupt, a verify failure keeps the temp mtime unless aborted and is reported as upstream does, sparse is off during an append redo, and an in-place redo skips the backup (#6815, #7120, #6853, #7236, #7097, #6934)
- Honour shutdown signals on network transfers (#6961)
- The receiver gates its quick check on `--ignore-times`, applies the client's command-line filter rules, keeps an existing destination's mode on in-place writes, and exits `RERR_FILEIO` on a sender `fstat` failure and `RERR_UNSUPPORTED` on an unsafe sender path name (#7004, #7013, #7258, #7106, #6849)
- Network backups follow upstream: rename is preferred, extraneous files are backed up before the delete pass unlinks them, `--omit-dir-times` is implied and `--backup-dir` attributes are inherited, and backup parents clear obstructions (#6941, #6854, #7115, #7152)

**Daemon**
- A daemon run over a remote shell shows the peer exactly as the environment named it, `fe80::1%eth0` or `010.1.2.3`, in `RSYNC_HOST_ADDR` and its log lines, as rsync 3.5.2 does (#8400)
- `hosts allow` / `hosts deny` hostname rules skip a forward-DNS IPv6 record scoped to another interface than the peer's, as rsync 3.5.2 does (#8400)
- A fatal `-M` filter option - an `--exclude-from`, `--include-from` or `merge` file the daemon cannot open, or a malformed rule - ends the daemon session without a message, logging the reason, so the client exits 12 like upstream instead of 4 (#8231)
- Itemize a directory before deleting in it under `--delete`, and after the `--delete-before` pass, so the log carries upstream's `.d..t......` rows (#8226)
- The daemon log holds each diagnostic and per-file row before the client sees the transfer end, as upstream's `rwrite()` writes it ahead of the frame (#8217)
- Resolve module identity before `chroot`, so chrooted modules no longer fail with `invalid uid nobody` (#7585)
- Honour a client's `--timeout`, `--partial-dir`, `--backup-dir`, `--max-size` and `--min-size` (#7584, #7498, #7501, #7577, #7449)
- `rsyncd.conf` parser parity: section names, repeated directives, `%ENV%` expansion, and upstream's copy-at-creation model for module defaults, `&merge` and `&include` (#6924, #6930, #6933, #7088, #7519, #8000, #8013)
- Exit 4 on a refused option (#7563, #7587)
- Linger before closing a refused connection (#7457)
- Match upstream log lines for connections, auth, requests and per-file transfers (#7060, #7697, #7936, #7395)
- An unopenable motd or lock file no longer stops the daemon (#7670)
- A relative module path is resolved instead of refused (#7669)
- The PROXY header parse no longer consumes the greeting behind it (#7686)
- Collapse `..` in client paths instead of refusing (#7343)
- Keep a dead name converter apart from an unknown name (#7629)
- Run `post-xfer exec` on abort paths (#6878)
- Drop privileges before `@RSYNCD: OK` (#6888)
- Match `@group` auth against the user's groups, including Windows local groups (#7086, #7190)
- Keep the trailing slash that marks a directory destination (#7411)
- Probe `nobody` then `nogroup` for the default group, and root Landlock at the destination's directory (#7342, #7316)
- Frame a post-OK argument rejection as a multiplex error, and route `--early-input` to the early-exec hook (#7466, #7471)
- Honour the server options the daemon parser dropped, including `--only-write-batch` (#7532, #7559)
- Mirror upstream `daemon_usage` in `--daemon --help` (#7444)
- A daemon sender falls back to the confined walk when `openat2` returns `EAGAIN`, instead of failing an open on a busy host (#8029)
- Enter the module root before dropping privileges, so a module below a directory the daemon user cannot search is served (#8079)
- Check module settings when a client selects the module, as upstream does, instead of refusing them at startup (#8082)
- Report a failed `pre-xfer exec`, and `--early-input` and argument read errors, as upstream does (#8073, #8076)
- Render `%u`, `%n`, `%L`, `%U`, `%G`, `%M` and `%B` in per-file transfer log lines (#8058, #8059)
- Under `daemon-seccomp`, the worker filter admits `getgroups`, so a chown to a supplementary group is no longer skipped silently (#8201)
- Inherit global `auth users` as a per-module default, treat a negative `max connections` as a disabled module, and read an empty `hosts allow` as no list (#6825, #6929, #7685)
- Reject a non-greeting first line, negotiate the auth digest on the server, refuse an empty digest list, and stop counting the `-e` capability `v` as a client `-v` (#6928, #6971, #6981, #7241)
- Report refused files on a module push (#6963)
- Open the daemon-wide log from the global `log file`, log refusals in upstream's words, open operator path parameters verbatim, and log the banner before readiness (#7677, #7679, #7680)

**Filters**
- A local `--delete-excluded` copy no longer deletes destination files a receiver-side exclude protects: `--filter='-r *.keep' --delete-excluded` now keeps `*.keep`, as rsync 3.5.1 does. `--delete-excluded` takes effect when a rule is parsed, by making an unsided include/exclude sender-side (`exclude.c:1479-1481`), not by overriding every exclude while matching (#8277)
- The `/` filter modifier now matches a rule against the absolute path, the transferring side's current directory joined to the name, as rsync 3.5.1 does (`exclude.c:1022-1027`). oc read `-/ pat` as `- /pat`, a transfer-root anchor. A daemon strips its module directory first, a merge rule's `/` and sides reach every rule its file holds (`exclude.c:1229, 1261`), and a rule naming both sides now crosses the wire (`exclude.c:1904-1914`) (#8277)
- `--delete` no longer removes files a filter protects when it deletes the directory that holds them. Each child of an extraneous directory meets the filters on its own, and a protected one keeps the directory, which rsync 3.5.1 reports as `cannot delete non-empty directory` (`delete.c:91-183`). oc removed the whole directory, protected files included (#8279)
- When `--delete` empties an extraneous directory, that directory's own per-directory merge files now take part in judging its children, as rsync 3.5.1 loads them with `push_local_filters()` (`delete.c:105`). A rule found only in such a file used to be ignored, so the files it protected were deleted (#8280)
- A local copy matches filter rules through the same wildmatch port as network transfers, so it accepts every pattern upstream accepts: an unclosed `[` no longer fails the run but matches nothing, as in `lib/wildmatch.c`, and the local copy's separate glob matcher is removed (#8277)
- A rule refused out of a per-directory merge file on a push ends the run with exit 1 and upstream's bare message, where the oc sender exited 11 inside a `transfer failed` wrapper (`exclude.c:133-137`), and `<rule from ...>` names a per-directory file by its absolute path, as upstream builds it (`exclude.c:756-775`) (#8239)
- The CVS ignore list a `C` rule stands for belongs to the transfer session, not the process: two daemon sessions served by one oc process (QUIC sessions share the daemon parent) each build it under their own first `C` rule, as two forked upstream daemon children do (`exclude.c:1489-1496`). A client shares its list with the per-directory merge files its own walk reads (#8271)
- A rule that names both sides (`-sr`, `:sr`) counts as side-specific, as upstream's `FILTRULES_SIDES` bits make it (`exclude.c:1423-1432, 1448`): a side-specific merge file refuses it, a `:sr` merge file refuses a sided rule inside it, `--delete-excluded` no longer turns it into a sender-only rule (`exclude.c:1479-1481`), and it crosses the wire as `-sr` (#8271)
- A merge file named inside another merge file opens from the current directory, as upstream's `parse_merge_name` resolves it (`exclude.c:696-745`), not from the naming file's directory, and a failure inside it is reported without a `failed to process merge file` wrapper (#8271)
- Every `C` rule matches one CVS ignore list built under the first `C` rule's flags, as upstream's `get_cvs_excludes` builds it once (`exclude.c:1489-1496`), so a later `-!C` no longer inverts the list a `-C` already chose (#8239)
- `-C`/`--cvs-exclude` adds its `:C` and `-C` rules after every other filter rule, as upstream's `send_filter_list` does (`exclude.c:1951-1954`), so `-C --filter=+_*.o` keeps `*.o` files (#8239)
- A merge-file rule with no pattern, such as a bare `exclude`, `hide`, `merge` or `-`, is refused with upstream's `unexpected end of filter rule` and exit 1 instead of becoming an empty-pattern rule or an `Unknown filter rule` (`exclude.c:1474-1476`); a word-split (`w`, `C`) file ends every rule at whitespace, so `exclude foo` there is refused too rather than glued into one rule (`exclude.c:1772`); and `dir-merge,C` with no name merges `.cvsignore` in per-directory files, as `:C` already did (`exclude.c:1553-1557`) (#8239)
- A rule that names a side (`S`, `H`, `P`, `R`, `s`, `r`, or a merge rule with them) inside a `:s`/`:r` merge file is refused with upstream's `specified-side merge file contains specified-side filter` and exit 1 on a push too, where the sender silently gave it the file's side; the message names the file and line instead of echoing the rule, and covers nested merge rules in local copies (`exclude.c:1447-1456`) (#8239)
- A merge rule's `e` modifier excludes the merge file's basename once, with none of the rule's modifiers, ahead of the rule and the rules it merges, as upstream's `parse_filter_str` does (`exclude.c:1558-1572`). A `+` naming the file inside it, or after a `:e` rule, no longer re-includes it; the exclude now uses the basename for `.e dir/file` too, and `.e`, `.n` and `.p` are accepted in per-directory files, where they were refused (#8239)
- The `C` modifier is accepted on non-merge rules (`-C`, `+C`, `-sC`, `-pC`, `-!C`, `-C pattern`) in `--filter`, merge files and per-directory files, as upstream's `parse_rule_tok` accepts it (`exclude.c:1402-1409, 1474`). Such a rule stands for the CVS ignore list under its own prefix and modifiers, so `+C` makes the list includes and `-sC` sender-only (`exclude.c:1263, 1595-1597`), and its own pattern is never matched (`exclude.c:1201-1206`). One builder now owns the list for every caller; an unreadable `$HOME/.cvsignore` is skipped as upstream skips it (#8239)
- Merge rules refuse `:-C`, `:C-`, `:--`, `:++` and `:+-` with upstream's `invalid modifier` error and exit 1, instead of accepting the first two and misreporting the rest. Modifier validity now comes from one table shared by the rule parsers, mirroring upstream's single modifier `switch` (`exclude.c:1365-1443`) (#8239)
- `--exclude='!'` and `--include='!'` empty the rule list while it is parsed instead of becoming a clear rule, so nothing is sent for them; a `--protocol=28` pull with such a rule no longer fails with `filter rules are too modern for remote rsync`, matching upstream's `parse_filter_str` (`exclude.c:1541-1551`) (#8239)
- Match patterns as bytes end to end (#7918)
- Match upstream for negated dir-only and long-star `***` rules (#7987)
- Keep `/***` reach under a negated rule (#7907)
- Match modifiers and keywords case-sensitively, and reject invalid ones (#7361, #7375, #7378, #7379, #7380)
- Fix dir-merge `/` anchoring and name parsing (#7805, #7810, #7816)
- Terminate a self-referential dir-merge (#7362)
- Evaluate deletion as one first-match-wins pass, and protect backup-suffix files (#6896, #7107)
- Stop trimming whitespace off filter-file rules (#7699, #7705)
- Match non-wild patterns literally (#7171)
- Word filter-rule parse errors as upstream does (#7938)
- Accept the `x` modifier where upstream does, send a clear rule as one byte, and collapse `..` in merge-file names (#7288, #7372, #7373, #7374, #7376)
- Bracket case folding, clear-list token boundaries, bracket-slash rules and sided merge files match upstream (#7292, #7298, #7383, #7830)
- Perishable rules below protocol 30, `--delete-excluded` in the server parse, and an unsided clear on the receiver (#7381, #7382, #7811)
- Tolerate malformed-bracket patterns, honour the source position between global rules and dir-merge, honour modifiers on a plain merge, re-derive CVS `C` flags on wire decode, keep `#` tokens in `.cvsignore`, and reject the `C` modifier where upstream does (#6830, #6908, #6925, #7182, #7079, #7078, #7313)
- Filter diagnostics follow upstream's provenance funnel: the `FILTER2` trace, an operator-named merge file by path and line, an over-long rule discarded, and the `:e` self-exclude registered at parse time (#7663, #7671, #7672, #7673, #7674, #7676, #7678)
- Implied-include backslash matching follows upstream wildmatch, and the receiver honours a daemon filter clear (#7739, #7735)

**Local copy and receiver**
- A local `--relative` operand such as `src/./f` no longer overwrites the destination root timestamp, and no longer fails with `EPERM` when the receiver does not own that root; only a remainder beginning with `./` stamps it, as upstream does (#8233)
- A destination swapped for a symlink after the receiver entered it no longer redirects the rest of the transfer: temp-file creates, stats, directory touch-ups and the default-ACL read all resolve beneath the entered directory, as upstream's `fchdir()` guarantees, so the run exits 0 instead of reporting the source as vanished (24) or failing to inspect its temp files (23) (#8233)
- An interrupted local `--partial` or `--partial-dir` copy no longer replaces an existing destination with an empty temp: the temp is promoted only once literal data reached it, and is otherwise unlinked, as upstream gates on `cleanup_got_literal` (#8233)
- A daemon receiver now refuses a pushed symlink, device, FIFO, socket or hard-link follower that the module's filter excludes, with upstream's `daemon refused to receive file` line and exit 23, instead of creating it; only regular files and directories were checked before (#8233)
- Every cross-filesystem rename fallback - the local-copy commit, the `--partial-dir` retention and the `--backup` copy tier - now copies through the same confined resolver as the rename it replaces, clears a symlink planted at the target instead of writing through it, and syncs the copy under `--fsync`, as upstream's `robust_rename()`/`copy_file()` do (#8233)
- A push or other non-daemon network sender now resolves `--files-from` entries through upstream's trusted-owner walk - the file-list stat, the directory scan and the content open - so an entry below a symlink owned by another user is refused with `link_stat ... failed` and exit 23 instead of being sent (#8233)
- Honour `--force` when a directory stands where a file must go, and remove obstacles before creating nodes (#7625, #7602, #7701)
- Never block opening a FIFO as a delta basis (#7594)
- Apply ownership, timestamps, mode and ACLs to copy-tier backups (#7622, #7825)
- Honour `--delay-updates` staging and ordering (#7475, #7476, #7271)
- `--backup` no longer overrides the quick check (#7364)
- `--preallocate` with `--sparse` keeps the reserved extent (#7429, #6828)
- `--compare-dest` clears a destination its basis makes redundant (#7464)
- Report a refused `--remove-source-files` unlink (#7576, #7581)
- Copy a backup across filesystems when rename fails (#6831)
- Copy across filesystems when a `--temp-dir` commit rename hits `EXDEV`, and admit `--temp-dir` to a `--server` receiver's Landlock allowlist (#7995)
- Reuse a matching FIFO, socket or device node in place and itemize a metadata-only change as `.S` / `.D` (#7966)
- Report failed special, symlink and hard-link creation, and generator-side attribute failures, with upstream's text and exit 23 (#7991, #7999, #8007)
- Gate the delete pass on a complete file list and on sender I/O errors (#7828, #7082)
- `--dry-run` no longer creates destination directories (#6947)
- Drive `--read-batch` through the real receiver, honouring `--delete`, `-b` and itemize; refuse a non-regular or unusable batch path (#7139, #7144, #7838, #7897, #7515, #7684)
- Batch files follow upstream: id-lists skipped under `--numeric-ids`, a compressed body with the `-z` flag, the host prefix stripped from the `.sh` destination, `write_arg` quoting, the trailer position, the real `sum_head`, the full stream-flags bitmap, and `--only-write-batch` never writes the destination (#6906, #6932, #6937, #7124, #6967, #6985, #7134, #6944, #6949)
- Local `--write-batch` encodes the flist the reader decodes (#7355)
- A local `--write-batch` below protocol 31 ends at the stats trailer, so upstream `--read-batch` accepts it (#8036)
- `--write-batch` records itemize flags for created and metadata-changed non-regular entries, so an upstream `--read-batch` replays them (#7929, #7957, #7970)
- Quote the injected `--filter` value in the batch replay script like upstream `write_arg()` (#7972)
- `--write-batch` and `--only-write-batch` create no batch files under `--dry-run`, as upstream does (#8250)
- The batch `.sh` here-doc spells each filter rule as upstream's `get_rule_prefix()` (`-r`/`+r` for `P`/`R`, dir-merge modifiers kept), and lists upstream's rule list at script time: no `-C` defaults, a clear empties it, `:e` becomes an exclude ahead of the merge (#8250)
- `--read-batch` reconciles options as upstream `check_batch_flags()` does: options a protocol-29/28 header cannot record keep the invocation's value, `-d` follows `-r` below 29, notices print under `--info=misc`, only the destination is checked for a host; `--write-batch` with `--only-write-batch` is accepted (the later wins) and either with `--read-batch` is refused with upstream's text (#8250)
- `--write-batch` creates the `.sh` and batch file up front and writes the script at protocol setup, so a failed run keeps it (open errors exit 3 and 11 as upstream); the `.sh` argv is byte-exact (non-UTF-8 kept, `--files-from` operands elided); remote batches record `--iconv` in the header (#8250)
- A batch filter rule containing a newline is refused as upstream does, leaving its partial `.sh`; batch open errors name the file through upstream's `full_fname()`; local batches record CF_ID0_NAMES; `--read-batch --inplace` rewrites the destination in place (#8250)
- Under `--delete-excluded`, only filter rules given after the option carry the `s` modifier on the wire and in the batch `.sh`, as upstream parses them (#8250)
- Resolve a relative `--temp-dir` against the destination (#7397)
- Keep an absolute `--partial-dir` through the delayed sweep, clear a non-directory at its name, reuse its leaf as a basis, and stage a resume in place (#7499, #7500, #7556, #7557, #7599, #7868)
- Recover a read-only in-place destination (#7485)
- Report a failed metadata apply, name the failing commit operation, and abort with `RERR_FILEIO` when a backup cannot be placed (#7506, #7552, #7582)
- Gate device creation on `am_root`, and follow a symlinked DOTDIR directory (#7513, #7510, #7516)
- `--no-whole-file` reads the source in userspace, and `--no-zero-copy` reaches the content path (#7537, #7482)
- Skip a directory operand when directory transfer is off (#7627)
- Alt-dest fixes: non-directory arguments, hardlink notices, basis mtime comparison, and `--link-dest` fallback when a hard link is refused (#7327, #7435, #7451, #7458, #7479)
- `--safe-links` before the backup fast path, `--no-implied-dirs` through a destination symlink, and directory metadata after a partial `readdir` (#7356, #7461, #7521)
- Itemize the `-R` implied dot-dir root, report `skipping directory .` for a dropped one, and degrade the anonymous commit to a named temp where needed (#7505, #7225, #7478)
- Clearing a directory obstruction no longer depends on `--force` (#7416)
- TCP Fast Open no longer defeats the multi-address connect fallback (#7447)
- Warn on file-descriptor exhaustion from the confined walk, and name a failed `link_stat` operand by its absolute path (#7534, #7733)
- The io_uring data-write mover is gated on whole-file and reports short reads (#7749)
- Under `-L`, a symlink loop or unreadable referent is reported per entry instead of aborting the transfer (#8042)
- Operator paths under `/proc/self/fd` and `/dev/fd` resolve inside a user namespace, as upstream's walk allows (#8026)
- Paths through a search-only directory resolve: traversal-only directory descriptors are held open (#8070)
- Link a hard-linked special-file follower instead of creating a new node (#8051)
- Compare mtime nanoseconds exactly after a `-c` match (#8053)
- Skip `--append` files the destination already covers (#8055)
- Mirror upstream atime handling for an up-to-date file (#8089)
- `--dry-run` deletes nothing on the receiver, and an itemized pull deletion prints locally (#8095, #8099)
- Name an unreadable local-copy directory by its full path (#8098)
- A local copy that finishes with exit 23, 24 or 25 still prints its itemize rows, names and `--stats` totals before the exit trailer, as upstream's `cleanup.c` decides the code only after the transfer (#8222)
- Local-copy output follows upstream: `-R` implied parents in itemize and stats, the destination root not counted as created, the `-vv` `total:` line, `deleting %n` rows, multi-source and copy-contents order, no extra debug lines, deduplicated `--relative` operands, an atime-only `u` change, and zero literal and matched data under `--dry-run` (#7170, #7177, #7179, #7226, #7209, #7180, #7215, #7193, #7207, #6907, #7007)
- Local deletion and backup: a hard link is tried before renaming into `--backup`, directory contents are backed up under `--delete --backup`, owned read-only directories are made writable before their contents are deleted, and a swallowed `EACCES` exits 23 (#6858, #6911, #6877, #6910)
- The local-copy temp file is named `.name.XXXXXX` and capped by `MAXPATHLEN`, and its commit survives `EXDEV` and reparse points (#6852, #6905, #7159)
- A nested socket is skipped instead of failing the transfer (#7675)

**Permissions and metadata**
- `--fake-super` records `rsync.%stat` as upstream `set_stat_xattr()` does: for every received file, with ids 0 without `--owner`/`--group` and the mode from `dest_mode()` without `--perms`; a source's recorded `%stat` sets the real mode, and a redundant `%stat` is not stored (#8226, #8231)
- `--fake-super` on Linux stores a symlink as a placeholder file holding its target, and a fake-super sender reads the target back, so a pull no longer drops symlinks (#8231)
- `--fake-super` re-stats, chmods and writes `%stat` through a held `O_NOFOLLOW` descriptor, and creates device and special placeholders beneath the confined parent (#8231)
- A `--fake-super` source whose `%stat` does not parse ends the run with code 11 and upstream's `Corrupt ... xattr attached to ...` message, and a `--fake-super -X` receive keeps the receiver's own `%stat` instead of removing it as an extraneous xattr (#8231)
- `--chmod` without `--perms`, symlink modes and directory modes follow upstream `dest_mode()` (#7748, #7755, #7760, #7766, #7773, #7774)
- Apply timestamps before chmod (#7832, #7087)
- Answer `am_root` from the process identity (#7574, #7562)
- Set xattrs on read-only files (#7083, #7274)
- Follow operator symlinks above the destination root (#7462, #7981)
- An installed name converter replaces the host database (#7360)
- Store the fake-super access ACL in upstream's condensed form (#7502)
- Record the `dest_mode()` mode, not the raw source mode, in the fake-super `%stat` xattr without `-p` (#7937)
- A macOS `clonefile` copy ends like a fresh write: unpreserved crtime, mtime and atime are reset through the pinned parent, `-X` drops the source's `rsync.%` names, and only `-A` brings the source ACL (#8215)
- Xattr handling follows upstream: `-XX` and xattr filters on the sender and the destination read, `user_only` in the generator diff, xattrs compared before a local `x` change is reported, and macOS provenance ignored (#6943, #6968, #6959, #6965, #7002)
- `--fake-super` uses the bare `rsync.` xattr name off Linux and applies to the client's own ssh or daemon role (#6845, #6879)
- Explicit chown, `--usermap` and `--groupmap` are gated by privilege, a chmod failure without `-p` or `-E` is ignored, and `-E` applies to up-to-date files (#6882, #6936, #6994)
- Port `rsync_acl_equal_enough`, set symlink crtimes on macOS, apply an incoming crtime of 0, capture the umask before the daemon sandbox, and apply the new-file `dest_mode()` rule when the destination is not a regular file (#7003, #7094, #7250, #7259, #7746)
- Resolve an inline file-list owner name as the entry is decoded (#7687)

**CLI and output**
- Under a UTF-8 locale the client prints valid UTF-8 file names raw, as rsync 3.5.2 does; invalid bytes and control characters are still escaped as `\#ooo` (#8397)
- The `-vv` `total:` line reports upstream's `hash_hits` and `false_alarms` for local copies, pushes and pulls; oc now replays upstream's own hash table for them (#8252)
- `--help` lists `--quic-cert` and `--quic-key`, and the environment reference documents `OC_RSYNC_QUIC_CC` and `OC_RSYNC_QUIC_WINDOW` (#8229)
- Honour `--` in server argv, and mirror upstream option parsing for `-M`, repeated options and popt arity (#7402, #7413, #7835, #7846, #7154, #7160)
- Match upstream `--out-format` codes and `--info` / `--debug` parsing (#6914, #6915, #6916, #7412, #7637)
- Latch the first error's exit code (#7768, #7871)
- `%C` renders the negotiated checksum, bytes/sec are raw under `--no-h`, the rate uses a whole-second span, and the `File list size` accounting matches upstream (#6829, #6832, #6899, #7046)
- Apply `--sockopts` before `connect(2)` and `listen(2)`, abort a multi-address connect at `--contimeout`, and tighten the proxy reply parser (#6863, #6865)
- Path escaping is byte-faithful on non-Unix, remote operands are classified one way everywhere, a missing feature is reported ahead of the `ssh://` and remote-shell conflict, `RSYNC_PROTECT_ARGS` is parsed with `atoi` semantics, and a bare local source implies `--list-only` (#7158, #7161, #7186, #7201, #7010)
- A failed `--server` Landlock install is reported instead of refusing the transfer (#7761)
- A transfer error exits 23 even when `--max-delete` also stopped deletions or a file vanished, matching upstream's exit-code precedence (#8218)
- Print the non-incremental `building file list ... done` banner (#7580)
- A local copy under `--progress` prints the file-list banner, `created directory` and directory names in upstream order (#7992)
- `--progress` flushes each progress line as upstream does, so a reader of a pipe or terminal sees an in-flight line when it is printed, not one tick later; `--outbuf=B` no longer holds finished-file lines (#8236)
- Honour `--port` on daemon transfers and take the `rsync://` host verbatim (#7456, #7431)
- Clear errors when `ssh://` or `quic://` is used without its feature, or `ssh://` with `--rsh` (#7175, #7181, #7166)
- Out-format width and `%%`, attribute-only change reporting, and the non-regular skip notice match upstream (#7344, #7353, #7400, #7401, #7407)
- `--iconv` with an unopenable charset exits 4 (#7311)
- `--chmod=a+s` sets both setuid and setgid (#7287)
- Print `skipping directory` at default verbosity (#7433)
- Exit `RERR_SOCKETIO` when `RSYNC_CONNECT_PROG` refuses a host, and let a connect program finish (#7437, #7470)
- Re-port `SHELL_CHARS` to 3.5.0 (#7399)
- Server argument decoding: `--log-file`, `--drop-D`, `--backup-dir` and `--temp-dir` (#7507, #7508, #7511)
- List a remote source under `--list-only` (#7509)
- Carry `--checksum-seed` as a signed int (#7561, #7606)
- `--list-only` no longer consults the destination (#8040)
- Count `--delete-missing-args` entries in `--stats` as upstream does (#8043)
- Show changed directories in local `-v` and `--out-format` output (#7946)
- A local copy reports every source it cannot open as `send_files failed to open`, then ends with upstream's `some files/attrs were not transferred (see previous errors)` or `some files vanished before they could be transferred` summary; before, only the first failure was printed and later ones were lost (#8228)
- A local copy whose source file cannot be opened still counts it in `--stats` as created and transferred, as upstream does (#8228)
- The summary speedup and the `--stats` seconds are grouped as upstream's `do_big_dnum` groups them: not at all under `--no-h`, and at every other level (#8392)
- A missing merge file named with a slash is reported by its cleaned, cwd-relative name on the client and the remote-shell server, as upstream's `parse_merge_name` does (#8392)

**Embedded SSH**
- `Host` pattern matching, `IdentitiesOnly`, `IdentityAgent`, tilde expansion, tokenising and first-obtained-wins precedence match OpenSSH (#7803, #7791, #7205, #7792, #7814, #7836, #7856)
- Forward remote stderr and itemize rows over embedded SSH (#7951, #7952)
- Read the remote exit status over embedded SSH and exit with the worse of the local and remote codes, so a remote rsync that is missing (127), partial (23) or killed fails the run as it does over the ssh binary (#8225)

**Windows**
- A Windows daemon whose config sets `uid`, `gid`, `daemon uid` or `daemon gid` refuses to start with a config error naming the directive, instead of warning and serving with the privileges it was told to drop (#8236)
- A Windows sender skips a cloud-files (OneDrive) placeholder, AF_UNIX socket, unclassifiable or other non-link reparse point with a `make_file failed` line naming the path and kind, and ends with exit 23; it was sent as a symlink with an empty target and was never hydrated (#8236)
- Compare the read-only bit, open directories for `--fsync`, honour `--one-file-system` across volumes, and warn when metadata cannot be applied (#7163, #7164, #7210, #7054)
- An auto-inherited (`AI`) Windows DACL is written unprotected, so the destination keeps inheriting from its parent like the source did; protected and POSIX-synthesised DACLs stay protected (#8214)
- Report the NTFS ACEs the rsync wire format cannot carry (#7267)
- A Windows local copy identifies hard-linked sources by file identity (`GetFileInformationByHandle`), so `-H` links them at the destination (#8387)
- A Windows network sender identifies hard-linked sources by file identity, so `-H` sends them as one group instead of as independent files (#8414)
- A full disk on a Windows receiver (`ERROR_DISK_FULL`) is now tested to end the copy with the line rsync under Cygwin prints, `write failed on ...: No space left on device (28)` (#8414)

**Output parity**
- A local copy's `sent`/`received` totals (`--stats`, `-v`, the log-file trailer) now count what 3.5.1's forked halves exchange on their socketpair - the file list in `readdir()` order, items, sum heads, block sums, tokens, whole-file sums, deletions and the frame headers - instead of literal data alone, matching 3.5.1 exactly on single-directory trees; deeper trees can differ by one 4-byte frame header per frame, as 3.5.1 itself does between runs (#8327)
- `--quiet` suppresses the client listing, itemize rows, stats, the daemon MOTD and the module listing (#8117, #8151); MOTD lines print once (#8161)
- The incremental file-list banner prints only under INC_RECURSE, and late itemized deletions print after the transfer rows on a pull (#8116, #8122)
- An rsh peer that dies mid-transfer, or a receiver EOF during the sender goodbye, prints upstream's whine with the byte count on its own line (#8150, #8163, #8164, #8115)
- A failed final rename, a dangling `-L` symlink and a missing trailing-slash operand report as upstream does (#8157, #8111, #8153)

**Deletion**
- Recorded `--delete-delay` victims run after an I/O error, and the late delete pass runs after the sender's final `NDX_DONE` (#8092, #8093)
- A server sender echoes `NDX_DEL_STATS` (#8112)
- A populated directory is kept under `--delete-missing-args` without `--delete` (#8162)
- A remote `--max-delete=0` transfer no longer exits 12: the server clamps the forwarded `-1` to 0 as upstream does (#8218)
- `--max-delete` caps the contents of a directory cleared to make room for an incoming file, sharing one run-wide budget and `Deletions stopped` warning with the delete sweeps (#8218)
- A local `--max-delete` cap no longer aborts the transfer (under `--delete-before` it stopped the run before anything was copied); the skipped total is reported once, a partial error (23) outranks the limit (25), and the trailer names `the --max-delete limit stopped deletions` (#8222)
- Under `--one-file-system`, clearing a directory obstacle for an incoming file keeps a mount point inside it instead of deleting into the mounted filesystem (#8222)
- A local copy whose source file cannot be opened no longer skips deletions already decided during the walk (`--delete`, `--delete-delay`), and `--delete-after` now honours a send error from any directory, matching upstream, where the sender reports it only after the send loop (#8228)
- A local source file or directory that vanishes mid-transfer no longer suppresses deletions at any `--delete` timing, and it is reported once instead of once per enclosing directory (#8228)
- A local `--delete` that cannot remove an entry inside a doomed directory (such as a busy mount point without `-x`) now prints `delete_file: rmdir(<name>) failed`, still deletes the entry's siblings and, under `--max-delete`, no longer aborts the transfer; `cannot delete non-empty directory` names the directory relative to the transfer, as upstream does (#8228)

**Incremental recursion**
- `--stats` "Number of files" on a pull counts every incremental-recursion sub-list (#8217)
- Skip `--existing`-missing directories without failing, drain hard-link echoes and itemize specials per sub-list, and keep directories when the sender reclaims a segment (#8107, #8129, #8166)
- A server receiver refuses a sub-list sent after the final file list was freed, exiting 2 with upstream's message; every 3.5.1 testsuite leg now has zero failures (#8193)

**Other**
- A directory mtime within `--modify-window` is not re-stamped (#8109)
- A `--server` process exits with its I/O-error code (#8110)
- A `--read-batch` from a newer protocol than oc-rsync supports or than `--protocol` is refused with exit 2 (#6843, #7149, #8152)
- `inplace_partial` stays negotiated on the sender (#8156)
- `--existing` and `--ignore-existing` apply to non-regular entries (#8168)
- `-z` is detected only in the server flag cluster, not inside an `-e` string (#8188)
- Public rustdoc no longer links private items in `batch`, `test-support` and `transfer`, so the strict "rustdoc links" job passes (#8276)
- `-c` with a `none` file checksum (`--checksum-choice=none` or `md5,none`) exits 4 with `Invalid checksum-choice for --checksum: none (0)` at the first regular file, as 3.5.1 does; it used MD4 and exited 0 (#8262)
- A network receiver replaces a file, FIFO or other non-directory standing where a transferred directory goes, backing it up under `--backup`, like 3.5.2; it used to stamp the directory's mode and time on it and exit 23 (#8401)
- A directory the receiver could not make is skipped by the final directory retouch, like 3.5.2's `FLAG_MISSING_DIR`; a file whose removal was refused keeps its own mode and time (#8401)
- Without incremental recursion or under `--delete-after`, a receiver makes a directory inside an existing one that lacks owner write permission, raising it first and restoring it afterwards like 3.5.2; it used to fail with `Permission denied` and exit 23 (#8401)
- `--only-write-batch` skips a source file the sender cannot open and exits 23 with the rest of the batch written, like 3.5.2, on a push and a pull; it used to stop with exit 11 (#8406)
- `--only-write-batch` over a remote shell itemizes directories, symlinks and every other entry that is not transferred, sends each file request with its real itemize flags, and records them in the batch, like 3.5.2; `-i` used to print bare `<f.........` rows for files only (#8406)
- A new device or special file is itemized to the peer with the flags rsync 3.5.2 sends: the record now carries the change bit as well (#8406)
- A push of many thousands of hard links to this server without incremental recursion no longer stalls: the receiver reads the sender's replies to its hard-link records as it goes (#8406)
- A pull tells the server about every itemized entry, not only the files it requests: directories, symlinks, special files, hard-linked files and attribute-only changes now appear in the server's log, and a batch written on a pull replays with all of its rows, as with rsync 3.5.2 (#8406)
- `--existing` with `-H` no longer hard-links a name that is missing at the destination to a member that exists there (#8408)
- `StrictHostKeyChecking accept-new` works as documented (#7783)
- The buffer pool's byte budget is released with an atomic decrement, so two concurrent releases no longer lose one and leave the pool refusing buffers it has room for (#7203)
- The block-match hash table grows with the basis file as upstream `match.c` sizes it, with 65,536 buckets as the floor rather than the ceiling, so lookups against a large basis stay flat; the wire is unchanged (#7790)
- With `OC_RSYNC_LAZY_FLIST`, a directory that vanishes before its sub-list is scanned is reported as `file has vanished` (exit 24) and sent as an empty sub-list instead of failing as an opendir error (#7947)
- Operator paths that name a pipe through `/dev/fd/N`, `/dev/std{in,out,err}` or `/proc/self/fd` open again, so process substitution works for `--log-file`, `--files-from` and a daemon `log file`, and `--read-batch` accepts a FIFO (#8015)
- A pull with incremental recursion no longer deadlocks under `--list-only`, `--dry-run` or `--only-write-batch` on a tree larger than the sender's 10,000-entry lookahead: those modes walk one sub-list at a time, as upstream's `generate_files()` does (#8041)
- An xattr request numbered below 1 is refused as a protocol error, as upstream `xattrs.c` does, and the wire decoders no longer crash or over-allocate on the malformed inputs the daily fuzz sweep found (#8199)
- With the opt-in `macos-kqueue` feature, the daemon's accept loop keeps serving after a failed `accept(2)` or `kevent(2)`, as upstream's `start_accept_loop()` does, instead of ending the daemon (#8300)
- `--list-only` on a push to an oc server or daemon prints the listing, rendered by the server's generator as upstream does; it printed nothing (#8308)
- The sender writes its file list in the order entries are found and sorts it afterwards, as upstream does, so name prefix compression and hard-link leader numbers match rsync's bytes on trees whose `readdir` order is not name order (#8309)
- The network receiver reports a failed hard link per file as `link ... => ... failed` and exits 23 instead of aborting, replaces an empty directory where a hard-link follower goes, words attribute failures as upstream does (`chgrp ... failed`, `failed to set times on`, `failed to set permissions on`), and prints `IO error encountered -- skipping file deletion` on pulls and local copies too (#8318)
- A push the client itself refuses (for example `-c --checksum-choice=none`, exit 4) keeps the client's exit code and message instead of the remote shell's later exit 12 (#8319)
- The daemon sets `SO_REUSEADDR` on Unix listeners only; on Windows the option let a second process bind a port that was already listening (#8340)
- Diagnostics now go to one live sink per session, written as they happen the way upstream's `rwrite()` does (`log.c:272-427`). Worker-thread trace and warning lines no longer arrive late or get lost. A push sender's `--debug` lines interleave with its `-v` names, and in a daemon serving concurrent QUIC sessions a session's rayon jobs log only into that session (#8363)
- A pulled file whose temp file cannot be created is no longer named in the `-v` listing; only its mkstemp error is printed, as upstream does (`receiver.c:1254-1264`) (#8363)
- A receiver now reports each file's success confirmation, verification warning and `--backup` notice in file order, as upstream does (`receiver.c:1345-1376`); confirmations used to go out ahead of the warnings between them (#8363)
- Fatal filter refusals print in upstream's two-line layout on the client, the remote-shell server and the daemon: the cause line, then the exit trailer tagged with the reporting role; rule-parse errors and unreadable filter files print as bare lines (#8393)
- A daemon opens a client's `-M` merge file through the ownership walk from the module root, as rsync 3.5.2 does: `..` and symlinks that leave the module are refused with `ELOOP`, symlinks inside it are followed, and a refusal names the sanitized path (#8394)
- A refused command line prints its cause on one line and the `syntax or usage error (code 1)` trailer on the next, as rsync 3.5.2's `option_error()` does. A value joined to a switch and a value-taking option that ends the command line print popt's lines (`--version=extra: option does not take an argument`, `--port: missing argument`), and mixing `--compare-dest`, `--copy-dest` and `--link-dest` prints `ERROR: the --link-dest option conflicts with the --compare-dest option`, naming the options in command-line order (#8916)
- The options popt converts to a number (`--port`, `--timeout`, `--contimeout`, `--protocol`, `--max-delete`, `--modify-window`/`-@`, `--compress-level`, `--compress-threads`, `--checksum-seed`) refuse a bad value with popt's lines, as rsync 3.5.2 does (`--port=abc: invalid numeric value`, `--port=99999999999: number too large or too small`, naming the value token when it is written apart from the option), and accept every spelling popt accepts: hex, octal, a leading sign or blank, and the empty string as 0. A `--port` outside 0-65535 is still refused, now with popt's overflow line (`--port=70000: number too large or too small`); rsync 3.5.2 accepts it, mapping a negative port to the default and letting getaddrinfo() keep the low 16 bits of a larger one (#8916)
- Word-split filter sources (the `w` and `C` modifiers, `.cvsignore`, `$CVSIGNORE`) are cut at C `isspace` characters only, as rsync 3.5.2 does (exclude.c:1249-1255, 1458-1462, 1772): a non-breaking space or another Unicode space stays inside the pattern.
- In a merge file read without prefixes (the `-`, `+` or `C` modifier), `!` and `clear` are literal patterns; only a bare `!` in a `C` file clears the list, as in rsync 3.5.2 (exclude.c:1273-1275, 1472-1473). A local copy no longer clears the list there, a top-level merge no longer refuses the file, and a `-C` push sends the `.cvsignore` rule as `:C`.
- `$HOME/.cvsignore` is read once per transfer through the same symlink-checked open as other merge files, as rsync 3.5.2's `get_cvs_excludes()` does (exclude.c:1494-1504, 1680-1684).
- A daemon whose `daemon uid` or `daemon gid` names an unknown account now starts, as rsync 3.5.2 does, and refuses every connection before the greeting: it logs `Invalid daemon gid: NAME` or `Invalid daemon uid: NAME` (gid checked first) to the daemon log and closes. This covers the listening daemon, inetd and a daemon run over a remote shell (`clientserver.c:1506-1532`). It used to fail at config load with exit 1.

### Removed

- Code no production path reached: the Windows Registered I/O socket primitives (`fast_io::iocp::rio`) and their `OC_RSYNC_WINDOWS_RIO` variable; the `adaptive-basis-dispatch` build feature, its `fast_io::adaptive_dispatch` module and its `OC_RSYNC_ADAPTIVE_BASIS_DISPATCH` variable; an unused parallel-prefetch copy of the local-copy directory planner; and two duplicate throughput-governor accessors. Builds that pass `--features adaptive-basis-dispatch` must drop it (#8909)
- The unreachable `transfer::receiver::IncrementalFileListReceiver` streaming file-list reader and its `ReceiverContext::incremental_file_list_receiver` constructor, which only tests used; every live receive path reads the list through `receive_file_list` (#8358)
- The unreachable `engine::AsyncBatchCopier` and its `RSYNC_MAX_CONCURRENT` environment read (#8236)
- The planned `--windows-acls`, `--audit-acls` and `--fail-on-windows-acl-loss` options from the man page and Windows ACL docs; the CLI never had them (#8236)
- rsyncd.conf parameters upstream rsync does not have, which a config now gets upstream's unknown-parameter handling for (logged and ignored): `bwlimit` (use the daemon's `--bwlimit`), `motd` (use `motd file`), `acceptor threads`, `rsync port` (use `port`), and `incoming-chmod` / `outgoing-chmod` (use `incoming chmod` / `outgoing chmod`) (#8087)
- The unused `OC_RSYNC_FALLBACK` hint (#7030) and the non-upstream per-directory filter alias (#6846)
- The unreachable reorder-buffer spill layer: the `OC_RSYNC_SPILL_*` environment variables, the `--spill-dir`, `--spill-threshold-bytes` and `--no-spill` options and the `spill-compression` build feature (#8197)
- The `RSYNC_SKIP_COMPRESS` environment fallback; like upstream, only `--skip-compress` sets the list (#8197)
- Exit code 6 ("daemon unable to append to log-file"), which upstream does not define; a raw exit 6 renders as upstream's "unexplained error (code 6)" (#8197)
- The `ssh-socketpair-stderr` build feature and the captured-stderr API (`SshConnection::stderr_output`, `wait_with_stderr`, `AsyncSshTransport::stderr_capture`); builds passing `--features ssh-socketpair-stderr` must drop it (#8224)
- The macOS kqueue bandwidth-limit sleeper and its `OC_RSYNC_BWLIMIT_BACKEND` selector; `--bwlimit` sleeps with `nanosleep` on every platform, matching upstream's `select()` sleep for its 100 ms minimum delay (#8229)
- The oc-only `exclude-if-present` filter rule, in `--filter` and in merge files. Upstream has no such rule, so it is now refused as `Unknown filter rule` with exit 1, exactly as rsync 3.5.1 refuses it (`exclude.c:1297-1299, 1362-1363`); it also no longer goes to a remote peer as an `-e` rule (#8239)
- The `parallel-receive-delta` Cargo feature and the parallel receive-delta pipeline it named (`engine::concurrent_delta` applier, consumer, reorder and strategy modules, and `transfer::delta_pipeline`). The feature gated no code and the pipeline was never wired into the receiver; it measured 1.7-3.3x slower than the sequential path in isolation. Builds that pass `--features parallel-receive-delta` must drop it. A false `--debug=recv` notice claiming the path was active is gone with it (#8220)
- `OC_RSYNC_ADAPTIVE_QUEUE`, `OC_RSYNC_REORDER_RING_CAP` and `OC_RSYNC_DASHMAP_SHARDS` from the man page and the environment reference; no transfer reads them since the parallel receive-delta pipeline was removed (#8220)
- The unused `checksums::strong::strategy` runtime selector and the uncalled generic parallel hashing helpers; `checksums::parallel` is now the one parallel `--checksum` service (`hash_files`, `hash_files_blocked`) (#8238)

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
