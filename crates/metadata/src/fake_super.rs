//! Fake super-user mode for preserving privileged metadata without root.
//!
//! When `--fake-super` is enabled, privileged file attributes (ownership,
//! device numbers, special file types) are stored in extended attributes
//! instead of being applied directly. This allows backup/restore operations
//! without requiring root privileges.
//!
//! # Wire Format
//!
//! The fake-super stat xattr (`user.rsync.%stat` on Linux, `rsync.%stat`
//! elsewhere) stores metadata in the format matching upstream:
//! ```text
//! <mode_octal> <rdev_major>,<rdev_minor> <uid>:<gid>
//! ```
//!
//! Examples:
//! - Regular file: `100644 0,0 1000:1000`
//! - Device file: `60660 8,0 0:6` (block device major 8, minor 0)
//! - Symlink: `120777 0,0 1000:1000`

use std::fs::Metadata;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The xattr name used to store fake-super metadata.
///
/// Linux extended attributes require the `user.` namespace prefix; other
/// platforms use a flat xattr namespace, so upstream stores the attribute under
/// bare `rsync.` there. Using the Linux name unconditionally would write an
/// attribute literally called `user.rsync.%stat` on macOS/BSD and break
/// fake-super interop and round-trip. upstream: xattrs.c:69-75 RSYNC_PREFIX
/// (`HAVE_LINUX_XATTRS`).
#[cfg(target_os = "linux")]
pub const FAKE_SUPER_XATTR: &str = "user.rsync.%stat";
/// The fake-super stat xattr name on non-Linux platforms (flat namespace).
#[cfg(not(target_os = "linux"))]
pub const FAKE_SUPER_XATTR: &str = "rsync.%stat";

/// The xattr name used to store a fake-super access ACL.
///
/// Follows the same platform-prefix rule as [`FAKE_SUPER_XATTR`].
/// upstream: `xattrs.c:80-81` `XACC_ACL_ATTR` (`RSYNC_PREFIX "%aacl"`).
#[cfg(target_os = "linux")]
pub const FAKE_SUPER_ACCESS_ACL_XATTR: &str = "user.rsync.%aacl";
/// The fake-super access-ACL xattr name on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub const FAKE_SUPER_ACCESS_ACL_XATTR: &str = "rsync.%aacl";

/// The xattr name used to store a fake-super default (directory) ACL.
///
/// Follows the same platform-prefix rule as [`FAKE_SUPER_XATTR`].
/// upstream: `xattrs.c:82-83` `XDEF_ACL_ATTR` (`RSYNC_PREFIX "%dacl"`).
#[cfg(target_os = "linux")]
pub const FAKE_SUPER_DEFAULT_ACL_XATTR: &str = "user.rsync.%dacl";
/// The fake-super default-ACL xattr name on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub const FAKE_SUPER_DEFAULT_ACL_XATTR: &str = "rsync.%dacl";

/// Parsed fake-super metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeSuperStat {
    /// File mode (type + permissions).
    pub mode: u32,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
    /// Device number (major, minor) for special files.
    pub rdev: Option<(u32, u32)>,
}

impl FakeSuperStat {
    /// Creates a new `FakeSuperStat` from file metadata.
    ///
    /// On Unix, extracts mode, uid, gid, and device numbers from the metadata.
    /// On non-Unix, returns default values (regular file owned by uid/gid 0)
    /// since Windows metadata lacks POSIX ownership fields.
    #[cfg(unix)]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self::from_stat(
            metadata.mode(),
            metadata.rdev(),
            metadata.uid(),
            metadata.gid(),
        )
    }

    /// Creates a `FakeSuperStat` from an entry's stat, read through its own
    /// `%stat` record or not.
    #[cfg(unix)]
    #[must_use]
    pub fn from_entry_metadata(stat: &fast_io::EntryMetadata) -> Self {
        Self::from_stat(stat.mode(), stat.rdev(), stat.uid(), stat.gid())
    }

    #[cfg(unix)]
    fn from_stat(mode: u32, rdev: u64, uid: u32, gid: u32) -> Self {
        // upstream: xattrs.c:set_stat_xattr() - includes rdev for device files
        let rdev = is_device_file(mode).then(|| (major(rdev), minor(rdev)));
        Self {
            mode,
            uid,
            gid,
            rdev,
        }
    }

    /// Creates a new `FakeSuperStat` from file metadata (non-Unix fallback).
    ///
    /// Returns default values since non-Unix platforms lack POSIX
    /// ownership and mode semantics.
    #[cfg(not(unix))]
    pub fn from_metadata(_metadata: &Metadata) -> Self {
        Self {
            mode: 0o100644,
            uid: 0,
            gid: 0,
            rdev: None,
        }
    }

    /// Encodes the stat to the wire format used in xattrs.
    ///
    /// Format: `<mode_octal> <rdev_major>,<rdev_minor> <uid>:<gid>`
    ///
    /// This matches upstream rsync's `set_stat_xattr()` in `xattrs.c`.
    pub fn encode(&self) -> String {
        let (major, minor) = self.rdev.unwrap_or((0, 0));
        format!(
            "{:o} {},{} {}:{}",
            self.mode, major, minor, self.uid, self.gid
        )
    }

    /// Decodes the stat from the wire format.
    ///
    /// Format: `<mode_octal> <rdev_major>,<rdev_minor> <uid>:<gid>`
    ///
    /// This matches upstream rsync's `get_stat_xattr()` in `xattrs.c`.
    ///
    /// # Errors
    ///
    /// Returns an error if the format is invalid.
    pub fn decode(s: &str) -> io::Result<Self> {
        let parts: Vec<&str> = s.split_whitespace().collect();

        if parts.len() != 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid fake-super format: expected 3 parts, got {}",
                    parts.len()
                ),
            ));
        }

        let mode = u32::from_str_radix(parts[0], 8).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid mode '{}': {}", parts[0], e),
            )
        })?;

        let rdev_parts: Vec<&str> = parts[1].split(',').collect();
        if rdev_parts.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid rdev format: '{}'", parts[1]),
            ));
        }

        let major: u32 = rdev_parts[0].parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid rdev major '{}': {}", rdev_parts[0], e),
            )
        })?;

        let minor: u32 = rdev_parts[1].parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid rdev minor '{}': {}", rdev_parts[1], e),
            )
        })?;

        let rdev = if major == 0 && minor == 0 {
            None
        } else {
            Some((major, minor))
        };

        let uid_gid: Vec<&str> = parts[2].split(':').collect();
        if uid_gid.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid uid:gid format: '{}'", parts[2]),
            ));
        }

        let uid: u32 = uid_gid[0].parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid uid '{}': {}", uid_gid[0], e),
            )
        })?;

        let gid: u32 = uid_gid[1].parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid gid '{}': {}", uid_gid[1], e),
            )
        })?;

        Ok(Self {
            mode,
            uid,
            gid,
            rdev,
        })
    }

    /// Returns `true` when the encoded mode denotes a regular file.
    ///
    /// Under `--fake-super` a device/FIFO/socket is stored as a regular
    /// on-disk placeholder, so the placeholder's own `fs::Metadata` always
    /// reports a regular file. The *effective* type - which drives non-regular
    /// handling such as hard-link cohort leader selection - must come from the
    /// `%stat`-encoded mode. Mirrors upstream, where `x_lstat()` layers
    /// `get_stat_xattr()` over `lstat()` so hlink/generator see the recorded
    /// type rather than the placeholder's regular mode.
    /// upstream: xattrs.c:get_stat_xattr() consumed via x_lstat()
    pub const fn is_regular_file(&self) -> bool {
        const S_IFMT: u32 = 0o170000;
        const S_IFREG: u32 = 0o100000;
        self.mode & S_IFMT == S_IFREG
    }
}

