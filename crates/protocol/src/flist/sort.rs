//! File list sorting for rsync protocol.
//!
//! Both sender and receiver must sort their file lists identically after
//! building/receiving them. This ensures NDX (file index) values match
//! on both sides.
//!
//! # Upstream Reference
//!
//! - `flist.c:flist_sort_and_clean()` - Sorts file list after build/receive
//! - `flist.c:f_name_cmp()` - File entry comparison function
//!
//! The sorting algorithm follows these rules (protocol 29+):
//! 1. "." (root directory marker) always comes first
//! 2. Files sort before directories at the same level
//! 3. Within each category (files or directories), sort alphabetically
//! 4. Directory contents immediately follow the directory entry
//!
//! At protocol < 29, upstream uses plain lexicographic byte comparison
//! without file-before-directory distinction, implicit trailing '/', or the
//! "."-sorts-first rule (that special case is gated on `t_PATH`, which pre-29
//! never produces).
//! upstream: flist.c:3814 - `protocol_version >= 29 ? t_PATH : t_ITEM`

use std::cmp::Ordering;

use memchr::memrchr;

use super::FileEntry;

/// Cached sort metadata for a file entry, precomputed once before sorting.
///
/// Avoids per-comparison `memrchr` and `is_dir()` calls during the O(n log n)
/// sort phase. For 100K entries (~1.7M comparisons), this eliminates ~3.4M
/// `memrchr` calls and ~3.4M mode bitmask checks.
#[derive(Clone, Copy)]
struct SortKey {
    index: u32,
    is_dir: bool,
    /// Whether the name is sent with a leading '/' ([`FileEntry::is_rooted`]).
    rooted: bool,
    /// Precomputed position of last '/' in name bytes, or `u32::MAX` if none.
    last_slash: u32,
}

impl SortKey {
    fn new(index: usize, entry: &FileEntry) -> Self {
        let bytes = entry.name_bytes();
        let last_slash = memrchr(b'/', &bytes).map_or(u32::MAX, |p| p as u32);
        Self {
            index: index as u32,
            is_dir: entry.is_dir(),
            rooted: entry.is_rooted(),
            last_slash,
        }
    }

    /// The key of a bare name of the given kind, for a lookup probe.
    fn for_name(bytes: &[u8], is_dir: bool) -> Self {
        Self {
            index: 0,
            is_dir,
            rooted: false,
            last_slash: memrchr(b'/', bytes).map_or(u32::MAX, |p| p as u32),
        }
    }

    fn has_slash_at_or_after(&self, pos: usize) -> bool {
        self.last_slash != u32::MAX && self.last_slash as usize >= pos
    }
}

/// Compares two file entries according to rsync's sorting rules.
///
/// This mirrors upstream's `f_name_cmp()` from `flist.c`.
///
/// # Sorting Rules (Protocol 29+)
///
/// 1. "." always sorts first (root directory marker)
/// 2. At each directory depth, non-directories (files, symlinks, etc.) sort BEFORE directories
/// 3. Directories are compared as if they have a trailing '/'
/// 4. Within the same type, sort by byte comparison
/// 5. Directory contents follow the directory entry
///
/// # Total Order Guarantee
///
/// This function implements a total order by using a canonical comparison
/// that is transitive: if a < b and b < c, then a < c.
///
/// # Performance
///
/// At the divergence point, the comparator must determine whether each entry
/// still has deeper path components (i.e., a '/' exists at or after position `i`).
/// Instead of scanning forward from `i` on every divergence (O(remaining_length)),
/// we precompute the last '/' position via `memrchr` once per call and answer
/// the query in O(1): `last_slash >= i` means a separator remains.
/// This matches upstream's approach of avoiding forward scans in `f_name_cmp()`
/// (upstream: flist.c:f_name_cmp()).
#[must_use]
pub fn compare_file_entries(a: &FileEntry, b: &FileEntry) -> Ordering {
    let key_a = SortKey::new(0, a);
    let key_b = SortKey::new(0, b);
    let bytes_a = a.name_bytes();
    let bytes_b = b.name_bytes();
    compare_with_keys(&bytes_a, &key_a, &bytes_b, &key_b)
}

/// Compares a list entry with a bare `name` of the given kind, as `f_name_cmp`
/// would compare it with an entry of that name, without building one.
pub(super) fn compare_entry_with_name(
    entry: &FileEntry,
    name: &[u8],
    name_is_dir: bool,
    protocol_pre29: bool,
) -> Ordering {
    let bytes = entry.name_bytes();
    if protocol_pre29 {
        return compare_names_pre29(&bytes, entry.is_rooted(), name, false);
    }
    let key_a = SortKey {
        rooted: entry.is_rooted(),
        ..SortKey::for_name(&bytes, entry.is_dir())
    };
    compare_with_keys(&bytes, &key_a, name, &SortKey::for_name(name, name_is_dir))
}

/// Compares two unrooted wire names of the given kinds as the receiver of a
/// list at that protocol sorts them.
///
/// For a writer that numbers entries it no longer holds, such as a local copy
/// recording a batch.
///
/// upstream: flist.c:3796-3940 `f_name_cmp()`.
#[must_use]
pub fn compare_wire_names(
    a: &[u8],
    a_is_dir: bool,
    b: &[u8],
    b_is_dir: bool,
    protocol_pre29: bool,
) -> Ordering {
    if protocol_pre29 {
        return compare_with_keys_pre29(a, b);
    }
    compare_with_keys(
        a,
        &SortKey::for_name(a, a_is_dir),
        b,
        &SortKey::for_name(b, b_is_dir),
    )
}

/// Compares two file entries using upstream's protocol < 29 `f_name_cmp`.
///
/// The pre-29 counterpart of [`compare_file_entries`]; see
/// `compare_with_keys_pre29` for the ordering rule.
///
/// Public because a receiver that keeps its list in wire order (`--iconv`)
/// must sort a view of it in the same order it would have sorted the list
/// below protocol 29, to search it as upstream searches `flist->sorted`.
#[must_use]
pub fn compare_file_entries_pre29(a: &FileEntry, b: &FileEntry) -> Ordering {
    compare_names_pre29(
        &a.name_bytes(),
        a.is_rooted(),
        &b.name_bytes(),
        b.is_rooted(),
    )
}

/// Protocol < 29 comparison of two names of which either may be rooted.
///
/// A rooted name is compared as the bytes it was sent as, leading '/'
/// included. Two rooted names share the slash, so their order is that of the
/// rest.
///
/// upstream: flist.c:3861-3864 - the dirname of a rooted top-level name is
/// empty, and `f_name_cmp()` supplies the '/' that follows it.
fn compare_names_pre29(a: &[u8], rooted_a: bool, b: &[u8], rooted_b: bool) -> Ordering {
    match (rooted_a, rooted_b) {
        (true, false) => compare_rooted_with_unrooted_pre29(a, b),
        (false, true) => compare_rooted_with_unrooted_pre29(b, a).reverse(),
        _ => compare_with_keys_pre29(a, b),
    }
}

/// Plain byte order of the rooted name `/` + `rooted` against `other`.
fn compare_rooted_with_unrooted_pre29(rooted: &[u8], other: &[u8]) -> Ordering {
    match other.split_first() {
        Some((first, rest)) => b'/'.cmp(first).then_with(|| rooted.cmp(rest)),
        None => Ordering::Greater,
    }
}

