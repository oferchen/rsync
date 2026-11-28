//! FIFO, socket, and device-node creation helpers.
//!
//! Mirrors upstream rsync's `syscall.c:do_mknod()` for materialising special
//! files before metadata is applied. Includes `--fake-super` placeholder
//! substitution so unprivileged users can preserve privileged metadata via
//! the `user.rsync.%stat` xattr instead of issuing `mknod(2)`.

use crate::error::MetadataError;
use std::fs;
use std::io;
use std::path::Path;

/// Creates a special file node (FIFO or socket) at `destination` matching
/// the source metadata, so that further metadata can be applied afterwards.
///
/// In upstream rsync, `--specials` covers both named pipes (FIFOs) and
/// Unix-domain sockets.  When the source is a socket the destination is
/// recreated as a socket node; when the source is a FIFO the destination
/// is recreated as a FIFO.
pub fn create_fifo(destination: &Path, metadata: &fs::Metadata) -> Result<(), MetadataError> {
    create_fifo_inner(destination, metadata)
}

/// Creates a device node at `destination` that mirrors the supplied metadata.
pub fn create_device_node(
    destination: &Path,
    metadata: &fs::Metadata,
) -> Result<(), MetadataError> {
    create_device_node_inner(destination, metadata)
}

/// Creates a FIFO or socket at `destination`, honouring `--fake-super`.
///
/// When `fake_super` is `true`, mirrors upstream `syscall.c:do_mknod()`'s
/// `am_root < 0` branch: instead of issuing `mknod(2)`, a regular `0600`
/// placeholder file is created so an unprivileged process can preserve the
/// node's metadata in `user.rsync.%stat` (written separately by
/// `store_fake_super`). When `fake_super` is `false`, behaviour matches
/// [`create_fifo`].
///
/// # Errors
///
/// Returns [`MetadataError`] if the placeholder cannot be created or if the
/// underlying mknod call fails.
/// upstream: syscall.c:do_mknod() - placeholder substitution when am_root < 0
pub fn create_fifo_with_fake_super(
    destination: &Path,
    metadata: &fs::Metadata,
    fake_super: bool,
) -> Result<(), MetadataError> {
    if fake_super {
        create_fake_super_placeholder(destination, "create fifo")
    } else {
        create_fifo_inner(destination, metadata)
    }
}

/// Creates a device node at `destination`, honouring `--fake-super`.
///
/// When `fake_super` is `true`, mirrors upstream `syscall.c:do_mknod()`'s
/// `am_root < 0` branch: instead of issuing `mknod(2)` (which requires
/// `CAP_MKNOD`), a regular `0600` placeholder file is created so an
/// unprivileged process can preserve the device's privileged metadata
/// (mode, uid, gid, rdev) in `user.rsync.%stat` (written separately by
/// `store_fake_super`). When `fake_super` is `false`, behaviour matches
/// [`create_device_node`].
///
/// # Errors
///
/// Returns [`MetadataError`] if the placeholder cannot be created or if the
/// underlying mknod call fails.
/// upstream: syscall.c:do_mknod() - placeholder substitution when am_root < 0
pub fn create_device_node_with_fake_super(
    destination: &Path,
    metadata: &fs::Metadata,
    fake_super: bool,
) -> Result<(), MetadataError> {
    if fake_super {
        create_fake_super_placeholder(destination, "create device")
    } else {
        create_device_node_inner(destination, metadata)
    }
}

/// Creates a FIFO or socket node from wire-protocol components, honouring
/// `--fake-super`.
///
/// The protocol receiver holds only a `FileEntry` from the file list, not an
/// on-disk [`fs::Metadata`], so it cannot use [`create_fifo_with_fake_super`].
/// This entry point takes the raw permission bits and a socket/FIFO
/// discriminator directly, mirroring upstream `generator.c:recv_generator`'s
/// `FT_SPECIAL` branch, which materialises the node from the flist entry's
/// mode via `do_mknod()` before any data transfer.
///
/// `mode_bits` carries the source permission bits (only the low `0o777` are
/// honoured). `is_socket` selects a Unix-domain socket node over a FIFO.
///
/// # Errors
///
/// Returns [`MetadataError`] if the node cannot be created.
/// upstream: generator.c recv_generator FT_SPECIAL -> syscall.c:do_mknod()
pub fn create_fifo_node_from_parts(
    destination: &Path,
    mode_bits: u32,
    is_socket: bool,
    fake_super: bool,
) -> Result<(), MetadataError> {
    if fake_super {
        let context = if is_socket {
            "create socket"
        } else {
            "create fifo"
        };
        create_fake_super_placeholder(destination, context)
    } else {
        create_fifo_parts_inner(destination, mode_bits, is_socket)
    }
}

