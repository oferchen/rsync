//! Itemize-changes and info-line emission for [`super::ReceiverContext`].
//!
//! Routes already-formatted info lines (itemize, skip notices) to the correct
//! sink and renders per-entry itemize output.

use protocol::flist::FileEntry;

use super::ReceiverContext;

/// Hard-link group number to the flat index of the group's leader.
pub(in crate::receiver) type HardlinkLeaders = std::collections::HashMap<u32, usize>;

/// The leaders found so far and how much of the file list they cover, so
/// each entry is looked at once however many passes ask for the map.
#[derive(Debug, Default)]
pub(in crate::receiver) struct HardlinkLeaderIndex {
    scanned: usize,
    /// Entries examined over the whole run; equal to `scanned` unless the
    /// map is rebuilt.
    pub(in crate::receiver) visits: usize,
    leaders: HardlinkLeaders,
}

/// A set of flat file-list indices, one bit per entry up to the highest
/// index stored: 125 KB for a list of 1,000,000 entries.
#[derive(Debug, Default)]
pub(in crate::receiver) struct FlatIndexSet {
    bits: Vec<u64>,
}

impl FlatIndexSet {
    /// Adds `idx` to the set.
    pub(in crate::receiver) fn insert(&mut self, idx: usize) {
        let word = idx / 64;
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        self.bits[word] |= 1 << (idx % 64);
    }

    /// Takes `idx` out of the set.
    pub(in crate::receiver) fn remove(&mut self, idx: usize) {
        if let Some(word) = self.bits.get_mut(idx / 64) {
            *word &= !(1 << (idx % 64));
        }
    }

    /// Whether `idx` is in the set.
    pub(in crate::receiver) fn contains(&self, idx: usize) -> bool {
        self.bits
            .get(idx / 64)
            .is_some_and(|word| word & (1 << (idx % 64)) != 0)
    }

    /// How many indices the set holds.
    #[cfg(all(test, unix))]
    pub(in crate::receiver) fn len(&self) -> usize {
        self.bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }
}

/// A hard-link group whose first member the generator skipped, so that a
/// later member stands in for it.
///
/// upstream: hlink.c:313-324 hard_link_check() - a member whose earlier
/// members all carry `FLAG_SKIP_HLINK` is the group's "virtual first".
#[derive(Debug, Clone)]
pub(in crate::receiver) struct VirtualFirst {
    /// The highest flat index of the group decided so far.
    decided: usize,
    /// The member standing in for the first one, once one has been found.
    leader: Option<usize>,
    /// The members whose failed stat is not reported yet, because a later
    /// member may still be transferred and linked to them.
    ///
    /// upstream: generator.c:2690-2695 `FLAG_HLINK_WAIT`.
    waiting: Vec<usize>,
}

impl ReceiverContext {
    /// Records that this run produced or verified the entry at `idx`: its
    /// quick check matched, its transfer committed, or an alternate
    /// directory supplied it. A hard-link group links to such a member only;
    /// one that merely exists holds whatever an earlier run left there.
    pub(in crate::receiver) fn note_hardlink_verified(&self, idx: usize) {
        if self.config.flags.hard_links {
            self.hardlink_verified.borrow_mut().insert(idx);
        }
    }

    /// Records that the generator skipped the hard-linked entry at `idx`, so
    /// the next member of its group is decided in its place and the link
    /// pass leaves this one as it is.
    ///
    /// upstream: generator.c:3019-3052 handle_skipped_hlink() ->
    /// hlink.c:618-631 skip_hard_link() sets `FLAG_SKIP_HLINK`.
    pub(in crate::receiver) fn note_hardlink_skipped(&self, idx: usize, entry: &FileEntry) {
        if self.config.flags.hard_links && entry.hlinked() && entry.hardlink_idx().is_some() {
            self.hardlink_skipped.borrow_mut().insert(idx);
            self.note_hardlink_deferred(idx, entry);
        }
    }

    /// Records that the hard-linked entry at `idx` stays absent without being
    /// skipped as a hard link: an identical `--compare-dest` file stands for
    /// it. The next member of its group is decided as usual, and this one is
    /// linked to whichever member ends up at the destination.
    ///
    /// upstream: generator.c:2631-2637 - `try_dests_reg()` returning -2 goes
    /// to `cleanup` without `handle_skipped_hlink()`.
    pub(in crate::receiver) fn note_hardlink_deferred(&self, idx: usize, entry: &FileEntry) {
        if !self.config.flags.hard_links || !entry.hlinked() {
            return;
        }
        let Some(gnum) = entry.hardlink_idx() else {
            return;
        };
        self.hardlink_virtual_first
            .borrow_mut()
            .entry(gnum)
            .or_insert(VirtualFirst {
                decided: idx,
                leader: None,
                waiting: Vec::new(),
            })
            .decided = idx;
    }

    /// Records that the hard-linked entry at `idx` cannot be stat'ed at the
    /// destination and waits for a later member of its group.
    ///
    /// upstream: generator.c:2690-2695 `recv_generator()` sets
    /// `FLAG_HLINK_WAIT` before it looks at the errno.
    pub(in crate::receiver) fn note_hardlink_waits(&self, idx: usize, entry: &FileEntry) {
        self.note_hardlink_deferred(idx, entry);
        let Some(gnum) = entry.hardlink_idx() else {
            return;
        };
        if let Some(group) = self.hardlink_virtual_first.borrow_mut().get_mut(&gnum) {
            group.waiting.push(idx);
        }
    }

    /// Whether an earlier member of `entry`'s hard-link group waits for a later
    /// one. Keeps a skipped member from looking for the last one of its group
    /// when no stat has failed.
    pub(in crate::receiver) fn hardlink_waits(&self, entry: &FileEntry) -> bool {
        let groups = self.hardlink_virtual_first.borrow();
        entry
            .hardlink_idx()
            .and_then(|gnum| groups.get(&gnum))
            .is_some_and(|group| !group.waiting.is_empty())
    }

    /// Takes the members of `entry`'s hard-link group that wait for a later one,
    /// or none once a member stands in for them: they are linked to it then.
    pub(in crate::receiver) fn take_waiting_hardlinks(&self, entry: &FileEntry) -> Vec<usize> {
        let mut groups = self.hardlink_virtual_first.borrow_mut();
        entry
            .hardlink_idx()
            .and_then(|gnum| groups.get_mut(&gnum))
            .filter(|group| group.leader.is_none())
            .map_or_default(|group| std::mem::take(&mut group.waiting))
    }

    /// The last member of every hard-link group among the entries received
    /// from flat index `start` on.
    ///
    /// upstream: hlink.c:137-208 `match_gnums()` - `FLAG_HLINK_LAST`.
    pub(in crate::receiver) fn last_hardlink_members(
        &self,
        start: usize,
    ) -> std::collections::HashMap<u32, usize> {
        self.file_list
            .iter_indexed()
            .skip(start.saturating_sub(self.file_list.live_start()))
            .filter(|(_, entry)| entry.is_active() && entry.hlinked())
            .filter_map(|(idx, entry)| Some((entry.hardlink_idx()?, idx)))
            .collect()
    }

    /// Whether the first member at `idx` is linked to a later member of its
    /// group: the generator left it absent without skipping it, and a later
    /// member was decided in its place.
    pub(in crate::receiver) fn hardlink_first_awaits_link(
        &self,
        idx: usize,
        entry: &FileEntry,
    ) -> bool {
        let groups = self.hardlink_virtual_first.borrow();
        !groups.is_empty()
            && entry
                .hardlink_idx()
                .is_some_and(|gnum| groups.contains_key(&gnum))
            && !self.hardlink_skipped.borrow().contains(idx)
    }

    /// Whether the follower at `idx` is next in line to stand in for the
    /// skipped earlier members of its group.
    pub(in crate::receiver) fn hardlink_follower_stands_in(
        &self,
        idx: usize,
        entry: &FileEntry,
    ) -> bool {
        let groups = self.hardlink_virtual_first.borrow();
        !groups.is_empty()
            && entry
                .hardlink_idx()
                .and_then(|gnum| groups.get(&gnum))
                .is_some_and(|group| group.leader.is_none() && idx > group.decided)
    }

    /// Records that the follower at `idx` was decided without being skipped
    /// as a hard link. `leads` when it is transferred or up to date, which
    /// makes it the member the rest of its group links to.
    pub(in crate::receiver) fn note_hardlink_follower_decided(
        &self,
        idx: usize,
        entry: &FileEntry,
        leads: bool,
    ) {
        let Some(gnum) = entry.hardlink_idx() else {
            return;
        };
        if let Some(group) = self.hardlink_virtual_first.borrow_mut().get_mut(&gnum) {
            group.decided = idx;
            if leads {
                group.leader = Some(idx);
            }
        }
    }

    /// The member the `follower` of group `gnum` links to: the group's first
    /// member, or the one standing in for it, and only when this run
    /// produced or verified it. Batch replay keeps the first member
    /// unconditionally, and so does a group of symlinks, devices or special
    /// files.
    fn hardlink_link_source(
        &self,
        gnum: u32,
        follower: &FileEntry,
        leaders: &HardlinkLeaders,
    ) -> Option<usize> {
        let first = leaders.get(&gnum).copied();
        if self.local_replay || !follower.is_file() {
            return first;
        }
        let source = match self.hardlink_virtual_first.borrow().get(&gnum) {
            Some(group) => group.leader?,
            None => first?,
        };
        self.hardlink_verified
            .borrow()
            .contains(source)
            .then_some(source)
    }
}

/// The smallest transport buffer assumed between the two sides: one page, the
/// least a Linux pipe holds once a user is over the pipe-pages soft limit
/// (pipe(7)). The usual transports hold more: 64 KiB for a Linux pipe, 16 KiB
/// for a macOS one, about 200 KiB for a socket pair.
const SMALLEST_TRANSPORT_BUFFER: usize = 4096;

/// The phase-ending `NDX_DONE` and its frame header, which may still be in
/// the buffer when the first batch of follower records is written.
const PENDING_NDX_DONE: usize = 5;

/// How many bytes of hard-link follower records go out before their echoes
/// are read.
///
/// The sender echoes each record and stops reading when its echoes have
/// nowhere to go, so the receiver must never block writing records while
/// echoes are unread. Every echo of the previous batch has been read before a
/// batch starts, which means the sender has consumed all earlier records and
/// the buffer in its direction is empty, bar that `NDX_DONE`. A batch that
/// fits the smallest buffer therefore goes out whole whether or not the
/// sender is reading, and the receiver is back at its read before the sender
/// can be left waiting. A single record larger than the budget is a batch of
/// its own: the sender has no echoes outstanding then, so it is reading.
///
/// The cost is one round trip for each budget's worth of records, which
/// rsync does not pay: its generator writes while its receiver reads. Sending
/// each record as its link is made, inside the request and reply flow,
/// removes both the burst and the round trips.
const FOLLOWER_RECORD_BUDGET: usize = SMALLEST_TRANSPORT_BUFFER - PENDING_NDX_DONE;

/// The most a follower record takes on the wire besides the leader's name: a
/// five-byte index (io.c:write_ndx()), the two-byte item flags, a two-byte
/// name length (io.c:write_vstring()) and, should the writer end a frame
/// after it, a four-byte multiplex header.
const MAX_RECORD_OVERHEAD: usize = 13;

