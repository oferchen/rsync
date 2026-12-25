//! Quick-check logic for determining whether files need transfer.
//!
//! Implements upstream rsync's `quick_check_ok()` algorithm comparing
//! destination stat against source file list entries, plus reference
//! directory handling and file checksum comparison.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use protocol::flist::FileEntry;

use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};
use crate::delta_apply::ChecksumVerifier;

use crate::disk_commit::LiveAclCache;
use metadata::{
    AclIdMapper, MetadataOptions, ModifyWindow, apply_metadata_with_cached_stat, metadata_unchanged,
};

use super::altdest_copy::{AltDestTarget, XferErrors, copy_reference, duplicate, link_reference};
use super::apply_acls_from_receiver_cache;

/// Returns true if this file entry is a hardlink follower that should be
/// created as a hard link rather than transferred via delta.
///
/// A follower has XMIT_HLINKED set but NOT XMIT_HLINK_FIRST. Leaders have
/// both flags set. Entries without hardlink flags return false.
///
/// # Upstream Reference
///
/// - `generator.c:1943` - `F_HLINK_NOT_FIRST(file)` check
/// - `hlink.c:300` - `hard_link_check()` called for non-first entries
pub(super) fn is_hardlink_follower(entry: &FileEntry) -> bool {
    entry.hlinked() && !entry.hlink_first()
}

/// Pure-function quick-check: compares destination stat against source entry.
///
/// Returns `true` when the destination file matches the source entry (skip transfer).
///
/// Follows upstream `generator.c:667 quick_check_ok()` evaluation order:
/// 1. Size mismatch - always needs transfer
/// 2. `always_checksum` - compute file checksum and compare (ignores mtime)
/// 3. `size_only` - size matched, skip transfer
/// 4. `ignore_times` (`-I`) - force transfer regardless of mtime
/// 5. mtime comparison, tolerating `--modify-window` seconds of drift
///
/// Note: `-t`/`--times` affects only whether mtime is *applied* to the
/// destination, never whether this quick-check compares it (upstream
/// `generator.c:648` gates solely on `ignore_times`).
pub(super) fn quick_check_matches(
    entry: &FileEntry,
    dest_path: &Path,
    dest_meta: &fast_io::EntryMetadata,
    ignore_times: bool,
    size_only: bool,
    always_checksum: Option<protocol::ChecksumAlgorithm>,
    modify_window: ModifyWindow,
) -> bool {
    // upstream: generator.c:671 - size check first
    if dest_meta.len() != entry.size() {
        return false;
    }
    // upstream: generator.c:676-680 - always_checksum compares file checksums
    // instead of relying on mtime. Takes priority over size_only and ignore_times.
    if let Some(algorithm) = always_checksum {
        return match entry.checksum() {
            Some(expected) => {
                file_checksum_matches(dest_path, dest_meta.len(), algorithm, expected)
            }
            None => false,
        };
    }
    // upstream: generator.c:682-683 - `if (size_only) return 1;` after size match
    if size_only {
        return true;
    }
    // upstream: generator.c:685-686 - `if (ignore_times) return 0;` forces transfer
    if ignore_times {
        return false;
    }
    // upstream: generator.c:688 - `mtime_differs()` -> `same_time()` applies the
    // `--modify-window` tolerance. A negative window compares nanoseconds too
    // (util1.c:1748), so pass the sub-second component from both sides.
    #[cfg(unix)]
    {
        modify_window.same_time(
            dest_meta.mtime(),
            dest_meta.mtime_nsec() as u32,
            entry.mtime(),
            entry.mtime_nsec(),
        )
    }
    #[cfg(not(unix))]
    {
        dest_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|d| {
                modify_window.same_time(
                    d.as_secs() as i64,
                    d.subsec_nanos(),
                    entry.mtime(),
                    entry.mtime_nsec(),
                )
            })
    }
}

/// Returns `true` when the destination file's mtime counts as newer than the
/// source's, tolerating `--modify-window` seconds of whole-second drift.
///
/// Used by `--update` (`-u`) to skip files where the destination is already
/// newer. With `modify_window == 0` (the default) this is a strict
/// `dest_mtime > source_mtime`; with `modify_window > 0` a destination up to
/// `modify_window - 1` seconds *older* than the source still counts as newer
/// and is skipped, matching FAT/NTFS second-granularity tolerance.
///
/// upstream: generator.c:recv_generator - `file->modtime - sx.st.st_mtime <
/// modify_window`. Both operands are whole-second `time_t` values, so a purely
/// sub-second difference never makes the destination newer.
pub(super) fn dest_mtime_newer(
    dest_meta: &fast_io::EntryMetadata,
    source_entry: &FileEntry,
    modify_window: ModifyWindow,
) -> bool {
    let window_secs = modify_window.as_secs();
    #[cfg(unix)]
    {
        // upstream: generator.c:recv_generator - file->modtime - st_mtime < window
        source_entry.mtime() - dest_meta.mtime() < window_secs
    }
    #[cfg(not(unix))]
    {
        dest_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|d| source_entry.mtime() - (d.as_secs() as i64) < window_secs)
    }
}

/// Collapses a file type into upstream rsync's `get_file_type()` category.
///
/// Upstream classifies modes into `FT_REG`, `FT_DIR`, `FT_SYMLINK`,
/// `FT_SPECIAL` (fifo/socket) and `FT_DEVICE` (block/char). The `--update`
/// same-type guard compares these collapsed categories, so block vs char
/// devices both count as `FT_DEVICE` and fifo vs socket both count as
/// `FT_SPECIAL`.
///
/// upstream: generator.c:651 - `get_file_type()`.
fn file_type_category(mode: u32) -> Option<u8> {
    use protocol::flist::FileType;
    FileType::from_mode(mode).map(|ft| match ft {
        FileType::Regular => 1,                            // FT_REG
        FileType::Directory => 2,                          // FT_DIR
        FileType::Symlink => 3,                            // FT_SYMLINK
        FileType::Fifo | FileType::Socket => 4,            // FT_SPECIAL
        FileType::BlockDevice | FileType::CharDevice => 5, // FT_DEVICE
    })
}

/// Returns `true` when the destination's actual file type matches the source
/// entry's type, per upstream's collapsed `get_file_type()` categories.
///
/// The destination is inspected with `symlink_metadata` (lstat), mirroring
/// upstream's `link_stat`, so a destination symlink is classified as a symlink
/// rather than as its target. Used by the `--update` skip so a newer
/// destination only suppresses the transfer when it is the same type as the
/// source; a type mismatch (e.g. dest symlink vs source regular file) always
/// transfers.
///
/// upstream: generator.c:2176-2177 - `update_only > 0 && statret == 0
/// && stype == ftype && file->modtime - sx.st.st_mtime < modify_window`.
pub(super) fn dest_type_matches_source(dest_path: &Path, source_entry: &FileEntry) -> bool {
    let Some(source_category) = file_type_category(source_entry.mode()) else {
        return false;
    };
    match fs::symlink_metadata(dest_path) {
        Ok(dest_meta) => {
            let dest_mode = mode_from_metadata(&dest_meta);
            file_type_category(dest_mode) == Some(source_category)
        }
        // No lstat result means the dest vanished; upstream treats a failed
        // stat as statret != 0, which never enters the same-type skip.
        Err(_) => false,
    }
}

/// Extracts the raw `st_mode` bits from filesystem metadata.
///
/// On unix the mode is read directly. On other platforms only the coarse file
/// type (regular / dir / symlink) is available, so it is reconstructed into the
/// matching `S_IFMT` bits.
fn mode_from_metadata(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode()
    }
    #[cfg(not(unix))]
    {
        let ft = meta.file_type();
        if ft.is_symlink() {
            0o120000 // S_IFLNK
        } else if ft.is_dir() {
            0o040000 // S_IFDIR
        } else {
            0o100000 // S_IFREG
        }
    }
}

/// The strength of an alternate-basis match, mirroring upstream's `match_level`.
///
/// Upstream `try_dests_reg` (generator.c:1110) tracks a `match_level` while
/// scanning `basis_dir[]`. Level 0 (nothing found) is the absence of a match:
///
/// - [`MatchLevel::Basis`] = upstream match_level 1: a regular file that fails
///   `quick_check_ok`, usable only as a delta basis.
/// - [`MatchLevel::Content`] = upstream match_level 2: the basis passes
///   `quick_check_ok` (size + mtime, or checksum) but at least one preserved
///   attribute differs.
/// - [`MatchLevel::Exact`] = upstream match_level 3: the basis passes
///   `quick_check_ok` *and* `unchanged_attrs()` - every preserved attribute
///   matches.
///
/// `Exact > Content > Basis` so the scan can keep the strongest match.
///
/// # Upstream Reference
///
/// - `generator.c:1082-1102` - the `match_level` state machine and `best_match`
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchLevel {
    /// upstream match_level 1: a regular file that fails the quick check.
    Basis,
    /// upstream match_level 2: quick-check passes, preserved attrs differ.
    Content,
    /// upstream match_level 3: quick-check passes and `unchanged_attrs()`.
    Exact,
}

/// The best alternate-basis match found across all `basis_dir[]` entries.
struct ReferenceMatch<'a> {
    /// The reference directory whose basis file was selected (`best_match`).
    ref_dir: &'a ReferenceDirectory,
    /// Resolved path of the basis file inside [`ReferenceMatch::ref_dir`].
    ref_path: PathBuf,
    /// The match strength, driving the local action (skip / hard-link / copy).
    level: MatchLevel,
}

/// The receiver-side facts upstream's `basis_link_stat()` branches on,
/// evaluated once per transfer.
///
/// Upstream picks between four arms using `am_daemon`, `am_chrooted`, whether
/// the basis path is absolute, and the symlink opt-out. The first two are
/// session facts and are answered here; the third is per-path and is answered
/// by [`BasisTrust::arm_for`]; the fourth is answered inside the walk itself,
/// exactly where upstream answers it (`syscall.c:434-436`, at the top of
/// `ona_open()`), so it is deliberately not restated at this predicate.
///
/// Spelled as a three-state type rather than a `bool` because the middle state
/// is neither of the other two: a non-chrooted daemon neither walks by
/// ownership alone nor stats by plain path.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/generator.c:999-1102` `basis_link_stat()` - the arm selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BasisTrust {
    /// Not a daemon: a local, SSH-server, or `rsync://`-CLIENT receiver.
    ///
    /// upstream: `generator.c:1016` - the `!am_daemon && am_root >= 0 &&
    /// !symlink_optout_allowed()` arm.
    LocalReceiver,
    /// A daemon serving a module WITHOUT a per-module `chroot()`.
    ///
    /// upstream: `generator.c:1041` - `am_daemon && !am_chrooted && path[0] ==
    /// '/' && !symlink_optout_allowed()`.
    NonChrootedDaemon,
    /// A daemon serving a module inside a per-module `chroot()`.
    ///
    /// upstream: `generator.c:1083` selects `secure_relative_dirfd()` for a
    /// RELATIVE basis here, and `generator.c:1064` the plain `link_stat()` for
    /// an absolute one. oc models only the latter; see [`BasisArm::PlainStat`].
    ChrootedDaemon,
}

/// Which of upstream's `basis_link_stat()` arms resolves ONE basis path.
///
/// Separate from [`BasisTrust`] because upstream's arm choice is not a pure
/// session property: arm 2 additionally requires `path[0] == '/'`.
///
/// Unix-only, matching its sole consumer. Two of the three arms name the
/// ownership walk, which is a dirfd construction with no Windows analogue, so
/// the `cfg(not(unix))` `basis_stat` below takes the plain stat for every
/// `BasisTrust` and never asks which arm applies. Selecting an arm is
/// therefore not a question that can be posed off Unix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(unix)]
pub(super) enum BasisArm {
    /// Resolve the parent through the ownership walk (arm 1).
    OwnerWalk,
    /// Resolve the parent through the ownership walk AND judge the resolved
    /// leaf against the module root (arm 2, `operator_path_resolve = 1`).
    ModuleConfinedWalk,
    /// Stat the basis by path (arm 4, the trailing plain `link_stat()`).
    ///
    /// oc reaches this for a chrooted daemon on BOTH an absolute and a relative
    /// basis. Upstream's arm 3 (`generator.c:1083` - a chrooted daemon with an
    /// inner `/./` module boundary resolving a RELATIVE basis through
    /// `secure_relative_open()`) has no oc counterpart yet; that gap is a
    /// separate, named one and is not what this type papers over.
    PlainStat,
}

impl BasisTrust {
    /// Records the two session facts upstream branches on.
    ///
    /// `am_daemon` must be "this process serves a daemon module", NOT
    /// `ConnectionConfig::is_daemon_connection` - the latter is set on BOTH
    /// ends of an `rsync://` transfer while upstream's `am_daemon` is true only
    /// in the serving process, so reading it would apply a daemon's confinement
    /// to a CLIENT's own local destination. [`BasisTrust::for_connection`]
    /// supplies `ConnectionConfig::served_module_root().is_some()`, oc's
    /// designated spelling of `am_daemon`.
    ///
    /// `am_chrooted` is read from the process-wide session state rather than
    /// from the connection, because a `chroot()` changes the process's root
    /// directory and so is a property of the process - unlike a module's
    /// `insecure links` directive, which is per-connection policy.
    ///
    /// upstream: `generator.c:1016` / `:1004` / `:1046` - the three guarded arms.
    #[must_use]
    pub(super) const fn for_receiver(am_daemon: bool, am_chrooted: bool) -> Self {
        if !am_daemon {
            Self::LocalReceiver
        } else if am_chrooted {
            Self::ChrootedDaemon
        } else {
            Self::NonChrootedDaemon
        }
    }

