//! Destination-side filesystem calls anchored on the pinned destination root.
//!
//! Upstream's receiver enters the destination once - `get_local_name()` calls
//! `change_dir()`, which `fchdir()`s to the descriptor the ownership walk
//! returned - and names every later entry relative to that cwd. A destination
//! renamed or swapped for a symlink mid-transfer therefore cannot redirect a
//! later temp-file create, stat or attribute change: they all resolve from the
//! directory that was entered.
//!
//! oc keeps absolute destination paths and never `chdir`s. Each helper here
//! asks `crate::confinement::pinned_destination_relative` whether the path
//! lies beneath the pinned destination; if it does the call is issued
//! `*at`-style on the held descriptor, which is the inode upstream's cwd
//! names, and if it does not - nothing pinned, or a path elsewhere such as an
//! absolute `--temp-dir` - it is the ordinary path-based call. Both arms make
//! the same single syscall, so anchoring costs no extra round trip.
//!
//! Every component below the pin resolves exactly as upstream's relative name
//! would after `fchdir()`: no `AT_`/`RESOLVE_` flag is added, so this changes
//! where a lookup starts, never what it is allowed to follow.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/main.c:865` - `get_local_name()` enters the destination.
//! - `rsync-3.5.2/util1.c:1448-1466` - `change_dir()` `fchdir()`s to the walked
//!   descriptor.
//! - `rsync-3.5.2/receiver.c:413` - `open_tmpfile()` creates the temp file by
//!   a name relative to that cwd.

use std::io;
use std::path::Path;

use crate::EntryMetadata;
#[cfg(windows)]
use crate::win_held_dir::{LastName, Outside, ParentLink, open_entry};

/// Checks that `path` is an entry of the destination that no link on the way to
/// it leads out of.
///
/// # Errors
///
/// The refusal of a link ([`crate::is_symlink_refusal`]) or of a path outside,
/// or the error of a lookup.
#[cfg(windows)]
pub fn check_entry(path: &Path) -> io::Result<()> {
    crate::win_held_dir::entry(path, Outside::Refused).map(drop)
}

/// Checks that `path`, a directory of the destination, is not reached through a
/// link that leaves the destination, its own name included.
///
/// # Errors
///
/// The refusal of a link ([`crate::is_symlink_refusal`]) or the lookup's error.
#[cfg(windows)]
pub fn check_directory(path: &Path) -> io::Result<()> {
    open_entry(path, 0, LastName::Followed, Outside::Allowed).map(drop)
}

/// What [`remove_entry`] and [`remove_secure`] remove.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// Anything but a directory; a link to a directory is not one.
    File,
    /// An empty directory, or a link to a directory.
    Directory,
    /// A directory with its contents, or a link to a directory.
    Tree,
}

/// Removes an entry of the destination through its open parent directory; a
/// path that is not below the entered destination is refused.
///
/// # Errors
///
/// The refusal of a link ([`crate::is_symlink_refusal`]) or of a path outside,
/// or the error of the removal.
#[cfg(windows)]
pub fn remove_entry(path: &Path, what: Removal) -> io::Result<()> {
    remove(path, what, Outside::Refused)
}

/// [`remove_entry`], but a path outside the entered destination is used as it
/// is.
///
/// # Errors
///
/// As [`remove_entry`], without the refusal of a path outside.
#[cfg(windows)]
pub fn remove_secure(path: &Path, what: Removal) -> io::Result<()> {
    remove(path, what, Outside::Allowed)
}

#[cfg(windows)]
fn remove(path: &Path, what: Removal, outside: Outside) -> io::Result<()> {
    use crate::win_at::{self, Kind};
    let (parent, name) = match crate::win_held_dir::entry(path, outside)? {
        Some(held) => held,
        None => crate::win_held_dir::place(path, ParentLink::Followed)?,
    };
    if what != Removal::File {
        crate::win_held_dir::release_linked();
    }
    match what {
        Removal::File => win_at::remove(&parent, &name, Kind::NotDirectory),
        Removal::Directory => win_at::remove(&parent, &name, Kind::Directory),
        Removal::Tree => win_at::remove_tree(&parent, name),
    }
}

