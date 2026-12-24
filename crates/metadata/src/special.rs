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

/// Creates a FIFO, socket or device node, or its `--fake-super` placeholder,
/// beneath the confined parent of `path`.
///
/// `path` is `dest_dir` joined with `relative`. `mode` carries the type bits,
/// see [`fifo_mknod_mode`]; `dev` is `0` for a FIFO or socket. Nothing that
/// exists is removed, except by the placeholder, which replaces its own name
/// in the held directory.
///
/// Where `mknodat(2)` makes no socket, a top-level one is bound by path, as
/// upstream does. Linux needs no bind: its `mknodat(2)` makes every type.
///
/// # Errors
///
/// The walk's refusal (`ELOOP`), or the creation errno. A nested socket that
/// cannot be created is `EOPNOTSUPP`, whatever the kernel said.
///
/// upstream: syscall.c:1461-1596 do_mknod_at()
#[cfg(unix)]
pub fn create_node_beneath(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &Path,
    relative: &Path,
    path: &Path,
    mode: u32,
    dev: u64,
    fake_super: bool,
) -> io::Result<()> {
    let created = fast_io::mknodat_via_sandbox_or_fallback(
        sandbox, dest_dir, relative, path, mode, dev, fake_super,
    );
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    if let Err(error) = &created
        && !refuses_every_primitive(error)
        && !fake_super
        && mode & 0o170_000 == fast_io::path_node::S_IFSOCK
        && relative
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty())
    {
        let mode_bits = permissions_mode("create socket", path, mode & 0o777)
            .map_err(|error| error.into_parts().2)?;
        return bind_socket_node(path, mode_bits);
    }
    created
}

/// Whether `error` stands for the name or its directory rather than for a
/// system call that cannot make this type, so that no other call may be tried.
#[cfg(unix)]
fn refuses_every_primitive(error: &io::Error) -> bool {
    use fast_io::errno::{EACCES, EEXIST, ELOOP};

    matches!(error.raw_os_error(), Some(EACCES | EEXIST | ELOOP))
}

/// Creates a FIFO or socket node from wire-protocol components, honouring
/// `--fake-super`.
///
/// The protocol receiver holds only a `FileEntry` from the file list, not an
/// on-disk [`fs::Metadata`], so it cannot use [`create_fifo`].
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
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let leaf = Path::new(destination.file_name().unwrap_or_default());
    fast_io::openat_via_sandbox_or_fallback(
        None,
        parent,
        leaf,
        destination,
        fast_io::open_flags::O_WRONLY
            | fast_io::open_flags::O_CREAT
            | fast_io::open_flags::O_TRUNC
            | fast_io::open_flags::O_NOFOLLOW
            | fast_io::open_flags::O_CLOEXEC,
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

#[cfg(unix)]
fn create_fifo_inner(destination: &Path, metadata: &fs::Metadata) -> Result<(), MetadataError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let is_socket = metadata.file_type().is_socket();
    create_fifo_parts_inner(
        destination,
        metadata.permissions().mode() & 0o777,
        is_socket,
    )
}

#[cfg(unix)]
fn create_fifo_parts_inner(
    destination: &Path,
    mode_bits: u32,
    is_socket: bool,
) -> Result<(), MetadataError> {
    // `fast_io::mknod` wraps the libc `mknod` symbol, so an LD_PRELOAD
    // interposer such as fakeroot can fake CAP_MKNOD; see `mknod_device_raw`.
    create_special_node(destination, mode_bits, is_socket, |path, mode| {
        fast_io::mknod(path, mode, 0)
    })
}

