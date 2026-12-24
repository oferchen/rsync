//! Directory entry reading, sorting, and file type classification.
//!
//! Provides parallel metadata prefetching for directory traversal and
//! helper predicates for identifying special file types (devices, FIFOs).

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use rayon::prelude::*;

use crate::local_copy::LocalCopyError;

/// A directory entry with its pre-fetched metadata, used for sorted traversal.
#[derive(Debug)]
pub(crate) struct DirectoryEntry {
    pub(crate) file_name: OsString,
    pub(crate) path: PathBuf,
    pub(crate) metadata: fs::Metadata,
    /// Position of the entry in its directory's `readdir` order.
    ///
    /// Entries are sorted after the scan, but upstream sends each file list in
    /// the order `readdir()` returned the names and sorts only afterwards, so
    /// any writer that reproduces the wire file list needs the original order.
    ///
    /// upstream: flist.c:send_directory() - `send_file_name()` per `readdir()`
    /// entry, then flist.c:flist_sort_and_clean().
    pub(crate) readdir_index: u32,
}

/// Sort key that puts one file list's members in the order upstream sends
/// them: the transfer root `.` first, then `readdir()` order, then walk order
/// (which separates operands, all of which carry readdir index 0).
///
/// upstream: flist.c:send_directory() - names go out as `readdir()` returns
/// them; flist.c:send_file_list() sends `.` before the directory's contents.
pub(crate) const fn wire_order_key(
    is_root: bool,
    readdir_index: u32,
    walk_index: usize,
) -> (bool, u32, usize) {
    (!is_root, readdir_index, walk_index)
}

/// The part of `path` below `anchor`, for an open confined beneath it.
///
/// Every relative path without a leading `..` lies below the anchor `.`, also
/// one that is not spelled with it: `strip_prefix` alone finds no `./` in
/// `src/f`.
///
/// # Errors
///
/// `EINVAL` for a path elsewhere, as for a `..` below the anchor. The walk only
/// joins names to the operand it is anchored for, so none is expected; opening
/// such a path without confinement would follow a replaced directory out of
/// the source without a word.
pub(crate) fn path_below_anchor<'a>(path: &'a Path, anchor: &Path) -> io::Result<&'a Path> {
    if let Ok(relative) = path.strip_prefix(anchor) {
        return Ok(relative);
    }
    if anchor == Path::new(".") && matches!(path.components().next(), Some(Component::Normal(_))) {
        return Ok(path);
    }
    Err(io::Error::from_raw_os_error(EINVAL))
}

/// `EINVAL`, the same number on Unix and in the Windows C runtime.
const EINVAL: i32 = 22;