/// Whether `path`, an entry of the destination, is a folder where a volume is
/// mounted and `--insecure-links` lets the copy enter it. It counts as a
/// directory then, as for rsync, also without `--keep-dirlinks`.
///
/// Always `false` off Windows, where a mount point is a directory by itself.
#[must_use]
pub fn enters_mounted_folder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::confinement::session_optout_allowed()
            && open_entry(path, 0, LastName::Itself, Outside::Allowed)
                .and_then(|entry| crate::win_at::is_mounted(&entry, &entry.metadata()?))
                .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// The path of `name`, a name that a listing of `directory` gave.
///
/// On Windows a path drops dots and spaces at the end of a name, so the listed
/// `g.` would name its neighbour `g`. When a name of the result is of that
/// kind, the whole path gets the `\\?\` form, in which Windows, and every call
/// in this module, takes each name as it is: it means what was listed.
///
/// # Errors
///
/// `directory` has no such form, so nothing can be named safely.
pub fn listed_entry(directory: &Path, name: &std::ffi::OsStr) -> io::Result<std::path::PathBuf> {
    #[cfg(windows)]
    if crate::win_at::path_changes(name) || crate::win_held_dir::has_changing_name(directory) {
        return Ok(verbatim(directory)?.join(name));
    }
    Ok(directory.join(name))
}

/// `relative` below `directory`, its names meant as in `like`: when `like` has
/// the form that [`listed_entry`] gives, so has the result.
///
/// # Errors
///
/// As [`listed_entry`].
pub fn join_like(directory: &Path, relative: &Path, like: &Path) -> io::Result<std::path::PathBuf> {
    #[cfg(windows)]
    if is_verbatim(like) {
        return relative
            .iter()
            .try_fold(directory.to_path_buf(), |path, name| {
                listed_entry(&path, name)
            });
    }
    let _ = like;
    Ok(directory.join(relative))
}

/// `path` without `directory`, also when [`listed_entry`] put it in the
/// `\\?\` form; `None` when it does not lie below.
#[must_use]
pub fn below<'a>(directory: &Path, path: &'a Path) -> Option<&'a Path> {
    let below = path.strip_prefix(directory).ok();
    #[cfg(windows)]
    let below = below.or_else(|| {
        is_verbatim(path)
            .then(|| verbatim(directory).ok())
            .flatten()
            .and_then(|directory| path.strip_prefix(directory).ok())
    });
    below
}

#[cfg(windows)]
fn is_verbatim(path: &Path) -> bool {
    use std::path::Component;
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    )
}

/// The `\\?\` form of the directory that a listing of `path` reads.
#[cfg(windows)]
fn verbatim(path: &Path) -> io::Result<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::path::{Component, PathBuf, Prefix};
    if is_verbatim(path) {
        return Ok(path.to_path_buf());
    }
    // A listing asks for `path\*`, and Windows drops less from the end of a
    // name inside a path than from the last one. So the full path is taken with
    // a name behind it, too.
    let mut full = std::path::absolute(path.join("x"))?;
    full.pop();
    let mut names = full.components();
    let mut text = OsString::from(r"\\?\");
    match names.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(server, share) => {
                text.push(r"UNC\");
                text.push(server);
                text.push(r"\");
                text.push(share);
            }
            Prefix::DeviceNS(device) => text.push(device),
            _ => text.push(prefix.as_os_str()),
        },
        _ => return Err(io::ErrorKind::InvalidFilename.into()),
    }
    text.push(names.as_path());
    Ok(PathBuf::from(text))
}

/// [`symlink_metadata_secure`] for an entry of the destination: on Windows a
/// path that is not below the entered destination is refused.
///
/// # Errors
///
/// As [`symlink_metadata_secure`], and that refusal.
pub fn entry_metadata(path: &Path) -> io::Result<EntryMetadata> {
    #[cfg(windows)]
    {
        open_entry(path, 0, LastName::Itself, Outside::Refused)?
            .metadata()
            .map(EntryMetadata::Std)
    }
    #[cfg(not(windows))]
    {
        symlink_metadata_secure(path)
    }
}