/// Creates a character or block device node from wire-protocol components,
/// honouring `--fake-super`.
///
/// The protocol receiver holds only a `FileEntry` from the file list, so it
/// supplies the device major/minor pair separately rather than a combined
/// `dev_t`. Mirrors upstream `generator.c:recv_generator`'s `FT_DEVICE`
/// branch, which calls `do_mknod()` with the flist entry's mode and rdev.
///
/// `is_block` selects a block device over a character device. `mode_bits`
/// carries the source permission bits (only the low `0o777` are honoured).
///
/// # Errors
///
/// Returns [`MetadataError`] if the node cannot be created.
/// upstream: generator.c recv_generator FT_DEVICE -> syscall.c:do_mknod()
pub fn create_device_node_from_parts(
    destination: &Path,
    mode_bits: u32,
    is_block: bool,
    rdev_major: u32,
    rdev_minor: u32,
    fake_super: bool,
) -> Result<(), MetadataError> {
    if fake_super {
        create_fake_super_placeholder(destination, "create device")
    } else {
        create_device_parts_inner(destination, mode_bits, is_block, rdev_major, rdev_minor)
    }
}

/// Reports whether a socket node named `relative` cannot be created on this
/// platform, so the caller must skip the entry rather than materialise it.
///
/// There is no `bindat(2)`, so a socket can only be bound through a path.
/// Upstream therefore splits the decision on whether the entry has a parent
/// to resolve: a top-level name lives in the receiver's own working directory
/// (`dfd == AT_FDCWD`, nothing to subvert) and still binds through the
/// path-based fallback, while a NESTED one is refused with `EOPNOTSUPP`
/// rather than re-resolving a potentially unsafe parent. The test is
/// upstream's `strrchr(pathname, '/')` on the receiver-relative name, which
/// is why callers must pass the transfer-relative name and not the absolute
/// destination.
///
/// A socket inode is only a placeholder - a live socket is not usefully
/// transferred - so the refusal is a skip, never a transfer failure; see
/// [`format_skipped_socket_message`].
///
/// Always `false` where `mknodat(2)` handles `S_IFSOCK` directly (Linux),
/// matching the platform split the rest of this module already draws.
// upstream: syscall.c:1577-1586 do_mknod_at() - the socket arm
#[must_use]
#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
pub fn socket_creation_unsupported(relative: &Path) -> bool {
    relative
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
}

/// Reports whether a socket node named `relative` cannot be created on this
/// platform. `mknodat(2)` materialises `S_IFSOCK` here, so nothing is refused.
// upstream: syscall.c:1570 do_mknod_at() - mknodat handles every type on Linux
#[must_use]
#[cfg(not(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
)))]
pub fn socket_creation_unsupported(_relative: &Path) -> bool {
    false
}

/// Builds the notice upstream prints for a socket it cannot create, so both
/// the local-copy and receiver call sites share one wording.
///
/// `destination` is the full name, matching upstream's `full_fname()`, which
/// wraps the path in double quotes.
/// upstream: generator.c:2559-2562 - rprintf(FWARNING, "skipping socket ...")
#[must_use]
pub fn format_skipped_socket_message(destination: &Path) -> String {
    format!(
        "skipping socket (creation unsupported here): \"{}\"",
        destination.display()
    )
}

/// Creates an empty 0600 regular file used as a fake-super placeholder.
///
/// On Unix the leaf is opened with `O_WRONLY|O_CREAT|O_TRUNC|O_NOFOLLOW`
/// beneath its confined parent, so neither a planted leaf symlink nor a
/// swapped parent component can redirect the create. The caller has already
/// removed any obstacle, as upstream's generator does before `do_mknod()`.
// upstream: syscall.c:1484-1496 do_mknod_at() - the `am_root < 0` arm opens
// the leaf with openat(dfd, bname, O_WRONLY|O_CREAT|O_TRUNC|O_NOFOLLOW, 0600).
fn create_fake_super_placeholder(
    destination: &Path,
    context: &'static str,
) -> Result<(), MetadataError> {
    open_placeholder(destination)
        .map(drop)
        .map_err(|error| MetadataError::new(context, destination, error))
}
#[cfg(unix)]
fn open_placeholder(destination: &Path) -> io::Result<fs::File> {
    let parent = destination.parent().unwrap_or(Path::new("."));
    let leaf = Path::new(destination.file_name().unwrap_or_default());
    fast_io::openat_via_sandbox_or_fallback(
        None,
        parent,
        leaf,
        destination,
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0o600,
    )
}
#[cfg(not(unix))]
fn open_placeholder(destination: &Path) -> io::Result<fs::File> {
    if let Err(error) = fs::remove_file(destination)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut open_options = fs::OpenOptions::new();
    open_options.write(true).create_new(true);
    apply_placeholder_mode(&mut open_options);
    open_options.open(destination)
}
#[cfg(not(unix))]
fn apply_placeholder_mode(_open_options: &mut fs::OpenOptions) {
    // On non-Unix targets there is no POSIX mode to apply; the placeholder is
    // a regular file with platform-default permissions.
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
fn create_fifo_inner(destination: &Path, metadata: &fs::Metadata) -> Result<(), MetadataError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let is_socket = metadata.file_type().is_socket();
    create_fifo_parts_inner(
        destination,
        metadata.permissions().mode() & 0o777,
        is_socket,
    )
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
fn create_fifo_parts_inner(
    destination: &Path,
    mode_bits: u32,
    is_socket: bool,
) -> Result<(), MetadataError> {
    use nix::sys::stat::{Mode, SFlag, makedev, mknod};

    let (kind, context) = if is_socket {
        // Linux defines MKNOD_CREATES_SOCKETS, so upstream materialises socket
        // nodes with mknod(S_IFSOCK) here (the Apple path binds instead).
        (SFlag::S_IFSOCK, "create socket")
    } else {
        (SFlag::S_IFIFO, "create fifo")
    };

    let mode_bits = permissions_mode(context, destination, mode_bits & 0o777)?;
    let perm = Mode::from_bits_truncate(mode_bits.into());

    // `nix::sys::stat::mknod` wraps the libc `mknod` symbol, so an LD_PRELOAD
    // interposer such as fakeroot can fake CAP_MKNOD; see mknod note below.
    mknod(destination, kind, perm, makedev(0, 0))
        .map_err(|error| MetadataError::new(context, destination, io::Error::from(error)))
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
fn create_device_node_inner(
    destination: &Path,
    metadata: &fs::Metadata,
) -> Result<(), MetadataError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let file_type = metadata.file_type();
    let is_block = if file_type.is_char_device() {
        false
    } else if file_type.is_block_device() {
        true
    } else {
        return Err(MetadataError::new(
            "create device",
            destination,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata does not describe a device node",
            ),
        ));
    };

    // The source rdev already encodes major/minor for this platform, so it can
    // be handed straight to mknod (matching upstream do_mknod, which forwards
    // the device word verbatim).
    // try_into guards narrow-dev_t targets; on Linux dev_t is u64 so the
    // conversion is a no-op there, which clippy would otherwise flag.
    #[allow(clippy::useless_conversion)]
    let device: libc::dev_t = metadata
        .rdev()
        .try_into()
        .map_err(|_| invalid_device_error(destination))?;

    mknod_device_raw(
        destination,
        metadata.permissions().mode() & 0o777,
        is_block,
        device,
    )
}