/// Which resolver a directory scan enumerates through.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ScanRoot<'a> {
    /// A plain path-based enumeration.
    Unconfined,
    /// Resolved beneath the operand's transfer root.
    Beneath(&'a Path),
    /// A `--files-from` directory, through the ownership walk from the held
    /// base.
    #[cfg(unix)]
    FilesFrom(&'a fast_io::FilesFromBase),
}

/// Minimum number of entries to justify parallel metadata fetching.
/// Below this threshold, the overhead of thread synchronization exceeds
/// the benefit of parallelism.
const PARALLEL_THRESHOLD: usize = 32;

/// Reads directory entries and fetches metadata, using parallel stat calls
/// when entry count exceeds the threshold, falling back to sequential for
/// small directories.
#[cfg(test)]
fn read_directory_entries_sorted(path: &Path) -> Result<Vec<DirectoryEntry>, LocalCopyError> {
    let mut pending = Vec::new();
    read_directory_entries_sorted_reuse(path, &mut pending, ScanRoot::Unconfined, &mut Vec::new())
}

/// Reads directory entries into a reusable `pending` buffer, avoiding a fresh
/// heap allocation for the intermediate `(OsString, PathBuf)` collection on
/// every directory visited during recursive traversal.
///
/// An entry whose own `lstat` fails is moved to `unstatable` with its error
/// instead of failing the scan: upstream lists the directory and then reports
/// each such name from `make_file()` (`flist.c:1658-1697`), so one unreadable
/// entry never hides its siblings.
pub(crate) fn read_directory_entries_sorted_reuse(
    path: &Path,
    pending: &mut Vec<(OsString, PathBuf)>,
    root: ScanRoot<'_>,
    unstatable: &mut Vec<(PathBuf, std::io::Error)>,
) -> Result<Vec<DirectoryEntry>, LocalCopyError> {
    read_directory_entries_sorted_parallel(path, pending, root, unstatable)
}

/// Lists `path`'s entry names, resolving every component beneath the anchor of
/// [`ScanRoot::Beneath`].
///
/// The scan is a confinement decision in its own right: enumerating by path
/// lets a parent raced into a symlink redirect the listing, so names from
/// outside the transfer root enter the file list and are copied out. The
/// confined walk resolves the directory and the names come from *that*
/// descriptor.
///
/// The plain enumeration serves [`ScanRoot::Unconfined`] and a platform with no
/// dirfd model. A directory outside the anchor is an error.
///
/// A `--files-from` directory is listed through the ownership walk instead.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/flist.c:2339` `send_directory()` enumerates the descriptor its
///   confined open produced.
/// - `rsync-3.5.2/flist.c:2273-2276` `secure_opendir()` - the `--files-from`
///   arm, `open_no_attacker_symlinks(fbuf, O_RDONLY | O_DIRECTORY, 0)`.
fn read_entry_names(path: &Path, root: ScanRoot<'_>) -> Result<Vec<OsString>, LocalCopyError> {
    #[cfg(unix)]
    if let ScanRoot::FilesFrom(base) = root {
        return base
            .read_dir(path)
            .map_err(|error| LocalCopyError::io("read directory", path, error));
    }
    if let ScanRoot::Beneath(root) = root {
        let names = path_below_anchor(path, root)
            .and_then(|relative| fast_io::read_dir_confined(root, relative));
        match names {
            Ok(names) => return Ok(names),
            // No dirfd model on this platform; fall through to the plain scan.
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
            // A refusal is an error, never an empty directory: reporting no
            // entries would silently drop a subtree instead of failing.
            Err(error) => return Err(LocalCopyError::io("read directory", path, error)),
        }
    }

    let read_dir =
        fs::read_dir(path).map_err(|error| LocalCopyError::io("read directory", path, error))?;
    let mut names = Vec::new();
    for entry in read_dir {
        let entry =
            entry.map_err(|error| LocalCopyError::io("read directory entry", path, error))?;
        names.push(entry.file_name());
    }
    Ok(names)
}

/// Sequential implementation: reads entries and fetches metadata one at a time.
#[cfg(test)]
fn read_directory_entries_sorted_sequential(
    path: &Path,
) -> Result<Vec<DirectoryEntry>, LocalCopyError> {
    let mut entries = Vec::new();
    let read_dir =
        fs::read_dir(path).map_err(|error| LocalCopyError::io("read directory", path, error))?;

    for (readdir_index, entry) in (0u32..).zip(read_dir) {
        let entry =
            entry.map_err(|error| LocalCopyError::io("read directory entry", path, error))?;
        let entry_path = entry.path();
        let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
            LocalCopyError::io("inspect directory entry", entry_path.clone(), error)
        })?;
        entries.push(DirectoryEntry {
            file_name: entry.file_name(),
            path: entry_path,
            metadata,
            readdir_index,
        });
    }

    entries.sort_unstable_by(compare_directory_entries);
    Ok(entries)
}

