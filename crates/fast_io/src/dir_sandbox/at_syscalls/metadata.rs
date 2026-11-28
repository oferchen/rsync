//! `AtMetadata` and the `fstatat(AT_SYMLINK_NOFOLLOW)` primitive.
//!
//! Owns the lstat-class SEC-1.f surface: the typed [`AtMetadata`] wrapper
//! over `libc::stat`, the platform-conditional `widen_*` helpers that
//! match [`std::os::unix::fs::MetadataExt`] widths, and
//! [`fstatat_nofollow`] which fills the struct without following a
//! terminal symlink.
//!
//! The SEC-1.f callers pass a single leaf name, because a sandbox decision has
//! to be made one component at a time. The primitives themselves do not
//! require that: `name` is handed to `fstatat(2)` as written, so a caller whose
//! anchor is not the leaf's immediate parent - [`crate::pinned_root`], anchored
//! on the module root - may pass a deeper relative path, which resolves exactly
//! as a path-based `lstat` of the same operand would. That caller is not making
//! a confinement decision with it; see its docs.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;

/// Metadata returned by [`fstatat_nofollow`].
///
/// Owns the raw `libc::stat` filled by the kernel and exposes typed
/// accessors named and widened after
/// [`std::os::unix::fs::MetadataExt`], so a caller can read the same
/// fields off either. Two populations consume it: the lstat-class
/// SEC-1.f cutover sites (`is_symlink` / `is_dir` / `is_file` / `dev` /
/// `ino` / `mode` / `size`), and the sender's file-list builder, which
/// needs every field `make_file()` puts on the wire (`gid` / `nlink` /
/// `rdev` / `atime` / `birthtime` and the device/special predicates).
/// The fields are kept private so future kernels can grow
/// `struct stat` without breaking the wire of this type.
///
/// `AtMetadata` is constructed only through [`fstatat_nofollow`]; there
/// is no public constructor. The type is `Copy` because `libc::stat` is
/// `Copy` on every supported target.
#[derive(Clone, Copy, Debug)]
pub struct AtMetadata {
    stat: libc::stat,
}

/// The `st_mode` of an [`AtMetadata`] without the rest of its `struct stat`:
/// four bytes per entry instead of the whole record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryMode(u32);

impl EntryMode {
    fn file_type(self) -> u32 {
        self.0 & widen_mode(libc::S_IFMT)
    }

    /// Returns `true` when the entry is a symbolic link.
    #[must_use]
    pub fn is_symlink(self) -> bool {
        self.file_type() == widen_mode(libc::S_IFLNK)
    }

    /// Returns `true` when the entry is a directory.
    #[must_use]
    pub fn is_dir(self) -> bool {
        self.file_type() == widen_mode(libc::S_IFDIR)
    }

    /// Returns `true` when the entry is a regular file.
    #[must_use]
    pub fn is_file(self) -> bool {
        self.file_type() == widen_mode(libc::S_IFREG)
    }

    /// Returns `true` when the entry is a block or character device.
    #[must_use]
    pub fn is_device(self) -> bool {
        let file_type = self.file_type();
        file_type == widen_mode(libc::S_IFBLK) || file_type == widen_mode(libc::S_IFCHR)
    }
}

impl AtMetadata {
    /// The entry's file-type bits, small enough to keep for every child of a
    /// large directory.
    #[must_use]
    pub fn entry_mode(&self) -> EntryMode {
        EntryMode(widen_mode(self.stat.st_mode))
    }

    /// Returns `true` when the entry is a symbolic link.
    ///
    /// Because [`fstatat_nofollow`] passes `AT_SYMLINK_NOFOLLOW`, a
    /// symlink at the leaf is reported as a symlink rather than
    /// resolved to its target.
    #[must_use]
    pub fn is_symlink(&self) -> bool {
        self.entry_mode().is_symlink()
    }