/// Protocol 29+ order of a rooted name - one sent with a leading '/' - against
/// the unrooted `other`. Returns where the rooted name sorts.
///
/// The receiver strips the slash only after its sort (upstream:
/// flist.c:3662-3674), so both sides order the two names with it in place.
fn compare_rooted_with_unrooted(other: &[u8], other_key: &SortKey) -> Ordering {
    // upstream: flist.c:3828-3840, flist.c:3855-3856 - a rooted name has a
    // dirname, which makes it a t_PATH. The "." root and a top-level
    // non-directory are t_ITEMs, and an item sorts ahead of a path.
    let other_is_path = other_key.is_dir || other_key.last_slash != u32::MAX;
    if other == b"." || !other_is_path {
        return Ordering::Greater;
    }
    // upstream: flist.c:3861-3864, flist.c:3922 - the rooted name's first
    // byte is its '/', compared with the first byte of the other path.
    b'/'.cmp(other.first().unwrap_or(&0))
}

/// Protocol < 29 comparison: plain byte-for-byte comparison without
/// file-before-directory distinction or implicit trailing '/'.
///
/// At protocol < 29, upstream `f_name_cmp()` uses `t_path = t_ITEM`,
/// meaning directories are NOT treated specially - no implicit trailing
/// slash, no files-before-dirs. This is a simple lexicographic sort.
/// upstream: flist.c:3814 - `protocol_version >= 29 ? t_PATH : t_ITEM`
///
/// There is also NO "." sorts-first rule here. Upstream's special case
/// (`flist.c:3820` and its `c2` twin at `:3833`) is gated on
/// `type1 == t_PATH`, and `t_path` is `t_ITEM` below protocol 29, so the
/// branch can never be taken. The root marker "." is compared as the plain
/// byte 0x2E, which puts every name starting below 0x2E (`!"#$%&'()*+,-`
/// and the control bytes) ahead of it. Sorting "." first regardless would
/// shift every subsequent NDX against a real pre-29 peer.
fn compare_with_keys_pre29(bytes_a: &[u8], bytes_b: &[u8]) -> Ordering {
    // Plain byte comparison - no file-before-dir, no implicit trailing '/',
    // no "." special case.
    // upstream: f_name_cmp() with t_path = t_ITEM treats all entries identically.
    bytes_a.cmp(bytes_b)
}

/// Inner comparison using precomputed sort keys.
///
/// Separated from `compare_file_entries` so the sort loop can pass cached
/// `SortKey` values without recomputing `memrchr` and `is_dir` per call.
fn compare_with_keys(bytes_a: &[u8], key_a: &SortKey, bytes_b: &[u8], key_b: &SortKey) -> Ordering {
    // Two rooted names share their leading '/', so they fall through and
    // sort as the rest of their bytes does.
    match (key_a.rooted, key_b.rooted) {
        (true, false) => return compare_rooted_with_unrooted(bytes_b, key_b),
        (false, true) => return compare_rooted_with_unrooted(bytes_a, key_a).reverse(),
        _ => {}
    }

    // "." always comes first
    match (bytes_a == b".", bytes_b == b".") {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }

    let a_is_dir = key_a.is_dir;
    let b_is_dir = key_b.is_dir;

    // Compare byte by byte, treating directory names as having an implicit
    // trailing '/' (so `dir` compares as `dir/`).
    let mut i = 0;
    loop {
        let ch_a = if i < bytes_a.len() {
            bytes_a[i]
        } else if i == bytes_a.len() && a_is_dir {
            b'/'
        } else {
            0
        };

        let ch_b = if i < bytes_b.len() {
            bytes_b[i]
        } else if i == bytes_b.len() && b_is_dir {
            b'/'
        } else {
            0
        };

        let a_done = i > bytes_a.len() || (i == bytes_a.len() && !a_is_dir);
        let b_done = i > bytes_b.len() || (i == bytes_b.len() && !b_is_dir);

        if a_done && b_done {
            return Ordering::Equal;
        }
        if a_done {
            return Ordering::Less;
        }
        if b_done {
            return Ordering::Greater;
        }

        if ch_a != ch_b {
            // At the divergence point, determine if each entry has deeper path
            // components remaining. Uses precomputed last_slash for O(1) lookup.
            let a_has_sep = key_a.has_slash_at_or_after(i);
            let b_has_sep = key_b.has_slash_at_or_after(i);

            // Entry is "directory-like at this level" if it has more path components
            // (separator found ahead) or if it's a directory entry in its final component
            let a_is_dir_here = a_has_sep || a_is_dir;
            let b_is_dir_here = b_has_sep || b_is_dir;

            // At each level, files sort before directories
            match (a_is_dir_here, b_is_dir_here) {
                (true, false) => return Ordering::Greater, // a is dir, b is file -> b first
                (false, true) => return Ordering::Less,    // a is file, b is dir -> a first
                _ => {}                                    // Same type, compare bytes
            }

            // Same type at this level - compare the effective bytes
            return ch_a.cmp(&ch_b);
        }

        i += 1;
    }
}

/// Sorts a file list in-place according to rsync's sorting rules.
///
/// Uses index-based sorting to minimize memory traffic: only 8-byte
/// indices are shuffled during comparisons, then a single permutation
/// pass moves the ~160-byte `FileEntry` values into their final positions.
/// This mirrors upstream rsync's approach of sorting a pointer array
/// (`sorted[]`) rather than moving `file_struct` data.
///
/// When `use_qsort` is true, uses an unstable sort (matching upstream's
/// `--qsort` which uses the C library `qsort()`). When false, uses a
/// stable merge sort (upstream's default).
///
/// # Upstream Reference
///
/// - `flist.c:flist_sort_and_clean()` - Called after `send_file_list()`
///   and `recv_file_list()` to sort entries.
/// - `flist.c:2178` `fsort()` - `if (use_qsort) qsort(...); else fsort_tmp(...);`
pub fn sort_file_list(file_list: &mut [FileEntry], use_qsort: bool, protocol_pre29: bool) {
    let n = file_list.len();
    if n <= 1 {
        return;
    }

    // Precompute sort keys (is_dir + last_slash) once per entry.
    // Eliminates ~3.4M memrchr calls for 100K entries (~1.7M comparisons * 2).
    let mut keys: Vec<SortKey> = file_list
        .iter()
        .enumerate()
        .map(|(i, e)| SortKey::new(i, e))
        .collect();

    if protocol_pre29 {
        // Protocol < 29: plain lexicographic sort, no file-before-dir.
        // upstream: flist.c:3814 - t_path = t_ITEM at protocol < 29.
        let cmp = |a: &SortKey, b: &SortKey| {
            let bytes_a = file_list[a.index as usize].name_bytes();
            let bytes_b = file_list[b.index as usize].name_bytes();
            compare_names_pre29(&bytes_a, a.rooted, &bytes_b, b.rooted)
        };
        if use_qsort {
            keys.sort_unstable_by(cmp);
        } else {
            keys.sort_by(cmp);
        }
    } else {
        let cmp = |a: &SortKey, b: &SortKey| {
            let bytes_a = file_list[a.index as usize].name_bytes();
            let bytes_b = file_list[b.index as usize].name_bytes();
            compare_with_keys(&bytes_a, a, &bytes_b, b)
        };
        if use_qsort {
            keys.sort_unstable_by(cmp);
        } else {
            keys.sort_by(cmp);
        }
    }

    // Apply the permutation in-place using cycle chasing.
    // Each element is moved exactly once. Uses a bitset (n/64 u64s)
    // instead of Vec<bool> (n bytes) to reduce memory and improve
    // cache behavior for the placed-tracking.
    let mut placed = vec![0u64; n.div_ceil(64)];
    for i in 0..n {
        let word = i / 64;
        let bit = 1u64 << (i % 64);
        let idx = keys[i].index as usize;
        if placed[word] & bit != 0 || idx == i {
            placed[word] |= bit;
            continue;
        }
        let mut j = i;
        loop {
            let target = keys[j].index as usize;
            let jw = j / 64;
            let jb = 1u64 << (j % 64);
            placed[jw] |= jb;
            if target == i {
                break;
            }
            file_list.swap(j, target);
            j = target;
        }
    }
}