/// Parallel implementation: enumerates paths first, then fetches metadata in parallel.
///
/// This splits the work into two phases:
/// 1. Sequential directory enumeration (read_dir must be sequential)
/// 2. Parallel metadata fetching using rayon's thread pool
///
/// For directories with many entries, this significantly reduces wall-clock time
/// by overlapping multiple stat() syscalls across CPU cores.
///
/// The `pending` buffer is cleared and refilled each call, reusing the heap
/// allocation across recursive directory traversal instead of allocating a
/// fresh `Vec` per directory.
fn read_directory_entries_sorted_parallel(
    path: &Path,
    pending: &mut Vec<(OsString, PathBuf)>,
    root: ScanRoot<'_>,
    unstatable: &mut Vec<(PathBuf, std::io::Error)>,
) -> Result<Vec<DirectoryEntry>, LocalCopyError> {
    // Phase 1: Collect paths sequentially - directory enumeration is
    // inherently sequential on every platform, and it is the step the
    // confinement has to cover.
    let names = read_entry_names(path, root)?;

    pending.clear();
    for file_name in names {
        let entry_path = path.join(&file_name);
        pending.push((file_name, entry_path));
    }

    if pending.len() < PARALLEL_THRESHOLD {
        let mut entries = Vec::with_capacity(pending.len());
        for (readdir_index, (file_name, entry_path)) in (0u32..).zip(pending.drain(..)) {
            match fs::symlink_metadata(&entry_path) {
                Ok(metadata) => entries.push(DirectoryEntry {
                    file_name,
                    path: entry_path,
                    metadata,
                    readdir_index,
                }),
                Err(error) => unstatable.push((entry_path, error)),
            }
        }
        entries.sort_unstable_by(compare_directory_entries);
        return Ok(entries);
    }

    // Parallel metadata fetch loses traversal order; sort is applied after
    // collection so local copies stay deterministic.
    //
    // Take elements into a temporary Vec for rayon's into_par_iter.
    // Reserve capacity afterwards so the buffer stays reusable across
    // recursive directory visits without re-allocating.
    let capacity = pending.len();
    let batch = std::mem::take(pending);
    pending.reserve(capacity);
    let results: Vec<Result<DirectoryEntry, (PathBuf, std::io::Error)>> = batch
        .into_par_iter()
        .enumerate()
        .map(
            |(readdir_index, (file_name, entry_path))| match fs::symlink_metadata(&entry_path) {
                Ok(metadata) => Ok(DirectoryEntry {
                    file_name,
                    path: entry_path,
                    metadata,
                    readdir_index: readdir_index as u32,
                }),
                Err(error) => Err((entry_path, error)),
            },
        )
        .collect();

    let mut entries = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(entry) => entries.push(entry),
            Err(unreadable) => unstatable.push(unreadable),
        }
    }

    entries.sort_unstable_by(compare_directory_entries);
    Ok(entries)
}

/// Compares two filenames using platform-native byte ordering.
///
/// On Unix, uses raw byte comparison for consistency with C `strcmp`.
/// On Windows, uses wide-character comparison via `encode_wide`.
/// upstream: flist.c:file_compare() - filename ordering
fn compare_file_names(left: &OsStr, right: &OsStr) -> Ordering {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        left.as_bytes().cmp(right.as_bytes())
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        // Iterator comparison avoids two Vec allocations per call.
        left.encode_wide().cmp(right.encode_wide())
    }

    #[cfg(not(any(unix, windows)))]
    {
        left.to_string_lossy().cmp(&right.to_string_lossy())
    }
}

/// Orders directory entries to match upstream rsync's file-list sort.
///
/// Upstream `f_name_cmp()` keys on the entry type before the name: with
/// `protocol_version >= 29` a directory is `t_PATH` and every non-directory is
/// `t_ITEM`, and the type test runs first - `if (type1 != type2) return type1
/// == t_PATH ? 1 : -1` - so within a single directory non-directories sort
/// *before* subdirectories. Walking that order emits each directory's own
/// entries immediately after it and before descending into child directories,
/// producing the interleaved itemize stream (`cd dir/`, `>f dir/file`, `cd
/// dir/sub/`, ...). The directory type is taken from the lstat'd metadata, so
/// an unfollowed symlink-to-directory is a non-directory here, matching
/// upstream's `S_ISDIR` test on the flist entry.
/// upstream: flist.c:3808 f_name_cmp() - type-then-name ordering
fn compare_directory_entries(a: &DirectoryEntry, b: &DirectoryEntry) -> Ordering {
    // `false < true`, so non-directories (is_dir == false) sort first.
    a.metadata
        .is_dir()
        .cmp(&b.metadata.is_dir())
        .then_with(|| compare_file_names(&a.file_name, &b.file_name))
}