    /// Reads both facts off one connection, so the call site states no policy.
    ///
    /// Sole owner of the mapping from oc's connection state onto upstream's two
    /// globals; see [`BasisTrust::for_receiver`] for why each fact is read from
    /// where it is.
    #[must_use]
    pub(super) fn for_connection(connection: &crate::config::ConnectionConfig) -> Self {
        Self::for_receiver(
            connection.served_module_root().is_some(),
            fast_io::confinement::session_is_chrooted(),
        )
    }

    /// Applies upstream's per-path `path[0] == '/'` term and yields the arm.
    ///
    /// Only an ABSOLUTE basis is module-confined. A RELATIVE basis
    /// (`--link-dest=../01`) is a dest-relative sibling whose `../` upstream's
    /// `sanitize_path` has already clamped to the module root, and it must keep
    /// the plain stat below (#915/#930) - confining it re-opens the
    /// `link-dest-relative-basis` regression, whose manifest row passes on both
    /// pipe legs.
    ///
    /// upstream: `generator.c:1034-1038` - the comment that spells out exactly
    /// this split, and the `path[0] == '/'` term at `generator.c:1004`.
    #[must_use]
    #[cfg(unix)]
    pub(super) fn arm_for(self, path: &Path) -> BasisArm {
        match self {
            Self::LocalReceiver => BasisArm::OwnerWalk,
            Self::NonChrootedDaemon if path.is_absolute() => BasisArm::ModuleConfinedWalk,
            Self::NonChrootedDaemon | Self::ChrootedDaemon => BasisArm::PlainStat,
        }
    }
}

// Every case asserts an `arm_for` answer, so the module follows that method's
// gate rather than carrying a second, weaker copy for Windows.
#[cfg(unix)]
#[cfg(test)]
mod basis_trust_tests {
    use std::path::{Path, PathBuf};

    use fast_io::confinement::{
        LocalInsecureLinks, ModuleInsecureLinks, ModuleState, install_daemon_session,
        install_local_session,
    };

    use super::{BasisArm, BasisTrust};
    use crate::config::ConnectionConfig;

    /// A non-daemon receiver takes upstream's arm 1, whatever the basis looks
    /// like. This covers the `rsync://` CLIENT too: `am_daemon` is false there,
    /// even though the transfer is a daemon connection.
    ///
    /// upstream: `rsync-3.5.2/generator.c:1016` - `!am_daemon` selects the
    /// ownership walk.
    #[test]
    fn a_non_daemon_receiver_walks_the_basis_parent() {
        let trust = BasisTrust::for_receiver(false, false);
        assert_eq!(trust, BasisTrust::LocalReceiver);
        assert_eq!(trust.arm_for(Path::new("/backup/01")), BasisArm::OwnerWalk);
        assert_eq!(trust.arm_for(Path::new("../01")), BasisArm::OwnerWalk);
    }

    /// A non-chrooted daemon with an ABSOLUTE basis takes upstream's arm 2: the
    /// ownership walk WITH module-root confinement. This is the arm that closes
    /// the `--compare-dest=/evil` read oracle, where `evil` is an in-module
    /// symlink pointing out of the module and so is trusted-OWNED - the
    /// ownership rule alone cannot refuse it.
    ///
    /// upstream: `rsync-3.5.2/generator.c:1041-1055`.
    #[test]
    fn a_non_chrooted_daemon_confines_an_absolute_basis_to_the_module() {
        let trust = BasisTrust::for_receiver(true, false);
        assert_eq!(trust, BasisTrust::NonChrootedDaemon);
        assert_eq!(
            trust.arm_for(Path::new("/srv/mod/evil/tgtfile")),
            BasisArm::ModuleConfinedWalk
        );
    }

    /// Non-vacuity companion, and the regression this must NOT re-open: the
    /// SAME non-chrooted daemon keeps the plain stat for a RELATIVE basis. A
    /// "confine everything" predicate would pass the test above and break
    /// `--link-dest=../01` (#915/#930).
    ///
    /// upstream: `rsync-3.5.2/generator.c:1041` - the `path[0] == '/'` term.
    #[test]
    fn a_non_chrooted_daemon_keeps_the_plain_stat_for_a_relative_basis() {
        let trust = BasisTrust::for_receiver(true, false);
        assert_eq!(trust.arm_for(Path::new("../01")), BasisArm::PlainStat);
        assert_eq!(trust.arm_for(Path::new("prev/01")), BasisArm::PlainStat);
    }

    /// A CHROOTED daemon falls through to the plain stat even for an absolute
    /// basis: upstream's arm 2 is guarded by `!am_chrooted`, and the kernel
    /// chroot is the confinement there. Without this the ownership walk would
    /// start applying to a shape upstream leaves alone.
    ///
    /// upstream: `rsync-3.5.2/generator.c:1041` (`!am_chrooted`) and
    /// `generator.c:1064` (the fall-through).
    #[test]
    fn a_chrooted_daemon_falls_through_to_the_plain_stat() {
        let trust = BasisTrust::for_receiver(true, true);
        assert_eq!(trust, BasisTrust::ChrootedDaemon);
        assert_eq!(trust.arm_for(Path::new("/01")), BasisArm::PlainStat);
        assert_eq!(trust.arm_for(Path::new("../01")), BasisArm::PlainStat);
    }

    /// The CLIENT end of an `rsync://` transfer is not a daemon.
    ///
    /// `ConnectionConfig::is_daemon_connection` is set on BOTH ends, so reading
    /// it as `am_daemon` applies a daemon's confinement to a client's own local
    /// destination - a shape upstream leaves on arm 1, and which the client
    /// (unlike a daemon worker) can be running from anywhere on the filesystem.
    /// `served_module_root()` is the fact that distinguishes them: `None` on the
    /// client, `Some(root)` in the serving process.
    ///
    /// upstream: `clientserver.c:1097` - `am_daemon` is the serving process
    /// only; `rsync-3.5.2/generator.c:1016` reads that same global.
    #[test]
    fn an_rsync_client_is_not_a_daemon_receiver() {
        install_local_session(LocalInsecureLinks::from_local_flag(false), None);
        let client = ConnectionConfig {
            is_daemon_connection: true,
            daemon_module_root: None,
            ..Default::default()
        };
        assert_eq!(
            BasisTrust::for_connection(&client),
            BasisTrust::LocalReceiver
        );
    }

    /// Non-vacuity companion: the SERVING process, which differs from the
    /// client above only by carrying the module root, does take the daemon arm.
    /// Also pins that `for_connection` reads `am_chrooted` off the session.
    #[test]
    fn the_serving_daemon_takes_the_daemon_arm() {
        let serving = ConnectionConfig {
            is_daemon_connection: true,
            daemon_module_root: Some(PathBuf::from("/srv/mod")),
            ..Default::default()
        };

        let module = |chrooted: bool| ModuleState {
            root: Some(PathBuf::from("/srv/mod")),
            chrooted,
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(false),
        };

        install_daemon_session(module(false));
        let not_chrooted = BasisTrust::for_connection(&serving);
        install_daemon_session(module(true));
        let chrooted = BasisTrust::for_connection(&serving);
        install_local_session(LocalInsecureLinks::from_local_flag(false), None);

        assert_eq!(not_chrooted, BasisTrust::NonChrootedDaemon);
        assert_eq!(chrooted, BasisTrust::ChrootedDaemon);
    }
}

/// Stats an alt-dest basis entry without traversing an attacker-owned symlink.
///
/// The tail of `path` comes from the peer's file list, so on a pull the peer
/// chooses which name is looked up inside the operator's basis directory. A
/// plain path stat walks every component at call time, so a symlink anywhere
/// along that tail - one the peer itself could have planted during an earlier
/// run into the same tree, which is exactly what `--link-dest=../prev` points
/// at - redirects the stat outside the basis and turns the basis directory into
/// a read oracle. The ownership walk resolves each component itself, following
/// only symlinks owned by root or our euid and refusing the rest with `ELOOP`.
///
/// Only the parent is walked. The leaf is `fstatat`'d with
/// `AT_SYMLINK_NOFOLLOW`, never opened and never resolved, because upstream
/// reaches it through `link_stat_at()` - a symlink sitting at the basis name
/// must report *as a symlink* so the `!S_ISREG` filter drops it, even when the
/// link is trusted-owned. Opening the leaf instead would both follow that
/// symlink and require read permission the `--link-dest` hard-link path does
/// not need.
///
/// The returned [`fs::Metadata`] comes from a second, path-based stat so the
/// attribute comparisons downstream keep their `std` type; it is accepted only
/// when it names the same `(dev, ino)` the confined stat saw. A parent flipped
/// between the two calls therefore lands on a different inode and is refused,
/// which is what makes the path stat safe to use as the carrier.
///
/// Any failure is reported as "no basis here", the same outcome upstream
/// produces when `link_stat` fails: the file transfers normally.
///
/// [`BasisArm::ModuleConfinedWalk`] adds the module-root boundary to that walk.
/// The ownership rule alone is not enough for a daemon: the module tree belongs
/// to the daemon uid, so an in-module symlink whose target lands OUTSIDE the
/// module is trusted-owned and would be followed. That is the
/// `--compare-dest=/evil` read oracle - the daemon roots the peer's absolute
/// basis under the module, so the escaping component is a PARENT of the basis
/// leaf, and `fs::symlink_metadata` refuses to follow a symlink at the LEAF
/// only. Confining the resolved leaf is what refuses it, and it is upstream's
/// `operator_path_resolve = 1`.
///
/// [`BasisArm::PlainStat`] takes the path-based stat. That is not a weakening:
/// it is upstream's own fall-through, taken for a dest-relative basis
/// (`--link-dest=../01`), whose `../` `sanitize_path` has already clamped to
/// the module root, and for a chrooted daemon, where the kernel chroot is the
/// confinement.
///
/// The symlink opt-out (`insecure links = yes` / `--insecure-links`) is not
/// tested here. Upstream tests it at each arm, but it reads the same global the
/// walk itself reads: `ona_open()` short-circuits to a legacy symlink-following
/// open before any root is consulted (`syscall.c:380-382`), which
/// `fast_io::owner_walk` mirrors. Under an opt-out every walking arm therefore
/// already degenerates to the plain resolution arm 4 performs, and restating
/// the test here would be a second copy of one policy.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/generator.c:1016-1027` `basis_link_stat()` arm 1 - the
///   non-daemon receiver: `owner_walk_parent()` for the parent components, then
///   `link_stat_at()` on the leaf through the returned descriptor.
/// - `rsync-3.5.2/generator.c:1041-1055` arm 2 - the same walk with
///   `operator_path_resolve = 1`, for a non-chrooted daemon's ABSOLUTE basis.
/// - `rsync-3.5.2/generator.c:1101` - the trailing plain `link_stat()`.
/// - `rsync-3.5.2/syscall.c:773` `owner_walk_parent()` - the walk itself.
#[cfg(unix)]
fn basis_stat(path: &Path, trust: BasisTrust) -> Option<fs::Metadata> {
    match trust.arm_for(path) {
        BasisArm::OwnerWalk => fast_io::operator_symlink_metadata(path).ok(),
        BasisArm::ModuleConfinedWalk => fast_io::operator_symlink_metadata_confined(path).ok(),
        BasisArm::PlainStat => fs::symlink_metadata(path).ok(),
    }
}

/// Non-Unix fallback: the ownership walk is a dirfd construction with no
/// Windows analogue, so the basis is stat'd by path regardless of `trust`.
/// `symlink_metadata` still refuses to follow a symlink at the leaf, which is
/// what keeps a symlinked basis entry from being consumed; only the parent
/// components are unguarded.
#[cfg(not(unix))]
fn basis_stat(path: &Path, _trust: BasisTrust) -> Option<fs::Metadata> {
    fs::symlink_metadata(path).ok()
}

