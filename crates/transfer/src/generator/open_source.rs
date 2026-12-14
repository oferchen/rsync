//! Source-file opening with the upstream sender's symlink-race defences.
//!
//! The sender opens every source file through [`SourceOpen::open`], which
//! mirrors the branch upstream `sender.c` takes before reading a file:
//!
//! - **Daemon, non-chroot** (`secure_relpath_active`): the file is opened
//!   confined beneath the module root via [`fast_io::open_source_confined`],
//!   so a swapped directory symlink cannot redirect the read outside the
//!   module (TOCTOU escape). The *leaf* rule still follows the operator's
//!   symlink mode, which is why the confined open takes a
//!   [`fast_io::LeafPolicy`] rather than one arm answering for both.
//!   upstream: `rsync-3.5.2/sender.c:687-691`, choosing between
//!   `sender_open_confined()` and `sender_open_copylinks_confined()`.
//! - **Everything else** (`do_open_checklinks`): the file is opened with
//!   `O_NOFOLLOW` on the leaf so a symlinked final component is refused,
//!   UNLESS `--copy-links` / `--copy-unsafe-links` is set (then the symlink
//!   is followed with a plain open). upstream: `sender.c:do_open_checklinks`.
//!
//! Every open also honours `--open-noatime` (rsync 3.4.2): on Linux/Android
//! the open adds `O_NOATIME`, falling back to a plain open if the kernel or
//! filesystem rejects the flag (`EPERM`/`EACCES`/`EINVAL`/`ENOTSUP`/`EROFS`).
//! upstream: `syscall.c:1672 do_open` / `syscall.c:2882 do_open_nofollow`.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[cfg(any(target_os = "linux", target_os = "android"))]
use fast_io::errno::{EACCES, EINVAL, ENOTSUP, EPERM, EROFS};
#[cfg(any(target_os = "linux", target_os = "android"))]
use fast_io::open_flags::O_NOATIME;

/// The sender's per-connection source-open policy.
///
/// Built once from the transfer config (see
/// [`GeneratorContext::source_open`](crate::generator::GeneratorContext::source_open))
/// and shared by every source open so the confinement / `O_NOFOLLOW`
/// decision lives in exactly one place rather than being duplicated across
/// the delta, whole-file, and append read paths.
#[derive(Clone, Debug)]
pub(crate) struct SourceOpen {
    /// `Some(module_root)` for a non-chroot daemon sender: opens are
    /// confined beneath this absolute root. Unused on non-Unix (the daemon
    /// is Unix-only), hence the `dead_code` allowance there.
    ///
    /// Shared across every open of one transfer, so the root is opened once
    /// and the directory of the current run of files is held.
    #[cfg_attr(not(unix), allow(dead_code))]
    confine_root: Option<Arc<fast_io::ConfinedSourceRoot>>,
    /// The explicit source roots of a non-daemon sender, when no
    /// symlink-following mode is set: a file beneath one is opened beneath the
    /// held root rather than by its full path.
    ///
    /// upstream: `sender.c:702` `open_sender_source_path()`
    pinned_roots: Option<Arc<fast_io::SourceRoots>>,
    /// The held `--files-from` base while the ownership walk is active: every
    /// list entry opens through it instead of beneath a pinned root.
    ///
    /// upstream: `sender.c:700-701` - `if (files_from) fd =
    /// do_open_checklinks(fname);`
    #[cfg(unix)]
    files_from: Option<Arc<fast_io::FilesFromBase>>,
    /// Whether to follow a symlinked leaf (`--copy-links` /
    /// `--copy-unsafe-links`). When false, the leaf is opened `O_NOFOLLOW`.
    follow_symlinks: bool,
    /// Whether to propagate `O_NOATIME` (`--open-noatime`).
    noatime: bool,
    /// Test seam run before every open, so a test can rename or replace the
    /// source between the file-list stat and the open without a timing race.
    #[cfg(test)]
    before_open: Option<fn(&Path)>,
}