/// Returns `true` when the given file type represents a "special" file
/// eligible for the `--specials` flag.
///
/// In upstream rsync, `--specials` covers both named pipes (FIFOs) and
/// Unix-domain sockets.  Sockets cannot carry data in the same way as
/// FIFOs, but rsync still recreates the socket node at the destination
/// when `--specials` is active.
pub(crate) fn is_fifo(file_type: fs::FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;

        file_type.is_fifo() || file_type.is_socket()
    }

    #[cfg(not(unix))]
    {
        let _ = file_type;
        false
    }
}

/// Returns `true` when the file type is a block or character device.
pub(crate) fn is_device(file_type: fs::FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;

        file_type.is_char_device() || file_type.is_block_device()
    }

    #[cfg(not(unix))]
    {
        let _ = file_type;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each entry keeps its position in `readdir()` order after the scan
    /// sorts it, on both the sequential and the parallel stat path; the
    /// local wire model sends file lists in that order (flist.c:send_directory()).
    #[test]
    fn scanned_entries_keep_their_readdir_position() {
        for count in [PARALLEL_THRESHOLD - 1, PARALLEL_THRESHOLD + 8] {
            let temp = tempfile::tempdir().expect("tempdir");
            for i in 0..count {
                std::fs::write(temp.path().join(format!("entry_{i:03}")), b"x").expect("write");
            }
            let readdir: Vec<OsString> = std::fs::read_dir(temp.path())
                .expect("read_dir")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            let entries = read_directory_entries_sorted(temp.path()).expect("scan");
            assert_eq!(entries.len(), count);
            for entry in &entries {
                let position = readdir.iter().position(|name| *name == entry.file_name);
                assert_eq!(
                    Some(entry.readdir_index as usize),
                    position,
                    "{count} entries: {:?}",
                    entry.file_name
                );
            }
        }
    }

    #[test]
    fn every_relative_path_lies_below_the_working_directory() {
        let below = |path, anchor| path_below_anchor(Path::new(path), Path::new(anchor));
        for (path, anchor, expected) in [
            ("c", ".", "c"),
            ("c/d", ".", "c/d"),
            ("./c/d", ".", "c/d"),
            (".", ".", ""),
            ("c/d", "c", "d"),
            ("../c/d", "..", "c/d"),
        ] {
            let relative = below(path, anchor).expect("below the anchor");
            assert_eq!(relative, Path::new(expected), "{path} below {anchor}");
        }
        for (path, anchor) in [("..", "."), ("../c", "."), ("/c", "."), ("cd", "c")] {
            let error = below(path, anchor).expect_err("outside the anchor");
            assert_eq!(error.raw_os_error(), Some(EINVAL), "{path} below {anchor}");
        }
    }

    /// A scan that cannot be confined must fail, not list by path.
    #[test]
    fn a_directory_outside_the_anchor_is_not_listed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let anchor = temp.path().join("anchor");
        fs::create_dir(&anchor).expect("create anchor");
        read_entry_names(temp.path(), ScanRoot::Beneath(&anchor)).expect_err("outside");
        read_entry_names(temp.path(), ScanRoot::Unconfined).expect("listed by path");
    }

    #[test]
    fn compare_file_names_equal() {
        let a = OsStr::new("file.txt");
        let b = OsStr::new("file.txt");
        assert_eq!(compare_file_names(a, b), Ordering::Equal);
    }

    #[test]
    fn compare_file_names_less() {
        let a = OsStr::new("a.txt");
        let b = OsStr::new("b.txt");
        assert_eq!(compare_file_names(a, b), Ordering::Less);
    }

    #[test]
    fn compare_file_names_greater() {
        let a = OsStr::new("z.txt");
        let b = OsStr::new("a.txt");
        assert_eq!(compare_file_names(a, b), Ordering::Greater);
    }

    #[test]
    fn compare_file_names_prefix_is_less() {
        let a = OsStr::new("file");
        let b = OsStr::new("file.txt");
        assert_eq!(compare_file_names(a, b), Ordering::Less);
    }

    #[test]
    fn compare_file_names_empty_is_less() {
        let a = OsStr::new("");
        let b = OsStr::new("a");
        assert_eq!(compare_file_names(a, b), Ordering::Less);
    }

    #[test]
    fn compare_file_names_both_empty() {
        let a = OsStr::new("");
        let b = OsStr::new("");
        assert_eq!(compare_file_names(a, b), Ordering::Equal);
    }

    #[cfg(unix)]
    #[test]
    fn compare_file_names_case_sensitive() {
        let a = OsStr::new("A");
        let b = OsStr::new("a");
        // On Unix, 'A' (65) < 'a' (97) in byte comparison
        assert_eq!(compare_file_names(a, b), Ordering::Less);
    }

    #[test]
    fn compare_file_names_numeric_order() {
        let a = OsStr::new("file1");
        let b = OsStr::new("file2");
        assert_eq!(compare_file_names(a, b), Ordering::Less);
    }

    #[test]
    fn is_fifo_returns_false_for_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file.txt");
        std::fs::write(&path, b"content").expect("write");

        let metadata = std::fs::metadata(&path).expect("metadata");
        assert!(!is_fifo(metadata.file_type()));
    }

    #[test]
    fn is_fifo_returns_false_for_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let metadata = std::fs::metadata(temp.path()).expect("metadata");
        assert!(!is_fifo(metadata.file_type()));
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
    fn is_fifo_returns_true_for_fifo() {
        use rustix::fs::{CWD, FileType, Mode, makedev, mknodat};

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("test.fifo");
        mknodat(
            CWD,
            &path,
            FileType::Fifo,
            Mode::from_bits_truncate(0o600u32),
            makedev(0, 0),
        )
        .expect("mknodat fifo");

        let metadata = std::fs::symlink_metadata(&path).expect("metadata");
        assert!(is_fifo(metadata.file_type()));
    }

    #[cfg(unix)]
    #[test]
    fn is_fifo_returns_true_for_socket() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("test.sock");
        let _listener = UnixListener::bind(&path).expect("bind socket");

        let metadata = std::fs::symlink_metadata(&path).expect("metadata");
        assert!(is_fifo(metadata.file_type()));
    }

    #[test]
    fn is_device_returns_false_for_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file.txt");
        std::fs::write(&path, b"content").expect("write");

        let metadata = std::fs::metadata(&path).expect("metadata");
        assert!(!is_device(metadata.file_type()));
    }

    #[test]
    fn is_device_returns_false_for_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let metadata = std::fs::metadata(temp.path()).expect("metadata");
        assert!(!is_device(metadata.file_type()));
    }

    #[test]
    fn directory_entry_debug_contains_file_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("test.txt");
        std::fs::write(&path, b"content").expect("write");

        let metadata = std::fs::metadata(&path).expect("metadata");
        let entry = DirectoryEntry {
            file_name: OsString::from("test.txt"),
            path,
            metadata,
            readdir_index: 0,
        };

        let debug = format!("{entry:?}");
        assert!(debug.contains("DirectoryEntry"));
        assert!(debug.contains("test.txt"));
    }

    #[test]
    fn read_directory_entries_sorted_empty_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let result = read_directory_entries_sorted(temp.path());
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn read_directory_entries_sorted_single_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("single.txt");
        std::fs::write(&path, b"content").expect("write");

        let result = read_directory_entries_sorted(temp.path());
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name, OsString::from("single.txt"));
    }

    #[test]
    fn read_directory_entries_sorted_multiple_files_sorted() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("c.txt"), b"c").expect("write");
        std::fs::write(temp.path().join("a.txt"), b"a").expect("write");
        std::fs::write(temp.path().join("b.txt"), b"b").expect("write");

        let result = read_directory_entries_sorted(temp.path());
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].file_name, OsString::from("a.txt"));
        assert_eq!(entries[1].file_name, OsString::from("b.txt"));
        assert_eq!(entries[2].file_name, OsString::from("c.txt"));
    }

    #[test]
    fn read_directory_entries_sorted_includes_subdirectory() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("subdir")).expect("mkdir");
        std::fs::write(temp.path().join("file.txt"), b"content").expect("write");

        let result = read_directory_entries_sorted(temp.path());
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 2);
        // Check both entries exist (order depends on byte comparison)
        let names: Vec<_> = entries.iter().map(|e| e.file_name.clone()).collect();
        assert!(names.contains(&OsString::from("file.txt")));
        assert!(names.contains(&OsString::from("subdir")));
    }

    #[test]
    fn read_directory_entries_sorted_error_on_nonexistent() {
        let result = read_directory_entries_sorted(Path::new("/nonexistent/path/12345"));
        assert!(result.is_err());
    }

    #[test]
    fn read_directory_entries_sorted_metadata_is_populated() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file.txt");
        std::fs::write(&path, b"test content").expect("write");

        let result = read_directory_entries_sorted(temp.path());
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);

        // Check metadata is valid
        let entry = &entries[0];
        assert!(entry.metadata.is_file());
        assert_eq!(entry.metadata.len(), 12); // "test content" is 12 bytes
    }

    #[test]
    fn parallel_and_sequential_produce_identical_results() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Create enough files to trigger parallel path (> PARALLEL_THRESHOLD)
        for i in 0..50 {
            let name = format!("file_{i:03}.txt");
            std::fs::write(temp.path().join(&name), format!("content {i}")).expect("write");
        }
        // Add some directories too
        for i in 0..10 {
            let name = format!("dir_{i:02}");
            std::fs::create_dir(temp.path().join(&name)).expect("mkdir");
        }

        let parallel = super::read_directory_entries_sorted_parallel(
            temp.path(),
            &mut Vec::new(),
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        )
        .unwrap();
        let sequential = read_directory_entries_sorted_sequential(temp.path()).unwrap();

        assert_eq!(parallel.len(), sequential.len());
        for (p, s) in parallel.iter().zip(sequential.iter()) {
            assert_eq!(p.file_name, s.file_name);
            assert_eq!(p.path, s.path);
            assert_eq!(p.metadata.len(), s.metadata.len());
            assert_eq!(p.metadata.is_file(), s.metadata.is_file());
            assert_eq!(p.metadata.is_dir(), s.metadata.is_dir());
        }
    }

    #[test]
    fn parallel_small_directory_uses_sequential_path() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Create fewer files than PARALLEL_THRESHOLD
        for i in 0..5 {
            std::fs::write(temp.path().join(format!("file_{i}.txt")), b"content").expect("write");
        }

        // Should still work correctly (uses sequential path internally)
        let result = super::read_directory_entries_sorted_parallel(
            temp.path(),
            &mut Vec::new(),
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        );
        assert!(result.is_ok());
        let entries = result.unwrap();
        assert_eq!(entries.len(), 5);
    }

    #[test]
    fn parallel_maintains_sort_order() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Create files with names that would be out of order if not sorted
        let names = ["zebra.txt", "apple.txt", "mango.txt", "banana.txt"];
        for name in &names {
            std::fs::write(temp.path().join(name), b"content").expect("write");
        }

        // Also create enough files to potentially trigger parallel path
        for i in 0..40 {
            std::fs::write(temp.path().join(format!("file_{i:02}.txt")), b"content")
                .expect("write");
        }

        let result = super::read_directory_entries_sorted_parallel(
            temp.path(),
            &mut Vec::new(),
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        );
        assert!(result.is_ok());
        let entries = result.unwrap();

        // Verify entries are sorted
        for i in 1..entries.len() {
            let prev = &entries[i - 1].file_name;
            let curr = &entries[i].file_name;
            assert!(
                compare_file_names(prev, curr) != Ordering::Greater,
                "entries not sorted: {prev:?} > {curr:?}"
            );
        }
    }

    #[test]
    fn directory_entries_sort_non_directories_before_subdirectories() {
        // upstream: flist.c:3808 f_name_cmp() - within a directory, every
        // non-directory sorts before any subdirectory. Plain byte ordering
        // would interleave these as a_dir, b_file, c_dir, d_file; the upstream
        // key yields the two files first, then the two directories.
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("a_dir")).expect("create a_dir");
        std::fs::write(temp.path().join("b_file"), b"x").expect("write b_file");
        std::fs::create_dir(temp.path().join("c_dir")).expect("create c_dir");
        std::fs::write(temp.path().join("d_file"), b"x").expect("write d_file");

        let entries = super::read_directory_entries_sorted_parallel(
            temp.path(),
            &mut Vec::new(),
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        )
        .expect("read entries");
        let order: Vec<String> = entries
            .iter()
            .map(|e| e.file_name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(order, ["b_file", "d_file", "a_dir", "c_dir"]);
    }

    #[test]
    fn parallel_handles_symlinks() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Create target files
        for i in 0..35 {
            std::fs::write(temp.path().join(format!("target_{i}.txt")), b"content").expect("write");
        }

        // Create symlinks on Unix
        #[cfg(unix)]
        {
            for i in 0..10 {
                let target = temp.path().join(format!("target_{i}.txt"));
                let link = temp.path().join(format!("link_{i}.txt"));
                std::os::unix::fs::symlink(&target, &link).expect("symlink");
            }
        }

        let result = super::read_directory_entries_sorted_parallel(
            temp.path(),
            &mut Vec::new(),
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        );
        assert!(result.is_ok());

        // Verify symlinks are included with correct metadata (symlink_metadata, not target)
        #[cfg(unix)]
        {
            let entries = result.expect("scan succeeds");
            let symlink_entries: Vec<_> = entries
                .iter()
                .filter(|e| e.file_name.to_string_lossy().starts_with("link_"))
                .collect();
            assert_eq!(symlink_entries.len(), 10);
            for entry in symlink_entries {
                assert!(entry.metadata.file_type().is_symlink());
            }
        }
    }

    #[test]
    fn reuse_buffer_preserves_capacity_across_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir_a = temp.path().join("a");
        let dir_b = temp.path().join("b");
        std::fs::create_dir(&dir_a).expect("mkdir a");
        std::fs::create_dir(&dir_b).expect("mkdir b");

        for i in 0..10 {
            std::fs::write(dir_a.join(format!("file_{i}.txt")), b"content").expect("write a");
        }
        for i in 0..3 {
            std::fs::write(dir_b.join(format!("file_{i}.txt")), b"content").expect("write b");
        }

        let mut buf = Vec::new();
        assert_eq!(buf.capacity(), 0);

        let entries_a = super::read_directory_entries_sorted_reuse(
            &dir_a,
            &mut buf,
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(entries_a.len(), 10);
        // After draining, the buffer keeps its heap capacity.
        assert!(buf.capacity() >= 10);

        let saved_capacity = buf.capacity();
        let entries_b = super::read_directory_entries_sorted_reuse(
            &dir_b,
            &mut buf,
            super::ScanRoot::Unconfined,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(entries_b.len(), 3);
        // Capacity stays at the high-water mark from the larger directory.
        assert_eq!(buf.capacity(), saved_capacity);
    }
}