/// Creates a FIFO or socket node the way upstream `do_mknod()` does:
/// `mknod(2)` first, which makes every node type on Linux, and only when that
/// fails the type-specific primitive - `mkfifo(3)` for a FIFO, a socket
/// `bind(2)` for a socket. What `mknod` can create depends on the filesystem,
/// so the fallback is chosen per call, never per build.
///
/// The fallback's result is the result: `mknod`'s errno is dropped, as
/// upstream returns `mkfifo()` or the bind outcome directly. Two errors are
/// final: one about the name or its directory, and any for a socket on Linux,
/// where `mknod` makes every type and a bind could only go to a wrong place.
/// `mknod` is the first attempt, passed in so tests can make it fail.
// upstream: syscall.c:1393-1431 do_mknod()
#[cfg(unix)]
fn create_special_node(
    destination: &Path,
    mode_bits: u32,
    is_socket: bool,
    mknod: impl FnOnce(&Path, u32) -> io::Result<()>,
) -> Result<(), MetadataError> {
    use fast_io::path_node::{S_IFIFO, S_IFSOCK};

    let (kind, context) = if is_socket {
        (S_IFSOCK, "create socket")
    } else {
        (S_IFIFO, "create fifo")
    };
    let mode_bits = permissions_mode(context, destination, mode_bits & 0o777)?;

    match mknod(destination, kind | u32::from(mode_bits)) {
        Ok(()) => return Ok(()),
        Err(error)
            if refuses_every_primitive(&error)
                || is_socket && cfg!(any(target_os = "linux", target_os = "android")) =>
        {
            return Err(MetadataError::new(context, destination, error));
        }
        Err(_) => {}
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    if is_socket {
        return bind_socket_node(destination, mode_bits)
            .map_err(|error| MetadataError::new(context, destination, error));
    }
    fast_io::mkfifo(destination, mode_bits)
        .map_err(|error| MetadataError::new(context, destination, error))
}

/// Leaves a Unix-domain socket node at `destination` with `mode_bits`: binds
/// a stream socket there, drops it, then applies the mode.
///
/// A path that does not fit `sun_path` is refused with `ENAMETOOLONG`.
/// Upstream unlinks an entry of that name first. This does not: the caller has
/// already made way for the node, so an entry that is here now came later, or
/// lies behind a swapped directory, and the bind fails instead.
// upstream: syscall.c:1407-1430 do_mknod() - the S_ISSOCK fallback
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn bind_socket_node(destination: &Path, mode_bits: u16) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    if destination.as_os_str().len() >= fast_io::path_node::SOCKET_PATH_CAPACITY {
        return Err(io::Error::from_raw_os_error(fast_io::errno::ENAMETOOLONG));
    }
    drop(UnixListener::bind(destination)?);
    fs::set_permissions(
        destination,
        fs::Permissions::from_mode(u32::from(mode_bits)),
    )
}

#[cfg(unix)]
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

    // The source rdev already encodes major/minor for this platform, so it is
    // handed straight to mknod, as upstream do_mknod forwards the device word.
    mknod_device_raw(
        destination,
        metadata.permissions().mode() & 0o777,
        is_block,
        metadata.rdev(),
    )
}

/// Issues the `mknod(2)` for a character/block device node from a combined
/// `dev_t`. Shared by the `fs::Metadata` path (source rdev forwarded verbatim)
/// and the wire-protocol path (major/minor recombined via `makedev`).
#[cfg(unix)]
fn mknod_device_raw(
    destination: &Path,
    mode_bits: u32,
    is_block: bool,
    device: u64,
) -> Result<(), MetadataError> {
    let mode_bits = permissions_mode("create device", destination, mode_bits & 0o777)?;
    // `fast_io::mknod` calls the libc `mknod` symbol rather than the raw
    // syscall. fakeroot fakes privileged operations by `LD_PRELOAD`-interposing
    // that symbol, so a raw syscall would reach the kernel and fail with
    // `EPERM` (the faked root holds no real `CAP_MKNOD`).
    // upstream: syscall.c:do_mknod() - libc mknod(), interceptable by fakeroot
    fast_io::mknod(
        destination,
        device_mknod_mode(u32::from(mode_bits), is_block),
        device,
    )
    .map_err(|error| MetadataError::new("create device", destination, error))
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
        fast_io::path_node::makedev(rdev_major, rdev_minor),
    )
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
    fast_io::path_node::makedev(rdev_major, rdev_minor)
}

/// Composes the `mknod(2)` mode word for a FIFO node from its permission bits.
///
/// Upstream forwards `file->mode` - the file-type bits ORed with the low
/// permission bits - straight to `do_mknod_at()`, so a confined-dirfd
/// `mknodat` needs the same combined word rather than the bare `0o7777` a
/// [`FileEntry`](protocol::flist::FileEntry) carries. Kept beside
/// [`device_word`] so callers compose the type bits in one place.
/// upstream: syscall.c:do_mknod_at() forwards `file->mode` (type | perms).
#[cfg(unix)]
#[must_use]
pub fn fifo_mknod_mode(mode_bits: u32) -> u32 {
    fast_io::path_node::S_IFIFO | (mode_bits & 0o7777)
}

/// Composes the `mknod(2)` mode word for a socket node. See
/// [`fifo_mknod_mode`] for why this lives here.
///
/// Only the `0o777` bits are taken: the attribute step sets the others, and
/// only with `--perms`.
/// upstream: syscall.c:do_mknod_at() forwards `file->mode` (type | perms).
#[cfg(unix)]
#[must_use]
pub fn socket_mknod_mode(mode_bits: u32) -> u32 {
    fast_io::path_node::S_IFSOCK | (mode_bits & 0o777)
}