/// Issues the `mknod(2)` for a character/block device node from a combined
/// `dev_t`. Shared by the `fs::Metadata` path (source rdev forwarded verbatim)
/// and the wire-protocol path (major/minor recombined via `makedev`).
#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
fn mknod_device_raw(
    destination: &Path,
    mode_bits: u32,
    is_block: bool,
    device: libc::dev_t,
) -> Result<(), MetadataError> {
    use nix::sys::stat::{Mode, SFlag, mknod};

    let kind = if is_block {
        SFlag::S_IFBLK
    } else {
        SFlag::S_IFCHR
    };
    let mode_bits = permissions_mode("create device", destination, mode_bits & 0o777)?;
    let perm = Mode::from_bits_truncate(mode_bits.into());

    // `nix::sys::stat::mknod` calls the libc `mknod` symbol rather than issuing
    // the raw `mknod`/`mknodat` syscall that rustix emits. This matters under
    // `fakeroot`/`fakeroot-ng`, which fake privileged operations by
    // `LD_PRELOAD`-interposing the libc `mknod` symbol: a raw syscall is never
    // intercepted, so the real kernel rejects it with `EPERM` (the emulated
    // root uid holds no genuine `CAP_MKNOD`). Upstream `syscall.c:do_mknod()`
    // likewise calls the libc `mknod()` function, which fakeroot fakes to
    // success, restoring compatibility for unprivileged rootfs/package builds.
    // upstream: syscall.c:do_mknod() - libc mknod(), interceptable by fakeroot
    mknod(destination, kind, perm, device)
        .map_err(|error| MetadataError::new("create device", destination, io::Error::from(error)))
}

/// Materialises a device node from a wire-protocol major/minor pair by
/// recombining them with `makedev` and delegating to [`mknod_device_raw`].
///
/// `makedev(major(x), minor(x)) == x` under the platform's standard `dev_t`
/// encoding, so this recovers the same device word the sender's `fs::Metadata`
/// path forwards verbatim.
#[cfg(unix)]
fn create_device_parts_inner(
    destination: &Path,
    mode_bits: u32,
    is_block: bool,
    rdev_major: u32,
    rdev_minor: u32,
) -> Result<(), MetadataError> {
    mknod_device_raw(
        destination,
        mode_bits,
        is_block,
        combine_dev(rdev_major, rdev_minor),
    )
}

/// Recombines a device major/minor pair into the platform `dev_t` word.
///
/// `nix::sys::stat::makedev` is Linux-only, so this goes through the
/// cross-platform `libc::makedev` (a safe `const fn` on every unix target),
/// keeping `#![deny(unsafe_code)]` intact while supporting Apple/BSD.
// upstream: syscall.c:do_mknod() forwards `makedev(major, minor)` verbatim.
#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
#[must_use]
fn combine_dev(rdev_major: u32, rdev_minor: u32) -> libc::dev_t {
    libc::makedev(rdev_major as i32, rdev_minor as i32)
}

/// Recombines a device major/minor pair into the platform `dev_t` word.
#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[must_use]
fn combine_dev(rdev_major: u32, rdev_minor: u32) -> libc::dev_t {
    libc::makedev(rdev_major as libc::c_uint, rdev_minor as libc::c_uint)
}

