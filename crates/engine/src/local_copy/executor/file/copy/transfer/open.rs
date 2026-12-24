//! Source file opening: symlink-race confinement plus optional `O_NOATIME`.
//!
//! Every content read goes through [`open_source_file`], which mirrors the
//! branch upstream's sender takes before reading a file:
//!
//! - **Default symlink handling** - no `-L` / `--copy-unsafe-links` / `-k`: the
//!   parent components are walked confined beneath the operand's transfer root
//!   and the leaf is opened `O_NOFOLLOW`. A directory flipped to a symlink
//!   pointing outside the source tree between scan and read cannot redirect the
//!   read, and a raced leaf symlink is refused. upstream: `sender.c:694-713`
//!   `sender_open_confined(NULL, fname, O_RDONLY)` - a NULL anchor means
//!   relative-to-cwd, and upstream chdirs to the transfer root, so the two
//!   anchors name the same directory.
//! - **A symlink-following mode** - `-L` / `--copy-unsafe-links` / `-k`: the
//!   legacy open, following the leaf, NOT confined. upstream: `sender.c:716`
//!   falls through to `do_open_checklinks(fname)`. Confining here would break
//!   the option outright: `--copy-unsafe-links` exists precisely to materialise
//!   links whose targets lie OUTSIDE the tree.
//!
//! The confined/copy-links pairing upstream also keeps (`sender.c:691`
//! `sender_open_copylinks_confined`) belongs to the DAEMON branch only, where
//! the anchor is the module root and leaving it is a module escape. The
//! non-daemon sender this module implements takes the plain
//! `do_open_checklinks` branch instead. `--insecure-links` joins the same
//! escape hatch upstream; oc does not implement that option yet.
//!
//! On Linux/Android, files are opened with `O_NOATIME` when requested to avoid
//! updating access times during transfers. This mirrors upstream rsync behavior
//! in `sender.c`. On other platforms, `O_NOATIME` is unavailable and the flag
//! is silently ignored.
//!
//! On macOS, large source files additionally receive an
//! `fcntl(fd, F_NOCACHE, 1)` advisory hint via `fast_io::apply_sequential_read_hint`.
//! This is the macOS analogue of Linux's `posix_fadvise(POSIX_FADV_DONTNEED)`:
//! the data is read once for a transfer and will not be revisited, so leaving
//! it in the unified buffer cache evicts unrelated hot pages.

use std::fs;
use std::io;
use std::path::Path;

use crate::local_copy::CopyContext;
#[cfg(unix)]
use crate::local_copy::executor::path_below_anchor;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[cfg(any(target_os = "linux", target_os = "android"))]
use fast_io::errno::{EACCES, EINVAL, ENOTSUP, EPERM, EROFS};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
use crate::local_copy::LocalCopyError;

#[cfg(test)]
static FSYNC_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);

impl CopyContext<'_> {
    /// Opens a source file's content under the current operand's resolver.
    ///
    /// A `--files-from` entry takes the ownership walk from the held base;
    /// every other operand takes [`open_source_file`]. upstream:
    /// `rsync-3.5.2/sender.c:700-701` routes a `files_from` open to
    /// `do_open_checklinks()`, whose `files_from` arm is
    /// `rsync-3.5.2/syscall.c:3691-3708`.
    pub(in crate::local_copy) fn open_source_content(&self, path: &Path) -> io::Result<fs::File> {
        #[cfg(unix)]
        if let Some(base) = self.files_from_base() {
            let file = base.open_read(path, self.open_noatime_enabled())?;
            apply_macos_read_hint(&file);
            return Ok(file);
        }
        if !self.follow_source_symlinks()
            && let Some(opened) = self.open_beneath_pinned_anchor(path)
        {
            let file = opened?;
            apply_macos_read_hint(&file);
            return Ok(file);
        }
        open_source_file(
            path,
            self.open_noatime_enabled(),
            self.source_anchor(),
            self.follow_source_symlinks(),
        )
    }
}