    /// Returns `true` when the entry is a directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.entry_mode().is_dir()
    }

    /// Returns `true` when the entry is a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.entry_mode().is_file()
    }

    /// Returns `true` when the entry is a block or character device.
    #[must_use]
    pub fn is_device(&self) -> bool {
        self.entry_mode().is_device()
    }

    /// Device id of the filesystem containing the entry.
    ///
    /// Widened to `u64` to match
    /// [`std::os::unix::fs::MetadataExt::dev`]. The widening is
    /// platform-conditional because `dev_t` is `i32` on macOS but
    /// `u64` on Linux.
    #[must_use]
    pub fn dev(&self) -> u64 {
        widen_dev(self.stat.st_dev)
    }

    /// Inode number.
    ///
    /// Widened to `u64` to match
    /// [`std::os::unix::fs::MetadataExt::ino`].
    #[must_use]
    pub fn ino(&self) -> u64 {
        widen_ino(self.stat.st_ino)
    }

    /// Raw `st_mode` from `struct stat`.
    #[must_use]
    pub fn mode(&self) -> u32 {
        widen_mode(self.stat.st_mode)
    }

    /// Owning user id (`st_uid`). `uid_t` is `u32` on every supported
    /// target, so no widening is needed.
    #[must_use]
    pub fn uid(&self) -> u32 {
        self.stat.st_uid
    }

    /// Size of the file in bytes (or the length of the symlink target
    /// when [`is_symlink`](Self::is_symlink) is `true`).
    #[must_use]
    pub fn size(&self) -> u64 {
        widen_size(self.stat.st_size)
    }

    /// Whole-second modification time (`st_mtime`), matching
    /// [`std::os::unix::fs::MetadataExt::mtime`].
    ///
    /// Paired with [`mtime_nsec`](Self::mtime_nsec) and [`size`](Self::size)
    /// this is the whole of upstream's changed-file guard, so a caller holding
    /// a parent descriptor can decide "still the entry I chose" without a
    /// second, path-based stat.
    ///
    /// upstream: `rsync-3.5.2/sender.c:451` - `st.st_mtime != file->modtime`.
    #[must_use]
    pub fn mtime(&self) -> i64 {
        widen_time(self.stat.st_mtime)
    }

    /// Sub-second component of the modification time (`st_mtime_nsec`),
    /// matching [`std::os::unix::fs::MetadataExt::mtime_nsec`].
    ///
    /// upstream: `rsync-3.5.2/sender.c:454` - the `ST_MTIME_NSEC` compare.
    #[must_use]
    pub fn mtime_nsec(&self) -> i64 {
        widen_time(self.stat.st_mtime_nsec)
    }

    /// Owning group id (`st_gid`). `gid_t` is `u32` on every supported target.
    #[must_use]
    pub fn gid(&self) -> u32 {
        self.stat.st_gid
    }

    /// Hard link count, widened to `u64` to match
    /// [`std::os::unix::fs::MetadataExt::nlink`].
    ///
    /// `nlink_t` is `u16` on macOS, `u32` on aarch64 Linux and `u64` on x86_64
    /// Linux, so the widening is a cast rather than a `From`.
    #[must_use]
    pub fn nlink(&self) -> u64 {
        widen_nlink(self.stat.st_nlink)
    }

    /// Device id this entry *is*, for block and character devices (`st_rdev`).
    ///
    /// Widened to `u64` to match [`std::os::unix::fs::MetadataExt::rdev`]; the
    /// widening is platform-conditional for the same reason [`dev`](Self::dev)
    /// is.
    #[must_use]
    pub fn rdev(&self) -> u64 {
        widen_dev(self.stat.st_rdev)
    }

    /// Whole-second access time (`st_atime`), matching
    /// [`std::os::unix::fs::MetadataExt::atime`].
    #[must_use]
    pub fn atime(&self) -> i64 {
        widen_time(self.stat.st_atime)
    }
    /// Sub-second access time (`st_atime_nsec`), matching
    /// [`std::os::unix::fs::MetadataExt::atime_nsec`].
    #[must_use]
    pub fn atime_nsec(&self) -> i64 {
        widen_time(self.stat.st_atime_nsec)
    }

    /// Creation ("birth") time, when the platform's `struct stat` carries one.
    ///
    /// `st_birthtime` is a BSD field: Apple and the BSDs fill it, Linux's
    /// `struct stat` has no such member at all - a birth time is reachable
    /// there only through `statx(STATX_BTIME)`, which `fstatat` is not. The
    /// `None` arm is therefore a statement about the syscall, not about the
    /// filesystem, and callers must treat it the way they already treat
    /// [`std::fs::Metadata::created`] returning `Err` on a filesystem that does
    /// not record one.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:2564` `get_create_time()` - the crtime source is
    /// chosen at configure time (`st_birthtime`, `getattrlist()`, ...), and that
    /// choice is what gates `--crtimes`.
    #[must_use]
    pub fn birthtime(&self) -> Option<(i64, i64)> {
        birthtime_of(&self.stat)
    }

    /// Returns `true` when the entry is a block device.
    #[must_use]
    pub fn is_block_device(&self) -> bool {
        (self.stat.st_mode & libc::S_IFMT) == libc::S_IFBLK
    }

    /// Returns `true` when the entry is a character device.
    #[must_use]
    pub fn is_char_device(&self) -> bool {
        (self.stat.st_mode & libc::S_IFMT) == libc::S_IFCHR
    }

    /// Returns `true` when the entry is a FIFO.
    #[must_use]
    pub fn is_fifo(&self) -> bool {
        (self.stat.st_mode & libc::S_IFMT) == libc::S_IFIFO
    }

    /// Returns `true` when the entry is a unix-domain socket.
    #[must_use]
    pub fn is_socket(&self) -> bool {
        (self.stat.st_mode & libc::S_IFMT) == libc::S_IFSOCK
    }
}

