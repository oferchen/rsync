# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| Latest release | :white_check_mark: |
| Older releases | :x: |

Only the latest release receives security fixes. Fixes land on `master` first and ship in the next release. The *Unreleased* section of [`CHANGELOG.md`](./CHANGELOG.md) lists what is on `master` only.

> **The latest release, v0.6.4 (18 July 2026), is older than rsync 3.5.0.** No fix for a CVE of rsync 3.5.0, 3.5.2 or 3.5.3 is in a release yet. They are on `master` and ship in the next release. If you need them now, build from `master`. Known problems of v0.6.4 with symlinks that lead outside a tree: #9620, #9631, #9715, #9717.

## Reporting a Vulnerability

If you discover a security vulnerability in oc-rsync, please report it responsibly:

1. **Do not** open a public GitHub issue for security vulnerabilities
2. **Email** the maintainer directly at: skewers.irises.3b@icloud.com
3. Include:
   - Description of the vulnerability
   - Steps to reproduce
   - Potential impact assessment
   - Any suggested fixes (optional)

You can expect:
- Initial acknowledgment within 48 hours
- Regular updates on the fix progress
- Credit in the security advisory (unless you prefer anonymity)

## Upstream CVE Status

The reference version is upstream rsync 3.5.3.

| Upstream release | oc-rsync on `master` | In release v0.6.4 |
|---|---|---|
| [3.5.3](#rsync-353), 2 CVEs | 2 fixed | none |
| [3.5.2](#rsync-352-and-351), 1 CVE | 1 fixed | none |
| [3.5.1](#rsync-352-and-351), no CVE | all security-relevant fixes done or not applicable; one related gap open (#9520) | none |
| [3.5.0](#rsync-350-cves), 33 CVEs | 23 fixed, 7 partially fixed, 1 not vulnerable, 2 not applicable | none |
| [3.4.3](#2024-and-rsync-343-cves), 6 CVEs | 3 fixed, 2 partially fixed, 1 not vulnerable | the fixes marked with a release |
| [2024](#2024-and-rsync-343-cves), 6 CVEs | 4 not vulnerable, 2 mitigated | yes |

What each status means:

- **Fixed**: the code closes it, and a test or PR shows it.
- **Partially fixed**: the reported path is closed, but a related path is still open. The evidence names its issue.
- **Mitigated**: the known attack is refused; the evidence names what differs from upstream.
- **Not vulnerable**: oc-rsync has a counterpart of the code, but not the flaw.
- **Not applicable**: oc-rsync has no counterpart of the code.

*Fixed since* names the first release with the fix; `master` means that no release has it. A severity of `-` means that upstream's release notes give none.

*Upstream test* names a test of rsync 3.5.2's own test suite. CI runs that suite against oc-rsync on eight legs, listed in the [README](./README.md#upstream-testsuite). A named test passes on every leg that runs it; some legs skip it, for example when it needs root or TCP. rsync 3.5.3 rebuilt its suite, and these legs still use 3.5.2. The interop tests already include 3.5.3. Tests marked *needs root* do not run as root in CI yet (#8534).

### Open security issues

These issues are open on `master`. Some of them are also named in the CVE evidence below. Until they are fixed:

- **Daemon with `use chroot = no`**: a client can learn about files outside the module through a symlink that leaves it (#9424, #9475, #9572). Use `use chroot = yes`, or keep such symlinks out of the module.
- **Daemon `exclude` and `filter`**: a client can reach some hidden files (#9143, #9145, #9285, #9319, #9410, #9441, #9475). Do not rely on these rules alone to protect a file; keep it out of the module.
- **Trees that another user can change during the run**: some paths still follow a directory that is swapped for a symlink (#9240, #9481, #9492, #9589, #9627, #9640, #9705, #9708). On Windows, `-H` links by path (#9896). Do not run a privileged copy on such a tree.
- **`--confine-root`, also through `rrsync`**: see [Client](#client) for its limits (#9586, #9770).
- **`--munge-links`** has no effect on a push or pull (#9382).

All of them: [open issues with the `security` label](https://github.com/oferchen/rsync/issues?q=is%3Aissue+is%3Aopen+label%3Asecurity).

### rsync 3.5.3

Released 29 December 2026.

| CVE | Severity | Upstream issue | Status | Fixed since |
|---|---|---|---|---|
| CVE-2026-155834 | MEDIUM | A daemon user could step around their own deny or read-only rule in `auth users` by changing the case of the username. | Fixed | master |
| CVE-2026-155835 | MEDIUM | `@group` rules could check the groups of another account with the same uid. | Fixed | master |

Evidence:

- **CVE-2026-155834.** When an `@group` rule is reached, a login name that differs from the account's own spelling is refused (authenticate.c:462-463; PR #9778). Tests: `a_differently_spelled_account_name_is_refused`, `unusable_groups_end_the_scan_at_the_group_rule`.
- **CVE-2026-155835.** Groups are looked up by the login name (PR #9778). Test: `account_groups_are_looked_up_by_name`.

rsync 3.5.3 also fixes security-relevant defects without a CVE id:

| Upstream fix | Applies | Status | Evidence |
|---|---|---|---|
| A daemon login is refused when the group lookup of a real account fails | Yes | Fixed on `master` | PR #9778; `unusable_groups_end_the_scan_at_the_group_rule` |
| A config or filter file that cannot be read completely is an error | Yes | Fixed on `master` | #9775 |
| A daemon backup that recreates a symlink adds the `munge symlinks` prefix | Yes | Open | #9791 |
| Out-of-bounds read when an incomplete config section header is reported | No | Not applicable | Safe Rust; the `daemon` crate denies unsafe code |
| The daemon changes to `/` right after a module chroot, and stops if that fails | No | Not vulnerable | `apply_chroot()` in `crates/platform/src/privilege.rs` does both, also in v0.6.4 |

### rsync 3.5.2 and 3.5.1

Released 4 November and 21 September 2026. rsync 3.5.1 has no CVE ids.

| CVE | Severity | Upstream issue | Status | Fixed since |
|---|---|---|---|---|
| CVE-2026-119741 | - | A receiver could force a strong checksum at every offset with weak checksums that collide in consecutive windows. | Fixed | master |

Evidence:

- **CVE-2026-119741.** After four consecutive offsets whose weak-checksum candidates all fail the strong check, the scan skips `block length - 1` bytes as literal data, up to the end of the file, as upstream does (match.c:382-395). The sender is in `crates/matching/src/generator.rs`, the local copy in `crates/engine/src/local_copy/context_impl/delta_transfer.rs` (PR #8399). Tests: `crates/matching/tests/collision_skip_eof.rs`, `crates/transfer/tests/collision_skip_eof_parity.rs`. Upstream test: `hashsearch-collision-skip`.

Other security-relevant fixes. All are on `master` only.

| Upstream fix | Status | Evidence |
|---|---|---|
| 3.5.2: a `--files-from` pull from a module subdirectory read from the module root | Fixed | `crates/daemon/src/daemon/sections/module_access/client_args/path_resolution.rs`; `daemon-files-from-subdir` |
| 3.5.2: queued deletion messages overflowed a daemon receiver | Fixed | They count against `--max-alloc`, and a quiet transfer sends none (`crates/transfer/src/receiver/directory/deletion.rs`); `daemon-delete-msg-overflow` |
| 3.5.2: terminal control characters in names and messages | Fixed | `crates/logging/src/escape.rs`; `output-control-chars` |
| 3.5.2: forward-DNS names in `hosts allow` / `hosts deny` for IPv6 peers | Fixed | Compared by address family and scope (access.c:124-126); `a_scoped_record_on_another_interface_does_not_name_the_peer` |
| 3.5.2: a client cannot raise the server's priority with `--nice` | Fixed | `crates/core/src/niceness.rs`; `niceness`. The `rrsync` part does not apply |
| 3.5.1: source paths may cross symlinked parents without weakening the scan; `--files-from` entries are operator paths | Fixed | Entries outside `--confine-root` are refused (PR #8012); `relative-source-ancestor` |
| 3.5.1: `/dev/stdin`, `/dev/fd/N` and similar work for pipes; `--read-batch` accepts a FIFO | Fixed | PR #8015; `pseudo-paths`, `pseudo-paths-daemon`, `read-batch-pipe` |
| 3.5.1: `--max-alloc=0` means the maximum limit | Fixed | PR #8011; `max-alloc-zero` |
| 3.5.1: inetd mode only for a network stream on stdin | Fixed | PR #8011; `daemon-stdin-local-socket` |
| 3.5.1: `--contimeout` applies to `--rsh` connections only for a daemon | Fixed | PR #8011; `contimeout-rsh` |
| 3.5.1: partial-directory state is checked | Fixed | PRs #8016, #8075; `strict-basis` |
| 3.5.1: a symlink in a reference directory is not followed as a basis | Fixed | `alt-dest-symlink-race`. A symlinked parent directory is still open (#9520) |
| 3.5.1: `rrsync` root paths; undefined shifts in the bundled zlib | Not applicable | oc-rsync ships neither |

### rsync 3.5.0 CVEs

Released 13 August 2026. CVE-2026-70456, CVE-2026-70458 and CVE-2026-70461 are memory writes in C. Safe Rust rules those out in v0.6.4 too; only the input checks named below are new on `master`.

| CVE | Severity | Upstream issue | Status | Fixed since |
|---|---|---|---|---|
| CVE-2026-53783 | HIGH | `rrsync` restricted-directory escape between validation and exec. | Not applicable | - |
| CVE-2026-53784 | HIGH | The daemon entered a module root through a planted parent symlink under `use chroot = no`. | Fixed | master |
| CVE-2026-53785 | HIGH | With `--relative`, implied parents were created through a planted parent symlink. | Fixed | master |
| CVE-2026-53786 | MEDIUM | A client `--filter` merge file bypassed the module filter. | Fixed | master |
| CVE-2026-53788 | MEDIUM | A newline in a peer-controlled name injected requests into the name-converter protocol. | Fixed | master |
| CVE-2026-53789 | MEDIUM | A daemon sender could widen the scope of `--delete` through an implied parent. | Fixed | master |
| CVE-2026-53790 | HIGH | Command and argument injection through unquoted peer- or host-controlled values. | Fixed | master |
| CVE-2026-53791 | CRITICAL | `proxy protocol = true` let a direct client forge its address past `hosts allow` / `hosts deny`. | Fixed | master |
| CVE-2026-53792 | MEDIUM | A checksum header with blocks but a zero block length drove the sender's arithmetic negative. | Fixed | master |
| CVE-2026-53793 | HIGH | A symlinked parent in a chroot inner module (`/./`) reached a sibling outside it. | Fixed | master |
| CVE-2026-53794 | MEDIUM | `--max-alloc=0` switched the allocation limit off. | Fixed | master |
| CVE-2026-53795 | HIGH | An absolute `--temp-dir` or `--link-dest` switched off the confinement of renames and links. | Partially fixed | master |
| CVE-2026-53796 | MEDIUM | A non-daemon receiver's `chdir()` into its destination was not confined. | Partially fixed | master |
| CVE-2026-53797 | MEDIUM | A non-daemon sender opened file content through a swapped parent directory. | Partially fixed | master |
| CVE-2026-53798 | MEDIUM | The daemon name converter mapped an unknown name to uid/gid 0. | Fixed | master |
| CVE-2026-53799 | MEDIUM | ACLs and xattrs were applied through a swapped symlink. | Partially fixed | master |
| CVE-2026-53800 | MEDIUM | `--remove-source-files` deleted through a swapped parent directory. | Partially fixed | master |
| CVE-2026-53801 | MEDIUM | A directory scan left the transfer root or the module. | Partially fixed | master |
| CVE-2026-53802 | HIGH | Operator input files were opened through planted symlinks: merge files, `.cvsignore`, `--files-from`, password files. | Partially fixed | master |
| CVE-2026-53803 | HIGH | Operator output paths were opened through planted symlinks: log file, batch files, daemon config, motd and lock file. | Fixed | master |
| CVE-2026-70452 | HIGH | `hosts deny` failed open when a configured hostname did not resolve. | Fixed | master |
| CVE-2026-70453 | HIGH | Quadratic CPU use from a long chain of equal weak checksums. | Fixed | master |
| CVE-2026-70454 | MEDIUM | `rsync-ssl` made unauthenticated TLS connections. | Not applicable | - |
| CVE-2026-70455 | HIGH | A daemon client could request any number of Zstandard workers. | Fixed | master |
| CVE-2026-70456 | HIGH | Heap write one past the end in `read_args()`. | Fixed | master |
| CVE-2026-70457 | MEDIUM | Out-of-bounds write in `parse_size_arg()` error formatting. | Not vulnerable | - |
| CVE-2026-70458 | HIGH | Out-of-bounds write from `FLAG_HLINKED` accepted without `-H`. | Fixed | master |
| CVE-2026-70459 | MEDIUM | Wild-pointer read from a crafted first incremental file list. | Fixed | master |
| CVE-2026-70460 | HIGH | A peer `--partial-dir` or `--backup-dir` left the module. | Fixed | master |
| CVE-2026-70461 | HIGH | One-byte heap write in `add_implied_include()` from a trailing backslash. | Fixed | master |
| CVE-2026-70462 | MEDIUM | A peer `MSG_IO_TIMEOUT` overflowed or disabled the client's I/O timeout. | Fixed | master |
| CVE-2026-70463 | HIGH | `auth users` split on whitespace despite the leading-comma form. | Fixed | master |
| CVE-2026-70464 | HIGH | An unauthenticated peer could stall the daemon after the greeting. | Fixed | master |

Evidence:

- **CVE-2026-53783.** oc-rsync ships no `rrsync`. Upstream's `rrsync-*` tests, which run its wrapper around oc-rsync, pass.
- **CVE-2026-53784.** The module root is entered through the ownership walk, and the client's path below it through a confined walk (PRs #7304, #8904). Upstream test: `daemon-module-chdir-symlink`.
- **CVE-2026-53785.** Each implied parent is decided and created on its own, through the ownership walk (PRs #7393, #7415, #7565). Upstream tests: `relative-implied-symlink`, `relative-mkpath-symlink`, `relative-mkpath-dir-symlink`.
- **CVE-2026-53786.** The daemon checks every merge file against the module filter on both roles, by its path inside the module (PR #8223). Filter options forwarded with `-M` get the same check (PR #8227). Tests: `tests/daemon_client_filter_merge_does_not_read_hidden_file.rs`, `tests/daemon_m_forwarded_filters.rs`. Upstream test: `daemon-filter-merge-bypass`. Other gaps in module filters are listed under [Open issues](#open-security-issues).
- **CVE-2026-53788.** Control bytes in a request are refused, and the refusal is reported (PRs #7346, #7682). Upstream test: `daemon-namecvt-newline-token`.
- **CVE-2026-53789.** PR #7446. Upstream tests: `malicious-sender-delete-scope`, `malicious-dot-dir-delete-scope`, `malicious-dot-file-delete-scope`, `peer-legacy-implied-delete-scope`.
- **CVE-2026-53790.** Hook variables with shell metacharacters are refused (PR #7465), the `%H` value in `RSYNC_CONNECT_PROG` is checked and quoted (PR #7430), and the batch replay script quotes its arguments (PR #7445). The `rsync-ssl` part does not apply: oc-rsync ships no `rsync-ssl`. Upstream tests: `connect-prog-*`, `daemon-exec-*`, `write-batch-quoting`.
- **CVE-2026-53791.** A PROXY header is accepted only from a peer in `proxy protocol hosts`; an unset or empty list refuses every header, with a warning at startup (access.c:386-393; PR #7648). The check also covers inetd sessions (PR #8077), and the stdio entry points no longer invent `127.0.0.1` as the peer (PR #7303). Upstream test: `proxy-protocol-trusted-peer`.
- **CVE-2026-53792.** A zero block length is refused with upstream's wording (PR #7646). Upstream test: `checksum-zero-blocklen`.
- **CVE-2026-53793.** The module is identified before the chroot (PR #7585), and the destination is entered through a port of `secure_relative_dirfd()` (PR #8010). Upstream tests: `chroot-*-inner-module`.
- **CVE-2026-53794.** `0` now means the maximum limit, on the command line and from a client, as in rsync 3.5.1 and later (PRs #7285, #7693, #8011). Upstream test: `max-alloc-zero`.
- **CVE-2026-53795.** Closed: staging, `--log-file`, reference directories, `--relative` parents, absolute rename endpoints and operator-named files go through one ownership walk (PRs #7393, #7398, #7404, #7415, #7419, #7421, #7422, #7424-#7426, #7439, #7441-#7443, #7459, #7463). A local copy with `-H` resolves both names of a hard link beneath the held destination directory (#9894). Open: a push or pull with `-H` and a local `--link-dest` still resolve them by path (#9082, #9492, #9493), and so is a reference file read as a basis (#9520). Upstream tests: `operator-path-*`, `link-dest-*`, `rename-mixed-parent-*`.
- **CVE-2026-53796.** Closed:
  - The local copy, the pull client and the remote-shell server enter the destination through the ownership walk, also when the run creates it or when it names a single file. A symlink of another user is refused with exit 3 (PRs #8071, #8890, #8899).
  - The directory that the walk accepted is held open. Data, temp files, metadata, backups, basis reads and `--fuzzy` scans start from it, so a destination swapped later does not redirect them (PRs #8201, #8207, #8228, #8233, #8712).
  - A relative `--partial-dir` goes through the secure walk (syscall.c:3723; PR #8758), and resuming in place through the ownership walk (receiver.c:1356-1367; PR #8770). A `--read-batch` replay opens its basis once (PR #8768).

  Open: a partial directory that is swapped for a symlink during the run (#9705, #9708), and on FreeBSD the default ACL, which is read by its full path (#8723). A review of the single-file and message cases is still open (#8492, #8493). On a push, the lines of a refusal differ from upstream's (#8863); the refusal itself is the same.

  Tests: `tests/destination_root_owner_walk.rs`, `crates/fast_io/tests/destination_root_pin.rs`, the `*_after_a_swap` tests in `engine`, `matching` and `transfer`, and the `partial_dir_symlinked_*` tests in `engine` and `transfer`. Upstream tests: `symlink-race-dest`, `symlink-race-relative-dest`, `chdir-symlink-race`.
- **CVE-2026-53797.** Closed: source roots are held by device and inode, content is opened beneath the held root, and a replaced root is refused (PR #8120; a local source given as a bare name: PR #9666). Tests: `crates/transfer/tests/rsh_server_sender_pinned_source_root.rs`, `crates/engine/tests/bare_source_name_swap.rs`. Open: a server with `--confine-root`, which is how `rrsync` starts it, can still send content from outside the root (#9586). Upstream tests: `relative-source-ancestor`, `symlink-race-source`, `chdir-symlink-race`.
- **CVE-2026-53798.** An empty or non-numeric answer counts as an unknown name, and the receiver keeps the sender's id (clientserver.c:1390-1394, uidlist.c:314; PR #8108). Id 0 is never looked up by name. Test, needs root: `tests/daemon_name_converter_unknown_answer.rs`. Upstream test: `daemon-namecvt-empty-response`, which runs on two of the eight legs.
- **CVE-2026-53799.** Closed: the network receiver and the local copy write xattrs, and on Linux ACLs, through a descriptor pinned beneath the destination root, and skip them when the pin is refused (rsync.c:558-602; PRs #8167, #8201). ACLs are written with `fsetxattr` on that descriptor (`crates/metadata/src/acl_exacl/pinned.rs`). Tests: `commit_path_acl_apply_is_pinned_beneath_the_destination_root`, `a_local_copy_acl_sync_is_pinned_beneath_the_destination_root`, `receiver_applies_the_acl_to_a_fifo_entry`. Open: xattrs written to a temp file outside the destination (#9240), to a directory behind a destination symlink with `-K` (#9539), and by a local `--fake-super` copy (#9623). By design: macOS and FreeBSD apply ACLs by path, as upstream does (acls.c:1318-1324, 1354); a daemon can refuse them with `refuse options = acls`.
- **CVE-2026-53800.** Closed: the unlink starts from a confined parent descriptor (PR #7564) and removes a file only from the directory it was read from (PR #9549). With `--relative` no symlink may leave the directory it is in (#9709). Open: a server with `--confine-root` can still delete through a symlink to another directory of the same root (#9586). Upstream tests: `sender-remove-source-secure`, `sender-remove-source-relative-anchor`.
- **CVE-2026-53801.** Closed: the sender's directory scan is anchored on the transfer root (PR #7654). Open: metadata, link targets and names from outside in a local copy (#9589), a `--confine-root` server (#9586), and a daemon with `use chroot = no` (#9424, #9475, #9572). Upstream tests: `sender-scan-dir-escape`, `daemon-scan-dir-escape`.
- **CVE-2026-53802.** Closed: merge files, `--*clude-from`, `--password-file`, the daemon's auxiliary files and the client's `--files-from` open through the ownership walk (PRs #7422, #7424-#7426, #7442). Open: the `--files-from` file of a `--server` receiver is opened by path (#9074). Upstream test: `filter-merge-symlink`.
- **CVE-2026-53803.** All of them go through the ownership walk, as does `--early-input` (PRs #7439, #7441-#7443). So do the oc-rsync flags `--motd-file` and `--motd`. A symlink at the `pid file` path is replaced, never written through (clientserver.c:1760-1778; PR #8108). Test, needs root: `tests/daemon_operator_path_symlinks.rs`. Upstream tests: `log-file-symlink`, `operator-path-write-batch`, `batch-file-symlink`, `daemon-config-symlink`, `early-input-symlink`.
- **CVE-2026-70452.** A failed lookup and a non-match are separate results, and names match without regard to case (access.c:61; PR #7314). Upstream test: `daemon-deny-dns-failopen`.
- **CVE-2026-70453.** The chain walk is bounded, and consumed entries count against the bound (PRs #7293, #7878). Upstream test: `hashsearch-chain`.
- **CVE-2026-70454.** oc-rsync ships no `rsync-ssl`.
- **CVE-2026-70455.** An oc-rsync daemon ignores `--compress-threads` from a client (#9294), so a client cannot choose a worker count. Upstream tests: `daemon-zstd-thread-exhaustion`, `daemon-refuse-compress-threads-alias`.
- **CVE-2026-70456.** Safe Rust: the write cannot happen. The argument count is limited to upstream's `MAX_DAEMON_ARGS`, and each argument and pre-authentication line to upstream's buffer size (PR #8186). Tests: `read_client_arguments_refuses_past_the_daemon_ceiling`, `run_daemon_logs_an_oversized_client_argv`. Upstream test: `daemon-argv-limit`.
- **CVE-2026-70457.** Safe Rust: the write cannot happen, also in v0.6.4. Upstream test: `daemon-size-arg-overflow`.
- **CVE-2026-70458.** Safe Rust: the write cannot happen. The hard-link reference is range-checked, and a negative one is refused with exit 2 (PR #8173). Test: `negative_hardlink_reference_is_protocol_violation`. Upstream's `proto-hlink-flag-oob` needs an AddressSanitizer build and is skipped on every leg.
- **CVE-2026-70459.** A transfer root that is not a directory is refused with upstream's message, and an empty directory list yields no parent index (PR #7625). Test: `read_entry_rejects_non_directory_transfer_root`. Upstream test: `proto-parent-ndx-empty-dirflist`.
- **CVE-2026-70460.** Both are resolved beneath the module root (PRs #7493, #7498, #7538). Upstream tests: `operator-path-partial-dir-daemon`, `operator-path-backup-dir-daemon`, their `-exclude-daemon` variants and `operator-path-traversal-*-daemon`. Inside the module, `--partial-dir` can still touch unrelated or hidden files (#9145, #9199, #9242).
- **CVE-2026-70461.** Safe Rust (`crates/filters/src/implied.rs`): the write cannot happen. Backslashes in a name without wildcards are doubled before `/**` is appended (exclude.c:640-646), and a name outside the rules is refused with exit 4 (flist.c:1391-1394; PR #8897). Tests: `crates/test-support/tests/files_from_trailing_backslash.rs`, `a_name_outside_a_trailing_backslash_entry_is_refused`, `generated_args_match_upstream`. Upstream's `exclude-implied-trailing-backslash` needs an AddressSanitizer build and is skipped on every leg.
- **CVE-2026-70462.** A peer timeout of 0 no longer disables `--timeout` (PR #7347). Upstream tests: `msg-io-timeout-overflow`, `msg-io-timeout-zero`.
- **CVE-2026-70463.** The comma-only form is honoured for `auth users` and `gid` (PR #7345). Upstream test: `daemon-auth-users-comma-only`.
- **CVE-2026-70464.** The phase before authentication has a deadline (`crates/daemon/src/daemon/handshake_deadline.rs`, PR #7688). An `@RSYNCD: OPTION` line cannot change daemon parameters; before the module name it is answered as an unknown module (PRs #7754, #8002). Upstream test: `daemon-handshake-timeout`.

### 2024 and rsync 3.4.3 CVEs

rsync 3.4.3 was released on 20 May 2026, the 2024 fixes in January 2025.

| CVE | Severity | Upstream issue | Status | Fixed since |
|---|---|---|---|---|
| CVE-2026-29518 | HIGH | Symlink race in the daemon receiver with `use chroot = no`. | Partially fixed | v0.6.3, rest open |
| CVE-2026-43617 | MEDIUM | The reverse-DNS lookup after `daemon chroot` let a client past hostname rules. | Fixed | v0.6.4 |
| CVE-2026-43618 | HIGH | Integer overflow in the compressed-token decoder disclosed memory. | Fixed | v0.6.2 |
| CVE-2026-43619 | MEDIUM | Symlink races in chmod, lchown, utimes, rename, unlink, mkdir, symlink, mknod, link, rmdir and lstat with `use chroot = no`. | Partially fixed | v0.6.3, rest open |
| CVE-2026-43620 | MEDIUM | Out-of-bounds read in `recv_files()` crashed a client. | Not vulnerable | - |
| CVE-2026-45232 | LOW | Off-by-one stack write in the HTTP CONNECT proxy handler. | Fixed | v0.6.4 |
| CVE-2024-12084 | - | Heap overflow in checksum parsing. | Not vulnerable | - |
| CVE-2024-12085 | - | Uninitialised stack contents were leaked. | Not vulnerable | - |
| CVE-2024-12086 | - | A server could read arbitrary client files. | Not vulnerable | - |
| CVE-2024-12087 | - | Path traversal with incremental recursion. | Not vulnerable | - |
| CVE-2024-12088 | - | `--safe-links` bypass. | Mitigated | v0.6.4 |
| CVE-2024-12747 | - | Symlink race condition. | Mitigated | v0.6.3, local copy on `master` |

Evidence:

- **CVE-2026-29518.** Closed: receiver syscalls use `*at` calls beneath a held directory (`openat2(RESOLVE_BENEATH)` where the kernel has it), and Landlock limits the daemon receiver to the module on Linux 5.13 and later (PR #4702). Open: a push to a symlinked module directory on a system without `openat2` (#9497), and reference files read through a symlink that leaves the module (#9520).
- **CVE-2026-43617.** Also known as GHSA-rjfm-3w2m-jf4f. The lookup runs before any per-module chroot. The global `daemon chroot` is entered at startup, so a lookup there can fail when the chroot lacks the resolver files; `ModuleDefinition::permits` then refuses the client if any `hosts deny` rule names a host. Tests: `module_peer_hostname_resolution_before_chroot_denies_unknown`, `module_hostname_deny_fails_closed_when_dns_unresolved`, `module_ip_deny_unaffected_by_dns_failure`.
- **CVE-2026-43618.** The decoder returns a typed `CompressedToken`, so a negative token cannot be read as a literal length. All three decoders also refuse a negative absolute token. Tests: `zlib_decoder_rejects_negative_absolute_token`, `zstd_decoder_rejects_negative_absolute_token`, `lz4_decoder_rejects_negative_absolute_token`, `zlib_decoder_rejects_i32_min_token`. Audit: [`upstream-3.4.2-token-decoder-parity.md`](./docs/audits/upstream-3.4.2-token-decoder-parity.md).
- **CVE-2026-43619.** Closed: each of these calls has an `*at` form beneath the held directory (for example PRs #4690, #4693), and Landlock adds a second layer. Mode, time and owner of a directory behind a destination symlink stay with `-K` (#9538). Open: hard links (#9492, #9493); new directories on a pull or replay (#9627); and one `chmod` during `--delete` on systems without `openat2` (#9521).
- **CVE-2026-43620.** The parent reference is an `Option<usize>` checked against the directory list, and an index out of range is a protocol error (`DirFlist::resolve`). Test: `out_of_range_sublist_dir_ndx_is_rejected_fail_closed`.
- **CVE-2026-45232.** Bounds-checked `Vec`: the write cannot happen. `read_proxy_line()` limits a response line to 1023 bytes, as upstream's 1024-byte buffer does (socket.c:53, :101-110; PRs #4619, #5788).
- **CVE-2024-12084.** Safe Rust: checksums live in bounds-checked `Vec<u8>` buffers.
- **CVE-2024-12085.** Safe Rust does not read uninitialised memory.
- **CVE-2024-12086.** A basis name from the sender is confined to the directories the user named. Upstream test: `basis-xname-traversal`.
- **CVE-2024-12087.** Unless `--trust-sender` is given, a file-list entry with a `..` component, or an absolute path outside `--relative`, is rejected before any disk operation (`crates/transfer/src/receiver/file_list/sanitize.rs`). The parent of a sub-list is bounds-checked, as for CVE-2026-43620.
- **CVE-2024-12088.** The receiver uses a port of upstream's `unsafe_symlink()` (`crates/transfer/src/symlink_safety.rs`), including the rule that refuses an inner `/../`. Open: a few target shapes that upstream drops are kept (#9402).
- **CVE-2024-12747.** Temp files are created with `openat(O_CREAT | O_EXCL | O_NOFOLLOW)` and committed with `renameat` beneath the held destination. The Windows receiver uses reparse-point-safe calls (`crates/fast_io/src/win_atomic_commit.rs`). In v0.6.4 a local copy is still exposed (#9631). The cases open on `master` are those of CVE-2026-29518 and CVE-2026-43619.

### Gaps found by our own audits

These have no CVE id. All are fixed on `master`; no release has the fixes.

| Gap | Effect | Fixed in |
|---|---|---|
| A single daemon argument or pre-module line had no size limit | Memory growth before login | PR #8186 |
| `--max-alloc` covered only xattrs, not the file list | Memory growth driven by the peer | PR #8171 |
| A negative hard-link reference was accepted, and the xattr count had no limit | Malformed input accepted | PR #8173 |
| The zstd decoder unpacked a whole packet into one buffer | Memory growth driven by the peer | PR #8172 |
| **`hosts deny` bypass on a daemon run over a remote shell.** An address with a leading zero in `SSH_CONNECTION`, `REMOTE_HOST` or a similar variable was read as `0.0.0.0` | Affects a remote-shell daemon that relies on `hosts deny` and whose client can set that variable. TCP daemons are not affected | PR #8400 |
| **Symlink munging checks.** The check for a real `/rsyncd-munged` directory was missing, and a daemon without root took its `munge symlinks` default from the configured `use chroot`, not the effective one | v0.5.9 to v0.6.4 lack the check. In v0.6.4 a default module on a daemon without root stores pushed symlinks unmunged | PR #8747 |
| `refuse options = delete` did not cover `--remove-sent-files` | None in a release: the v0.6.4 daemon ignores the option | PR #8705 |

Two details differ from rsync 3.5.2 on purpose or are not settled:

- A peer address that the C library cannot read, such as `08.1.2.3` on glibc, matches every `hosts deny` address rule and no `hosts allow` one. rsync 3.5.2 matches neither and so admits it. Tests: `leading_zero_peer_is_refused_by_a_deny_rule_for_its_octal_address`, `inet_aton_rule_reads_like_glibc_and_musl`, `an_unreadable_accepted_peer_has_no_substitute_address`, `an_unreadable_peer_is_refused_by_any_deny_address_token`, `an_unreadable_peer_is_admitted_by_no_allow_address_token`.
- A refused `--remove-sent-files` exits 4 over `rsync://`, where rsync 3.5.2 exits 10. Test: `crates/test-support/tests/read_only_module_source_removal.rs`.

The munging tests are `munge_links_refuses_when_the_prefix_dir_exists`, `daemon_munge_symlinks_ignores_a_munged_dir_inside_the_module`, `daemon_munge_symlinks_default_follows_the_probed_use_chroot`, `settle_use_chroot_takes_the_probe_result_for_an_unset_use_chroot`, `failed_chroot_probe_leaves_unset_numeric_ids_unforced`, `munge_prefix_dir_is_the_chroot_jails_entry` and `munge_prefix_dir_is_the_host_root_entry_without_chroot`. The refusal with a real `/rsyncd-munged` was checked by hand against rsync 3.5.2, because CI cannot create that directory.

### Audit records

- [`cve-uts351-matrix.md`](./docs/audits/cve-uts351-matrix.md) maps each CVE to its upstream fix and tests, measured against rsync 3.5.1.
- [`security-upstream-audit-history.md`](./docs/audits/security-upstream-audit-history.md) holds the rsync 3.4.2 and 3.4.3 audits. The 3.4.2 fixes have no CVE ids and were audited in v0.6.2.

### Checking the tables

Every CVE of the upstream release notes must have a row. This prints the ids without one, and must print nothing:

```sh
awk '/^# NEWS for rsync 3.5.3/,/^# NEWS for rsync 3.4.2/' \
  target/interop/upstream-src/rsync-3.5.3/NEWS.md \
  | grep -oE 'CVE-2026-[0-9]+' | sort -u > /tmp/batch
grep -oE '^\| CVE-2026-[0-9]+' SECURITY.md | cut -c3- | sort -u > /tmp/rows
comm -23 /tmp/batch /tmp/rows
```

This counts the statuses of the 3.5.0 rows:

```sh
grep -E '^\| CVE-2026-(5|7)[0-9]{4} \|' SECURITY.md | cut -d'|' -f5 | sort | uniq -c
```

`cargo xtask release-notes validate` compares the statuses in a release body with these tables. It needs the CVE id in the first column and the status at the start of a later one.

## Security Design

### Memory safety

Safe Rust rules out out-of-bounds access, use-after-free, reads of uninitialised memory and data races in the code it covers. It does **not** rule out logic flaws: a check that fails open, an unconfined path or an unlimited count from a peer is as reachable as in C. Neither does it cover races in the file system, which is why paths go through the confined walk described below.

### Unsafe code policy

Every crate root except `fast_io` sets `#![deny(unsafe_code)]`, so each unsafe block needs a targeted `#[allow(unsafe_code)]` and a SAFETY comment. Two crates own unsafe code and offer safe APIs for it:

- `platform` - process, identity, environment and signals: `fork`, privilege changes, `chroot`, name and group lookup, local time, Windows services and jemalloc's settings.
- `fast_io` - I/O syscalls: io_uring, `copy_file_range`, `sendfile`, mmap, reflinks, IOCP and Winsock, and the confined path resolver.

New code first uses a safe wrapper crate (`nix`, `rustix`, `socket2`, `exacl`, `windows`), then a safe API of `platform` or `fast_io`, and only then a new `#[allow(unsafe_code)]` function. Its SAFETY comment says why the first two did not fit.

One other crate still holds unsafe code: `checksums`, for SIMD, with scalar fallbacks and parity tests. CI enforces both rules: `tools/ci/unsafe_owner_deps.py` lets no other crate depend on an FFI crate such as `libc`, and `tools/ci/unsafe_owner_sites.py` holds `checksums` to a committed count that may only go down.

### Confinement and process isolation

- **Path confinement.** Receiver, sender and operator paths resolve beneath a held directory descriptor: with `openat2(RESOLVE_BENEATH)` where the kernel has it, otherwise with a walk that checks each component. An operator path may cross a symlink only if root or the running user owns it. The CVE evidence names the paths that are still resolved by name.
- **One process per connection.** The TCP daemon forks for each connection, so `use chroot`, `uid`, `gid` and module state cannot leak between sessions (PRs #7718, #7719). QUIC sessions get their own process too (PR #8028). The async daemon has no chroot or privilege drop and refuses to start as root.
- **Privilege drop.** The module root is pinned before the privilege drop (PR #7605), and privileges are dropped before `@RSYNCD: OK`, as upstream does (PR #6888).
- **Landlock (Linux).** The daemon worker and the `--server` receiver limit file access to the module or destination, after any `chroot` (PRs #4702, #7567). It is on where the kernel supports it (5.13 and later). Two limits: a module with `pre-xfer exec` or `post-xfer exec` runs without it (#9656), and Landlock has no rule for modes, owners and times. `OC_RSYNC_NO_LANDLOCK` switches it off in the daemon only (#9480).
- **Landlock and `--link-dest`.** On a push, a `--link-dest` link made through a symlink that leads out of the destination is refused, even when root or the receiving user owns the symlink: exit 23, the file is not linked. rsync 3.5.2 makes the link. The stricter rule is deliberate, because the alternative needs write access to everything such a symlink can reach (#9096). A daemon receiver refuses in both programs.
- **seccomp (Linux).** The build feature `daemon-seccomp`, off by default, adds a syscall filter to the daemon worker (PR #7589). `OC_RSYNC_NO_SECCOMP` switches it off at run time.

`--debug=landlock,seccomp` (alias `sandbox`) reports the sandbox decisions (PR #8203). The variables are described in [`docs/oc-extension-env-reference.md`](./docs/oc-extension-env-reference.md).

### QUIC transport

QUIC is an oc-rsync extension, built by default, that carries the daemon protocol over TLS 1.3 (README, [QUIC transport](./README.md#quic-transport)).

- **No default trust.** A client must name the CA that signed the daemon certificate with `--quic-ca`. There is no built-in root store and no trust-on-first-use; without `--quic-ca` the client refuses to connect. `quic client ca file` makes the daemon require client certificates.
- **Retry under load.** Once 100 handshakes are in flight, the daemon answers new clients with a stateless Retry, so a spoofed-source flood cannot make it hold handshake state. `quic retry = auto|always|never` selects the policy (PR #8229).
- **Bounded incoming state.** The daemon holds at most `max connections` unaccepted attempts (128 when unlimited), 64 KiB each, instead of quinn's defaults of 65536 attempts and 100 MiB in total (PR #8229).
- **Fail-closed configuration.** The daemon refuses to start when only one of `quic cert file` and `quic key file` is set, or when the key does not match the certificate. A Windows daemon refuses every QUIC directive instead of ignoring it (PR #8229).

## Operator Guidance

### Daemon

- **Transport.** The daemon protocol over TCP is plaintext, like upstream: it authenticates but does not encrypt. On an untrusted network, bind the TCP listener to `127.0.0.1` or a private interface and reach it through an SSH tunnel (`ssh -L`), the SSH transport, the QUIC transport, or a TLS terminator such as `stunnel` or HAProxy / nginx in TCP mode. There is no TLS over TCP (the former `--ssl` / `client-tls` path was removed to match upstream); TLS is used only by QUIC.
- **Confinement.** Set `use chroot = yes`, and expose only the paths you need. Prefer `read only = yes` where possible.
- **Access control.** `hosts allow` / `hosts deny` run before authentication; `auth users` with a `secrets file` of mode `0600`, owned by the daemon user only. With `proxy protocol = true`, list the trusted proxies in `proxy protocol hosts`; left unset, every PROXY header is refused.
- **Identity mapping.** `numeric ids = yes` keeps uid/gid mapping independent of the daemon's `passwd`/`group`.
- **Options.** Set `refuse options = delete *` for read-only mirrors.
- **PAM.** A module with `use pam = yes`, new in rsync 3.5.3, is refused, because oc-rsync has no PAM support (PR #9779, `master` only).

### Client

1. **Verify the server's identity**: use SSH, or QUIC with `--quic-ca`, on an untrusted network.
2. **Check `--delete` targets**: make sure you sync to the intended destination.
3. **Review exclude patterns**: avoid sending sensitive files by accident.
4. **Refuse device and special files**: `--drop-D` makes a receiver refuse to create them. Do not use `--no-D` on one end only for this: it puts the two file lists out of step.
5. **Know what `--confine-root=DIR` covers.** It refuses paths used for backups, partial files, reference directories, merge files read during the transfer, and `--files-from` entries when they resolve outside `DIR`. It does **not** check the destination argument, and source arguments still select their own roots. Files opened before the transfer, such as log, password and batch files, may lie outside `DIR`. rsync 3.5.3's manual describes the option the same way. Two gaps are open: #9586 and #9770.

`--confine-root`, `--drop-D`, `--insecure-links` and the daemon settings `auth digest`, `insecure links` and `proxy protocol hosts` came with rsync 3.5.0. They are on `master` only (PRs #7299, #7350, #7396, #7484, #7648). `--confine-root` and `--drop-D` are not forwarded to the other side.

## Fuzzing

Three cargo-fuzz workspaces hold 36 targets. They are excluded from the main workspace and do not commit a `Cargo.lock`, so each fuzz build resolves a fresh lockfile.

| Workspace | Targets |
|---|---|
| `fuzz/` (26) | Protocol parsing: `varint_decode`, `multiplex_frame_parse`, `legacy_greeting`, `daemon_greeting`, `ndx_codec`, `protocol_wire`, `flist_entry_decode`, `incremental_flist`, `capability_flags`, `vstring`, `auth_response`, `connection_handoff`. Files and options: `batch_reader`, `bwlimit`, `acl_xattr_wire`, `filter_list_wire`, `buffered_map`. Compression: `decompressor_zlib`, `decompressor_zstd`, `zlib_token_decode`. SIMD parity: `simd_checksum_parity`. Differential against upstream: `filter_rules_vs_upstream`, `filter_differential`, `differential_outcome`, `differential_multiplex`, `differential_flist` |
| `crates/protocol/fuzz/` (8) | `fuzz_varint`, `fuzz_delta`, `fuzz_multiplex_frame`, `fuzz_legacy_greeting`, `file_entry_roundtrip`, `multiplex_frame_roundtrip`, `varint_roundtrip`, `negotiation_prologue` |
| `crates/filters/fuzz/` (2) | `fuzz_filter_parse`, `fuzz_filter_chain` |

Every target runs every day. [`fuzz-coverage-report.yml`](./.github/workflows/fuzz-coverage-report.yml) ("Fuzz Daily Sweep") fuzzes 31 of them for 120 seconds each, built from the workspaces' `[[bin]]` tables by `tools/ci/fuzz_target_matrix.py`, and fails on any crash, sanitizer report, timeout or OOM. The five differential targets run for longer in [`differential-fuzzer-overnight.yml`](./.github/workflows/differential-fuzzer-overnight.yml) and [`filter-fuzzer-overnight.yml`](./.github/workflows/filter-fuzzer-overnight.yml). See `fuzz/README.md` for how to run a target locally.

## Hardening Notes

- **io_uring buffer pool.** `recycle_buffer(buf_id)` (`crates/fast_io/src/io_uring/buffer_ring/mod.rs`) refuses an id outside the registered pool with `BufferRingError::BufferIdOutOfRange`, in debug and release builds, before it changes any state. A corrupted id cannot write into memory shared with the kernel.
- **io_uring buffer groups.** Group ids are 16 bits wide. When they run out, allocation returns `BgidAllocError::Exhausted` and does not wrap. No production code allocates one today ([`bgid-lifecycle.md`](./docs/audits/bgid-lifecycle.md)).

## CVE Monitoring Process

Sources:

1. **rsync-announce**: https://lists.samba.org/mailman/listinfo/rsync-announce
2. **NVD**: https://nvd.nist.gov/vuln/search?query=rsync
3. **GitHub Security Advisories** for this repository
4. **Scheduled watcher**: [`upstream-release-watch.yml`](./.github/workflows/upstream-release-watch.yml) runs every Monday and opens an issue when a new rsync release ships

For each new upstream CVE:

1. Find the root cause: memory corruption, logic error, race.
2. Check whether oc-rsync has the same code path, and whether safe Rust really covers it. Logic flaws are not covered.
3. Record the result in this file.
4. If oc-rsync is affected, publish a security advisory and a fix.

## Acknowledgments

Security researchers who have contributed to oc-rsync's security:
- (Your name could be here - report responsibly!)