/// Result of cleaning a file list.
#[derive(Debug, Clone, Default)]
pub struct CleanResult {
    /// Number of duplicate entries removed.
    pub duplicates_removed: usize,
    /// Number of directory flags merged.
    pub flags_merged: usize,
}

/// Resolves a duplicate-name pair during a file-list clean, single-sourcing the
/// upstream tie-break for both the receiver's [`flist_clean`] and the sender's
/// [`super::dual::DualFileList::dedup_with_parallel`].
///
/// `write` is the currently-kept entry, `read` the later duplicate. Returns
/// `true` when the caller must replace `write` with `read` (take the read
/// entry), `false` to keep `write`. Updates `stats` for the removed duplicate
/// and any merged directory flag.
///
/// # Upstream Reference
///
/// - `flist.c:3609-3626` - "If one is a dir and the other is not, we want to
///   keep the dir because it might have contents in the list. Otherwise keep
///   the first one." When both are dirs, upstream merges the vital flags into
///   the survivor (`fp->flags |= file->flags & (FLAG_TOP_DIR|FLAG_CONTENT_DIR)`).
pub(super) fn resolve_duplicate(
    write: &mut FileEntry,
    read: &FileEntry,
    stats: &mut CleanResult,
) -> bool {
    stats.duplicates_removed += 1;
    match (write.is_dir(), read.is_dir()) {
        // Keep the directory (read) over the plain file (write).
        (false, true) => true,
        // Keep the directory (write) over the plain file (read).
        (true, false) => false,
        // Both directories - keep the first and merge the vital flags into it.
        // upstream: flist.c:3628-3632 (!am_sender) `fp->flags |= file->flags &
        // (FLAG_TOP_DIR|FLAG_CONTENT_DIR); fp->flags &= file->flags |
        // ~FLAG_IMPLIED_DIR;`. oc holds FLAG_IMPLIED_DIR as a top directory
        // without content, so the survivor is implied only if both were, and
        // an implied copy contributes no FLAG_TOP_DIR.
        (true, true) => {
            let implied = |e: &FileEntry| e.top_dir() && !e.content_dir();
            let top = |e: &FileEntry| e.top_dir() && e.content_dir();
            let merged_top = top(write) || top(read) || (implied(write) && implied(read));
            let merged_content = write.content_dir() || read.content_dir();
            write.set_top_dir(merged_top);
            write.set_content_dir(merged_content);
            stats.flags_merged += 1;
            false
        }
        // Both plain entries - keep the first.
        (false, false) => false,
    }
}

/// Finds the active non-directory that has the same name as the directory at
/// `dir_idx` and sorts before it.
///
/// Files sort before every directory of their level, so any number of
/// unrelated files can lie between the two; only a search in sort order finds
/// the twin. Cleared slots keep their position and are stepped over.
///
/// # Upstream Reference
///
/// - `flist.c:3608-3615` - "Make sure that this directory doesn't duplicate a
///   non-directory earlier in the list." Upstream sets `file->mode = S_IFREG`
///   and calls `flist_find()` with `flist->high` at the previous kept entry.
/// - `flist.c:3383-3421` - `flist_find()`, a binary search that walks off
///   cleared slots.
fn find_regfile_dup(file_list: &[FileEntry], dir_idx: usize) -> Option<usize> {
    let dir = &file_list[dir_idx];
    let dir_name = dir.name_bytes();
    let probe = SortKey {
        rooted: dir.is_rooted(),
        ..SortKey::for_name(&dir_name, false)
    };
    let (mut low, mut high) = (0usize, dir_idx);
    while low < high {
        let mid = low + (high - low) / 2;
        let Some(at) = (mid..high).find(|&k| file_list[k].is_active()) else {
            high = mid;
            continue;
        };
        let name = file_list[at].name_bytes();
        match compare_with_keys(&name, &SortKey::new(at, &file_list[at]), &dir_name, &probe) {
            Ordering::Equal => return Some(at),
            Ordering::Less => low = at + 1,
            Ordering::Greater => high = mid,
        }
    }
    None
}

/// Cleans a sorted file list in-place by tombstoning duplicate names.
///
/// Mirrors upstream's duplicate-clean pass inside `flist_sort_and_clean()`.
/// The dropped duplicate is cleared in place (see [`FileEntry::tombstone`]) so
/// the array length and every NDX (file index) slot are preserved: the
/// receiver's numbering stays aligned with the sender's full un-deduped array.
/// The list is NOT compacted, truncated, or renumbered. Consumers iterate the
/// list and skip inactive slots.
///
/// # Sender vs receiver
///
/// A non-incremental sender (`am_sender && !inc_recurse`) skips the pass
/// entirely and transmits every entry as-is; the receiver's tombstones then
/// keep both sides aligned. The receiver (`am_sender == false`) always runs
/// the pass.
///
/// # Duplicate Handling Rules
///
/// When duplicate names are found:
/// 1. If one is a directory and the other isn't, keep the directory
///    (it may have contents in the list).
/// 2. If both are directories, keep the first and merge flags.
/// 3. Otherwise, keep the first entry.
///
/// # Arguments
///
/// * `file_list` - A sorted file list (call `sort_file_list` first).
/// * `am_sender` - `true` on the sending side.
/// * `inc_recurse` - `true` when INC_RECURSE is negotiated.
///
/// # Returns
///
/// A tuple of `(cleaned_list, CleanResult)` where `cleaned_list` has the same
/// length as the input, dropped duplicates tombstoned, and `CleanResult`
/// carries statistics.
///
/// # Upstream Reference
///
/// - `flist.c:3561-3649 flist_sort_and_clean()` - the sort + duplicate-clean.
/// - `flist.c:3576-3587` - `am_sender && !inc_recurse` skips the clean loop.
/// - `flist.c:3634 clear_file()` - the receiver tombstones the dropped slot.
#[must_use]
pub fn flist_clean(
    mut file_list: Vec<FileEntry>,
    am_sender: bool,
    inc_recurse: bool,
) -> (Vec<FileEntry>, CleanResult) {
    let len = file_list.len();
    let mut stats = CleanResult::default();
    if len == 0 {
        return (file_list, stats);
    }

    // upstream: flist.c:3595-3598 - a non-incremental sender sets `i = used - 1`
    // so the clean loop never runs; it transmits duplicates as-is so the
    // receiver's tombstones keep NDX aligned with this full array.
    if am_sender && !inc_recurse {
        return (file_list, stats);
    }

    // upstream: flist.c:3587-3594 - anchor `prev` on the first active entry.
    // A freshly sorted list has no tombstones, but scan defensively.
    let mut prev = 0usize;
    while prev < len && !file_list[prev].is_active() {
        prev += 1;
    }
    if prev >= len {
        return (file_list, stats);
    }

    let mut i = prev + 1;
    while i < len {
        if !file_list[i].is_active() {
            i += 1;
            continue;
        }

        // upstream: flist.c:3606-3617 - a duplicate is either the same name as
        // the previous kept entry, or (for a directory) an earlier same-named
        // non-dir found via flist_find(). Names compare as raw bytes
        // (`f_name_cmp()`), so distinct non-UTF-8 names never collide.
        let dup = if file_list[i].is_rooted() == file_list[prev].is_rooted()
            && file_list[i].name_bytes() == file_list[prev].name_bytes()
        {
            Some(prev)
        } else if file_list[i].is_dir() {
            find_regfile_dup(&file_list, i)
        } else {
            None
        };

        let Some(j) = dup else {
            prev = i;
            i += 1;
            continue;
        };

        // upstream: flist.c:3618-3646 - keep the directory over a plain file
        // (it may have contents in the list), else keep the first; the receiver
        // tombstones the dropped slot in place. `resolve_duplicate` returns
        // `true` when the later entry `i` wins.
        let (left, right) = file_list.split_at_mut(i);
        let take_read = resolve_duplicate(&mut left[j], &right[0], &mut stats);
        if take_read {
            file_list[j].tombstone();
            prev = i;
        } else {
            file_list[i].tombstone();
        }
        i += 1;
    }

    (file_list, stats)
}