/// The uid and gid a fake-super receiver records for a transferred file.
///
/// An `--chown` override wins. Otherwise an id is recorded only when
/// `--owner` or `--group` preserves it, and is 0 when it does not.
/// upstream: rsync.c:732-734 - set_stat_xattr() records F_OWNER(file) and
/// F_GROUP(file), which hold 0 for an id the transfer does not preserve.
pub fn fake_super_ids(
    options: &crate::MetadataOptions,
    uid: Option<u32>,
    gid: Option<u32>,
) -> (u32, u32) {
    let recorded_id = |override_id: Option<u32>, preserve: bool, id: Option<u32>| {
        override_id.or_else(|| id.filter(|_| preserve)).unwrap_or(0)
    };
    (
        recorded_id(options.owner_override(), options.owner(), uid),
        recorded_id(options.group_override(), options.group(), gid),
    )
}
/// A `%stat` value that does not parse.
///
/// Upstream prints this message and exits `RERR_FILEIO` (11). It travels as
/// an [`io::ErrorKind::Other`] error, which every caller grades as 11.
/// upstream: xattrs.c:1300-1305 get_stat_xattr()
#[derive(Debug)]
pub struct CorruptFakeSuperStat {
    /// The file as upstream's `full_fname()` renders it, quotes included.
    name: String,
    value: String,
}
impl std::fmt::Display for CorruptFakeSuperStat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Corrupt {FAKE_SUPER_XATTR} xattr attached to {}: \"{}\"",
            self.name, self.value
        )
    }
}
impl std::error::Error for CorruptFakeSuperStat {}
/// Re-names the file a [`CorruptFakeSuperStat`] reports with `name`, the
/// caller's `full_fname()` rendering of it; any other error passes through.
///
/// upstream: xattrs.c:1302 - the message names `full_fname(fname)`, which a
/// daemon renders module-relative with an ` (in MODULE)` suffix.
#[must_use]
pub fn rename_corrupt_fake_super(error: io::Error, name: String) -> io::Error {
    if !is_corrupt_fake_super(&error) {
        return error;
    }
    match error.into_inner().map(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::downcast::<
            CorruptFakeSuperStat,
        >,
    ) {
        Some(Ok(corrupt)) => io::Error::other(CorruptFakeSuperStat {
            name,
            value: corrupt.value,
        }),
        Some(Err(inner)) => io::Error::other(inner),
        None => io::Error::other("corrupt fake-super record"),
    }
}
/// Reports whether `error` is a [`CorruptFakeSuperStat`].
pub fn is_corrupt_fake_super(error: &io::Error) -> bool {
    error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            CorruptFakeSuperStat,
        >,
    )
}
/// Stores metadata as fake-super xattr on a file.
///
/// This is called when `--fake-super` is enabled and we need to preserve
/// privileged metadata that we cannot apply directly (ownership, devices).
#[cfg(all(unix, feature = "xattr"))]
pub fn store_fake_super(path: &Path, stat: &FakeSuperStat) -> io::Result<()> {
    let value = stat.encode();
    xattr::set(path, FAKE_SUPER_XATTR, value.as_bytes())
}

