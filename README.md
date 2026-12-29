[![RepoGrade](https://www.repo-grade.com/api/badge/oferchen/rsync)](https://www.repo-grade.com/report/oferchen/rsync)
[![Ask DeepWiki](https://img.shields.io/badge/Ask-DeepWiki-blue)](https://deepwiki.com/oferchen/rsync)

[![CI](https://github.com/oferchen/rsync/actions/workflows/ci.yml/badge.svg?branch=master&event=push)](https://github.com/oferchen/rsync/actions/workflows/ci.yml?query=branch%3Amaster+event%3Apush)
[![Interop Validation](https://github.com/oferchen/rsync/actions/workflows/interop-validation.yml/badge.svg?branch=master)](https://github.com/oferchen/rsync/actions/workflows/interop-validation.yml?query=branch%3Amaster)
[![Upstream Rsync Testsuite 3.5.2](https://img.shields.io/github/actions/workflow/status/oferchen/rsync/upstream-testsuite-3.5.2.yml?branch=master&label=Upstream%20Rsync%20Testsuite%203.5.2)](https://github.com/oferchen/rsync/actions/workflows/upstream-testsuite-3.5.2.yml?query=branch%3Amaster)

[![Release](https://img.shields.io/github/v/release/oferchen/rsync?include_prereleases)](https://github.com/oferchen/rsync/releases)

# oc-rsync

`rsync` re-implemented in Rust: client, server and daemon in one binary. It speaks rsync protocols 28 through 33 and aims to be a drop-in replacement for upstream rsync. The reference version is rsync 3.5.3.

The binary is named **`oc-rsync`**, so it installs alongside the system `rsync` without conflict.

- [Status](#status)
- [Installation](#installation)
- [Usage](#usage)
- [Known limitations](#known-limitations)
- [Compatibility](#compatibility)
- [Security](#security)
- [Contributing](#contributing)

---

## Status

This page describes the `master` branch. The latest release is **0.6.4** (2026-07-18), and it is much older than `master`:

| | v0.6.4 | `master` |
|---|---|---|
| Reference version | rsync 3.4.4 | rsync 3.5.3 |
| Newest protocol | 32 | 33 |
| Peers | rsync 3.5.0 and older. Most transfers with 3.5.1 or newer fail; [#9540](https://github.com/oferchen/rsync/issues/9540) lists ways around it. | All versions from 2.6.1 |
| Fixes for the CVEs of rsync 3.5.0 to 3.5.3 | no | see [Security](#security) |

Everything merged since 0.6.4 is listed under *Unreleased* in the [CHANGELOG](./CHANGELOG.md).

What works on `master`:

| Area | Supported |
|---|---|
| **Transfer** | Local copy, push and pull over SSH, daemon push and pull, daemon over a remote shell (`host::module`) |
| **Delta** | Rolling and strong checksums, block matching, `--fuzzy`, `--inplace`, `--partial`, `--delay-updates` |
| **Metadata** | Permissions, times, ownership, ACLs (`-A`), xattrs (`-X`), `--iconv` |
| **File types** | Sparse files, hard links, symlinks, devices, FIFOs |
| **Deletion** | `--delete` (before, during, after, delay), `--delete-excluded` |
| **Selection** | `--filter`, `--exclude`, `--include`, `.rsync-filter`, `--files-from` |
| **Reference directories** | `--compare-dest`, `--copy-dest`, `--link-dest` |
| **Compression** | zlib, zstd and lz4, with negotiation and levels |
| **Checksums** | MD4, MD5, XXH3 and XXH128, with SIMD (AVX2, SSE2, NEON) |
| **Incremental recursion** | On by default, as in upstream. `OC_RSYNC_PULL_INC_RECURSE=0` turns it off for a pull. |
| **Batch** | `--write-batch`, `--only-write-batch`, `--read-batch` |
| **Daemon** | Modules, authentication, chroot, pre- and post-transfer commands, IPv4 and IPv6. One process per connection. Linux and macOS only. |
| **Path confinement** | `--confine-root`, `--drop-D`, `--insecure-links`; daemon `auth digest`, `insecure links`, `proxy protocol hosts` |

---

## Installation

### Homebrew (macOS)

```bash
brew tap oferchen/rsync https://github.com/oferchen/rsync
brew install oferchen/rsync/oc-rsync
```

When a release candidate is published, it has its own keg-only formula, `oc-rsync-rc`. It installs beside the stable formula and does not replace its `oc-rsync` link:

```bash
brew install oferchen/rsync/oc-rsync-rc
"$(brew --prefix oc-rsync-rc)/bin/oc-rsync" --version
```

### Prebuilt packages

Download from the [Releases](https://github.com/oferchen/rsync/releases) page:

| Platform | Formats |
|----------|---------|
| Linux (x86_64, aarch64) | `.deb`, `.rpm`, Alpine `.apk`, static musl `.tar.gz` |
| macOS (x86_64, aarch64) | `.tar.gz` |
| Windows (x86_64) | `.tar.gz`, `.zip` |

The Linux tarballs come in two variants. Take `*-musl.tar.gz` unless you want MD4 and MD5 from OpenSSL; `*-musl-openssl.tar.gz` has OpenSSL linked in statically. Neither needs a system library.

File names without a suffix are built with stable Rust and are the recommended ones. `-beta` and `-nightly` name the Rust toolchain, not the maturity of oc-rsync.

### Build from source

Requires Rust **1.101** or newer. The repository pins 1.101.0 in `rust-toolchain.toml`. You also need a C compiler and CMake.

```bash
git clone https://github.com/oferchen/rsync.git
cd rsync
cargo build --release      # binary: target/release/oc-rsync
```

The default features fit most users. To choose them yourself, see [Cargo features](./docs/cargo-features.md).

---

## Usage

Works like `rsync`:

```bash
# Local sync
oc-rsync -av ./source/ ./dest/

# Remote pull / push over SSH
oc-rsync -av user@host:/remote/path/ ./local/
oc-rsync -av ./local/ user@host:/remote/path/

# Daemon pull / push
oc-rsync -av rsync://host/module/ ./local/
oc-rsync -av ./local/ rsync://host/module/

# Daemon over remote shell
oc-rsync -av host::module/path/ ./local/

# Run as a daemon
oc-rsync --daemon --config=/etc/oc-rsync/oc-rsyncd.conf

# Compression, checksum-based sync with deletion
oc-rsync -avz --compress-level=3 ./source/ ./dest/
oc-rsync -avc --delete ./source/ ./dest/

# Batch mode (record and replay)
oc-rsync -av --write-batch=changes ./source/ ./dest/
oc-rsync -av --read-batch=changes ./other-dest/
```

`oc-rsync --help` lists all options; those that rsync does not have are under *oc-rsync extensions*. The [manual page](./docs/oc-rsync.1.md) describes each one.

### SSH transports

- **`host:path`** runs the system `ssh`, like upstream. `-e`/`--rsh` and `RSYNC_RSH` choose another remote shell. Messages of the remote shell go straight to your terminal.
- **`ssh://[user@]host[:port]/path`** is an oc-rsync extension. It uses a built-in client based on [`russh`](https://crates.io/crates/russh) and starts no subprocess. It cannot be combined with `-e`/`--rsh` or `RSYNC_RSH`.

The built-in client supports keys (RSA, ED25519, ECDSA), passwords and `SSH_AUTH_SOCK` agents. It reads `~/.ssh/config` and `/etc/ssh/ssh_config`, including `Host`, `Match`, `Include`, `ProxyCommand` and `ProxyJump`. It does not offer OpenSSH certificates.

More: [SSH transport](./docs/ssh-transport.md), [`ssh_config` support](./docs/ssh-config-embedded.md), and the [plan for an async-native path](./docs/design/russh-async-native-path.md).

### QUIC transport

oc-rsync can carry the daemon protocol over QUIC (TLS 1.3 over UDP) instead of plain TCP. Upstream rsync has no QUIC transport, so both ends must be oc-rsync. The first release after v0.6.4 will include it. It is used only when you ask for it: the client needs a `quic://` operand or `--quic`, and the daemon listens on UDP only when a certificate and key are set.

In the global section of `oc-rsyncd.conf`:

```ini
quic cert file = /etc/oc-rsync/server-cert.pem
quic key file  = /etc/oc-rsync/server-key.pem
# Optional: require client certificates (mutual TLS)
# quic client ca file = /etc/oc-rsync/client-ca.pem
```

On the client:

```sh
oc-rsync -av --quic-ca ca-cert.pem quic://host/module/ dest/
oc-rsync -av --quic --quic-ca ca-cert.pem host::module/ dest/
```

- Open UDP on the daemon's port (873, or `quic port`).
- `--quic-ca` is required. There is no default trust, no trust on first use, and the system trust store is not read.
- A failed QUIC connection exits 5. It never falls back to TCP.
- The daemon certificate must be `CA:FALSE`. A plain `openssl req -x509` does not produce that.

[`docs/quic-transport.md`](./docs/quic-transport.md) is the full guide: making certificates, client certificates, every directive and option, congestion control, error messages and limits.

### Linux io_uring

On Linux 5.6 and newer, oc-rsync uses io_uring where the kernel allows it, and falls back to `read(2)` and `write(2)` otherwise. `--io-uring` requires it, `--no-io-uring` never uses it, and `--version` shows the active backend. Some operations need a newer kernel; see the [table of kernel versions](./docs/audit/iouring-opcode-kernel-floor.md). The minimum is set in [`config.rs`](./crates/fast_io/src/io_uring/config.rs).

### Performance tuning

**Compress once.** `ssh -C` (or `Compression yes` in `ssh_config`) together with `-z` compresses the same bytes twice. Use one, usually `-z`. oc-rsync warns when it sees both layers, but does not turn either off.

```sh
oc-rsync -avz user@host:/src/ /dst/               # good
oc-rsync -avz -e 'ssh -C' user@host:/src/ /dst/   # bad: compressed twice
```

**Parallel delta.** For source files of 64 MiB and more, the sender scans with several cores. This saves time, not memory: peak memory grows with the file size. `--no-parallel-delta` uses one core. The scan also stays on one core with `--inplace`, and when the receiver's old file has repeated blocks.

**Checksum threads.** `--checksum-threads=N` limits the threads that hash an existing file for the delta. The default uses the available cores for large files; `1` uses one.

**Zero-copy sends.** `--zero-copy` lets io_uring send file data without a copy (`SEND_ZC`, Linux 6.0 and newer). It is off by default, because it made a 2 GiB daemon pull over loopback slower. Each side decides for itself: use `oc-rsync --daemon --zero-copy`, `--rsync-path='oc-rsync --zero-copy'`, or `OC_RSYNC_ZERO_COPY=on|off|auto`. See the [design note](./docs/design/iouring-send-zc.md).

---

## Known limitations

- **Options new in rsync 3.5.3 are missing.** oc-rsync has the options of 3.5.2. It does not have these, none of which rsync turns on by default: `--chmod-dest`, `--compare-dest-per-dir`, `--copy-dest-per-dir`, `--file-transfer-budget`, `--fuzzy-tree`, `--ignore-non-existing-directory`, `--placement-log`, `--preserve-nodump`, `--skip-dir-with`, `--stream-source`, `--stream-size`, `--stream-timeout`, `--time-only`, `--update-links`. The SHA-256 and SHA-3 transfer checksums, `unix:` host rules and PAM are missing too; a daemon module with `use pam = yes` is refused.
- **Not every behaviour change of 3.5.3 is in yet.** The comparison tests and the upstream test suite in CI still use 3.5.2; the interop runs include 3.5.3.
- **Known defects** are in the [issue tracker](https://github.com/oferchen/rsync/issues). Read it before you use `--delete`, `--backup` or `--remove-source-files` on data that has no other copy.
- **Daemon traffic over TCP is not encrypted**, like upstream. Use SSH, QUIC, or a TLS proxy such as `stunnel`, HAProxy or nginx in front of the daemon.
- **A daemon without `log file` logs nothing.** Upstream writes to syslog. Set `log file` ([#9750](https://github.com/oferchen/rsync/issues/9750)).
- **Windows** has no daemon mode, no ownership, and no devices or FIFOs. See [Platform support](#platform-support).
- **Buffer pool variables** (`OC_RSYNC_BUFFER_POOL_SIZE`, `OC_RSYNC_BUFFER_POOL_MEMORY_CAP`, `OC_BUFFER_POOL_BLOCK_SIZE`) do not change the io_uring registered buffers, whose size is fixed. [Buffer groups](./docs/audits/bgid-lifecycle.md) are not used by any transfer.

Deliberate differences are not defects. [Differences from rsync 3.5.2](docs/differences-from-rsync-3.5.2.md) lists them, together with the extensions.

---

## Compatibility

### Protocol and interop

oc-rsync offers protocol 33 and uses the lower of its own version and the peer's.

| Protocol | Upstream versions | Status | Tested against |
|----------|-------------------|--------|----------------|
| 33 | 3.5.1 - 3.5.3 | Supported (default) | 3.5.1, 3.5.2 and 3.5.3; upstream's own suite from 3.5.2 |
| 32 | 3.4.x, 3.5.0 | Supported | 3.4.4 and 3.5.0 |
| 31 | 3.1.x - 3.3.x | Supported | 3.1.3 |
| 30 | 3.0.x | Supported | 3.0.9 |
| 29 | 2.6.4 - 2.6.9 | Supported | 2.6.9, and recorded bytes |
| 28 | 2.6.1 - 2.6.3 | Supported | 2.6.3, and recorded bytes |
| <= 27 | 2.6.0 and older | Not supported | |

CI pushes to and pulls from each of these releases; [`tools/ci/run_interop.sh`](./tools/ci/run_interop.sh) holds the version list. Releases from 3.4.4 on also run an extended set of scenarios. The [interop matrix](./docs/user/interop-compatibility-matrix.md) has the detail. Version differences are `protocol_version` checks in the wire code, for example in [`zlib_codec.rs`](./crates/protocol/src/wire/compressed_token/zlib_codec.rs).

### Upstream testsuite

CI also runs upstream's own test suite with `oc-rsync` in place of `rsync`. It is the suite of rsync **3.5.2**. rsync 3.5.3 rebuilt its suite, and the move to it is a separate change.

There are eight legs: {Linux, macOS} x {non-root, root} x {pipe, TCP daemon transport}. All eight are required checks on pull requests, and [`upstream-testsuite-3.5.2.yml`](./.github/workflows/upstream-testsuite-3.5.2.yml) runs them every night. A pipe leg runs all 376 tests. A TCP leg runs the 168 tests that start a daemon.

| leg | pass | fail | skip |
|---|---:|---:|---:|
| Linux, non-root, pipe | 288 | 0 | 88 |
| Linux, root, pipe | 319 | 0 | 57 |
| Linux, non-root, tcp | 136 | 0 | 32 |
| Linux, root, tcp | 156 | 0 | 12 |
| macOS, non-root, pipe | 260 | 0 | 116 |
| macOS, root, pipe | 290 | 0 | 86 |
| macOS, non-root, tcp | 133 | 0 | 35 |
| macOS, root, tcp | 151 | 0 | 17 |

A skipped test did not run, so it proves nothing. The expected outcome of every test is committed, and any change turns the leg red, also an unexpected pass. To count a leg, or to list failing tests:

```sh
awk '!/^#/ && NF {c[$2]++; t++} END {print t, c["pass"], c["fail"], c["skip"]}' \
  tools/ci/upstream-3.5.2-expect.nonroot.txt
awk '!/^#/ && $2=="fail" {print $1}' tools/ci/upstream-3.5.2-expect.*.txt | sort -u
```

### Platform support

| Platform | Tier | Notes |
|---|---|---|
| Linux x86_64 / aarch64 | **Tier 1** | io_uring, Landlock sandbox for servers and daemons. Required CI runs all tests. |
| macOS x86_64 / aarch64 | **Tier 1** | `clonefile`, `fcopyfile`, ACLs, xattrs and AppleDouble (`._foo`) files. Required CI runs the tests of `core`, `engine`, `cli`, `metadata`, `apple-fs`, `fast_io` and `test-support`, and those of `rsync_io` with QUIC. |
| Windows x86_64 | **Tier 2** | Client and remote-shell server; `--daemon` is refused. IOCP, `CopyFileExW`, ReFS block clone. Required CI runs all tests. |

| Feature | Linux | macOS | Windows | Notes |
|---------|:-----:|:-----:|:-------:|-------|
| Permissions (`-p`) | ✓ | ✓ | ⚠ | Windows keeps only the read-only flag. |
| Times (`-t`) | ✓ | ✓ | ✓ | Nanoseconds; NTFS stores steps of 100 ns. |
| Ownership (`-o`/`-g`) | ✓ | ✓ | ✗ | |
| ACLs (`-A`) | ✓ | ✓ | ⚠ | Windows keeps NTFS allow entries. It drops deny and inherited entries, the SACL, rights other than `rwx` and unknown accounts, with a warning ([detail](docs/design/windows-ntfs-acl-support.md)). |
| Xattrs (`-X`) | ✓ | ✓ | ✓ | NTFS alternate data streams on Windows. |
| Hard links (`-H`) | ✓ | ✓ | ✓ | |
| Symlinks (`-l`) | ✓ | ✓ | ⚠ | Windows file links need Administrator or Developer Mode; without it they are skipped with a warning, exit 23. Without that right, a directory link becomes a junction. |
| Devices, FIFOs (`-D`) | ✓ | ✓ | ✗ | |
| Sparse files (`-S`) | ✓ | ✓ | ⚠ | On Windows only a local copy marks the file sparse. |
| Daemon (`--daemon`) | ✓ | ✓ | ✗ | |
| Async I/O | ✓ io_uring | ✗ | ⚠ IOCP | IOCP serves receiver writes and sender reads of 1 MiB and more, not sockets ([path map](docs/audits/windows-io-path-map.md)). |
| Reflink / clone | ✓ `FICLONE` | ✓ `clonefile` | ⚠ ReFS only | |
| Optimized copy | ✓ `copy_file_range` | ✓ `fcopyfile` | ✓ `CopyFileExW` | Each falls back to standard I/O. |

✓ supported, ⚠ partial, ✗ not available.

More: [tier definitions](docs/design/platform-tiers.md), [Windows support matrix](docs/user/windows-support-matrix.md), [Windows stub inventory](docs/audits/win-tier2-stub-inventory.md).

### Performance

![Benchmark: oc-rsync vs upstream rsync](https://github.com/oferchen/rsync/releases/latest/download/benchmark.png)

The chart belongs to the [latest release](https://github.com/oferchen/rsync/releases/latest). Up to v0.6.4 it compares with rsync 3.4.4 only. Later releases are measured by [`benchmark.yml`](./.github/workflows/benchmark.yml) against rsync 3.5.2, 3.5.1 and 3.4.4 (not yet 3.5.3), for local, SSH and daemon transfers, with elapsed time and peak memory. `benchmark_report.md` in each release says what was measured.

---

## Security

Only `master` has the fixes below; v0.6.4 is older than rsync 3.5.0.

| Upstream release | State in oc-rsync |
|---|---|
| 3.5.3 | Both CVEs fixed (CVE-2026-155834, CVE-2026-155835) |
| 3.5.2 | CVE-2026-119741 fixed, with the other security fixes of that release |
| 3.5.1 | Names no CVE. Of nine security fixes, seven are in and two do not apply. |
| 3.5.0 | 33 CVEs: 23 fixed, 7 partially fixed, 1 not vulnerable, 2 do not apply |
| 3.4.3 and older | 12 CVEs: 3 fixed, 2 mitigated, 2 partially fixed, 5 not vulnerable |

"Partially fixed" means that the reported path is closed but a related one is still open. Most of the open ones need a directory that another user swaps for a symlink during the run. [Open security issues](./SECURITY.md#open-security-issues) lists them and says what to avoid until they are fixed.

[`SECURITY.md`](./SECURITY.md) has the evidence for each CVE, the remaining gaps, the policy for unsafe code, fuzzing, and **how to report a vulnerability**. The [CVE matrix](./docs/audits/cve-uts351-matrix.md) maps each CVE up to rsync 3.5.1 to its upstream fix and to tests.

---

## Contributing

1. Fork and create a feature branch.
2. Install Rust 1.101.0 (pinned in `rust-toolchain.toml`) and [`cargo-nextest`](https://nexte.st/), then run:
   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --all-features --no-deps -- -D warnings
   cargo nextest run -p <crate> --all-features
   ```
   CI runs the whole workspace.
3. Open a PR with a conventional-commit prefix. Describe changes in behaviour and their effect on interop.

Sixteen checks must pass before a merge: formatting and lints, the tests on Linux, Linux musl, macOS and Windows, interop, the audit of unsafe code, documentation links, and the eight [upstream testsuite](#upstream-testsuite) legs. [`TESTING.md`](./docs/contributing/TESTING.md) shows how to list them.

Start with [`CONTRIBUTING.md`](./CONTRIBUTING.md) and the [onboarding guide](./docs/contributing/ONBOARDING.md).

### Project layout

```text
src/bin/oc-rsync.rs     # Entry point
crates/cli/             # CLI flags, help, output formatting
crates/core/            # Orchestration facade, session management, config
crates/daemon/          # Daemon mode, module access control, systemd
crates/transfer/        # Generator, receiver, delta transfer pipeline
crates/engine/          # Local copy executor, sparse writes, temp-file commit
crates/protocol/        # Wire protocol (v28-33), multiplex framing
crates/rsync_io/        # SSH, TCP and QUIC transports, handshake
crates/matching/        # Delta matching and block search
crates/signature/       # Signature layout and block-size calculations
crates/checksums/       # Rolling and strong checksums (MD4, MD5, XXH3, SIMD)
crates/compress/        # zstd, lz4, zlib compression codecs
crates/filters/         # Include/exclude pattern engine, .rsync-filter
crates/metadata/        # Permissions, uid/gid, mtime, ACLs, xattrs
crates/batch/           # Batch file read/write support
crates/bandwidth/       # Bandwidth limiting and rate control
crates/fast_io/         # Platform I/O (io_uring, IOCP, copy_file_range), path confinement
crates/platform/        # Process, identity, environment and signal FFI
crates/apple-fs/        # macOS file name normalization, AppleDouble files
crates/logging/         # Logging macros and verbosity control
crates/logging-sink/    # Message sink and output formatting
crates/branding/        # Binary naming and version metadata
crates/embedding/       # Programmatic entry points for library usage
crates/test-support/    # Shared test utilities (dev-dependency only)
```

The main dependencies run in this direction:

```text
cli -> daemon -> core -> transfer -> engine -> matching -> signature -> protocol
                 core -> rsync_io -> protocol
                         transfer, engine -> metadata -> platform
```

API documentation: `cargo doc --workspace --no-deps --open`.

---

## License

GNU GPL v3.0 or later. See [`LICENSE`](./LICENSE).

---

## Acknowledgements

Inspired by [`rsync`](https://rsync.samba.org/) by Andrew Tridgell and the Samba team.

Internal matching-engine optimisations adapted from [`zsync`](http://zsync.moria.org.uk/) by Colin Phipps. They change only in-memory lookups, so the default wire format stays pure rsync.

Thanks to **Pieter** for his heroic patience in enduring months of my rsync commentary.
Thanks to **Elad** for his endless patience hearing rsync protocol commentary as I'm introduced to it.