/// Scans every reference directory and returns the strongest basis match,
/// mirroring upstream's `best_match` selection in `try_dests_reg`.
///
/// Upstream keeps the FIRST directory that reaches the highest `match_level`: a
/// later directory only wins by strictly exceeding the current level, and a
/// level-3 (attrs-exact) match ends the scan immediately (generator.c:1096-1099).
/// Directories whose basis file is missing, non-regular, or fails
/// `quick_check_ok` contribute at most match_level 1 and are ignored here.
///
/// The basis-dir entry is always stat'd with `lstat`, so a symlink there is
/// never followed - not even under `--copy-links`. `basis_link_stat()` does
/// call `link_stat_at()`, which dispatches to `stat` when `copy_links` is set,
/// but it only ever runs on the receiving side, and `do_recv()` clears
/// `copy_links` before forking the generator (main.c:1024). The flag is
/// therefore unobservable here: a basis symlink makes the basis look absent and
/// the file transfers normally, which is also what keeps a peer-named entry
/// from turning an operator's basis dir into a read oracle.
///
/// # Upstream Reference
///
/// - `generator.c:1082-1102` - the `do { ... } while (basis_dir[++j])` scan
/// - `generator.c:1084` - `basis_link_stat()` + `!S_ISREG` filter
/// - `generator.c:1090` - `quick_check_ok` gate (below it stays match_level 1)
/// - `generator.c:1096` - `unchanged_attrs()` promotes to match_level 3
/// - `main.c:1024` - `do_recv()` zeroes `copy_links` for the receiving side
#[allow(clippy::too_many_arguments)]
fn best_reference_match<'a>(
    entry: &FileEntry,
    relative_path: &Path,
    reference_directories: &'a [ReferenceDirectory],
    ignore_times: bool,
    size_only: bool,
    always_checksum: Option<protocol::ChecksumAlgorithm>,
    modify_window: ModifyWindow,
    metadata_opts: &MetadataOptions,
    trust: BasisTrust,
) -> Option<ReferenceMatch<'a>> {
    let mut best: Option<ReferenceMatch<'a>> = None;
    for ref_dir in reference_directories {
        let ref_path = ref_dir.path.join(relative_path);
        let ref_meta = match basis_stat(&ref_path, trust) {
            Some(m) if m.file_type().is_file() => fast_io::EntryMetadata::from(m),
            _ => continue,
        };

        // upstream: generator.c:1121-1127 - a basis that fails quick_check_ok is
        // match_level 1 (a delta basis). unchanged_attrs() then distinguishes
        // level 3 (every preserved attr equal) from level 2 (content matches,
        // attrs differ). `metadata_unchanged` is oc's `unchanged_attrs`.
        let level = if !quick_check_matches(
            entry,
            &ref_path,
            &ref_meta,
            ignore_times,
            size_only,
            always_checksum,
            modify_window,
        ) {
            MatchLevel::Basis
        } else if metadata_unchanged(entry, metadata_opts, &ref_meta, modify_window) {
            MatchLevel::Exact
        } else {
            MatchLevel::Content
        };

        // upstream: generator.c:1123-1136 - best_match keeps the first dir at the
        // highest level; only a strictly higher level replaces it.
        if best.as_ref().is_none_or(|b| level > b.level) {
            let exact = level == MatchLevel::Exact;
            best = Some(ReferenceMatch {
                ref_dir,
                ref_path,
                level,
            });
            // upstream: generator.c:1136 - break as soon as a level-3 match is found.
            if exact {
                break;
            }
        }
    }
    best
}

/// Reports whether a reference directory holds `entry`'s content, so that
/// [`try_reference_dest`] would settle it without a transfer. Reads only.
///
/// upstream: generator.c:1151-1226 - `try_dests_reg()` returns -2 from
/// match_level 2 up, in a dry run too.
#[allow(clippy::too_many_arguments)]
pub(super) fn reference_stands_in(
    entry: &FileEntry,
    reference_directories: &[ReferenceDirectory],
    ignore_times: bool,
    size_only: bool,
    always_checksum: Option<protocol::ChecksumAlgorithm>,
    modify_window: ModifyWindow,
    metadata_opts: &MetadataOptions,
    trust: BasisTrust,
) -> bool {
    best_reference_match(
        entry,
        entry.path(),
        reference_directories,
        ignore_times,
        size_only,
        always_checksum,
        modify_window,
        metadata_opts,
        trust,
    )
    .is_some_and(|best| best.level != MatchLevel::Basis)
}

/// What a reference directory did for an entry whose destination is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReferenceOutcome {
    /// No reference file stands for the entry: it is transferred.
    Unmatched,
    /// A reference file fails the quick check: the entry is transferred
    /// against it as a delta basis (upstream `try_dests_reg() >= 0`).
    Basis,
    /// An identical `--compare-dest` file stands for the entry, and the
    /// destination name stays absent.
    LeftInReference,
    /// The entry was linked or copied into the destination.
    Created,
}

/// Checks reference directories for a file that matches the source entry.
///
/// When the destination file does not exist, this function scans all configured
/// reference directories (`--compare-dest`, `--copy-dest`, `--link-dest`),
/// keeps the strongest [`MatchLevel`] found (upstream's `best_match`), and then
/// performs the action dictated by upstream's `try_dests_reg` matrix:
///
/// - `--link-dest`, [`MatchLevel::Exact`]: hard-link the shared inode; on a
///   hard-link failure, fall back to copying (`goto try_a_copy`).
/// - `--link-dest`, [`MatchLevel::Content`]: attrs differ, so COPY the basis
///   file rather than hard-linking. Hard-linking here would apply the source's
///   attributes onto the shared read-only reference inode, corrupting it.
/// - `--copy-dest`, either level: copy the basis file into the destination.
/// - `--compare-dest`, [`MatchLevel::Exact`]: the file is already correct in
///   the reference tree, so nothing is written to the destination (skip).
/// - `--compare-dest`, [`MatchLevel::Content`]: copy the basis file in so the
///   destination reflects the source's attributes.
///
/// Returns what was done for the entry; [`ReferenceOutcome::Created`] and
/// [`ReferenceOutcome::LeftInReference`] mean it is not transferred.
///
/// # Upstream Reference
///
/// - `generator.c:1073` - `try_dests_reg()` iterates `basis_dir[]`
/// - `generator.c:1114` - match_level 3 (non-`COPY_DEST`): link-dest hard-links,
///   compare-dest skips; `COPY_DEST` falls through to the copy path
/// - `generator.c:1136-1137` - hard-link failure does `goto try_a_copy`
/// - `generator.c:1161-1190` - match_level >= 2 copies via `copy_altdest_file()`
#[allow(clippy::too_many_arguments)]
pub(super) fn try_reference_dest(
    entry: &FileEntry,
    target: &AltDestTarget<'_>,
    reference_directories: &[ReferenceDirectory],
    ignore_times: bool,
    size_only: bool,
    always_checksum: Option<protocol::ChecksumAlgorithm>,
    modify_window: ModifyWindow,
    metadata_opts: &MetadataOptions,
    metadata_errors: &mut Vec<(PathBuf, String)>,
    acl_cache: Option<&LiveAclCache>,
    acl_id_map: Option<&AclIdMapper>,
    trust: BasisTrust,
    xfer_errors: &mut XferErrors,
) -> ReferenceOutcome {
    if reference_directories.is_empty() {
        return ReferenceOutcome::Unmatched;
    }

    let relative_path = entry.path();
    let Some(best) = best_reference_match(
        entry,
        relative_path,
        reference_directories,
        ignore_times,
        size_only,
        always_checksum,
        modify_window,
        metadata_opts,
        trust,
    ) else {
        return ReferenceOutcome::Unmatched;
    };
    // upstream: generator.c:1226 - a level-1 match is returned as a basis.
    if best.level == MatchLevel::Basis {
        return ReferenceOutcome::Basis;
    }

    let mut apply =
        |path: &Path, cached: Option<fast_io::EntryMetadata>, errors: &mut XferErrors| {
            apply_altdest_metadata(
                entry,
                path,
                cached,
                target,
                metadata_opts,
                metadata_errors,
                errors,
                acl_cache,
                acl_id_map,
            );
        };
    // upstream: rsync.c:905-918 - finish_transfer() runs set_file_attrs() on
    // the temp with no prior stat, as for any newly received file.
    let copy = |apply: &mut dyn FnMut(&Path, Option<fast_io::EntryMetadata>, &mut XferErrors),
                errors: &mut XferErrors| {
        copy_reference(
            target,
            &best.ref_path,
            relative_path,
            entry.mode(),
            &mut |path, errors| apply(path, None, errors),
            errors,
        )
    };
    let created = match best.ref_dir.kind {
        ReferenceDirectoryKind::Compare => {
            // upstream: generator.c:1186-1192 - a COMPARE_DEST match at level 3 is
            // already correct, so the file finishes with no local copy and the
            // destination stays absent. At level 2 (attrs differ) it falls
            // through to copy_altdest_file so the destination reflects the
            // source's attributes.
            if best.level == MatchLevel::Exact {
                return ReferenceOutcome::LeftInReference;
            }
            copy(&mut apply, xfer_errors)
        }
        ReferenceDirectoryKind::Link => {
            // upstream: generator.c:1151-1183 - LINK_DEST hard-links only at
            // level 3 (unchanged_attrs). A level-2 match, or a hard-link that
            // fails, copies instead (generator.c:1136-1137 `goto try_a_copy`),
            // leaving the read-only reference inode untouched.
            if best.level == MatchLevel::Exact
                && link_reference(target, &best.ref_path, relative_path)
            {
                // The link's own stat is the shared reference inode's, so
                // `dest_mode()` treats it as existing and never chmods it.
                let dest_path = target.dest_dir.join(relative_path);
                let cached = fs::symlink_metadata(&dest_path)
                    .ok()
                    .map(fast_io::EntryMetadata::from);
                apply(&dest_path, cached, xfer_errors);
                true
            } else {
                copy(&mut apply, xfer_errors)
            }
        }
        ReferenceDirectoryKind::Copy => {
            // upstream: generator.c:1151 (COPY_DEST bypasses the level-3 skip)
            // + 1161 - COPY_DEST copies the basis file at both level 2 and 3.
            copy(&mut apply, xfer_errors)
        }
    };
    if created {
        ReferenceOutcome::Created
    } else {
        ReferenceOutcome::Unmatched
    }
}

/// The per-type identity data for a non-regular basis-dir match, carrying the
/// values upstream's `quick_check_ok` compares for each non-regular `filetype`.
///
/// # Upstream Reference
///
/// - `generator.c:656-665` - `FT_SYMLINK`: `do_readlink()` then `strcmp()`
///   against `F_SYMLINK(file)`.
/// - `generator.c:670-673` - `FT_SPECIAL`: `BITS_EQUAL(file->mode, st_mode,
///   _S_IFMT)` distinguishes fifo from socket.
/// - `generator.c:674-679` - `FT_DEVICE`: `st_rdev == MAKEDEV(major, minor)`.
#[cfg(unix)]
pub(super) enum NonRegularBasis<'a> {
    /// A symlink entry: identical when the basis link resolves to `target`.
    Symlink {
        /// The (already-munged if `--munge-links`) target the source link holds.
        target: &'a Path,
    },
    /// A fifo/socket entry: identical when the basis node is the same kind.
    Special {
        /// `true` for an `AF_UNIX` socket, `false` for a fifo.
        is_socket: bool,
    },
    /// A device entry: identical when the basis node is a device with `rdev`.
    Device {
        /// The device word (`makedev(major, minor)`) the source entry carries.
        rdev: u64,
    },
}

/// Returns `true` when the basis-dir node at `ref_path` is identical to the
/// source non-regular entry, mirroring upstream `quick_check_ok` for the
/// matching `filetype` plus the preceding `get_file_type()` category test.
///
/// The category test (`generator.c:1229` - `ftype != get_file_type(st_mode)`)
/// requires the basis be the same coarse type; `quick_check_ok` then applies the
/// per-type identity comparison. Any read failure (missing basis, unreadable
/// link) reports `false`.
#[cfg(unix)]
fn nonregular_identity_matches(
    basis: &NonRegularBasis,
    ref_path: &Path,
    ref_meta: &fs::Metadata,
) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let ft = ref_meta.file_type();
    match *basis {
        // upstream: generator.c:693-702 - a symlink basis must itself be a
        // symlink whose target string equals the source link's target.
        NonRegularBasis::Symlink { target } => {
            ft.is_symlink() && fs::read_link(ref_path).is_ok_and(|t| t == target)
        }
        // upstream: generator.c:707-710 - fifo vs socket is distinguished by the
        // S_IFMT bits, so a socket source never matches a fifo basis (or vice
        // versa) even though both collapse to FT_SPECIAL.
        NonRegularBasis::Special { is_socket } => {
            if is_socket {
                ft.is_socket()
            } else {
                ft.is_fifo()
            }
        }
        // upstream: generator.c:711-716 - a device basis matches on rdev alone;
        // both block and char nodes share the FT_DEVICE category, so the type
        // test only requires the basis be some device node.
        NonRegularBasis::Device { rdev } => {
            (ft.is_block_device() || ft.is_char_device()) && ref_meta.rdev() == rdev
        }
    }
}