/// Retrieves fake-super metadata from a file's xattr.
///
/// Returns `None` if the xattr doesn't exist.
///
/// # Errors
///
/// Returns the read error. A value that does not parse is a
/// [`CorruptFakeSuperStat`], which upstream treats as fatal.
#[cfg(all(unix, feature = "xattr"))]
pub fn load_fake_super(path: &Path) -> io::Result<Option<FakeSuperStat>> {
    decode_stat_xattr(xattr::get(path, FAKE_SUPER_XATTR), path)
}
/// [`load_fake_super`] through an open descriptor (`fgetxattr`).
///
/// # Errors
///
/// Returns the read error, or `InvalidData` for a value that does not decode.
#[cfg(all(unix, feature = "xattr"))]
pub fn load_fake_super_fd(file: &std::fs::File) -> io::Result<Option<FakeSuperStat>> {
    use xattr::FileExt;
    // upstream: xattrs.c:1279 - a descriptor read names the file "fd".
    decode_stat_xattr(file.get_xattr(FAKE_SUPER_XATTR), Path::new("fd"))
}
/// [`store_fake_super`] through an open descriptor (`fsetxattr`).
///
/// # Errors
///
/// Returns the write error.
#[cfg(all(unix, feature = "xattr"))]
pub fn store_fake_super_fd(file: &std::fs::File, stat: &FakeSuperStat) -> io::Result<()> {
    use xattr::FileExt;
    file.set_xattr(FAKE_SUPER_XATTR, stat.encode().as_bytes())
}
/// [`remove_fake_super`] through an open descriptor (`fremovexattr`).
///
/// # Errors
///
/// Returns the removal error; an absent `%stat` is not one.
#[cfg(all(unix, feature = "xattr"))]
pub fn remove_fake_super_fd(file: &std::fs::File) -> io::Result<()> {
    use xattr::FileExt;
    tolerate_absent_xattr(file.remove_xattr(FAKE_SUPER_XATTR))
}
#[cfg(all(unix, feature = "xattr"))]
fn decode_stat_xattr(
    read: io::Result<Option<Vec<u8>>>,
    path: &Path,
) -> io::Result<Option<FakeSuperStat>> {
    match read {
        Ok(Some(value)) => {
            let decoded = std::str::from_utf8(&value)
                .ok()
                .and_then(|text| FakeSuperStat::decode(text).ok());
            decoded.map(Some).ok_or_else(|| {
                io::Error::other(CorruptFakeSuperStat {
                    name: format!("\"{}\"", anchored_to_cwd(path).display()),
                    value: String::from_utf8_lossy(&value).into_owned(),
                })
            })
        }
        Ok(None) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Anchors a relative `path` to the working directory, as upstream's
/// `full_fname()` names a file in a diagnostic.
///
/// upstream: util1.c:1662-1669 full_fname()
#[cfg(all(unix, feature = "xattr"))]
fn anchored_to_cwd(path: &Path) -> std::path::PathBuf {
    if path.has_root() {
        return path.to_path_buf();
    }
    std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
}
/// Returns `true` when `err` reports that the target xattr is already absent.
///
/// Removing a non-existent xattr reports `ENODATA` on Linux and `ENOATTR` on
/// BSD/macOS (on Linux the two are the same errno). Either way the attribute is
/// already gone, so the removal is a benign no-op. Mirrors the tolerant handling
/// in `xattr_unix.rs` and upstream, which only removes `%stat` when it exists
/// (upstream: xattrs.c:1391-1392 `if (xst.st_mode && sys_lremovexattr(...))`).
#[cfg(all(unix, feature = "xattr"))]
fn is_absent_xattr(err: &io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let absent = fast_io::errno::ENODATA;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let absent = fast_io::errno::ENOATTR;
    err.raw_os_error() == Some(absent)
}

/// Removes fake-super metadata from a file.
#[cfg(all(unix, feature = "xattr"))]
pub fn remove_fake_super(path: &Path) -> io::Result<()> {
    tolerate_absent_xattr(xattr::remove(path, FAKE_SUPER_XATTR))
}
#[cfg(all(unix, feature = "xattr"))]
fn tolerate_absent_xattr(removal: io::Result<()>) -> io::Result<()> {
    match removal {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if is_absent_xattr(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Returns the fake-super xattr name for an access or default ACL.
#[cfg(all(unix, feature = "xattr"))]
const fn fake_super_acl_xattr(is_access_acl: bool) -> &'static str {
    if is_access_acl {
        FAKE_SUPER_ACCESS_ACL_XATTR
    } else {
        FAKE_SUPER_DEFAULT_ACL_XATTR
    }
}

/// Stores an ACL as a fake-super xattr on a file.
///
/// Called when `--fake-super` is enabled and `--acls` is active: an
/// unprivileged account cannot reliably apply an arbitrary POSIX ACL (in
/// particular named user/group entries) via a real `setfacl`, so the encoded
/// ACL is stashed in `%aacl`/`%dacl` instead, mirroring how ownership is
/// stashed in `%stat`.
///
/// `mode` is the source entry's permission word. An access ACL is condensed
/// into the wire-round-tripped form upstream ends up storing (see
/// [`protocol::acl::RsyncAcl::condense_for_fake_super_store`]) before it is
/// encoded; a default ACL is stored as-is, because upstream's sender strips
/// only the access ACL. Doing this here rather than at the call sites makes
/// this function the single owner of the on-disk `%aacl`/`%dacl` form: the
/// condensing is idempotent, so a caller holding an ACL that already came off
/// the wire gets the same bytes.
///
/// # Upstream Reference
///
/// Mirrors the `am_root < 0` branch of `set_rsync_acl()` in `acls.c` lines
/// 1229-1245, which calls `set_xattr_acl()` (`xattrs.c` lines 1243-1254).
#[cfg(all(unix, feature = "xattr"))]
pub fn store_fake_super_acl(
    path: &Path,
    is_access_acl: bool,
    acl: &protocol::acl::RsyncAcl,
    mode: u32,
) -> io::Result<()> {
    let mut stored = acl.clone();
    if is_access_acl {
        stored.condense_for_fake_super_store(mode);
    }
    xattr::set(
        path,
        fake_super_acl_xattr(is_access_acl),
        &stored.to_fake_super_bytes(),
    )
}

/// Reads the ACL a sender transmits for `path`.
///
/// Under `--fake-super` only the `%aacl`/`%dacl` stash counts: a source
/// without one sends the empty ACL, never its real filesystem ACL. `--fake-super`
/// is never passed to the remote side, so this is the sending process's own
/// setting.
///
/// # Errors
///
/// Returns an error when the stash exists but is corrupt.
///
/// # Upstream Reference
///
/// `get_rsync_acl()` (`acls.c:601-609`): under `am_root < 0` a missing
/// `get_xattr_acl()` returns before the real ACL is read, leaving the
/// `empty_rsync_acl` that `get_acl_fdat()` (`acls.c:768`) started with.
pub fn read_sender_acl(
    path: &Path,
    mode: u32,
    is_default: bool,
    fake_super: bool,
) -> io::Result<protocol::acl::RsyncAcl> {
    if fake_super {
        return Ok(load_fake_super_acl(path, !is_default)?.unwrap_or_default());
    }
    Ok(crate::get_rsync_acl(path, mode, is_default))
}

/// Stores an access ACL in `%aacl` unless the destination already holds an
/// equivalent one.
///
/// A missing `%aacl` reads as the empty ACL, so a source whose ACL is only its
/// permission bits stores nothing, as with upstream.
///
/// # Upstream Reference
///
/// Mirrors the access arm of `set_acl_fdat()` (`acls.c:1390-1401`): the store
/// runs only when `rsync_acl_equal_enough()` finds the destination ACL, as
/// `get_rsync_acl()` loads it under `am_root < 0` (`acls.c:603-633`), unequal.
/// The `NO_ENTRY` slots of a loaded ACL are filled from `mode`, where upstream
/// uses the destination's mode; `equal_enough` compares none of them except
/// `group_obj` under a mask, so the outcome only differs when the mode changed,
/// and then the stored bytes are the same either way.
#[cfg(all(unix, feature = "xattr"))]
pub fn update_fake_super_access_acl(
    path: &Path,
    acl: &protocol::acl::RsyncAcl,
    mode: u32,
) -> io::Result<()> {
    let mut wanted = acl.clone();
    wanted.condense_for_fake_super_store(mode);
    let current = load_fake_super_acl(path, true)?.map_or_else(
        protocol::acl::RsyncAcl::default,
        |mut held| {
            let fill = |slot: &mut u8, bits: u32| {
                if *slot == protocol::acl::NO_ENTRY {
                    *slot = (bits & 7) as u8;
                }
            };
            fill(&mut held.user_obj, mode >> 6);
            fill(&mut held.group_obj, mode >> 3);
            fill(&mut held.other_obj, mode);
            held
        },
    );
    if current.equal_enough(&wanted, mode) {
        return Ok(());
    }
    store_fake_super_acl(path, true, acl, mode)
}

/// Brings a directory's `%dacl` in line with `acl`, writing only on a change.
///
/// An ACL without `user_obj` means "no default ACL" and removes the xattr.
///
/// # Upstream Reference
///
/// Mirrors the default arm of `set_acl_fdat()` (`acls.c:1407-1417`): strict
/// `rsync_acl_equal()` against the loaded `%dacl` (empty when absent), then
/// `set_rsync_acl()`'s delete (`acls.c:1178-1184`) or store branch.
#[cfg(all(unix, feature = "xattr"))]
pub fn update_fake_super_default_acl(
    path: &Path,
    acl: &protocol::acl::RsyncAcl,
    mode: u32,
) -> io::Result<()> {
    let current = load_fake_super_acl(path, false)?.unwrap_or_default();
    if current.equal(acl) {
        return Ok(());
    }
    if acl.has_user_obj() {
        store_fake_super_acl(path, false, acl, mode)
    } else {
        remove_fake_super_default_acl(path)
    }
}

/// Retrieves a fake-super ACL from a file's xattr.
///
/// Returns `None` if the xattr does not exist. Returns an error if the xattr
/// exists but its byte layout is corrupt (mirrors upstream's `get_rsync_acl()`
/// returning an error on a malformed length, `acls.c` lines 607-610).
#[cfg(all(unix, feature = "xattr"))]
pub fn load_fake_super_acl(
    path: &Path,
    is_access_acl: bool,
) -> io::Result<Option<protocol::acl::RsyncAcl>> {
    let name = fake_super_acl_xattr(is_access_acl);
    match xattr::get(path, name) {
        Ok(Some(bytes)) => protocol::acl::RsyncAcl::from_fake_super_bytes(&bytes)
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("corrupt {name} xattr: {} bytes", bytes.len()),
                )
            }),
        Ok(None) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Removes the fake-super default-ACL xattr from a file.
///
/// Called when a directory's default ACL was removed at the source (encoded
/// as `user_obj == NO_ENTRY`, i.e. [`protocol::acl::RsyncAcl::has_user_obj`]
/// is `false`): upstream deletes the `%dacl` xattr in that case rather than
/// storing an empty ACL.
///
/// # Upstream Reference
///
/// Mirrors `del_def_xattr_acl()` in `xattrs.c` lines 1256-1260, called from
/// `set_rsync_acl()`'s default-ACL-removal branch (`acls.c` lines 1165-1224).
#[cfg(all(unix, feature = "xattr"))]
pub fn remove_fake_super_default_acl(path: &Path) -> io::Result<()> {
    match xattr::remove(path, FAKE_SUPER_DEFAULT_ACL_XATTR) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if is_absent_xattr(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Computes the *effective* fake-super stat for a source file.
///
/// Under `--fake-super`, a source placeholder file may already carry a
/// `user.rsync.%stat` xattr recorded by an earlier fake-super receive. When
/// present it holds the real mode/uid/gid/rdev the placeholder stands in for,
/// so it - not the placeholder's own `fs::Metadata` - is the source of truth
/// for what to preserve onto the destination. When absent (a first-time
/// fake-super send of a real file), fall back to [`FakeSuperStat::from_metadata`].
///
/// This mirrors upstream rsync's `x_lstat()`, which layers `get_stat_xattr()`
/// over the raw `lstat()` so the placeholder appears to have the recorded
/// ownership/type on every subsequent read.
/// upstream: xattrs.c:get_stat_xattr() consumed via x_lstat()
#[cfg(all(unix, feature = "xattr"))]
pub fn effective_source_stat(source: &Path, metadata: &Metadata) -> FakeSuperStat {
    match load_fake_super(source) {
        Ok(Some(stat)) => stat,
        _ => FakeSuperStat::from_metadata(metadata),
    }
}

/// Non-xattr fallback: the effective stat is always derived from `fs::Metadata`.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn effective_source_stat(_source: &Path, metadata: &Metadata) -> FakeSuperStat {
    FakeSuperStat::from_metadata(metadata)
}

/// Reads a `--fake-super` entry the way upstream's `x_lstat()` does.
///
/// The `%stat` record's mode (type bits included), device number and
/// ownership replace the inode's own in `stat`, so the quick-check, the
/// itemize columns and the attribute apply compare against what the file
/// stands for rather than its owner-writable placeholder.
///
/// Real devices and specials keep their stat, and an entry without a record
/// reads as it is. A symlink whose xattrs the filesystem refuses (`EPERM`)
/// reads as owned by root, and an unsupported filesystem as unrecorded.
///
/// # Errors
///
/// A record that does not parse is a [`CorruptFakeSuperStat`], which upstream
/// treats as fatal (`RERR_FILEIO`). Any other read error is returned as is.
///
/// upstream: xattrs.c:1438-1443 x_lstat(), xattrs.c:1263-1312 get_stat_xattr()
#[cfg(all(unix, feature = "xattr"))]
pub fn fold_fake_super_stat(
    path: &Path,
    stat: fast_io::EntryMetadata,
) -> io::Result<fast_io::EntryMetadata> {
    let file_type = stat.file_type();
    // upstream: xattrs.c:1269-1270 - `IS_DEVICE() || IS_SPECIAL()` returns -1.
    if file_type.is_block_device()
        || file_type.is_char_device()
        || file_type.is_fifo()
        || file_type.is_socket()
    {
        return Ok(stat);
    }
    match load_fake_super(path) {
        Ok(Some(recorded)) => {
            let (major, minor) = recorded.rdev.unwrap_or((0, 0));
            Ok(stat.with_overlay(
                recorded.mode,
                crate::special::device_word(major, minor),
                recorded.uid,
                recorded.gid,
            ))
        }
        Ok(None) => Ok(stat),
        // upstream: xattrs.c:1287-1288 - ENOTSUP reads as no record.
        Err(error) if error.raw_os_error() == Some(fast_io::errno::ENOTSUP) => Ok(stat),
        // upstream: xattrs.c:1289-1293 - an EPERM symlink reads as root's.
        Err(error) if error.raw_os_error() == Some(fast_io::errno::EPERM) && stat.is_symlink() => {
            let (mode, rdev) = (stat.mode(), stat.rdev());
            Ok(stat.with_overlay(mode, rdev, 0, 0))
        }
        Err(error) => Err(error),
    }
}

/// Without xattr support there is no `%stat` record to fold.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn fold_fake_super_stat(
    _path: &Path,
    stat: fast_io::EntryMetadata,
) -> io::Result<fast_io::EntryMetadata> {
    Ok(stat)
}

/// Checks if the file mode indicates a device file.
#[cfg(unix)]
const fn is_device_file(mode: u32) -> bool {
    const S_IFMT: u32 = 0o170000;
    const S_IFBLK: u32 = 0o060000;
    const S_IFCHR: u32 = 0o020000;

    let file_type = mode & S_IFMT;
    file_type == S_IFBLK || file_type == S_IFCHR
}

/// Extracts the major device number from a combined rdev value.
///
/// # Linux Encoding (GLIBC)
///
/// Linux uses a split encoding where major spans non-contiguous bits:
/// ```text
/// rdev bits:  63..44  43..32  31..20  19..12  11..8   7..0
/// meaning:    unused  major   unused  minor   major   minor
///                     (high)          (high)  (low)   (low)
/// ```
///
/// Formula: `major = bits[11:8] | bits[43:32]`
#[cfg(all(unix, target_os = "linux"))]
const fn major(rdev: u64) -> u32 {
    ((rdev >> 8) & 0xfff) as u32 | (((rdev >> 32) & !0xfff) as u32)
}

/// Extracts the major device number from a combined rdev value.
///
/// # BSD/macOS Encoding
///
/// Uses a simpler layout with major in the high byte:
/// ```text
/// rdev bits:  31..24    23..0
/// meaning:    major     minor
/// ```
#[cfg(all(unix, not(target_os = "linux")))]
fn major(rdev: u64) -> u32 {
    (rdev >> 24) as u32
}

/// Extracts the minor device number from a combined rdev value.
///
/// # Linux Encoding (GLIBC)
///
/// Minor spans non-contiguous bits:
/// ```text
/// rdev bits:  19..12   7..0
/// meaning:    minor    minor
///             (high)   (low)
/// ```
///
/// Formula: `minor = bits[7:0] | bits[19:12]`
#[cfg(all(unix, target_os = "linux"))]
const fn minor(rdev: u64) -> u32 {
    (rdev & 0xff) as u32 | (((rdev >> 12) & !0xff) as u32)
}

/// Extracts the minor device number from a combined rdev value.
///
/// # BSD/macOS Encoding
///
/// Minor occupies the low 24 bits.
#[cfg(all(unix, not(target_os = "linux")))]
fn minor(rdev: u64) -> u32 {
    (rdev & 0xffffff) as u32
}

/// Returns `Unsupported` on platforms without xattr support, since fake-super
/// requires the `user.rsync.%stat` extended attribute.
///
/// upstream: `xattrs.c` - fake-super requires `SUPPORT_XATTRS`.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn store_fake_super(_path: &Path, _stat: &FakeSuperStat) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "fake-super requires xattr support",
    ))
}

