//! Directory scan and best-match selection for [`FuzzyMatcher`].
//!
//! Faithful port of upstream `generator.c:find_fuzzy()`: a size/modtime
//! fast-path pass followed by a lowest-distance pass over every candidate in
//! the destination directory (and, at level 2, the reference directories).
//!
//! upstream: generator.c:873 `find_fuzzy()`.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::distance::{find_filename_suffix, fuzzy_name_distance};
use super::trace::{trace_fuzzy_distance, trace_fuzzy_size_mtime_match};
use super::{FUZZY_LEVEL_2, FuzzyMatch, FuzzyMatcher};

/// A destination-directory file eligible to be a fuzzy basis.
#[derive(Debug)]
struct Candidate {
    /// Basename as raw OS bytes, a range of [`DirCandidates::names`].
    /// Distance scoring and the candidate sort both run on these bytes, never
    /// a lossy-UTF8 rendering, so non-UTF8 filenames score and order exactly
    /// as upstream's byte-oriented `fuzzy_distance()` and bytewise
    /// `f_name_cmp()` dictate. upstream: util1.c:1854 `fuzzy_distance()`,
    /// flist.c `f_name_cmp()`.
    name: Range<usize>,
    /// File length in bytes.
    size: u64,
    /// Modification time in whole seconds since the Unix epoch, if available.
    mtime_secs: Option<i64>,
    /// Set once the file itself is about to be rewritten, so it no longer
    /// serves as a basis. upstream: generator.c:2348-2351 FLAG_FILE_SENT.
    sent: bool,
}

/// The candidates of one scanned directory, their names packed in one buffer
/// that is reused when the next directory is read.
#[derive(Debug, Default)]
struct DirCandidates {
    dir: PathBuf,
    names: Vec<u8>,
    candidates: Vec<Candidate>,
}

impl DirCandidates {
    fn name(&self, candidate: &Candidate) -> &[u8] {
        &self.names[candidate.name.clone()]
    }

    /// Replaces the candidates with those of `dir`, sorted by basename to
    /// mirror upstream's sorted dirlist ordering (flist.c:3572
    /// `flist_sort_and_clean`). Skips non-regular and zero-length files.
    ///
    /// The directory is listed beneath the pinned destination, so a
    /// destination swapped after the receiver entered it cannot offer another
    /// directory's files as candidates.
    ///
    /// upstream: generator.c:894-898,888 - `F_IS_ACTIVE`, `S_ISREG`, and
    /// `!F_LENGTH(fp)` screening; generator.c:2230 reads the dirlist by a name
    /// relative to the entered destination.
    fn fill(&mut self, dir: &Path) {
        self.dir.clear();
        self.dir.push(dir);
        self.names.clear();
        self.candidates.clear();
        let Ok(entries) = fast_io::destination_at::read_dir(dir) else {
            return;
        };
        for (file_name, metadata) in entries {
            // upstream: generator.c:897 - skip zero-length files.
            if !metadata.is_file() || metadata.is_empty() {
                continue;
            }
            let start = self.names.len();
            self.names.extend_from_slice(&os_str_bytes(&file_name));
            self.candidates.push(Candidate {
                name: start..self.names.len(),
                size: metadata.len(),
                mtime_secs: metadata.modified().ok().map(system_time_to_secs),
                sent: false,
            });
        }
        // upstream: flist.c `f_name_cmp()` sorts the dirlist bytewise; a
        // bytewise sort here keeps the tie-break scan order identical for
        // non-UTF8 names.
        let names = &self.names;
        self.candidates
            .sort_unstable_by(|a, b| names[a.name.clone()].cmp(&names[b.name.clone()]));
    }

    /// The path of `candidate`, for the basis the scan picked.
    fn path(&self, candidate: &Candidate) -> PathBuf {
        self.dir.join(bytes_os_str(self.name(candidate)))
    }
}

/// The fuzzy candidate lists of one destination directory, read once.
///
/// upstream: generator.c:2222-2238 reads `fuzzy_dirlist[]` at the first file of
/// a directory that has no basis, and generator.c:1765-1773 frees it when the
/// next directory entry is processed. Files the run writes afterwards are
/// therefore never candidates, and a file the generator decides to update is
/// marked sent (generator.c:2348-2351) so it stops being one.
///
/// Reading another directory reuses the buffers of the last one, so a walk
/// holds one name buffer per scanned directory, not one allocation per name.
#[derive(Debug, Default)]
pub struct FuzzyDirlist {
    /// Candidates per scanned directory: the destination directory first, then
    /// each level-2 basis directory (generator.c:2226-2234). Only the first
    /// `read` slots are current.
    dirs: Vec<DirCandidates>,
    read: usize,
}