/// Applies the alternate-basis (`--compare-dest` / `--copy-dest` /
/// `--link-dest`) decision for a non-regular file (symlink, device, fifo,
/// socket) whose destination does not yet exist, mirroring upstream
/// `try_dests_non`.
///
/// Only a full match_level-3 basis (identity *and* every preserved attribute
/// equal) changes what reaches disk for a non-regular file:
///
/// - `--compare-dest`: the reference tree already holds the file, so the
///   destination is left absent (returns `true`; the caller skips creation).
/// - `--link-dest`: the basis node is hard-linked into the destination -
///   symlinks and specials/devices are all hard-linkable on Linux
///   (`CAN_HARDLINK_SYMLINK` / `CAN_HARDLINK_SPECIAL`). A link failure returns
///   `false`, so the caller falls back to creating the node from the flist
///   entry (upstream downgrades to match_level 2).
/// - `--copy-dest`: never skips; there is no byte payload to copy for a
///   non-regular file, so the node is materialised from the flist entry exactly
///   as it would be without a basis (returns `false`).
///
/// A match at level 1 or 2 (identity fails, or attributes differ) leaves the
/// on-disk outcome unchanged from a plain create, so it also returns `false`.
/// Returns `true` only when the entry is fully handled and the caller must not
/// create the node.
///
/// # Upstream Reference
///
/// - `generator.c:1205-1316` - `try_dests_non()`
/// - `generator.c:1225-1315` - the `basis_dir[]` match_level scan and `-2`
///   (compare-dest skip / link-dest done) versus `>= 0` return
/// - `generator.c:1261-1293` - `do_link_at()` hard-links the basis node at
///   match_level 3 then `goto cleanup` (no `set_file_attrs`, attrs already equal)
/// - `generator.c:1979` (symlinks), `2065` (specials/devices) - the
///   `else if (basis_dir[0] != NULL)` call site, reached only when the
///   destination is absent (`statret != 0`)
#[cfg(unix)]
pub(super) fn try_reference_dest_non(
    entry: &FileEntry,
    dest_dir: &Path,
    sandbox: Option<&fast_io::DirSandbox>,
    reference_directories: &[ReferenceDirectory],
    basis: &NonRegularBasis,
    metadata_opts: &MetadataOptions,
    modify_window: ModifyWindow,
) -> bool {
    if reference_directories.is_empty() {
        return false;
    }

    let relative_path = entry.path();
    // upstream: generator.c:1262-1283 - scan basis_dir[] and keep the strongest
    // match. For a non-regular file only match_level 3 (identity + every
    // preserved attribute equal) alters the on-disk result, so find the first
    // basis dir reaching it. Levels 1 and 2 fall through to normal creation.
    let matched = reference_directories.iter().find_map(|ref_dir| {
        let ref_path = ref_dir.path.join(relative_path);
        // upstream: generator.c:1264 - basis_link_stat(cmpbuf, &sxp->st) lstats the
        // basis so a basis symlink is inspected, not its target.
        let ref_meta = fs::symlink_metadata(&ref_path).ok()?;
        if !nonregular_identity_matches(basis, &ref_path, &ref_meta) {
            return None;
        }
        // upstream: generator.c:1278 - unchanged_attrs() promotes to match_level
        // 3; `metadata_unchanged` is oc's equivalent.
        if !metadata_unchanged(
            entry,
            metadata_opts,
            &fast_io::EntryMetadata::from(ref_meta),
            modify_window,
        ) {
            return None;
        }
        Some((ref_dir.kind, ref_path))
    });
    let Some((kind, ref_path)) = matched else {
        return false;
    };

    match kind {
        // upstream: generator.c:1349 - a COMPARE_DEST level-3 match returns -2;
        // `if (alt_dest_type != COPY_DEST) goto cleanup` leaves the destination
        // absent because the file is already correct in the reference tree.
        ReferenceDirectoryKind::Compare => true,
        // upstream: generator.c:1298-1330 - LINK_DEST hard-links the basis node.
        ReferenceDirectoryKind::Link => {
            let dest_path = dest_dir.join(relative_path);
            fast_io::linkat_via_sandbox_or_fallback(
                sandbox,
                &ref_path,
                dest_dir,
                relative_path,
                &dest_path,
            )
            .is_ok()
        }
        // upstream: generator.c:2016/2065 - COPY_DEST (and any non-level-3 match)
        // falls through to atomic_create, which materialises the node from the
        // flist entry. There is no payload to copy for a non-regular file.
        ReferenceDirectoryKind::Copy => false,
    }
}

/// Applies the source entry's metadata and ACLs onto a freshly materialised
/// destination (hard link or copy).
///
/// A failed `set_file_attrs()` step (chown, chgrp, times, permissions) goes to
/// `xfer_errors` with upstream's wording, so the generator prints it as
/// `FERROR_XFER`; other failures are recorded in `metadata_errors`.
///
/// `cached` is the stat the `!--perms` `dest_mode()` path sees. A copy passes
/// `None`, like every newly received file. A `--link-dest` hard link passes
/// its own stat - the SHARED reference inode's - so `dest_mode()` treats it as
/// existing and never chmods the reference tree when the source and basis
/// perms differ under `--no-perms`.
///
/// The ACL is written beneath the destination root through the pinned arm,
/// so a parent swapped for a symlink after the copy cannot carry it outside
/// the tree.
///
/// # Upstream Reference
///
/// - `generator.c:984-987` - `finish_transfer()` on the copy
/// - `rsync.c:685-687`, `:784`, `:814-816` - `set_file_attrs()`'s
///   `rsyserr(FERROR_XFER, ...)` arms
/// - `rsync.c:582-597`, `:800` - `set_acl()` runs off the held fd
#[allow(clippy::too_many_arguments)]
fn apply_altdest_metadata(
    entry: &FileEntry,
    dest_path: &Path,
    cached: Option<fast_io::EntryMetadata>,
    target: &AltDestTarget<'_>,
    metadata_opts: &MetadataOptions,
    metadata_errors: &mut Vec<(PathBuf, String)>,
    xfer_errors: &mut XferErrors,
    acl_cache: Option<&LiveAclCache>,
    acl_id_map: Option<&AclIdMapper>,
) {
    if let Err(e) = apply_metadata_with_cached_stat(dest_path, entry, metadata_opts, cached) {
        match e.set_file_attrs_call(&(target.full_fname)(e.path())) {
            Some((what, source)) => xfer_errors.push((what, duplicate(source))),
            None => metadata_errors.push((dest_path.to_path_buf(), e.to_string())),
        }
    }
    if let Err(e) = apply_acls_from_receiver_cache(
        dest_path,
        entry,
        acl_cache,
        acl_id_map,
        !entry.is_symlink(),
        Some(target.dest_dir),
        metadata_opts.fake_super_enabled(),
    ) {
        metadata_errors.push((dest_path.to_path_buf(), e.to_string()));
    }
}

/// Computes a file's checksum and compares it against an expected value.
///
/// Used by `--checksum` (`-c`) mode to compare file contents instead of
/// mtime+size quick-check. Returns `true` when checksums match (skip transfer).
///
/// upstream: checksum.c:419 `file_checksum()` - plain hash, no seed
fn file_checksum_matches(
    path: &Path,
    file_size: u64,
    algorithm: protocol::ChecksumAlgorithm,
    expected: &[u8],
) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut hasher = ChecksumVerifier::for_algorithm(algorithm);
    // upstream: rsync.h:160 MAX_MAP_SIZE = 256*1024
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = file_size;
    while remaining > 0 {
        let to_read = buf.len().min(remaining as usize);
        if file.read_exact(&mut buf[..to_read]).is_err() {
            return false;
        }
        hasher.update(&buf[..to_read]);
        remaining -= to_read as u64;
    }
    let mut digest = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let len = hasher.finalize_into(&mut digest);
    // upstream: flist_csum_len determines comparison length
    let cmp_len = expected.len().min(len);
    digest[..cmp_len] == expected[..cmp_len]
}

/// Returns `true` if any component of the path is `..`.
///
/// This mirrors upstream rsync's `clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS)`
/// check that rejects paths containing parent-directory references, preventing
/// directory traversal attacks from a malicious sender.
///
/// # Upstream Reference
///
/// - `util1.c`: `clean_fname()` with `CFN_REFUSE_DOT_DOT_DIRS`
pub(super) fn path_contains_dot_dot(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

#[cfg(test)]
mod io_uring_linkat_tests {
    use std::fs;

    /// Verifies `fast_io::hard_link` creates a valid hard link regardless of
    /// whether io_uring handles it or `std::fs::hard_link` does.
    #[test]
    fn hard_link_via_io_uring_or_fallback_in_quick_check() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("linkdest_src.txt");
        let dst = dir.path().join("linkdest_dst.txt");

        fs::write(&src, b"link-dest payload").unwrap();

        fast_io::hard_link(&src, &dst).unwrap();

        assert!(src.exists());
        assert!(dst.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"link-dest payload");
    }

    /// Verifies the fallback correctly fails when the source does not exist.
    #[test]
    fn hard_link_fails_for_missing_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("missing.txt");
        let dst = dir.path().join("dst.txt");

        let result = fast_io::hard_link(&src, &dst);
        assert!(result.is_err());
    }
}

/// Pinning tests for `--info=COPY` emissions on `--copy-dest` failures.
///
/// upstream: generator.c:973 - `INFO_GTE(COPY, 1)` gates an `rsyserr` call in
/// `copy_altdest_file()` whose wording reads:
///   `copy_file SRC => DST: STRERROR (ERRNO)`
/// COPY sits in `info_verbosity[1]` (options.c:257) so the flag is enabled at
/// `-v` and any explicit `--info=COPY`.
#[cfg(unix)]
#[cfg(test)]
mod info_copy_emission_tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};
    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;

    use super::{BasisTrust, ModifyWindow, try_reference_dest};
    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};

    fn copy_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    flag: InfoFlag::Copy,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn init_copy_level(level: u8) {
        let mut cfg = VerbosityConfig::from_verbose_level(0);
        cfg.info.copy = level;
        init(cfg);
        let _ = drain_events();
    }

    /// Runs `--copy-dest` for `name` with the basis at `basis_mode` and the
    /// destination directory at `dest_mode`, returning whether it was handled
    /// and the generator error lines it produced.
    fn copy_dest_with_modes(name: &str, basis_mode: u32, dest_mode: u32) -> (bool, Vec<String>) {
        let temp = tempfile::tempdir().expect("tempdir");
        let ref_dir = temp.path().join("ref");
        fs::create_dir_all(&ref_dir).expect("create ref dir");
        let relative = PathBuf::from(name);
        let payload = b"alt-base contents";
        let basis = ref_dir.join(&relative);
        fs::write(&basis, payload).expect("write ref file");
        fs::set_permissions(&basis, fs::Permissions::from_mode(basis_mode)).expect("chmod basis");
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("create dest dir");
        fs::set_permissions(&dest_dir, fs::Permissions::from_mode(dest_mode)).expect("chmod dest");

        let entry = FileEntry::new_file(relative, payload.len() as u64, 0o644);
        let reference = ReferenceDirectory::new(ReferenceDirectoryKind::Copy, ref_dir);
        let mut metadata_errors = Vec::new();
        let mut xfer_errors = Vec::new();
        let handled = try_reference_dest(
            &entry,
            &crate::receiver::altdest_copy::plain_target(&dest_dir),
            std::slice::from_ref(&reference),
            false,
            true,
            None,
            ModifyWindow::from_secs(0),
            &MetadataOptions::default(),
            &mut metadata_errors,
            None,
            None,
            BasisTrust::LocalReceiver,
            &mut xfer_errors,
        ) != crate::receiver::quick_check::ReferenceOutcome::Unmatched;

        let _ = fs::set_permissions(&dest_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&basis, fs::Permissions::from_mode(0o600));
        let names = fs::read_dir(&dest_dir)
            .expect("read dest")
            .map(|e| e.expect("entry").file_name())
            .collect::<Vec<_>>();
        assert!(
            names.is_empty(),
            "a failed copy leaves nothing behind: {names:?}"
        );
        (
            handled,
            xfer_errors.into_iter().map(|(what, _)| what).collect(),
        )
    }

    /// An unreadable basis fails inside copy_file: the `open` error goes to
    /// the peer and the COPY notice names the copy, as util1.c:441-444 and
    /// generator.c:975-981 do.
    #[test]
    fn copy_dest_failure_emits_info_copy_notice() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        init_copy_level(1);
        let (handled, errors) = copy_dest_with_modes("payload.bin", 0o000, 0o700);
        assert!(
            !handled,
            "expected failed alt-base copy to bubble up as unhandled"
        );
        assert!(
            errors.len() == 1
                && errors[0].starts_with("open ")
                && errors[0].ends_with("payload.bin"),
            "expected the util1.c open error; got {errors:?}"
        );
        let messages = copy_messages();
        assert!(
            messages.iter().any(|m| m.starts_with("copy_file ")
                && m.contains(" => ")
                && m.contains("payload.bin")),
            "expected upstream-format COPY,1 notice; got {messages:?}"
        );
    }

    /// An unwritable destination fails at the temp file, before copy_file:
    /// upstream reports `mkstemp ... failed` and prints no COPY notice
    /// (generator.c:961-963).
    #[test]
    fn copy_dest_unwritable_dest_reports_mkstemp_without_copy_notice() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        init_copy_level(1);
        let (handled, errors) = copy_dest_with_modes("blocked.bin", 0o644, 0o500);
        assert!(!handled);
        assert!(
            errors.len() == 1
                && errors[0].starts_with("mkstemp ")
                && errors[0].ends_with(" failed"),
            "expected the receiver.c mkstemp error; got {errors:?}"
        );
        assert!(
            copy_messages().is_empty(),
            "no copy_file notice before copy_file runs"
        );
    }

    /// Verifies that `--info=copy0` (level 0) suppresses the emission,
    /// mirroring upstream's `INFO_GTE(COPY, 1)` gate.
    #[test]
    fn nocopy_suppresses_info_copy_notice() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        init_copy_level(0);
        let (handled, _) = copy_dest_with_modes("muted.bin", 0o000, 0o700);
        let messages = copy_messages();
        // Restore the default so later tests in this thread see the upstream baseline.
        init(VerbosityConfig::from_verbose_level(0));
        let _ = drain_events();
        assert!(!handled);
        assert!(messages.is_empty(), "COPY notice must be gated at level 1");
    }
}

