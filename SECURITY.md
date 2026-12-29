# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| Latest release | :white_check_mark: |
| Older releases | :x: |

Only the latest release receives security fixes. Fixes land on `master` first and ship in the next release. Changes merged since the latest release are listed under *Unreleased* in [`CHANGELOG.md`](./CHANGELOG.md).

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

## Security Design

### Memory safety

Safe Rust rules out out-of-bounds access, use-after-free, reads of uninitialised memory and data races in the code it covers. It does **not** rule out logic flaws: a fail-open access check, an unconfined path or an unbounded peer-supplied count is as reachable in safe Rust as in C. OS-level races at filesystem boundaries (TOCTOU) are also outside what the language prevents, which is why path handling goes through the confined `*at` walk described below.

### Unsafe code policy

Every crate root except `fast_io`, the I/O owner below, sets `#![deny(unsafe_code)]`, so each unsafe block needs a targeted `#[allow(unsafe_code)]` and a SAFETY comment. Unsafe code belongs to two owning crates, split by subject, that expose safe APIs:

- `platform` - process, identity, environment and signals: daemonization, per-connection `fork`/`waitpid`, name and group resolution, privilege transitions, `chroot`, environment access, local time, signal disposition and Windows service dispatch.
- `fast_io` - I/O syscalls: io_uring, `copy_file_range`, `sendfile`, mmap, reflink and copy dispatch, IOCP and Winsock, and the confined-path resolver.

New unsafe code goes first to a safe wrapper crate (`nix`, `rustix`, `socket2`, `exacl`, `windows`), then to a safe API on `platform` or `fast_io`, and only then to a new `#[allow(unsafe_code)]` function whose SAFETY comment says why the first two could not express it.

That is the target, not yet the whole tree. No crate outside the two owners declares an FFI crate such as `libc` or `nix` as a dependency (`tools/ci/unsafe_owner_deps.py` checks this), but `checksums` still holds production unsafe from before the split (SIMD intrinsics, with scalar fallbacks and parity tests), permitted until it migrates. The `oc-rsync` binary has one `#[unsafe(no_mangle)]` static that sets jemalloc's decay options. `tools/ci/unsafe_owner_sites.py` fails on any new unsafe code outside the two owners and holds these remaining sites to committed counts that may only go down.

### Confinement and process isolation