impl FuzzyDirlist {
    /// Reads the candidates `matcher` scans for a file in `dest_dir`.
    #[must_use]
    pub fn read(matcher: &FuzzyMatcher, dest_dir: &Path) -> Self {
        let mut dirlist = Self::default();
        dirlist.reread(matcher, dest_dir);
        dirlist
    }

    /// Replaces the candidates with those `matcher` scans for a file in
    /// `dest_dir`, reusing the buffers.
    pub fn reread(&mut self, matcher: &FuzzyMatcher, dest_dir: &Path) {
        let basis_dirs: &[PathBuf] = if matcher.fuzzy_level >= FUZZY_LEVEL_2 {
            &matcher.fuzzy_basis_dirs
        } else {
            &[]
        };
        self.read = 1 + basis_dirs.len();
        if self.dirs.len() < self.read {
            self.dirs.resize_with(self.read, DirCandidates::default);
        }
        self.dirs[0].fill(dest_dir);
        for (slot, dir) in self.dirs[1..].iter_mut().zip(basis_dirs) {
            slot.fill(dir);
        }
    }

    /// Drops the candidates, keeping the buffers for the next read.
    pub fn clear(&mut self) {
        self.read = 0;
    }

    /// The destination directory the candidates were read from, if any.
    #[must_use]
    pub fn dir(&self) -> Option<&Path> {
        self.scanned().first().map(|dir| dir.dir.as_path())
    }

    fn scanned(&self) -> &[DirCandidates] {
        &self.dirs[..self.read]
    }

    /// Stops offering the destination-directory file `name` as a basis.
    ///
    /// upstream: generator.c:2348-2351 marks only `fuzzy_dirlist[0]`.
    pub fn mark_sent(&mut self, name: &OsStr) {
        let name = os_str_bytes(name);
        let Some(dir) = self.dirs[..self.read].first_mut() else {
            return;
        };
        let names = &dir.names;
        if let Some(candidate) = dir
            .candidates
            .iter_mut()
            .find(|candidate| names[candidate.name.clone()] == *name)
        {
            candidate.sent = true;
        }
    }
}

/// Returns the raw OS bytes of a filename component.
///
/// On Unix the byte string is the kernel-native filename, matching upstream's
/// byte-oriented fuzzy comparison. On other platforms filenames are valid
/// Unicode, so the UTF-8 encoding is a lossless, deterministic stand-in.
#[cfg(unix)]
fn os_str_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    Cow::Borrowed(s.as_bytes())
}

/// Returns the raw OS bytes of a filename component (non-Unix fallback).
#[cfg(not(unix))]
fn os_str_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    match s.to_string_lossy() {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    }
}

/// The filename component [`os_str_bytes`] produced `bytes` from.
#[cfg(unix)]
fn bytes_os_str(bytes: &[u8]) -> &OsStr {
    use std::os::unix::ffi::OsStrExt;
    OsStr::from_bytes(bytes)
}

/// The filename component [`os_str_bytes`] produced `bytes` from (non-Unix
/// fallback: the bytes are UTF-8).
#[cfg(not(unix))]
fn bytes_os_str(bytes: &[u8]) -> &OsStr {
    OsStr::new(std::str::from_utf8(bytes).unwrap_or_default())
}

impl FuzzyMatcher {
    /// Finds the best fuzzy basis for `target_name` in `dest_dir`, reading the
    /// directory now.
    ///
    /// Mirrors upstream `find_fuzzy()`: an exact size + mtime match (when
    /// `target_mtime` is known) returns immediately; otherwise the candidate
    /// with the lowest `fuzzy_name_distance` within the matcher's distance
    /// cap wins. At level 2 the configured `fuzzy_basis_dirs` are scanned after
    /// the destination directory, sharing a single running lowest distance so
    /// ordering and tie-breaks match upstream's single-pass loop.
    ///
    /// `target_mtime` is the source file's modification time in whole seconds
    /// since the Unix epoch; `None` disables the fast-path.
    ///
    /// upstream: generator.c:873 `find_fuzzy()`.
    pub fn find_fuzzy_basis(
        &self,
        target_name: &OsStr,
        dest_dir: &Path,
        target_size: u64,
        target_mtime: Option<i64>,
    ) -> Option<FuzzyMatch> {
        self.find_in(
            &FuzzyDirlist::read(self, dest_dir),
            target_name,
            target_size,
            target_mtime,
        )
    }