/// Regression tests for symlink handling in basis-dir lookups under
/// `--copy-dest` / `--link-dest` / `--compare-dest`.
///
/// upstream: `generator.c:1121` - `basis_link_stat(cmpbuf, &sxp->st)` followed by
/// `!S_ISREG(sxp->st.st_mode)` filters out a basis-dir entry that is itself a
/// symlink. `--copy-links` does not lift the filter: `link_stat_at()` honours
/// `copy_links`, but `do_recv()` zeroes that flag before the generator runs
/// (main.c:1024), so on the receiving side it is always clear. Without
/// this gate the receiver would silently copy or hard-link from a symlink
/// target it should not have consumed, diverging from upstream over
/// remote-shell transports where the upstream `alt-dest.test` exercises the
/// same scenario via `lsh.sh`.
#[cfg(unix)]
#[cfg(test)]
mod symlink_basis_tests {
    use std::fs;
    use std::os::unix;
    use std::path::PathBuf;

    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;

    use super::{BasisTrust, ModifyWindow, try_reference_dest};
    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};

    fn setup_symlink_basis() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let ref_dir = temp.path().join("basis");
        fs::create_dir_all(&ref_dir).expect("create basis dir");

        // Real regular file outside the basis-dir entry the receiver will probe.
        let target = ref_dir.join("real-target");
        fs::write(&target, b"basis payload").expect("write basis target");

        // Basis-dir entry that matches the source name is itself a symlink to
        // the regular file. Upstream's `link_stat()` lstats this and skips it
        // because S_ISLNK != S_ISREG. oc-rsync must mirror that behaviour.
        let basis_entry = ref_dir.join("payload.bin");
        unix::fs::symlink("real-target", &basis_entry).expect("create basis symlink");

        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("create dest dir");

        (temp, ref_dir, dest_dir)
    }

    fn run(
        kind: ReferenceDirectoryKind,
        ref_dir: &std::path::Path,
        dest_dir: &std::path::Path,
    ) -> bool {
        run_named(
            kind,
            ref_dir,
            dest_dir,
            "payload.bin",
            b"basis payload".len() as u64,
        )
    }

    /// `run` with the peer-supplied entry name spelled out, so a test can probe
    /// a multi-component name whose leading component the basis resolves.
    fn run_named(
        kind: ReferenceDirectoryKind,
        ref_dir: &std::path::Path,
        dest_dir: &std::path::Path,
        entry_name: &str,
        entry_size: u64,
    ) -> bool {
        let entry = FileEntry::new_file(PathBuf::from(entry_name), entry_size, 0o644);
        let reference = ReferenceDirectory::new(kind, ref_dir.to_path_buf());
        let metadata_opts = MetadataOptions::default();
        let mut metadata_errors = Vec::new();

        try_reference_dest(
            &entry,
            &crate::receiver::altdest_copy::plain_target(dest_dir),
            std::slice::from_ref(&reference),
            // ignore_times=false: exercise the real quick-check path; size_only
            // below short-circuits before the mtime gate regardless.
            false,
            true,
            None,
            ModifyWindow::from_secs(0),
            &metadata_opts,
            &mut metadata_errors,
            None,
            None,
            BasisTrust::LocalReceiver,
            &mut Vec::new(),
        ) != crate::receiver::quick_check::ReferenceOutcome::Unmatched
    }

    /// A basis-dir symlink must NOT match. Upstream returns `-1` from
    /// `try_dests_reg` so the receiver requests a transfer from the sender.
    /// oc-rsync must mirror this to keep wire-byte parity over remote-shell
    /// transports (upstream `alt-dest.test`).
    #[test]
    fn copy_dest_skips_symlink_basis_entry() {
        let (_tmp, ref_dir, dest_dir) = setup_symlink_basis();

        let handled = run(ReferenceDirectoryKind::Copy, &ref_dir, &dest_dir);

        assert!(!handled, "basis-dir symlink must be skipped");
        assert!(
            !dest_dir.join("payload.bin").exists(),
            "destination must not be populated from a symlink basis"
        );
    }

    /// `--link-dest` with a symlink basis must also be skipped: upstream's
    /// `try_dests_reg` filters before reaching `hard_link_one()`.
    #[test]
    fn link_dest_skips_symlink_basis_entry() {
        let (_tmp, ref_dir, dest_dir) = setup_symlink_basis();

        let handled = run(ReferenceDirectoryKind::Link, &ref_dir, &dest_dir);

        assert!(!handled, "basis-dir symlink must be skipped");
        assert!(
            !dest_dir.join("payload.bin").exists(),
            "destination must not be hard-linked from a symlink basis"
        );
    }

    /// `--compare-dest` mirrors the same filter: a symlink basis cannot mark
    /// the source entry as up-to-date.
    #[test]
    fn compare_dest_skips_symlink_basis_entry() {
        let (_tmp, ref_dir, dest_dir) = setup_symlink_basis();

        let handled = run(ReferenceDirectoryKind::Compare, &ref_dir, &dest_dir);

        assert!(
            !handled,
            "compare-dest must not treat symlink basis as up-to-date"
        );
    }

    /// A symlinked parent component the invoking user OWNS is still traversed.
    ///
    /// The basis stat runs through the ownership walk, whose rule is ownership
    /// and not location: uid 0 or our euid is the operator's own layout (the
    /// `--link-dest=/backup` where `backup -> /mnt/disk` pattern) and is
    /// followed; any other uid is refused with `ELOOP`. Routing the basis onto
    /// that walk must not break the followed half, which is the half real
    /// deployments depend on.
    ///
    /// MEASURED against real rsync 3.5.1: with `basis/sub -> ../outside` owned
    /// by the invoking user, upstream consumes the basis and does not transfer
    /// `sub/payload.bin`. The refusing half needs a foreign-owned symlink and so
    /// needs root to construct; it is pinned at the predicate instead, by
    /// `fast_io::owner_walk`'s `refuses_an_owner_that_is_neither_root_nor_the_euid`.
    ///
    /// upstream: `generator.c:1016-1027` `basis_link_stat()` ARM 1 resolves the
    /// basis parent with `owner_walk_parent()`; `syscall.c:499` is the
    /// `st_uid != 0 && st_uid != trusted_uid` refusal this cell stays clear of.
    #[test]
    fn copy_dest_traverses_a_self_owned_symlinked_parent() {
        let temp = tempfile::tempdir().expect("tempdir");

        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside dir");
        fs::write(outside.join("payload.bin"), b"basis payload").expect("write outside file");

        // The basis dir reaches its content through a symlink the test - and so
        // the invoking euid - owns, which is the trusted case.
        let ref_dir = temp.path().join("basis");
        fs::create_dir_all(&ref_dir).expect("create basis dir");
        unix::fs::symlink("../outside", ref_dir.join("sub")).expect("create parent symlink");

        // The directory pass creates `dest/sub` before any file in it.
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(dest_dir.join("sub")).expect("create dest dir");

        let handled = run_named(
            ReferenceDirectoryKind::Copy,
            &ref_dir,
            &dest_dir,
            "sub/payload.bin",
            b"basis payload".len() as u64,
        );

        assert!(
            handled,
            "a self-owned symlinked parent is trusted and must still be walked"
        );
    }

    /// Non-vacuity companion for the parent-walk cases: with `sub` a real
    /// directory the very same entry name matches, proving the fixture can
    /// reach the basis without any symlink in play.
    #[test]
    fn copy_dest_matches_through_a_real_parent_directory() {
        let temp = tempfile::tempdir().expect("tempdir");

        let ref_dir = temp.path().join("basis");
        fs::create_dir_all(ref_dir.join("sub")).expect("create basis subdir");
        fs::write(ref_dir.join("sub/payload.bin"), b"escaped payload").expect("write basis file");

        // The directory pass creates `dest/sub` before any file in it.
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(dest_dir.join("sub")).expect("create dest dir");

        let handled = run_named(
            ReferenceDirectoryKind::Copy,
            &ref_dir,
            &dest_dir,
            "sub/payload.bin",
            b"escaped payload".len() as u64,
        );

        assert!(handled, "a real parent directory must still be walked");
        assert_eq!(
            fs::read(dest_dir.join("sub/payload.bin")).expect("dest file"),
            b"escaped payload"
        );
    }

    /// Sanity check: a regular-file basis-dir entry still matches. This guards
    /// against an over-eager fix that lstats the entry but then fails to
    /// recognise a regular file.
    #[test]
    fn copy_dest_matches_regular_basis_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ref_dir = temp.path().join("basis");
        fs::create_dir_all(&ref_dir).expect("create basis dir");
        fs::write(ref_dir.join("payload.bin"), b"basis payload").expect("write basis");

        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("create dest dir");

        let handled = run(ReferenceDirectoryKind::Copy, &ref_dir, &dest_dir);

        assert!(handled, "regular-file basis must still be accepted");
        assert_eq!(
            fs::read(dest_dir.join("payload.bin")).expect("dest file"),
            b"basis payload"
        );
    }
}

/// Regression tests for upstream's SECOND `basis_link_stat()` arm: a daemon
/// receiver serving a module WITHOUT chroot must resolve an ABSOLUTE alt-dest
/// basis through the ownership walk with MODULE-ROOT confinement.
///
/// The mechanism this closes, in the shape the
/// `daemon-symlink-escape-matrix` cell builds it: the daemon roots a peer's
/// `--compare-dest=/evil` under the module, so the basis path is
/// `<module>/evil/tgtfile` and the escaping symlink `evil` is a PARENT
/// component. `fs::symlink_metadata` refuses to follow a symlink at the LEAF
/// only, so the kernel resolves `evil` and the stat lands outside the module -
/// a read oracle. The ownership walk alone does not close it either: the module
/// tree belongs to the daemon uid, so `evil` is trusted-OWNED and is followed.
/// Only the module-root judgement on the resolved leaf refuses it.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/generator.c:1028-1040` - the comment naming this exact cell.
/// - `rsync-3.5.2/generator.c:1041-1055` - the arm itself.
#[cfg(unix)]
#[cfg(test)]
mod daemon_module_confined_basis_tests {
    use std::fs;
    use std::os::unix;
    use std::path::{Path, PathBuf};

    use fast_io::confinement::{
        LocalInsecureLinks, ModuleInsecureLinks, ModuleState, install_daemon_session,
        install_local_session,
    };
    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;

    use super::{BasisTrust, ModifyWindow, try_reference_dest};
    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};

    const PAYLOAD: &[u8] = b"module payload";

    /// Builds the module tree the daemon serves, publishes it as the session's
    /// confinement root, and returns `(temp, module_root, dest_dir)`.
    ///
    /// Inside the module: `escape -> ../outside`, a symlink THIS test owns, so
    /// the ownership rule trusts it. `outside/payload.bin` is the file that must
    /// stay unreachable.
    fn serve_module_with_an_escaping_symlink() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        // The module root is published PHYSICAL (`install_session` canonicalises
        // it), and the walk resolves physically too, so build the fixture from
        // the canonical temp path or the two namespaces disagree on macOS,
        // where `/var` is a symlink to `/private/var`.
        let base = temp.path().canonicalize().expect("canonicalise tempdir");

        let outside = base.join("outside");
        fs::create_dir_all(&outside).expect("create outside dir");
        fs::write(outside.join("payload.bin"), PAYLOAD).expect("write outside file");

        let module_root = base.join("module");
        fs::create_dir_all(&module_root).expect("create module root");
        unix::fs::symlink("../outside", module_root.join("escape")).expect("create escape link");

        // A daemon receiver writes beneath its module.
        let dest_dir = module_root.join("dest");
        fs::create_dir_all(&dest_dir).expect("create dest dir");

        install_daemon_session(ModuleState {
            root: Some(module_root.clone()),
            chrooted: false,
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(false),
        });

        (temp, module_root, dest_dir)
    }

    /// Restores the process default so a `cargo test` run (one process, many
    /// threads) does not leave a module root installed for unrelated cells.
    fn clear_session() {
        install_local_session(LocalInsecureLinks::from_local_flag(false), None);
    }

    fn try_basis(basis: &Path, dest_dir: &Path, trust: BasisTrust) -> bool {
        let entry = FileEntry::new_file(PathBuf::from("payload.bin"), PAYLOAD.len() as u64, 0o644);
        let reference = ReferenceDirectory::new(ReferenceDirectoryKind::Copy, basis.to_path_buf());
        let metadata_opts = MetadataOptions::default();
        let mut metadata_errors = Vec::new();

        try_reference_dest(
            &entry,
            &crate::receiver::altdest_copy::plain_target(dest_dir),
            std::slice::from_ref(&reference),
            false,
            true,
            None,
            ModifyWindow::from_secs(0),
            &metadata_opts,
            &mut metadata_errors,
            None,
            None,
            trust,
            &mut Vec::new(),
        ) != crate::receiver::quick_check::ReferenceOutcome::Unmatched
    }

    /// THE FIX: a non-chrooted daemon receiver must not reach a basis whose
    /// parent component leaves the module. Asserted on the OBSERVED outcome -
    /// the basis is not consumed and nothing is written to the destination -
    /// not on any message.
    #[test]
    fn a_daemon_refuses_a_basis_whose_parent_escapes_the_module() {
        let (_tmp, module_root, dest_dir) = serve_module_with_an_escaping_symlink();

        let handled = try_basis(
            &module_root.join("escape"),
            &dest_dir,
            BasisTrust::for_receiver(true, false),
        );

        clear_session();

        assert!(
            !handled,
            "an escaping basis must look absent so the file transfers normally"
        );
        assert!(
            !dest_dir.join("payload.bin").exists(),
            "nothing may be copied through a basis parent that leaves the module"
        );
    }

    /// Non-vacuity, and the reason arm 2 exists at all: on the SAME fixture the
    /// non-daemon arm FOLLOWS the escaping link, because the ownership rule
    /// trusts a symlink this uid owns. So the refusal above comes from the
    /// module-root judgement and from nothing else - and the previous
    /// `PlainStat` routing, which followed it via the kernel, was worse still.
    #[test]
    fn the_non_daemon_arm_still_follows_the_same_self_owned_link() {
        let (_tmp, module_root, dest_dir) = serve_module_with_an_escaping_symlink();

        let handled = try_basis(
            &module_root.join("escape"),
            &dest_dir,
            BasisTrust::for_receiver(false, false),
        );

        clear_session();

        assert!(
            handled,
            "the ownership walk alone trusts a self-owned symlink; arm 2's \
             module-root judgement is what refuses it"
        );
    }

    /// Non-vacuity: the confined arm is not "refuse everything". An absolute
    /// basis that stays INSIDE the module is still consumed, byte for byte.
    #[test]
    fn a_daemon_still_consumes_a_basis_inside_the_module() {
        let (_tmp, module_root, dest_dir) = serve_module_with_an_escaping_symlink();

        let inside = module_root.join("inside");
        fs::create_dir_all(&inside).expect("create in-module basis dir");
        fs::write(inside.join("payload.bin"), PAYLOAD).expect("write in-module basis");

        let handled = try_basis(&inside, &dest_dir, BasisTrust::for_receiver(true, false));

        clear_session();

        assert!(handled, "an in-module basis must still match");
        assert_eq!(
            fs::read(dest_dir.join("payload.bin")).expect("dest file"),
            PAYLOAD
        );
    }

    /// A CHROOTED daemon keeps upstream's fall-through on the same fixture:
    /// arm 2 is guarded by `!am_chrooted`. Pins that `am_chrooted` is a real
    /// input and not decoration.
    #[test]
    fn a_chrooted_daemon_keeps_the_fall_through_on_the_same_fixture() {
        let (_tmp, module_root, dest_dir) = serve_module_with_an_escaping_symlink();

        let handled = try_basis(
            &module_root.join("escape"),
            &dest_dir,
            BasisTrust::for_receiver(true, true),
        );

        clear_session();

        assert!(
            handled,
            "upstream's `!am_chrooted` guard leaves a chrooted daemon on the \
             plain link_stat fall-through"
        );
    }
}