impl SourceOpen {
    /// Builds a policy from its three inputs.
    pub(crate) fn new(
        confine_root: Option<Arc<fast_io::ConfinedSourceRoot>>,
        pinned_roots: Option<Arc<fast_io::SourceRoots>>,
        follow_symlinks: bool,
        noatime: bool,
    ) -> Self {
        Self {
            confine_root,
            pinned_roots,
            #[cfg(unix)]
            files_from: None,
            follow_symlinks,
            noatime,
            #[cfg(test)]
            before_open: None,
        }
    }

    /// Runs `hook` with the path before every open (test seam).
    #[cfg(test)]
    pub(crate) fn with_before_open(mut self, hook: Option<fn(&Path)>) -> Self {
        self.before_open = hook;
        self
    }

    /// Routes every open through the held `--files-from` base, when one is
    /// held.
    #[cfg(unix)]
    pub(crate) fn with_files_from(mut self, base: Option<Arc<fast_io::FilesFromBase>>) -> Self {
        self.files_from = base;
        self
    }

    /// This policy as a batched-open description plus the `O_NOATIME` flag, so
    /// a read-ahead batch resolves exactly the file [`Self::open`] would.
    ///
    /// The confined arm maps to the `openat2` resolution
    /// `fast_io::open_source_confined` tries first; its portable-walk fallback
    /// stays with [`Self::open`], which a read-ahead miss always reaches.
    pub(crate) fn prefetch_open(&self) -> (fast_io::PrefetchOpen<'_>, bool) {
        let open = match self.confine_root.as_deref() {
            Some(root) => fast_io::PrefetchOpen::Confined {
                root: root.root(),
                leaf: if self.follow_symlinks {
                    fast_io::confined_open::LeafPolicy::FollowConfined
                } else {
                    fast_io::confined_open::LeafPolicy::Nofollow
                },
            },
            None => fast_io::PrefetchOpen::Path {
                nofollow: !self.follow_symlinks,
            },
        };
        (open, self.noatime)
    }

    /// Reads `requests` ahead in one batch under this policy, index-aligned
    /// with `requests`; `None` leaves an entry to [`Self::open`].
    ///
    /// With pinned source roots each request resolves exactly as
    /// [`Self::open`] would: beneath the held descriptor of its root, or with
    /// the leaf-only open when no root covers it, so a batched read never
    /// resolves a path the synchronous open would refuse.
    pub(crate) fn prefetch(
        &self,
        requests: &[fast_io::PrefetchRequest<'_>],
    ) -> Vec<Option<Vec<u8>>> {
        // A walked `--files-from` entry has no batched equivalent; leaving
        // every request to the synchronous open keeps the walk the only
        // resolver.
        #[cfg(unix)]
        if self.files_from.is_some() {
            return vec![None; requests.len()];
        }
        #[cfg(unix)]
        if let Some(roots) = self.pinned_roots.as_deref() {
            let (uncovered, noatime) = self.prefetch_open();
            return prefetch_beneath_roots(roots, uncovered, noatime, requests);
        }
        let (open, noatime) = self.prefetch_open();
        fast_io::prefetch_sources(open, noatime, requests)
    }

    /// Opens `path` under this policy.
    ///
    /// upstream: `rsync-3.5.2/sender.c:687-691` - the confined pair
    /// (`sender_open_confined` / `sender_open_copylinks_confined`) for a
    /// daemon, `do_open_checklinks` otherwise.
    pub(crate) fn open(&self, path: &Path) -> io::Result<fs::File> {
        #[cfg(test)]
        if let Some(hook) = self.before_open {
            hook(path);
        }
        #[cfg(unix)]
        if let Some(root) = self.confine_root.as_deref() {
            // Reconstruct the module-relative path and open it confined
            // beneath the module root. oc keeps absolute source paths, so the
            // module-relative component is the source path with the module
            // root stripped.
            if let Ok(relative) = path.strip_prefix(root.root()) {
                // A symlink-following mode is an operator instruction, so it
                // survives confinement rather than being downgraded to the
                // O_NOFOLLOW leaf. upstream: sender.c:689-691.
                let leaf = if self.follow_symlinks {
                    fast_io::LeafPolicy::FollowConfined
                } else {
                    fast_io::LeafPolicy::Nofollow
                };
                return root.open(relative, leaf, self.noatime);
            }
            // A source path that is not beneath the module root should never
            // happen for a legitimate daemon transfer; fail safe by falling
            // through to the O_NOFOLLOW open rather than following symlinks.
        }
        // upstream: sender.c:700-701 - a list entry opens through the ownership
        // walk from the held base, never beneath a pinned root.
        #[cfg(unix)]
        if let Some(base) = self.files_from.as_deref() {
            return base.open_read(path, self.noatime);
        }
        // upstream: sender.c:702-712 - a path beneath a pinned source root is
        // opened beneath it; any other path falls through to the leaf-only
        // open, which is sender_open_confined(NULL, fname) against the cwd
        // upstream has already entered.
        if let Some(roots) = self.pinned_roots.as_deref()
            && let Some(opened) = roots.open(path, self.noatime)
        {
            return opened;
        }

        if self.follow_symlinks {
            // upstream: sender.c:do_open_checklinks - copy_links /
            // copy_unsafe_links follow the symlink via a plain do_open.
            open_source_with_noatime(path, self.noatime)
        } else {
            // upstream: sender.c:do_open_checklinks -> do_open_nofollow.
            open_source_nofollow(path, self.noatime)
        }
    }
}

impl SourceOpen {
    /// Whether a symlinked leaf is followed (`--copy-links` /
    /// `--copy-unsafe-links`), so the descriptor [`Self::open`] returns may be
    /// a symlink's target rather than the entry itself.
    #[cfg(all(target_os = "linux", feature = "xattr"))]
    pub(crate) fn follows_symlinks(&self) -> bool {
        self.follow_symlinks
    }