/// `lstat` for a destination path, anchored on the pinned destination.
///
/// # Errors
///
/// The underlying `fstatat`/`lstat` error.
pub fn symlink_metadata(path: &Path) -> io::Result<EntryMetadata> {
    #[cfg(unix)]
    if let Some((fd, relative)) = crate::confinement::pinned_destination_relative(path) {
        use std::os::fd::AsFd;
        return crate::dir_sandbox::fstatat_nofollow(fd.as_fd(), relative.as_os_str())
            .map(EntryMetadata::At);
    }
    #[cfg(windows)]
    {
        open_entry(path, 0, LastName::Itself, Outside::Allowed)?
            .metadata()
            .map(EntryMetadata::Std)
    }
    #[cfg(not(windows))]
    {
        std::fs::symlink_metadata(path).map(EntryMetadata::Std)
    }
}

/// `stat` for a destination path, anchored on the pinned destination. The leaf
/// is followed wherever it leads.
///
/// # Errors
///
/// The underlying `fstatat`/`stat` error.
pub fn metadata(path: &Path) -> io::Result<EntryMetadata> {
    #[cfg(unix)]
    if let Some((fd, relative)) = crate::confinement::pinned_destination_relative(path) {
        use std::os::fd::AsFd;
        return crate::dir_sandbox::fstatat_follow(fd.as_fd(), relative.as_os_str())
            .map(EntryMetadata::At);
    }
    #[cfg(windows)]
    {
        let found = open_entry(path, 0, LastName::Itself, Outside::Allowed)?.metadata()?;
        if !found.is_symlink() {
            return Ok(EntryMetadata::Std(found));
        }
    }
    std::fs::metadata(path).map(EntryMetadata::Std)
}

/// `open(2)` of a destination path with `flags` and `mode`, anchored on the
/// pinned destination. `O_CLOEXEC` is always added.
///
/// # Errors
///
/// The underlying `openat` error, or `EINVAL` for a path with an interior NUL.
#[cfg(unix)]
pub fn open(path: &Path, flags: libc::c_int, mode: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsFd;
    match crate::confinement::pinned_destination_relative(path) {
        Some((fd, relative)) => openat_name(fd.as_fd(), &relative, flags, mode),
        None => openat_name(nix::fcntl::AT_FDCWD, path, flags, mode),
    }
}

/// `openat(dirfd, name, flags | O_CLOEXEC, mode)`.
#[cfg(unix)]
fn openat_name(
    dirfd: std::os::fd::BorrowedFd<'_>,
    name: &Path,
    flags: libc::c_int,
    mode: u32,
) -> io::Result<std::os::fd::OwnedFd> {
    use nix::{fcntl::OFlag, sys::stat::Mode};
    let flags = OFlag::from_bits_retain(flags) | OFlag::O_CLOEXEC;
    let mode = Mode::from_bits_retain(mode as libc::mode_t);
    Ok(nix::fcntl::openat(dirfd, name, flags, mode)?)
}

/// The directory holding `path`'s leaf, resolved beneath the pinned
/// destination the way upstream's secure walk resolves a relative name below
/// its cwd, and the leaf name.
///
/// Each directory component is opened `O_NOFOLLOW | O_DIRECTORY`; a symlink in
/// its place is followed only while its target is relative and stays beneath
/// the pin, whoever owns it. An absolute or empty target, a `..` above the pin
/// and an exhausted hop budget are refused with `ELOOP`. `None` means nothing
/// is pinned, `path` is not beneath the pin, `path` is the pin itself (upstream
/// names the root `.`, which has no parent to walk) or the opt-out is set, and
/// the caller resolves `path` as it always has.
///
/// # Errors
///
/// The walk's refusal or the underlying `openat`/`readlinkat` error.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/syscall.c:3103-3177` `ds_descend()` - the per-component rule.
/// - `rsync-3.5.2/syscall.c:3196-3311` `secure_walk_at()`.
#[cfg(unix)]
pub(crate) fn secure_parent(
    path: &Path,
) -> io::Result<Option<(std::os::fd::OwnedFd, std::ffi::OsString)>> {
    use std::os::fd::AsFd;
    // upstream: syscall.c:126-127 secure_relpath_active() - the opt-out turns
    // the secure resolver off and the name resolves as a plain path.
    if crate::confinement::session_optout_allowed() {
        return Ok(None);
    }
    let Some((pin, relative)) = crate::confinement::pinned_destination_relative(path) else {
        return Ok(None);
    };
    let Some(leaf) = relative.file_name() else {
        return Ok(None);
    };
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let dir = crate::dir_sandbox::walk_beneath(pin.as_fd(), parent)?;
    Ok(Some((dir, leaf.to_os_string())))
}