/// Regression tests pinning the `--update` (`-u`) same-type skip guard.
///
/// upstream: generator.c:2176-2179 - the "newer dest -> skip" logic is guarded by
/// `stype == ftype`, so a newer destination only suppresses the transfer when
/// it is the SAME file type as the source. A type mismatch (e.g. a newer dest
/// symlink over a source regular file) always transfers regardless of mtime.
/// These tests encode WHY: without the guard, `-u` silently kept a stale
/// symlink and dropped the source's real content.
#[cfg(unix)]
#[cfg(test)]
mod update_type_guard_tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use protocol::flist::FileEntry;

    use super::dest_type_matches_source;

    /// A source regular file over a destination symlink is a type MISMATCH, so
    /// the `-u` skip must not fire (upstream `stype != ftype`): transfer wins.
    #[test]
    fn regular_source_over_symlink_dest_is_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("item");
        let target = dir.path().join("target.bin");
        fs::write(&target, b"target payload").expect("write target");
        symlink(&target, &dest).expect("create dest symlink");

        let entry = FileEntry::new_file("item".into(), 42, 0o644);
        assert!(
            !dest_type_matches_source(&dest, &entry),
            "dest symlink vs source regular file must be a type mismatch"
        );
    }

    /// A source regular file over a destination regular file is the SAME type,
    /// so the guard permits the `-u` newer-dest skip (upstream `stype ==
    /// ftype`): mtime alone then decides.
    #[test]
    fn regular_source_over_regular_dest_matches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("item");
        fs::write(&dest, b"dest payload").expect("write dest");

        let entry = FileEntry::new_file("item".into(), 42, 0o644);
        assert!(
            dest_type_matches_source(&dest, &entry),
            "dest regular vs source regular must match so mtime can skip"
        );
    }

    /// The destination is inspected with lstat: a symlink pointing at a regular
    /// file is still classified as a symlink, not its target's type.
    #[test]
    fn symlink_dest_is_not_followed_for_type() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("item");
        let target = dir.path().join("real.bin");
        fs::write(&target, b"real payload").expect("write target");
        symlink(&target, &dest).expect("create dest symlink");

        // Source is also a symlink -> same type, guard matches.
        let sym_entry = FileEntry::new_symlink("item".into(), 0o777, target);
        assert!(
            dest_type_matches_source(&dest, &sym_entry),
            "symlink dest vs symlink source must match (lstat, not followed)"
        );
    }

    /// A vanished destination yields no lstat, which upstream treats as
    /// `statret != 0` -> never the same-type skip.
    #[test]
    fn missing_dest_is_not_a_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("does-not-exist");

        let entry = FileEntry::new_file("does-not-exist".into(), 42, 0o644);
        assert!(
            !dest_type_matches_source(&dest, &entry),
            "missing dest must not count as a same-type match"
        );
    }
}

/// Regression tests pinning `--modify-window` in the receiver quick-check.
///
/// upstream: generator.c:quick_check_ok() consults `mtime_differs()` ->
/// `util1.c:1744 same_time()` for EVERY transfer, so a remote/daemon pull or
/// push must tolerate `--modify-window` seconds of whole-second mtime drift
/// exactly like the local-copy path. Without threading the window into the
/// receiver, a content-identical file whose mtime differs by <= window is
/// needlessly re-transferred.
#[cfg(unix)]
#[cfg(test)]
mod modify_window_tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    use filetime::FileTime;
    use protocol::flist::FileEntry;
    use test_support::file_times::set_file_mtime;

    use super::{ModifyWindow, quick_check_matches};

    /// Builds a dest file at `dest_secs` and a source entry claiming `src_secs`,
    /// both the same size, then runs the quick-check with `ignore_times=false`,
    /// `size_only=false`, no checksum, at the given `window`.
    fn run_window(src_secs: i64, dest_secs: i64, window: ModifyWindow) -> bool {
        run_window_nsec(src_secs, 0, dest_secs, 0, window)
    }

    /// Like [`run_window`] but with explicit nanosecond components, so the
    /// negative-window (nanosecond-exact) path can be exercised.
    fn run_window_nsec(
        src_secs: i64,
        src_nsec: u32,
        dest_secs: i64,
        dest_nsec: u32,
        window: ModifyWindow,
    ) -> bool {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest_path = dir.path().join("payload.bin");
        let payload = b"identical content";
        fs::write(&dest_path, payload).expect("write dest");
        set_file_mtime(&dest_path, FileTime::from_unix_time(dest_secs, dest_nsec))
            .expect("set dest mtime");

        // Read back the on-disk mtime so the assertion reflects what the
        // filesystem actually stored (the quick-check reads dest_meta.mtime()).
        let dest_meta = fs::metadata(&dest_path).expect("dest meta");
        assert_eq!(
            dest_meta.mtime(),
            dest_secs,
            "dest mtime not set as expected"
        );

        let mut entry = FileEntry::new_file("payload.bin".into(), payload.len() as u64, 0o644);
        entry.set_mtime(src_secs, src_nsec);

        quick_check_matches(
            &entry,
            &dest_path,
            &fast_io::EntryMetadata::from(dest_meta),
            false,
            false,
            None,
            window,
        )
    }

    /// A destination whose mtime is within `--modify-window=2` of the source
    /// (2s apart) is treated as up-to-date and SKIPPED, mirroring same_time()'s
    /// symmetric whole-second tolerance. This is the network-receiver bug fix:
    /// previously the exact `==` compare re-transferred it.
    #[test]
    fn within_window_two_is_skipped() {
        let base = 1_700_000_000;
        // Both directions of drift must skip (same_time is symmetric).
        assert!(
            run_window(base, base + 2, ModifyWindow::from_secs(2)),
            "dest +2s within window must skip"
        );
        assert!(
            run_window(base, base - 2, ModifyWindow::from_secs(2)),
            "dest -2s within window must skip"
        );
        assert!(
            run_window(base, base + 1, ModifyWindow::from_secs(2)),
            "dest +1s within window must skip"
        );
    }

    /// A destination 3s away from the source exceeds `--modify-window=2`, so
    /// same_time() reports the files as different and the receiver transfers.
    #[test]
    fn beyond_window_two_is_transferred() {
        let base = 1_700_000_000;
        assert!(
            !run_window(base, base + 3, ModifyWindow::from_secs(2)),
            "dest +3s beyond window must transfer"
        );
        assert!(
            !run_window(base, base - 3, ModifyWindow::from_secs(2)),
            "dest -3s beyond window must transfer"
        );
    }

    /// With `--modify-window=0` the quick-check requires exact whole-second
    /// equality (same_time() reduces to `f1_sec == f2_sec`): equal mtimes skip,
    /// a one-second delta re-transfers.
    #[test]
    fn zero_window_requires_exact_seconds() {
        let base = 1_700_000_000;
        assert!(
            run_window(base, base, ModifyWindow::from_secs(0)),
            "equal mtimes at window 0 must skip"
        );
        assert!(
            !run_window(base, base + 1, ModifyWindow::from_secs(0)),
            "1s delta at window 0 must transfer"
        );
    }

    /// With `--modify-window=-1` the quick-check requires nanosecond-exact
    /// equality (upstream `modify_window < 0`, util1.c:1748): two files sharing
    /// a whole second but differing in the sub-second component are DIFFERENT
    /// and must be transferred, whereas any non-negative window skips them.
    #[test]
    fn negative_window_requires_nanosecond_exactness() {
        let base = 1_700_000_000;
        let exact = ModifyWindow::from_secs(-1);
        // Same second, differing nanoseconds -> transfer under nsec-exact mode.
        assert!(
            !run_window_nsec(base, 500_000_000, base, 0, exact),
            "sub-second mtime drift must transfer at window -1"
        );
        // Identical seconds and nanoseconds -> still skipped.
        assert!(
            run_window_nsec(base, 0, base, 0, exact),
            "identical mtimes must skip even at window -1"
        );
        // A zero window ignores the same sub-second drift and skips, proving the
        // negative window is what makes the difference observable.
        assert!(
            run_window_nsec(base, 500_000_000, base, 0, ModifyWindow::from_secs(0)),
            "sub-second drift is ignored at window 0"
        );
    }
}

/// Regression tests pinning `--modify-window` in the `--update` (`-u`) skip on
/// the remote/daemon receiver path.
///
/// upstream: generator.c:2176-2179 - the "%s is newer" skip is guarded by
/// `file->modtime - sx.st.st_mtime < modify_window` (source mtime minus dest
/// mtime, strict `<`). With `--modify-window` the destination is still treated
/// as newer (and the transfer skipped) even when its whole-second mtime is up to
/// `window - 1` seconds *older* than the source.
///
/// These tests encode WHY: coarse-granularity filesystems (FAT rounds mtimes to
/// 2-second boundaries, and cross-filesystem copies routinely truncate the
/// sub-second component) make a byte-identical file's recorded mtime drift by a
/// second or two from the source. Without the window, `--update` would keep
/// re-sending such a file forever; with it the drift is tolerated. Before this
/// fix the remote/daemon receiver used a strict `dest > source` compare that
/// ignored the window entirely, diverging from both upstream and oc's own
/// local-copy path (`comparison.rs::destination_is_newer`).
#[cfg(unix)]
#[cfg(test)]
mod update_modify_window_tests {
    use std::fs;

    use filetime::FileTime;
    use protocol::flist::FileEntry;
    use test_support::file_times::set_file_mtime;

    use super::{ModifyWindow, dest_mtime_newer};

    /// Builds a same-sized dest at `dest_secs` and a source entry at `src_secs`,
    /// then runs the `--update` newer-dest gate at the given `window`. Returns
    /// `true` when the destination counts as newer (the `-u` skip fires).
    fn skips(src_secs: i64, dest_secs: i64, window: ModifyWindow) -> bool {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest_path = dir.path().join("payload.bin");
        fs::write(&dest_path, b"content").expect("write dest");
        set_file_mtime(&dest_path, FileTime::from_unix_time(dest_secs, 0)).expect("set dest mtime");
        let dest_meta = fs::metadata(&dest_path).expect("dest meta");

        let mut entry = FileEntry::new_file("payload.bin".into(), b"content".len() as u64, 0o644);
        entry.set_mtime(src_secs, 0);

        dest_mtime_newer(&fast_io::EntryMetadata::from(dest_meta), &entry, window)
    }