    /// Finds the best fuzzy basis for `target_name` among `dirlist`'s
    /// candidates, skipping the exact-name file and any file marked sent.
    ///
    /// upstream: generator.c:873 `find_fuzzy()`.
    pub fn find_in(
        &self,
        dirlist: &FuzzyDirlist,
        target_name: &OsStr,
        target_size: u64,
        target_mtime: Option<i64>,
    ) -> Option<FuzzyMatch> {
        let target_bytes = os_str_bytes(target_name);
        let target_suffix = find_filename_suffix(&target_bytes);
        // The exact-name file is used as the direct basis (FNAMECMP_FNAME)
        // before fuzzy matching runs, never as a fuzzy candidate.
        // upstream: generator.c:894-898 - F_IS_ACTIVE and FLAG_FILE_SENT.
        let eligible = || {
            dirlist
                .scanned()
                .iter()
                .flat_map(|dir| dir.candidates.iter().map(move |candidate| (dir, candidate)))
                .filter(|(dir, candidate)| !candidate.sent && dir.name(candidate) != &*target_bytes)
        };

        // Pass 1: exact size + mtime fast-path. upstream: generator.c:884-908.
        if let Some(target_secs) = target_mtime {
            for (dir, candidate) in eligible() {
                if candidate.size == target_size && candidate.mtime_secs == Some(target_secs) {
                    trace_fuzzy_size_mtime_match(&String::from_utf8_lossy(dir.name(candidate)));
                    return Some(FuzzyMatch {
                        path: dir.path(candidate),
                        distance: 0,
                    });
                }
            }
        }

        // Pass 2: lowest-distance wins. upstream: generator.c:910-950.
        let mut lowest_dist = self.max_distance;
        let mut best = None;
        for (dir, candidate) in eligible() {
            let name = dir.name(candidate);
            let dist = fuzzy_name_distance(name, &target_bytes, target_suffix, lowest_dist);
            // upstream: generator.c:938-941 - emit each candidate's distance
            // as fixed-point `%d.%05d` for --debug=FUZZY parsers.
            trace_fuzzy_distance(&String::from_utf8_lossy(name), dist);
            // upstream: generator.c:942 - `<=` lets a later equal-distance
            // candidate win; the sorted scan order makes this deterministic.
            if dist <= lowest_dist {
                lowest_dist = dist;
                best = Some((dir, candidate));
            }
        }

        best.map(|(dir, candidate)| FuzzyMatch {
            path: dir.path(candidate),
            distance: lowest_dist,
        })
    }
}