/// Turns a failed send-time open of `source` into the error the transfer
/// propagates, printing upstream's diagnostic first for anything but a vanish.
///
/// A missing file is left to the vanished-file arm, which reports it once. Any
/// other failure is reported here, so the error comes back marked as reported
/// and the run ends with the `RERR_PARTIAL` summary instead of repeating it.
///
/// upstream: sender.c:719-730 - ENOENT warns `file has vanished`; otherwise
/// `rsyserr(FERROR_XFER, errno, "send_files failed to open %s", full_fname(fname))`.
pub(in crate::local_copy) fn source_open_error(
    source: &Path,
    error: io::Error,
) -> crate::local_copy::LocalCopyError {
    if error.kind() == io::ErrorKind::NotFound {
        return crate::local_copy::LocalCopyError::io("copy file", source, error);
    }
    logging::escape::eprint_terminal_fmt(format_args!(
        "rsync: [sender] send_files failed to open {}: {}",
        crate::local_copy::executor::create_failure::full_fname(source),
        crate::local_copy::upstream_io_error(&error)
    ));
    crate::local_copy::LocalCopyError::io("copy file", source, error).reported()
}

/// Opens a source file for reading, optionally with `O_NOATIME`.
///
/// When `use_noatime` is true and the platform supports it, the file is opened
/// with `O_NOATIME` to preserve access timestamps. If the `O_NOATIME` open
/// fails with a permission-related error, falls back to a normal open.
///
/// On macOS the resulting handle additionally receives the sequential-read
/// advisory (`F_NOCACHE`) for files at or above
/// `fast_io::F_NOCACHE_THRESHOLD`. The handle is queried for its size via
/// `metadata()` so callers do not need to know it. The hint is best-effort:
/// filesystems that reject the flag silently fall back to cached I/O.
pub(in crate::local_copy) fn open_source_file(
    path: &Path,
    use_noatime: bool,
    anchor: Option<&Path>,
    follow_symlinks: bool,
) -> io::Result<fs::File> {
    let file = open_source_handle(path, use_noatime, anchor, follow_symlinks)?;
    apply_macos_read_hint(&file);
    Ok(file)
}

/// Opens the alternate-basis file a `--copy-dest` (or match-level-2
/// `--link-dest`) copy reads its data from.
///
/// The open keeps the rules `basis_stat` applied when the file was chosen:
/// beneath the parent that check walked (or through a fresh walk), leaf never
/// followed, whatever `-L` or `--open-noatime` say. upstream: `rsync-3.5.2/util1.c:414-428`
/// `copy_file()` - `owner_walk_parent()` then
/// `openat(dfd, leaf, O_RDONLY | O_NOFOLLOW)`, with no `O_NOATIME`.
pub(in crate::local_copy) fn open_alt_basis_source(
    source: &crate::local_copy::executor::AltCopySource,
) -> io::Result<fs::File> {
    let file = crate::local_copy::overrides::open_alt_basis(source)?;
    apply_macos_read_hint(&file);
    Ok(file)
}

/// Opens the source handle under the confinement and leaf policies, before the
/// platform read hint is applied.
#[cfg(unix)]
fn open_source_handle(
    path: &Path,
    use_noatime: bool,
    anchor: Option<&Path>,
    follow_symlinks: bool,
) -> io::Result<fs::File> {
    if follow_symlinks {
        // upstream: sender.c:716 - a symlink-following mode takes
        // do_open_checklinks, an unconfined open that follows the leaf.
        return open_plain(path, use_noatime);
    }
    if let Some(root) = anchor {
        return fast_io::open_source_confined(
            root,
            path_below_anchor(path, root)?,
            fast_io::LeafPolicy::Nofollow,
            use_noatime,
        );
    }
    // Every operand of a copy has an anchor (`source_confinement_anchor`), so
    // only an open that belongs to no operand comes here.
    open_source_nofollow_leaf(path, use_noatime)
}

/// Non-Unix: `O_NOFOLLOW` and the confined walk are Unix concepts, so the open
/// degrades to the plain read, matching the upstream limitation that its
/// `do_open_nofollow` guarantee is `O_NOFOLLOW`-platform only.
#[cfg(not(unix))]
fn open_source_handle(
    path: &Path,
    use_noatime: bool,
    _anchor: Option<&Path>,
    _follow_symlinks: bool,
) -> io::Result<fs::File> {
    open_plain(path, use_noatime)
}