/// Apple's `struct stat` carries `st_birthtime`; read it.
///
/// The BSDs carry the same member and would be a mechanical addition to this
/// `cfg`; they are left out because oc does not ship them, and `None` is the
/// safe answer for a target nobody has measured.
#[cfg(target_vendor = "apple")]
fn birthtime_of(stat: &libc::stat) -> Option<(i64, i64)> {
    Some((
        widen_time(stat.st_birthtime),
        widen_time(stat.st_birthtime_nsec),
    ))
}

/// Everywhere else `struct stat` has no birth-time member, so `fstatat` cannot
/// report one. See [`AtMetadata::birthtime`].
#[cfg(not(target_vendor = "apple"))]
fn birthtime_of(_stat: &libc::stat) -> Option<(i64, i64)> {
    None
}

/// Widen `st_nlink` to `u64`. `nlink_t` is `u16` on macOS, `u32` on aarch64
/// Linux and `u64` on x86_64 Linux, so a `From` impl does not exist on every
/// target and the cast is required for portability; it only looks redundant on
/// x86_64 Linux.
#[allow(clippy::unnecessary_cast)]
fn widen_nlink(value: libc::nlink_t) -> u64 {
    value as u64
}

/// Widen `st_dev` to `u64`. `dev_t` is `i32` on macOS and `u64` on
/// Linux; the two `#[cfg]` arms keep the conversion explicit without
/// triggering `clippy::unnecessary_cast` on either platform.
#[cfg(target_os = "macos")]
fn widen_dev(value: libc::dev_t) -> u64 {
    value as u64
}

/// Linux widening for `st_dev`: identity, since `dev_t` is already
/// `u64` on every supported glibc/musl target.
#[cfg(not(target_os = "macos"))]
fn widen_dev(value: libc::dev_t) -> u64 {
    value
}

/// Widen `st_ino` to `u64`. `ino_t` is `u64` on every supported Unix
/// target we ship, so the conversion is the identity.
fn widen_ino(value: libc::ino_t) -> u64 {
    value
}

/// Widen `st_size` to `u64`. `off_t` is signed (`i64`) on every
/// supported Unix target.
fn widen_size(value: libc::off_t) -> u64 {
    value as u64
}

/// Widen a `struct stat` time field to `i64`. `time_t` is `i64` everywhere we
/// ship, but `st_mtime_nsec` is `c_long`, which is `i32` on 32-bit targets.
fn widen_time(value: impl Into<i64>) -> i64 {
    value.into()
}

/// Widen `st_mode` to `u32`. `mode_t` is `u16` on macOS and `u32` on
/// Linux; the two `#[cfg]` arms keep the conversion explicit without
/// triggering `clippy::useless_conversion` (Linux) or
/// `clippy::unnecessary_cast` (either platform).
#[cfg(target_os = "macos")]
pub(super) fn widen_mode(value: libc::mode_t) -> u32 {
    u32::from(value)
}

/// Linux widening for `st_mode`: identity, since `mode_t` is already
/// `u32` on every supported glibc/musl target.
#[cfg(not(target_os = "macos"))]
pub(super) fn widen_mode(value: libc::mode_t) -> u32 {
    value
}

/// Issue `fstatat(dirfd, name, &mut stat, AT_SYMLINK_NOFOLLOW)`.
///
/// The leaf is resolved relative to `dirfd` and is **not** followed if
/// it turns out to be a symlink, so a TOCTOU symlink swap between path
/// walk and stat cannot redirect the call to a different inode. This is
/// the SEC-1.f primitive consumed by every lstat-class cutover site.
///
/// `name` must not contain an interior NUL byte; callers that pull
/// names from `Path::file_name` cannot trigger this (paths cannot
/// contain NUL on Unix).
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd`.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EACCES` when the caller lacks search permission on `dirfd`.
/// - `EINVAL` when `name` contains an interior NUL byte (translated
///   from [`std::ffi::NulError`]).
pub fn fstatat_nofollow(dirfd: BorrowedFd<'_>, name: &OsStr) -> io::Result<AtMetadata> {
    fstatat_with_flags(dirfd, name, libc::AT_SYMLINK_NOFOLLOW)
}