/// `lstat` for a destination entry whose directory components a peer can
/// influence, resolved through the secure walk beneath the pinned
/// destination (see `secure_parent`). Unpinned, it is [`symlink_metadata`].
///
/// upstream: `rsync-3.5.2/generator.c:2214-2216` checks `partialptr` with
/// `link_stat()`, an `x_lstat()` (`flist.c:519`) that goes through
/// `do_lstat_at()` (`syscall.c:2471`) and so resolves the relative partial-dir
/// parent with the secure walk; a refusal leaves `partialptr` NULL.
///
/// # Errors
///
/// The walk's refusal (`ELOOP`) or the underlying `fstatat`/`lstat` error.
pub fn symlink_metadata_secure(path: &Path) -> io::Result<EntryMetadata> {
    #[cfg(unix)]
    if let Some((dir, leaf)) = secure_parent(path)? {
        use std::os::fd::AsFd;
        return crate::dir_sandbox::fstatat_nofollow(dir.as_fd(), &leaf).map(EntryMetadata::At);
    }
    symlink_metadata(path)
}

/// `stat` for a destination entry whose directory components a peer can
/// influence.
///
/// The parent resolves through the secure walk beneath the pinned
/// destination (see `secure_parent`) and the leaf is followed. Unpinned, it
/// is [`metadata`].
///
/// upstream: `rsync-3.5.2/flist.c:514-526` `link_stat()` follows a `-K`
/// dirlink with `x_stat()`, which goes through `do_stat_at()`
/// (`syscall.c:2466`): the parent by the secure walk, the leaf followed.
///
/// # Errors
///
/// The walk's refusal (`ELOOP`) or the underlying `fstatat`/`stat` error.
pub fn metadata_secure(path: &Path) -> io::Result<EntryMetadata> {
    #[cfg(unix)]
    if let Some((dir, leaf)) = secure_parent(path)? {
        use std::os::fd::AsFd;
        return crate::dir_sandbox::fstatat_follow(dir.as_fd(), &leaf).map(EntryMetadata::At);
    }
    metadata(path)
}

/// `unlink(2)` of a destination entry whose directory components a peer can
/// influence.
///
/// It goes through the secure walk beneath the pinned destination (see
/// `secure_parent`); unpinned, it is [`std::fs::remove_file`]. A partial dir
/// that is a symlink out of the destination is refused instead of having a
/// file outside the tree removed.
///
/// upstream: `rsync-3.5.2/receiver.c:1307-1314` removes a consumed
/// `--partial-dir` basis with `do_unlink_at()` under `operator_path_resolve`,
/// never by a path that follows a symlinked partial dir out of the tree.
///
/// # Errors
///
/// The walk's refusal (`ELOOP`) or the underlying `unlinkat`/`unlink` error.
pub fn remove_file_secure(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some((dir, leaf)) = secure_parent(path)? {
        use std::os::fd::AsFd;
        return crate::dir_sandbox::at_syscalls::unlinkat(
            dir.as_fd(),
            &leaf,
            crate::dir_sandbox::UnlinkFlags::File,
        );
    }
    #[cfg(windows)]
    {
        remove_secure(path, Removal::File)
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)
    }
}

/// `open(2)` of a destination entry whose directory components a peer can
/// influence.
///
/// The parent resolves through the secure walk beneath the pinned
/// destination (see `secure_parent`) and the leaf opens with
/// `flags | O_NOFOLLOW`.
/// `None` when nothing is pinned or `path` is not beneath the pin.
///
/// upstream: `rsync-3.5.2/receiver.c:1083-1087` opens a relative
/// `--partial-dir` basis with `secure_relative_open(NULL, fnamecmp,
/// O_RDONLY, 0)` (`syscall.c:3314`).
///
/// # Errors
///
/// The walk's refusal (`ELOOP`), `ELOOP` for a symlink leaf, or the
/// underlying `openat` error.
#[cfg(unix)]
pub fn open_secure(path: &Path, flags: libc::c_int) -> io::Result<Option<std::os::fd::OwnedFd>> {
    use std::os::fd::AsFd;
    let Some((dir, leaf)) = secure_parent(path)? else {
        return Ok(None);
    };
    openat_name(dir.as_fd(), Path::new(&leaf), flags | libc::O_NOFOLLOW, 0).map(Some)
}