/// Converts a [`SystemTime`] to whole seconds since the Unix epoch, matching
/// the second-granularity comparison in upstream `same_time(..., 0, ..., 0)`.
fn system_time_to_secs(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(delta) => delta.as_secs() as i64,
        Err(err) => -(err.duration().as_secs() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzzy::{FUZZY_LEVEL_1, MAX_FUZZY_DISTANCE};
    use std::fs;
    use std::path::PathBuf;

    mod fuzzy_matcher_tests {
        use super::*;

        #[test]
        fn new_default_values() {
            let matcher = FuzzyMatcher::new();
            assert_eq!(matcher.fuzzy_level(), FUZZY_LEVEL_1);
            assert_eq!(matcher.max_distance(), MAX_FUZZY_DISTANCE);
            assert!(matcher.fuzzy_basis_dirs.is_empty());
        }

        #[test]
        fn with_level() {
            let matcher = FuzzyMatcher::with_level(2);
            assert_eq!(matcher.fuzzy_level(), 2);
            assert_eq!(matcher.max_distance(), MAX_FUZZY_DISTANCE);
        }

        #[test]
        fn default_trait() {
            // Derived Default leaves fields at 0; FuzzyMatcher::new() is the
            // supported way to obtain a usable level-1 matcher.
            let matcher = FuzzyMatcher::default();
            assert_eq!(matcher.fuzzy_level(), 0);
            assert_eq!(matcher.max_distance(), 0);
        }

        #[test]
        fn with_max_distance() {
            let matcher = FuzzyMatcher::new().with_max_distance(100);
            assert_eq!(matcher.max_distance(), 100);
        }

        #[test]
        fn with_fuzzy_basis_dirs() {
            let dirs = vec![PathBuf::from("/tmp/basis1"), PathBuf::from("/tmp/basis2")];
            let matcher = FuzzyMatcher::new().with_fuzzy_basis_dirs(dirs.clone());
            assert_eq!(matcher.fuzzy_basis_dirs, dirs);
        }

        #[test]
        fn builder_chaining() {
            let dirs = vec![PathBuf::from("/tmp/basis")];
            let matcher = FuzzyMatcher::with_level(2)
                .with_max_distance(50)
                .with_fuzzy_basis_dirs(dirs.clone());
            assert_eq!(matcher.fuzzy_level(), 2);
            assert_eq!(matcher.max_distance(), 50);
            assert_eq!(matcher.fuzzy_basis_dirs, dirs);
        }

        #[test]
        fn debug_impl() {
            let matcher = FuzzyMatcher::new();
            let debug = format!("{matcher:?}");
            assert!(debug.contains("FuzzyMatcher"));
        }

        #[test]
        fn find_in_nonexistent_dir() {
            let matcher = FuzzyMatcher::new();
            let result = matcher.find_fuzzy_basis(
                std::ffi::OsStr::new("test.txt"),
                Path::new("/nonexistent/dir"),
                1000,
                None,
            );
            assert!(result.is_none());
        }

        #[test]
        fn level_2_skips_basis_dirs_without_config() {
            // Level 2 without configured basis dirs degenerates to level 1
            // behaviour (search the destination directory only).
            let matcher = FuzzyMatcher::with_level(2);
            assert!(matcher.fuzzy_basis_dirs.is_empty());
        }
    }

    /// The `--fuzzy` dirlist is read beneath the pinned destination, as
    /// upstream reads it by a name relative to the entered destination
    /// (generator.c:2230). A destination swapped for a symlink after the walk
    /// must not offer the swapped-in directory's files as candidates.
    #[cfg(unix)]
    #[test]
    fn fuzzy_scan_lists_the_pinned_destination_after_a_swap() {
        struct PinGuard;
        impl Drop for PinGuard {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }
        let temp = test_support::create_tempdir();
        let base = fs::canonicalize(temp.path()).expect("canonicalize");
        let dest = base.join("dest");
        fs::create_dir(&dest).expect("mkdir dest");
        fs::create_dir(base.join("outside")).expect("mkdir outside");
        fs::write(dest.join("report-v1.txt"), b"entered candidate").expect("candidate");
        fs::write(base.join("outside/report-v2.txt"), b"swapped-in decoy").expect("decoy");
        let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
        let _guard = PinGuard;
        fs::rename(&dest, base.join("entered")).expect("move dest aside");
        std::os::unix::fs::symlink(base.join("outside"), &dest).expect("plant symlink");

        let found = FuzzyMatcher::with_level(FUZZY_LEVEL_1)
            .find_fuzzy_basis(OsStr::new("report-v3.txt"), &dest, 17, None)
            .expect("a candidate from the entered directory");

        assert_eq!(found.path, dest.join("report-v1.txt"));
    }

    mod fast_path_tests {
        use super::*;
        use std::io::Write;

        fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
            let path = dir.join(name);
            let mut f = fs::File::create(&path).unwrap();
            f.write_all(bytes).unwrap();
            path
        }

        /// A candidate with the exact target size and mtime must be returned by
        /// the fast-path (distance 0) ahead of any closer-named candidate.
        ///
        /// upstream: generator.c:900-905 - size/modtime match short-circuits.
        #[test]
        fn size_mtime_match_wins_over_closer_name() {
            let dir = test_support::create_tempdir();
            // Closer name but wrong size: must lose to the fast-path.
            write_file(dir.path(), "target_v1.bin", b"different length data here");
            let exact = write_file(dir.path(), "unrelated.bin", b"exactly-ten");

            // Use the file's own on-disk mtime as the target mtime so the test
            // needs no time-setting dependency.
            let exact_secs = system_time_to_secs(fs::metadata(&exact).unwrap().modified().unwrap());

            let matcher = FuzzyMatcher::new();
            let result = matcher
                .find_fuzzy_basis(
                    OsStr::new("target_v2.bin"),
                    dir.path(),
                    "exactly-ten".len() as u64,
                    Some(exact_secs),
                )
                .expect("fast-path should select the exact size/mtime file");
            assert_eq!(result.path, exact);
            assert_eq!(result.distance, 0);
        }

        /// Without a target mtime the fast-path is disabled and selection falls
        /// through to the lowest-distance pass.
        #[test]
        fn no_target_mtime_disables_fast_path() {
            let dir = test_support::create_tempdir();
            let closer = write_file(dir.path(), "report_2023.csv", b"some csv payload");
            write_file(dir.path(), "wholly-different.log", b"some csv payload");

            let matcher = FuzzyMatcher::new();
            let result = matcher
                .find_fuzzy_basis(OsStr::new("report_2024.csv"), dir.path(), 16, None)
                .expect("distance pass should find the closest name");
            assert_eq!(result.path, closer);
            assert!(result.distance > 0);
        }

        /// Zero-length candidates are screened out (upstream `!F_LENGTH(fp)`).
        #[test]
        fn zero_length_candidate_skipped() {
            let dir = test_support::create_tempdir();
            write_file(dir.path(), "report_2023.csv", b"");

            let matcher = FuzzyMatcher::new();
            let result =
                matcher.find_fuzzy_basis(OsStr::new("report_2024.csv"), dir.path(), 0, None);
            assert!(result.is_none(), "empty candidate must not be a basis");
        }
    }

    // Non-UTF8 basenames only exist where the kernel permits arbitrary bytes in
    // a filename: Linux allows them, whereas macOS (HFS+/APFS) and Windows
    // enforce valid Unicode and reject them with EILSEQ. The lossy-vs-raw fuzzy
    // divergence therefore can only arise on Linux, so these integration tests
    // are Linux-gated and additionally skip if the backing filesystem still
    // refuses the names.
    #[cfg(target_os = "linux")]
    mod raw_byte_name_tests {
        use super::*;
        use std::os::unix::ffi::OsStrExt;

        /// Writes `contents` to `dir/<raw name bytes>`; returns the path, or
        /// `None` if the filesystem rejects the non-UTF8 name (skip signal).
        fn try_write_raw(dir: &Path, name: &[u8], contents: &[u8]) -> Option<PathBuf> {
            let path = dir.join(OsStr::from_bytes(name));
            fs::write(&path, contents).ok().map(|()| path)
        }

        /// WHY: upstream `fuzzy_distance()` / `find_filename_suffix()` and the
        /// dirlist sort are byte-oriented (util1.c:1794,1854; flist.c
        /// `f_name_cmp`). Routing candidate names through `to_string_lossy`
        /// first collapses every distinct invalid byte to U+FFFD, so two
        /// different non-UTF8 basenames become the same string and score an
        /// identical (zero) distance to a non-UTF8 target - selecting a
        /// different basis than upstream and thus emitting different delta
        /// bytes. Scoring on raw bytes instead picks the byte-closest candidate
        /// with a non-zero distance that lossy scoring could never produce.
        #[test]
        fn non_utf8_names_scored_by_raw_bytes_not_lossy() {
            let dir = test_support::create_tempdir();
            // Both basenames lossy-decode to "f\u{FFFD}" but differ in their raw
            // trailing byte (0xF0 vs 0xF4).
            let Some(near) = try_write_raw(dir.path(), b"f\xF0", b"some bytes") else {
                return;
            };
            if try_write_raw(dir.path(), b"f\xF4", b"some bytes").is_none() {
                return;
            }

            // Target basename raw bytes: f 0xF1. Byte distance to 0xF0 is 1 and
            // to 0xF4 is 3; under lossy all three are "f\u{FFFD}" and score 0.
            let target = OsStr::from_bytes(b"f\xF1");
            let matcher = FuzzyMatcher::new();
            let result = matcher
                .find_fuzzy_basis(target, dir.path(), 10, None)
                .expect("a fuzzy basis must be selected");

            assert_eq!(result.path, near, "byte-closest candidate (0xF0) must win");
            // UNIT + |0xF0 - 0xF1| = 0x10000 + 1. Lossy scoring would report 0
            // because the mangled strings are identical, so this exact value
            // proves the comparison ran on raw bytes.
            assert_eq!(result.distance, (1 << 16) + 1);
        }

        /// WHY: the candidate sort must also be bytewise so equal-distance
        /// tie-breaks follow upstream's `f_name_cmp` order for non-UTF8 names.
        /// Two candidates equidistant from the target settle deterministically
        /// by raw-byte order, not by an arbitrary lossy-string collision.
        #[test]
        fn non_utf8_tie_break_follows_bytewise_order() {
            let dir = test_support::create_tempdir();
            // Distances from target "m\xF2": |0xF1-0xF2| = 1 and |0xF3-0xF2| = 1
            // are equal, so the `<=` rule selects the last in bytewise order.
            if try_write_raw(dir.path(), b"m\xF1", b"payload!!").is_none() {
                return;
            }
            let Some(higher) = try_write_raw(dir.path(), b"m\xF3", b"payload!!") else {
                return;
            };

            let target = OsStr::from_bytes(b"m\xF2");
            let matcher = FuzzyMatcher::new();
            let result = matcher
                .find_fuzzy_basis(target, dir.path(), 9, None)
                .expect("a fuzzy basis must be selected");

            assert_eq!(
                result.path, higher,
                "bytewise sort orders 0xF1 before 0xF3, so 0xF3 wins the <= tie"
            );
            assert_eq!(result.distance, (1 << 16) + 1);
        }
    }

    mod dirlist_tests {
        use super::*;

        /// Reading a second directory replaces the first one's candidates in
        /// the same buffers, so no file of the first directory is offered:
        /// upstream frees `fuzzy_dirlist[]` before it reads the next one
        /// (generator.c:1765-1773).
        #[test]
        fn rereading_offers_only_the_new_directory() {
            let first = test_support::create_tempdir();
            let second = test_support::create_tempdir();
            fs::write(first.path().join("report_v1.txt"), b"first").unwrap();
            fs::write(second.path().join("notes_v1.txt"), b"second").unwrap();
            let matcher = FuzzyMatcher::new();
            let mut dirlist = FuzzyDirlist::read(&matcher, first.path());
            dirlist.reread(&matcher, second.path());

            assert_eq!(dirlist.dir(), Some(second.path()));
            let found = matcher
                .find_in(&dirlist, OsStr::new("notes_v2.txt"), 6, None)
                .expect("the new directory's file is a basis");
            assert_eq!(found.path, second.path().join("notes_v1.txt"));
            let other = matcher.find_in(&dirlist, OsStr::new("report_v2.txt"), 5, None);
            assert!(other.is_none_or(|m| m.path.starts_with(second.path())));
        }

        /// A file marked sent is no basis, and a cleared dirlist offers none.
        ///
        /// upstream: generator.c:2348-2351 FLAG_FILE_SENT, generator.c:894-898.
        #[test]
        fn a_sent_file_and_a_cleared_dirlist_offer_no_basis() {
            let dir = test_support::create_tempdir();
            fs::write(dir.path().join("data_v1.bin"), b"payload").unwrap();
            let matcher = FuzzyMatcher::new();
            let mut dirlist = FuzzyDirlist::read(&matcher, dir.path());
            assert!(
                matcher
                    .find_in(&dirlist, OsStr::new("data_v2.bin"), 7, None)
                    .is_some()
            );

            dirlist.mark_sent(OsStr::new("data_v1.bin"));
            assert!(
                matcher
                    .find_in(&dirlist, OsStr::new("data_v2.bin"), 7, None)
                    .is_none()
            );

            dirlist.reread(&matcher, dir.path());
            dirlist.clear();
            assert_eq!(dirlist.dir(), None);
            assert!(
                matcher
                    .find_in(&dirlist, OsStr::new("data_v2.bin"), 7, None)
                    .is_none()
            );
        }
    }

    mod fuzzy_match_tests {
        use super::*;

        #[test]
        fn clone() {
            let m = FuzzyMatch {
                path: PathBuf::from("/tmp/test.txt"),
                distance: 100,
            };
            let cloned = m.clone();
            assert_eq!(cloned.path, m.path);
            assert_eq!(cloned.distance, m.distance);
        }

        #[test]
        fn debug() {
            let m = FuzzyMatch {
                path: PathBuf::from("/tmp/test.txt"),
                distance: 100,
            };
            let debug = format!("{m:?}");
            assert!(debug.contains("FuzzyMatch"));
            assert!(debug.contains("100"));
        }
    }
}