    /// With `--modify-window=0` the gate is the strict upstream default: the
    /// destination must be at least one whole second newer than the source to
    /// skip, and a source that is newer always transfers.
    #[test]
    fn window_zero_is_strict() {
        let base = 1_700_000_000;
        let zero = ModifyWindow::from_secs(0);
        assert!(skips(base, base + 1, zero), "dest 1s newer -> -u skips");
        assert!(!skips(base, base, zero), "equal mtimes -> transfer");
        assert!(
            !skips(base + 1, base, zero),
            "source 1s newer than dest -> transfer (dest is not newer)"
        );
    }

    /// The core fix: a source that is slightly newer than a within-window
    /// destination is still SKIPPED, so a file that only drifted by the
    /// filesystem's timestamp granularity is not needlessly re-sent. At
    /// `window=0` the very same pair transfers, proving the window is what
    /// changes the outcome (and that the remote path now honours it).
    #[test]
    fn source_within_window_is_skipped() {
        let base = 1_700_000_000;
        // Source 1s newer than dest: transfers strictly, skips at window >= 2.
        assert!(
            !skips(base + 1, base, ModifyWindow::from_secs(0)),
            "strict mode re-sends the 1s-drifted file"
        );
        assert!(
            skips(base + 1, base, ModifyWindow::from_secs(2)),
            "within a 2s window the 1s-newer source is treated as up-to-date -> skip"
        );
        // A dest that is itself newer stays skipped regardless of window.
        assert!(
            skips(base, base + 1, ModifyWindow::from_secs(2)),
            "dest 1s newer than source -> skip"
        );
    }

    /// The boundary is strict `<`, mirroring upstream's `< modify_window` (not
    /// `<=`): a source exactly `window` seconds newer than the destination
    /// transfers, while one second less skips.
    #[test]
    fn boundary_is_strict_less_than() {
        let base = 1_700_000_000;
        assert!(
            !skips(base + 2, base, ModifyWindow::from_secs(2)),
            "source exactly window (2s) newer -> transfer, not skip"
        );
        assert!(
            skips(base + 1, base, ModifyWindow::from_secs(2)),
            "source 1s newer, inside a 2s window -> skip"
        );
    }
}

/// Regression tests pinning upstream's `try_dests_reg` match-level matrix for
/// regular files (`generator.c:1073-1198`).
///
/// The core data-integrity invariant: `--link-dest` may only hard-link a basis
/// file when EVERY preserved attribute matches (match_level 3). When the content
/// matches but an attribute differs (match_level 2), upstream copies the basis
/// into the destination via `copy_altdest_file` rather than hard-linking, so it
/// never mutates the shared read-only reference inode. `--compare-dest`
/// similarly only treats a basis as up-to-date at level 3; at level 2 it copies
/// the file in so the destination is not left absent. These tests encode WHY:
/// a naive "hard-link on any quick-check match" corrupts the reference tree's
/// attributes through the shared inode, and a naive "compare-dest skips on any
/// match" silently drops attrs-differing files from the destination.
#[cfg(unix)]
#[cfg(test)]
mod alt_dest_match_level_tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use filetime::FileTime;
    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;
    use test_support::file_times::set_file_mtime;

    use super::{BasisTrust, ModifyWindow, try_reference_dest};
    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};

    /// A fixed mtime shared by basis files and source entries so the quick-check
    /// mtime comparison passes; level differences come from perms, not time,
    /// unless a test opts into `size_only`.
    const MTIME: i64 = 1_700_000_000;

    /// Writes a basis file with explicit content, permissions, and mtime.
    fn write_basis(dir: &Path, name: &str, content: &[u8], mode: u32, mtime: i64) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).expect("write basis file");
        fs::set_permissions(&path, PermissionsExt::from_mode(mode)).expect("chmod basis");
        set_file_mtime(&path, FileTime::from_unix_time(mtime, 0)).expect("set basis mtime");
        path
    }

    /// Builds a source entry with a matching size, perms, and mtime.
    fn source_entry(name: &str, size: u64, mode: u32, mtime: i64) -> FileEntry {
        let mut entry = FileEntry::new_file(PathBuf::from(name), size, mode);
        entry.set_mtime(mtime, 0);
        entry
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        entry: &FileEntry,
        dest_dir: &Path,
        refs: &[ReferenceDirectory],
        ignore_times: bool,
        size_only: bool,
    ) -> bool {
        let opts = MetadataOptions::default();
        let mut errs = Vec::new();
        try_reference_dest(
            entry,
            &crate::receiver::altdest_copy::plain_target(dest_dir),
            refs,
            ignore_times,
            size_only,
            None,
            ModifyWindow::from_secs(0),
            &opts,
            &mut errs,
            None,
            None,
            BasisTrust::LocalReceiver,
            &mut Vec::new(),
        ) != crate::receiver::quick_check::ReferenceOutcome::Unmatched
    }

    fn nlink(path: &Path) -> u64 {
        fs::symlink_metadata(path).expect("stat").nlink()
    }

    fn ino(path: &Path) -> u64 {
        fs::symlink_metadata(path).expect("stat").ino()
    }

    /// (a) `--link-dest` at match_level 2 (content matches, mtime differs under
    /// `--size-only`) must COPY the basis into the destination, NOT hard-link it.
    /// Hard-linking would then apply the source's mtime onto the shared reference
    /// inode, corrupting the read-only `--link-dest` tree. The reference file's
    /// link count must stay 1 and the destination must be a distinct inode.
    #[test]
    fn link_dest_level2_copies_and_leaves_reference_inode_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_dir = tmp.path().join("link");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&ref_dir).expect("mk ref");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        // Basis and source share size + content, but the source claims a newer
        // mtime. Under --size-only the quick-check passes on size alone, so this
        // is a match_level 2 (content matches, attrs differ) case.
        let ref_path = write_basis(&ref_dir, "payload.bin", b"hello", 0o644, MTIME);
        let entry = source_entry("payload.bin", 5, 0o644, MTIME + 10_000);

        let refs = [ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            ref_dir,
        )];

        let handled = run(&entry, &dest_dir, &refs, false, true);
        let dest_path = dest_dir.join("payload.bin");

        assert!(handled, "a matching basis must be handled locally");
        assert!(dest_path.exists(), "level-2 link-dest must copy into dest");
        assert_eq!(fs::read(&dest_path).expect("dest"), b"hello");
        assert_eq!(
            nlink(&ref_path),
            1,
            "reference inode must NOT be hard-linked at level 2 (no shared inode)"
        );
        assert_ne!(
            ino(&dest_path),
            ino(&ref_path),
            "level-2 dest must be an independent inode, not the reference's"
        );
    }

    /// (b) `--link-dest` at match_level 3 (fully identical: content, perms, and
    /// mtime all match) must hard-link. The reference inode's link count rises to
    /// 2 and the destination shares its inode - the space-saving contract of
    /// `--link-dest`.
    #[test]
    fn link_dest_level3_hard_links_shared_inode() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_dir = tmp.path().join("link");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&ref_dir).expect("mk ref");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        let ref_path = write_basis(&ref_dir, "payload.bin", b"world", 0o644, MTIME);
        let entry = source_entry("payload.bin", 5, 0o644, MTIME);

        let refs = [ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            ref_dir,
        )];

        let handled = run(&entry, &dest_dir, &refs, false, false);
        let dest_path = dest_dir.join("payload.bin");

        assert!(handled, "identical basis must be handled locally");
        assert_eq!(
            nlink(&ref_path),
            2,
            "level-3 link-dest must hard-link (reference link count == 2)"
        );
        assert_eq!(
            ino(&dest_path),
            ino(&ref_path),
            "hard-linked dest must share the reference inode"
        );
    }

    /// `-U --link-dest` on a basis that differs from the source only in atime
    /// must still hard-link. upstream: generator.c:511-552 unchanged_attrs()
    /// compares mtime, perms, ownership, ACLs and xattrs but never atime, so the
    /// basis reaches match_level 3 (generator.c:1096). Treating atime as an
    /// attribute demotes it to level 2 and copies, wasting the space
    /// `--link-dest` exists to save.
    #[test]
    fn link_dest_atime_only_difference_still_hard_links() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_dir = tmp.path().join("link");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&ref_dir).expect("mk ref");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        let ref_path = write_basis(&ref_dir, "payload.bin", b"atime", 0o644, MTIME);
        test_support::file_times::set_file_atime(
            &ref_path,
            FileTime::from_unix_time(MTIME - 100, 0),
        )
        .expect("set basis atime");
        let mut entry = source_entry("payload.bin", 5, 0o644, MTIME);
        entry.set_atime(MTIME);

        let refs = [ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            ref_dir,
        )];
        let opts = MetadataOptions::default().preserve_atimes(true);
        let handled = try_reference_dest(
            &entry,
            &crate::receiver::altdest_copy::plain_target(&dest_dir),
            &refs,
            false,
            false,
            None,
            ModifyWindow::from_secs(0),
            &opts,
            &mut Vec::new(),
            None,
            None,
            BasisTrust::LocalReceiver,
            &mut Vec::new(),
        ) != crate::receiver::quick_check::ReferenceOutcome::Unmatched;

        assert!(handled, "identical basis must be handled locally");
        assert_eq!(
            ino(&dest_dir.join("payload.bin")),
            ino(&ref_path),
            "an atime-only difference must not demote the basis below level 3"
        );
    }

    /// (c) `--compare-dest` at match_level 2 (content matches, perms differ) must
    /// COPY the basis into the destination so the file is PRESENT there with the
    /// source's attributes. Skipping (as a naive "any match" would) leaves the
    /// destination missing a file the user expects to receive.
    #[test]
    fn compare_dest_level2_copies_into_destination() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_dir = tmp.path().join("compare");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&ref_dir).expect("mk ref");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        // Same content + mtime (quick-check passes) but a differing mode makes
        // this match_level 2.
        write_basis(&ref_dir, "payload.bin", b"abc", 0o600, MTIME);
        let entry = source_entry("payload.bin", 3, 0o644, MTIME);

        let refs = [ReferenceDirectory::new(
            ReferenceDirectoryKind::Compare,
            ref_dir,
        )];

        let handled = run(&entry, &dest_dir, &refs, false, false);
        let dest_path = dest_dir.join("payload.bin");

        assert!(handled, "level-2 compare-dest must handle the file locally");
        assert!(
            dest_path.exists(),
            "level-2 compare-dest must copy the file into the destination"
        );
        assert_eq!(fs::read(&dest_path).expect("dest"), b"abc");
    }

    /// (d) `--compare-dest` at match_level 3 (fully identical) must SKIP: the
    /// file is already correct in the reference tree, so upstream writes nothing
    /// to the destination. The destination file must be absent.
    #[test]
    fn compare_dest_level3_skips_and_leaves_destination_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ref_dir = tmp.path().join("compare");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&ref_dir).expect("mk ref");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        write_basis(&ref_dir, "payload.bin", b"abc", 0o644, MTIME);
        let entry = source_entry("payload.bin", 3, 0o644, MTIME);

        let refs = [ReferenceDirectory::new(
            ReferenceDirectoryKind::Compare,
            ref_dir,
        )];

        let handled = run(&entry, &dest_dir, &refs, false, false);
        let dest_path = dest_dir.join("payload.bin");

        assert!(
            handled,
            "an up-to-date compare-dest match must suppress the transfer"
        );
        assert!(
            !dest_path.exists(),
            "level-3 compare-dest must NOT create the destination file"
        );
    }

    /// (e) With two `--link-dest` directories where the EARLIER one is only a
    /// quick-check match (level 2, perms differ) and the LATER one is fully
    /// identical (level 3), upstream's `best_match` scan keeps the strongest
    /// match and picks the later, level-3 directory. The later reference is
    /// hard-linked (link count 2) while the earlier reference is untouched
    /// (link count 1).
    #[test]
    fn best_match_prefers_later_level3_over_earlier_level2() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let early = tmp.path().join("early");
        let late = tmp.path().join("late");
        let dest_dir = tmp.path().join("dest");
        fs::create_dir_all(&early).expect("mk early");
        fs::create_dir_all(&late).expect("mk late");
        fs::create_dir_all(&dest_dir).expect("mk dest");

        // Earlier dir: content matches but perms differ -> level 2.
        let early_path = write_basis(&early, "payload.bin", b"same", 0o600, MTIME);
        // Later dir: content, perms, and mtime all match -> level 3.
        let late_path = write_basis(&late, "payload.bin", b"same", 0o644, MTIME);
        let entry = source_entry("payload.bin", 4, 0o644, MTIME);

        let refs = [
            ReferenceDirectory::new(ReferenceDirectoryKind::Link, early),
            ReferenceDirectory::new(ReferenceDirectoryKind::Link, late),
        ];

        let handled = run(&entry, &dest_dir, &refs, false, false);
        let dest_path = dest_dir.join("payload.bin");

        assert!(handled, "a level-3 basis in a later dir must be handled");
        assert_eq!(
            nlink(&late_path),
            2,
            "the later level-3 reference must be the one hard-linked"
        );
        assert_eq!(
            ino(&dest_path),
            ino(&late_path),
            "dest must share the later (level-3) reference inode"
        );
        assert_eq!(
            nlink(&early_path),
            1,
            "the earlier level-2 reference must be left untouched"
        );
    }
}

