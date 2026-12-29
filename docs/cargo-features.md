# Cargo features

Most builds need none of this: `cargo build --release` gives the default set, which includes every optional protocol feature (ACLs, xattrs, zstd, lz4, iconv, QUIC, the built-in SSH client). Read on to build a smaller binary, to add an opt-in feature, or to work on one crate.

```sh
# Add a feature to the default set
cargo build --release --features sd-notify

# Choose the whole set, here without QUIC and the built-in SSH client
cargo build --release --no-default-features --features zstd,lz4,acl,xattr,iconv,parallel
```

How to read the table:

- **Crate(s)**: where the feature is declared. `workspace` means the top-level package, so `--features NAME` works from the repository root. For any other feature, name the crate and build the workspace: `cargo build --release --workspace --features compress/zstdmt`.
- **Default**: `yes` means the default `oc-rsync` build has it.
- **Status**: `experimental` features may change or go away.

| Feature | Crate(s) | Default | Purpose | Status |
|---------|----------|:-------:|---------|--------|
| `zstd` | workspace, `cli`, `core`, `engine`, `transfer`, `compress`, `protocol`, `batch` | yes | zstd codec and negotiation. | stable |
| `zstdmt` | `compress` | no | Multithreaded zstd, needed to honour `--compress-threads=N` above 0. | stable |
| `lz4` | workspace, `cli`, `core`, `engine`, `transfer`, `compress`, `protocol` | yes | LZ4 codec. | stable |
| `zlib-ng` | workspace, `core`, `engine`, `transfer`, `compress`, `protocol` | yes | SIMD `zlib-ng` C backend for zlib. `compress` and `protocol` enable it by default, so every build that links `core` uses it. | stable |
| `zlib-rs` | `compress`, `protocol` | no | Pure-Rust `zlib-rs` backend for zlib. | stable |
| `xattr` | workspace, `cli`, `core`, `engine`, `transfer`, `daemon`, `metadata` | yes | Extended attributes (`-X`); NTFS ADS on Windows. | stable |
| `acl` | workspace, `cli`, `core`, `engine`, `transfer`, `daemon`, `metadata` | yes | ACLs (`-A`) via `exacl`; NTFS ACLs via `windows-rs`. | stable |
| `iconv` | workspace, `cli`, `core`, `engine`, `transfer`, `daemon`, `protocol` | yes | Filename charset conversion (`--iconv`). | stable |
| `idn` | workspace, `core` | yes | IDNA A-label conversion of host names (upstream `SUPPORT_IDN`). Without it, hosts are used as typed and `--version` reports `no IDN`. | stable |
| `parallel` | workspace, `cli`, `core`, `engine`, `checksums`, `signature` | yes | Rayon-based parallel file and checksum work. | stable |
| `io_uring` | workspace, `core`, `transfer`, `fast_io` | yes | Linux 5.6+ batched I/O with runtime fallback. | stable |
| `sqpoll-mlock-basis` | `fast_io` | yes | Pins the mmap'd basis window with `mlock(2)` so an SQPOLL ring can stay on beside an mmap basis reader. | stable |
| `iocp` | workspace, `core`, `transfer`, `fast_io` | yes | Windows I/O Completion Ports. | stable |
| `copy_file_range` | workspace, `core`, `fast_io` | yes | Compatibility alias; the syscall is always compiled with runtime detection. | stable |
| `async` | workspace, `core`, `engine`, `daemon`, `bandwidth`, `protocol` | yes | tokio for async I/O paths. | stable |
| `embedded-ssh` | workspace, `cli`, `core`, `rsync_io` | yes | Built-in SSH client for `ssh://` operands. | stable |
| `ssh-config-parse` | `rsync_io` | yes | `ssh_config` reader for the embedded client and the SSH compression warning. | stable |
| `openssl` | workspace, `core`, `checksums` | no | MD4/MD5 through system OpenSSL. | stable |
| `openssl-vendored` | workspace, `core`, `checksums` | no | As `openssl`, statically linked. | stable |
| `sd-notify` | workspace, `core`, `daemon` | no | systemd `sd-notify` for the daemon. | stable |
| `quic` | workspace, `cli`, `core`, `daemon`, `rsync_io`, `transfer`, `test-support` | yes | QUIC transport (see [QUIC transport](../README.md#quic-transport)). | stable |
| `iouring-send-zc` | workspace, `core`, `fast_io` | yes | io_uring `SEND_ZC` socket writes (Linux 6.0+). Built in, but used only when the local node asks for zero-copy (see [Performance tuning](../README.md#performance-tuning)). | stable |
| `daemon-zero-copy` | `daemon` | yes | Lets a daemon sender use `SEND_ZC` when zero-copy is requested. | stable |
| `daemon-seccomp` | workspace, `core`, `daemon` | no | seccomp allowlist for daemon workers. Once compiled in, it is on at runtime; opt out with `OC_RSYNC_NO_SECCOMP=1`. | opt-in |
| `incremental-flist` | `transfer` | yes | Gates tests only. The incremental receiver is chosen at runtime from the negotiated flags. | stable |
| `lazy-metadata` | `engine` | yes | Defers `stat()` until metadata is needed. | stable |
| `mmap-free-basis` | workspace, `core`, `engine`, `fast_io` | no | Reads the basis without mmap, through io_uring where available or buffered I/O. | experimental |
| `multi-producer` | `engine` | no | Relaxes the single-producer invariant on `WorkQueueSender`. | experimental |
| `thread-slab-pool` | `engine`, `transfer` | no | Per-thread slab in front of `BufferPool`. | experimental |
| `parallel-delete-consumer` | `engine` | no | Parallel consumer for delete operations that keeps the wire order. | experimental |
| `vmsplice` | `fast_io`, `transfer` | no | Linux `vmsplice(2)` + `splice(2)` writer. | experimental |
| `dontcache` | `fast_io`, `transfer` | no | Linux 6.14+ `RWF_DONTCACHE` bulk writer that does not evict the page cache. | experimental |
| `macos-gcd` | `fast_io`, `transfer` | no | macOS Grand Central Dispatch `dispatch_io` disk writer. | experimental |
| `macos-kqueue` | `daemon` | no | macOS daemon accept loop on one `kqueue(2)` wait over all listeners. | experimental |
| `transmitfile` | `fast_io` | no | Windows `TransmitFile()` file-to-socket primitive. | experimental |
| `iouring-data-reads` / `iouring-data-writes` | `engine`, `fast_io` | no | Route large file reads or writes through io_uring. | experimental |
| `async-ssh` | `core`, `rsync_io` | no | Async SSH transport; enable at runtime with `OC_RSYNC_ASYNC_SSH=1`. | experimental |
| `async-daemon` | `cli`, `daemon` | no | tokio accept loop dispatching sync workers. | experimental |
| `concurrent-sessions` | `daemon` | no | Shared session state for multi-session daemons. | experimental |
| `tokio-transfer` | `protocol` | no | Async multiplex read leaf; not wired into a transfer path. | experimental |
| `tracing` | `core`, `engine`, `transfer`, `daemon`, `protocol`, `filters`, `logging`, `matching`, `signature` | no | Structured `tracing` instrumentation. | stable |

Not listed: `landlock` (`fast_io`), which `cli` and `daemon` always enable on Linux; `syscall_batch` (`fast_io`), an empty alias; `block2` (`fast_io`), the `macos-gcd` dependency; and the internal `serde`, `bench-internal`, `test-support` and `test-seams` features, and `daemon` (`test-support` crate).