/// Sorts and cleans a file list in one operation.
///
/// Combines `sort_file_list` and `flist_clean` for convenience.
/// When `use_qsort` is true, uses unstable sort matching upstream `--qsort`.
///
/// # Upstream Reference
///
/// - `flist.c:flist_sort_and_clean()` - The combined operation
#[must_use]
pub fn sort_and_clean_file_list(
    mut file_list: Vec<FileEntry>,
    use_qsort: bool,
    protocol_pre29: bool,
    am_sender: bool,
    inc_recurse: bool,
) -> (Vec<FileEntry>, CleanResult) {
    sort_file_list(&mut file_list, use_qsort, protocol_pre29);
    flist_clean(file_list, am_sender, inc_recurse)
}

/// Apply a precomputed sort permutation to two parallel slices in lockstep.
///
/// `source_indices[i] = j` encodes "the entry at position `j` in the source
/// becomes the entry at position `i` after sorting." Both slices must have
/// equal length matching `source_indices.len()`. Used by the generator's
/// file-list sort to reorder a [`FileEntry`] (or arena header) slice alongside
/// a parallel `Vec<PathBuf>` so both stay aligned after an indirect sort.
///
/// Cycle-following algorithm performs `O(n)` swaps and allocates a single
/// destination-permutation vector of length `n`; no per-element clones.
///
/// # Upstream Reference
///
/// - `flist.c:f_name_cmp()` - upstream sorts the file list in-place;
///   we sort via indirect permutation to avoid `O(n)` clones of `FileEntry`.
pub fn apply_permutation_in_place<A, B>(
    slice_a: &mut [A],
    slice_b: &mut [B],
    source_indices: Vec<usize>,
) {
    let n = slice_a.len();
    debug_assert_eq!(slice_b.len(), n);
    debug_assert_eq!(source_indices.len(), n);

    if n == 0 {
        return;
    }

    let mut dest_perm = vec![0; n];
    for (new_pos, &old_pos) in source_indices.iter().enumerate() {
        dest_perm[old_pos] = new_pos;
    }

    for i in 0..n {
        while dest_perm[i] != i {
            let j = dest_perm[i];
            slice_a.swap(i, j);
            slice_b.swap(i, j);
            dest_perm.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_file(name: &str) -> FileEntry {
        FileEntry::new_file(name.into(), 0, 0o644)
    }

    fn make_dir(name: &str) -> FileEntry {
        FileEntry::new_directory(name.into(), 0o755)
    }

    #[test]
    fn dot_always_first() {
        let dot = make_dir(".");
        let file = make_file("abc.txt");
        assert_eq!(compare_file_entries(&dot, &file), Ordering::Less);
        assert_eq!(compare_file_entries(&file, &dot), Ordering::Greater);
    }

    #[test]
    fn files_before_dirs_at_same_level() {
        let file = make_file("zebra.txt");
        let dir = make_dir("aardvark");
        // Even though 'a' < 'z' alphabetically, files come before dirs
        assert_eq!(compare_file_entries(&file, &dir), Ordering::Less);
    }

    #[test]
    fn alphabetical_within_files() {
        let a = make_file("a.txt");
        let b = make_file("b.txt");
        assert_eq!(compare_file_entries(&a, &b), Ordering::Less);
    }

    #[test]
    fn alphabetical_within_dirs() {
        let a = make_dir("adir");
        let b = make_dir("bdir");
        assert_eq!(compare_file_entries(&a, &b), Ordering::Less);
    }

    #[test]
    fn dir_contents_follow_dir() {
        let dir = make_dir("subdir");
        let file_in_dir = make_file("subdir/file.txt");
        assert_eq!(compare_file_entries(&dir, &file_in_dir), Ordering::Less);
    }

    #[test]
    fn nested_dir_contents() {
        let parent = make_dir("a");
        let child = make_dir("a/b");
        let grandchild = make_file("a/b/c.txt");
        assert_eq!(compare_file_entries(&parent, &child), Ordering::Less);
        assert_eq!(compare_file_entries(&child, &grandchild), Ordering::Less);
    }

    #[test]
    fn sort_mixed_entries() {
        let mut entries = vec![
            make_file("test.txt"),
            make_dir("subdir"),
            make_file("subdir/file.txt"),
            make_file("another.txt"),
            make_dir("."),
        ];

        sort_file_list(&mut entries, false, false);

        let mut names = Vec::with_capacity(entries.len());
        names.extend(entries.iter().map(FileEntry::name));
        assert_eq!(
            names,
            vec![".", "another.txt", "test.txt", "subdir", "subdir/file.txt"]
        );
    }

    #[test]
    fn sort_files_at_root_before_nested() {
        let mut entries = vec![make_file("z.txt"), make_file("a/nested.txt"), make_dir("a")];

        sort_file_list(&mut entries, false, false);

        let mut names = Vec::with_capacity(entries.len());
        names.extend(entries.iter().map(FileEntry::name));
        // z.txt is a file at root, so it comes before the 'a' directory
        assert_eq!(names, vec!["z.txt", "a", "a/nested.txt"]);
    }

    // flist_clean tests

    /// Names of the active (non-tombstone) entries, in array order.
    fn active_names(list: &[FileEntry]) -> Vec<&str> {
        list.iter()
            .filter(|e| e.is_active())
            .map(FileEntry::name)
            .collect()
    }

    #[test]
    fn flist_clean_empty_list() {
        let entries: Vec<FileEntry> = vec![];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert!(cleaned.is_empty());
        assert_eq!(stats.duplicates_removed, 0);
        assert_eq!(stats.flags_merged, 0);
    }

    #[test]
    fn flist_clean_no_duplicates() {
        let entries = vec![make_file("a.txt"), make_file("b.txt"), make_dir("c")];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(cleaned.len(), 3);
        assert!(cleaned.iter().all(FileEntry::is_active));
        assert_eq!(stats.duplicates_removed, 0);
    }

    /// The receiver must TOMBSTONE dropped duplicates in place, preserving the
    /// array length and every NDX slot, rather than compacting and renumbering.
    /// A shorter list would desync the receiver's NDX from an upstream sender's
    /// full un-deduped array (received "non-regular file" / silent corruption).
    /// upstream: flist.c:3645 clear_file() drops the slot without moving others.
    #[test]
    fn flist_clean_tombstones_file_duplicates_in_place() {
        // Two files with same name - keep first, tombstone the second slot.
        let entries = vec![make_file("a.txt"), make_file("a.txt"), make_file("b.txt")];
        let (cleaned, stats) = flist_clean(entries, false, false);
        // Length and NDX slots preserved.
        assert_eq!(cleaned.len(), 3);
        assert_eq!(stats.duplicates_removed, 1);
        // Slot 0 kept, slot 1 tombstoned, slot 2 kept.
        assert!(cleaned[0].is_active());
        assert_eq!(cleaned[0].name(), "a.txt");
        assert!(!cleaned[1].is_active());
        assert!(cleaned[2].is_active());
        assert_eq!(cleaned[2].name(), "b.txt");
        assert_eq!(active_names(&cleaned), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn flist_clean_keeps_dir_over_file() {
        // Directory vs file with same name - keep directory, tombstone the file.
        let entries = vec![make_file("item"), make_dir("item")];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(cleaned.len(), 2);
        assert_eq!(stats.duplicates_removed, 1);
        // The file slot (0) is tombstoned; the dir survives at slot 1 so its
        // NDX still matches the sender's directory entry.
        assert!(!cleaned[0].is_active());
        assert!(cleaned[1].is_active());
        assert!(cleaned[1].is_dir());
    }

    #[test]
    fn flist_clean_keeps_dir_over_file_reverse_order() {
        // Directory first, then file with same name - still keep the directory.
        let entries = vec![make_dir("item"), make_file("item")];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(cleaned.len(), 2);
        assert_eq!(stats.duplicates_removed, 1);
        assert!(cleaned[0].is_active());
        assert!(cleaned[0].is_dir());
        assert!(!cleaned[1].is_active());
    }

    #[test]
    fn flist_clean_merges_directory_flags() {
        // Two directories with same name - merge flags, keep first.
        let mut dir1 = make_dir("subdir");
        dir1.set_content_dir(false);
        let dir2 = make_dir("subdir"); // content_dir is true by default
        let entries = vec![dir1, dir2];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(cleaned.len(), 2);
        assert_eq!(stats.duplicates_removed, 1);
        assert_eq!(stats.flags_merged, 1);
        // Survivor at slot 0 with the merged content-dir flag; slot 1 tombstoned.
        assert!(cleaned[0].is_active());
        assert!(cleaned[0].content_dir());
        assert!(!cleaned[1].is_active());
    }

    #[test]
    fn flist_clean_merges_top_dir_flag() {
        // A duplicate directory carrying TOP_DIR must pass that flag to the
        // survivor: TOP_DIR scopes --delete, so dropping it on merge would
        // wrongly make the surviving directory eligible for deletion.
        // upstream: flist.c:3631 `fp->flags |= file->flags & FLAG_TOP_DIR`.
        let mut dir1 = make_dir("subdir");
        dir1.set_top_dir(false);
        let mut dir2 = make_dir("subdir");
        dir2.set_top_dir(true);
        let entries = vec![dir1, dir2];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(stats.flags_merged, 1);
        assert!(cleaned[0].is_active());
        assert!(cleaned[0].top_dir(), "survivor must inherit TOP_DIR");
        assert!(!cleaned[1].is_active());
    }

    /// `-R d/ d/a/b/` lists `d/a` twice: implied by the second operand and
    /// recursed into from the first. Neither names it on the command line, so
    /// the survivor has content but is no top directory, in either order.
    ///
    /// upstream: flist.c:1480-1485 with the merge at flist.c:3628-3632.
    #[test]
    fn flist_clean_keeps_an_implied_parent_out_of_the_top_dirs() {
        // (top, content) of the pair, and of the survivor. (true, false) is an
        // implied parent.
        for (first, second, merged) in [
            ((true, false), (false, true), (false, true)),
            ((false, true), (true, false), (false, true)),
            ((true, false), (true, true), (true, true)),
            ((true, true), (true, false), (true, true)),
            ((true, false), (true, false), (true, false)),
            ((true, false), (false, false), (false, false)),
        ] {
            let entries = [first, second]
                .map(|(top, content)| {
                    let mut dir = make_dir("d/a");
                    dir.set_top_dir(top);
                    dir.set_content_dir(content);
                    dir
                })
                .to_vec();
            let (cleaned, _) = flist_clean(entries, false, false);
            assert_eq!(
                (cleaned[0].top_dir(), cleaned[0].content_dir()),
                merged,
                "{first:?} then {second:?}"
            );
        }
    }

    #[test]
    fn flist_clean_multiple_duplicates() {
        let entries = vec![
            make_file("a.txt"),
            make_file("a.txt"),
            make_file("a.txt"),
            make_file("b.txt"),
        ];
        let (cleaned, stats) = flist_clean(entries, false, false);
        // Length preserved; two slots tombstoned.
        assert_eq!(cleaned.len(), 4);
        assert_eq!(stats.duplicates_removed, 2);
        assert!(cleaned[0].is_active());
        assert!(!cleaned[1].is_active());
        assert!(!cleaned[2].is_active());
        assert!(cleaned[3].is_active());
        assert_eq!(active_names(&cleaned), vec!["a.txt", "b.txt"]);
    }

    /// A non-incremental SENDER must skip the clean pass entirely and transmit
    /// duplicates as-is; otherwise it would ship fewer entries than the receiver
    /// tombstones, desyncing the wire NDX. upstream: flist.c:3595-3598.
    #[test]
    fn flist_clean_sender_noninc_skips_dedup() {
        let entries = vec![make_file("dup"), make_file("dup"), make_file("z")];
        let (kept, stats) = flist_clean(entries, true, false);
        assert_eq!(stats.duplicates_removed, 0);
        // Nothing tombstoned: all three transmitted as-is.
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(FileEntry::is_active));
        assert_eq!(active_names(&kept), vec!["dup", "dup", "z"]);
    }

    /// An incremental sender still cleans (upstream `!am_sender || inc_recurse`).
    #[test]
    fn flist_clean_sender_inc_recurse_still_cleans() {
        let entries = vec![make_file("dup"), make_file("dup"), make_file("z")];
        let (cleaned, stats) = flist_clean(entries, true, true);
        assert_eq!(stats.duplicates_removed, 1);
        assert_eq!(cleaned.len(), 3);
        assert!(!cleaned[1].is_active());
    }

    /// A directory that duplicates a NON-ADJACENT same-named non-dir (separated
    /// by an entry that sorts before the dir's implicit trailing '/') must still
    /// be detected and the file dropped. upstream: flist.c:3608-3615 flist_find()
    /// as-regfile. This is the #145 half of the fix.
    #[test]
    fn flist_clean_dir_dups_nonadjacent_regfile() {
        // Sorted order: file "item" < file "item!" < dir "item" (= "item/").
        let mut entries = vec![make_file("item"), make_file("item!"), make_dir("item")];
        sort_file_list(&mut entries, false, false);
        assert_eq!(active_names(&entries), vec!["item", "item!", "item"]);
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(cleaned.len(), 3);
        assert_eq!(stats.duplicates_removed, 1);
        // The non-adjacent file "item" is tombstoned; "item!" and the dir survive.
        let survivors: Vec<(&str, bool)> = cleaned
            .iter()
            .filter(|e| e.is_active())
            .map(|e| (e.name(), e.is_dir()))
            .collect();
        assert_eq!(survivors, vec![("item!", false), ("item", true)]);
    }

    /// A directory must win over a same-named file however many unrelated
    /// files sort between the two. Files sort before every directory of their
    /// level, so the twin of dir `n` can sit any distance back; when the file
    /// survives, the receiver creates it and every entry below `n/` fails.
    /// upstream: flist.c:3608-3615 - `flist_find()` binary-searches for it.
    #[test]
    fn flist_clean_dir_dups_regfile_behind_unrelated_files() {
        let mut entries = vec![
            make_file("n"),
            make_file("p"),
            make_file("q"),
            make_dir("n"),
            make_file("n/k"),
        ];
        sort_file_list(&mut entries, false, false);
        assert_eq!(active_names(&entries), vec!["n", "p", "q", "n", "n/k"]);
        let (cleaned, stats) = flist_clean(entries, false, true);
        assert_eq!(stats.duplicates_removed, 1);
        let survivors: Vec<(&str, bool)> = cleaned
            .iter()
            .filter(|e| e.is_active())
            .map(|e| (e.name(), e.is_dir()))
            .collect();
        assert_eq!(
            survivors,
            vec![("p", false), ("q", false), ("n", true), ("n/k", false)]
        );
        assert!(!cleaned[0].is_active(), "the file keeps its slot, cleared");
    }

    /// The search for a directory's file twin must step over slots an earlier
    /// duplicate already cleared, and must not mistake a same-named directory
    /// for the twin.
    #[test]
    fn flist_clean_dir_dups_regfile_past_cleared_slots() {
        let mut entries = vec![
            make_file("n"),
            make_file("p"),
            make_file("p"),
            make_dir("m"),
            make_dir("n"),
            make_dir("n"),
        ];
        sort_file_list(&mut entries, false, false);
        let (cleaned, stats) = flist_clean(entries, false, true);
        assert_eq!(stats.duplicates_removed, 3);
        let survivors: Vec<(&str, bool)> = cleaned
            .iter()
            .filter(|e| e.is_active())
            .map(|e| (e.name(), e.is_dir()))
            .collect();
        assert_eq!(survivors, vec![("p", false), ("m", true), ("n", true)]);
    }

    /// Two distinct names that are not valid UTF-8 must both survive the clean
    /// pass. Upstream compares raw name bytes (flist.c:3606 `f_name_cmp()`), so
    /// `f\xef` and `g\xef` are different entries; a lossy comparison that maps
    /// every non-UTF-8 name to the same string would tombstone the second one
    /// and the receiver would silently skip it with exit code 0.
    #[cfg(unix)]
    #[test]
    fn flist_clean_keeps_distinct_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let named = |bytes: &[u8]| FileEntry::new_file(OsStr::from_bytes(bytes).into(), 0, 0o644);
        let entries = vec![named(b"f\xef"), named(b"g\xef"), make_file("ok")];
        let (cleaned, stats) = flist_clean(entries, false, false);
        assert_eq!(stats.duplicates_removed, 0);
        assert!(cleaned.iter().all(FileEntry::is_active));
        assert_eq!(&*cleaned[1].name_bytes(), b"g\xef");
    }

    #[test]
    fn sort_and_clean_combined() {
        let entries = vec![
            make_file("z.txt"),
            make_dir("a"),
            make_file("a.txt"),
            make_file("a.txt"), // duplicate
        ];
        let (cleaned, stats) = sort_and_clean_file_list(entries, false, false, false, false);
        assert_eq!(stats.duplicates_removed, 1);
        // One slot tombstoned; length preserved.
        assert_eq!(cleaned.len(), 4);
        assert_eq!(active_names(&cleaned), vec!["a.txt", "z.txt", "a"]);
    }

    /// Comprehensive edge-case sort order golden test.
    ///
    /// Captures the exact expected ordering for tricky cases involving
    /// deep nesting, shared prefixes, file-vs-directory at same level,
    /// and implicit trailing slashes. Any change to the comparator that
    /// alters this ordering would break wire compatibility (NDX mismatch).
    #[test]
    fn sort_order_golden_comprehensive() {
        let mut entries = vec![
            // Root-level files
            make_file("a"),
            make_file("b.txt"),
            make_file("z"),
            // Root-level dirs
            make_dir("a"),
            make_dir("ab"),
            make_dir("b"),
            // Files that share prefix with dirs
            make_file("ab.txt"),
            make_file("a/file.txt"),
            make_file("a/z.txt"),
            // Nested dirs
            make_dir("a/sub"),
            make_file("a/sub/deep.txt"),
            // Dir with name that is prefix of another dir
            make_dir("a/sub/deep"),
            make_file("a/sub/deep/leaf.txt"),
            // Same-depth file vs dir disambiguation
            make_file("b/file.txt"),
            make_dir("b/dir"),
            make_file("b/dir/inner.txt"),
            // "." root marker
            make_dir("."),
            // Paths with shared multi-component prefixes
            make_dir("x/y"),
            make_file("x/y/a.txt"),
            make_file("x/y/b.txt"),
            make_dir("x/y/c"),
            make_file("x/y/c/d.txt"),
            make_file("x/z.txt"),
            make_dir("x"),
        ];

        sort_file_list(&mut entries, false, false);

        let names: Vec<&str> = entries.iter().map(FileEntry::name).collect();
        assert_eq!(
            names,
            vec![
                ".",
                // Root files before root dirs
                "a",
                "ab.txt",
                "b.txt",
                "z",
                // Root dir "a" and its contents
                "a",          // dir
                "a/file.txt", // file in a/
                "a/z.txt",    // file in a/
                "a/sub",      // dir in a/
                "a/sub/deep.txt",
                "a/sub/deep",          // dir
                "a/sub/deep/leaf.txt", // file in a/sub/deep/
                // Root dir "ab"
                "ab",
                // Root dir "b" and its contents
                "b",
                "b/file.txt",
                "b/dir",
                "b/dir/inner.txt",
                // Root dir "x" and its contents
                "x",
                "x/z.txt",
                "x/y",
                "x/y/a.txt",
                "x/y/b.txt",
                "x/y/c",
                "x/y/c/d.txt",
            ]
        );
    }

    /// Tests that a file named "foo" (non-dir) sorts before dir "foo" at
    /// the same level, because files sort before directories.
    #[test]
    fn file_before_same_name_dir() {
        let file = make_file("item");
        let dir = make_dir("item");
        assert_eq!(compare_file_entries(&file, &dir), Ordering::Less);
        assert_eq!(compare_file_entries(&dir, &file), Ordering::Greater);
    }

    /// Tests deeply nested paths with long shared prefixes.
    #[test]
    fn deep_nesting_shared_prefix() {
        let deep_file = make_file("a/b/c/d/e/f/g.txt");
        let deep_dir = make_dir("a/b/c/d/e/f/g");
        // File sorts before dir with same name
        assert_eq!(compare_file_entries(&deep_file, &deep_dir), Ordering::Less);

        let sibling_file = make_file("a/b/c/d/e/f/h.txt");
        // g.txt < h.txt alphabetically, both are files at same depth
        assert_eq!(
            compare_file_entries(&deep_file, &sibling_file),
            Ordering::Less
        );

        // Dir g/ sorts after file h.txt (dirs after files at same level)
        assert_eq!(
            compare_file_entries(&deep_dir, &sibling_file),
            Ordering::Greater
        );
    }

    /// Verifies that `use_qsort=true` produces the same ordering as the default
    /// stable sort. The comparison function is identical; only sort stability differs.
    #[test]
    fn qsort_flag_produces_correct_order() {
        let entries = vec![
            make_file("test.txt"),
            make_dir("subdir"),
            make_file("subdir/file.txt"),
            make_file("another.txt"),
            make_dir("."),
        ];

        let mut stable_entries = entries.clone();
        sort_file_list(&mut stable_entries, false, false);

        let mut qsort_entries = entries;
        sort_file_list(&mut qsort_entries, true, false);

        // With no duplicate keys, both algorithms must produce the same result
        let stable_names: Vec<&str> = stable_entries.iter().map(FileEntry::name).collect();
        let qsort_names: Vec<&str> = qsort_entries.iter().map(FileEntry::name).collect();
        assert_eq!(stable_names, qsort_names);
    }

    /// Verifies that `sort_and_clean_file_list` works with `use_qsort=true`.
    #[test]
    fn sort_and_clean_with_qsort() {
        let entries = vec![
            make_file("z.txt"),
            make_dir("a"),
            make_file("a.txt"),
            make_file("a.txt"), // duplicate
        ];
        let (cleaned, stats) = sort_and_clean_file_list(entries, true, false, false, false);
        assert_eq!(stats.duplicates_removed, 1);
        assert_eq!(cleaned.len(), 4);
        let names: Vec<&str> = cleaned
            .iter()
            .filter(|e| e.is_active())
            .map(FileEntry::name)
            .collect();
        assert_eq!(names, vec!["a.txt", "z.txt", "a"]);
    }

    // Protocol < 29 sort tests

    /// Protocol < 29: directories do NOT sort after files at the same level.
    /// Plain lexicographic byte comparison, no implicit trailing '/'.
    /// upstream: flist.c:3814 - `t_path = t_ITEM` at protocol < 29.
    #[test]
    fn pre29_no_files_before_dirs() {
        let mut entries = vec![make_file("zebra.txt"), make_dir("aardvark")];
        sort_file_list(&mut entries, false, true);
        let names: Vec<&str> = entries.iter().map(FileEntry::name).collect();
        // At proto < 29: pure alphabetical, 'a' < 'z', so dir "aardvark" first
        assert_eq!(names, vec!["aardvark", "zebra.txt"]);
    }

    /// Protocol < 29 has NO "."-sorts-first rule: "." is compared as the plain
    /// byte 0x2E, so any name whose first byte is below 0x2E sorts BEFORE it.
    ///
    /// Upstream's special case (`flist.c:3831`, `:3833`) is gated on
    /// `type1 == t_PATH`, and `t_path` is `t_ITEM` below protocol 29, so it can
    /// never fire. Because "." is entry 0 of nearly every transfer
    /// (`flist.c:send_file_list()`), hoisting it unconditionally would shift every later
    /// NDX against a real pre-29 peer - wrong contents written under wrong
    /// names, or "received non-regular file".
    #[test]
    fn pre29_dot_is_a_plain_byte_not_a_special_case() {
        let dot = make_dir(".").name_bytes().to_vec();
        // '!' (0x21), '-' (0x2D) and control bytes all sort below '.' (0x2E).
        for earlier in ["!bang", "-dash", "+plus"] {
            let other = make_file(earlier).name_bytes().to_vec();
            assert_eq!(
                compare_with_keys_pre29(&other, &dot),
                Ordering::Less,
                "{earlier} must sort before \".\" at protocol < 29"
            );
            assert_eq!(compare_with_keys_pre29(&dot, &other), Ordering::Greater);
        }
        // Names above 0x2E still sort after ".", as plain byte order dictates.
        let later = make_file("abc.txt").name_bytes().to_vec();
        assert_eq!(compare_with_keys_pre29(&dot, &later), Ordering::Less);
        assert_eq!(compare_with_keys_pre29(&dot, &dot), Ordering::Equal);
    }

    /// A writer that numbers entries by name alone must get the order the list
    /// itself is sorted in, at either protocol (flist.c:3814).
    #[test]
    fn wire_names_sort_like_the_list_they_number() {
        for (pre29, expected) in [
            (true, ["!x", ".", "d", "d-y", "d.x", "d/b", "new"]),
            (false, [".", "!x", "d-y", "d.x", "new", "d", "d/b"]),
        ] {
            let mut entries: Vec<FileEntry> = ["new", "d/b", "d.x", "d-y", "!x"]
                .into_iter()
                .map(make_file)
                .chain([make_dir("d"), make_dir(".")])
                .collect();
            let mut names: Vec<(Vec<u8>, bool)> = entries
                .iter()
                .map(|e| (e.name_bytes().to_vec(), e.is_dir()))
                .collect();
            sort_file_list(&mut entries, false, pre29);
            names.sort_by(|a, b| compare_wire_names(&a.0, a.1, &b.0, b.1, pre29));
            let listed: Vec<&str> = entries.iter().map(FileEntry::name).collect();
            assert_eq!(listed, expected, "list, pre29 = {pre29}");
            let numbered: Vec<&[u8]> = names.iter().map(|n| n.0.as_slice()).collect();
            let expected: Vec<&[u8]> = expected.iter().map(|n| n.as_bytes()).collect();
            assert_eq!(numbered, expected, "names, pre29 = {pre29}");
        }
    }

    /// Golden ordering captured from real upstream rsync 3.4.4 for the same
    /// corpus, via `rsync --protocol=N -r --list-only`:
    ///
    /// ```text
    /// protocol 28: !bang  -dash  .  abc.txt  sub  sub/x
    /// protocol 32: .  !bang  -dash  abc.txt  sub  sub/x
    /// ```
    ///
    /// At protocol 28 the "." root marker sits between `-dash` (0x2D) and
    /// `abc.txt` (0x61) - exactly where plain byte order puts 0x2E. Only at
    /// protocol 29+ is it hoisted to the front by the `t_PATH` special case.
    #[test]
    fn pre29_low_byte_name_sorts_ahead_of_dot_root() {
        let build = || {
            vec![
                make_dir("."),
                make_file("!bang"),
                make_file("-dash"),
                make_file("abc.txt"),
                make_dir("sub"),
                make_file("sub/x"),
            ]
        };

        let mut pre29 = build();
        sort_file_list(&mut pre29, false, true);
        let names: Vec<&str> = pre29.iter().map(FileEntry::name).collect();
        assert_eq!(
            names,
            vec!["!bang", "-dash", ".", "abc.txt", "sub", "sub/x"]
        );

        // Protocol 29+ keeps the "." special case (upstream flist.c:3831).
        let mut modern = build();
        sort_file_list(&mut modern, false, false);
        let names: Vec<&str> = modern.iter().map(FileEntry::name).collect();
        assert_eq!(
            names,
            vec![".", "!bang", "-dash", "abc.txt", "sub", "sub/x"]
        );
    }

    /// Protocol < 29: mixed files and dirs sort in pure alphabetical order.
    #[test]
    fn pre29_sort_mixed_entries() {
        let mut entries = vec![
            make_file("test.txt"),
            make_dir("subdir"),
            make_file("subdir/file.txt"),
            make_file("another.txt"),
            make_dir("."),
        ];

        sort_file_list(&mut entries, false, true);

        let names: Vec<&str> = entries.iter().map(FileEntry::name).collect();
        // Proto < 29: "." first, then pure byte order
        assert_eq!(
            names,
            vec![".", "another.txt", "subdir", "subdir/file.txt", "test.txt"]
        );
    }

    /// Protocol < 29 golden test matching the comprehensive scenario.
    /// At proto < 29, dirs and files interleave alphabetically.
    #[test]
    fn pre29_sort_order_golden() {
        let mut entries = vec![
            make_file("a"),
            make_file("b.txt"),
            make_file("z"),
            make_dir("a"),
            make_dir("ab"),
            make_dir("b"),
            make_file("ab.txt"),
            make_file("a/file.txt"),
            make_dir("."),
        ];

        sort_file_list(&mut entries, false, true);

        let names: Vec<&str> = entries.iter().map(FileEntry::name).collect();
        // Pure lexicographic: "." first, then byte order.
        // File "a" and dir "a" have same name - stable sort keeps file first.
        assert_eq!(
            names,
            vec![
                ".",
                "a",
                "a",
                "a/file.txt",
                "ab",
                "ab.txt",
                "b",
                "b.txt",
                "z"
            ]
        );
    }

    /// An entry whose name is sent with a leading slash.
    fn rooted(mut entry: FileEntry) -> FileEntry {
        entry.set_rooted(true);
        entry
    }

    fn names_with_roots(list: &[FileEntry]) -> Vec<(&str, bool)> {
        list.iter().map(|e| (e.name(), e.is_rooted())).collect()
    }

    /// WHY: both sides number the list by this order, and rsync 3.5.2 sorts a
    /// `--relative` list before the receiver strips the leading slashes
    /// (flist.c:3319, flist.c:3662-3674). The order below is the one a 3.5.2
    /// receiver itemized for `rsync -aR /tmp/x/src/ abc/b zzz/c host:dst/`:
    /// the rooted names first, because '/' sorts ahead of 'a'. Sorting the
    /// stripped names instead puts `abc` ahead of `tmp` and shifts every NDX.
    #[test]
    fn rooted_names_sort_with_their_leading_slash() {
        let mut list = vec![
            make_dir("zzz"),
            make_file("zzz/c"),
            make_dir("abc"),
            make_file("abc/b"),
            rooted(make_dir("tmp/x/src/sub")),
            rooted(make_file("tmp/x/src/sub/f")),
            rooted(make_file("tmp/x/src/t")),
            rooted(make_dir("tmp/x/src")),
            rooted(make_dir("tmp/x")),
            rooted(make_dir("tmp")),
        ];

        sort_file_list(&mut list, false, false);

        assert_eq!(
            names_with_roots(&list),
            [
                ("tmp", true),
                ("tmp/x", true),
                ("tmp/x/src", true),
                ("tmp/x/src/t", true),
                ("tmp/x/src/sub", true),
                ("tmp/x/src/sub/f", true),
                ("abc", false),
                ("abc/b", false),
                ("zzz", false),
                ("zzz/c", false),
            ]
        );
    }

    /// WHY: a rooted name has a dirname, so `f_name_cmp()` makes it a t_PATH
    /// (flist.c:3837-3840). The `.` root and a top-level non-directory are
    /// t_ITEMs and sort ahead of it (flist.c:3855-3856), and against another
    /// path its '/' is compared as a byte (flist.c:3861-3864), which puts a
    /// directory whose name starts below '/' ahead of it.
    #[test]
    fn rooted_names_sort_after_items_and_as_a_slash_among_paths() {
        let mut list = vec![
            rooted(make_dir("tmp")),
            make_dir("abc"),
            make_dir("-d"),
            make_file("top"),
            make_dir("."),
        ];

        sort_file_list(&mut list, false, false);

        assert_eq!(
            names_with_roots(&list),
            [
                (".", false),
                ("top", false),
                ("-d", false),
                ("tmp", true),
                ("abc", false),
            ]
        );
    }

    /// WHY: the `/.` a sender lists for `-R /` leads the rooted names, as `.`
    /// leads the unrooted ones (flist.c:3831-3834), but it is still a t_PATH
    /// against an unrooted name.
    #[test]
    fn rooted_dot_leads_only_the_rooted_names() {
        let mut list = vec![
            rooted(make_file("vmlinuz")),
            rooted(make_dir("etc")),
            rooted(make_dir(".")),
            make_file("top"),
        ];

        sort_file_list(&mut list, false, false);

        assert_eq!(
            names_with_roots(&list),
            [
                ("top", false),
                (".", true),
                ("vmlinuz", true),
                ("etc", true),
            ]
        );
    }

    /// WHY: below protocol 29 every name is a plain byte string, so a rooted
    /// name sorts as the bytes it was sent as, '/' included.
    #[test]
    fn pre29_rooted_names_sort_as_their_sent_bytes() {
        let mut list = vec![
            make_dir("b"),
            rooted(make_dir("tmp")),
            make_dir("."),
            make_dir("-d"),
        ];

        sort_file_list(&mut list, false, true);

        assert_eq!(
            names_with_roots(&list),
            [("-d", false), (".", false), ("tmp", true), ("b", false)]
        );
    }

    /// WHY: `/tmp` and `tmp` are two names until the receiver strips the
    /// first, so the clean pass must not tombstone either as a duplicate.
    #[test]
    fn flist_clean_keeps_a_rooted_and_an_unrooted_twin() {
        let mut list = vec![make_dir("tmp"), rooted(make_dir("tmp"))];
        sort_file_list(&mut list, false, false);

        let (cleaned, _stats) = flist_clean(list, false, false);

        assert_eq!(
            names_with_roots(&cleaned),
            [("tmp", true), ("tmp", false)],
            "both entries stay active"
        );
    }

    /// Every pairing of the four directory states the wire can carry, merged
    /// as flist.c:3628-3632 does: the survivor is an implied parent only when
    /// both copies were. A directory named on its own `--files-from` line and
    /// also implied by another line is a requested directory, so
    /// `--no-implied-dirs` must still set its attributes (generator.c:1848).
    #[test]
    fn duplicate_directory_stays_implied_only_if_both_copies_were() {
        // (top_dir, content_dir); implied is a top directory without content.
        const IMPLIED: (bool, bool) = (true, false);
        const PLAIN: (bool, bool) = (false, false);
        const CONTENT: (bool, bool) = (false, true);
        const TOP: (bool, bool) = (true, true);
        let cases = [
            (IMPLIED, IMPLIED, IMPLIED),
            (IMPLIED, PLAIN, PLAIN),
            (IMPLIED, CONTENT, CONTENT),
            (IMPLIED, TOP, TOP),
            (PLAIN, PLAIN, PLAIN),
            (PLAIN, CONTENT, CONTENT),
            (PLAIN, TOP, TOP),
            (CONTENT, CONTENT, CONTENT),
            (CONTENT, TOP, TOP),
            (TOP, TOP, TOP),
        ];
        let dir = |(top, content)| {
            let mut entry = FileEntry::new_directory("d".into(), 0o755);
            entry.set_top_dir(top);
            entry.set_content_dir(content);
            entry
        };
        for (a, b, want) in cases {
            for (first, second) in [(a, b), (b, a)] {
                let (list, _) = flist_clean(vec![dir(first), dir(second)], false, false);
                let kept: Vec<_> = list.iter().filter(|e| e.is_active()).collect();
                assert_eq!(kept.len(), 1, "{first:?} + {second:?}");
                assert_eq!(
                    (kept[0].top_dir(), kept[0].content_dir()),
                    want,
                    "{first:?} + {second:?}"
                );
            }
        }
    }
}