/// Issue `fstatat(dirfd, name, &mut stat, 0)` - the leaf **is** followed.
///
/// The dirfd still pins the parent, so no component above the leaf can be
/// swapped out from under the call; only the leaf itself resolves as a
/// symlink would. This is the `--copy-links` half of a stat pair whose other
/// half is [`fstatat_nofollow`], mirroring upstream's one call site that
/// chooses between the two by that flag.
///
/// upstream: `rsync-3.5.2/sender.c:435-437` - `copy_links ? do_stat_atfd(dfd,
/// bname, &st) : do_lstat_atfd(dfd, bname, &st)`.
///
/// `name` must not contain an interior NUL byte; callers that pull names from
/// `Path::file_name` cannot trigger this (paths cannot contain NUL on Unix).
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim; see [`fstatat_nofollow`],
/// plus `ELOOP` for a symlink chain at the leaf that does not terminate.
pub fn fstatat_follow(dirfd: BorrowedFd<'_>, name: &OsStr) -> io::Result<AtMetadata> {
    fstatat_with_flags(dirfd, name, 0)
}

/// The single `fstatat(2)` call behind [`fstatat_nofollow`] and
/// [`fstatat_follow`]; `flags` is the only difference between them.
fn fstatat_with_flags(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    flags: libc::c_int,
) -> io::Result<AtMetadata> {
    let c_name =
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    // SAFETY:
    // - `dirfd.as_raw_fd()` returns the raw fd of a `BorrowedFd<'_>`
    //   whose lifetime is bound to the borrow and outlives the syscall.
    // - `c_name.as_ptr()` is a valid NUL-terminated C string borrowed
    //   for the duration of the call; the kernel does not retain the
    //   pointer past return.
    // - `stat.as_mut_ptr()` points at a stack-local
    //   `MaybeUninit<libc::stat>` that the kernel writes through. On
    //   success we assume the struct is fully initialised (the kernel
    //   contract for `fstatat(2)` on success); on failure we never read
    //   from it.
    // - `flags` is `0` or `AT_SYMLINK_NOFOLLOW`, the only two values the
    //   two public wrappers above pass, and both are valid for `fstatat(2)`.
    #[allow(unsafe_code)]
    let (rc, stat) = unsafe {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let rc = libc::fstatat(dirfd.as_raw_fd(), c_name.as_ptr(), stat.as_mut_ptr(), flags);
        (rc, stat)
    };

    if rc == 0 {
        // SAFETY: `fstatat` returned 0, so the kernel has fully
        // initialised the `libc::stat` we passed in.
        #[allow(unsafe_code)]
        let stat = unsafe { stat.assume_init() };
        Ok(AtMetadata { stat })
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::fstatat_nofollow;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    /// [`AtMetadata`](super::AtMetadata) and [`std::fs::Metadata`] must agree on
    /// the identity and comparison fields for the same file.
    ///
    /// This is not a tautology across platforms. `fstatat_nofollow` calls
    /// `libc::fstatat`, while `std::fs::symlink_metadata` on Linux goes through
    /// `statx` and reconstructs `st_dev` from the returned major/minor pair. Any
    /// caller that stats a file both ways and then compares the two results -
    /// which is how the receiver's alt-dest basis lookup verifies that a
    /// path-based stat landed on the inode the confined stat saw - is silently
    /// broken if those reconstructions differ on any target.
    ///
    /// Kept as a standing invariant rather than a one-off probe: it costs two
    /// syscalls and it fails loudly on the platform where it stops holding.
    #[test]
    fn at_metadata_agrees_with_std_metadata_on_the_same_file() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("probe.bin");
        std::fs::write(&path, b"probe payload").expect("write probe file");

        let dir = std::fs::File::open(temp.path()).expect("open temp dir");
        let at = fstatat_nofollow(dir.as_fd(), std::ffi::OsStr::new("probe.bin"))
            .expect("fstatat the probe file");
        let std_meta = std::fs::symlink_metadata(&path).expect("symlink_metadata");

        assert_eq!(at.dev(), std_meta.dev(), "st_dev disagrees");
        assert_eq!(at.ino(), std_meta.ino(), "st_ino disagrees");
        assert_eq!(at.size(), std_meta.len(), "size disagrees");
        assert_eq!(at.mode(), std_meta.mode(), "st_mode disagrees");
        assert_eq!(at.uid(), std_meta.uid(), "st_uid disagrees");
    }
}
