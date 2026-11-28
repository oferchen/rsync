use std::time::Duration;

/// Per-type file-list tallies used to reconstruct the `--stats` "Number of
/// files" breakdown for a remote transfer.
///
/// The regular-file count is not carried here: upstream derives it as the
/// remainder (`total - (dirs + symlinks + devices + specials)`), and
/// [`LocalCopySummary::from_receiver_stats`] does the same.
///
/// # Upstream Reference
///
/// - `flist.c:3236-3248` - `recv_file_list()` per-type tally.
/// - `main.c:391-415` - `output_itemized_counts()` derives `reg`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileTypeTotals {
    /// Directories in the file list (`stats.num_dirs`).
    pub dirs: u64,
    /// Symbolic links in the file list (`stats.num_symlinks`).
    pub symlinks: u64,
    /// Device nodes, block and character (`stats.num_devices`).
    pub devices: u64,
    /// FIFOs and sockets (`stats.num_specials`).
    pub specials: u64,
}

/// I/O technology the local-copy executor used to materialise a whole-file
/// copy. Tracked so the `Copy method` stats line can report which kernel
/// acceleration ran. Upstream rsync has no equivalent - it always reconstructs
/// files from the wire - so this is oc-rsync-specific and only populated by the
/// local-copy fast paths, never by remote/protocol transfers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyMethodKind {
    /// macOS `clonefile` copy-on-write clone.
    Clonefile,
    /// Linux `FICLONE` copy-on-write reflink.
    Ficlone,
    /// Linux `copy_file_range` in-kernel copy.
    CopyFileRange,
    /// Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` block clone.
    ReFsReflink,
    /// Windows `CopyFileExW`.
    CopyFileEx,
    /// Linux io_uring registered-buffer data write.
    IoUring,
    /// Portable userspace read/write loop (or delta reconstruction).
    Standard,
}

impl CopyMethodKind {
    /// Every variant, in display order. Indexed by `self as usize`.
    const ALL: [Self; 7] = [
        Self::Clonefile,
        Self::Ficlone,
        Self::CopyFileRange,
        Self::ReFsReflink,
        Self::CopyFileEx,
        Self::IoUring,
        Self::Standard,
    ];