/// Opens `path` with `O_NOFOLLOW` on the leaf, honouring `--open-noatime`.
///
/// upstream: `syscall.c:do_open_nofollow`.
#[cfg(unix)]
fn open_source_nofollow_leaf(path: &Path, use_noatime: bool) -> io::Result<fs::File> {
    let nofollow = fast_io::open_flags::O_NOFOLLOW | fast_io::open_flags::O_CLOEXEC;
    if use_noatime && let Some(extra) = noatime_flag() {
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(nofollow | extra);
        match options.open(path) {
            Ok(file) => return Ok(file),
            Err(error) if noatime_retryable(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(nofollow);
    options.open(path)
}

/// Opens `path` following symlinks, honouring `--open-noatime`.
fn open_plain(path: &Path, use_noatime: bool) -> io::Result<fs::File> {
    if use_noatime && let Some(file) = try_open_noatime(path)? {
        return Ok(file);
    }
    fs::File::open(path)
}

/// Returns `O_NOATIME` on Linux/Android, `None` where the flag is undefined.
#[cfg(any(target_os = "linux", target_os = "android"))]
const fn noatime_flag() -> Option<i32> {
    Some(fast_io::open_flags::O_NOATIME)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const fn noatime_flag() -> Option<i32> {
    None
}

/// Whether an `O_NOATIME` open failure should be retried without the flag.
#[cfg(unix)]
fn noatime_retryable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            fast_io::errno::EPERM
                | fast_io::errno::EACCES
                | fast_io::errno::EINVAL
                | fast_io::errno::ENOTSUP
                | fast_io::errno::EROFS
        )
    )
}

/// Applies the macOS `F_NOCACHE` advisory hint for sequential source reads.
///
/// Best-effort: errors are silently ignored. The hint is sized from the
/// file's own metadata, so only macOS, the one platform with the hint, pays
/// that fstat. Elsewhere it would be a second fstat per file: upstream's
/// sender makes one, on the opened source (`sender.c:738` `do_fstat`).
#[cfg(target_os = "macos")]
fn apply_macos_read_hint(file: &fs::File) {
    if let Ok(metadata) = file.metadata() {
        let _ = fast_io::apply_sequential_read_hint(file, metadata.len());
    }
}

/// No-op off macOS: there is no `F_NOCACHE` hint to size.
#[cfg(not(target_os = "macos"))]
fn apply_macos_read_hint(_file: &fs::File) {}

/// Attempts to open a file with `O_NOATIME` on Linux/Android.
///
/// Returns `Ok(Some(file))` on success, `Ok(None)` if the flag is rejected
/// (EPERM, EACCES, EINVAL, ENOTSUP, EROFS), or propagates other errors.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn try_open_noatime(path: &Path) -> io::Result<Option<fs::File>> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(fast_io::open_flags::O_NOATIME);
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) => match error.raw_os_error() {
            Some(EPERM | EACCES | EINVAL | ENOTSUP | EROFS) => Ok(None),
            _ => Err(error),
        },
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn try_open_noatime(_path: &Path) -> io::Result<Option<fs::File>> {
    Ok(None)
}

/// Syncs a destination file and records the fsync call (test-only).
#[cfg(test)]
#[allow(dead_code)]
pub(in crate::local_copy) fn sync_destination_file(
    writer: &mut fs::File,
    path: &Path,
) -> Result<(), LocalCopyError> {
    writer
        .sync_all()
        .map_err(|error| LocalCopyError::io("fsync destination file", path, error))?;
    record_fsync_call();
    Ok(())
}