- **Path confinement.** Receiver, sender and operator-path syscalls resolve beneath a held directory descriptor through the `fast_io` confined resolver (`openat2(RESOLVE_BENEATH)` where the kernel has it, otherwise the confined ownership walk), so a path component swapped for a symlink cannot redirect them. The per-CVE rows below say where a path is still resolved by name.
- **Per-connection fork.** The TCP daemon forks one process per connection, so `use chroot`, `uid`/`gid` and per-module state cannot leak between sessions (PRs #7718, #7719). QUIC sessions are served the same way, each in its own forked child behind the QUIC front process (PR #8028). The async daemon does no chroot or privilege drop and refuses to start as root.
- **Privilege drop.** The module root is pinned before the privilege drop (PR #7605), and privileges are dropped before `@RSYNCD: OK`, as upstream does (PR #6888).
- **Landlock.** On Linux the daemon worker and the `--server` receiver restrict filesystem access to the module or destination path with Landlock, rooted after `chroot` (PRs #4702, #7567). It is on by default where the kernel supports it; `OC_RSYNC_NO_LANDLOCK` opts out. The `--server` receiver's grant covers the destination only. On a push, a `--link-dest` hard link made through a symlink that root or the receiving user owns, and that leads out of the destination, is refused (exit 23, the file is not linked). rsync 3.5.2 trusts such a symlink under its ownership rule and makes the link. The narrower grant is kept on purpose: matching 3.5.2 would need file-create and link rights under everything such a symlink can reach, in the worst case `/`. A daemon receiver behaves like 3.5.2, which refuses there too.
- **seccomp.** A worker syscall filter is available behind the `daemon-seccomp` build feature, which is off by default (PR #7589); `OC_RSYNC_NO_SECCOMP` opts out at run time. `--debug=landlock,seccomp` (alias `sandbox`) reports the sandbox decisions (PR #8203). Both opt-outs are listed in [`docs/oc-extension-env-reference.md`](./docs/oc-extension-env-reference.md).

### QUIC transport

QUIC is an oc-rsync extension, built by default, that carries the daemon protocol over TLS 1.3 (README, [QUIC transport](./README.md#quic-transport)).

- **No default trust.** A client must name the CA that signed the daemon certificate with `--quic-ca`. There is no built-in root store and no trust-on-first-use; without `--quic-ca` the client refuses to connect. `quic client ca file` makes the daemon require client certificates.
- **Retry under load.** Once 100 handshakes are in flight, the daemon answers new clients with a stateless Retry, so a spoofed-source flood cannot make it hold handshake state. `quic retry = auto|always|never` selects the policy (PR #8229).
- **Bounded incoming state.** The daemon holds at most `max connections` unaccepted attempts (128 when unlimited), 64 KiB each, instead of quinn's defaults of 65536 attempts and 100 MiB in total (PR #8229).
- **Fail-closed configuration.** The daemon refuses to start when only one of `quic cert file` and `quic key file` is set, or when the key does not match the certificate. A Windows daemon refuses every QUIC directive instead of ignoring it (PR #8229).

## Upstream CVE Status

The reference version is upstream rsync 3.5.2. Its release notes fix CVE-2026-119741 and additional security-relevant issues tracked in the 3.5.2 table below. Each CVE row carries one of five statuses:

- **Fixed**: the code closes it, and a named test or PR shows it.
- **Partially fixed**: some affected paths are closed and shown by a test or PR, but at least one path is still exposed.
- **Open**: oc-rsync is still exposed, or a test that covers it fails.
- **Not applicable**: the affected code has no counterpart in oc-rsync.
- **Unverified**: not yet established either way from the code or a test.

"Passes on every leg that runs it" refers to the upstream 3.5.2 test suite, run against oc-rsync on the legs listed in the [README](./README.md#upstream-testsuite). Some cells skip on some legs, for example when they need root.

| Upstream batch | oc-rsync status |
|---|---|
| 2024 (CVE-2024-12084 to 12088, CVE-2024-12747) | Not vulnerable or mitigated |
| rsync 3.4.2 fixes | Audited in v0.6.2; equivalent paths verified safe |
| rsync 3.4.3 (six CVEs) | Fixed or not vulnerable |
| rsync 3.5.0 (33 CVEs) | 30 fixed, 1 partially fixed, 2 not applicable; one row each below |
| rsync 3.5.1 (no CVE ids) | One row per security-relevant fix below |
| rsync 3.5.2 (CVE-2026-119741) | Fixed; plus security-relevant fixes below |

### 2024 and rsync 3.4.3 CVEs

| CVE | Upstream Issue | oc-rsync Status | Reason |
|-----|---------------|-----------------|--------|
| CVE-2024-12084 | Heap overflow in checksum parsing | Not vulnerable | Rust Vec<u8> handles dynamic sizing |
| CVE-2024-12085 | Uninitialized stack buffer leak | Not vulnerable | Rust requires initialization |
| CVE-2024-12086 | Server leaks client files | Not vulnerable | Strict path validation |
| CVE-2024-12087 | Path traversal via --inc-recursive | Not vulnerable | Unless `--trust-sender` is given, the receiver drops every file-list entry with a `..` component, or an absolute path outside `--relative`, before any disk operation (`crates/transfer/src/receiver/file_list/sanitize.rs`, after upstream's `clean_fname(CFN_REFUSE_DOT_DOT_DIRS)`), and a sub-list's parent index is bounds-checked against the received directory list (`DirFlist::resolve`, pinned by `out_of_range_sublist_dir_ndx_is_rejected_fail_closed` in `crates/transfer/src/receiver/file_list/on_demand.rs`) |
| CVE-2024-12088 | --safe-links bypass | Mitigated | `--safe-links` uses a port of upstream's `unsafe_symlink()` (`crates/transfer/src/symlink_safety.rs`), including the 3.4.1 rule that rejects an inner `/../`, so a target that could later be redirected through a replaced parent is refused; symlinks are then created with `symlinkat` beneath the pinned destination descriptor |
| CVE-2024-12747 | Symlink race condition | Mitigated | Receiver path syscalls resolve beneath the pinned destination descriptor: temp files are created with `openat(O_CREAT \| O_EXCL \| O_NOFOLLOW)` and committed with `renameat`, so a path component swapped for a symlink cannot redirect the write. The Windows receiver uses the reparse-point-safe equivalents (`crates/fast_io/src/win_atomic_commit.rs`). On Linux the daemon receiver is additionally confined to the module path by Landlock |
| CVE-2026-29518 | TOCTOU symlink race in daemon receiver (`use chroot = no`) | **Fixed** | All path-based syscalls have been migrated to `*at` variants routed through `DirSandbox` with `openat2(RESOLVE_BENEATH \| RESOLVE_NO_SYMLINKS)` runtime detection. Device/FIFO node creation uses `mknodat`/`mkfifoat`. A Landlock LSM defense-in-depth layer (PR #4702) allowlists `module.path` on the daemon receiver via Landlock 0.4 (requests up to ABI v5 with best-effort downgrade; v1 on kernel 5.13+). |
| CVE-2026-43617 / GHSA-rjfm-3w2m-jf4f | Reverse-DNS lookup after daemon chroot causes hostname ACL bypass | **Fixed** | Hostname resolution runs before any per-module chroot: per session in `session_runtime.rs::handle_session` at accept time, and per module in `module_access/request.rs::respond_with_module_request` during ACL evaluation (`module_peer_hostname()`). The per-module chroot is applied later, after authentication (`module_access/transfer/sandbox.rs::apply_privilege_restrictions_with_upstream_errors`). The global `daemon chroot` is applied once at startup, before the accept loop (`accept_loop.rs::serve_connections`), so a lookup inside it can fail when the chroot lacks NSS files. `ModuleDefinition::permits` therefore fails closed when reverse DNS returns nothing and any `hosts deny` rule is hostname-based: a peer that controls or blackholes its PTR record cannot bypass a hostname deny rule. Regression tests: `module_peer_hostname_resolution_before_chroot_denies_unknown` (allow side), `module_hostname_deny_fails_closed_when_dns_unresolved` (deny side under daemon chroot), `module_ip_deny_unaffected_by_dns_failure` (IP-only rules unchanged). |
| CVE-2026-43618 | Integer overflow in compressed-token decoder causes memory disclosure | **Fixed** | The upstream C vulnerability uses a multiplexed signed-integer return from `recv_deflated_token()` where a negative `rx_token` is misinterpreted as a literal length, leaking memory via a stale `*data` pointer. oc-rsync's decoder returns a typed `CompressedToken` enum (`Literal(Vec<u8>)` / `BlockMatch(u32)` / `End`), structurally eliminating the return-value misinterpretation vector. The residual risk - a malicious sender injecting a negative absolute token via `TOKEN_LONG` that wraps to a valid-looking block index after `as u32` cast - is closed by an explicit sign check in all three wire decoders (zlib, zstd, lz4). Regression tests: `zlib_decoder_rejects_negative_absolute_token`, `zstd_decoder_rejects_negative_absolute_token`, `lz4_decoder_rejects_negative_absolute_token`, `zlib_decoder_rejects_i32_min_token` in `crates/protocol/src/wire/compressed_token/tests.rs`. Audit doc: `docs/audits/upstream-3.4.2-token-decoder-parity.md`. |
| CVE-2026-43619 | Symlink races on chmod/lchown/utimes/rename/unlink/mkdir/symlink/mknod/link/rmdir/lstat | **Fixed** | Same root cause as CVE-2026-29518. All `*at` helpers shipped and receiver call sites fully wired: `lstat` / `unlink` / `rmdir` / `mkdir` / `symlink` / `link` migrated to `fstatat` / `unlinkat` / `mkdirat` / `symlinkat` / `linkat`; `chmod` / `lchown` / `utimes` migrated to `fchmodat` / `fchownat` / `utimensat` (PR #4690); `rename` migrated to `renameat` (PR #4693); `mknod` / `mkfifo` migrated to `mknodat` / `mkfifoat`. Deletion routes through the same sandbox, and directory trees are removed with `unlinkat` throughout. The Landlock LSM defense-in-depth layer (PR #4702) confines the daemon receiver to the configured `module.path` via Landlock 0.4 (kernel 5.13+). |
| CVE-2026-43620 | OOB read in `recv_files` via negative `parent_ndx` → client SIGSEGV | Not vulnerable | oc-rsync consumes the parent reference as `Option<usize>` and resolves it against a bounds-checked directory list. A sub-list whose directory index is out of range is refused with a protocol error before any entry is used (`crates/transfer/src/receiver/file_list/receive.rs`, `DirFlist::resolve`). Regression coverage on the live receiver path: `out_of_range_sublist_dir_ndx_is_rejected_fail_closed` in `crates/transfer/src/receiver/file_list/on_demand.rs`. The receiver reaches this code only when incremental recursion is negotiated. |
| CVE-2026-45232 | Off-by-one stack write in HTTP CONNECT proxy response handler | **Fixed** | `read_proxy_line()` in `crates/core/src/client/module_list/connect/proxy.rs` reads byte-by-byte into a heap `Vec<u8>` and explicitly caps the response line at `MAX_PROXY_LINE_BYTES = 1023` bytes, matching upstream's 1024-byte `establish_proxy_connection()` stack buffer (socket.c:86). The C off-by-one stack-write is structurally impossible (bounds-checked `Vec::push`), and indefinite buffering is bounded by the explicit cap. Audit PR #4609; upstream-parity alignment PRs #4619, #5788. |

### rsync 3.5.3 CVEs (fixed upstream in 3.5.3, 29 Dec 2026)

3.5.3 also refuses a daemon login when the group lookup for a real account fails. It has no CVE id; oc-rsync refuses it too.

| CVE | Severity | Issue | Status | Evidence |
|---|---|---|---|---|
| CVE-2026-155834 | MEDIUM | A daemon user could step around their own deny or read-only rule in `auth users` by changing the case of the username. | Fixed | When an `@group` rule is reached, a login name that differs from the account's own spelling is refused (`a_differently_spelled_account_name_is_refused`, `unusable_groups_end_the_scan_at_the_group_rule`). |
| CVE-2026-155835 | MEDIUM | `@group` rules could check the groups of another account with the same uid. | Fixed | Groups are looked up by the login name (`account_groups_are_looked_up_by_name`). |

### rsync 3.5.0 CVEs (fixed upstream in 3.5.0, 13 Aug 2026)

3.5.0 kept protocol 32, so none of these stem from a wire-format change. They are implementation flaws in code oc-rsync reimplements independently. Re-derive the id list from the 3.5.0 section of the 3.5.2 `NEWS.md` and check that every id has a row (the section also names two 3.4.3 ids, `CVE-2026-43617` and `CVE-2026-43620`, which have rows above):

```sh
awk '/^# NEWS for rsync 3.5.0/,/^# NEWS for rsync 3.4/' \
  target/interop/upstream-src/rsync-3.5.2/NEWS.md \
  | grep -o 'CVE-2026-[0-9]*' | sort -u > /tmp/batch
grep -oE '^\| CVE-2026-[0-9]+' SECURITY.md | cut -c3- | sort -u > /tmp/rows
comm -23 /tmp/batch /tmp/rows      # ids with no row: prints nothing
grep -cE '^\| CVE-2026-(5|7)[0-9]{4} \|' SECURITY.md      # 3.5.0 rows: 33
```

| CVE | Severity | Upstream issue | Status | Evidence |
|---|---|---|---|---|
| CVE-2026-53791 | CRITICAL | `proxy protocol = true` let a direct client forge a PROXY header and spoof its address past `hosts allow` / `hosts deny`. | Fixed | `proxy protocol hosts` mirrors upstream's `allow_proxy_protocol_peer()` (access.c:311-317): an unset or empty list refuses every PROXY header, and the daemon warns at startup as upstream does (PR #7648). The gate also covers inetd sessions (PR #8077), and the stdio entry points no longer fabricate `127.0.0.1` as the peer (PR #7303). `proxy-protocol-trusted-peer` passes on every leg that runs it. |
| CVE-2026-53783 | HIGH | `rrsync` restricted-directory escape through a TOCTOU window between validation and exec. | Not applicable | oc-rsync ships no `rrsync` wrapper. Upstream's `rrsync-*` cells, which wrap oc-rsync as the rsync binary, pass on every leg that runs them. |
| CVE-2026-53784 | HIGH | Daemon module-root `chdir` followed a planted parent symlink under `use chroot = no`. | Fixed | The module root is entered with plain `chdir`/`openat` and the peer tail through a confined walk (PR #7304). `daemon-module-chdir-symlink` passes on every leg that runs it. |
| CVE-2026-53785 | HIGH | Under `--relative`, implied-parent creation followed a planted parent symlink. | Fixed | `--relative` implied parents resolve through the ownership walk, and each implied parent is decided and created on its own through the confined wrapper (PRs #7393, #7415, #7565). `relative-implied-symlink`, `relative-mkpath-symlink` and `relative-mkpath-dir-symlink` pass on every leg that runs them. |
| CVE-2026-53786 | MEDIUM | A client `--filter` merge file bypassed the daemon module filter. | Fixed | The daemon gates every merge-file open against the module filter on both roles, on the module-relative path (#8223); `tests/daemon_client_filter_merge_does_not_read_hidden_file.rs` covers the push, pull and argv vectors against an upstream 3.5.1 oracle. Filter options forwarded in the server argv with `-M` are applied like upstream since #8227, with every named file sanitized to the module, confined beneath its root and refused when the module hides it (`tests/daemon_m_forwarded_filters.rs`). Before #8223 the `daemon-filter-merge-bypass` cell passed while a push over the filter list still read the hidden file. |
| CVE-2026-53788 | MEDIUM | A newline in a peer-controlled name injected requests into the name-converter protocol. | Fixed | Control bytes in a name-converter request are refused, and a refused token is reported (PRs #7346, #7682). `daemon-namecvt-newline-token` passes on every leg that runs it. |
| CVE-2026-53789 | MEDIUM | A daemon sender widened `--delete` scope by omitting the "no content dir" flag on an implied parent. | Fixed | PR #7446. `malicious-sender-delete-scope`, `malicious-dot-dir-delete-scope`, `malicious-dot-file-delete-scope` and `peer-legacy-implied-delete-scope` pass on every leg that runs them. |
| CVE-2026-53790 | HIGH | Command and argument injection through unquoted peer- or host-controlled values. | Fixed | Hook-variable expansion refuses shell metacharacters (PR #7465), the `RSYNC_CONNECT_PROG` `%H` substitution is validated and quoted (PR #7430), and the batch replay script quotes its arguments (PR #7445). The `connect-prog-*`, `daemon-exec-*` and `write-batch-quoting` cells pass on every leg that runs them. The `rsync-ssl` arm does not apply: oc-rsync ships no `rsync-ssl`. |
| CVE-2026-53792 | MEDIUM | A checksum header with blocks but a zero block length drove the sender's match arithmetic negative. | Fixed | A zero block length is reported with upstream's wording (PR #7646). `checksum-zero-blocklen` passes on every leg that runs it. |
| CVE-2026-53793 | HIGH | A symlinked parent inside a chroot inner module reached a sibling outside it through `/./`. | Fixed | The module identity is resolved before the chroot (PR #7585), and the destination is entered through a port of `secure_relative_dirfd()` (PR #8010). The six `chroot-*-inner-module` cells pass on every leg that runs them. |
| CVE-2026-53794 | MEDIUM | `--max-alloc=0` disabled the per-allocation cap. | Fixed | Follows 3.5.1, which accepts `0` again as the maximum limit rather than as "no limit", on the command line and on the wire (PRs #7285, #7693, #8011). `max-alloc-zero` passes on every leg that runs it. |
| CVE-2026-53795 | HIGH | An absolute `--temp-dir` or `--link-dest` disabled rename and link confinement. | Fixed | The staging family, `--log-file`, the alt-dest basis, `--relative` implied parents and absolute rename endpoints resolve through one ownership walk (PRs #7393, #7398, #7404, #7415, #7419), as do the operator-named auxiliary files (PRs #7421-#7426, #7439, #7441-#7443, #7459, #7463). The `operator-path-*`, `link-dest-*` and `rename-mixed-parent-*` cells pass on every leg that runs them. |
| CVE-2026-53796 | MEDIUM | A non-daemon receiver's `chdir()` into a relative destination was not confined. | Partially fixed | Every non-daemon receiver (local copy, the pull client and the rsh `--server` receiver) enters an existing destination through the ownership walk, refuses an untrusted destination symlink with exit 3 and upstream's diagnostic, and pins the walked descriptor, so data writes stay in the directory the walk accepted even if the destination is swapped afterwards (PRs #8071, #8201). The receiver's directory, link and special probes, basis and destination opens, backup, listing, partial-dir cleanup and destination stats are anchored on the held destination parent (PR #8228). The local copy's temp-file creates, stats, metadata applies, directory touch-ups and default-ACL read, and the disk-commit pre-transfer stat, also resolve beneath the pinned directory, as upstream's `fchdir()` makes them (PR #8233). The `--inplace --backup` pre-image read (and the stat taken from it), the `--partial-dir`, `--fuzzy` and backup basis opens, the `--fuzzy` directory scan and the local copy's delta-basis reads open beneath the pinned destination too, and on Linux without `/proc/self/fd` the default-ACL read goes through a descriptor opened beneath the pin, as upstream's `xacl_get_fd()` does (lib/acl.c:317-342). A relative `--partial-dir` resolves through the secure walk on every receiver, as upstream's `secure_relative_open()` (syscall.c:3314) does: a partial dir that is a symlink to an absolute path or above the destination is no basis on the generator side (generator.c:2214-2220) or in the receiver's open (receiver.c:1083-1087), a refused open falls back to a whole-file transfer (receiver.c:1110-1122), and the entry is unlinked beneath the walk only when it was the basis (receiver.c:1307-1316) (PR #8758). A `--read-batch` replay opens its basis once beneath the destination sandbox and reads it through that descriptor, instead of checking it by path and reopening it by path (receiver.c:1080-1108) (PR #8768). Residuals: on FreeBSD the default-ACL read resolves the full path, as oc's FreeBSD ACL writes do. A local destination that names a single file, not a directory, is not pinned. On a push, the walk's refusal line is not relayed from the server to the client. Push, pull and daemon receivers do not write into the partial dir under `--inplace --partial-dir`, so they lack upstream's ownership-walk refusal of a partial dir that is a symlink owned by another user (receiver.c:1212-1223). `tests/destination_root_owner_walk.rs` and `crates/fast_io/tests/destination_root_pin.rs` pin the refusal, the trusted-symlink and `--insecure-links` cases and the post-walk swap on all three receivers; the `*_after_a_swap` tests in `engine`, `matching` and `transfer` swap the destination under each anchored read; the `partial_dir_symlinked_*` tests in `engine` and `transfer` plant the escaping partial-dir symlinks. `symlink-race-dest`, `symlink-race-relative-dest` and `chdir-symlink-race` pass on every leg that runs them. |
| CVE-2026-53797 | MEDIUM | A non-daemon sender opened file content by path, following a raced parent symlink. | Fixed | Explicit source roots are held by dev/ino and content opens run beneath the held root; a replaced root is refused with `ELOOP` (PR #8120). Until #9610, a local copy whose source is a bare name (`c`) had no held root; `crates/engine/tests/bare_source_name_swap.rs` covers it. An rsh-server-sender e2e swaps a listed directory mid-scan and is refused with exit 23, and `relative-source-ancestor`, `symlink-race-source` and `chdir-symlink-race` pass on every leg that runs them. |
| CVE-2026-53798 | MEDIUM | The daemon name converter mapped an unknown name to uid/gid 0. | Fixed | oc-rsync reads a converter answer strictly, as upstream's `namecvt_call()` does (clientserver.c:1340-1354): an empty or non-numeric answer is an unknown name, and the receiver keeps the sender's id (uidlist.c:273-276). Id 0 is never resolved by name, matching `recv_add_id()`'s `*name && id` guard (PR #8108). A root e2e test (`tests/daemon_name_converter_unknown_answer.rs`) pushes a `nobody`-owned file through converters that answer empty, `notanumber` and `4242`, and gets the sender's ids, the sender's ids and 4242:4242, the same as the upstream 3.5.1 control; making the parse read those answers as 0 fails both refusal cells. The upstream `daemon-namecvt-empty-response` cell passes on both Linux non-root legs. |
| CVE-2026-53799 | MEDIUM | ACL and xattr application followed a symlink race. | Fixed | Upstream parity on supported platforms (PRs #8167, #8201). The network receiver and the local copy write xattrs through a leaf pinned beneath the destination root, and skip them when the pin is refused (rsync.c:555-599,800). On Linux, ACLs take the same pin: they are serialised into the kernel's `system.posix_acl_*` xattr format and written with `fsetxattr` on the pinned fd (`crates/metadata/src/acl_exacl/pinned.rs`, configure.ac:1510-1514, acls.c:1266-1322); a device or socket is never opened and takes the confined parent dirfd through `/proc/self/fd` (lib/acl.c:188-255), and `--version` reports `ACL-at`. Special files get their ACL through the same pin (`receiver_applies_the_acl_to_a_fifo_entry`). macOS and FreeBSD apply ACLs by path, as upstream 3.5.1 does (acls.c:1316-1322, 1352); a daemon can refuse them there with `refuse options = acls`. Upstream's Solaris facl arm (acls.c:1325-1344) does not apply, because oc-rsync does not support Solaris or illumos. `commit_path_acl_apply_is_pinned_beneath_the_destination_root` and `a_local_copy_acl_sync_is_pinned_beneath_the_destination_root` drive both receivers through a swapped parent. |
| CVE-2026-53800 | MEDIUM | `--remove-source-files` unlink followed a parent-symlink race. | Fixed | The unlink is anchored to a confined parent dirfd (PR #7564). `sender-remove-source-secure` and `sender-remove-source-relative-anchor` pass on every leg that runs them. |
| CVE-2026-53801 | MEDIUM | Directory-scan enumeration escaped the transfer root or module. | Fixed | `sender-scan-dir-escape` and `daemon-scan-dir-escape` pass on every leg that runs them. |
| CVE-2026-53802 | HIGH | Symlinked operator input files: merge files, per-directory merges and `.cvsignore`. | Fixed | Merge and `--*clude-from` files open through the ownership walk (PRs #7421-#7426). `filter-merge-symlink` passes on every leg that runs it. |
| CVE-2026-53803 | HIGH | Symlinked operator output paths: `--log-file`, batch files, and the daemon motd, lock, early-input and config opens. | Fixed | The `--config`, `log file` / `--log-file`, `lock file`, `motd file`, `--write-batch` and its `.sh` script, `--read-batch` and `--early-input` opens go through the ownership walk (PRs #7439, #7441, #7443). The oc-only `--motd-file` / `--motd` flags now take the same walk instead of a plain read, and the `pid file` leaf is opened as upstream's `create_pid_file()` does (clientserver.c:1636-1654): a symlink is replaced, never written through (PR #8108). `log-file-symlink`, `operator-path-write-batch`, `batch-file-symlink`, `daemon-config-symlink` (config, motd and lock file) and `early-input-symlink` pass on every leg that runs them. A root e2e test (`tests/daemon_operator_path_symlinks.rs`) plants a `nobody`-owned symlink at the config, log file, pid file, `--motd-file` and `--read-batch` paths; reverting the motd or pid-file fix fails its cell. |
| CVE-2026-70452 | HIGH | `hosts deny` failed open when a configured hostname did not resolve. | Fixed | Lookup failure and non-match are now distinct results, and matching is case-insensitive as in upstream `iwildmatch` (access.c:57) (PR #7314). `daemon-deny-dns-failopen` passes on every leg that runs it. |
| CVE-2026-70453 | HIGH | Quadratic CPU in `hash_search()` from a long equal-weak-checksum chain. | Fixed | The chain walk is bounded, and consumed entries are charged against the bound (PRs #7293, #7878). `hashsearch-chain` passes on every leg that runs it. |
| CVE-2026-70454 | MEDIUM | `rsync-ssl` made unauthenticated TLS connections. | Not applicable | oc-rsync ships no `rsync-ssl`. |
| CVE-2026-70455 | HIGH | A daemon client could request any Zstandard worker count. | Fixed | `daemon-zstd-thread-exhaustion` and `daemon-refuse-compress-threads-alias` pass on every leg that runs them. |
| CVE-2026-70456 | HIGH | Heap write one past the end in `read_args()` at exactly `maxargs`. | Fixed | oc-rsync has the same argument reader, in safe Rust: the `daemon` crate denies unsafe code, so the out-of-bounds write cannot happen. The argument count is bounded at upstream's `MAX_DAEMON_ARGS` (`read_client_arguments_refuses_past_the_daemon_ceiling`, `run_daemon_logs_an_oversized_client_argv`), and `daemon-argv-limit` passes on every leg that runs it. Each argument and each pre-authentication line is read into upstream's fixed buffer size, so a single long argument cannot grow memory either (PR #8186). |
| CVE-2026-70457 | MEDIUM | Attacker-chosen-offset write in `parse_size_arg()` error formatting. | Fixed | `daemon-size-arg-overflow` passes on every leg. |
| CVE-2026-70458 | HIGH | Out-of-bounds write from `FLAG_HLINKED` accepted without `-H`. | Fixed | The file list is decoded in safe Rust (`protocol`, `transfer`), so an out-of-bounds write cannot happen. The gnum that follows the flag is range-checked, and a negative reference is refused with exit 2 as upstream does (PR #8173; `negative_hardlink_reference_is_protocol_violation` in `crates/protocol/src/flist/read/tests.rs`). `proto-hlink-flag-oob` needs an ASan build and skips on every leg. |
| CVE-2026-70459 | MEDIUM | Wild-pointer read from a crafted first incremental file list. | Fixed | A non-directory transfer root is refused with upstream's `rejecting non-directory transfer-root entry` diagnostic (`read_entry_rejects_non_directory_transfer_root` in `crates/protocol/src/flist/read/tests.rs`), and an empty directory list yields no parent index (PR #7625). `proto-parent-ndx-empty-dirflist` passes on every leg that runs it. |
| CVE-2026-70460 | HIGH | A peer `--partial-dir` or `--backup-dir` resolved by pathname escaped the module. | Fixed | `operator-path-partial-dir-daemon`, `operator-path-backup-dir-daemon`, their `-exclude-daemon` variants and the three `operator-path-traversal-*-daemon` cells pass on every leg. |
| CVE-2026-70461 | HIGH | One-byte heap write in `add_implied_include()` from a trailing backslash. | Fixed | oc-rsync has the code path in safe Rust: implied includes are built in `crates/filters/src/implied.rs`, a crate that denies unsafe code, so the heap write cannot happen. The escaping matches 3.5.2's fix: a non-wild name's backslashes are doubled before `/**` is appended (exclude.c:640-646), and a receiver refuses a name outside the rules with `ERROR: rejecting unrequested file-list name: %s` and exit 4 (flist.c:1372-1375). Upstream's `exclude-implied-trailing-backslash` cannot run against oc-rsync: it calls `require_asan` (testsuite/exclude-implied-trailing-backslash_test.py:33), its only oracle is an AddressSanitizer report (:57-98), and `require_asan` skips unless the peer prints `AddressSanitizer` under `ASAN_OPTIONS=help=1` (testsuite/rsyncfns.py:881-897). Coverage instead, each failing when the doubling is removed: `files_from_trailing_backslash` pulls a `-r --files-from` entry `a\` over a remote shell and from a daemon and gets 3.5.2's tree (under-match); `a_name_outside_a_trailing_backslash_entry_is_refused` refuses an injected `a/x` with 3.5.2's line and exit 4 (over-match); `generated_args_match_upstream` checks the rule set against a literal port of `add_implied_include()` over generated names. |
| CVE-2026-70462 | MEDIUM | A peer `MSG_IO_TIMEOUT` overflowed or disabled the client's I/O timeout. | Fixed | A peer timeout of 0 no longer disables `--timeout` (PR #7347). `msg-io-timeout-overflow` and `msg-io-timeout-zero` pass on every leg that runs them. |
| CVE-2026-70463 | HIGH | `auth users` split on whitespace despite the leading-comma form. | Fixed | The comma-only form is honoured for `auth users` and `gid` (PR #7345). `daemon-auth-users-comma-only` passes on every leg. |
| CVE-2026-70464 | HIGH | An unauthenticated peer could stall the daemon after the greeting. | Fixed | The pre-authentication phase has a deadline (`crates/daemon/src/daemon/handshake_deadline.rs`, PR #7688), and a peer `@RSYNCD: OPTION` line cannot override daemon parameters: a line sent before the module name is answered as an unknown module, as upstream does (PRs #7754, #8002). `daemon-handshake-timeout` passes on every leg that runs it. |

Count the statuses:

```sh
grep -E '^\| CVE-2026-(5|7)[0-9]{4} \|' SECURITY.md | cut -d'|' -f5 | sort | uniq -c
```

**Hardening gaps without a CVE.** The coverage matrix in [`docs/audits/cve-uts351-matrix.md`](./docs/audits/cve-uts351-matrix.md) found the first four next to the rows above; the fifth is an oc-rsync defect found by the rsync 3.5.2 peer-address audit, and the sixth and seventh by the rsync 3.5.2 gap audit. All seven are now fixed:

| Gap | Upstream behaviour | Fixed in |
|---|---|---|
| A single daemon argument or pre-module line had no byte cap | read into a fixed `line[1024]` or `BIGPATHBUFLEN` buffer (clientserver.c, io.c) | PR #8186 |
| `--max-alloc` bounded only xattr allocations; peer-driven file-list growth was unbounded | `my_alloc()` exits 22 (util2.c) | PR #8171 |
| A negative hard-link gnum was accepted; the xattr count was unbounded on the live path | exits 2 (flist.c, xattrs.c) | PR #8173 |
| The zstd token decoder inflated a whole packet into one buffer | fixed `out_buffer_size` per step (token.c) | PR #8172 |
| `hosts deny` bypass on a daemon run over a remote shell. The peer comes from `REMOTE_HOST` / `SSH_CONNECTION` / `SSH_CLIENT` / `SSH2_CLIENT`; oc read a leading-zero value such as `010.1.2.3` as `0.0.0.0`, so `hosts deny = 8.1.2.3` admitted it. Exposed: a remote-shell daemon whose client can influence that variable (for example through sshd `AcceptEnv`) and that relies on `hosts deny`; TCP daemons take the peer from the socket and were not affected. Fixed: the string is kept as given and read by the platform C library's rule (glibc and musl: octal), and a string that cannot be read matches every `hosts deny` address rule and no `hosts allow` one. Tests: `leading_zero_peer_is_refused_by_a_deny_rule_for_its_octal_address` (against 3.5.2), `inet_aton_rule_reads_like_glibc_and_musl`, `an_unreadable_accepted_peer_has_no_substitute_address`, `an_unreadable_peer_is_refused_by_any_deny_address_token`, `an_unreadable_peer_is_admitted_by_no_allow_address_token`. Deliberate difference: for a string the C library cannot parse (`08.1.2.3` on glibc), 3.5.2 matches no address rule and so admits it past `hosts deny = 8.1.2.3`; oc refuses it | keeps the string (clientname.c:76) and parses it with `getaddrinfo(AI_NUMERICHOST)` for each address match (access.c:92, :219); glibc reads `010` as octal | PR #8400 |
| Symlink-munging safety checks. A client given `--munge-links` ran while `/rsyncd-munged` was a directory, so a munged link `/rsyncd-munged/<target>` resolved through it; a `munge symlinks` daemon checked a `rsyncd-munged` directory inside the module instead of `/rsyncd-munged` (refusing modules 3.5.2 serves and serving ones it refuses); and a rootless daemon took its `munge symlinks` and `numeric ids` defaults from the configured `use chroot` rather than the probed one, so a default module stored pushed symlinks unmunged. Affected: v0.5.9 to v0.6.4 have neither refusal; v0.6.4 has the rootless default; the module-directory check was never released. Tests: `munge_links_refuses_when_the_prefix_dir_exists`, `daemon_munge_symlinks_ignores_a_munged_dir_inside_the_module`, `daemon_munge_symlinks_default_follows_the_probed_use_chroot`, `settle_use_chroot_takes_the_probe_result_for_an_unset_use_chroot`, `failed_chroot_probe_leaves_unset_numeric_ids_unforced`, `munge_prefix_dir_is_the_chroot_jails_entry`, `munge_prefix_dir_is_the_host_root_entry_without_chroot`. The refusals with `/rsyncd-munged` present were checked against 3.5.2 in a user-namespace chroot; CI cannot create `/rsyncd-munged` | the client stats `/rsyncd-munged` and exits 4 (options.c:2435-2443); the daemon stats it after the chroot and exits 4 with `@ERROR: daemon security issue -- contact admin` (clientserver.c:1074-1084); an unset `use chroot` becomes false when `chroot("/")` fails, before either default is read (clientserver.c:886-899, :1292-1295) | PR #8747 |
| `refuse options = delete` did not cover the `--remove-sent-files` spelling. A daemon refused `--remove-source-files` under that setting but accepted `--remove-sent-files`. Affected: v0.6.4 accepts it without the refusal, but its daemon ignores both spellings, so no file is removed (checked by running the v0.6.4 binary as the daemon); the option first removed files on the development branch with PR #7532, so from then until PR #8705 a client could delete pulled files despite the setting. No release deleted a file. Fixed: both spellings are refused with `The server is configured to refuse --delete`, before any file is listed. Checked against a 3.5.2 daemon and an oc daemon, each with a 3.5.2 and an oc client: refused, source file kept. Tests: `crates/test-support/tests/read_only_module_source_removal.rs` and the daemon unit tests in `crates/daemon/src/daemon/sections/tests.rs`. Remaining difference: oc exits 4 where 3.5.2 exits 10 over `rsync://` | `--remove-sent-files` sets `remove_source_files` (options.c:745), and a refused `delete` refuses it on the sender (options.c:2424-2431) | PR #8705 |

**New options in 3.5.0.** `--confine-root=DIR`, `--drop-D` / `--no-drop-D`, `--insecure-links` / `--no-insecure-links`, and the `auth digest`, `insecure links` and `proxy protocol hosts` daemon directives are implemented (PRs #7396, #7299, #7350, #7484, #7648). Like upstream, `--confine-root` and `--drop-D` are not forwarded to the remote side.

`--drop-D` makes a receiver refuse to create device and special files. It exists because `--no-D` on one end only desynchronises the file list: a `-D` sender writes rdev fields that a `--no-D` receiver never reads. `--drop-D` refuses the creation and leaves the wire format alone.

### rsync 3.5.1 fixes (21 Sep 2026)

3.5.1 raises the protocol to 33 and names no CVE ids. Its security-relevant fixes, from its `NEWS.md`:

| 3.5.1 fix | Status | Evidence |
|---|---|---|
| Explicit sender paths traverse symlinked ancestors without weakening scan confinement; `--files-from` entries are operator paths | Fixed | `--files-from` entries resolve through the ownership walk and are refused outside `--confine-root` (PR #8012). `relative-source-ancestor` passes on every leg that runs it. |
| `/dev/stdin`, `/dev/stdout`, `/dev/stderr` and `/dev/fd/N` work for pipes; `--read-batch` accepts a FIFO | Fixed | `pseudo-paths`, `read-batch-pipe` and `pseudo-paths-daemon` pass on every leg that runs them (PRs #8096, #8109). |
| `--max-alloc=0` means the maximum limit, not no limit | Fixed | PR #8011. `max-alloc-zero` passes on every leg that runs it. |
| `rrsync` restricted-root paths | Not applicable | oc-rsync ships no `rrsync`. |
| inetd mode only for a network stream on stdin | Fixed | PR #8011. `daemon-stdin-local-socket` passes on every leg. |
| `--contimeout` applies to daemon connections over `--rsh` only | Fixed | PR #8011. `contimeout-rsh` passes on every leg. |
| Partial-directory state is validated | Fixed | A block match with no basis file errors as upstream does (PR #8016), and a sender `NDX_DONE` ends the phase as in upstream `recv_files()` (PR #8075). `strict-basis` passes on every leg. |
| An alternate-destination leaf symlink is not followed as a basis | Fixed | `alt-dest-symlink-race` passes on every leg. |
| Undefined shifts in the bundled zlib | Not applicable | oc-rsync does not build upstream's bundled zlib. |

### rsync 3.5.2 fixes (4 Nov 2026)

3.5.2 keeps protocol 33 and fixes CVE-2026-119741 plus the security-relevant issues below:

| 3.5.2 fix | Status | Evidence |
|---|---|---|
| CVE-2026-119741: bound strong-checksum work on consecutive weak-checksum collisions | Fixed | As upstream's `hash_search()` does (match.c:363-376), after four consecutive offsets whose weak-checksum candidates all fail the strong check, the scan skips `block length - 1` bytes as literal data, clamped to the end of the file: the sender in `crates/matching/src/generator.rs`, the local copy in `crates/engine/src/local_copy/context_impl/delta_transfer.rs`. `crates/matching/tests/collision_skip_eof.rs` and `crates/transfer/tests/collision_skip_eof_parity.rs` pin the skip at the short final block, and `hashsearch-collision-skip` passes on every leg that runs it. |
| `--files-from` pull from a daemon module subdirectory read from the module root instead | Fixed | `crates/daemon/src/daemon/sections/module_access/client_args/path_resolution.rs` preserves module-relative paths for `--files-from` pulls. `daemon-files-from-subdir` passes on every leg. |
| Daemon receiver stack/memory overflow when queued deletion messages reach `--max-alloc` | Fixed | `crates/transfer/src/receiver/directory/deletion.rs` and `crates/daemon/src/daemon/sections/module_access/client_args/server_config.rs` track queued delete bytes against `--max-alloc` and suppress `MSG_DELETED` on quiet/non-itemize daemon transfers. `daemon-delete-msg-overflow` passes on every leg. |
| Escape terminal control characters in filenames and diagnostics | Fixed | `crates/logging/src/escape.rs` escapes C0/DEL/C1 control characters in output filenames and diagnostics. `output-control-chars` passes on every leg that runs it. |
| IPv6 forward-DNS matching in daemon `hosts allow` / `hosts deny` | Fixed | `HostnamePattern::forward_resolve_matches` (`crates/daemon/src/daemon/sections/config_helpers/host_pattern.rs`) compares each resolved record with the peer by family and skips an IPv6 record whose non-zero scope id differs from the peer's, as access.c:124-126 does; `a_scoped_record_on_another_interface_does_not_name_the_peer` and its control pin it. On glibc with `files` or DNS resolution the scope rule cannot fire: the files backend rejects a `%scope` in /etc/hosts and DNS carries no scope, so every record has scope 0. This was shown in an unprivileged network namespace with the same link-local address on two interfaces and `hosts: files`. |
| Daemon `--nice` / `rrsync` priority restriction | Fixed (`rrsync` half not applicable) | `crates/core/src/niceness.rs` rejects remote priority requests and non-19/non-idle daemon client requests. `niceness` passes on every leg. The `rrsync` half does not apply: oc-rsync ships no `rrsync`. |

No 3.5.2 testsuite cell fails on any leg. A future `fail` row would be listed, with cause and owner, by `awk '!/^#/ && $2=="fail" {print $1}' tools/ci/upstream-3.5.2-expect.*.txt | sort -u`.

### Earlier audits

The rsync 3.4.3 defense-in-depth audit, the path-syscall (`*at`) migration record for CVE-2026-29518 / CVE-2026-43619, and the rsync 3.4.2 audit list are kept in [`docs/audits/security-upstream-audit-history.md`](./docs/audits/security-upstream-audit-history.md).

## CVE Monitoring Process

Sources:

1. **rsync-announce**: https://lists.samba.org/mailman/listinfo/rsync-announce
2. **NVD**: https://nvd.nist.gov/vuln/search?query=rsync
3. **GitHub Security Advisories** for this repository
4. **Scheduled watcher**: [`upstream-release-watch.yml`](./.github/workflows/upstream-release-watch.yml) runs `tools/ci/check_upstream_release.sh` every Monday and opens a tracking issue when a new upstream rsync release ships

For each new upstream CVE:

1. Analyse the root cause (memory corruption, logic error, etc.)
2. Check whether oc-rsync has an equivalent code path
3. Check whether Rust's guarantees actually cover it (logic flaws are not covered)
4. Record the analysis in this file
5. If oc-rsync is affected, issue a security advisory and a fix

## Fuzzing

Three cargo-fuzz workspaces hold 36 targets. They are excluded from the main workspace and do not commit a `Cargo.lock`, so each fuzz build resolves a fresh lockfile.

| Workspace | Targets |
|---|---|
| `fuzz/` (26) | Protocol parsing: `varint_decode`, `multiplex_frame_parse`, `legacy_greeting`, `daemon_greeting`, `ndx_codec`, `protocol_wire`, `flist_entry_decode`, `incremental_flist`, `capability_flags`, `vstring`, `auth_response`, `connection_handoff`. Files and options: `batch_reader`, `bwlimit`, `acl_xattr_wire`, `filter_list_wire`, `buffered_map`. Compression: `decompressor_zlib`, `decompressor_zstd`, `zlib_token_decode`. SIMD parity: `simd_checksum_parity`. Differential against upstream: `filter_rules_vs_upstream`, `filter_differential`, `differential_outcome`, `differential_multiplex`, `differential_flist` |
| `crates/protocol/fuzz/` (8) | `fuzz_varint`, `fuzz_delta`, `fuzz_multiplex_frame`, `fuzz_legacy_greeting`, `file_entry_roundtrip`, `multiplex_frame_roundtrip`, `varint_roundtrip`, `negotiation_prologue` |
| `crates/filters/fuzz/` (2) | `fuzz_filter_parse`, `fuzz_filter_chain` |

Every target runs every day. [`fuzz-coverage-report.yml`](./.github/workflows/fuzz-coverage-report.yml) ("Fuzz Daily Sweep") fuzzes 31 of them for 120 seconds each, built from the workspaces' `[[bin]]` tables by `tools/ci/fuzz_target_matrix.py`, and fails on any crash, sanitizer report, timeout or OOM. The five differential targets run for longer in [`differential-fuzzer-overnight.yml`](./.github/workflows/differential-fuzzer-overnight.yml) and [`filter-fuzzer-overnight.yml`](./.github/workflows/filter-fuzzer-overnight.yml). See `fuzz/README.md` for how to run a target locally.

## Hardening Notes

### Buffer pool bounds checks

`recycle_buffer(buf_id)` in the io_uring path (`crates/fast_io/src/io_uring/buffer_ring/mod.rs`) validates that `buf_id` falls within the registered buffer pool and returns `BufferRingError::BufferIdOutOfRange` when it does not. The check runs in **both debug and release builds**, and the recycle is refused before any state is mutated, so a corrupted or attacker-influenced `buf_id` cannot advance the ring tail or write into kernel-shared memory.

### io_uring buffer-group ID namespace

io_uring buffer-group IDs (`bgid`) live in a 16-bit namespace. Allocation is capped at this bound, and exhaustion returns `BgidAllocError::Exhausted` rather than wrapping. Released ids go back to a free list. No production caller allocates one today: `BufferRing` and `BgidAllocator` appear only inside `fast_io` and its tests, so exhaustion is not a live operational condition (`docs/audits/bgid-lifecycle.md`, section 5). Peak-occupancy telemetry becomes relevant once per-session rings are wired in.

## Operator Guidance

### Daemon

- **Transport.** The daemon protocol over TCP is plaintext, like upstream: it authenticates but does not encrypt. On an untrusted network, bind the TCP listener to `127.0.0.1` or a private interface and reach it through an SSH tunnel (`ssh -L`), the SSH transport, the QUIC transport, or a TLS terminator such as `stunnel` or HAProxy / nginx in TCP mode. There is no TLS over TCP (the former `--ssl` / `client-tls` path was removed to match upstream); TLS is used only by QUIC.
- **Confinement.** `use chroot = yes`, and expose only the paths you need. Prefer `read only = yes` where possible.
- **Access control.** `hosts allow` / `hosts deny` run before authentication; `auth users` with a `secrets file` of mode `0600`, owned by the daemon user only. With `proxy protocol = true`, list the trusted proxies in `proxy protocol hosts`; left unset, every PROXY header is refused.
- **Identity mapping.** `numeric ids = yes` keeps uid/gid mapping independent of the daemon's `passwd`/`group`.
- **Options.** `refuse options = delete *` for read-only mirrors.

### Client

1. **Verify the server's identity**: use SSH for transport when possible
2. **Check `--delete` targets**: make sure you are syncing to the intended destination
3. **Review exclude patterns**: avoid transferring sensitive files by accident
4. **Confine untrusted transfers**: `--confine-root=DIR` confines every operator- and peer-supplied path beneath `DIR`, and `--drop-D` makes a receiver refuse device and special files

## Acknowledgments

Security researchers who have contributed to oc-rsync's security:
- (Your name could be here - report responsibly!)