/// Always returns `Ok(None)` on platforms without xattr support.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn load_fake_super(_path: &Path) -> io::Result<Option<FakeSuperStat>> {
    Ok(None)
}

/// Always returns `Ok(None)` on Unix builds without xattr support.
#[cfg(all(unix, not(feature = "xattr")))]
pub fn load_fake_super_fd(_file: &std::fs::File) -> io::Result<Option<FakeSuperStat>> {
    Ok(None)
}

/// No-op on platforms without xattr support.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn remove_fake_super(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Returns `Unsupported` on platforms without xattr support.
///
/// Takes `_mode` so the signature matches the xattr arm above: the two are one
/// API with two implementations, and a caller must not have to know which arm
/// it compiled against. The mode is unused here only because this arm stores
/// nothing.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn store_fake_super_acl(
    _path: &Path,
    _is_access_acl: bool,
    _acl: &protocol::acl::RsyncAcl,
    _mode: u32,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "fake-super requires xattr support",
    ))
}

/// Always returns `Ok(None)` on platforms without xattr support.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn load_fake_super_acl(
    _path: &Path,
    _is_access_acl: bool,
) -> io::Result<Option<protocol::acl::RsyncAcl>> {
    Ok(None)
}

/// No-op on platforms without xattr support.
#[cfg(not(all(unix, feature = "xattr")))]
pub fn remove_fake_super_default_acl(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Returns `Unsupported` on platforms without xattr support, like
/// [`store_fake_super_acl`].
#[cfg(not(all(unix, feature = "xattr")))]
pub fn update_fake_super_access_acl(
    path: &Path,
    acl: &protocol::acl::RsyncAcl,
    mode: u32,
) -> io::Result<()> {
    store_fake_super_acl(path, true, acl, mode)
}

/// Returns `Unsupported` on platforms without xattr support, like
/// [`store_fake_super_acl`].
#[cfg(not(all(unix, feature = "xattr")))]
pub fn update_fake_super_default_acl(
    path: &Path,
    acl: &protocol::acl::RsyncAcl,
    mode: u32,
) -> io::Result<()> {
    store_fake_super_acl(path, false, acl, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, feature = "xattr"))]
    mod acl_stash {
        use super::super::{
            FAKE_SUPER_ACCESS_ACL_XATTR, FAKE_SUPER_DEFAULT_ACL_XATTR, read_sender_acl,
            update_fake_super_access_acl, update_fake_super_default_acl,
        };
        use protocol::acl::RsyncAcl;
        use std::fs;
        use std::path::{Path, PathBuf};

        /// A `%aacl` granting `nobody` read: mask r, one named user entry.
        const NAMED: [u8; 24] = [
            0x80, 0, 0, 0, 0x80, 0, 0, 0, 0x04, 0, 0, 0, 0x80, 0, 0, 0, 0xfe, 0xff, 0, 0, 0x04, 0,
            0, 0x80,
        ];

        fn named() -> RsyncAcl {
            RsyncAcl::from_fake_super_bytes(&NAMED).expect("valid stash")
        }

        /// A fresh file, or `None` when the filesystem refuses user xattrs.
        fn file(dir: &Path) -> Option<PathBuf> {
            let path = dir.join("f");
            fs::write(&path, b"x").expect("write");
            xattr::set(&path, "user.probe", b"1").ok()?;
            Some(path)
        }

        fn stash(path: &Path, name: &str) -> Option<Vec<u8>> {
            xattr::get(path, name).expect("getxattr")
        }

        /// upstream: acls.c:1390-1401 - an ACL equal to the empty one the
        /// destination reads without a stash is not stored.
        #[test]
        fn a_mode_only_access_acl_is_not_stashed() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            update_fake_super_access_acl(&path, &RsyncAcl::default(), 0o644).expect("update");
            assert_eq!(stash(&path, FAKE_SUPER_ACCESS_ACL_XATTR), None);
        }

        #[test]
        fn a_named_access_acl_is_stashed() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            update_fake_super_access_acl(&path, &named(), 0o644).expect("update");
            assert_eq!(
                stash(&path, FAKE_SUPER_ACCESS_ACL_XATTR),
                Some(NAMED.to_vec())
            );
        }

        /// A stash the source no longer carries is replaced, not kept.
        #[test]
        fn a_stale_access_stash_is_rewritten() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            xattr::set(&path, FAKE_SUPER_ACCESS_ACL_XATTR, &NAMED).expect("plant");
            update_fake_super_access_acl(&path, &RsyncAcl::default(), 0o644).expect("update");
            let held = stash(&path, FAKE_SUPER_ACCESS_ACL_XATTR).expect("stash kept");
            assert_ne!(held, NAMED.to_vec());
        }

        /// upstream: acls.c:1407-1417 with the delete branch at 1176-1182.
        #[test]
        fn a_default_stash_follows_the_source() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            update_fake_super_default_acl(&path, &RsyncAcl::default(), 0o755).expect("update");
            assert_eq!(stash(&path, FAKE_SUPER_DEFAULT_ACL_XATTR), None);

            let mut with_owner = named();
            with_owner.user_obj = 7;
            update_fake_super_default_acl(&path, &with_owner, 0o755).expect("update");
            assert!(stash(&path, FAKE_SUPER_DEFAULT_ACL_XATTR).is_some());

            update_fake_super_default_acl(&path, &RsyncAcl::default(), 0o755).expect("update");
            assert_eq!(stash(&path, FAKE_SUPER_DEFAULT_ACL_XATTR), None);
        }

        /// upstream: acls.c:1392-1417 - an equal ACL never reaches
        /// set_rsync_acl(), so the stash is not rewritten (its ctime holds).
        #[test]
        fn an_equal_stash_is_left_untouched() {
            use std::os::unix::fs::MetadataExt;

            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            let mut default = named();
            default.user_obj = 7;
            update_fake_super_access_acl(&path, &named(), 0o644).expect("update");
            update_fake_super_default_acl(&path, &default, 0o755).expect("update");
            let ctime = |p: &Path| {
                let meta = fs::metadata(p).expect("stat");
                (meta.ctime(), meta.ctime_nsec())
            };
            let before = ctime(&path);
            std::thread::sleep(std::time::Duration::from_millis(20));
            update_fake_super_access_acl(&path, &named(), 0o644).expect("update");
            update_fake_super_default_acl(&path, &default, 0o755).expect("update");
            assert_eq!(ctime(&path), before, "an equal stash was rewritten");
        }

        /// upstream: acls.c:601-609 - no stash reads as the empty ACL.
        #[test]
        fn a_fake_super_sender_reads_only_the_stash() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file(dir.path()) else { return };
            let empty = read_sender_acl(&path, 0o644, false, true).expect("read");
            assert_eq!(empty, RsyncAcl::default());

            xattr::set(&path, FAKE_SUPER_ACCESS_ACL_XATTR, &NAMED).expect("plant");
            let stashed = read_sender_acl(&path, 0o644, false, true).expect("read");
            assert_eq!(stashed, named());

            xattr::set(&path, FAKE_SUPER_ACCESS_ACL_XATTR, b"bad").expect("plant");
            assert!(read_sender_acl(&path, 0o644, false, true).is_err());
        }
    }

    #[cfg(all(unix, feature = "xattr"))]
    mod fold {
        use super::super::{FAKE_SUPER_XATTR, fold_fake_super_stat, is_corrupt_fake_super};
        use std::fs;
        use std::path::Path;

        fn stat(path: &Path) -> fast_io::EntryMetadata {
            fast_io::EntryMetadata::from(fs::symlink_metadata(path).expect("lstat"))
        }

        /// Plants `value` as the `%stat` of a fresh file, or returns `None`
        /// when the filesystem refuses user xattrs.
        fn file_with_stat(dir: &Path, value: &[u8]) -> Option<std::path::PathBuf> {
            let path = dir.join("f");
            fs::write(&path, b"x").expect("write");
            xattr::set(&path, FAKE_SUPER_XATTR, value).ok()?;
            Some(path)
        }

        /// upstream: xattrs.c:1306-1309 - the record's mode and ids replace
        /// the inode's in the stat the generator compares.
        #[test]
        fn a_record_supplies_the_mode_and_ids() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file_with_stat(dir.path(), b"104755 0,0 4242:4343") else {
                eprintln!("skipping: the filesystem rejects user xattrs");
                return;
            };
            let real = stat(&path);
            let folded = fold_fake_super_stat(&path, real.clone()).expect("fold");
            assert_eq!(folded.mode(), (real.mode() & 0o170_000) | 0o4755);
            assert_eq!((folded.uid(), folded.gid()), (4242, 4343));
            assert_eq!(folded.real().mode(), real.mode());
        }

        /// An entry without a record reads as it is.
        #[test]
        fn no_record_leaves_the_stat_alone() {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("plain");
            fs::write(&path, b"x").expect("write");
            let real = stat(&path);
            let folded = fold_fake_super_stat(&path, real.clone()).expect("fold");
            assert_eq!(folded.mode(), real.mode());
            assert!(matches!(folded, fast_io::EntryMetadata::Std(_)));
        }

        /// upstream: xattrs.c:1300-1305 - a record that does not parse is
        /// fatal, and full_fname() names the file from the working directory.
        #[test]
        fn a_corrupt_record_names_the_file_from_the_working_directory() {
            let dir = tempfile::tempdir().expect("tempdir");
            let Some(path) = file_with_stat(dir.path(), b"garbage") else {
                eprintln!("skipping: the filesystem rejects user xattrs");
                return;
            };
            let error = fold_fake_super_stat(&path, stat(&path)).expect_err("corrupt");
            assert!(is_corrupt_fake_super(&error));
            assert_eq!(
                error.to_string(),
                format!(
                    "Corrupt {FAKE_SUPER_XATTR} xattr attached to \"{}\": \"garbage\"",
                    path.display()
                )
            );
            let relative = super::super::anchored_to_cwd(Path::new("dst/f"));
            assert_eq!(
                relative,
                std::env::current_dir().expect("cwd").join("dst/f"),
                "a relative name is anchored to the working directory"
            );
        }
    }

    #[test]
    fn fake_super_xattr_name_matches_platform_namespace() {
        // Linux xattrs need the `user.` prefix; other platforms use a flat
        // namespace and store the attribute under bare `rsync.`.
        // upstream: xattrs.c:69-75 RSYNC_PREFIX.
        #[cfg(target_os = "linux")]
        assert_eq!(FAKE_SUPER_XATTR, "user.rsync.%stat");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(FAKE_SUPER_XATTR, "rsync.%stat");
    }

    #[test]
    fn test_encode_regular_file() {
        let stat = FakeSuperStat {
            mode: 0o100644,
            uid: 1000,
            gid: 1000,
            rdev: None,
        };
        // Upstream format: mode rdev uid:gid
        assert_eq!(stat.encode(), "100644 0,0 1000:1000");
    }

    #[test]
    fn test_encode_directory() {
        let stat = FakeSuperStat {
            mode: 0o40755,
            uid: 0,
            gid: 0,
            rdev: None,
        };
        assert_eq!(stat.encode(), "40755 0,0 0:0");
    }

    #[test]
    fn test_encode_block_device() {
        let stat = FakeSuperStat {
            mode: 0o60660,
            uid: 0,
            gid: 6,
            rdev: Some((8, 0)),
        };
        // Upstream format: mode rdev uid:gid
        assert_eq!(stat.encode(), "60660 8,0 0:6");
    }

    #[test]
    fn test_encode_char_device() {
        let stat = FakeSuperStat {
            mode: 0o20666,
            uid: 0,
            gid: 0,
            rdev: Some((1, 3)),
        };
        assert_eq!(stat.encode(), "20666 1,3 0:0");
    }

    #[test]
    fn test_encode_symlink() {
        let stat = FakeSuperStat {
            mode: 0o120777,
            uid: 1000,
            gid: 1000,
            rdev: None,
        };
        assert_eq!(stat.encode(), "120777 0,0 1000:1000");
    }

    #[test]
    fn test_decode_regular_file() {
        let stat = FakeSuperStat::decode("100644 0,0 1000:1000").unwrap();
        assert_eq!(stat.mode, 0o100644);
        assert_eq!(stat.uid, 1000);
        assert_eq!(stat.gid, 1000);
        assert_eq!(stat.rdev, None);
    }

    #[test]
    fn test_decode_block_device() {
        let stat = FakeSuperStat::decode("60660 8,0 0:6").unwrap();
        assert_eq!(stat.mode, 0o60660);
        assert_eq!(stat.uid, 0);
        assert_eq!(stat.gid, 6);
        assert_eq!(stat.rdev, Some((8, 0)));
    }

    #[test]
    fn test_decode_roundtrip() {
        let original = FakeSuperStat {
            mode: 0o100755,
            uid: 500,
            gid: 500,
            rdev: None,
        };

        let encoded = original.encode();
        let decoded = FakeSuperStat::decode(&encoded).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_decode_roundtrip_with_rdev() {
        let original = FakeSuperStat {
            mode: 0o60660,
            uid: 0,
            gid: 6,
            rdev: Some((8, 1)),
        };

        let encoded = original.encode();
        let decoded = FakeSuperStat::decode(&encoded).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_decode_invalid_format() {
        assert!(FakeSuperStat::decode("").is_err());
        assert!(FakeSuperStat::decode("100644").is_err());
        assert!(FakeSuperStat::decode("100644 0,0").is_err()); // Missing uid:gid
        assert!(FakeSuperStat::decode("invalid 0,0 1000:1000").is_err());
        assert!(FakeSuperStat::decode("100644 invalid 1000:1000").is_err());
        assert!(FakeSuperStat::decode("100644 0,0 invalid").is_err());
        assert!(FakeSuperStat::decode("100644 0,0 1000,1000").is_err()); // Wrong separator for uid/gid
    }

    #[cfg(unix)]
    #[test]
    fn test_is_device_file() {
        assert!(!is_device_file(0o100644)); // Regular file
        assert!(!is_device_file(0o40755)); // Directory
        assert!(!is_device_file(0o120777)); // Symlink
        assert!(is_device_file(0o60660)); // Block device
        assert!(is_device_file(0o20666)); // Char device
    }

    // Verifies the local-copy fake-super source read: a placeholder that
    // already carries a `user.rsync.%stat` xattr must forward the RECORDED
    // uid/gid/mode/rdev, not the placeholder's own on-disk stat. This is the
    // exact round-trip a `--fake-super` local copy of a previously-received
    // placeholder must preserve. upstream: xattrs.c:get_stat_xattr().
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn effective_source_stat_prefers_recorded_xattr() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("placeholder");
        std::fs::write(&path, b"placeholder body").expect("write");

        let recorded = FakeSuperStat {
            mode: 0o60644,
            uid: 5000,
            gid: 5002,
            rdev: Some((42, 69)),
        };
        // Skip when the FS can't hold user xattrs (e.g. tmpfs without support).
        if store_fake_super(&path, &recorded).is_err() {
            return;
        }

        let meta = std::fs::metadata(&path).expect("metadata");
        let effective = effective_source_stat(&path, &meta);
        assert_eq!(
            effective, recorded,
            "recorded %stat must win over the placeholder's real stat"
        );
    }

    // Without a recorded xattr, the effective stat falls back to the file's
    // real `fs::Metadata` (first-time fake-super send of a real file).
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn effective_source_stat_falls_back_to_metadata() {
        use std::os::unix::fs::MetadataExt;

        let temp = test_support::create_tempdir();
        let path = temp.path().join("real");
        std::fs::write(&path, b"real body").expect("write");

        let meta = std::fs::metadata(&path).expect("metadata");
        let effective = effective_source_stat(&path, &meta);
        assert_eq!(effective, FakeSuperStat::from_metadata(&meta));
        assert_eq!(effective.uid, meta.uid());
        assert_eq!(effective.gid, meta.gid());
    }

    /// Removing fake-super metadata from a file that never had a `%stat` xattr
    /// must succeed. The removexattr syscall reports `ENODATA` (Linux) or
    /// `ENOATTR` (BSD/macOS), which must be treated as a benign no-op rather
    /// than a hard error (upstream: xattrs.c:1391-1392 only removes when present).
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn remove_fake_super_absent_xattr_is_ok() {
        let temp = test_support::create_tempdir();

        // Confirm the FS supports user xattrs at all; skip on tmpfs without it,
        // where every xattr op returns ENOTSUP rather than the ENODATA we test.
        let probe = temp.path().join("probe");
        std::fs::write(&probe, b"probe").expect("write");
        let stat = FakeSuperStat {
            mode: 0o100644,
            uid: 0,
            gid: 0,
            rdev: None,
        };
        if store_fake_super(&probe, &stat).is_err() {
            return;
        }

        // A fresh file that never carried user.rsync.%stat: removal reports
        // ENODATA/ENOATTR internally and must surface as Ok, not an error.
        let path = temp.path().join("no-stat");
        std::fs::write(&path, b"body").expect("write");
        remove_fake_super(&path).expect("remove of absent fake-super xattr must be Ok");
    }

    // Verifies the `%aacl`/`%dacl` xattr names follow the same platform-prefix
    // rule as `%stat` (upstream: xattrs.c:69-83 RSYNC_PREFIX + XACC_ACL_ATTR /
    // XDEF_ACL_ATTR).
    #[test]
    fn fake_super_acl_xattr_names_match_platform_namespace() {
        #[cfg(target_os = "linux")]
        {
            assert_eq!(FAKE_SUPER_ACCESS_ACL_XATTR, "user.rsync.%aacl");
            assert_eq!(FAKE_SUPER_DEFAULT_ACL_XATTR, "user.rsync.%dacl");
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(FAKE_SUPER_ACCESS_ACL_XATTR, "rsync.%aacl");
            assert_eq!(FAKE_SUPER_DEFAULT_ACL_XATTR, "rsync.%dacl");
        }
    }

    // A stored access ACL loses exactly the slots upstream's wire round trip
    // loses (user_obj/other_obj, and group_obj when it equals the mode's group
    // bits) and keeps everything else, including named user/group entries -
    // the round trip a `--fake-super --acls` receive-then-resend depends on.
    // The identity a reader needs is not byte equality with the source ACL: it
    // is that every slot left as NO_ENTRY is recoverable from the mode.
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn store_and_load_fake_super_acl_roundtrips() {
        use protocol::acl::{IdAccess, RsyncAcl};

        let temp = test_support::create_tempdir();
        let path = temp.path().join("acl-file");
        std::fs::write(&path, b"body").expect("write");

        let mut acl = RsyncAcl::new();
        acl.user_obj = 0x07;
        acl.group_obj = 0x05;
        acl.mask_obj = 0x07;
        acl.other_obj = 0x04;
        acl.names.push(IdAccess::user(1000, 0x07));

        // Skip when the FS can't hold user xattrs (e.g. tmpfs without support).
        // 0o774: group bits equal the mask, the shape a real `setfacl` leaves.
        if store_fake_super_acl(&path, true, &acl, 0o774).is_err() {
            return;
        }

        let loaded = load_fake_super_acl(&path, true)
            .expect("load must succeed")
            .expect("xattr must be present");
        let mut expected = acl.clone();
        expected.condense_for_fake_super_store(0o774);
        assert_eq!(loaded, expected);
        assert_eq!(loaded.user_obj, protocol::acl::NO_ENTRY);
        assert_eq!(loaded.other_obj, protocol::acl::NO_ENTRY);
        // group_obj (5) differs from the mode's group bits (7), so it survives;
        // the mask survives because the receiver restores it from those bits.
        assert_eq!(loaded.group_obj, 0x05);
        assert_eq!(loaded.mask_obj, 0x07);
        assert_eq!(loaded.names.len(), 1);

        // The default-ACL xattr is a separate attribute; it must not exist yet.
        assert!(
            load_fake_super_acl(&path, false)
                .expect("load must succeed")
                .is_none()
        );
    }

    // Wiring pin for the byte-level oracle in `protocol::acl::tests`: the bytes
    // that actually reach the xattr must be the condensed form for `%aacl` and
    // the verbatim form for `%dacl`. The oracle test proves the transform is the
    // one upstream 3.5.0 produces; this proves the storage site applies it (and
    // applies it to the access ACL only).
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn stored_blobs_condense_the_access_acl_and_not_the_default() {
        use protocol::acl::{IdAccess, RsyncAcl};

        const NOBODY: u32 = 65534;

        let temp = test_support::create_tempdir();
        let path = temp.path().join("acl-target");
        std::fs::write(&path, b"body").expect("write");

        // `chmod 0644 f; setfacl -m u:nobody:rwx f` leaves mode 0o674.
        let mut acl = RsyncAcl::new();
        acl.user_obj = 0o6;
        acl.group_obj = 0o4;
        acl.mask_obj = 0o7;
        acl.other_obj = 0o4;
        acl.names.push(IdAccess::user(NOBODY, 0o7));

        // Skip when the FS can't hold user xattrs.
        if store_fake_super_acl(&path, true, &acl, 0o674).is_err() {
            return;
        }
        store_fake_super_acl(&path, false, &acl, 0o674).expect("store default ACL");

        let read_u32s = |name: &str| -> Vec<u32> {
            xattr::get(&path, name)
                .expect("getxattr")
                .expect("xattr present")
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect()
        };

        // Measured from `rsync-3.5.1/rsync -rA -M--fake-super src/ dst/`.
        assert_eq!(
            read_u32s(FAKE_SUPER_ACCESS_ACL_XATTR),
            vec![128, 4, 7, 128, NOBODY, 0x8000_0007]
        );
        assert_eq!(
            read_u32s(FAKE_SUPER_DEFAULT_ACL_XATTR),
            vec![6, 4, 7, 4, NOBODY, 0x8000_0007]
        );
    }

    // `remove_fake_super_default_acl` on a file that never had a `%dacl` xattr
    // must succeed, mirroring `remove_fake_super_absent_xattr_is_ok` above.
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn remove_fake_super_default_acl_absent_is_ok() {
        use protocol::acl::RsyncAcl;

        let temp = test_support::create_tempdir();

        // Confirm the FS supports user xattrs at all; skip otherwise.
        let probe = temp.path().join("probe");
        std::fs::write(&probe, b"probe").expect("write");
        if store_fake_super_acl(&probe, true, &RsyncAcl::new(), 0o644).is_err() {
            return;
        }

        let path = temp.path().join("no-dacl");
        std::fs::write(&path, b"body").expect("write");
        remove_fake_super_default_acl(&path)
            .expect("remove of absent fake-super default ACL xattr must be Ok");
    }

    // A corrupt xattr value (bad length) must surface as an error, not a
    // silent `None`, mirroring upstream's `get_rsync_acl()` error path
    // (acls.c:608-613).
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn load_fake_super_acl_rejects_corrupt_value() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("corrupt-acl");
        std::fs::write(&path, b"body").expect("write");

        // 5 bytes: shorter than the 16-byte base header.
        if xattr::set(&path, FAKE_SUPER_ACCESS_ACL_XATTR, &[0u8; 5]).is_err() {
            return;
        }

        let err = load_fake_super_acl(&path, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(not(all(unix, feature = "xattr")))]
    mod stub_tests {
        use super::*;
        use std::path::Path;

        #[test]
        fn store_fake_super_stub_returns_unsupported() {
            let path = Path::new("/nonexistent/file");
            let stat = FakeSuperStat {
                mode: 0o100644,
                uid: 1000,
                gid: 1000,
                rdev: None,
            };
            let err = store_fake_super(path, &stat).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            assert!(err.to_string().contains("xattr"));
        }

        #[test]
        fn load_fake_super_stub_returns_none() {
            let path = Path::new("/nonexistent/file");
            let result = load_fake_super(path).unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn remove_fake_super_stub_returns_ok() {
            let path = Path::new("/nonexistent/file");
            let result = remove_fake_super(path);
            assert!(result.is_ok());
        }

        #[test]
        fn store_fake_super_acl_stub_returns_unsupported() {
            let path = Path::new("/nonexistent/file");
            let acl = protocol::acl::RsyncAcl::new();
            let err = store_fake_super_acl(path, true, &acl, 0o644).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        }

        #[test]
        fn load_fake_super_acl_stub_returns_none() {
            let path = Path::new("/nonexistent/file");
            let result = load_fake_super_acl(path, true).unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn remove_fake_super_default_acl_stub_returns_ok() {
            let path = Path::new("/nonexistent/file");
            let result = remove_fake_super_default_acl(path);
            assert!(result.is_ok());
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn from_metadata_non_unix_returns_defaults() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("test.txt");
        std::fs::write(&path, b"content").expect("write");
        let metadata = std::fs::metadata(&path).expect("metadata");
        let stat = FakeSuperStat::from_metadata(&metadata);
        assert_eq!(stat.mode, 0o100644);
        assert_eq!(stat.uid, 0);
        assert_eq!(stat.gid, 0);
        assert_eq!(stat.rdev, None);
    }
    #[cfg(all(unix, feature = "xattr"))]
    #[test]
    fn an_unparsable_stat_is_a_fatal_corrupt_error_with_upstreams_message() {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("bad");
        std::fs::write(&path, b"").expect("write file");
        if xattr::set(&path, FAKE_SUPER_XATTR, b"garbage").is_err() {
            return;
        }
        let error = load_fake_super(&path).expect_err("garbage must not decode");
        assert!(is_corrupt_fake_super(&error));
        assert_eq!(
            error.kind(),
            io::ErrorKind::Other,
            "graded RERR_FILEIO, not 12"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "Corrupt {FAKE_SUPER_XATTR} xattr attached to \"{}\": \"garbage\"",
                path.display()
            )
        );
    }
}