    /// Re-reads attribute `local_name` of `path`'s entry itself, a final
    /// symlink never followed whatever the symlink mode: the parent through
    /// the same resolver [`Self::open`] uses, the leaf looked up in it, and
    /// nothing of the entry opened. With no root, or with no descriptor read,
    /// the path itself is read. A refused parent is the query's error.
    ///
    /// upstream: `xattrs.c:199-200` - the request re-read is
    /// `sys_lgetxattr(fname)`, which needs no read permission and reads the
    /// entry, never its target.
    #[cfg(all(target_os = "linux", feature = "xattr"))]
    pub(crate) fn reread_xattr(
        &self,
        path: &Path,
        local_name: &[u8],
        expected_len: usize,
    ) -> metadata::StagedRead {
        use metadata::RereadSource;
        use std::os::fd::AsFd;
        #[cfg(test)]
        if let Some(hook) = self.before_open {
            hook(path);
        }
        let beneath = |dir: std::os::fd::BorrowedFd<'_>, leaf: &std::ffi::OsStr| {
            metadata::reread_xattr(
                RereadSource::Beneath { dir, leaf },
                local_name,
                expected_len,
            )
        };
        let by_path = || metadata::reread_xattr(RereadSource::Path(path), local_name, expected_len);
        if !fast_io::xattr::fd_reads_supported() {
            return by_path();
        }
        let reached = if let Some(root) = self.confine_root.as_deref()
            && let Ok(relative) = path.strip_prefix(root.root())
        {
            root.with_entry(relative, beneath)
        } else if let Some(base) = self.files_from.as_deref() {
            base.with_entry(path, beneath)
        } else if let Some(held) = self
            .pinned_roots
            .as_deref()
            .and_then(|roots| roots.held_root(path))
        {
            held.and_then(|held| {
                fast_io::confined_open::with_entry_beneath(
                    held.anchor.as_fd(),
                    &held.relative,
                    beneath,
                )
            })
        } else {
            return by_path();
        };
        reached.unwrap_or_else(metadata::StagedRead::Query)
    }
}