    /// Human-readable label for the `Copy method` stats line. CoW mechanisms
    /// are annotated so the user can see no data was moved.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Clonefile => "clonefile (CoW)",
            Self::Ficlone => "FICLONE (CoW)",
            Self::CopyFileRange => "copy_file_range",
            Self::ReFsReflink => "ReFS reflink (CoW)",
            Self::CopyFileEx => "CopyFileExW",
            Self::IoUring => "io_uring",
            Self::Standard => "standard",
        }
    }

    /// Whether this method is a kernel acceleration (anything but the portable
    /// userspace path). Used to gate the stats line so a plain standard-only
    /// copy stays byte-identical to upstream's `--stats` output.
    #[must_use]
    pub const fn is_accelerated(self) -> bool {
        !matches!(self, Self::Standard)
    }

    /// Maps a `fast_io` platform-copy mechanism onto the tracked kind. The
    /// non-zero-copy `copyfile`/`StandardCopy` results fold into `Standard`.
    #[must_use]
    pub fn from_platform(method: fast_io::CopyMethod) -> Self {
        use fast_io::CopyMethod;
        match method {
            CopyMethod::Clonefile => Self::Clonefile,
            CopyMethod::Ficlone => Self::Ficlone,
            CopyMethod::CopyFileRange => Self::CopyFileRange,
            CopyMethod::ReFsReflink => Self::ReFsReflink,
            CopyMethod::CopyFileEx => Self::CopyFileEx,
            CopyMethod::Copyfile | CopyMethod::StandardCopy => Self::Standard,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// Statistics describing the outcome of a [`crate::local_copy::LocalCopyPlan`] execution.
///
/// The summary mirrors the high-level counters printed by upstream rsync's
/// `--stats` output: file/metadata operations and the aggregate payload size
/// transferred. Counts increase even in dry-run mode to reflect the actions
/// that would have been taken.
pub struct LocalCopySummary {
    regular_files_total: u64,
    regular_files_matched: u64,
    regular_files_ignored_existing: u64,
    regular_files_skipped_missing: u64,
    regular_files_skipped_newer: u64,
    directories_total: u64,
    symlinks_total: u64,
    devices_total: u64,
    fifos_total: u64,
    files_copied: u64,
    directories_created: u64,
    symlinks_copied: u64,
    hard_links_created: u64,
    devices_created: u64,
    fifos_created: u64,
    // Per-type counts of entries whose destination did NOT previously exist,
    // mirroring upstream's `stats.created_{files,symlinks,devices,specials}`
    // accounting (receiver.c:924-938 / sender.c:586-600): every ITEM_IS_NEW
    // entry bumps the created counter for its type, whether or not it moved
    // file data. Kept distinct from the "copied" tallies above, which also
    // count in-place updates of pre-existing files/symlinks/nodes. `created_dirs`
    // reuses `directories_created`, which is already new-only (a mkdir plus the
    // synthesized destination root).
    created_regular_files: u64,
    created_symlinks: u64,
    created_devices: u64,
    created_specials: u64,
    items_deleted: u64,
    // Per-type deletion counts, mirroring upstream's `stats.deleted_*` fields
    // (main.c write_del_stats/read_del_stats). `items_deleted` is the total;
    // these break it down for the `Number of deleted files: N (reg: .., dir: ..)`
    // line rendered by `output_itemized_counts`.
    deleted_dirs: u64,
    deleted_symlinks: u64,
    deleted_devices: u64,
    deleted_specials: u64,
    sources_removed: u64,
    transferred_file_size: u64,
    bytes_copied: u64,
    matched_bytes: u64,
    // Distinct 4 KiB logical blocks the receiver wrote, for the protocol-33
    // `Number of 4 KiB logical blocks touched` line. upstream: rsync.h:1100
    // `stats.touched_blocks_4k`, accumulated by fileio.c:218
    // track_block_touches().
    touched_blocks_4k: u64,
    // Cumulative delta-matcher diagnostics for the `-vv` `total:` line.
    // upstream: match.c:510-512 folds each file's per-file `matches`,
    // `hash_hits`, and `false_alarms` into `total_*` after `match_sums()`
    // returns, and `match_report()` (match.c:480) prints the totals once. The
    // local-copy executor has no forked sender running `match_sums()`, so it
    // accumulates the same running totals here.
    delta_matches: u64,
    delta_hash_hits: u64,
    delta_false_alarms: u64,
    bytes_sent: u64,
    bytes_received: u64,
    compressed_bytes: u64,
    compression_used: bool,
    total_source_bytes: u64,
    total_elapsed: Duration,
    /// Wall-clock span of the whole transfer (not the sum of per-file copy
    /// durations in `total_elapsed`). Used for the upstream-style transfer rate.
    wall_clock_elapsed: Duration,
    bandwidth_sleep: Duration,
    file_list_size: u64,
    file_list_generation: Duration,
    file_list_transfer: Duration,
    destination_root_created: bool,
    // Per-method copy counts, indexed by `CopyMethodKind as usize`. Populated
    // only by the local-copy fast paths; drives the `Copy method` stats line.
    copy_methods: [u64; 7],
}

impl LocalCopySummary {
    /// Returns the number of regular files copied or updated.
    #[must_use]
    pub const fn files_copied(&self) -> u64 {
        self.files_copied
    }

    /// Returns the number of regular files encountered during the transfer.
    #[must_use]
    pub const fn regular_files_total(&self) -> u64 {
        self.regular_files_total
    }

    /// Returns the number of regular files that already matched the destination state.
    #[must_use]
    pub const fn regular_files_matched(&self) -> u64 {
        self.regular_files_matched
    }

    /// Returns the number of regular files skipped due to `--ignore-existing`.
    #[must_use]
    pub const fn regular_files_ignored_existing(&self) -> u64 {
        self.regular_files_ignored_existing
    }

    /// Returns the number of regular files skipped because the destination was newer.
    #[must_use]
    pub const fn regular_files_skipped_newer(&self) -> u64 {
        self.regular_files_skipped_newer
    }

    /// Returns the number of regular files skipped because the destination was absent and `--existing` was set.
    #[must_use]
    pub const fn regular_files_skipped_missing(&self) -> u64 {
        self.regular_files_skipped_missing
    }

    /// Returns the number of directories created during the transfer.
    #[must_use]
    pub const fn directories_created(&self) -> u64 {
        self.directories_created
    }

    /// Returns the number of directories encountered in the source set.
    #[must_use]
    pub const fn directories_total(&self) -> u64 {
        self.directories_total
    }

    /// Returns the number of symbolic links copied.
    #[must_use]
    pub const fn symlinks_copied(&self) -> u64 {
        self.symlinks_copied
    }

    /// Returns the number of symbolic links encountered in the source set.
    #[must_use]
    pub const fn symlinks_total(&self) -> u64 {
        self.symlinks_total
    }

    /// Returns the number of hard links materialised.
    #[must_use]
    pub const fn hard_links_created(&self) -> u64 {
        self.hard_links_created
    }

    /// Returns the number of device nodes created.
    #[must_use]
    pub const fn devices_created(&self) -> u64 {
        self.devices_created
    }

    /// Returns the number of device nodes encountered in the source set.
    #[must_use]
    pub const fn devices_total(&self) -> u64 {
        self.devices_total
    }

    /// Returns the number of FIFOs created.
    #[must_use]
    pub const fn fifos_created(&self) -> u64 {
        self.fifos_created
    }

    /// Returns the number of newly created regular files (destination absent
    /// before the transfer). Distinct from [`Self::files_copied`], which also
    /// counts in-place updates of pre-existing files.
    ///
    /// upstream: receiver.c:924-938 / sender.c:595-608 - the reg portion of
    /// `stats.created_files`, reported by `--stats` as
    /// `Number of created files: N (reg: X, ...)`.
    #[must_use]
    pub const fn created_regular_files(&self) -> u64 {
        self.created_regular_files
    }

    /// Returns the number of newly created symbolic links (destination absent
    /// before the transfer). Distinct from [`Self::symlinks_copied`], which
    /// also counts re-pointed pre-existing links.
    ///
    /// upstream: receiver.c:932-933 `stats.created_symlinks++`.
    #[must_use]
    pub const fn created_symlinks(&self) -> u64 {
        self.created_symlinks
    }

    /// Returns the number of newly created device nodes (destination absent
    /// before the transfer).
    ///
    /// upstream: receiver.c:935-936 `stats.created_devices++`.
    #[must_use]
    pub const fn created_devices(&self) -> u64 {
        self.created_devices
    }

    /// Returns the number of newly created special files - FIFOs and sockets -
    /// (destination absent before the transfer).
    ///
    /// upstream: receiver.c:937-938 `stats.created_specials++`.
    #[must_use]
    pub const fn created_specials(&self) -> u64 {
        self.created_specials
    }

    /// Returns the number of FIFOs encountered in the source set.
    #[must_use]
    pub const fn fifos_total(&self) -> u64 {
        self.fifos_total
    }

    /// Returns the number of entries removed because of `--delete`.
    #[must_use]
    pub const fn items_deleted(&self) -> u64 {
        self.items_deleted
    }

    /// Returns the number of directories removed because of `--delete`.
    #[must_use]
    pub const fn deleted_dirs(&self) -> u64 {
        self.deleted_dirs
    }

    /// Returns the number of symlinks removed because of `--delete`.
    #[must_use]
    pub const fn deleted_symlinks(&self) -> u64 {
        self.deleted_symlinks
    }

    /// Returns the number of device nodes removed because of `--delete`.
    #[must_use]
    pub const fn deleted_devices(&self) -> u64 {
        self.deleted_devices
    }

    /// Returns the number of special files (FIFOs, sockets) removed because of `--delete`.
    #[must_use]
    pub const fn deleted_specials(&self) -> u64 {
        self.deleted_specials
    }

    /// Returns the number of regular files removed because of `--delete`.
    ///
    /// Derived as the total minus the typed sub-counts, mirroring upstream's
    /// `output_itemized_counts` which computes `counts[0] -= counts[1..]`.
    #[must_use]
    pub const fn deleted_regular_files(&self) -> u64 {
        self.items_deleted
            .saturating_sub(self.deleted_dirs)
            .saturating_sub(self.deleted_symlinks)
            .saturating_sub(self.deleted_devices)
            .saturating_sub(self.deleted_specials)
    }

    /// Returns the number of source entries removed due to `--remove-source-files`.
    #[must_use]
    pub const fn sources_removed(&self) -> u64 {
        self.sources_removed
    }

    /// Returns the aggregate number of literal bytes written for copied files.
    #[must_use]
    pub const fn bytes_copied(&self) -> u64 {
        self.bytes_copied
    }

    /// Returns the aggregate number of bytes that were reused from existing
    /// destination data instead of being rewritten.
    #[must_use]
    pub const fn matched_bytes(&self) -> u64 {
        self.matched_bytes
    }

    /// Returns the number of distinct 4 KiB logical blocks the receiver wrote.
    ///
    /// Rendered as `Number of 4 KiB logical blocks touched` when the negotiated
    /// protocol is 33 or newer. upstream: main.c:446-448 output_summary().
    #[must_use]
    pub const fn touched_blocks_4k(&self) -> u64 {
        self.touched_blocks_4k
    }

    /// Adds `blocks` to the touched-block total, saturating at `INT64_MAX` like
    /// upstream's `int64` counter (fileio.c:236-237).
    pub(in crate::local_copy) fn record_touched_blocks(&mut self, blocks: u64) {
        self.touched_blocks_4k = self
            .touched_blocks_4k
            .saturating_add(blocks)
            .min(i64::MAX as u64);
    }

    /// Returns the number of basis blocks the delta matcher reused across the
    /// whole run - the `matches=` field of the `-vv` `total:` line.
    ///
    /// upstream: `match.c:512` `total_matches`.
    #[must_use]
    pub const fn delta_matches(&self) -> u64 {
        self.delta_matches
    }

    /// Returns the run's cumulative delta-probe hash hits - the `hash_hits=`
    /// field of the `-vv` `total:` line.
    ///
    /// upstream: `match.c:510` `total_hash_hits`. oc counts bithash-prefilter
    /// positives rather than upstream's `SUM2HASH` bucket hits; see
    /// [`crate::delta::ProbeCounters`] for why the two are not comparable.
    #[must_use]
    pub const fn delta_hash_hits(&self) -> u64 {
        self.delta_hash_hits
    }

    /// Returns the run's cumulative delta-probe false alarms - the
    /// `false_alarms=` field of the `-vv` `total:` line.
    ///
    /// upstream: `match.c:511` `total_false_alarms`. See
    /// [`crate::delta::ProbeCounters`] for oc's counting semantics.
    #[must_use]
    pub const fn delta_false_alarms(&self) -> u64 {
        self.delta_false_alarms
    }

    /// Returns the aggregate number of bytes that were sent to the peer.
    #[must_use]
    pub const fn bytes_sent(&self) -> u64 {
        self.bytes_sent
    }

    /// Returns the aggregate number of bytes received during the transfer.
    #[must_use]
    pub const fn bytes_received(&self) -> u64 {
        self.bytes_received
    }

    /// Returns the aggregate size of files that were rewritten or created.
    #[must_use]
    pub const fn transferred_file_size(&self) -> u64 {
        self.transferred_file_size
    }

    /// Returns the aggregate number of compressed bytes that would be sent when compression is enabled.
    #[must_use]
    pub const fn compressed_bytes(&self) -> u64 {
        self.compressed_bytes
    }

    /// Reports whether compression was applied during the transfer.
    #[must_use]
    pub const fn compression_used(&self) -> bool {
        self.compression_used
    }

    /// Returns the aggregate size of all source files considered during the transfer.
    #[must_use]
    pub const fn total_source_bytes(&self) -> u64 {
        self.total_source_bytes
    }

    /// Returns the total elapsed time spent copying file payloads.
    #[must_use]
    pub const fn total_elapsed(&self) -> Duration {
        self.total_elapsed
    }

    /// Returns the wall-clock span of the whole transfer.
    ///
    /// Unlike [`Self::total_elapsed`] (the sum of per-file copy durations, which
    /// is ~0 for CoW/clonefile), this is a single span suitable for computing a
    /// transfer rate that mirrors upstream `main.c:422` `bytes_per_sec_human_dnum`.
    #[must_use]
    pub const fn wall_clock_elapsed(&self) -> Duration {
        self.wall_clock_elapsed
    }

    /// Records the whole-transfer wall-clock span. Call once at finalize.
    pub(in crate::local_copy) const fn record_wall_clock_elapsed(&mut self, elapsed: Duration) {
        self.wall_clock_elapsed = elapsed;
    }

    /// Returns the cumulative duration spent sleeping due to `--bwlimit` pacing.
    #[must_use]
    #[doc(alias = "--bwlimit")]
    pub const fn bandwidth_sleep(&self) -> Duration {
        self.bandwidth_sleep
    }

    /// Returns the number of bytes that would be transmitted for the file list.
    #[must_use]
    pub const fn file_list_size(&self) -> u64 {
        self.file_list_size
    }

    pub(in crate::local_copy) const fn record_file_list_entry(&mut self, entry_size: usize) {
        self.file_list_size = self.file_list_size.saturating_add(entry_size as u64);
    }

    /// Records that one whole-file copy used the given I/O technology. Called
    /// by the local-copy fast paths alongside [`Self::record_file`].
    pub(in crate::local_copy) fn record_copy_method(&mut self, kind: CopyMethodKind) {
        let index = kind as usize;
        self.copy_methods[index] = self.copy_methods[index].saturating_add(1);
    }

    /// Returns the per-method copy breakdown as `(label, count)` pairs, in
    /// display order, omitting methods that were never used. Empty when no
    /// local-copy fast path ran (e.g. a remote/protocol transfer).
    #[must_use]
    pub fn copy_method_breakdown(&self) -> Vec<(&'static str, u64)> {
        CopyMethodKind::ALL
            .iter()
            .filter_map(|&kind| {
                let count = self.copy_methods[kind as usize];
                (count > 0).then_some((kind.label(), count))
            })
            .collect()
    }

    /// Whether any whole-file copy used a kernel acceleration (clonefile,
    /// reflink, copy_file_range, io_uring, ...). Used to gate the `Copy method`
    /// line so a standard-only copy keeps upstream-identical `--stats` output.
    #[must_use]
    pub fn used_copy_acceleration(&self) -> bool {
        CopyMethodKind::ALL
            .iter()
            .any(|&kind| kind.is_accelerated() && self.copy_methods[kind as usize] > 0)
    }

    /// Folds the file-list size into the `sent` byte total so a local copy
    /// reports the protocol-equivalent figure upstream prints.
    ///
    /// Upstream always runs the transfer protocol over a socketpair, even for a
    /// purely local copy, so its `Total bytes sent` (`total_written`) is
    /// dominated by the file list it serialises (plus any literal data tokens).
    /// The local-copy executor bypasses the wire entirely, so `bytes_sent` would
    /// otherwise report only the literal data - `0` on a no-change run. Folding
    /// the separately tracked file-list size in yields a comparable `sent`
    /// total (and a meaningful speedup) instead of `sent 0 bytes`.
    ///
    /// Resets the enumerated file-list size to zero for a local-copy summary.
    ///
    /// Call exactly once when finalising a local copy. Upstream rsync reports
    /// `File list size: 0` for local transfers, and its `Total bytes sent` is
    /// dominated by the file *data*, not the file list (verified against
    /// rsync 3.4.4: a 1 MiB local copy reports `sent 1,049,017` ~= the file
    /// size, not the path lengths). oc-rsync already counts the literal data in
    /// `bytes_sent` via `record_file`, so it must NOT fold the enumerated path
    /// lengths on top - doing so inflated `sent` ~2x. Zeroing here matches
    /// upstream's `File list size: 0` and leaves `bytes_sent` as the data-only
    /// figure. When the run prints its totals, the local wire model replaces
    /// both byte totals with upstream's socketpair counts
    /// (`record_wire_totals`).
    ///
    /// upstream: main.c output_summary (`File list size: 0` for local copies)
    pub fn clear_file_list_size(&mut self) {
        self.file_list_size = 0;
    }

    /// Replaces the literal-data byte totals with the wire model's.
    ///
    /// `sent` and `received` are what upstream's client half would have
    /// counted on the socketpair it shares with its forked server half
    /// (main.c:334-335 handle_stats), as replayed by the local wire model.
    pub(in crate::local_copy) const fn record_wire_totals(&mut self, sent: u64, received: u64) {
        self.bytes_sent = sent;
        self.bytes_received = received;
    }

    /// Returns the time spent enumerating the file list.
    #[must_use]
    pub const fn file_list_generation_time(&self) -> Duration {
        self.file_list_generation
    }

    /// Returns the time spent sending the file list to a peer.
    #[must_use]
    pub const fn file_list_transfer_time(&self) -> Duration {
        self.file_list_transfer
    }

    /// Sets the file list generation and transfer times, in milliseconds.
    ///
    /// Remote transfers take these from the sender's `flist_buildtime` and
    /// `flist_xfertime`: the peer's stats trailer on a pull, the local
    /// generator on a push (`main.c:374-377`, `flist.c:3016-3044`).
    #[must_use]
    pub const fn with_file_list_times(mut self, generation_ms: u64, transfer_ms: u64) -> Self {
        self.file_list_generation = Duration::from_millis(generation_ms);
        self.file_list_transfer = Duration::from_millis(transfer_ms);
        self
    }

    /// Sets the touched-block total reported by a remote transfer.
    ///
    /// On a pull the local receiver counted it; on a push it arrives from the
    /// remote receiver in `MSG_BLOCK_STATS` (io.c:1721-1732).
    #[must_use]
    pub const fn with_touched_blocks_4k(mut self, blocks: u64) -> Self {
        self.touched_blocks_4k = blocks;
        self
    }

    /// Returns `true` when the transfer materialised the destination root directory.
    ///
    /// upstream: main.c:829-830 - `rprintf(FINFO, "created directory %s\n", dest_path)`
    /// gated on `INFO_GTE(NAME, 1) || stdout_format_has_i`. The CLI mirrors this
    /// gate to emit the notice ahead of the per-entry itemize lines so the
    /// upstream `testsuite/itemize.test` golden matches.
    #[must_use]
    pub const fn destination_root_created(&self) -> bool {
        self.destination_root_created
    }

    /// Records that the transfer materialised the destination root directory,
    /// which drives the `created directory %s` notice. `count_created` also
    /// bumps the created-directory tally when the root is a real "." flist
    /// entry.
    ///
    /// upstream: receiver.c:924-938 - the pre-flight mkdir of the destination
    /// root sets ITEM_IS_NEW on the synthesized "." entry, so
    /// `stats.created_files++`/`stats.created_dirs++` count it - but ONLY when
    /// the flist actually carries that "." entry (a non-relative copy-contents
    /// transfer). Under `--relative` the destination root is the
    /// `get_local_name()` mkpath target, printed via the same notice yet absent
    /// from the flist, so it must not inflate the created-dir count; a
    /// `./`-anchored operand's "." is accounted for separately by
    /// `emit_relative_implied_parents`. The flag (and thus the notice) is set
    /// regardless; the count bump is gated on `count_created` and fires at most
    /// once.
    pub(in crate::local_copy) const fn mark_destination_root_created(
        &mut self,
        count_created: bool,
    ) {
        if !self.destination_root_created && count_created {
            self.directories_created = self.directories_created.saturating_add(1);
        }
        self.destination_root_created = true;
    }

    /// Creates a summary from server-side receiver statistics.
    ///
    /// This constructor is used when the local side acted as the receiver in a pull transfer.
    /// It maps the available receiver statistics (files listed, files transferred, bytes received,
    /// bytes sent, total source bytes) to the corresponding LocalCopySummary fields.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // REASON: maps a wire-stats struct field-by-field
    pub fn from_receiver_stats(
        files_listed: usize,
        files_transferred: usize,
        transferred_file_size: u64,
        bytes_received: u64,
        bytes_sent: u64,
        total_source_bytes: u64,
        elapsed: Duration,
        literal_data: u64,
        matched_data: u64,
        flist_size: u64,
        delete_stats: protocol::DeleteStats,
        created_stats: protocol::CreatedStats,
        file_type_totals: FileTypeTotals,
    ) -> Self {
        // upstream: main.c:433 output_itemized_counts() - the "Number of
        // files" line reports the total plus a per-type breakdown where the
        // regular-file count is the remainder (total minus dirs/links/devs/
        // specials). The receiver classifies the file list into these tallies
        // (flist.c:3236-3248); reg is derived here so a remote pull prints the
        // same `reg: R, dir: D, link: L` line as a local copy instead of
        // counting every entry as a regular file.
        let non_regular = file_type_totals
            .dirs
            .saturating_add(file_type_totals.symlinks)
            .saturating_add(file_type_totals.devices)
            .saturating_add(file_type_totals.specials);
        Self {
            regular_files_total: (files_listed as u64).saturating_sub(non_regular),
            directories_total: file_type_totals.dirs,
            symlinks_total: file_type_totals.symlinks,
            devices_total: file_type_totals.devices,
            fifos_total: file_type_totals.specials,
            files_copied: files_transferred as u64,
            // upstream: receiver.c:976 stats.total_transferred_size, computed
            // locally by the pulling client's receiver (never sent on the wire).
            transferred_file_size,
            // upstream never sends `stats.created_*` over the wire - the client
            // recomputes the "Number of created files" breakdown locally from
            // its own itemize pass (receiver.c:924-938). For a remote pull the
            // receiver reconstructs it into `created_stats`; map each per-type
            // count through so the breakdown matches upstream (reg is the
            // derived remainder, distinct from `files_copied`, which also counts
            // in-place updates of pre-existing files).
            created_regular_files: created_stats.regular(),
            directories_created: created_stats.dirs,
            created_symlinks: created_stats.symlinks,
            created_devices: created_stats.devices,
            created_specials: created_stats.specials,
            bytes_received,
            bytes_sent,
            bytes_copied: literal_data,
            matched_bytes: matched_data,
            // upstream: flist.c:3345 - the pulling client's receiver accumulates
            // stats.flist_size from its own raw read counter across every
            // recv_file_list() span; it is never sent over the wire (main.c:452
            // prints each role's local figure).
            file_list_size: flist_size,
            total_source_bytes,
            items_deleted: u64::from(delete_stats.total()),
            deleted_dirs: u64::from(delete_stats.dirs),
            deleted_symlinks: u64::from(delete_stats.symlinks),
            deleted_devices: u64::from(delete_stats.devices),
            deleted_specials: u64::from(delete_stats.specials),
            total_elapsed: elapsed,
            wall_clock_elapsed: elapsed,
            ..Default::default()
        }
    }

    /// Creates a summary from server-side generator statistics.
    ///
    /// This constructor is used when the local side acted as the generator/sender in a push transfer.
    /// It maps the generator statistics (files listed/transferred, bytes sent/received, and the
    /// sender-accumulated matched/literal/total-size counters) to the corresponding
    /// LocalCopySummary fields, mirroring [`Self::from_receiver_stats`] for the opposite direction.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // REASON: maps a wire-stats struct field-by-field
    pub fn from_generator_stats(
        files_listed: usize,
        files_transferred: usize,
        transferred_file_size: u64,
        bytes_received: u64,
        bytes_sent: u64,
        total_source_bytes: u64,
        elapsed: Duration,
        literal_data: u64,
        matched_data: u64,
        delete_stats: protocol::DeleteStats,
        created_stats: protocol::CreatedStats,
        file_type_totals: FileTypeTotals,
    ) -> Self {
        // upstream: main.c:433 output_itemized_counts() - "Number of files"
        // reports the total plus a per-type breakdown where reg is the
        // remainder. The sender tallies the typed counts in send_file_entry()
        // (flist.c:726-746); reg is derived here so a push prints the same
        // `reg: R, dir: D, link: L` line as a local copy instead of counting
        // every entry as a regular file.
        let non_regular = file_type_totals
            .dirs
            .saturating_add(file_type_totals.symlinks)
            .saturating_add(file_type_totals.devices)
            .saturating_add(file_type_totals.specials);
        Self {
            regular_files_total: (files_listed as u64).saturating_sub(non_regular),
            directories_total: file_type_totals.dirs,
            symlinks_total: file_type_totals.symlinks,
            devices_total: file_type_totals.devices,
            fifos_total: file_type_totals.specials,
            files_copied: files_transferred as u64,
            // upstream: sender.c:643 stats.total_transferred_size, computed
            // locally by the pushing client's sender (never sent on the wire).
            transferred_file_size,
            // See `from_receiver_stats`: on a push the local sender reconstructs
            // the created breakdown from the `ITEM_IS_NEW` iflags it reads off
            // the wire (sender.c:587-600), so map each per-type count through.
            created_regular_files: created_stats.regular(),
            directories_created: created_stats.dirs,
            created_symlinks: created_stats.symlinks,
            created_devices: created_stats.devices,
            created_specials: created_stats.specials,
            bytes_received,
            bytes_sent,
            bytes_copied: literal_data,
            matched_bytes: matched_data,
            total_source_bytes,
            items_deleted: u64::from(delete_stats.total()),
            deleted_dirs: u64::from(delete_stats.dirs),
            deleted_symlinks: u64::from(delete_stats.symlinks),
            deleted_devices: u64::from(delete_stats.devices),
            deleted_specials: u64::from(delete_stats.specials),
            total_elapsed: elapsed,
            wall_clock_elapsed: elapsed,
            // `file_list_size` stays 0 on a push: upstream's client sender
            // samples stats.total_written around send_file_list (flist.c:2766,
            // flist.c:3075), but the encoded list is still sitting unflushed in
            // the 64 KiB iobuf.out (io.c:1567), so the raw counter has not
            // moved and the client prints `File list size: 0`.
            ..Default::default()
        }
    }

    /// Records one transferred file's contribution to the summary.
    ///
    /// `matched_bytes` is supplied by the copy path that produced the matches,
    /// never inferred here. It used to be derived as `file_size -
    /// literal_bytes`, which silently assumed every non-literal byte came from
    /// a block match. Append mode falsifies that: the pre-existing prefix is
    /// neither literal nor matched, so the derivation counted the whole prefix
    /// as matched while upstream reports zero. upstream: match.c:144 grows
    /// `stats.matched_data` only inside `matched()`, and append mode never
    /// reaches it (match.c:430-431 sets `last_match = s->flength; s->count =
    /// 0;` and the hash loop is skipped).
    pub(in crate::local_copy) fn record_file(
        &mut self,
        file_size: u64,
        literal_bytes: u64,
        matched_bytes: u64,
        compressed: Option<u64>,
    ) {
        self.files_copied = self.files_copied.saturating_add(1);
        self.transferred_file_size = self.transferred_file_size.saturating_add(file_size);
        self.bytes_copied = self.bytes_copied.saturating_add(literal_bytes);
        self.matched_bytes = self.matched_bytes.saturating_add(matched_bytes);
        let transmitted = compressed.unwrap_or(literal_bytes);
        // A local copy emulates the protocol sender: it writes the file data
        // (counted as sent) but receives no data payload back. Counting the data
        // as received too would halve the reported speedup vs upstream, where a
        // first copy reads back only the generator's small replies (modeled as
        // 0 here). upstream: main.c output_summary - speedup = total_size /
        // (total_written + total_read), and a local sender's total_read is tiny.
        self.bytes_sent = self.bytes_sent.saturating_add(transmitted);
        if let Some(compressed_bytes) = compressed {
            self.compression_used = true;
            self.compressed_bytes = self.compressed_bytes.saturating_add(compressed_bytes);
        }
    }

    /// Folds one delta-scanned file's match diagnostics into the run totals
    /// rendered on the `-vv` `total:` line.
    ///
    /// upstream: `match.c:510-512` - `total_hash_hits += hash_hits` etc. once
    /// per file, immediately after that file's `match_sums()` returns.
    pub(in crate::local_copy) fn record_delta_probe(
        &mut self,
        matches: u64,
        probe: crate::delta::ProbeCounters,
    ) {
        self.delta_matches = self.delta_matches.saturating_add(matches);
        self.delta_hash_hits = self.delta_hash_hits.saturating_add(probe.hash_hits);
        self.delta_false_alarms = self.delta_false_alarms.saturating_add(probe.false_alarms);
    }

    /// Records a would-be transfer for a `--dry-run`, mirroring upstream's
    /// sender under `dry_run`.
    ///
    /// upstream: `sender.c:642-643` increments `stats.xferred_files` and
    /// `stats.total_transferred_size += F_LENGTH(file)` before the
    /// `if (!do_xfers)` guard, so both count the file even in a dry run. The
    /// guard then `continue`s before `match_sums()`, which is the sole place
    /// `stats.literal_data` (`match.c:477`) and `stats.matched_data`
    /// (`match.c:144`) are accumulated - so both stay 0 under `--dry-run`.
    /// `transmitted` feeds `bytes_sent` (total written) exactly as `record_file`
    /// would, keeping the "Total bytes sent" line unchanged.
    pub(in crate::local_copy) fn record_dry_run_file(&mut self, file_size: u64, transmitted: u64) {
        self.files_copied = self.files_copied.saturating_add(1);
        self.transferred_file_size = self.transferred_file_size.saturating_add(file_size);
        self.bytes_sent = self.bytes_sent.saturating_add(transmitted);
    }

    pub(in crate::local_copy) const fn record_regular_file_total(&mut self) {
        self.regular_files_total = self.regular_files_total.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_regular_file_matched(&mut self) {
        self.regular_files_matched = self.regular_files_matched.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_regular_file_ignored_existing(&mut self) {
        self.regular_files_ignored_existing = self.regular_files_ignored_existing.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_regular_file_skipped_missing(&mut self) {
        self.regular_files_skipped_missing = self.regular_files_skipped_missing.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_regular_file_skipped_newer(&mut self) {
        self.regular_files_skipped_newer = self.regular_files_skipped_newer.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_total_bytes(&mut self, bytes: u64) {
        self.total_source_bytes = self.total_source_bytes.saturating_add(bytes);
    }

    pub(in crate::local_copy) const fn record_elapsed(&mut self, elapsed: Duration) {
        self.total_elapsed = self.total_elapsed.saturating_add(elapsed);
    }

    pub(in crate::local_copy) const fn record_bandwidth_sleep(&mut self, duration: Duration) {
        self.bandwidth_sleep = self.bandwidth_sleep.saturating_add(duration);
    }

    pub(in crate::local_copy) const fn record_file_list_generation(&mut self, elapsed: Duration) {
        self.file_list_generation = self.file_list_generation.saturating_add(elapsed);
    }

    /// Converts the accumulated generation span to the sender's
    /// `flist_buildtime`: whole milliseconds, never zero.
    ///
    /// A local copy always runs upstream's `send_file_list()`, so its
    /// "File list generation time" line is always printed
    /// (`flist.c:3016-3020`, `main.c:453`).
    pub(in crate::local_copy) fn finalize_file_list_generation(&mut self) {
        self.file_list_generation = Duration::from_millis(protocol::stats::flist_buildtime_ms(
            self.file_list_generation,
        ));
    }

    #[allow(dead_code)] // symmetric with record_file_list_generation
    pub(in crate::local_copy) const fn record_file_list_transfer(&mut self, elapsed: Duration) {
        self.file_list_transfer = self.file_list_transfer.saturating_add(elapsed);
    }

    pub(in crate::local_copy) const fn record_directory(&mut self) {
        self.directories_created = self.directories_created.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_directory_total(&mut self) {
        self.directories_total = self.directories_total.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_symlink(&mut self) {
        self.symlinks_copied = self.symlinks_copied.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_symlink_total(&mut self) {
        self.symlinks_total = self.symlinks_total.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_hard_link(&mut self) {
        self.hard_links_created = self.hard_links_created.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_device(&mut self) {
        self.devices_created = self.devices_created.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_device_total(&mut self) {
        self.devices_total = self.devices_total.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_fifo(&mut self) {
        self.fifos_created = self.fifos_created.saturating_add(1);
    }

    /// Records the creation of one new entry (destination did not previously
    /// exist), bumping the per-type `created_*` counter for its kind. Directory
    /// creations are tracked separately via [`Self::record_directory`], so they
    /// are ignored here. Called once per ITEM_IS_NEW record, in both real and
    /// dry-run modes, so `--stats` counts match upstream even when no file data
    /// moved (a new empty file, symlink, device, FIFO, or empty directory).
    ///
    /// upstream: receiver.c:924-938 / sender.c:595-608 - `stats.created_*++`
    /// under the `iflags & ITEM_IS_NEW` guard, keyed by the entry's mode.
    /// Counts a regular file whose send was attempted but whose source could
    /// not be opened.
    ///
    /// upstream: sender.c:633-643 - `stats.created_files` (for a new entry),
    /// `stats.xferred_files` and `stats.total_transferred_size` grow before
    /// the open, so a failed open still counts. Nothing was read, so literal
    /// and matched data are left alone.
    pub(in crate::local_copy) const fn record_unopened_source(
        &mut self,
        file_size: u64,
        created: bool,
    ) {
        self.files_copied = self.files_copied.saturating_add(1);
        self.transferred_file_size = self.transferred_file_size.saturating_add(file_size);
        if created {
            self.created_regular_files = self.created_regular_files.saturating_add(1);
        }
    }
    pub(in crate::local_copy) const fn record_created_regular_file(&mut self) {
        self.created_regular_files = self.created_regular_files.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_created_symlink(&mut self) {
        self.created_symlinks = self.created_symlinks.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_created_device(&mut self) {
        self.created_devices = self.created_devices.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_created_special(&mut self) {
        self.created_specials = self.created_specials.saturating_add(1);
    }

    pub(in crate::local_copy) const fn record_fifo_total(&mut self) {
        self.fifos_total = self.fifos_total.saturating_add(1);
    }

    /// Records one `--delete` removal, bumping the total and the per-type
    /// sub-count for the entry's kind. Mirrors upstream's `stats.deleted_*`
    /// counters (main.c write_del_stats) so `Number of deleted files` renders
    /// the `(reg: .., dir: ..)` breakdown via `output_itemized_counts`.
    pub(in crate::local_copy) fn record_deletion(&mut self, file_type: std::fs::FileType) {
        // Block/char devices vs FIFOs/sockets: upstream splits these into
        // `dev` and `special` (main.c write_del_stats). Reuse the shared
        // platform-specific classifier used elsewhere in the executor.
        self.record_deleted_kind(DeletedKind::new(
            file_type.is_dir(),
            file_type.is_symlink(),
            file_type.is_file(),
            super::super::is_device(file_type),
        ));
    }

    pub(in crate::local_copy) const fn record_deleted_kind(&mut self, kind: DeletedKind) {
        self.items_deleted = self.items_deleted.saturating_add(1);
        match kind {
            DeletedKind::Dir => self.deleted_dirs = self.deleted_dirs.saturating_add(1),
            DeletedKind::Symlink => {
                self.deleted_symlinks = self.deleted_symlinks.saturating_add(1);
            }
            DeletedKind::Device => self.deleted_devices = self.deleted_devices.saturating_add(1),
            DeletedKind::Special => {
                self.deleted_specials = self.deleted_specials.saturating_add(1);
            }
            DeletedKind::File => {}
        }
    }

    pub(in crate::local_copy) const fn record_source_removed(&mut self) {
        self.sources_removed = self.sources_removed.saturating_add(1);
    }
}

/// The counter a deleted entry falls under in the `--stats` deletion line.
///
/// upstream: main.c write_del_stats() - files, dirs, symlinks, devices,
/// specials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::local_copy) enum DeletedKind {
    File,
    Dir,
    Symlink,
    Device,
    Special,
}

impl DeletedKind {
    /// Classifies an entry from its type bits; a non-regular, non-directory,
    /// non-symlink entry is a device or a special.
    pub(in crate::local_copy) const fn new(
        is_dir: bool,
        is_symlink: bool,
        is_file: bool,
        is_device: bool,
    ) -> Self {
        if is_dir {
            Self::Dir
        } else if is_symlink {
            Self::Symlink
        } else if is_file {
            Self::File
        } else if is_device {
            Self::Device
        } else {
            Self::Special
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_summary_has_zero_counts() {
        let summary = LocalCopySummary::default();
        assert_eq!(summary.files_copied(), 0);
        assert_eq!(summary.regular_files_total(), 0);
        assert_eq!(summary.directories_created(), 0);
        assert_eq!(summary.symlinks_copied(), 0);
        assert_eq!(summary.bytes_copied(), 0);
        assert_eq!(summary.total_elapsed(), Duration::ZERO);
    }

    #[test]
    fn from_receiver_stats_sets_fields() {
        let summary = LocalCopySummary::from_receiver_stats(
            100,
            50,
            7000,
            1024,
            256,
            8192,
            Duration::from_secs(5),
            0,
            0,
            0,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.regular_files_total(), 100);
        assert_eq!(summary.files_copied(), 50);
        // #178: the receiver-accumulated total_transferred_size (sum of F_LENGTH
        // over transferred files) must reach the summary; a pulling client that
        // dropped it printed "Total transferred file size: 0" on all remote pulls.
        assert_eq!(summary.transferred_file_size(), 7000);
        assert_eq!(summary.bytes_received(), 1024);
        assert_eq!(summary.bytes_sent(), 256);
        assert_eq!(summary.total_source_bytes(), 8192);
        assert_eq!(summary.total_elapsed(), Duration::from_secs(5));
    }

    /// The receiver-measured flist span must reach the client summary.
    ///
    /// WHY: upstream never sends `stats.flist_size` over the wire - the pulling
    /// client prints its own locally measured span (flist.c:3334, main.c:452).
    /// Before the fix the remote-pull constructor dropped it, so `--stats`
    /// printed `File list size: 0` on every remote transfer.
    #[test]
    fn from_receiver_stats_maps_flist_size() {
        let summary = LocalCopySummary::from_receiver_stats(
            10,
            5,
            2000,
            2048,
            512,
            4096,
            Duration::from_secs(1),
            0,
            0,
            18_821,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.file_list_size(), 18_821);
    }

    /// A remote pull (ssh or daemon) must reconstruct the `--stats` "Number of
    /// files" breakdown from the file-list type tallies: `reg` is the remainder
    /// (total minus dirs/links/devs/specials), and each typed total is surfaced.
    /// Before the fix the receiver forwarded only the aggregate count, so every
    /// entry was reported as `reg` and the dir/link/dev/special totals were zero
    /// (`Number of files: 6 (reg: 6)` instead of `(reg: 2, dir: 3, link: 1)`).
    ///
    /// upstream: flist.c:3247-3259 per-type tally; main.c:391-415 derives `reg`.
    #[test]
    fn from_receiver_stats_derives_file_type_breakdown() {
        let summary = LocalCopySummary::from_receiver_stats(
            6,
            2,
            100,
            50,
            10,
            100,
            Duration::from_secs(1),
            0,
            0,
            0,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals {
                dirs: 3,
                symlinks: 1,
                devices: 0,
                specials: 0,
            },
        );
        // reg = 6 - (3 + 1) = 2; the typed totals feed the reg/dir/link line.
        assert_eq!(summary.regular_files_total(), 2);
        assert_eq!(summary.directories_total(), 3);
        assert_eq!(summary.symlinks_total(), 1);
        assert_eq!(summary.devices_total(), 0);
        assert_eq!(summary.fifos_total(), 0);
    }

    #[test]
    fn from_receiver_stats_with_delta_data() {
        let summary = LocalCopySummary::from_receiver_stats(
            10,
            5,
            2000,
            2048,
            512,
            4096,
            Duration::from_secs(2),
            800,
            1200,
            0,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.bytes_copied(), 800);
        assert_eq!(summary.matched_bytes(), 1200);
        // literal + matched of a fully received file equals its F_LENGTH; the
        // summed transferred-file size is threaded through independently.
        assert_eq!(summary.transferred_file_size(), 2000);
        assert_eq!(summary.files_copied(), 5);
        assert_eq!(summary.bytes_received(), 2048);
    }

    /// Mirrors the daemon-upload + `--delete` path: the daemon receiver
    /// sweeps the destination and sends `NDX_DEL_STATS` back to the client
    /// sender. The client's `LocalCopySummary` must surface both the total
    /// and the per-type breakdown so `--stats` renders the upstream
    /// "Number of deleted files: N (reg: .., dir: ..)" line, not just `N`.
    #[test]
    fn from_generator_stats_records_items_deleted() {
        let delete_stats = protocol::DeleteStats {
            files: 4,
            dirs: 2,
            symlinks: 1,
            devices: 0,
            specials: 0,
        };
        let summary = LocalCopySummary::from_generator_stats(
            10,
            5,
            0,
            0,
            2048,
            0,
            Duration::from_secs(1),
            0,
            0,
            delete_stats,
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.items_deleted(), 7);
        // reg is derived as total - (dir+link+dev+special), mirroring upstream
        // output_itemized_counts (main.c) - a stale flat count would break this.
        assert_eq!(summary.deleted_regular_files(), 4);
        assert_eq!(summary.deleted_dirs(), 2);
        assert_eq!(summary.deleted_symlinks(), 1);
    }

    /// Mirrors the daemon-pull + `--delete` path: the local receiver
    /// performs the delete sweep and records the count locally; the
    /// summary must surface the same total plus per-type breakdown.
    #[test]
    fn from_receiver_stats_records_items_deleted() {
        let delete_stats = protocol::DeleteStats {
            files: 2,
            dirs: 1,
            symlinks: 0,
            devices: 0,
            specials: 0,
        };
        let summary = LocalCopySummary::from_receiver_stats(
            10,
            5,
            2000,
            2048,
            512,
            4096,
            Duration::from_secs(2),
            0,
            0,
            0,
            delete_stats,
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.items_deleted(), 3);
        assert_eq!(summary.deleted_regular_files(), 2);
        assert_eq!(summary.deleted_dirs(), 1);
    }

    /// A remote transfer (ssh or daemon) reconstructs the "Number of created
    /// files" breakdown on the client from the `ITEM_IS_NEW` itemize flags and
    /// threads it in as a `CreatedStats`. The summary must surface each per-type
    /// count - and derive `reg` as the remainder - so `--stats` matches upstream
    /// instead of reporting the old over-count (`files_transferred`) with the
    /// dir/link/dev/special sub-counts stuck at zero.
    ///
    /// upstream: receiver.c:924-938 / sender.c:595-608 - `stats.created_*`.
    #[test]
    fn from_receiver_stats_maps_created_breakdown() {
        let created_stats = protocol::CreatedStats {
            // 8 total: 3 dirs, 2 symlinks, 1 device, 1 special => 1 reg.
            files: 8,
            dirs: 3,
            symlinks: 2,
            devices: 1,
            specials: 1,
        };
        let summary = LocalCopySummary::from_receiver_stats(
            20,
            // files_transferred is 5 (includes in-place updates); the created
            // reg count must NOT come from this - it is derived from created_stats.
            5,
            8192,
            4096,
            256,
            8192,
            Duration::from_secs(1),
            0,
            0,
            0,
            protocol::DeleteStats::new(),
            created_stats,
            FileTypeTotals::default(),
        );
        assert_eq!(summary.created_regular_files(), 1);
        assert_eq!(summary.directories_created(), 3);
        assert_eq!(summary.created_symlinks(), 2);
        assert_eq!(summary.created_devices(), 1);
        assert_eq!(summary.created_specials(), 1);
        // files_copied still tracks all transferred files, updates included.
        assert_eq!(summary.files_copied(), 5);
    }

    /// The push twin of [`from_receiver_stats_maps_created_breakdown`]: a client
    /// sender reconstructs the same breakdown from the wire iflags.
    #[test]
    fn from_generator_stats_maps_created_breakdown() {
        let created_stats = protocol::CreatedStats {
            files: 4,
            dirs: 1,
            symlinks: 1,
            devices: 0,
            specials: 0,
        };
        let summary = LocalCopySummary::from_generator_stats(
            10,
            3,
            0,
            0,
            2048,
            0,
            Duration::from_secs(1),
            0,
            0,
            protocol::DeleteStats::new(),
            created_stats,
            FileTypeTotals::default(),
        );
        // reg = 4 - (1 dir + 1 link) = 2.
        assert_eq!(summary.created_regular_files(), 2);
        assert_eq!(summary.directories_created(), 1);
        assert_eq!(summary.created_symlinks(), 1);
        assert_eq!(summary.created_devices(), 0);
        assert_eq!(summary.created_specials(), 0);
    }

    /// The push twin of [`from_receiver_stats_derives_file_type_breakdown`]: a
    /// client sender reconstructs the `--stats` "Number of files" breakdown from
    /// the per-type tallies its `send_file_entry()` loop accumulated, deriving
    /// `reg` as the remainder. Before the fix the sender threaded no per-type
    /// data, so every entry was reported as `reg` (`Number of files: 6 (reg:
    /// 6)` instead of `(reg: 3, dir: 2, link: 1)`).
    ///
    /// upstream: flist.c:730-750 per-type tally; main.c:391-415 derives `reg`.
    #[test]
    fn from_generator_stats_derives_file_type_breakdown() {
        let summary = LocalCopySummary::from_generator_stats(
            6,
            3,
            15,
            0,
            91,
            20,
            Duration::from_secs(1),
            0,
            0,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals {
                dirs: 2,
                symlinks: 1,
                devices: 0,
                specials: 0,
            },
        );
        // reg = 6 - (2 + 1) = 3; the typed totals feed the reg/dir/link line.
        assert_eq!(summary.regular_files_total(), 3);
        assert_eq!(summary.directories_total(), 2);
        assert_eq!(summary.symlinks_total(), 1);
        assert_eq!(summary.devices_total(), 0);
        assert_eq!(summary.fifos_total(), 0);
        // "Total file size" comes straight from the sender-accumulated total.
        assert_eq!(summary.total_source_bytes(), 20);
    }

    #[test]
    fn from_generator_stats_sets_fields() {
        let summary = LocalCopySummary::from_generator_stats(
            200,
            75,
            204_800,
            1793,
            2048,
            204_800,
            Duration::from_secs(3),
            2800,
            202_000,
            protocol::DeleteStats::new(),
            protocol::CreatedStats::new(),
            FileTypeTotals::default(),
        );
        assert_eq!(summary.regular_files_total(), 200);
        assert_eq!(summary.files_copied(), 75);
        assert_eq!(summary.bytes_sent(), 2048);
        // #477: the sender-accumulated literal_data must reach the summary
        // (previously dropped, so daemon/ssh-push --stats printed 0).
        assert_eq!(summary.bytes_copied(), 2800);
        // #178: the sender-accumulated total_transferred_size must reach the
        // summary too (previously dropped, so daemon/ssh-push --stats printed
        // "Total transferred file size: 0").
        assert_eq!(summary.transferred_file_size(), 204_800);
        assert_eq!(summary.total_elapsed(), Duration::from_secs(3));
    }

    /// The `-vv` `total:` line reports RUN totals, not the last file's figures.
    /// upstream: match.c:510-512 folds each file's counters into `total_*` and
    /// match_report() prints the accumulation once, so a per-file overwrite
    /// would under-report every multi-file transfer.
    #[test]
    fn record_delta_probe_accumulates_across_files() {
        let mut summary = LocalCopySummary::default();
        assert_eq!(summary.delta_matches(), 0);

        summary.record_delta_probe(
            3,
            crate::delta::ProbeCounters {
                hash_hits: 5,
                false_alarms: 2,
            },
        );
        summary.record_delta_probe(
            1,
            crate::delta::ProbeCounters {
                hash_hits: 4,
                false_alarms: 3,
            },
        );

        assert_eq!(summary.delta_matches(), 4);
        assert_eq!(summary.delta_hash_hits(), 9);
        assert_eq!(summary.delta_false_alarms(), 5);
    }

    #[test]
    fn record_file_increments_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_file(1000, 800, 200, None);

        assert_eq!(summary.files_copied(), 1);
        assert_eq!(summary.transferred_file_size(), 1000);
        assert_eq!(summary.bytes_copied(), 800);
        assert_eq!(summary.matched_bytes(), 200);
        assert_eq!(summary.bytes_sent(), 800);
        assert!(!summary.compression_used());
    }

    #[test]
    fn record_file_with_compression() {
        let mut summary = LocalCopySummary::default();
        summary.record_file(1000, 800, 200, Some(400));

        assert_eq!(summary.bytes_copied(), 800);
        assert_eq!(summary.compressed_bytes(), 400);
        assert!(summary.compression_used());
        assert_eq!(summary.bytes_sent(), 400);
    }

    #[test]
    fn record_dry_run_file_leaves_literal_and_matched_zero() {
        // upstream: under --dry-run the sender counts the file
        // (sender.c:634-635) but never reaches match_sums(), so
        // stats.literal_data (match.c:477) and stats.matched_data (match.c:144)
        // stay 0. A dry-run that WOULD transfer must not inflate either.
        let mut summary = LocalCopySummary::default();
        summary.record_dry_run_file(1000, 1000);

        assert_eq!(summary.files_copied(), 1);
        assert_eq!(summary.transferred_file_size(), 1000);
        assert_eq!(summary.bytes_copied(), 0, "Literal data must be 0 under -n");
        assert_eq!(
            summary.matched_bytes(),
            0,
            "Matched data must be 0 under -n"
        );
        assert_eq!(summary.bytes_sent(), 1000);
    }

    #[test]
    fn record_multiple_files_accumulates() {
        let mut summary = LocalCopySummary::default();
        summary.record_file(100, 80, 20, None);
        summary.record_file(200, 150, 50, None);

        assert_eq!(summary.files_copied(), 2);
        assert_eq!(summary.transferred_file_size(), 300);
        assert_eq!(summary.bytes_copied(), 230);
    }

    #[test]
    fn record_regular_file_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_regular_file_total();
        summary.record_regular_file_total();
        summary.record_regular_file_matched();
        summary.record_regular_file_ignored_existing();
        summary.record_regular_file_skipped_missing();
        summary.record_regular_file_skipped_newer();

        assert_eq!(summary.regular_files_total(), 2);
        assert_eq!(summary.regular_files_matched(), 1);
        assert_eq!(summary.regular_files_ignored_existing(), 1);
        assert_eq!(summary.regular_files_skipped_missing(), 1);
        assert_eq!(summary.regular_files_skipped_newer(), 1);
    }

    #[test]
    fn record_directory_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_directory_total();
        summary.record_directory_total();
        summary.record_directory();

        assert_eq!(summary.directories_total(), 2);
        assert_eq!(summary.directories_created(), 1);
    }

    #[test]
    fn record_symlink_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_symlink_total();
        summary.record_symlink();

        assert_eq!(summary.symlinks_total(), 1);
        assert_eq!(summary.symlinks_copied(), 1);
    }

    #[test]
    fn record_device_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_device_total();
        summary.record_device();

        assert_eq!(summary.devices_total(), 1);
        assert_eq!(summary.devices_created(), 1);
    }

    #[test]
    fn record_fifo_counters() {
        let mut summary = LocalCopySummary::default();
        summary.record_fifo_total();
        summary.record_fifo();

        assert_eq!(summary.fifos_total(), 1);
        assert_eq!(summary.fifos_created(), 1);
    }

    #[test]
    fn record_hard_link() {
        let mut summary = LocalCopySummary::default();
        summary.record_hard_link();
        summary.record_hard_link();

        assert_eq!(summary.hard_links_created(), 2);
    }

    #[test]
    fn record_deletion_and_source_removal() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("f");
        std::fs::write(&file_path, b"x").unwrap();
        let file_type = std::fs::symlink_metadata(&file_path).unwrap().file_type();
        let dir_type = std::fs::symlink_metadata(dir.path()).unwrap().file_type();

        let mut summary = LocalCopySummary::default();
        summary.record_deletion(file_type);
        summary.record_deletion(dir_type);
        summary.record_source_removed();

        assert_eq!(summary.items_deleted(), 2);
        // Per-type classification must split the two deletions so the
        // rendered breakdown mirrors upstream's `(reg: 1, dir: 1)`.
        assert_eq!(summary.deleted_regular_files(), 1);
        assert_eq!(summary.deleted_dirs(), 1);
        assert_eq!(summary.sources_removed(), 1);
    }

    #[test]
    fn record_elapsed_and_bandwidth_sleep() {
        let mut summary = LocalCopySummary::default();
        summary.record_elapsed(Duration::from_millis(100));
        summary.record_elapsed(Duration::from_millis(50));
        summary.record_bandwidth_sleep(Duration::from_millis(20));

        assert_eq!(summary.total_elapsed(), Duration::from_millis(150));
        assert_eq!(summary.bandwidth_sleep(), Duration::from_millis(20));
    }

    #[test]
    fn record_file_list_stats() {
        let mut summary = LocalCopySummary::default();
        summary.record_file_list_entry(100);
        summary.record_file_list_entry(200);
        summary.record_file_list_generation(Duration::from_millis(50));
        summary.record_file_list_transfer(Duration::from_millis(30));

        assert_eq!(summary.file_list_size(), 300);
        assert_eq!(
            summary.file_list_generation_time(),
            Duration::from_millis(50)
        );
        assert_eq!(summary.file_list_transfer_time(), Duration::from_millis(30));
    }

    /// A local copy whose list builds in under a millisecond must still print
    /// "File list generation time", as upstream's clamped sender does.
    #[test]
    fn finalize_file_list_generation_never_reports_zero() {
        let mut summary = LocalCopySummary::default();
        summary.finalize_file_list_generation();
        assert_eq!(
            summary.file_list_generation_time(),
            Duration::from_millis(1)
        );
    }

    /// Upstream's `flist_buildtime` is whole milliseconds, so a sub-ms remainder
    /// is dropped rather than rounded into the printed seconds.
    #[test]
    fn finalize_file_list_generation_truncates_to_milliseconds() {
        let mut summary = LocalCopySummary::default();
        summary.record_file_list_generation(Duration::from_micros(2_700));
        summary.finalize_file_list_generation();
        assert_eq!(
            summary.file_list_generation_time(),
            Duration::from_millis(2)
        );
    }

    /// Remote summaries carry the sender's times verbatim, including a zero
    /// from a peer that sent none, so the CLI suppresses the line as upstream.
    #[test]
    fn with_file_list_times_carries_sender_figures() {
        let summary = LocalCopySummary::default().with_file_list_times(7, 3);
        assert_eq!(
            summary.file_list_generation_time(),
            Duration::from_millis(7)
        );
        assert_eq!(summary.file_list_transfer_time(), Duration::from_millis(3));
        let absent = LocalCopySummary::default().with_file_list_times(0, 0);
        assert_eq!(absent.file_list_generation_time(), Duration::ZERO);
    }

    #[test]
    fn record_total_bytes() {
        let mut summary = LocalCopySummary::default();
        summary.record_total_bytes(500);
        summary.record_total_bytes(300);

        assert_eq!(summary.total_source_bytes(), 800);
    }

    #[test]
    fn clear_file_list_size_zeroes_flist_and_keeps_sent() {
        // A local copy reports `File list size: 0` (upstream parity) and never
        // folds enumerated path lengths into `sent`. A no-change copy transmits
        // no data, so `bytes_sent` stays 0.
        let mut summary = LocalCopySummary::default();
        summary.record_file_list_entry(93);
        summary.record_file_list_entry(95);
        assert_eq!(summary.bytes_sent(), 0);
        assert_eq!(summary.file_list_size(), 188);

        summary.clear_file_list_size();

        assert_eq!(summary.bytes_sent(), 0);
        assert_eq!(summary.file_list_size(), 0);
    }

    #[test]
    fn copy_method_breakdown_counts_and_gates_acceleration() {
        let mut summary = LocalCopySummary::default();
        assert!(summary.copy_method_breakdown().is_empty());
        assert!(!summary.used_copy_acceleration());

        for _ in 0..400 {
            summary.record_copy_method(CopyMethodKind::Clonefile);
        }
        summary.record_copy_method(CopyMethodKind::Standard);
        summary.record_copy_method(CopyMethodKind::Standard);

        assert_eq!(
            summary.copy_method_breakdown(),
            vec![("clonefile (CoW)", 400), ("standard", 2)]
        );
        // A clone is an acceleration, so the gate trips even though some files
        // fell back to the standard path.
        assert!(summary.used_copy_acceleration());
    }

    #[test]
    fn copy_method_standard_only_does_not_gate_acceleration() {
        // A standard-only local copy must not trip the gate, so its `--stats`
        // output stays byte-identical to upstream (which has no Copy method line).
        let mut summary = LocalCopySummary::default();
        summary.record_copy_method(CopyMethodKind::Standard);
        assert_eq!(summary.copy_method_breakdown(), vec![("standard", 1)]);
        assert!(!summary.used_copy_acceleration());
    }

    #[test]
    fn copy_method_from_platform_maps_zero_copy_and_fallbacks() {
        use fast_io::CopyMethod;
        assert_eq!(
            CopyMethodKind::from_platform(CopyMethod::Clonefile),
            CopyMethodKind::Clonefile
        );
        assert_eq!(
            CopyMethodKind::from_platform(CopyMethod::CopyFileRange),
            CopyMethodKind::CopyFileRange
        );
        // Non-zero-copy platform results fold into the standard bucket.
        assert_eq!(
            CopyMethodKind::from_platform(CopyMethod::StandardCopy),
            CopyMethodKind::Standard
        );
        assert_eq!(
            CopyMethodKind::from_platform(CopyMethod::Copyfile),
            CopyMethodKind::Standard
        );
    }

    #[test]
    fn clear_file_list_size_keeps_literal_data() {
        // Clearing the flist size must leave already-counted literal data in
        // `bytes_sent` untouched - that data-only figure is what upstream's
        // `Total bytes sent` is built on for a local copy.
        let mut summary = LocalCopySummary::default();
        summary.record_file(1_000, 1_000, 0, None);
        summary.record_file_list_entry(40);
        assert_eq!(summary.bytes_sent(), 1_000);

        summary.clear_file_list_size();

        assert_eq!(summary.bytes_sent(), 1_000);
        assert_eq!(summary.file_list_size(), 0);
    }
}