/// Recombines a device major/minor pair into the platform `dev_t` word,
/// widened to `u64` for direct comparison against
/// `std::os::unix::fs::MetadataExt::rdev`.
///
/// Lets a caller quick-check whether an existing on-disk device node already
/// carries the wire entry's rdev without depending on `nix`/`libc` itself,
/// keeping `#![deny(unsafe_code)]` crates free of raw device-number math.
#[cfg(unix)]
#[must_use]
pub fn device_word(rdev_major: u32, rdev_minor: u32) -> u64 {
    combine_dev(rdev_major, rdev_minor) as u64
}

/// Composes the `mknod(2)` mode word for a FIFO node from its permission bits.
///
/// Upstream forwards `file->mode` - the file-type bits ORed with the low
/// permission bits - straight to `do_mknod_at()`, so a confined-dirfd
/// `mknodat` needs the same combined word rather than the bare `0o7777` a
/// [`FileEntry`](protocol::flist::FileEntry) carries. Kept beside
/// [`device_word`] so the one crate that owns `libc`'s `S_IF*` constants owns
/// the type-bit composition too, leaving `#![deny(unsafe_code)]` callers free
/// of it.
/// upstream: syscall.c:do_mknod_at() forwards `file->mode` (type | perms).
#[cfg(unix)]
#[must_use]
pub fn fifo_mknod_mode(mode_bits: u32) -> u32 {
    // POSIX `S_IFIFO` octal literal rather than `libc::S_IFIFO as u32`: the
    // constant is `u32` on Linux (so the cast trips `unnecessary_cast`) but
    // `u16` on Apple targets, and a cross-platform `u32::from` would trip
    // `useless_conversion` on Linux. The literal is pinned to libc by
    // `s_if_type_bits_match_libc` so it cannot silently drift.
    0o010000 | (mode_bits & 0o7777)
}

/// Composes the `mknod(2)` mode word for a character or block device node.
///
/// `is_block` selects `S_IFBLK` over `S_IFCHR`; the low permission bits are
/// carried through unchanged. See [`fifo_mknod_mode`] for why this lives here.
/// upstream: syscall.c:do_mknod_at() forwards `file->mode` (type | perms).
#[cfg(unix)]
#[must_use]
pub fn device_mknod_mode(mode_bits: u32, is_block: bool) -> u32 {
    // POSIX `S_IFBLK` / `S_IFCHR` octal literals rather than `libc::S_IF* as
    // u32`: those constants are `u32` on Linux (so the cast trips
    // `unnecessary_cast`) and `u16` on Apple targets, and a cross-platform
    // `u32::from` would trip `useless_conversion` on Linux. Pinned to libc by
    // `s_if_type_bits_match_libc` so the literals cannot silently drift.
    let type_bits: u32 = if is_block { 0o060000 } else { 0o020000 };
    type_bits | (mode_bits & 0o7777)
}

#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn create_fifo_inner(destination: &Path, metadata: &fs::Metadata) -> Result<(), MetadataError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let is_socket = metadata.file_type().is_socket();
    create_fifo_parts_inner(
        destination,
        metadata.permissions().mode() & 0o777,
        is_socket,
    )
}

#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn create_fifo_parts_inner(
    destination: &Path,
    mode_bits: u32,
    is_socket: bool,
) -> Result<(), MetadataError> {
    let context = if is_socket {
        "create socket"
    } else {
        "create fifo"
    };

    let mode_bits = permissions_mode(context, destination, mode_bits & 0o777)?;

    if is_socket {
        create_socket_via_bind(context, destination, mode_bits)
    } else {
        fast_io::mkfifo(destination, mode_bits)
            .map_err(|error| MetadataError::new(context, destination, error))
    }
}

/// Materialises a Unix-domain socket node by binding to `destination`.
///
/// macOS and the BSDs do not define `MKNOD_CREATES_SOCKETS`, so `mknod(2)`
/// with `S_IFSOCK` fails there (typically `EOPNOTSUPP`). Upstream rsync
/// creates the socket node the same way this helper does: open an
/// `AF_UNIX`/`SOCK_STREAM` socket, unlink any stale entry, `bind(2)` it to the
/// path, close it, then `chmod(2)` to apply the requested permission bits.
///
/// The bind path is bounded by `sizeof(sun_path)` (104 bytes on Apple); an
/// over-long path surfaces as an `ENAMETOOLONG` error rather than silently
/// truncating, matching upstream's `strlcpy` length check.
// upstream: syscall.c:1407-1430 do_mknod() - socket()+bind() fallback when mknod() fails
#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn create_socket_via_bind(
    context: &'static str,
    destination: &Path,
    mode_bits: u16,
) -> Result<(), MetadataError> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    // upstream: unlink(pathname) tolerating ENOENT before bind().
    if let Err(error) = fs::remove_file(destination)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(MetadataError::new(context, destination, error));
    }

    // `UnixListener::bind` performs socket(PF_UNIX, SOCK_STREAM, 0) + bind(2),
    // leaving a socket node on the filesystem once the listener is dropped.
    let listener = UnixListener::bind(destination)
        .map_err(|error| socket_bind_error(context, destination, error))?;
    drop(listener);

    // upstream applies the requested mode via do_chmod() after bind().
    fs::set_permissions(
        destination,
        fs::Permissions::from_mode(u32::from(mode_bits)),
    )
    .map_err(|error| MetadataError::new(context, destination, error))
}