/// Creates a new destination file for writing, failing if the name exists -
/// `OpenOptions::new().write(true).create_new(true)` anchored on the pin.
///
/// # Errors
///
/// As [`open`]; `EEXIST` when the name is already taken.
#[cfg(unix)]
pub fn create_new(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    open(path, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode).map(std::fs::File::from)
}

/// Opens a destination directory for reading, anchored on the pin.
///
/// # Errors
///
/// As [`open`]; `ENOTDIR` when `path` is not a directory.
#[cfg(unix)]
pub fn open_dir(path: &Path) -> io::Result<std::os::fd::OwnedFd> {
    open(path, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// Opens a destination file for reading, anchored on the pinned destination.
///
/// Upstream reads a basis, a `--partial-dir` leaf, a `--fuzzy` candidate and
/// the `--inplace --backup` pre-image by a name relative to the cwd
/// `change_dir()` entered, so a destination swapped after the walk cannot
/// redirect the read to another directory's file. A symlink leaf is refused,
/// as upstream opens both with `O_NOFOLLOW`.
///
/// upstream: `rsync-3.5.2/receiver.c:1086-1093` opens the basis by its
/// relative name (`do_open_atfd()` adds `O_NOFOLLOW`, syscall.c:4084);
/// `rsync-3.5.2/util1.c:411-412` `copy_file()` opens the pre-image the same
/// way.
///
/// # Errors
///
/// The underlying `openat`/`open` error; `ELOOP` for a symlink leaf, on Windows
/// its counterpart ([`crate::is_symlink_refusal`]).
pub fn open_read(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        open(path, libc::O_RDONLY | libc::O_NOFOLLOW, 0).map(std::fs::File::from)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
        let file = crate::win_held_dir::open_content(path, FILE_GENERIC_READ)?;
        if file.metadata()?.is_dir() {
            // `File::open` gives this error for a directory.
            return Err(io::Error::from_raw_os_error(
                ERROR_ACCESS_DENIED.cast_signed(),
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::File::open(path)
    }
}

/// Lists a destination directory, anchored on the pinned destination, with
/// each entry's `lstat`.
///
/// `.` and `..` are omitted and the order is the directory's own. An entry
/// whose `lstat` fails - removed between the listing and the stat - is left
/// out, as a vanished candidate is of no use to the caller.
///
/// upstream: `rsync-3.5.2/generator.c:2230` reads the `--fuzzy` dirlist by a
/// name relative to the entered destination (`get_dirlist(dn, -1, ...)`), so a
/// swapped destination cannot offer another directory's files as candidates.
///
/// # Errors
///
/// The error opening or reading the directory.
pub fn read_dir(path: &Path) -> io::Result<Vec<(std::ffi::OsString, EntryMetadata)>> {
    #[cfg(unix)]
    if crate::confinement::pinned_destination_relative(path).is_some() {
        use std::os::fd::AsFd;
        let dir = std::fs::File::from(open_dir(path)?);
        let lookup = dir.try_clone()?;
        let names = crate::dir_sandbox::at_syscalls::list_dir_fd(dir)?;
        return Ok(names
            .into_iter()
            .filter_map(|entry| {
                let name = entry.into_file_name();
                crate::dir_sandbox::fstatat_nofollow(lookup.as_fd(), &name)
                    .ok()
                    .map(|meta| (name, EntryMetadata::At(meta)))
            })
            .collect());
    }
    Ok(std::fs::read_dir(path)?
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((entry.file_name(), EntryMetadata::Std(meta)))
        })
        .collect())
}

/// `chmod(2)` of a destination path, anchored on the pinned destination. The
/// leaf is followed, as `chmod` follows it.
///
/// # Errors
///
/// The underlying `fchmodat`/`chmod` error.
pub fn set_permissions(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use nix::sys::stat::{FchmodatFlags, Mode};
        let mode = Mode::from_bits_retain(mode as libc::mode_t);
        at_call(path, |dirfd, name| {
            nix::sys::stat::fchmodat(dirfd, name, mode, FchmodatFlags::FollowSymlink)
        })
    }
    #[cfg(not(unix))]
    {
        set_readonly(path, mode & 0o200 == 0)
    }
}

/// Sets or clears the read-only attribute of a destination path. The leaf is
/// followed; below the entered destination a link that leaves it is refused.
///
/// # Errors
///
/// The refusal of a link ([`crate::is_symlink_refusal`]), or the error of
/// reading or setting the attributes.
#[cfg(not(unix))]
pub fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_READONLY, FILE_WRITE_ATTRIBUTES,
        };
        let entry = open_entry(
            path,
            FILE_WRITE_ATTRIBUTES,
            LastName::Followed,
            Outside::Allowed,
        )?;
        let before = entry.metadata()?.file_attributes();
        let after = if readonly {
            before | FILE_ATTRIBUTE_READONLY
        } else {
            before & !FILE_ATTRIBUTE_READONLY
        };
        if after == before {
            return Ok(());
        }
        crate::win_at::set_attributes(&entry, after)
    }
    #[cfg(not(windows))]
    {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_readonly(readonly);
        std::fs::set_permissions(path, permissions)
    }
}