impl ReceiverContext {
    /// Returns whether itemize-changes output should be produced for this
    /// transfer.
    ///
    /// Emitted whenever the user requested `--itemize-changes` (`-i`). Only a
    /// client receiver (a pull, where oc is the generator/receiver on the
    /// client) writes the row to its own stdout (see [`Self::emit_itemize`]); a
    /// server receiver (the remote end of a push) produces no client-visible
    /// row, since upstream `log.c:1149` gates the `FCLIENT` write on `!am_server`
    /// and the push row is printed by the client's sender instead.
    #[must_use]
    pub(in crate::receiver) const fn should_emit_itemize(&self) -> bool {
        // A custom `--out-format` on a pull also drives one client-visible row
        // per logged entry (upstream `log_item` fires whenever `stdout_format`
        // is set, log.c:1149), so the same itemize call sites must run; the row
        // is then collected as an event rather than written as a string (see
        // [`Self::record_itemize`] / [`Self::collect_out_format_events`]).
        self.config.flags.info_flags.itemize || self.collect_out_format_events()
    }

    /// Returns whether this receiver itemizes every entry to the peer's
    /// sender, whatever output the client asked for.
    ///
    /// upstream: generator.c:3257-3258 - at protocol >= 29 the generator sets
    /// `itemizing = 1` unconditionally, on a client as on a server, so each
    /// significant entry's `NDX + iflags` reaches the sender. A pushing
    /// client's sender prints it under `-v` as well as `-i` (sender.c:303
    /// maybe_log_item()); a server's sender logs it. Only the wire half
    /// applies here; a client-mode receiver also prints its own rows.
    #[must_use]
    pub(in crate::receiver) const fn forwards_itemize_to_sender(&self) -> bool {
        self.protocol.supports_iflags()
    }

    /// Tallies one received file-list entry into the `--stats` counters.
    ///
    /// Called from the read loop for every entry of the initial list and of
    /// each INC_RECURSE sub-list, before the list is sorted and cleaned, so a
    /// duplicate the clean later tombstones and a directory `--prune-empty-dirs`
    /// later clears are still counted, exactly as upstream counts them.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3339-3352` - `recv_file_list()` bumps the per-type counters
    ///   in its read loop; a regular file is "Already counted" by the caller's
    ///   total.
    /// - `flist.c:1639-1640` - `recv_file_entry()` adds the length of a regular
    ///   file or symlink to `stats.total_size`.
    pub(in crate::receiver) fn count_received_entry(&mut self, entry: &protocol::flist::FileEntry) {
        self.received_files_total += 1;
        let (dirs, symlinks, devices, specials) = &mut self.received_type_counts;
        // upstream: flist.c:3339-3352 - the final `else` counts every other
        // mode as special, including the mode-0 placeholder a
        // `--delete-missing-args` sender emits. The sender tallies with an
        // explicit IS_SPECIAL (flist.c:766), so only the receiver counts it.
        if entry.is_dir() {
            *dirs += 1;
        } else if entry.is_symlink() {
            *symlinks += 1;
        } else if entry.is_device() {
            *devices += 1;
        } else if !entry.is_file() {
            *specials += 1;
        }
        if matches!(
            entry.file_type(),
            protocol::flist::FileType::Regular | protocol::flist::FileType::Symlink
        ) {
            self.received_total_size += entry.size();
        }
    }

    /// Per-type counts the pulling client needs to reconstruct the `--stats`
    /// "Number of files" breakdown.
    ///
    /// Returns `(dirs, symlinks, devices, specials)`; the regular-file count is
    /// the remainder (`files_listed - sum`). Reads the receive-time counters, so
    /// the result is unaffected by reclaimed INC_RECURSE segments.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:413-437` - `output_itemized_counts()` derives `reg` as the
    ///   total minus the other four categories.
    pub(in crate::receiver) const fn file_type_counts(&self) -> (u64, u64, u64, u64) {
        self.received_type_counts
    }
    /// Copies the receive-time file-list tallies into `stats`.
    ///
    /// Covers the "Number of files" total and its per-type breakdown. Read
    /// after the transfer loop, because incremental recursion keeps appending
    /// sub-list segments until then.
    ///
    /// upstream: flist.c:3438 - `stats.num_files += flist->used` per
    /// `recv_file_list()` call, sub-lists included.
    pub(in crate::receiver) fn apply_received_list_counts(
        &self,
        stats: &mut crate::receiver::stats::TransferStats,
    ) {
        let (num_dirs, num_symlinks, num_devices, num_specials) = self.file_type_counts();
        stats.files_listed = self.received_files_total;
        stats.entries_received = self.received_files_total as u64;
        stats.num_dirs = num_dirs;
        stats.num_symlinks = num_symlinks;
        stats.num_devices = num_devices;
        stats.num_specials = num_specials;
    }

    /// Sum of source sizes counted toward the `--stats` "total size".
    ///
    /// Only regular files and symlinks contribute, never directories, devices,
    /// or FIFOs - directory `st_size` in particular would inflate the total.
    /// Reads the receive-time counter (see [`Self::count_received_entry`]).
    pub(in crate::receiver) const fn total_source_size(&self) -> u64 {
        self.received_total_size
    }

    /// Computes the itemize flags for an existing (already-present) directory
    /// by comparing its current on-disk metadata against the sender's file-list
    /// entry, mirroring upstream `generator.c:2305-2308` -> `itemize()` for the
    /// `statret == 0` directory branch.
    ///
    /// Upstream's `itemize()` sets `ITEM_REPORT_TIME` for a directory whenever
    /// `mtime_differs(&sxp->st, file)` (`generator.c:615-619`, `keep_time` true
    /// for a dir under `--times`), independent of `--checksum`: the transfer
    /// root `.` therefore emits `.d..t......` when the destination directory
    /// mtime differs from the source. The previous receiver behaviour passed
    /// `iflags == 0` for every existing directory, so this row was never
    /// produced on a remote pull.
    ///
    /// Must be called BEFORE the directory's metadata is (re)applied so the
    /// stat reflects the pre-transfer state upstream's `itemize()` compares
    /// against. Returns raw flags (0 when nothing differs or the stat fails,
    /// matching upstream's benign "no change" outcome).
    pub(in crate::receiver) fn existing_dir_iflags(
        &self,
        entry: &protocol::flist::FileEntry,
        dir_path: &std::path::Path,
    ) -> u32 {
        match fast_io::destination_at::metadata(dir_path) {
            Ok(meta) => self.itemize_existing_flags(entry, dir_path, Some(&meta), 0),
            // Not `None`: a failed stat is upstream's benign "no change"
            // outcome here, not the `statret < 0` ITEM_IS_NEW leg.
            Err(_) => 0,
        }
    }

    /// Upstream's `itemize()` sets `ITEM_REPORT_TIME` for an up-to-date symlink
    /// (same target) whenever the link's own mtime differs from the sender and
    /// times are preserved for links - `keep_time = !omit_link_times` at
    /// `generator.c:599-603`, compared at `generator.c:615-619`. The up-to-date
    /// branch still calls `itemize(fname, file, ndx, 0, &sx, 0, 0, NULL)`
    /// (`generator.c:2406-2410`), so an mtime-only difference prints
    /// `.L..t......`. The previous receiver behaviour passed `iflags == 0` for
    /// every up-to-date symlink, so that row was never produced.
    ///
    /// Must be called BEFORE the symlink's metadata is (re)applied: upstream's
    /// `link_stat` fills `sx` before `set_file_attrs()` runs, so the compared
    /// mtime is the pre-transfer on-disk value, not the value the receiver is
    /// about to write. `link_meta` is the caller's `lstat` of the link (no
    /// target follow), taken through the destination sandbox on Unix, so the
    /// compared mtime is the link's own. Returns raw flags (0 when
    /// nothing differs or the lstat fails - upstream's benign "no change"
    /// outcome, not the `statret < 0` ITEM_IS_NEW leg).
    pub(in crate::receiver) fn existing_symlink_iflags(
        &self,
        entry: &protocol::flist::FileEntry,
        link_path: &std::path::Path,
        link_meta: Option<&fast_io::EntryMetadata>,
    ) -> u32 {
        link_meta.map_or(0, |meta| {
            self.itemize_existing_flags(entry, link_path, Some(meta), 0)
        })
    }

    /// Whether upstream would print the transfer root's plain-`-v` NAME line
    /// (`./`) for this run.
    ///
    /// Upstream emits a directory's `-v` name only when `set_file_attrs()`
    /// changed it (`generator.c:2331-2334`). For the implied root `.` that is
    /// true when oc created the destination root (`FLAG_DIR_CREATED`,
    /// `main.c:878-880`) or when the root's pre-transfer attributes differ from
    /// the source entry. Must be consulted BEFORE `create_directories` applies
    /// the root's metadata (and before child mkdirs bump the root mtime), so the
    /// stat reflects the pre-transfer state - the same pre-mkdir gate the `-i`
    /// root row uses (see `existing_dir_iflags`).
    ///
    /// A destination root that is absent pre-transfer is still named: upstream
    /// "creates" it even under `--dry-run` (`main.c:857-883`; `do_mkdir` is a
    /// dry-run no-op, syscall.c), `FLAG_DIR_CREATED` then forces `statret = -1`
    /// (`generator.c:2289-2290`) and `set_file_attrs()` returns 1 for the
    /// missing dest under dry-run (`rsync.c:532-533`), so the `./` row prints.
    /// `--list-only` never reaches `get_local_name()`'s mkdir (`main.c:785`),
    /// so no row is added there.
    pub(in crate::receiver) fn root_verbose_name_emit(&self, dest_dir: &std::path::Path) -> bool {
        if self.dest_root == crate::receiver::dest_root::DestRoot::Created {
            return true;
        }
        self.file_list
            .iter()
            .find(|entry| entry.is_dir() && entry.path().as_os_str() == ".")
            .is_some_and(|entry| match std::fs::metadata(dest_dir) {
                Ok(meta) => crate::generator::ItemFlags::from_raw(self.itemize_existing_flags(
                    entry,
                    dest_dir,
                    Some(&fast_io::EntryMetadata::from(meta)),
                    0,
                ))
                .has_significant_flags(),
                Err(_) => !self.config.flags.list_only,
            })
    }

    /// Builds the plain-`-v` directory NAME lines (bare `path/`, no newline)
    /// keyed by flist index, gated exactly as upstream gates the directory name
    /// output at `generator.c:2331-2334`: a directory prints only when
    /// `set_file_attrs()` changed it - i.e. it was newly created or its
    /// pre-transfer attributes differ from the source entry.
    ///
    /// Must be called BEFORE `create_directories` applies the directories'
    /// metadata (and before child mkdirs bump a parent's mtime), so each stat
    /// reflects the pre-transfer state - the same pre-mkdir gate the `-i` rows
    /// use (see [`Self::existing_dir_iflags`]). A destination directory that is
    /// absent pre-transfer (a fresh transfer, `--list-only`, or a dry run) is
    /// treated as newly created and always named, preserving the prior output
    /// for those cases; only an unchanged re-sync now correctly stays silent.
    pub(in crate::receiver) fn verbose_dir_name_lines(
        &self,
        dest_dir: &std::path::Path,
    ) -> Vec<(usize, String)> {
        self.verbose_dir_name_lines_in_range(0..self.file_list.len(), dest_dir)
    }