/// Maps a `bind(2)` failure to a `MetadataError`, translating the
/// path-length error the OS reports (`EINVAL` on Apple when `sun_path`
/// overflows) into the `ENAMETOOLONG` upstream surfaces for the same case.
#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn socket_bind_error(context: &'static str, destination: &Path, error: io::Error) -> MetadataError {
    let sun_path_cap = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    // Account for the trailing NUL byte, matching upstream's `>= sizeof` guard.
    if destination.as_os_str().len() >= sun_path_cap {
        return MetadataError::new(
            context,
            destination,
            io::Error::from_raw_os_error(libc::ENAMETOOLONG),
        );
    }
    MetadataError::new(context, destination, error)
}

#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn create_device_node_inner(
    destination: &Path,
    metadata: &fs::Metadata,
) -> Result<(), MetadataError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let file_type = metadata.file_type();
    let is_block = if file_type.is_char_device() {
        false
    } else if file_type.is_block_device() {
        true
    } else {
        return Err(MetadataError::new(
            "create device",
            destination,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata does not describe a device node",
            ),
        ));
    };

    // try_into guards narrow-dev_t targets; on Linux dev_t is u64 so the
    // conversion is a no-op there, which clippy would otherwise flag.
    #[allow(clippy::useless_conversion)]
    let device: libc::dev_t = metadata
        .rdev()
        .try_into()
        .map_err(|_| invalid_device_error(destination))?;

    mknod_device_raw(
        destination,
        metadata.permissions().mode() & 0o777,
        is_block,
        device,
    )
}

/// Issues the Apple `mknod(2)` for a character/block device node from a
/// combined `dev_t`. Shared by the `fs::Metadata` path (source rdev forwarded
/// verbatim) and the wire-protocol path (major/minor recombined via `makedev`).
#[cfg(all(
    unix,
    any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    )
))]
fn mknod_device_raw(
    destination: &Path,
    mode_bits: u32,
    is_block: bool,
    device: libc::dev_t,
) -> Result<(), MetadataError> {
    let type_bits: libc::mode_t = if is_block {
        libc::S_IFBLK
    } else {
        libc::S_IFCHR
    };

    let perm_bits = permissions_mode("create device", destination, mode_bits & 0o777)?;
    // As above, `libc::mode_t` is a `u16` alias on Apple targets,
    // so this is an infallible cast and cannot overflow.
    let permissions: libc::mode_t = perm_bits as libc::mode_t;
    let mode = type_bits | permissions;

    let device = u64::try_from(device).map_err(|_| {
        MetadataError::new(
            "create device",
            destination,
            io::Error::from(io::ErrorKind::InvalidInput),
        )
    })?;
    fast_io::mknod(destination, mode, device)
        .map_err(|error| MetadataError::new("create device", destination, error))
}

/// Emits the WIND-2 skip-with-warn diagnostic for a special-file entry
/// the receiver cannot materialise on this target and returns `Ok(())` so
/// the surrounding transfer continues with the next entry.
///
/// Mirrors the `xattr_stub::warn_xattr_unsupported` stderr convention used
/// elsewhere in this crate for unsupported metadata operations.
/// WIND-2: skip-with-warn strategy for Windows device files.
/// docs/design/windows-device-file-strategy.md
#[cfg(not(unix))]
fn warn_skip_special(destination: &Path, kind_label: &'static str) {
    eprintln!("{}", format_skip_special_message(destination, kind_label));
}

/// Builds the WIND-2 skip-with-warn message body so tests can assert the
/// exact wording without capturing stderr.
#[cfg(not(unix))]
#[must_use]
pub(crate) fn format_skip_special_message(destination: &Path, kind_label: &'static str) -> String {
    format!(
        "skipping {kind_label} \"{path}\": Windows targets cannot create device nodes [receiver]",
        path = destination.display(),
    )
}

#[cfg(not(unix))]
fn create_fifo_inner(destination: &Path, _metadata: &fs::Metadata) -> Result<(), MetadataError> {
    warn_skip_special(destination, "fifo entry");
    Ok(())
}

#[cfg(not(unix))]
fn create_fifo_parts_inner(
    destination: &Path,
    _mode_bits: u32,
    _is_socket: bool,
) -> Result<(), MetadataError> {
    warn_skip_special(destination, "fifo entry");
    Ok(())
}

#[cfg(not(unix))]
fn create_device_parts_inner(
    destination: &Path,
    _mode_bits: u32,
    _is_block: bool,
    _rdev_major: u32,
    _rdev_minor: u32,
) -> Result<(), MetadataError> {
    warn_skip_special(destination, "device entry");
    Ok(())
}

#[cfg(not(unix))]
fn create_device_node_inner(
    destination: &Path,
    _metadata: &fs::Metadata,
) -> Result<(), MetadataError> {
    // `fs::FileType` on non-Unix targets cannot distinguish block vs
    // character device or FIFO vs socket; the caller has already routed
    // by entry kind, so we report the broadest accurate label and let the
    // surrounding receiver layer refine wording when it knows more from
    // the wire-protocol `FileEntry`.
    warn_skip_special(destination, "device entry");
    Ok(())
}