#[cfg(test)]
#[allow(dead_code)]
fn record_fsync_call() {
    FSYNC_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Resets the fsync call counter and returns its previous value.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn take_fsync_call_count() -> usize {
    FSYNC_CALL_COUNT.swap(0, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn open_source_file_returns_readable_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"payload").unwrap();

        let mut file = open_source_file(&path, false, None, false).expect("open source");
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"payload");
    }

    /// Non-vacuity companion for the confinement cells below: with the anchor
    /// set and no symlink in play, a nested in-tree source opens normally.
    /// Without this, the refusal test would also pass if the confined open
    /// simply failed for every input.
    #[cfg(unix)]
    #[test]
    fn anchored_open_reads_a_nested_in_tree_source() {
        use std::io::Read as _;

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub/data"), b"in-tree").unwrap();

        let mut file = open_source_file(
            &root.path().join("sub/data"),
            false,
            Some(root.path()),
            false,
        )
        .expect("in-tree source must open");
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "in-tree");
    }

    /// Default symlink handling must refuse a source whose PARENT component is
    /// a symlink pointing outside the transfer root.
    ///
    /// WHY: this is the sink upstream 3.5.0's `symlink-race-source` test
    /// exercises. An attacker who controls a subtree of the source races a
    /// parent directory between a real directory (seen at scan time) and a
    /// symlink pointing outside (followed at read time), and an unconfined
    /// open copies a file from outside the tree into the output. The race is
    /// timing-dependent; this pins the same decision deterministically by
    /// handing the open the flipped state directly.
    #[cfg(unix)]
    #[test]
    fn anchored_open_refuses_a_parent_symlinked_outside() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("src");
        let outside = base.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"do-not-leak").unwrap();
        symlink(&outside, root.join("sub")).unwrap();

        let error = open_source_file(&root.join("sub/secret"), false, Some(&root), false)
            .expect_err("a parent symlinked outside the root must be refused");
        assert_ne!(
            std::fs::read(root.join("sub/secret")).ok(),
            None,
            "fixture sanity: the path does resolve without confinement"
        );
        let _ = error;
    }

    /// A file outside the anchor is refused, not opened by its path: the leaf
    /// rule does not protect the directories before the leaf.
    #[cfg(unix)]
    #[test]
    fn a_source_outside_the_anchor_is_not_opened() {
        let base = tempfile::tempdir().unwrap();
        let anchor = base.path().join("anchor");
        std::fs::create_dir(&anchor).unwrap();
        let file = base.path().join("f");
        std::fs::write(&file, b"payload").unwrap();
        open_source_file(&file, false, Some(&anchor), false).expect_err("outside the anchor");
    }

    /// Builds `base/src/f` and `base/outside/f`, and a context whose anchor
    /// `src` is recorded by identity.
    #[cfg(unix)]
    fn pinned_anchor_fixture(base: &Path) -> (CopyContext<'static>, std::path::PathBuf) {
        use crate::local_copy::{LocalCopyExecution, LocalCopyOptions};
        let root = base.join("src");
        let outside = base.join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(root.join("f"), b"in-tree").unwrap();
        std::fs::write(outside.join("f"), b"do-not-leak").unwrap();
        let mut context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default(),
            None,
            base.join("dst"),
        );
        context.set_source_anchor(Some(root.clone()));
        (context, root)
    }
    /// Swaps `root` for a symlink to the sibling `outside` directory.
    #[cfg(unix)]
    fn swap_root_for_outside_link(base: &Path, root: &Path) {
        std::fs::rename(root, base.join("moved")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), root).unwrap();
    }
    /// An operand anchor replaced after it was recorded must be refused with
    /// `ELOOP`, not followed to wherever the replacement points.
    ///
    /// WHY: confinement beneath a root that is re-opened by path only moves
    /// the race up one level - swap the root itself and every confined open
    /// lands outside it. upstream: `rsync-3.5.2/flist.c:2978-2980` records each
    /// source root by dev/ino and `flist.c:311-342` refuses a mismatch with `ELOOP`.
    #[cfg(unix)]
    #[test]
    fn a_replaced_anchor_is_refused_with_eloop() {
        let base = tempfile::tempdir().unwrap();
        let (context, root) = pinned_anchor_fixture(base.path());
        swap_root_for_outside_link(base.path(), &root);
        let error = context
            .open_source_content(&root.join("f"))
            .expect_err("a replaced anchor must be refused");
        assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP));
    }
    /// A directory replaced after it was looked at is refused as a source
    /// argument and scanned as a `--files-from` entry.
    ///
    /// WHY: upstream records source arguments only (`rsync-3.5.2/flist.c:2978`,
    /// `!use_ff_fd`). A list entry goes through the ownership walk, so a deploy
    /// tool that renames a new directory into place must not lose it.
    #[cfg(unix)]
    #[test]
    fn a_replaced_directory_is_refused_as_an_operand_but_not_as_a_list_entry() {
        use crate::local_copy::operands::SourceSpec;
        use crate::local_copy::{LocalCopyExecution, LocalCopyOptions};
        for listed in [false, true] {
            let base = tempfile::tempdir().unwrap();
            let entry = base.path().join("./src/");
            std::fs::create_dir(&entry).unwrap();
            let spec = SourceSpec::from_operand(&entry.into_os_string(), true).unwrap();
            let mut context = CopyContext::new(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .relative_paths(true)
                    .files_from(listed),
                None,
                base.path().join("dst"),
            );
            context.set_source_anchor(Some(spec.path().to_path_buf()));
            context.set_files_from_base(&spec).unwrap();

            std::fs::rename(base.path().join("src"), base.path().join("moved")).unwrap();
            std::fs::create_dir(base.path().join("src")).unwrap();

            let refused = context.pinned_anchor_error(spec.path());
            let expected = (!listed).then_some(fast_io::errno::ELOOP);
            assert_eq!(
                refused.and_then(|error| error.raw_os_error()),
                expected,
                "listed: {listed}"
            );
        }
    }
    /// Once held, the anchor keeps naming the directory it was recorded as, so
    /// a later swap cannot redirect reads outside the tree.
    ///
    /// upstream: `rsync-3.5.2/flist.c:346-388` keeps one held root fd and
    /// reuses it for every open beneath that root.
    #[cfg(unix)]
    #[test]
    fn a_held_anchor_survives_a_later_swap() {
        let base = tempfile::tempdir().unwrap();
        let (context, root) = pinned_anchor_fixture(base.path());
        let mut first = Vec::new();
        context
            .open_source_content(&root.join("f"))
            .expect("an unchanged anchor opens")
            .read_to_end(&mut first)
            .unwrap();
        assert_eq!(first, b"in-tree");
        swap_root_for_outside_link(base.path(), &root);
        let mut second = Vec::new();
        context
            .open_source_content(&root.join("f"))
            .expect("the held anchor still opens")
            .read_to_end(&mut second)
            .unwrap();
        assert_eq!(second, b"in-tree");
    }
    /// A symlink-following mode keeps the legacy unconfined open, so the same
    /// out-of-tree target IS read.
    ///
    /// WHY: upstream `sender.c:694` gates the confined open on
    /// `!copy_links && !copy_unsafe_links && !copy_dirlinks`, falling through to
    /// `do_open_checklinks`. `--copy-unsafe-links` exists precisely to
    /// materialise links pointing outside the tree; confining it would break the
    /// option outright. This is the cell that discriminates the gate from a
    /// blanket confinement.
    #[cfg(unix)]
    #[test]
    fn a_symlink_following_mode_still_reads_through_the_escape() {
        use std::io::Read as _;
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("src");
        let outside = base.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("payload"), b"followed").unwrap();
        symlink(&outside, root.join("sub")).unwrap();

        let mut file = open_source_file(&root.join("sub/payload"), false, Some(&root), true)
            .expect("a symlink-following mode must not be confined");
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "followed");
    }

    #[test]
    fn open_source_file_large_file_succeeds_with_hint() {
        // The macOS `F_NOCACHE` hint runs through `apply_macos_read_hint` for
        // every successful open. Verify the helper does not perturb reads even
        // for files above the threshold. On non-macOS platforms the hint is a
        // no-op and the test still validates the open path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large_source.bin");
        let payload = vec![0xABu8; (fast_io::F_NOCACHE_THRESHOLD + 16) as usize];
        std::fs::write(&path, &payload).unwrap();

        let mut file = open_source_file(&path, false, None, false).expect("open large source");
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents.len(), payload.len());
        assert_eq!(contents, payload);
    }
}