/// Batches `requests` under the pinned source roots: one batch per held root,
/// anchored at its descriptor, and one leaf-only batch for the paths no root
/// covers. A root that fails its identity check is left to the synchronous
/// open, which reports it.
///
/// upstream: `sender.c:702-712` - beneath the longest matching root, else
/// `sender_open_confined(NULL, fname)`.
#[cfg(unix)]
fn prefetch_beneath_roots(
    roots: &fast_io::SourceRoots,
    uncovered: fast_io::PrefetchOpen<'_>,
    noatime: bool,
    requests: &[fast_io::PrefetchRequest<'_>],
) -> Vec<Option<Vec<u8>>> {
    use std::os::fd::AsFd;
    let mut out = vec![None; requests.len()];
    let mut plain = Vec::new();
    let mut groups: Vec<(
        fast_io::source_roots::HeldRoot,
        Vec<(usize, std::path::PathBuf)>,
    )> = Vec::new();
    for (slot, request) in requests.iter().enumerate() {
        match roots.held_root(request.path) {
            None => plain.push(slot),
            Some(Err(_)) => {}
            Some(Ok(held)) => {
                let path = held.root.join(&held.relative);
                match groups.iter_mut().find(|(group, _)| group.root == held.root) {
                    Some((_, members)) => members.push((slot, path)),
                    None => groups.push((held, vec![(slot, path)])),
                }
            }
        }
    }
    let plain_batch: Vec<_> = plain.iter().map(|&slot| requests[slot]).collect();
    scatter(
        &mut out,
        &plain,
        fast_io::prefetch_sources(uncovered, noatime, &plain_batch),
    );
    for (held, members) in &groups {
        let slots: Vec<usize> = members.iter().map(|&(slot, _)| slot).collect();
        let batch: Vec<_> = members
            .iter()
            .map(|(slot, path)| fast_io::PrefetchRequest {
                path,
                len: requests[*slot].len,
            })
            .collect();
        let open = fast_io::PrefetchOpen::Anchored {
            anchor: held.anchor.as_fd(),
            root: &held.root,
        };
        scatter(
            &mut out,
            &slots,
            fast_io::prefetch_sources(open, noatime, &batch),
        );
    }
    out
}

/// Writes each batched result back to its slot in the caller's request order.
#[cfg(unix)]
fn scatter(out: &mut [Option<Vec<u8>>], slots: &[usize], data: Vec<Option<Vec<u8>>>) {
    for (&slot, data) in slots.iter().zip(data) {
        out[slot] = data;
    }
}

/// Opens a source file for reading following symlinks, honouring
/// `--open-noatime`.
///
/// upstream: syscall.c do_open (3.4.2 propagates `O_NOATIME` via the
/// `open_noatime` global).
pub(super) fn open_source_with_noatime(path: &Path, use_noatime: bool) -> io::Result<fs::File> {
    if use_noatime && let Some(file) = try_open_noatime(path)? {
        return Ok(file);
    }
    fs::File::open(path)
}

/// Opens a source file for reading with `O_NOFOLLOW` on the leaf so a
/// symlinked final component is refused with `ELOOP`, honouring
/// `--open-noatime`.
///
/// upstream: syscall.c do_open_nofollow - `open(pathname, flags|O_NOFOLLOW)`,
/// with `O_NOATIME` added when `open_noatime` is set.
#[cfg(unix)]
pub(super) fn open_source_nofollow(path: &Path, use_noatime: bool) -> io::Result<fs::File> {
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

/// Non-Unix stub: `O_NOFOLLOW` is a Unix concept, so the leaf-symlink guard
/// degrades to the plain source open (matching the upstream limitation that
/// its `do_open_nofollow` guarantee is `O_NOFOLLOW`-platform only).
#[cfg(not(unix))]
pub(super) fn open_source_nofollow(path: &Path, use_noatime: bool) -> io::Result<fs::File> {
    open_source_with_noatime(path, use_noatime)
}

/// Returns `O_NOATIME` on Linux/Android, `None` on other Unix targets where
/// the flag is undefined.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn noatime_flag() -> Option<i32> {
    Some(O_NOATIME)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn noatime_flag() -> Option<i32> {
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

#[cfg(any(target_os = "linux", target_os = "android"))]
fn try_open_noatime(path: &Path) -> io::Result<Option<fs::File>> {
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(O_NOATIME);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// With no pinned or confined root the entry is still read itself, in
    /// either symlink mode: a final symlink is the link, not its target, as
    /// `lgetxattr(2)` by path reads it.
    /// upstream: xattrs.c:199-200 get_xattr_data().
    #[cfg(all(target_os = "linux", feature = "xattr"))]
    #[test]
    fn reread_without_roots_reads_a_symlink_itself() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f");
        std::fs::write(&target, b"data").unwrap();
        xattr::set(&target, "user.t", b"v").expect("the temp filesystem must store user xattrs");
        std::os::unix::fs::symlink("f", dir.path().join("link")).unwrap();
        for follow_symlinks in [false, true] {
            let open = SourceOpen::new(None, None, follow_symlinks, false);
            assert!(
                matches!(open.reread_xattr(&target, b"user.t", 1), metadata::StagedRead::Value(v) if v == b"v"),
                "follow_symlinks={follow_symlinks}: the file's own value"
            );
            match open.reread_xattr(&dir.path().join("link"), b"user.t", 1) {
                metadata::StagedRead::Query(error) => {
                    assert_eq!(error.raw_os_error(), Some(fast_io::errno::ENODATA));
                }
                other => panic!(
                    "follow_symlinks={follow_symlinks}: the link itself, not its target: {other:?}"
                ),
            }
        }
    }

    #[test]
    fn open_source_with_noatime_disabled_returns_readable_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"payload").unwrap();

        let mut file = open_source_with_noatime(&path, false).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"payload");
    }

    #[test]
    fn open_source_with_noatime_enabled_returns_readable_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"payload").unwrap();

        // On non-Linux this falls through to plain File::open; on Linux it
        // either succeeds via O_NOATIME or falls back on EPERM/EROFS/etc.
        let mut file = open_source_with_noatime(&path, true).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"payload");
    }

    /// Linux-only regression test for upstream 3.4.2 `O_NOATIME` parity.
    ///
    /// Backdates the source file's atime, reads through
    /// `open_source_with_noatime(_, true)`, and confirms the on-disk atime
    /// did not advance. Skips silently when the host filesystem rejects
    /// `O_NOATIME` (tmpfs in restricted containers; some overlayfs setups).
    #[cfg(target_os = "linux")]
    #[test]
    fn open_source_with_noatime_preserves_atime_on_linux() {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"payload-for-atime-check").unwrap();

        // Backdate atime to 1 hour ago so a fresh access would be visible.
        let past = SystemTime::now() - Duration::from_secs(3600);
        let past_ft = filetime::FileTime::from_system_time(past);
        test_support::file_times::set_file_atime(&path, past_ft).unwrap();

        let before = std::fs::metadata(&path).unwrap().atime();

        // Skip if the open returns success via the EPERM/EROFS fallback
        // path rather than via the O_NOATIME open.
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(O_NOATIME);
        if options.open(&path).is_err() {
            eprintln!("skip: O_NOATIME not honoured by this filesystem");
            return;
        }

        let mut file = open_source_with_noatime(&path, true).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        drop(file);

        let after = std::fs::metadata(&path).unwrap().atime();
        assert_eq!(
            before, after,
            "O_NOATIME should preserve atime (before={before}, after={after})"
        );
    }

    /// A non-daemon default policy (`O_NOFOLLOW`, no confinement) must refuse a
    /// source whose final component was swapped for a symlink.
    ///
    /// WHY: mirrors upstream `sender.c:do_open_checklinks -> do_open_nofollow`,
    /// which opens the source `O_NOFOLLOW` so a TOCTOU leaf-swap cannot
    /// redirect the read to an attacker-chosen file. A regression that dropped
    /// the flag would silently follow the swap and leak the target's contents.
    #[cfg(unix)]
    #[test]
    fn nofollow_policy_refuses_symlinked_leaf() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"do-not-leak").unwrap();
        let leaf = dir.path().join("leaf");
        symlink(&secret, &leaf).unwrap();

        let policy = SourceOpen::new(None, None, false, false);
        let err = policy
            .open(&leaf)
            .expect_err("O_NOFOLLOW must refuse a symlinked leaf");
        assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP));
    }

    /// With `--copy-links` / `--copy-unsafe-links` the policy follows the
    /// symlinked leaf, matching upstream `do_open_checklinks`'s plain `do_open`
    /// branch.
    #[cfg(unix)]
    #[test]
    fn follow_policy_opens_symlinked_leaf() {
        use std::io::Read as _;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"followed").unwrap();
        let leaf = dir.path().join("leaf");
        symlink(&target, &leaf).unwrap();

        let policy = SourceOpen::new(None, None, true, false);
        let mut file = policy.open(&leaf).expect("copy-links follows the leaf");
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "followed");
    }

    /// A daemon policy confined beneath the module root must refuse an open
    /// whose directory component is a symlink escaping the module.
    ///
    /// WHY: mirrors upstream `sender.c:secure_relative_open`. Without
    /// confinement a module operator could plant `<module>/escape ->
    /// /outside` and pull any file the daemon can read.
    #[cfg(unix)]
    #[test]
    fn daemon_confined_policy_refuses_escape() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("module");
        std::fs::create_dir(&root).unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"do-not-leak").unwrap();
        symlink(&outside, root.join("escape")).unwrap();

        let policy = SourceOpen::new(
            Some(Arc::new(fast_io::ConfinedSourceRoot::new(root.clone()))),
            None,
            false,
            false,
        );
        // The sender passes the reconstructed absolute source path; the policy
        // strips the module root and opens the remainder confined.
        let err = policy
            .open(&root.join("escape/secret"))
            .expect_err("confined open must refuse the escape");
        let code = err.raw_os_error();
        assert!(
            code == Some(fast_io::errno::EXDEV) || code == Some(fast_io::errno::ELOOP),
            "expected EXDEV or ELOOP for a confined escape, got: {err}"
        );
    }

    /// Confinement must not silently downgrade `--copy-links`.
    ///
    /// WHY: upstream keeps a separate confined entry point for the
    /// symlink-following modes (`rsync-3.5.2/sender.c:689-691` selecting
    /// `sender_open_copylinks_confined`). If the daemon arm answered the leaf
    /// question by itself, a module served with `-L` would either stop
    /// following links the operator asked it to follow, or - the direction oc
    /// actually had on Linux - follow a leaf symlink even at the default,
    /// losing the raced-leaf defence.
    #[cfg(unix)]
    #[test]
    fn daemon_confined_policy_still_honours_copy_links() {
        use std::io::Read as _;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target"), b"followed").unwrap();
        symlink("target", root.path().join("leaf")).unwrap();
        let leaf = root.path().join("leaf");

        // Default: the leaf symlink is refused even though it is in-module.
        let strict = SourceOpen::new(
            Some(Arc::new(fast_io::ConfinedSourceRoot::new(
                root.path().to_path_buf(),
            ))),
            None,
            false,
            false,
        );
        let err = strict
            .open(&leaf)
            .expect_err("the default confined policy must refuse a leaf symlink");
        assert_eq!(err.raw_os_error(), Some(fast_io::errno::ELOOP));

        // --copy-links: the same leaf resolves, still confined.
        let following = SourceOpen::new(
            Some(Arc::new(fast_io::ConfinedSourceRoot::new(
                root.path().to_path_buf(),
            ))),
            None,
            true,
            false,
        );
        let mut file = following
            .open(&leaf)
            .expect("copy-links must still follow an in-module leaf");
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "followed");
    }

    /// The confined daemon policy still opens a legitimate in-module file.
    #[cfg(unix)]
    #[test]
    fn daemon_confined_policy_opens_in_module_file() {
        use std::io::Read as _;

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub/data"), b"in-module").unwrap();

        let policy = SourceOpen::new(
            Some(Arc::new(fast_io::ConfinedSourceRoot::new(
                root.path().to_path_buf(),
            ))),
            None,
            false,
            false,
        );
        let mut file = policy
            .open(&root.path().join("sub/data"))
            .expect("in-module source must open");
        let mut buf = String::new();
        file.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "in-module");
    }
}