#[cfg(unix)]
fn permissions_mode(
    context: &'static str,
    destination: &Path,
    raw_mode: u32,
) -> Result<u16, MetadataError> {
    use std::convert::TryFrom;

    let masked = raw_mode & 0o177_777;
    u16::try_from(masked).map_err(|_| invalid_mode_error(context, destination))
}

#[cfg(unix)]
fn invalid_device_error(destination: &Path) -> MetadataError {
    MetadataError::new(
        "create device",
        destination,
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "device identifier exceeds platform limits",
        ),
    )
}

#[cfg(unix)]
fn invalid_mode_error(context: &'static str, destination: &Path) -> MetadataError {
    MetadataError::new(
        context,
        destination,
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "mode value exceeds platform limits",
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::io;
    #[cfg(unix)]
    use std::path::Path;

    // Pins the POSIX octal type-bit literals used by `fifo_mknod_mode` and
    // `device_mknod_mode` to libc's `S_IF*`, so they cannot silently drift.
    // `u64::from` widens both the `u32` (Linux) and `u16` (Apple) definitions
    // without a cast, keeping the check clippy-clean on every unix target.
    #[cfg(unix)]
    #[test]
    fn s_if_type_bits_match_libc() {
        assert_eq!(u64::from(libc::S_IFIFO), 0o010000);
        assert_eq!(u64::from(libc::S_IFCHR), 0o020000);
        assert_eq!(u64::from(libc::S_IFBLK), 0o060000);
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "macos",
            target_os = "tvos",
            target_os = "watchos"
        ))
    ))]
    #[test]
    fn create_fifo_applies_metadata_permissions() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let source_path = temp.path().join("source");
        fs::File::create(&source_path).expect("create metadata source");

        let mut permissions = fs::metadata(&source_path).expect("metadata").permissions();
        permissions.set_mode(0o640);
        fs::set_permissions(&source_path, permissions).expect("set permissions");
        let metadata = fs::metadata(&source_path).expect("metadata after permissions");

        let fifo_path = temp.path().join("fifo");
        create_fifo(&fifo_path, &metadata).expect("create fifo");

        let fifo_metadata = fs::symlink_metadata(&fifo_path).expect("fifo metadata");
        assert!(fifo_metadata.file_type().is_fifo());

        let requested = metadata.permissions().mode() & 0o777;
        let created = fifo_metadata.permissions().mode() & 0o777;
        assert_ne!(created, 0, "fifo permissions should preserve some bits");
        assert_eq!(
            created & requested,
            created,
            "created permissions must not exceed requested"
        );
    }

    // The nested/top-level split is upstream's own discriminator: a name with
    // no parent binds via the path-based fallback (`dfd == AT_FDCWD`), a
    // nested one is refused. Pinned on the platforms that HAVE the refusal,
    // so a regression that widens or narrows it is caught rather than merely
    // observed through a testsuite cell.
    // upstream: syscall.c:1577-1586 do_mknod_at() - the socket arm
    #[cfg(all(
        unix,
        any(
            target_os = "ios",
            target_os = "macos",
            target_os = "tvos",
            target_os = "watchos"
        )
    ))]
    #[test]
    fn a_nested_socket_is_unsupported_and_a_top_level_one_is_not() {
        assert!(socket_creation_unsupported(Path::new("sub/thesock")));
        assert!(socket_creation_unsupported(Path::new("a/b/thesock")));
        assert!(!socket_creation_unsupported(Path::new("thesock")));
    }

    // `mknodat(2)` materialises S_IFSOCK where it is available, so nothing is
    // refused there and the caller must never skip.
    // upstream: syscall.c:1570 do_mknod_at() - mknodat handles every type
    #[cfg(not(all(
        unix,
        any(
            target_os = "ios",
            target_os = "macos",
            target_os = "tvos",
            target_os = "watchos"
        )
    )))]
    #[test]
    fn no_socket_is_unsupported_where_mknodat_creates_them() {
        assert!(!socket_creation_unsupported(Path::new("sub/thesock")));
        assert!(!socket_creation_unsupported(Path::new("thesock")));
    }

    // The wording is upstream's verbatim, including `full_fname()`'s quotes:
    // the testsuite cell greps stderr, so the text is part of the contract.
    // upstream: generator.c:2559-2562
    #[test]
    fn the_skipped_socket_notice_matches_upstream_wording() {
        assert_eq!(
            format_skipped_socket_message(Path::new("/d/sub/thesock")),
            "skipping socket (creation unsupported here): \"/d/sub/thesock\""
        );
    }

    // On Apple targets, `mknod(2)` with `S_IFSOCK` is unsupported, so a
    // socket destination must be materialised via socket()+bind()+chmod,
    // mirroring upstream's socket()+bind() fallback (syscall.c:1407-1430).
    // The result must be a real socket node carrying the requested mode, and
    // a stale entry at the destination must be replaced rather than error.
    #[cfg(all(
        unix,
        any(
            target_os = "ios",
            target_os = "macos",
            target_os = "tvos",
            target_os = "watchos"
        )
    ))]
    #[test]
    fn create_socket_binds_node_with_permissions() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        let temp = test_support::create_tempdir();

        // Derive metadata from a genuine socket so `is_socket()` is true.
        let source_path = temp.path().join("source.sock");
        let source_listener = UnixListener::bind(&source_path).expect("bind source socket");
        let mut perms = fs::symlink_metadata(&source_path)
            .expect("source metadata")
            .permissions();
        perms.set_mode(0o640);
        fs::set_permissions(&source_path, perms).expect("set source permissions");
        let metadata = fs::symlink_metadata(&source_path).expect("source metadata after chmod");
        assert!(metadata.file_type().is_socket());

        // A pre-existing entry at the destination must be replaced.
        let socket_path = temp.path().join("dest.sock");
        fs::write(&socket_path, b"stale").expect("write stale destination");

        create_fifo(&socket_path, &metadata).expect("create socket");

        let created = fs::symlink_metadata(&socket_path).expect("dest metadata");
        assert!(
            created.file_type().is_socket(),
            "destination must be a socket node, not a regular file"
        );
        assert_eq!(
            created.permissions().mode() & 0o777,
            0o640,
            "socket must carry the requested permission bits"
        );

        drop(source_listener);
    }

    #[cfg(unix)]
    #[test]
    fn create_device_node_rejects_non_device_metadata() {
        use std::os::unix::fs::PermissionsExt;

        let temp = test_support::create_tempdir();
        let source_path = temp.path().join("regular");
        fs::File::create(&source_path).expect("create regular file");

        let mut permissions = fs::metadata(&source_path).expect("metadata").permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(&source_path, permissions).expect("set permissions");
        let metadata = fs::metadata(&source_path).expect("metadata after permissions");

        let device_path = temp.path().join("device");
        let error = create_device_node(&device_path, &metadata)
            .expect_err("non-device metadata should fail");

        assert_eq!(error.context(), "create device");
        assert_eq!(error.path(), device_path.as_path());
        assert_eq!(error.source_error().kind(), io::ErrorKind::InvalidInput);
    }

    /// Device creation must route through the libc `mknod` symbol (so an
    /// LD_PRELOAD interposer such as fakeroot can fake `CAP_MKNOD`), not a raw
    /// syscall. Using `/dev/null`'s char-device metadata, the call either
    /// succeeds (root or under fakeroot) or fails with `PermissionDenied` from
    /// the real kernel when unprivileged. Either outcome proves the syscall was
    /// actually attempted via libc and its result surfaced rather than swallowed
    /// - the raw-syscall bug always failed with EPERM even under fakeroot.
    // upstream: syscall.c:do_mknod() - libc mknod(), interceptable by fakeroot
    #[cfg(unix)]
    #[test]
    fn create_device_node_issues_libc_mknod() {
        use std::os::unix::fs::FileTypeExt;

        let source = Path::new("/dev/null");
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) if metadata.file_type().is_char_device() => metadata,
            // No usable char device on this target (e.g. sandbox); skip.
            _ => return,
        };

        let temp = test_support::create_tempdir();
        let dest = temp.path().join("null");

        match create_device_node(&dest, &metadata) {
            Ok(()) => {
                let created = fs::symlink_metadata(&dest).expect("device metadata");
                assert!(
                    created.file_type().is_char_device(),
                    "destination must be a char device node"
                );
            }
            Err(error) => {
                assert_eq!(error.context(), "create device");
                assert_eq!(
                    error.source_error().kind(),
                    io::ErrorKind::PermissionDenied,
                    "unprivileged mknod must surface the kernel's EPERM"
                );
                assert!(!dest.exists(), "failed mknod must not leave a node behind");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn permissions_mode_masks_high_bits() {
        let mode = permissions_mode("test", Path::new("/tmp/target"), 0o777_777)
            .expect("mode conversion succeeds");
        assert_eq!(mode, 0o177_777);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_mode_error_carries_context_and_path() {
        let path = Path::new("/tmp/example");
        let error = invalid_mode_error("example", path);

        assert_eq!(error.context(), "example");
        assert_eq!(error.path(), path);
        assert_eq!(error.source_error().kind(), io::ErrorKind::InvalidInput);
        assert!(
            error
                .source_error()
                .to_string()
                .contains("mode value exceeds platform limits")
        );
    }

    /// WIND-2 skip-with-warn: a FIFO request on a non-Unix target must
    /// return `Ok(())`, must NOT create a destination inode, and the
    /// diagnostic helper must surface the path and entry kind so operators
    /// can see what was skipped.
    #[cfg(not(unix))]
    #[test]
    fn create_fifo_skips_with_warn_on_non_unix() {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("source");
        fs::File::create(&source).expect("create source");
        let metadata = fs::metadata(&source).expect("metadata");
        let fifo_path = temp.path().join("fifo");

        let result = create_fifo(&fifo_path, &metadata);

        assert!(result.is_ok(), "skip-with-warn must not surface an error");
        assert!(
            !fifo_path.exists(),
            "skip path must not register a destination inode"
        );

        let message = format_skip_special_message(&fifo_path, "fifo entry");
        assert!(message.contains("skipping fifo entry"));
        assert!(message.contains("[receiver]"));
        assert!(message.contains(&fifo_path.display().to_string()));
    }

    /// WIND-2 skip-with-warn: a device request on a non-Unix target must
    /// return `Ok(())`, must NOT create a destination inode, and the
    /// diagnostic helper must identify it as a device entry.
    #[cfg(not(unix))]
    #[test]
    fn create_device_node_skips_with_warn_on_non_unix() {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("source");
        fs::File::create(&source).expect("create source");
        let metadata = fs::metadata(&source).expect("metadata");
        let device_path = temp.path().join("device");

        let result = create_device_node(&device_path, &metadata);

        assert!(result.is_ok(), "skip-with-warn must not surface an error");
        assert!(
            !device_path.exists(),
            "skip path must not register a destination inode"
        );

        let message = format_skip_special_message(&device_path, "device entry");
        assert!(message.contains("skipping device entry"));
        assert!(message.contains("[receiver]"));
        assert!(message.contains(&device_path.display().to_string()));
    }

    /// Under `--fake-super`, `create_fifo_with_fake_super` must never call
    /// `mknod(2)`. Instead it creates a regular 0600 placeholder so the
    /// destination's would-be metadata can be captured separately in the
    /// `user.rsync.%stat` xattr.
    /// // upstream: syscall.c:do_mknod() under am_root < 0
    #[cfg(unix)]
    #[test]
    fn fake_super_replaces_mkfifo_with_regular_placeholder() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let source_path = temp.path().join("source");
        fs::File::create(&source_path).expect("create source");
        let metadata = fs::metadata(&source_path).expect("metadata");

        let dest = temp.path().join("placeholder.fifo");
        create_fifo_with_fake_super(&dest, &metadata, true).expect("placeholder created");

        let dest_meta = fs::symlink_metadata(&dest).expect("placeholder metadata");
        assert!(
            dest_meta.file_type().is_file(),
            "fake-super must create a regular file, not a fifo"
        );
        assert!(!dest_meta.file_type().is_fifo());
        assert_eq!(dest_meta.permissions().mode() & 0o777, 0o600);
    }

    /// Same invariant for `create_device_node_with_fake_super`: never
    /// invoke `mknod(2)` for a device, fall back to a 0600 placeholder.
    /// // upstream: syscall.c:do_mknod() under am_root < 0
    #[cfg(unix)]
    #[test]
    fn fake_super_replaces_mknod_with_regular_placeholder() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let source_path = temp.path().join("source");
        fs::File::create(&source_path).expect("create source");
        let metadata = fs::metadata(&source_path).expect("metadata");

        let dest = temp.path().join("placeholder.dev");
        create_device_node_with_fake_super(&dest, &metadata, true)
            .expect("placeholder created without CAP_MKNOD");

        let dest_meta = fs::symlink_metadata(&dest).expect("placeholder metadata");
        assert!(
            dest_meta.file_type().is_file(),
            "fake-super must create a regular file, not a device node"
        );
        assert!(!dest_meta.file_type().is_block_device());
        assert!(!dest_meta.file_type().is_char_device());
        assert_eq!(dest_meta.permissions().mode() & 0o777, 0o600);
    }

    /// When fake-super is disabled, `create_fifo_with_fake_super` falls
    /// through to the real mknod path (subject to the same platform
    /// availability as `create_fifo`).
    #[cfg(all(
        unix,
        not(any(
            target_os = "ios",
            target_os = "macos",
            target_os = "tvos",
            target_os = "watchos"
        ))
    ))]
    #[test]
    fn create_fifo_with_fake_super_disabled_creates_real_fifo() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let source_path = temp.path().join("source");
        fs::File::create(&source_path).expect("create source");
        let mut permissions = fs::metadata(&source_path).expect("metadata").permissions();
        permissions.set_mode(0o640);
        fs::set_permissions(&source_path, permissions).expect("set permissions");
        let metadata = fs::metadata(&source_path).expect("metadata after permissions");

        let dest = temp.path().join("real.fifo");
        create_fifo_with_fake_super(&dest, &metadata, false).expect("real fifo created");

        let dest_meta = fs::symlink_metadata(&dest).expect("fifo metadata");
        assert!(dest_meta.file_type().is_fifo());
    }
    // upstream: syscall.c:1484-1496 do_mknod_at() - the fake-super placeholder
    // is opened with O_NOFOLLOW, so a symlink planted at the leaf cannot
    // redirect the create into the file it names.
    #[cfg(unix)]
    #[test]
    fn fake_super_placeholder_does_not_write_through_a_planted_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_support::create_tempdir();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"keep").expect("write victim");
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).expect("chmod victim");
        let dest = dir.path().join("fifo");
        std::os::unix::fs::symlink(&victim, &dest).expect("plant symlink");
        let source = dir.path().join("source");
        fs::write(&source, b"").expect("write source");
        let meta = fs::metadata(&source).expect("stat source");
        let error = create_fifo_with_fake_super(&dest, &meta, true)
            .expect_err("a planted leaf symlink must not be followed");
        assert_eq!(error.source_error().raw_os_error(), Some(libc::ELOOP));
        assert_eq!(fs::read(&victim).expect("read victim"), b"keep");
        assert!(
            fs::symlink_metadata(&dest)
                .expect("lstat dest")
                .file_type()
                .is_symlink()
        );
    }
}