    /// Range-scoped [`verbose_dir_name_lines`](Self::verbose_dir_name_lines):
    /// builds the plain-`-v` directory name lines for the flist indices in
    /// `range` only, keyed by the absolute flist index. The streaming
    /// INC_RECURSE driver calls this per sub-list segment (a segment's entries
    /// are the only ones resident when it is walked), before that segment's
    /// directories are created, so each stat reflects pre-transfer state - the
    /// same gate the whole-list variant applies. The batch driver delegates the
    /// whole list (`0..len`) here, so both share one gate.
    pub(in crate::receiver) fn verbose_dir_name_lines_in_range(
        &self,
        range: std::ops::Range<usize>,
        dest_dir: &std::path::Path,
    ) -> Vec<(usize, String)> {
        let start = range.start;
        self.file_list[range]
            .iter()
            .enumerate()
            .map(|(i, entry)| (start + i, entry))
            .filter_map(|(idx, entry)| {
                // upstream: generator.c:2238 returns before itemize() for an
                // implied parent, so it is never named.
                if !entry.is_dir() || self.skips_implied_dir(entry) {
                    return None;
                }
                let rel = entry.path();
                if rel.as_os_str() == "." {
                    return self
                        .root_verbose_name_emit(dest_dir)
                        .then(|| (idx, "./".to_string()));
                }
                let dir_path = dest_dir.join(rel);
                let emit = match std::fs::symlink_metadata(&dir_path) {
                    // upstream: itemize() compares an existing dir's pre-apply
                    // stat and prints its name only when an attribute differs.
                    Ok(meta) if meta.is_dir() => {
                        crate::generator::ItemFlags::from_raw(self.itemize_existing_flags(
                            entry,
                            &dir_path,
                            Some(&fast_io::EntryMetadata::from(meta)),
                            0,
                        ))
                        .has_significant_flags()
                    }
                    // Present but not a directory: upstream deletes it and
                    // creates the dir (ITEM_IS_NEW), so it is named.
                    Ok(_) => true,
                    // Absent pre-transfer: the dir will be created (named), or
                    // this is a list-only/dry-run with no destination tree.
                    // upstream: generator.c:2163-2175 - --existing skips an
                    // absent dir before set_file_attrs(), so it is never named.
                    Err(_) => {
                        !self.config.file_selection.existing_only || self.config.flags.list_only
                    }
                };
                emit.then(|| (idx, format!("{}/", self.listed_path(entry).display())))
            })
            .collect()
    }

    /// Records one newly created entry (destination absent before the transfer)
    /// against the receiver's per-type created tally, classifying it by the
    /// entry's Unix mode bits.
    ///
    /// Call once per `ITEM_IS_NEW` entry - a new directory, symlink, device,
    /// FIFO, or regular file - regardless of whether any file data moved and
    /// regardless of `--itemize-changes` visibility. Upstream counts these in
    /// the receiver independent of the `-i` gate, so the `--stats` breakdown is
    /// correct even without itemize output. The tally is folded into the
    /// returned `TransferStats` and never crosses the wire.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:999-1009` - `stats.created_files++` plus the per-mode
    ///   `created_dirs`/`created_symlinks`/`created_devices`/`created_specials`
    ///   cascade under the `iflags & ITEM_IS_NEW` guard.
    pub(in crate::receiver) fn record_created(&self, mode: u32) {
        let mut stats = self.created_stats.get();
        stats.record(mode);
        self.created_stats.set(stats);
    }