/// Regression tests pinning upstream's `try_dests_non` alternate-basis matrix
/// for non-regular files - symlinks, fifos/sockets, and devices
/// (`generator.c:1205-1316`).
///
/// The core fidelity invariant: alt-dest applies to non-regular files too, not
/// just regular files. Upstream `try_dests_non` is called for symlinks
/// (generator.c:1979), devices, and specials (generator.c:2065). Only a full
/// match_level-3 basis (identity plus every preserved attribute equal) changes
/// what reaches disk:
///
/// - `--compare-dest` identical basis: the destination node is NOT created (the
///   reference tree already holds it).
/// - `--link-dest` identical basis: the node is hard-linked from the basis
///   (shared inode) rather than materialised fresh.
/// - `--copy-dest`, a differing basis, or an attrs-only mismatch: the node is
///   materialised from the flist entry exactly as without a basis.
///
/// These tests encode WHY: before this path, oc dropped alt-dest for every
/// non-regular file, so a `--compare-dest` run needlessly recreated identical
/// symlinks/fifos in the destination and `--link-dest` never shared their
/// inodes, diverging from upstream over both local and remote transports.
#[cfg(unix)]
#[cfg(test)]
mod non_regular_alt_dest_tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::{Path, PathBuf};

    use filetime::FileTime;
    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;
    use test_support::file_times::set_symlink_file_times;

    use super::{NonRegularBasis, try_reference_dest_non};
    use crate::config::{ReferenceDirectory, ReferenceDirectoryKind};

    fn refs(kind: ReferenceDirectoryKind, dir: &Path) -> Vec<ReferenceDirectory> {
        vec![ReferenceDirectory::new(kind, dir.to_path_buf())]
    }

    /// Options that preserve no attributes, so `metadata_unchanged` is always
    /// true and the match_level is driven purely by the per-type identity test
    /// (link target / node kind / rdev). This isolates the identity behaviour
    /// tested in cases (a)-(d) from the separate attribute-level gate, which the
    /// `compare_dest_attr_mismatch_does_not_skip` test covers on its own.
    fn identity_only_opts() -> MetadataOptions {
        MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_times(false)
    }

    fn ino(path: &Path) -> u64 {
        fs::symlink_metadata(path).expect("stat").ino()
    }

    /// Builds a `(basis_dir, dest_dir)` pair under a fresh tempdir.
    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let basis = tmp.path().join("basis");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(&basis).expect("mk basis");
        fs::create_dir_all(&dest).expect("mk dest");
        (tmp, basis, dest)
    }

    /// (a) `--compare-dest` with an identical symlink in the basis leaves the
    /// destination absent (upstream `try_dests_non` returns -2 and the caller
    /// `goto cleanup`s). The node must NOT be created in the destination.
    #[test]
    fn compare_dest_identical_symlink_skips_creation() {
        let (_tmp, basis, dest) = dirs();
        symlink("target", basis.join("link")).expect("basis symlink");
        let entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Compare, &basis),
            &NonRegularBasis::Symlink {
                target: Path::new("target"),
            },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        assert!(handled, "identical compare-dest symlink must be handled");
        assert!(
            !dest.join("link").exists(),
            "compare-dest must leave the destination symlink absent"
        );
    }

    /// (b) `--copy-dest` never skips a non-regular file: there is no byte
    /// payload to copy, so upstream falls through to `atomic_create`. The
    /// function reports "not handled" so the caller materialises the node from
    /// the flist entry (the same as with no basis).
    #[test]
    fn copy_dest_identical_symlink_is_not_handled() {
        let (_tmp, basis, dest) = dirs();
        symlink("target", basis.join("link")).expect("basis symlink");
        let entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Copy, &basis),
            &NonRegularBasis::Symlink {
                target: Path::new("target"),
            },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        assert!(
            !handled,
            "copy-dest must not skip; the caller creates the node"
        );
    }

    /// (c) `--link-dest` with an identical symlink hard-links the basis link
    /// into the destination (upstream `do_link_at`, `CAN_HARDLINK_SYMLINK`).
    /// The destination link must share the basis inode, and be the symlink
    /// itself - not a hard link to the symlink's target.
    #[test]
    fn link_dest_identical_symlink_hard_links_shared_inode() {
        let (_tmp, basis, dest) = dirs();
        let basis_link = basis.join("link");
        symlink("target", &basis_link).expect("basis symlink");
        let entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Link, &basis),
            &NonRegularBasis::Symlink {
                target: Path::new("target"),
            },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        let dest_link = dest.join("link");
        assert!(handled, "identical link-dest symlink must be handled");
        assert!(
            fs::symlink_metadata(&dest_link)
                .expect("dest stat")
                .file_type()
                .is_symlink(),
            "the hard link must be to the symlink itself, not its target"
        );
        assert_eq!(
            ino(&dest_link),
            ino(&basis_link),
            "link-dest must hard-link the basis symlink (shared inode)"
        );
    }

    /// (c, special) `--link-dest` with an identical fifo hard-links the basis
    /// node (upstream `CAN_HARDLINK_SPECIAL`). fifos need no privilege to
    /// create, so this exercises the specials path without root.
    #[test]
    fn link_dest_identical_fifo_hard_links_shared_inode() {
        let (_tmp, basis, dest) = dirs();
        let basis_fifo = basis.join("pipe");
        metadata::create_fifo_node_from_parts(&basis_fifo, 0o644, false, false)
            .expect("basis fifo");
        let entry = FileEntry::new_fifo("pipe".into(), 0o644);

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Link, &basis),
            &NonRegularBasis::Special { is_socket: false },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        let dest_fifo = dest.join("pipe");
        assert!(handled, "identical link-dest fifo must be handled");
        assert_eq!(
            ino(&dest_fifo),
            ino(&basis_fifo),
            "link-dest must hard-link the basis fifo (shared inode)"
        );
    }

    /// (d) A basis symlink whose target differs is not a match: upstream reaches
    /// only match_level 1 (`quick_check_ok` fails), so no skip or hard-link
    /// occurs and the caller creates the node normally.
    #[test]
    fn differing_symlink_target_is_not_matched() {
        let (_tmp, basis, dest) = dirs();
        symlink("OTHER", basis.join("link")).expect("basis symlink");
        // The source link points elsewhere than the basis link.
        let entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Compare, &basis),
            &NonRegularBasis::Symlink {
                target: Path::new("target"),
            },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        assert!(
            !handled,
            "a differing symlink target must not match (caller creates it)"
        );
        assert!(
            !dest.join("link").exists(),
            "a non-match must not touch the destination"
        );
    }

    /// (d, special) A socket source over a fifo basis is a type mismatch:
    /// upstream's `quick_check_ok(FT_SPECIAL)` distinguishes the S_IFMT bits, so
    /// they never match even though both collapse to FT_SPECIAL.
    #[test]
    fn socket_source_over_fifo_basis_is_not_matched() {
        let (_tmp, basis, dest) = dirs();
        metadata::create_fifo_node_from_parts(&basis.join("node"), 0o644, false, false)
            .expect("basis fifo");
        let entry = FileEntry::new_socket("node".into(), 0o644);

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Compare, &basis),
            &NonRegularBasis::Special { is_socket: true },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );

        assert!(!handled, "a socket source must not match a fifo basis");
    }

    /// A `--compare-dest` symlink whose target matches but whose mtime differs
    /// (with `--times`) is only match_level 2, so upstream does NOT skip - the
    /// destination node is created from the flist entry. This encodes WHY the
    /// compare-dest skip requires a full attribute match (match_level 3), not
    /// merely an identity match.
    #[test]
    fn compare_dest_attr_mismatch_does_not_skip() {
        let (_tmp, basis, dest) = dirs();
        let basis_link = basis.join("link");
        symlink("target", &basis_link).expect("basis symlink");
        // Backdate the basis link's mtime so it differs from the entry's.
        set_symlink_file_times(
            &basis_link,
            FileTime::from_unix_time(1_600_000_000, 0),
            FileTime::from_unix_time(1_600_000_000, 0),
        )
        .expect("set basis symlink times");

        let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());
        entry.set_mtime(1_700_000_000, 0);

        let opts = MetadataOptions::new().preserve_times(true);
        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Compare, &basis),
            &NonRegularBasis::Symlink {
                target: Path::new("target"),
            },
            &opts,
            metadata::ModifyWindow::from_secs(0),
        );

        assert!(
            !handled,
            "an attrs-only (mtime) mismatch is match_level 2; compare-dest must not skip"
        );
    }

    /// Root-gated: `--link-dest` with an identical character device hard-links
    /// the basis node (upstream `CAN_HARDLINK_SPECIAL`), and a differing rdev
    /// does not match. Creating a device node requires `CAP_MKNOD`, so the test
    /// is skipped when not run as root.
    #[test]
    fn link_dest_identical_device_hard_links_shared_inode() {
        if !metadata::am_root() {
            return;
        }
        let (_tmp, basis, dest) = dirs();
        let basis_dev = basis.join("dev");
        // /dev/null is char device 1:3 on Linux; any stable rdev works here.
        metadata::create_device_node_from_parts(&basis_dev, 0o644, false, 1, 3, false)
            .expect("basis device");
        let rdev = metadata::device_word(1, 3);
        let entry = FileEntry::new_char_device("dev".into(), 0o644, 1, 3);

        let handled = try_reference_dest_non(
            &entry,
            &dest,
            None,
            &refs(ReferenceDirectoryKind::Link, &basis),
            &NonRegularBasis::Device { rdev },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );
        let dest_dev = dest.join("dev");
        assert!(handled, "identical link-dest device must be handled");
        assert_eq!(
            ino(&dest_dev),
            ino(&basis_dev),
            "link-dest must hard-link the basis device (shared inode)"
        );

        // A differing rdev must not match: compare-dest with rdev 1:5.
        let (_tmp2, basis2, dest2) = dirs();
        metadata::create_device_node_from_parts(&basis2.join("dev"), 0o644, false, 1, 3, false)
            .expect("basis2 device");
        let entry2 = FileEntry::new_char_device("dev".into(), 0o644, 1, 5);
        let handled2 = try_reference_dest_non(
            &entry2,
            &dest2,
            None,
            &refs(ReferenceDirectoryKind::Compare, &basis2),
            &NonRegularBasis::Device {
                rdev: metadata::device_word(1, 5),
            },
            &identity_only_opts(),
            metadata::ModifyWindow::from_secs(0),
        );
        assert!(!handled2, "a differing device rdev must not match");
    }
}

#[cfg(all(feature = "acl", any(target_os = "linux", target_os = "macos")))]
#[cfg(test)]
mod altdest_acl_confinement_tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, RwLock};

    use protocol::acl::{AclCache, IdAccess, RsyncAcl};
    use protocol::flist::FileEntry;

    use super::apply_altdest_metadata;
    use crate::receiver::altdest_copy::plain_target;

    /// Applies an alt-dest entry's ACL to `root/sub/victim` after `sub` was
    /// swapped for a symlink to `outside`, the state a copy leaves when a peer
    /// flips the parent between the copy and the attribute step. Returns
    /// whether the outside file's ACL changed. `confine_root` is the root the
    /// ACL is pinned beneath; the unconfined run passes an unrelated directory,
    /// which `pin_destination` treats as "not beneath the root" (path-based).
    fn acl_reaches_outside(confine: bool) -> bool {
        let tmp = test_support::create_tempdir();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("root");
        let outside = base.join("outside");
        let elsewhere = base.join("elsewhere");
        for dir in [&root, &outside, &elsewhere] {
            std::fs::create_dir(dir).unwrap();
        }
        let victim = outside.join("victim");
        std::fs::write(&victim, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        let before = metadata::get_rsync_acl(&victim, 0o644, false);

        // A named-user entry, so the ACL is stored as a real ACL instead of
        // being folded into the mode bits.
        let mut acl = RsyncAcl::from_mode(0o640);
        acl.names.push(IdAccess::user(54_321, 0x04));
        let mut cache = AclCache::new();
        let ndx = cache.store_access(acl);
        let mut entry = FileEntry::new_file(PathBuf::from("sub/victim"), 7, 0o640);
        entry.set_acl_ndx(ndx);

        // ACLs alone, so a failing time or mode step cannot hide the ACL arm.
        let opts = metadata::MetadataOptions::new()
            .preserve_times(false)
            .preserve_permissions(false);
        let live = Arc::new(RwLock::new(cache));
        let mut errors = Vec::new();
        let mut xfer_errors = Vec::new();
        let confine_root: &Path = if confine { &root } else { &elsewhere };
        apply_altdest_metadata(
            &entry,
            &root.join("sub/victim"),
            None,
            &plain_target(confine_root),
            &opts,
            &mut errors,
            &mut xfer_errors,
            Some(&live),
            None,
        );
        metadata::get_rsync_acl(&victim, 0o644, false) != before
    }

    /// The alt-dest copy and link arm sets the ACL beneath the destination
    /// root, like every other receiver ACL site. The unconfined run is the
    /// control: it proves the fixture redirects a path-based apply, so a
    /// clean victim in the confined run is the pin refusing, not a no-op.
    /// upstream: rsync.c:582-597,800 - `xattr_refuse` skips set_acl_fdat().
    #[test]
    fn altdest_acl_is_not_applied_through_a_swapped_parent() {
        if !acl_reaches_outside(false) {
            eprintln!("skipping: the temp filesystem does not store POSIX ACLs");
            return;
        }
        assert!(
            !acl_reaches_outside(true),
            "the alt-dest arm applied the ACL outside the destination root through a swapped parent"
        );
    }
}