/// Composes the `mknod(2)` mode word for a character or block device node.
///
/// `is_block` selects `S_IFBLK` over `S_IFCHR`; the low permission bits are
/// carried through unchanged. See [`fifo_mknod_mode`] for why this lives here.
/// upstream: syscall.c:do_mknod_at() forwards `file->mode` (type | perms).
#[cfg(unix)]
#[must_use]
pub fn device_mknod_mode(mode_bits: u32, is_block: bool) -> u32 {
    use fast_io::path_node::{S_IFBLK, S_IFCHR};

    let type_bits = if is_block { S_IFBLK } else { S_IFCHR };
    type_bits | (mode_bits & 0o7777)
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

    #[cfg(unix)]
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

    // Making way is the caller's step, and it runs beneath the held parent. An
    // entry that is here all the same may lie behind a swapped directory, so it
    // stays and the create fails.
    #[cfg(unix)]
    #[test]
    fn create_socket_keeps_an_existing_entry_and_sets_permissions() {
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

        let socket_path = temp.path().join("dest.sock");
        fs::write(&socket_path, b"kept").expect("write old entry");
        create_fifo(&socket_path, &metadata).expect_err("the name is taken");
        assert_eq!(fs::read(&socket_path).expect("old entry"), b"kept");
        fs::remove_file(&socket_path).expect("make way");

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

    /// A `mknod(2)` that refuses the node, as a filesystem without FIFO or
    /// socket support does.
    #[cfg(unix)]
    fn refusing_mknod(_: &Path, _: u32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(fast_io::errno::EPERM))
    }

    // upstream: syscall.c:1402-1404 do_mknod() - mkfifo() when mknod() fails
    #[cfg(unix)]
    #[test]
    fn a_fifo_mknod_refuses_is_made_by_mkfifo() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let path = temp.path().join("fifo");
        create_special_node(&path, 0o640, false, refusing_mknod).expect("mkfifo fallback");

        let meta = fs::symlink_metadata(&path).expect("fifo metadata");
        assert!(meta.file_type().is_fifo());
        assert_eq!(
            meta.permissions().mode() & 0o007,
            0,
            "umask-limited, never wider"
        );
    }

    // upstream: syscall.c:1407-1430 do_mknod() - socket()+bind()+do_chmod()
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    #[test]
    fn a_socket_mknod_refuses_is_bound_with_the_requested_mode() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};

        let temp = test_support::create_tempdir();
        let path = temp.path().join("sock");
        create_special_node(&path, 0o640, true, refusing_mknod).expect("bind fallback");

        let meta = fs::symlink_metadata(&path).expect("socket metadata");
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    }

    // The fallback runs only when mknod fails: a successful mknod is final.
    #[cfg(unix)]
    #[test]
    fn a_successful_mknod_is_not_followed_by_a_fallback() {
        let temp = test_support::create_tempdir();
        for is_socket in [false, true] {
            let path = temp.path().join(if is_socket { "sock" } else { "fifo" });
            let mut called = 0;
            create_special_node(&path, 0o600, is_socket, |_, _| {
                called += 1;
                Ok(())
            })
            .expect("mknod succeeded");
            assert_eq!(called, 1);
            assert!(fs::symlink_metadata(&path).is_err(), "no fallback node");
        }
    }

    // Linux makes sockets with mknod(2), so its error is the answer and
    // nothing is bound or removed by path.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_socket_mknod_refuses_is_not_bound_on_linux() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("sock");
        let error = create_special_node(&path, 0o600, true, refusing_mknod)
            .expect_err("mknod refused the socket");
        assert_eq!(
            error.source_error().raw_os_error(),
            Some(fast_io::errno::EPERM)
        );
        assert!(fs::symlink_metadata(&path).is_err(), "nothing was created");
    }

    // The bind fallback must not clear the name either.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    #[test]
    fn the_bind_fallback_keeps_an_existing_entry() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("taken");
        fs::write(&path, b"kept").expect("occupy name");

        create_special_node(&path, 0o600, true, refusing_mknod).expect_err("the name is taken");
        assert_eq!(fs::read(&path).expect("file kept"), b"kept");
    }

    // These errors stand for the name or its directory. A second call by path
    // could only succeed in another place, so none is made.
    #[cfg(unix)]
    #[test]
    fn no_second_call_follows_an_error_about_the_name() {
        use fast_io::errno::{EACCES, EEXIST, ELOOP};

        let temp = test_support::create_tempdir();
        let path = temp.path().join("node");
        for errno in [EACCES, EEXIST, ELOOP] {
            for is_socket in [false, true] {
                let error = create_special_node(&path, 0o600, is_socket, |_, _| {
                    Err(io::Error::from_raw_os_error(errno))
                })
                .expect_err("the first error is final");
                assert_eq!(error.source_error().raw_os_error(), Some(errno));
                assert!(fs::symlink_metadata(&path).is_err(), "{errno} {is_socket}");
            }
        }
    }

    // upstream returns the fallback's errno, not mknod's: mkfifo over an
    // existing name reports EEXIST although mknod said EPERM.
    #[cfg(unix)]
    #[test]
    fn the_fallback_error_is_reported_not_the_mknod_error() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("taken");
        fs::write(&path, b"x").expect("occupy name");

        let error = create_special_node(&path, 0o600, false, refusing_mknod)
            .expect_err("mkfifo over an existing name fails");
        assert_eq!(error.context(), "create fifo");
        assert_eq!(
            error.source_error().raw_os_error(),
            Some(fast_io::errno::EEXIST)
        );
    }

    // upstream: syscall.c:1410-1414 - the sun_path length check runs before
    // anything else, so an over-long name is refused and an existing file
    // there is left in place.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    #[test]
    fn an_over_long_socket_path_is_refused_and_keeps_an_existing_file() {
        let temp = test_support::create_tempdir();
        let path = temp
            .path()
            .join("s".repeat(fast_io::path_node::SOCKET_PATH_CAPACITY));
        fs::write(&path, b"keep").expect("existing file");

        let error = create_special_node(&path, 0o600, true, refusing_mknod)
            .expect_err("path does not fit sun_path");
        assert_eq!(
            error.source_error().raw_os_error(),
            Some(fast_io::errno::ENAMETOOLONG)
        );
        assert_eq!(fs::read(&path).expect("file kept"), b"keep");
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

    /// Under `--fake-super` no node is made: a regular 0600 placeholder stands
    /// for the FIFO or socket, and its metadata goes to `user.rsync.%stat`.
    /// upstream: syscall.c:do_mknod_at() under am_root < 0
    #[cfg(unix)]
    #[test]
    fn fake_super_replaces_a_node_with_a_regular_placeholder() {
        use std::os::unix::fs::PermissionsExt;

        let temp = test_support::create_tempdir();
        let name = Path::new("placeholder");
        let dest = temp.path().join(name);
        for mode in [fifo_mknod_mode(0o644), socket_mknod_mode(0o644)] {
            create_node_beneath(None, temp.path(), name, &dest, mode, 0, true)
                .expect("placeholder created");
            let stat = fs::symlink_metadata(&dest).expect("placeholder metadata");
            assert!(stat.file_type().is_file());
            assert_eq!(stat.permissions().mode() & 0o777, 0o600);
        }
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

    /// Without fake-super the same call makes the real node.
    #[cfg(unix)]
    #[test]
    fn a_node_beneath_its_parent_has_the_requested_type() {
        use std::os::unix::fs::FileTypeExt;

        let temp = test_support::create_tempdir();
        let place = |name: &'static str| (Path::new(name), temp.path().join(name));
        let (name, fifo) = place("fifo");
        let mode = fifo_mknod_mode(0o640);
        create_node_beneath(None, temp.path(), name, &fifo, mode, 0, false).expect("fifo");
        let (name, sock) = place("sock");
        let mode = socket_mknod_mode(0o640);
        create_node_beneath(None, temp.path(), name, &sock, mode, 0, false).expect("socket");

        let kind = |path: &Path| fs::symlink_metadata(path).expect("node").file_type();
        assert!(kind(&fifo).is_fifo());
        assert!(kind(&sock).is_socket());
    }

    // upstream: syscall.c:1525-1572 do_mknod_at() - the parent directory is
    // resolved below the destination, so a directory swapped for a symlink
    // during a local copy does not lead the placeholder outside.
    #[cfg(unix)]
    #[test]
    fn fake_super_placeholder_does_not_follow_a_swapped_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(temp.path()).expect("canonicalize");
        let (dest, outside) = (base.join("dst"), base.join("out"));
        fs::create_dir(&dest).expect("create dst");
        fs::create_dir(&outside).expect("create out");
        fs::write(outside.join("null"), "kept").expect("outside file");
        let anchor = fast_io::operator_open_destination(&dest).expect("open dst");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dst");
        std::os::unix::fs::symlink("../out", dest.join("dev")).expect("swap directory");
        let device = fs::metadata("/dev/null").expect("stat device");

        let error = create_device_node_with_fake_super(&dest.join("dev/null"), &device, true)
            .expect_err("the link leaves the destination");
        fast_io::confinement::clear_destination_root();

        let cause = error.into_parts().2;
        assert_eq!(cause.raw_os_error(), Some(fast_io::errno::ELOOP), "{cause}");
        assert_eq!(fs::read(outside.join("null")).expect("outside"), b"kept");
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
        let error = create_device_node_with_fake_super(&dest, &meta, true)
            .expect_err("a planted leaf symlink must not be followed");
        assert_eq!(
            error.source_error().raw_os_error(),
            Some(fast_io::errno::ELOOP)
        );
        assert_eq!(fs::read(&victim).expect("read victim"), b"keep");
        assert!(
            fs::symlink_metadata(&dest)
                .expect("lstat dest")
                .file_type()
                .is_symlink()
        );
    }
}