/// Sets a destination path's modification time, leaving its access time,
/// anchored on the pinned destination. The leaf is followed, as
/// [`crate::set_path_times`] follows it.
///
/// # Errors
///
/// The underlying `utimensat` error.
pub fn set_mtime(path: &Path, mtime: filetime::FileTime) -> io::Result<()> {
    #[cfg(unix)]
    {
        use nix::sys::{stat::UtimensatFlags, time::TimeSpec};
        let mtime = TimeSpec::new(mtime.unix_seconds() as _, mtime.nanoseconds().into());
        at_call(path, |dirfd, name| {
            let flags = UtimensatFlags::FollowSymlink;
            nix::sys::stat::utimensat(dirfd, name, &TimeSpec::UTIME_OMIT, &mtime, flags)
        })
    }
    #[cfg(not(unix))]
    {
        crate::set_path_times(path, None, Some(mtime), true)
    }
}

/// Runs one `*at` call for `path`: on the pinned destination descriptor with
/// the remainder beneath it, or on `AT_FDCWD` with the path itself.
#[cfg(unix)]
fn at_call(
    path: &Path,
    call: impl FnOnce(std::os::fd::BorrowedFd<'_>, &Path) -> nix::Result<()>,
) -> io::Result<()> {
    use std::os::fd::AsFd;
    match crate::confinement::pinned_destination_relative(path) {
        Some((fd, relative)) => Ok(call(fd.as_fd(), &relative)?),
        None => Ok(call(nix::fcntl::AT_FDCWD, path)?),
    }
}

/// Runs `call` with a spelling of `path` that resolves through the pinned
/// destination descriptor, for consumers that accept only a path - libacl's
/// `acl_get_file()` behind the default-ACL read.
///
/// On Linux that spelling is the descriptor's `/proc/self/fd/N` magic link
/// joined with the remainder, which the kernel resolves exactly as
/// `fstatat(N, remainder)` would, so the consumer's own syscalls are anchored
/// without changing in number. The descriptor is held for the duration of
/// `call`, so the number cannot be reused under it. When nothing is pinned, or
/// `path` lies outside the pin, `call` gets `Some(path)` itself.
///
/// A pinned path that has no such spelling - `/proc` not mounted (a chroot
/// without it), or a Unix without `/proc/self/fd` - gives `call` `None`: the
/// consumer then reaches the entry through a descriptor opened beneath the pin
/// (`open`, `open_dir`), or by the means its platform offers, rather than
/// resolving `path` from `/` as if nothing were pinned.
pub fn with_anchored_path<T>(path: &Path, call: impl FnOnce(Option<&Path>) -> T) -> T {
    #[cfg(unix)]
    if let Some((fd, relative)) = crate::confinement::pinned_destination_relative(path) {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            static PROC_FD_MOUNTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *PROC_FD_MOUNTED.get_or_init(|| Path::new("/proc/self/fd").is_dir()) {
                let anchored =
                    std::path::PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
                        .join(relative);
                let result = call(Some(&anchored));
                drop(fd);
                return result;
            }
        }
        drop((fd, relative));
        return call(None);
    }
    call(Some(path))
}