    /// Routes an already-formatted info line (itemize, skip notice) to the
    /// correct sink: a server receiver multiplexes it as `MSG_INFO`; a client
    /// receiver (pull) writes it directly to stdout.
    ///
    /// upstream: log.c:rwrite() - `am_server` -> `MSG_INFO`, else write to the
    /// client output fd.
    pub(in crate::receiver) fn emit_info_line<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        line: &str,
    ) -> std::io::Result<()> {
        self.emit_info_bytes(writer, line.as_bytes())
    }

    /// [`Self::emit_info_line`] for a line that need not be UTF-8, such as one
    /// carrying a file name.
    pub(in crate::receiver) fn emit_info_bytes<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        line: &[u8],
    ) -> std::io::Result<()> {
        if self.config.connection.client_mode {
            logging::emit_line(logging::LogCode::Info, line);
            Ok(())
        } else {
            self.log_daemon_message(line);
            writer.send_msg_info(line)
        }
    }

    /// Routes an already-formatted `FERROR_XFER` diagnostic to the correct
    /// sink and records it as this run's `got_xfer_error`.
    ///
    /// A server receiver (the daemon side of a push) frames the text as
    /// `MSG_ERROR_XFER` *instead of* writing it to its own stderr, exactly as
    /// upstream's `rwrite()` does under `am_server`: the pushing client renders
    /// the line and its `got_xfer_error` lifts the run to `RERR_PARTIAL`. A
    /// client receiver (pull) writes to stderr directly.
    ///
    /// The flag is set on both sides regardless of the sink, because upstream
    /// sets `got_xfer_error` in `rwrite()` before the server-vs-client branch -
    /// a daemon that only *reports* the refusal still exits `RERR_PARTIAL`.
    ///
    /// `line` carries its trailing newline, as upstream's payload does. It is
    /// raw bytes so a file name that is not valid UTF-8 reaches the peer
    /// verbatim; the peer escapes it for display.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:607-608` - `case FERROR_XFER: got_xfer_error = 1;`, before the
    ///   `am_server` branch
    /// - `log.c:626-635` - `am_server` sends the frame and returns
    /// - `io.c:1999` - the peer maps `MSG_ERROR_XFER` back to `FERROR_XFER`
    /// - `cleanup.c:236-237` - `got_xfer_error` lifts a zero exit to `RERR_PARTIAL`
    pub(in crate::receiver) fn emit_error_xfer_line<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        line: impl AsRef<[u8]>,
    ) -> std::io::Result<()> {
        self.got_xfer_error.set(true);
        if self.config.connection.client_mode {
            logging::emit_line(logging::LogCode::ErrorXfer, line.as_ref());
            Ok(())
        } else {
            let line = line.as_ref();
            self.log_daemon_message(line);
            writer.send_msg_error_xfer(line)
        }
    }

    /// Builds the `ERROR: daemon refused to receive <kind> "<name>"` line from
    /// the entry's raw name bytes.
    ///
    /// upstream: generator.c:2048-2050 prints `fname` verbatim.
    pub(in crate::receiver) fn daemon_refusal_line(kind: &str, name: &[u8]) -> Vec<u8> {
        let mut line = format!("ERROR: daemon refused to receive {kind} \"").into_bytes();
        line.extend_from_slice(name);
        line.extend_from_slice(b"\"\n");
        line
    }

    /// Whether the module's daemon filter refuses a non-directory entry,
    /// reporting the refusal the way `recv_generator()` does.
    ///
    /// upstream: generator.c:2040-2054 - `check_filter(&daemon_filter_list,
    /// ...)` runs for every entry type before any type-specific branch, so an
    /// excluded regular file, symlink, device, special or hard-link follower
    /// is refused as a `file`. An entry below an already-refused directory is
    /// dropped in silence (generator.c:2025-2033).
    ///
    /// # Errors
    ///
    /// As [`DaemonFilterGate::allows`](super::daemon_filter::DaemonFilterGate::allows).
    pub(in crate::receiver) fn daemon_refuses_non_dir<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        filters: Option<&mut super::daemon_filter::DaemonFilterGate>,
        writer: &mut W,
        entry: &FileEntry,
    ) -> std::io::Result<bool> {
        let Some(filters) = filters else {
            return Ok(false);
        };
        let name = entry.path();
        if name.as_os_str() == "." {
            return Ok(false);
        }
        if filters.refuses_ancestor(name)? {
            return Ok(true);
        }
        if filters.allows(name, false)? {
            return Ok(false);
        }
        let _ = self.emit_error_xfer_line(
            writer,
            Self::daemon_refusal_line("file", &entry.name_bytes()),
        );
        Ok(true)
    }

    /// Reports a failed generator-side operation the way upstream's
    /// `rsyserr(FERROR_XFER, errno, ...)` does: `rsync: [generator] <what>:
    /// <strerror> (<errno>)`, routed and counted by
    /// [`Self::emit_error_xfer_line`].
    ///
    /// `what` is the already-formatted operation text, e.g. `mknod "<path>"
    /// failed`. The role tag comes from one place, [`crate::role_trailer::GENERATOR`].
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:760-786` - `rsyserr()` prefixes `RSYNC_NAME ": [%s] "` with
    ///   `who_am_i()` and appends `": %s (%d)\n"`
    pub(in crate::receiver) fn emit_generator_error_xfer<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        what: &str,
        error: &std::io::Error,
    ) -> std::io::Result<()> {
        self.emit_error_xfer_line(
            writer,
            format!(
                "rsync: [{}] {what}: {}\n",
                crate::role_trailer::GENERATOR,
                logging::upstream_errno_text(error)
            ),
        )
    }

    /// Reports a failed generator-side `set_file_attrs()` step as the
    /// `FERROR_XFER` line upstream prints for it, naming the path the way
    /// `full_fname()` does.
    ///
    /// An operation `set_file_attrs()` has no `rsyserr()` arm for keeps the
    /// error's own rendering, still as `FERROR_XFER`.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:694-696`, `rsync.c:809`, `rsync.c:843-844` - the chown/chgrp,
    ///   times, and permissions arms, each `rsyserr(FERROR_XFER, ...)`
    pub(in crate::receiver) fn emit_generator_attrs_failure<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        dest_dir: &std::path::Path,
        error: &metadata::MetadataError,
    ) -> std::io::Result<()> {
        self.emit_attrs_failure(writer, dest_dir, error, crate::role_trailer::GENERATOR)
    }

    /// [`Self::emit_generator_attrs_failure`] under the `who_am_i()` tag of
    /// the half that ran the step.
    pub(in crate::receiver) fn emit_attrs_failure<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &std::path::Path,
        error: &metadata::MetadataError,
        role: &str,
    ) -> std::io::Result<()> {
        // upstream: flist.c:2989-2990 - the transfer root's entry is named
        // ".", so `full_fname()` renders it as `<dest>/.`.
        let fname = if error.path() == dest_dir {
            crate::full_fname::full_fname_dot_entry(dest_dir, self.full_fname_paths(dest_dir))
        } else {
            self.full_fname_in_dest(dest_dir, error.path())
        };
        let text = error
            .set_file_attrs_text(&fname)
            .unwrap_or_else(|| error.to_string());
        self.emit_error_xfer_line(writer, format!("rsync: [{role}] {text}\n"))
    }

    /// Renders `path` the way upstream `full_fname()` does from the generator,
    /// whose `curr_dir` is the destination directory.
    ///
    /// A daemon receiver strips the module root and appends ` (in MODULE)`;
    /// any other receiver renders against the process working directory, so a
    /// relative destination still prints absolute, as upstream does after its
    /// `change_dir()` into the destination.
    ///
    /// # Upstream Reference
    ///
    /// - `util1.c:1650` - `full_fname()`
    pub(in crate::receiver) fn full_fname_in_dest(
        &self,
        dest_dir: &std::path::Path,
        path: &std::path::Path,
    ) -> String {
        crate::full_fname::full_fname_path(path, self.full_fname_paths(dest_dir))
    }

    /// The `full_fname()` context of this receiver: the daemon module's when
    /// one is served, otherwise the process working directory.
    fn full_fname_paths<'a>(
        &'a self,
        dest_dir: &'a std::path::Path,
    ) -> crate::full_fname::FullFnamePaths<'a> {
        let connection = &self.config.connection;
        match (
            connection.daemon_module.as_deref(),
            connection.served_root.as_ref(),
        ) {
            (Some(module), Some(served)) => {
                crate::full_fname::FullFnamePaths::daemon(module, served, dest_dir)
            }
            _ => crate::full_fname::FullFnamePaths::non_daemon(),
        }
    }

    /// Routes an already-formatted `FWARNING` diagnostic to the correct sink.
    ///
    /// Same routing as [`Self::emit_error_line`]: a server receiver frames the
    /// text as `MSG_WARNING` so the client on the far end renders it, while a
    /// client receiver (pull) owns its own stderr and writes there. The server
    /// writer routes the line and, below protocol 30, frames it as `MSG_INFO`,
    /// the only code the older peer understands.
    ///
    /// `line` carries its trailing newline, as upstream's payload does.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:609-611` - `FWARNING` selects stderr on the non-server side
    /// - `log.c:626-635` - `am_server` sends the frame *instead of* writing it
    /// - `log.c:628-633` - `protocol_version < 30` maps `MSG_WARNING` to `MSG_INFO`
    pub(in crate::receiver) fn emit_warning_line<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        line: &str,
    ) -> std::io::Result<()> {
        if self.config.connection.client_mode {
            logging::emit_line(logging::LogCode::Warning, line.as_bytes());
            return Ok(());
        }
        self.log_daemon_message(line.as_bytes());
        writer.send_msg_warning(line.as_bytes())
    }

    /// Routes an already-formatted `FERROR` diagnostic to the correct sink.
    ///
    /// Same routing as [`Self::emit_error_xfer_line`], but the peer's
    /// `got_xfer_error` stays clear: upstream reserves that flag for
    /// `FERROR_XFER`, so a bare `FERROR` notice never changes the exit code on
    /// its own.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:606-611` - `FERROR` -> `MSG_ERROR`, no `got_xfer_error`
    pub(in crate::receiver) fn emit_error_line<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        line: &str,
    ) -> std::io::Result<()> {
        if self.config.connection.client_mode {
            logging::emit_line(logging::LogCode::Error, line.as_bytes());
            Ok(())
        } else {
            self.log_daemon_message(line.as_bytes());
            writer.send_msg_error(line.as_bytes())
        }
    }

    /// Writes a server-side diagnostic to the daemon's module log before the
    /// caller frames it for the peer.
    ///
    /// upstream: log.c:588-600 - `rwrite()` hands the message to `logit()` on
    /// `am_daemon` before the `am_server` branch frames it for the peer, so the
    /// line is in the daemon's log before the client can read it. The bytes are
    /// kept as sent, so a file name that is not valid UTF-8 is logged verbatim.
    fn log_daemon_message(&self, line: &[u8]) {
        if let Some(log) = &self.daemon_log_sink {
            log.write(line.strip_suffix(b"\n").unwrap_or(line));
        }
    }

    /// Builds the display context for itemize time-position rendering.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:1026-1028` - symlink time: `T` when `!preserve_mtimes || !receiver_symlink_times`
    /// - `log.c:1034-1035` - non-symlink time: `T` when `!preserve_mtimes`
    fn itemize_context(&self) -> crate::generator::itemize::ItemizeContext {
        crate::generator::itemize::ItemizeContext {
            preserve_mtimes: self.config.flags.times,
            receiver_symlink_times: self
                .compat_flags
                .is_some_and(|f| f.contains(protocol::CompatibilityFlags::SYMLINK_TIMES)),
        }
    }

    /// Renders the itemize line for a file entry, or `None` when the entry is
    /// completely unchanged and the itemize level does not request unchanged
    /// rows.
    ///
    /// Pure formatting: applies the created-root-directory override and the
    /// significance gate, then formats via `format_itemize_line`. `xname` is the
    /// alternate-basis name (the hard-link leader from `hlink.c:244-251`); when
    /// present and non-empty it renders the `%L` ` => <xname>` suffix. Routing
    /// to a sink (stdout vs MSG_INFO vs suppression) is the caller's concern -
    /// see [`Self::emit_itemize`].
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:671-673` - `iflags & (SIGNIFICANT_ITEM_FLAGS|ITEM_REPORT_XATTR)`
    /// - `main.c:878-880` - `FLAG_DIR_CREATED` for a pre-flight-mkdir'd root
    /// - `log.c:956` - `%L` renders ` => hlink` for a non-empty xname
    /// - `log.c:1022-1028` - direction glyph selection
    pub(in crate::receiver) fn render_itemize_line(
        &self,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) -> Option<String> {
        let effective_iflags = self.itemize_effective_flags(iflags, entry)?;
        let ctx = self.itemize_context();
        Some(crate::generator::itemize::format_itemize_line(
            &effective_iflags,
            &self.listed_entry(entry),
            self.itemize_is_sender(),
            &ctx,
            xname,
        ))
    }

    /// Applies the created-root override and the significance gate to raw item
    /// flags, returning the effective flags to render or `None` when the entry
    /// is unchanged and unchanged rows are not requested.
    ///
    /// Shared by [`Self::render_itemize_line`] (default string output) and
    /// [`Self::build_event_row`] (custom `--out-format` events) so both apply an
    /// identical gate and glyph.
    fn itemize_effective_flags(
        &self,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
    ) -> Option<crate::generator::ItemFlags> {
        // upstream: main.c:878-880 - when the receiver pre-flight-mkdirs the
        // destination root, `flist->files[0]->flags |= FLAG_DIR_CREATED`. The
        // generator's `itemize()` then sees `statret < 0` for the root entry,
        // ORs in `ITEM_IS_NEW`, and emits `cd+++++++++ ./`. oc-rsync's
        // `create_directory_incremental` cannot observe the
        // `ensure_dest_root_exists` mkdir after the fact, so the root entry
        // arrives here with `iflags == 0`. Force the created-directory glyph
        // ONLY when the pre-flight mkdir actually created the root this run
        // (`dest_root` is `DestRoot::Created`); when the dest root already existed (e.g.
        // `up1/ -> up2/`), `FLAG_DIR_CREATED` is clear upstream and the root
        // reports a metadata-only row that the significance gate drops.
        let is_created_root_dir = (self.dest_root == crate::receiver::dest_root::DestRoot::Created)
            && entry.is_dir()
            && entry.path().as_os_str() == ".";
        // upstream: generator.c:671-672 - emit when significant flags are set OR
        // the itemize level requests unchanged rows (`-ii` / `--info=name2` /
        // `-vv`). Without one of those, an all-unchanged entry produces no line.
        let show_unchanged =
            self.config.flags.info_flags.itemize_unchanged || self.config.flags.verbose_level > 1;
        if !is_created_root_dir && !show_unchanged && !iflags.has_significant_flags() {
            return None;
        }
        Some(if is_created_root_dir {
            // upstream: generator.c:2305-2308 + generator.c:669-675 - a root that
            // the pre-flight mkdir created this run is itemize()'d with
            // `statret < 0`, which takes the `else` branch and ORs
            // `ITEM_LOCAL_CHANGE | ITEM_IS_NEW` WITHOUT computing any attribute
            // diff. Force the same bits here so a created root always renders the
            // full `cd+++++++++` glyph, even though `existing_dir_iflags` (which
            // classifies the already-mkdir'd root as "existing") may have
            // computed a spurious `ITEM_REPORT_TIME` against the fresh dir mtime.
            crate::generator::ItemFlags::from_raw(
                crate::generator::ItemFlags::ITEM_LOCAL_CHANGE
                    | crate::generator::ItemFlags::ITEM_IS_NEW,
            )
        } else {
            *iflags
        })
    }

    /// The name `entry` is shown under: its file-list name. Only the lone
    /// entry the single-file rename wrote under the destination's name
    /// differs, and it is the only entry of such a transfer.
    ///
    /// upstream: log.c log_item() and recv_generator() print `f_name(file)`;
    /// `local_name` (main.c:926) only chooses where the entry is written.
    pub(in crate::receiver) fn listed_path<'a>(
        &'a self,
        entry: &'a FileEntry,
    ) -> &'a std::path::Path {
        self.single_file_renamed_from
            .as_deref()
            .unwrap_or_else(|| entry.path())
    }

    /// `entry` under its [`listed_path`](Self::listed_path); a copy only for
    /// the renamed lone entry.
    fn listed_entry<'a>(&self, entry: &'a FileEntry) -> std::borrow::Cow<'a, FileEntry> {
        match &self.single_file_renamed_from {
            None => std::borrow::Cow::Borrowed(entry),
            Some(listed) => {
                let mut shown = entry.clone();
                shown.set_name(listed.clone());
                std::borrow::Cow::Owned(shown)
            }
        }
    }

    /// Direction of the `%i` glyph for this receiver.
    ///
    /// upstream: log.c:1022-1028 - the direction glyph is `<` when
    /// `!local_server && *op == 's'` (this side's peer is the sender's client)
    /// and `>` otherwise. `op` is `am_sender ? "send" : "recv"` (log.c:1147), and
    /// the client-visible itemize is always produced by the non-`am_server`
    /// side. A server-mode receiver is only ever the remote end of a push (the
    /// client is the sender), so it renders `<`; a client-mode receiver is a
    /// local pull and renders `>`.
    const fn itemize_is_sender(&self) -> bool {
        !self.config.connection.client_mode
    }

    /// Whether a custom `--out-format` should collect metadata-bearing events
    /// for the CLI to render instead of writing the receiver's own itemize
    /// string to stdout. True only on a pulling client (`client_mode`) with
    /// `info_flags.out_format_active` set.
    pub(in crate::receiver) const fn collect_out_format_events(&self) -> bool {
        self.config.flags.info_flags.out_format_active && self.config.connection.client_mode
    }

    /// Builds the owned metadata row for a custom `--out-format` event, applying
    /// the same significance gate and `%i` glyph as [`Self::render_itemize_line`].
    ///
    /// `xname` is the hard-link group leader's transfer-relative name for a
    /// hard-link follower (upstream `hlink.c:244-251` `realname`); it is carried
    /// into the row's `hardlink_leader` so the CLI renders the `%L` ` => <leader>`
    /// suffix (upstream `log.c:956`). `None` for every non-follower row.
    fn build_event_row(
        &self,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) -> Option<crate::progress::OwnedItemizeRow> {
        let effective_iflags = self.itemize_effective_flags(iflags, entry)?;
        let listed = self.listed_entry(entry);
        let entry = &*listed;
        let ctx = self.itemize_context();
        let is_sender = self.itemize_is_sender();
        let line = crate::generator::itemize::format_itemize_line(
            &effective_iflags,
            entry,
            is_sender,
            &ctx,
            xname,
        );
        let itemize =
            crate::generator::itemize::format_iflags(&effective_iflags, entry, is_sender, &ctx);
        let raw = effective_iflags.raw();
        // upstream: log.c:956 gates the ` => hlink` suffix on `hlink && *hlink`,
        // so an empty xname carries no leader (an already-correct hard-link alias
        // itemized with the empty string, hlink.c:229-240).
        let hardlink_leader = xname
            .filter(|bytes| !bytes.is_empty())
            .map(bytes_to_path_buf);
        Some(crate::progress::OwnedItemizeRow {
            line,
            itemize,
            name: entry.path().clone(),
            // upstream log.c: `%f` only joins F_PATHNAME when am_sender. On a pull
            // the local client is the receiver, so `%f` is the relative name (==
            // `%n` minus a directory's trailing slash) - no source prefix.
            source_prefix: None,
            size: entry.size(),
            mtime: entry.mtime(),
            mtime_nsec: entry.mtime_nsec(),
            mode: entry.mode(),
            uid: entry.uid(),
            gid: entry.gid(),
            is_dir: entry.is_dir(),
            is_symlink: entry.is_symlink(),
            symlink_target: entry.link_target().cloned(),
            hardlink_leader,
            is_new: raw & crate::generator::ItemFlags::ITEM_IS_NEW != 0,
            is_deletion: raw & crate::generator::ItemFlags::ITEM_DELETED != 0,
            // The row is built when the file is requested; its transfer's
            // count arrives with the response (`note_event_row_data_read`).
            bytes_transferred: 0,
            bytes_checksummed: 0,
        })
    }

    /// Records the payload bytes read for entry `flist_idx`'s transfer on its
    /// buffered `--out-format` row.
    ///
    /// upstream: log.c:984-991 - a receiver's `%b` is `total_data_read -
    /// initial_data_read`; its `%c` counts data written, and the receiver
    /// writes none between remember_initial_stats() (receiver.c:1069) and
    /// log_item() (receiver.c:1424), so `bytes_checksummed` stays 0.
    pub(in crate::receiver) fn note_event_row_data_read(&self, flist_idx: usize, data_read: u64) {
        if !self.collect_out_format_events() {
            return;
        }
        if let Some(row) = self
            .event_rows
            .borrow_mut()
            .get_mut(&flist_idx)
            .and_then(|rows| rows.last_mut())
        {
            row.bytes_transferred = data_read;
        }
    }

    /// Drains every buffered `--out-format` event row in generator walk order
    /// (the same order `Self::flush_itemize_rows` uses for strings).
    /// Called once by the client driver after the transfer, which hands each row
    /// to the `ItemizeCallback` so the CLI renders the user's template. Also
    /// drained by the `--read-batch` replay dispatch (`core::client::run::batch`)
    /// after `run_local_replay`, which is why this is crate-public rather than
    /// receiver-private.
    pub fn drain_event_rows(&self) -> Vec<crate::progress::OwnedItemizeRow> {
        let rows = std::mem::take(&mut *self.event_rows.borrow_mut());
        self.in_row_order(rows).into_iter().flatten().collect()
    }

    /// Maps each directory that heads an INC_RECURSE sub-list, by flat index,
    /// to the flat start of that sub-list. Empty without INC_RECURSE, where the
    /// single list has no heads and flat order is walk order.
    ///
    /// upstream: generator.c:3317-3325 - generate_files() runs recv_generator()
    /// for a sub-list's parent directory (`ndx = cur_flist->ndx_start - 1`)
    /// immediately before that sub-list's own entries. The same directory met
    /// inside its parent's list is `is_dir < 0` (generator.c:2017): it is
    /// neither listed (generator.c:2014-2021) nor itemized there, only created
    /// if missing (generator.c:2253-2270).
    pub(in crate::receiver) fn sub_list_heads(&self) -> std::collections::HashMap<usize, usize> {
        use super::file_list::DirSlot;
        if self.ndx_segments.len() < 2 {
            return std::collections::HashMap::new();
        }
        let starts: std::collections::HashMap<&std::path::Path, usize> = self
            .segment_parent_dir_ndx
            .iter()
            .zip(&self.ndx_segments)
            .filter_map(
                |(parent, &(start, _))| match self.dir_flist.resolve((*parent)?)? {
                    DirSlot::Active { name, .. } => Some((name.as_path(), start)),
                    DirSlot::Cleared => None,
                },
            )
            .collect();
        self.dir_entries_indexed()
            .filter_map(|(idx, entry)| {
                starts
                    .get(entry.path().as_path())
                    .map(|&start| (idx, start))
            })
            .collect()
    }

    /// Maps each INC_RECURSE list's gap NDX (`ndx_start - 1`) to the flat index
    /// of the directory it expands. Empty without INC_RECURSE. The first list
    /// rooted at `.` has `.` as its parent, on gap NDX 0 (flist.c:3418-3428).
    ///
    /// upstream: generator.c:3317-3324 sends a list's parent directory row on
    /// `ndx = cur_flist->ndx_start - 1`, and receiver.c:954-961 resolves an NDX
    /// below `ndx_start` to `dir_flist->files[cur_flist->parent_ndx]`.
    pub(in crate::receiver) fn gap_ndx_heads(&self) -> std::collections::HashMap<i32, usize> {
        use super::file_list::DirSlot;
        if self.segment_parent_dir_ndx.iter().all(Option::is_none) {
            return std::collections::HashMap::new();
        }
        let dirs: std::collections::HashMap<&std::path::Path, usize> = self
            .dir_entries_indexed()
            .map(|(idx, entry)| (entry.path().as_path(), idx))
            .collect();
        self.segment_parent_dir_ndx
            .iter()
            .zip(&self.ndx_segments)
            .filter_map(
                |(parent, &(_, ndx_start))| match self.dir_flist.resolve((*parent)?)? {
                    DirSlot::Active { name, .. } => {
                        dirs.get(name.as_path()).map(|&idx| (ndx_start - 1, idx))
                    }
                    DirSlot::Cleared => None,
                },
            )
            .collect()
    }

    /// Reorders `(flat index, item)` pairs, given in flat order, into the order
    /// upstream's generator reaches them: a directory heading a sub-list moves to
    /// just before that sub-list's first entry (see [`Self::sub_list_heads`]).
    /// Without INC_RECURSE the input order is returned unchanged.
    pub(in crate::receiver) fn in_generator_walk_order<T>(
        &self,
        items: impl Iterator<Item = (usize, T)>,
    ) -> impl Iterator<Item = T> {
        let heads = self.sub_list_heads();
        let mut keyed: Vec<((usize, bool), T)> = items
            .map(|(idx, item)| {
                let key = heads.get(&idx).map_or((idx, true), |&start| (start, false));
                (key, item)
            })
            .collect();
        if !heads.is_empty() {
            keyed.sort_by_key(|&(key, _)| key);
        }
        keyed.into_iter().map(|(_, item)| item)
    }

    /// Emits itemize output for a file entry to the client-visible sink.
    ///
    /// A client-mode receiver (a pull, where oc is the generator/receiver on the
    /// client) writes the row to its own stdout. A server-mode receiver (the
    /// remote end of a push) writes NOTHING: upstream `log.c:1149` gates the
    /// `FCLIENT` write on `!am_server`, so the remote receiver's generator never
    /// prints the client-visible row. Instead it writes the iflags over the wire
    /// (`generator.c:671-682 write_shortint(sock_f_out, iflags)`) and the
    /// client's SENDER prints them (`sender.c:884 log_item(FCLIENT)`). Forwarding
    /// a pre-rendered MSG_INFO row from here would double every pushed file
    /// against the client sender's own row.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:1145-1153` - `log_item()` only writes `FCLIENT` when `!am_server`
    /// - `generator.c:671-682` - the generator forwards iflags over the wire
    /// - `sender.c:884` - the sender prints the push itemize row
    pub(in crate::receiver) fn emit_itemize<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) -> std::io::Result<()> {
        if !self.should_emit_itemize() {
            return Ok(());
        }
        // A custom `--out-format` renders through the CLI from collected events
        // (see [`Self::collect_out_format_events`]); the receiver's own default
        // string must not also reach stdout. This immediate path carries no
        // flist index, so device/FIFO/hardlink-follower rows are suppressed
        // rather than collected - they already produced no client-visible row
        // without `-i`, so no default output is lost.
        if self.collect_out_format_events() {
            return Ok(());
        }
        let Some(line) = self.render_itemize_line(iflags, entry, xname) else {
            return Ok(());
        };
        if self.config.connection.client_mode {
            self.emit_info_line(writer, &line)
        } else {
            Ok(())
        }
    }

    /// Emits a hardlink-follower itemize row while carrying its flist index, so a
    /// custom `--out-format` collects the row in flist order alongside regular
    /// files.
    ///
    /// Hardlink followers reach the generator on the immediate (non-pipelined)
    /// path, so [`emit_itemize`](Self::emit_itemize) alone cannot buffer them for
    /// the flist-index-order drain and suppresses them. Threading the index here
    /// lets [`record_itemize`](Self::record_itemize) key the event exactly as it
    /// does for regular files.
    ///
    /// Unlike symlinks and specials (which route through
    /// [`emit_or_record_itemize`](Self::emit_or_record_itemize) so their default
    /// `-i` rows also defer into flist order), a follower's default `-i` row keeps
    /// the immediate path: its leader-selection order is a separate divergence,
    /// so deferring it would change more than ordering.
    ///
    /// `xname` carries the hard-link leader's transfer-relative name so the
    /// default `-i` row renders the `%L` ` => <leader>` suffix
    /// (upstream `hlink.c:244-251` + `log.c:956`).
    ///
    /// Off a custom `--out-format` this defers to the unchanged immediate path.
    pub(in crate::receiver) fn emit_itemize_indexed<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        flist_idx: usize,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) -> std::io::Result<()> {
        self.record_daemon_log(flist_idx, iflags, entry, xname);
        if self.collect_out_format_events() {
            self.record_itemize(flist_idx, iflags, entry, xname);
            return Ok(());
        }
        self.emit_itemize(writer, iflags, entry, xname)
    }

    /// Emits over-the-wire itemize records for every hardlink follower so the
    /// peer's sender renders or logs the `hf...` / `=> leader` row.
    ///
    /// A hardlink follower is never sent for transfer, so it produces no
    /// `NDX + iflags` request in the per-file loop. Upstream instead itemizes
    /// each follower from `finish_hard_link()` -> `maybe_hard_link()`, which
    /// writes `NDX + write_shortint(iflags) + write_vstring(xname)` to
    /// `sock_f_out`; the peer's sender reads those attrs and logs the row
    /// (`sender.c:307` `maybe_log_item`). Without this the peer never learns
    /// of a follower: [`emit_itemize`](Self::emit_itemize) is a no-op off the
    /// client, and the rows `create_hardlinks` renders on a client are local
    /// output only. The
    /// `iflags` mirror `maybe_hard_link()`'s `ITEM_LOCAL_CHANGE |
    /// ITEM_XNAME_FOLLOWS`, plus `ITEM_IS_NEW` for the new-follower case, and the
    /// xname carries the leader's transfer-relative name the peer renders after
    /// `=>`.
    ///
    /// Writes go through `ndx_codec`, which MUST be the same NDX diff-state used
    /// for this phase's file requests so the delta encoding stays in sync with
    /// the peer's read state.
    ///
    /// Only followers whose flat index lies in `range` are itemized, so the
    /// INC_RECURSE walk forwards each follower once, with the sub-list that
    /// holds it, the way upstream's generator itemizes it while walking that
    /// sub-list.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:673-680` - `itemize()` writes `NDX`,
    ///   `write_shortint(iflags)`, then `write_vstring(xname)`.
    /// - `hlink.c:224-251` - `maybe_hard_link()` itemizes each follower with
    ///   `ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS`, passing the leader realname.
    ///
    /// Writes one batch of at most [`FOLLOWER_RECORD_BUDGET`] bytes and
    /// returns the index to resume from, `range.end` once every follower in
    /// `range` is done. The caller reads the echoes of one call before it
    /// makes the next; writing a long list's records in one go leaves both
    /// sides blocked, each on a buffer the other has stopped reading.
    pub(in crate::receiver) fn emit_hardlink_follower_itemize<W>(
        &self,
        writer: &mut W,
        ndx_codec: &mut protocol::codec::NdxCodecEnum,
        leaders: &HardlinkLeaders,
        range: std::ops::Range<usize>,
        dest_dir: &std::path::Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> std::io::Result<usize>
    where
        W: std::io::Write + ?Sized,
    {
        use protocol::codec::NdxCodec;
        // Pre-iflags protocols (< 29) carry no itemize attrs.
        if !self.config.flags.hard_links || !self.protocol.supports_iflags() {
            return Ok(range.end);
        }

        // The dev/ino up-to-date check is Unix-only; on other platforms every
        // follower is forwarded, matching the pre-existing behaviour.
        #[cfg(not(unix))]
        let _ = dest_dir;

        let mut emitted = 0usize;
        let mut written = 0usize;
        let mut resume = range.end;
        for flat_idx in range {
            let Some(entry) = self.file_list.get(flat_idx) else {
                continue;
            };
            if !entry.hlinked()
                || (entry.hlink_first() && !self.hardlink_first_awaits_link(flat_idx, entry))
            {
                continue;
            }
            let Some(gnum) = entry.hardlink_idx() else {
                continue;
            };
            // upstream: hlink.c:260-295 check_prior() - a follower is linked
            // to a finished member only, and a member the generator skipped
            // (FLAG_SKIP_HLINK) is not linked at all.
            let Some(source) = self.hardlink_link_source(gnum, entry, leaders) else {
                continue;
            };
            if source == flat_idx || self.hardlink_skipped.borrow().contains(flat_idx) {
                continue;
            }
            // A leader whose segment has been reclaimed no longer carries its
            // group, and cannot be named.
            let Some(leader) = self
                .file_list
                .get(source)
                .filter(|leader| leader.hardlink_idx() == Some(gnum))
            else {
                continue;
            };
            // upstream: generator.c:2165-2187 - a follower --existing skips is
            // never linked, so it has no record.
            if self.existing_only_skips_follower(entry, dest_dir) {
                continue;
            }
            let leader_name = leader.name_bytes();

            // upstream: hlink.c:224-241 maybe_hard_link - an up-to-date follower
            // (destination already shares the leader's dev/ino) itemizes with
            // ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS and an EMPTY xname. Neither
            // flag is in SIGNIFICANT_ITEM_FLAGS (rsync.h:270-271) and the xname
            // is empty, so the generator.c:671 emit gate is false and NOTHING is
            // written to the wire for it. Only a new follower (statret != 0 or a
            // dev/ino mismatch, the atomic_create path at hlink.c:244-251)
            // carries a non-empty xname and crosses the wire with ITEM_IS_NEW.
            #[cfg(unix)]
            if self.hardlink_follower_up_to_date(
                flat_idx,
                dest_dir,
                sandbox,
                entry.path(),
                leader.path(),
            ) {
                continue;
            }

            let cost = MAX_RECORD_OVERHEAD + leader_name.len();
            if emitted > 0 && written + cost > FOLLOWER_RECORD_BUDGET {
                resume = flat_idx;
                break;
            }
            let ndx = self.flat_to_wire_ndx(flat_idx);
            ndx_codec.write_ndx(writer, ndx)?;
            // upstream: generator.c:676 write_shortint(sock_f_out, iflags)
            let iflags = (crate::generator::ItemFlags::ITEM_LOCAL_CHANGE
                | crate::generator::ItemFlags::ITEM_XNAME_FOLLOWS
                | crate::generator::ItemFlags::ITEM_IS_NEW) as u16;
            writer.write_all(&iflags.to_le_bytes())?;
            // upstream: generator.c:680 write_vstring(sock_f_out, xname, len)
            protocol::write_vstring(writer, &leader_name)?;
            emitted += 1;
            written += cost;
        }

        if emitted > 0 {
            // upstream: generator.c flushes each itemize via rwrite(); flush once
            // so the peer's sender sees the follower rows without waiting on the
            // create_hardlinks pass that follows.
            writer.flush()?;
            // The peer's sender echoes every non-transfer item back
            // (upstream sender.c:300-306). Record the count so the phase-done
            // read drains those echoes before expecting NDX_DONE - the pipeline
            // response loop is request-count driven and never reads them.
            self.hardlink_follower_echoes
                .set(self.hardlink_follower_echoes.get() + emitted);
        }
        Ok(resume)
    }

    /// Maps each hard-link group to the flat index of its leader, the member
    /// a follower's record names after `=>`.
    ///
    /// Only the entries received since the last call are scanned.
    pub(in crate::receiver) fn hardlink_leaders(&self) -> std::cell::Ref<'_, HardlinkLeaders> {
        {
            let mut index = self.hardlink_leader_index.borrow_mut();
            let HardlinkLeaderIndex {
                scanned,
                visits,
                leaders,
            } = &mut *index;
            if self.config.flags.hard_links {
                for idx in *scanned..self.file_list.len() {
                    *visits += 1;
                    let entry = &self.file_list[idx];
                    if entry.hlink_first()
                        && let Some(gnum) = entry.hardlink_idx()
                    {
                        leaders.entry(gnum).or_insert(idx);
                    }
                }
                *scanned = self.file_list.len();
            }
        }
        std::cell::Ref::map(self.hardlink_leader_index.borrow(), |index| &index.leaders)
    }

    /// Flushes any remaining `no_transfer_itemize` rows directly to
    /// `writer` using `ndx_codec` and records their count in
    /// `hardlink_follower_echoes` so `exchange_phase_done` drains the sender's
    /// echoes before reading `NDX_DONE`.
    ///
    /// Used after deferred `--delay-symlinks` creation, which runs after the
    /// candidate feed has already closed.
    pub(in crate::receiver) fn flush_no_transfer_itemize<W>(
        &self,
        writer: &mut W,
        ndx_codec: &mut protocol::codec::NdxCodecEnum,
    ) -> std::io::Result<()>
    where
        W: std::io::Write + ?Sized,
    {
        use protocol::codec::NdxCodec;

        if !self.protocol.supports_iflags() {
            return Ok(());
        }
        let rows = std::mem::take(&mut *self.no_transfer_itemize.borrow_mut());
        if rows.is_empty() {
            return Ok(());
        }
        let count = rows.len();
        // These rows' echoes are drained without an xattr read, so the xattr
        // report (and the request that follows it) stays off them.
        const XATTR: u16 = crate::generator::ItemFlags::ITEM_REPORT_XATTR as u16;
        for (flist_idx, wire_iflags) in rows {
            let ndx = self.flat_to_wire_ndx(flist_idx);
            ndx_codec.write_ndx(writer, ndx)?;
            writer.write_all(&(wire_iflags & !XATTR).to_le_bytes())?;
        }
        writer.flush()?;
        self.hardlink_follower_echoes
            .set(self.hardlink_follower_echoes.get() + count);
        Ok(())
    }

    /// Returns whether the follower's destination already hard-links to its
    /// leader (destination dev/ino match), mirroring upstream
    /// `hlink.c:229-231` maybe_hard_link's `statret == 0 && st_dev/st_ino`
    /// comparison. Such an up-to-date follower is written NOTHING on the wire
    /// (its itemize xname is empty and its flags are not significant), so the
    /// caller skips it. A missing follower or leader on disk reads as "not yet
    /// linked", so the follower is treated as new and forwarded.
    ///
    /// A follower whose name is missing is remembered in
    /// `hardlink_free_names`, so the link pass need not ask again.
    #[cfg(unix)]
    fn hardlink_follower_up_to_date(
        &self,
        follower_idx: usize,
        dest_dir: &std::path::Path,
        sandbox: Option<&fast_io::DirSandbox>,
        follower_rel: &std::path::Path,
        leader_rel: &std::path::Path,
    ) -> bool {
        use std::os::unix::fs::MetadataExt;

        let follower_path = dest_dir.join(follower_rel);
        let leader_path = dest_dir.join(leader_rel);
        // SEC-1.f: route the follower lstat through the sandbox dirfd when the
        // relative path is a single component, matching create_hardlinks.
        let follower_meta = match fast_io::lstat_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            follower_rel,
            &follower_path,
        ) {
            Ok(meta) => meta,
            Err(error) => {
                if error.kind() == std::io::ErrorKind::NotFound {
                    self.hardlink_free_names.borrow_mut().insert(follower_idx);
                }
                return false;
            }
        };
        let Ok(leader_meta) = std::fs::symlink_metadata(&leader_path) else {
            return false;
        };
        follower_meta.dev() == leader_meta.dev() && follower_meta.ino() == leader_meta.ino()
    }

    /// Whether an `ITEM_REPORT_XATTR` row is followed by an xattr request,
    /// which the sender reads and answers with the values in its echo.
    ///
    /// upstream: generator.c:682-683 - `preserve_xattrs && do_xfers`
    pub(in crate::receiver) const fn requests_xattr_values(&self) -> bool {
        let flags = &self.config.flags;
        flags.xattrs && flags.do_xfers()
    }

    /// Records a no-transfer itemize record the receiver must send over the
    /// wire, so the peer's sender prints or logs the row.
    ///
    /// Mirrors the wire half of upstream's `itemize()`: at protocol >= 29 the
    /// generator writes `NDX + write_shortint(iflags)` for a quick-check-matched
    /// file whose attributes still differ, for a directory, a symlink or a
    /// special file, in either role. On a push the client's sender renders the
    /// client-visible row from it; on a pull the server's sender logs it and
    /// echoes it into a `--write-batch` stream, while the client-mode receiver
    /// prints its own row separately.
    ///
    /// The framing bits (`ITEM_BASIS_TYPE_FOLLOWS`, `ITEM_XNAME_FOLLOWS`) are
    /// stripped: a no-change record carries no basis byte and no xname
    /// vstring. `ITEM_REPORT_XATTR` stays: these rows are sent only while
    /// files are transferred (`do_xfers`), where `send_no_transfer_itemize`
    /// writes the xattr request the sender reads after the row
    /// (generator.c:682-687).
    ///
    /// The significance gate mirrors `generator.c:671-672`: emit when any
    /// significant flag survives, under `-vv` (`INFO_GTE(NAME, 2)`), or under
    /// `-ii` (`stdout_format_has_i > 1`, tracked as `itemize_unchanged`).
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:671-682` - `itemize()` wire emission and its gate
    /// - `sender.c:306-308` - the sender logs the row and echoes the attrs
    pub(in crate::receiver) fn record_no_transfer_itemize(&self, flist_idx: usize, iflags: u32) {
        if !self.protocol.supports_iflags() {
            return;
        }
        const FRAMING: u32 = crate::generator::ItemFlags::ITEM_BASIS_TYPE_FOLLOWS
            | crate::generator::ItemFlags::ITEM_XNAME_FOLLOWS;
        // upstream: generator.c:670 `iflags &= 0xffff` - the full low word goes
        // on the wire; the significance mask below is only the emission gate.
        let wire = ((iflags & !FRAMING) & 0xFFFF) as u16;
        if wire & (crate::generator::ItemFlags::SIGNIFICANT_ITEM_FLAGS as u16) == 0
            && !logging::info_gte(logging::InfoFlag::Name, 2)
            && !self.config.flags.info_flags.itemize_unchanged
        {
            return;
        }
        if self.defer_dir_row(flist_idx, u32::from(wire)) {
            return;
        }
        self.no_transfer_itemize
            .borrow_mut()
            .push((flist_idx, wire));
    }

    /// Whether this receiver holds directory wire records back for their own
    /// sub-list, which it does under INC_RECURSE in either role.
    fn defers_dir_rows(&self) -> bool {
        self.compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE))
    }

    /// Holds the row of the directory at `flist_idx` until its sub-list is
    /// walked. Returns `false`, leaving the row to the caller, for anything
    /// that is not a deferred directory.
    ///
    /// upstream: generator.c:2017 / 2253-2270 - a directory is not
    /// itemized inside its parent's list under INC_RECURSE.
    pub(in crate::receiver) fn defer_dir_row(&self, flist_idx: usize, iflags: u32) -> bool {
        if !self.defers_dir_rows() {
            return false;
        }
        let Some(entry) = self.file_list.get(flist_idx).filter(|e| e.is_dir()) else {
            return false;
        };
        let name = super::file_list::strip_leading_slashes(entry.path()).to_path_buf();
        self.deferred_dir_rows
            .borrow_mut()
            .insert(name, (flist_idx, iflags, entry.clone()));
        true
    }

    /// The directory that segment `segment_idx` expands, if it has one.
    fn segment_head_name(&self, segment_idx: usize) -> Option<std::path::PathBuf> {
        use super::file_list::DirSlot;
        let dir_ndx = (*self.segment_parent_dir_ndx.get(segment_idx)?)?;
        match self.dir_flist.resolve(dir_ndx)? {
            DirSlot::Active { name, .. } => {
                Some(super::file_list::strip_leading_slashes(name).to_path_buf())
            }
            DirSlot::Cleared => None,
        }
    }

    /// The directory whose sub-list starts just above `wire_ndx`, for a gap
    /// NDX that no file-list entry owns.
    ///
    /// upstream: receiver.c:954-960 - an index below `cur_flist->ndx_start`
    /// names `dir_flist->files[cur_flist->parent_ndx]`.
    pub(in crate::receiver) fn gap_ndx_dir_name(
        &self,
        wire_ndx: i32,
    ) -> Option<std::path::PathBuf> {
        let segment_idx = self
            .ndx_segments
            .binary_search_by_key(&wire_ndx.checked_add(1)?, |&(_, ndx_start)| ndx_start)
            .ok()?;
        self.segment_head_name(segment_idx)
    }

    /// Whether segment `segment_idx` still has its directory's row to send.
    pub(in crate::receiver) fn segment_has_deferred_head(&self, segment_idx: usize) -> bool {
        self.segment_head_name(segment_idx)
            .is_some_and(|name| self.deferred_dir_rows.borrow().contains_key(&name))
    }

    /// Releases the held row of the directory that segment `segment_idx`
    /// expands, as `(flist index, iflags)`, and records that it goes out ahead
    /// of the segment on the segment's gap NDX.
    ///
    /// upstream: generator.c:3317-3324 - `ndx = cur_flist->ndx_start - 1;
    /// recv_generator(fbuf, fp, ndx, ...)` before the sub-list's own entries.
    pub(in crate::receiver) fn release_segment_head_row(
        &self,
        segment_idx: usize,
    ) -> Option<(usize, u32)> {
        let name = self.segment_head_name(segment_idx)?;
        let (flist_idx, iflags, entry) = self.deferred_dir_rows.borrow_mut().remove(&name)?;
        let (flat_start, ndx_start) = self.ndx_segments[segment_idx];
        self.released_dir_heads
            .borrow_mut()
            .insert(flist_idx, (flat_start, ndx_start - 1, entry));
        Some((flist_idx, iflags))
    }

    /// The entry an itemize row at `flist_idx` describes: the held copy for a
    /// released sub-list head, whose own segment may already be released.
    pub(in crate::receiver) fn itemize_row_entry(&self, flist_idx: usize) -> FileEntry {
        self.released_dir_heads
            .borrow()
            .get(&flist_idx)
            .map_or_else(
                || self.file_list[flist_idx].clone(),
                |(_, _, entry)| entry.clone(),
            )
    }

    /// Wire NDX of an itemize row: the gap NDX for a released sub-list head,
    /// the entry's own NDX otherwise.
    pub(in crate::receiver) fn itemize_wire_ndx(&self, flist_idx: usize) -> i32 {
        self.released_dir_heads
            .borrow()
            .get(&flist_idx)
            .map_or_else(|| self.flat_to_wire_ndx(flist_idx), |&(_, gap, _)| gap)
    }

    /// Position of an itemize row in generator walk order: a released sub-list
    /// head sorts just before its sub-list's first entry, everything else at
    /// its own flist index.
    pub(in crate::receiver) fn itemize_walk_key(&self, flist_idx: usize) -> (usize, bool) {
        self.released_dir_heads
            .borrow()
            .get(&flist_idx)
            .map_or((flist_idx, true), |&(start, _, _)| (start, false))
    }

    /// Puts a receiver's dry-run plan for `segments` into generator walk
    /// order: each directory row is held for its own sub-list and every
    /// sub-list head of `segments` is released ahead of that sub-list.
    pub(in crate::receiver) fn order_plan_for_walk(
        &self,
        plan: Vec<(usize, u32)>,
        segments: std::ops::Range<usize>,
    ) -> Vec<(usize, u32)> {
        if !self.defers_dir_rows() {
            return plan;
        }
        let mut ordered: Vec<_> = plan
            .into_iter()
            .filter(|&(idx, iflags)| !self.defer_dir_row(idx, iflags))
            .collect();
        ordered.extend(segments.filter_map(|k| self.release_segment_head_row(k)));
        ordered.sort_by_key(|&(idx, _)| self.itemize_walk_key(idx));
        ordered
    }

    /// Emits an itemize row immediately, or buffers it for the deferred
    /// flist-index-order flush when [`Self::defer_itemize`] is set.
    ///
    /// Callers on the deferred path (currently only `run_pipelined`) pass the
    /// entry's flist index so the buffered row can be re-ordered against rows
    /// recorded by other passes (directory creation, candidate selection). When
    /// deferral is off every other receive path emits at the call site exactly
    /// as before.
    pub(in crate::receiver) fn emit_or_record_itemize<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        flist_idx: usize,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
    ) -> std::io::Result<()> {
        self.emit_or_record_named_itemize(writer, flist_idx, iflags, entry, None)
    }

    /// [`Self::emit_or_record_itemize`] for a row that names a second file:
    /// `xname` renders the `%L` ` => <name>` suffix of a hard-link row.
    ///
    /// upstream: receiver.c:993 `maybe_log_item(file, iflags, itemizing, xname)`
    pub(in crate::receiver) fn emit_or_record_named_itemize<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        flist_idx: usize,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) -> std::io::Result<()> {
        self.record_daemon_log(flist_idx, iflags, entry, xname);
        if self.defer_itemize || self.collect_out_format_events() {
            self.record_itemize(flist_idx, iflags, entry, xname);
            Ok(())
        } else {
            self.emit_itemize(writer, iflags, entry, xname)
        }
    }

    /// Buffers one itemize row under its flist index for the deferred
    /// flist-index-order flush.
    ///
    /// The visibility gate mirrors [`Self::emit_itemize`] exactly: only a
    /// client-mode receiver (a pull) produces a client-visible row. A server
    /// receiver's row travels as wire iflags and is printed by the client's
    /// sender (upstream `log.c:1149` gates the `FCLIENT` write on `!am_server`),
    /// so recording one here would double it. Preserving this gate keeps the
    /// deferred flush byte-identical to the immediate emit - only the ordering
    /// changes.
    pub(in crate::receiver) fn record_itemize(
        &self,
        flist_idx: usize,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) {
        if !self.config.connection.client_mode {
            return;
        }
        // Custom `--out-format`: buffer the metadata-bearing event instead of the
        // rendered default string (mutually exclusive - the string path is
        // suppressed so the CLI renders the user's template from these events).
        if self.collect_out_format_events() {
            if let Some(row) = self.build_event_row(iflags, entry, xname) {
                let mut rows = self.event_rows.borrow_mut();
                let key = self.itemize_row_key(flist_idx, rows.len());
                rows.entry(key).or_default().push(row);
            }
            return;
        }
        if !self.should_emit_itemize() {
            return;
        }
        if let Some(line) = self.render_itemize_line(iflags, entry, xname) {
            let mut rows = self.itemize_rows.borrow_mut();
            let key = self.itemize_row_key(flist_idx, rows.len());
            rows.entry(key).or_default().push(line);
        }
    }

    /// Key of a buffered row: its flist index, or, in a replay that writes
    /// nothing, its position in the recorded stream.
    ///
    /// upstream: receiver.c:993 and :1072 log each row as it is read.
    fn itemize_row_key(&self, flist_idx: usize, buffered: usize) -> usize {
        if self.itemizes_in_stream_order() {
            buffered
        } else {
            flist_idx
        }
    }

    /// Buffered rows in the order they are printed: that of their keys when
    /// those are positions in the recorded stream, else generator walk order.
    fn in_row_order<T>(&self, rows: std::collections::BTreeMap<usize, T>) -> Vec<T> {
        if self.itemizes_in_stream_order() {
            rows.into_values().collect()
        } else {
            self.in_generator_walk_order(rows.into_iter()).collect()
        }
    }

    /// Whether the rows being logged are the recorded ones of a replay that
    /// writes nothing.
    fn itemizes_in_stream_order(&self) -> bool {
        self.replay_stage.past_file_list()
    }

    /// Arms per-file daemon-log collection for a server receiver whose module has
    /// `transfer logging = yes`, recording whether the `log format` carries `%i`.
    ///
    /// Mirrors upstream `receiver.c:870` (`itemizing = logfile_format_has_i`),
    /// which makes the whole per-entry itemize path run on the daemon regardless
    /// of the client's `-i`, feeding `maybe_log_item()`/`log_item(FLOG)`.
    pub(crate) fn enable_daemon_log(&mut self, format_has_i: bool) {
        self.daemon_log_active = true;
        self.daemon_logfile_format_has_i = format_has_i;
    }

    /// Routes this server receiver's diagnostics and `del.` rows to the
    /// daemon's module log as well as to the client.
    ///
    /// upstream: log.c:588 - `rwrite()` logs on `am_daemon` whether or not the
    /// module has `transfer logging`.
    pub(crate) fn set_daemon_log_sink(&mut self, log: crate::progress::SharedDaemonLog) {
        self.daemon_log_sink = Some(log);
    }

    /// Collects one per-file daemon-log row when daemon transfer logging is armed.
    ///
    /// Independent of the client-visible itemize gate: this is the daemon's own
    /// FLOG write. Transferred items are always logged (upstream
    /// `receiver.c:1424` `log_item()` is unconditional given `logfile_format`);
    /// non-transfer items follow `maybe_log_item()`'s `am_server` gate
    /// (`log.c:1155-1165`): with `itemizing == logfile_format_has_i`, an item is
    /// logged only when the format carries `%i` and the item is significant (or
    /// carries a non-empty alternate-basis name).
    ///
    /// The `%i` string is rendered with `is_sender = false` so the direction
    /// glyph is `>` (op `recv`, upstream `log.c:1022-1028` / `log.c:1147`).
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:870` - `itemizing = am_server ? logfile_format_has_i : ...`
    /// - `receiver.c:993` - `maybe_log_item(file, iflags, itemizing, xname)`
    /// - `receiver.c:1424` - `log_item(log_code, file, iflags, NULL)` per transfer
    /// - `log.c:1155-1165` - `maybe_log_item()`'s `am_server` FLOG gate
    pub(in crate::receiver) fn record_daemon_log(
        &self,
        flist_idx: usize,
        iflags: &crate::generator::ItemFlags,
        entry: &protocol::flist::FileEntry,
        xname: Option<&[u8]>,
    ) {
        if !self.daemon_log_active {
            return;
        }
        let is_transfer = iflags.raw() & crate::generator::ItemFlags::ITEM_TRANSFER != 0;
        if !is_transfer {
            // upstream: log.c:1155-1165 maybe_log_item - am_server logs a
            // non-transfer item only when `see_item` holds (itemizing, i.e.
            // logfile_format_has_i, AND the item is significant or names an
            // alternate basis) and `significant_flags || logfile_format_has_i`.
            let significant = iflags.has_significant_flags();
            let xname_nonempty = xname.is_some_and(|b| !b.is_empty());
            if !self.daemon_logfile_format_has_i || !(significant || xname_nonempty) {
                return;
            }
        }
        let Some(effective) = self.itemize_effective_flags(iflags, entry) else {
            return;
        };
        let ctx = self.itemize_context();
        let itemize = crate::generator::itemize::format_iflags(&effective, entry, false, &ctx);
        // upstream: log.c `case 'G'` renders "DEFAULT" under `!gid_ndx` or
        // `FLAG_SKIP_GROUP`, which uidlist.c:317 sets on a receiver that cannot
        // set the group.
        let gid = entry.gid().filter(|gid| {
            let am_root = self.config.super_mode.unwrap_or_else(::metadata::am_root);
            ::metadata::group_is_settable(*gid, am_root)
        });
        let symlink_target = self
            .stored_symlink_target(entry)
            .map(std::borrow::Cow::into_owned);
        let checksum =
            crate::progress::LogChecksumFormat::new(self.get_checksum_algorithm(), self.protocol)
                .render(
                    entry,
                    self.config.flags.checksum,
                    is_transfer,
                    &self.sender_file_sum.get(),
                );
        // upstream: log.c `case 'b'`/`case 'c'` - a receiver's `%b` is the data
        // read for a transfer; its `%c` counts data written, and the receiver
        // writes none between remember_initial_stats() (receiver.c:1069) and
        // log_item().
        let data_read = if is_transfer {
            self.daemon_log_data_read.get()
        } else {
            0
        };
        let row = crate::progress::DaemonLogRow::new(
            entry,
            itemize,
            gid,
            symlink_target,
            xname,
            checksum,
        )
        .with_byte_counts(data_read, 0);
        self.daemon_log_rows
            .borrow_mut()
            .entry(flist_idx)
            .or_default()
            .push(row);
    }

    /// Whether a delete pass must read each victim's full `st_mode`: only the
    /// daemon log renders it (`%B`), and it writes no `del.` rows under
    /// `--dry-run` (log.c:1207).
    pub(in crate::receiver) const fn captures_victim_modes(&self) -> bool {
        self.daemon_log_active && !self.config.flags.dry_run
    }

    /// Writes the daemon-log `del.` rows for the entries one delete pass
    /// removed, in the order it removed them.
    ///
    /// upstream: log.c:1207-1211 `log_delete()` - the FLOG write is skipped under
    /// `dry_run` and otherwise always made once `logfile_format` is set; the
    /// daemon picks the line's format when it renders the row. Upstream's
    /// generator writes each row as `delete_item()` removes the entry.
    pub(in crate::receiver) fn record_daemon_log_deletions<'a>(
        &self,
        deleted: impl IntoIterator<Item = &'a super::directory::deletion::DeletedEntry>,
    ) {
        if self.captures_victim_modes() {
            for row in self.daemon_log_deletion_rows(deleted) {
                self.write_daemon_log_row(row);
            }
        }
    }

    /// Builds one `del.` row per removed entry.
    fn daemon_log_deletion_rows<'a>(
        &self,
        deleted: impl IntoIterator<Item = &'a super::directory::deletion::DeletedEntry>,
    ) -> Vec<crate::progress::DaemonLogRow> {
        // upstream: log.c `case 'G'` - the zeroed entry carries gid 0, shown
        // only when `gid_ndx` is set (`-g`).
        let gid = self.config.flags.group.then_some(0);
        let checksum =
            crate::progress::LogChecksumFormat::new(self.get_checksum_algorithm(), self.protocol)
                .blank();
        deleted
            .into_iter()
            .map(|entry| {
                crate::progress::DaemonLogRow::deletion(
                    entry.rel().to_path_buf(),
                    entry.mode(),
                    gid,
                    checksum.clone(),
                )
            })
            .collect()
    }

    /// Writes the collected per-file daemon-log rows in ascending flist-index
    /// order.
    ///
    /// Called once every entry has been processed and before the late delete
    /// pass and the goodbye, so the module log reads early `del.` rows, the
    /// lines raised during the walk, the per-file rows, then late `del.` rows,
    /// and is complete before the client can see the transfer end.
    ///
    /// upstream: receiver.c:993 `maybe_log_item()` / receiver.c:1424
    /// `log_item()` - the receiver logs each entry as it reads its index, in
    /// file-list order, before `main.c:1203` reports `recv_files()` done.
    pub(in crate::receiver) fn flush_daemon_log_rows(&self) {
        let rows = std::mem::take(&mut *self.daemon_log_rows.borrow_mut());
        for row in rows.into_values().flatten() {
            self.write_daemon_log_row(row);
        }
    }

    /// Places `row` under the logged destination directory and writes it.
    ///
    /// upstream: log.c `case 'f'` joins the receiver's `curr_dir` below the
    /// module root; `log_item()` renders `f_name(file)`, so a renamed lone
    /// entry is logged under its file-list name.
    fn write_daemon_log_row(&self, mut row: crate::progress::DaemonLogRow) {
        let Some(log) = &self.daemon_log_sink else {
            return;
        };
        row.dir.clone_from(&self.daemon_log_dir);
        if let Some(name) = self
            .single_file_renamed_from
            .as_ref()
            .filter(|_| !row.deleted)
        {
            row.name.clone_from(name);
        }
        log.write_row(&row);
    }

    /// Drains every buffered itemize row in generator walk order, routing each
    /// through the client sink.
    ///
    /// Mirrors upstream's walk in `generate_files` (`generator.c:3317-3357`),
    /// where each entry is itemized as it is reached so a directory row
    /// immediately precedes its children: ascending flist index, except that
    /// under INC_RECURSE a directory is reached at the head of its own sub-list
    /// ([`Self::in_generator_walk_order`]). Because only
    /// client-mode rows are ever recorded (see [`Self::record_itemize`]),
    /// [`Self::emit_info_line`] writes them to the client's stdout. Called once
    /// by the driver just before finalization.
    pub(in crate::receiver) fn flush_itemize_rows<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let rows = std::mem::take(&mut *self.itemize_rows.borrow_mut());
        for lines in self.in_row_order(rows) {
            for line in lines {
                self.emit_info_line(writer, &line)?;
            }
        }
        Ok(())
    }

    /// Writes one `-v` name line through the client's diagnostic sink, which
    /// honours `--msgs2stderr` (upstream FINFO routes to stderr when set).
    ///
    /// Client-mode only: this is the local-pull equivalent of upstream
    /// `log_item(FCLIENT, ...)`. A server receiver's names travel as wire
    /// itemize and are printed by the peer's sender, so this is never called
    /// off the client.
    fn emit_name_line(&self, line: &str) -> std::io::Result<()> {
        // Under a custom `--out-format`, upstream logs exactly one templated line
        // per entry via `log_item`; the plain `-v` name would double it. The
        // per-entry line is produced from collected events instead (see
        // [`Self::collect_out_format_events`]).
        if self.collect_out_format_events() {
            return Ok(());
        }
        logging::emit_line(logging::LogCode::Info, line.as_bytes());
        Ok(())
    }

    /// Buffers a pre-transfer `-v` name (a directory reached in phase 1) under
    /// its flist index, to be released in order just before its first child is
    /// reached in the phase-2 transfer loop.
    pub(in crate::receiver) fn buffer_deferred_name(&self, flist_idx: usize, line: String) {
        self.name_rows
            .borrow_mut()
            .entry(flist_idx)
            .or_default()
            .push(line);
    }

    /// Returns the client's `-v` name line for a file about to be received,
    /// first releasing the buffered directory names that precede it.
    ///
    /// The line rides on the file's begin message and the disk thread prints
    /// it once the output opens (upstream `receiver.c:1398-1410`: a failed
    /// open names no file). `--progress` prints the name with its bar, `-i`
    /// prints it in the itemize row, a custom `--out-format` prints its own
    /// templated line, and the phase-2 redo re-sends files already named.
    pub(in crate::receiver) fn client_name_line(
        &self,
        flist_idx: usize,
        entry: &protocol::flist::FileEntry,
        is_redo_pass: bool,
    ) -> Option<String> {
        if !(self.config.flags.verbose && self.config.connection.client_mode) {
            return None;
        }
        let named = if self.interleave_names {
            if is_redo_pass {
                return None;
            }
            let _ = self.flush_names_through(flist_idx);
            !self.progress_active && !self.collect_out_format_events()
        } else {
            !self.should_emit_itemize()
        };
        named.then(|| self.listed_path(entry).display().to_string())
    }

    /// Drains buffered `-v` name lines with a flist index `<= upto`, in
    /// ascending index order, writing each to the client stream. Also used on
    /// the `--progress` path to release directory names in order without
    /// emitting the file name (the progress renderer prints that).
    pub(in crate::receiver) fn flush_names_through(&self, upto: usize) -> std::io::Result<()> {
        let ready = take_names_through(&mut self.name_rows.borrow_mut(), upto);
        for line in ready {
            self.emit_name_line(&line)?;
        }
        Ok(())
    }

    /// Flushes any remaining buffered `-v` names (trailing directories with no
    /// following transferred child) in ascending flist-index order. Called once
    /// by the driver after the transfer loop, before finalization.
    pub(in crate::receiver) fn flush_names_all(&self) -> std::io::Result<()> {
        let all = take_names_through(&mut self.name_rows.borrow_mut(), usize::MAX);
        for line in all {
            self.emit_name_line(&line)?;
        }
        Ok(())
    }
}

/// Decodes a hard-link leader xname (transfer-relative name bytes) into a
/// `PathBuf`, preserving raw bytes verbatim on Unix and falling back to a lossy
/// UTF-8 decode elsewhere. Mirrors the receiver's other byte-to-path decoding
/// (`dest_root.rs`, `basis.rs`) so a non-UTF-8 leader name survives to the `%L`
/// renderer under `--8-bit-output`.
fn bytes_to_path_buf(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Removes every buffered name line whose flist index is `<= upto` and returns
/// them flattened in ascending index order (and, within an index, in insertion
/// order). Entries with an index above `upto` stay buffered for a later flush.
///
/// This is the watermark that interleaves `-v` directory names with their
/// children: the transfer loop calls it with each transferred file's index, so
/// the directories that precede that file drain out immediately before it.
fn take_names_through(
    rows: &mut std::collections::BTreeMap<usize, Vec<String>>,
    upto: usize,
) -> Vec<String> {
    let rest = upto
        .checked_add(1)
        .map_or_else(Default::default, |above| rows.split_off(&above));
    std::mem::replace(rows, rest)
        .into_values()
        .flatten()
        .collect()
}

#[cfg(test)]
mod name_reorder_tests {
    use super::take_names_through;
    use std::collections::BTreeMap;

    fn buf(pairs: &[(usize, &str)]) -> BTreeMap<usize, Vec<String>> {
        let mut m: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (idx, line) in pairs {
            m.entry(*idx).or_default().push((*line).to_string());
        }
        m
    }

    #[test]
    fn drains_prefix_in_flist_order_and_retains_the_rest() {
        // Dirs buffered up front at their flist indices; files reached in order.
        let mut rows = buf(&[(0, "a/"), (2, "a/b/"), (5, "c/")]);

        // Reaching file at index 1 releases only dir 0 (a/), before the file.
        assert_eq!(take_names_through(&mut rows, 1), vec!["a/".to_string()]);
        // File at index 3 releases dir 2 (a/b/) - which precedes it - not dir 5.
        assert_eq!(take_names_through(&mut rows, 3), vec!["a/b/".to_string()]);
        // The trailing dir at index 5 flushes only at end (usize::MAX).
        assert!(take_names_through(&mut rows, 4).is_empty());
        assert_eq!(
            take_names_through(&mut rows, usize::MAX),
            vec!["c/".to_string()]
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn same_index_preserves_insertion_order() {
        let mut rows = buf(&[(2, "first"), (2, "second"), (1, "dir/")]);
        // Ascending index, then insertion order within an index.
        assert_eq!(
            take_names_through(&mut rows, 2),
            vec![
                "dir/".to_string(),
                "first".to_string(),
                "second".to_string()
            ],
        );
    }
}
