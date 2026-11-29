//! Receiver-side file-list sanity validation.
//!
//! When `trust_sender` is false, the receiver validates each entry to prevent
//! directory-traversal attacks from a malicious sender. Absolute paths, `..`
//! components, and (on Windows) drive/UNC prefixes are stripped from the
//! file list before any disk operation runs against them.

use std::io;

use logging::info_log;

use super::super::ReceiverContext;
use super::super::quick_check::path_contains_dot_dot;

impl ReceiverContext {
    /// Sanitizes the received file list by removing entries with unsafe paths.
    ///
    /// When `trust_sender` is false, the receiver validates each entry to prevent
    /// directory traversal attacks from a malicious sender:
    ///
    /// - Entries with absolute paths are rejected (unless `--relative` is active)
    /// - Entries containing `..` path components are rejected
    /// - On Windows, entries carrying a drive or UNC prefix are rejected
    ///
    /// Rejected entries are removed from the file list and warnings are emitted.
    /// Returns the number of entries removed.
    ///
    /// Deviation from upstream: `recv_file_entry()` applies these checks to
    /// every entry regardless of `--trust-sender` and aborts with
    /// `RERR_UNSUPPORTED`; this level-1 pass skips them under `trust_sender`
    /// and otherwise drops the offending entry instead of aborting.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1076-1080`: `clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS)`
    /// - `options.c:2675-2676`: `trust_sender_args = trust_sender_filter = 1`
    pub(in crate::receiver) fn sanitize_file_list(&mut self) -> usize {
        let relative_paths = self.config.flags.relative;

        let removed = if self.config.trust_sender {
            0
        } else {
            let original_len = self.file_list.len();

            self.file_list.whole_mut().retain(|entry| {
                let path = entry.path();

                // Check for absolute paths (reject unless --relative is active).
                // upstream: flist.c:1081 `!relative_paths && *thisname == '/'`
                if !relative_paths && path.has_root() {
                    info_log!(
                        Misc,
                        1,
                        "ERROR: rejecting file-list entry with absolute path from sender: {} {}{}",
                        path.display(),
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    );
                    return false;
                }

                // Windows-only: reject any path that carries a Component::Prefix
                // (drive letter, UNC, `\\?\`, `\\.\`). `Path::has_root()` is
                // false for drive-relative inputs such as `C:foo`, but joining
                // such a path onto `dest_dir` on Windows discards `dest_dir`
                // entirely (`Path::join` semantics), letting a malicious sender
                // escape the destination tree. Upstream rsync runs only under
                // Cygwin's POSIX layer where these forms cannot occur, so the
                // defense lives only on the native-Win32 build. The `--relative`
                // exemption above does not apply: drive prefixes are never
                // valid in a wire path.
                #[cfg(windows)]
                if path
                    .components()
                    .next()
                    .is_some_and(|c| matches!(c, std::path::Component::Prefix(_)))
                {
                    info_log!(
                        Misc,
                        1,
                        "ERROR: rejecting file-list entry with Windows drive or UNC prefix from sender: {} {}{}",
                        path.display(),
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    );
                    return false;
                }

                // Check for `..` path components (always rejected).
                // upstream: flist.c:1081 `clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS) < 0`
                if path_contains_dot_dot(path) {
                    info_log!(
                        Misc,
                        1,
                        "ERROR: rejecting file-list entry with \"..\" component from sender: {} {}{}",
                        path.display(),
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    );
                    return false;
                }

                true
            });

            original_len - self.file_list.len()
        };

        // upstream: flist.c:3662-3674 - strip_root in flist_sort_and_clean()
        // Runs unconditionally: leading-slash stripping is a functional
        // requirement for --relative mode, not a security check.
        if relative_paths {
            for entry in &mut self.file_list {
                if entry.path().has_root() {
                    entry.strip_leading_slashes();
                }
            }
        }

        removed
    }

    /// Segment-scoped, abort-based path-safety check for an INC_RECURSE sub-list
    /// occupying `self.file_list[flat_start..]`.
    ///
    /// Unlike [`sanitize_file_list`](Self::sanitize_file_list) - which runs once
    /// on the level-1 list and drops offending entries - sub-list entries mirror
    /// upstream `recv_file_entry()` (flist.c:1080-1084), which calls
    /// `exit_cleanup(RERR_UNSUPPORTED)` on the first entry carrying a `..`
    /// component, an absolute path (without `--relative`), or (on Windows) a
    /// drive/UNC prefix. Aborting rather than dropping is also required for
    /// correctness on a multi-segment `file_list`: a `Vec::retain()` compaction
    /// would shift every later segment's entries and desync the `ndx_segments`
    /// flat-start bookkeeping. The `--relative` leading-slash strip is an
    /// in-place mutation (no removal) and is always segment-safe.
    ///
    /// Returns [`io::ErrorKind::Unsupported`] so the error maps to
    /// `RERR_UNSUPPORTED` (exit 4), matching upstream.
    ///
    /// Deviation from upstream: the check is skipped under `trust_sender`;
    /// upstream applies it unconditionally.
    pub(in crate::receiver) fn sanitize_segment_paths(
        &mut self,
        flat_start: usize,
    ) -> io::Result<()> {
        let relative_paths = self.config.flags.relative;

        if !self.config.trust_sender {
            for entry in &self.file_list[flat_start..] {
                let path = entry.path();

                // upstream: flist.c:1081 `!relative_paths && *thisname == '/'`
                if !relative_paths && path.has_root() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "ABORTING due to unsafe pathname from sender: {}",
                            path.display()
                        ),
                    ));
                }

                // Windows-only drive/UNC prefix - same rationale as
                // sanitize_file_list; joining such a path onto dest_dir escapes
                // the destination tree.
                #[cfg(windows)]
                if path
                    .components()
                    .next()
                    .is_some_and(|c| matches!(c, std::path::Component::Prefix(_)))
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "ABORTING due to unsafe pathname from sender: {}",
                            path.display()
                        ),
                    ));
                }

                // upstream: flist.c:1081 clean_fname(thisname, CFN_REFUSE_DOT_DOT_DIRS) < 0
                if path_contains_dot_dot(path) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "ABORTING due to unsafe pathname from sender: {}",
                            path.display()
                        ),
                    ));
                }
            }
        }

        // upstream: flist.c:3662-3674 strip_root in flist_sort_and_clean() -

        // leading-slash stripping is a functional requirement for --relative,
        // applied in place (no removal, segment-safe).
        if relative_paths {
            for entry in &mut self.file_list[flat_start..] {
                // The sub-list is sorted, so the slash the sort honoured goes.
                entry.set_rooted(false);
                if entry.path().has_root() {
                    entry.strip_leading_slashes();
                }
            }
        }

        Ok(())
    }
}
