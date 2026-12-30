//! Progress tracking for client transfers.
//!
//! This module provides the infrastructure for reporting incremental progress
//! updates during file transfers, mirroring the behavior of upstream rsync's
//! `--info=progress2` flag. The [`ClientProgressObserver`] trait allows custom
//! progress handlers to be notified as files are copied, enabling progress bars
//! and status displays in user interfaces.
//!
//! # Upstream Reference
//!
//! - `progress.c` - Progress display logic
//!
//! # Examples
//!
//! ```ignore
//! use core::client::{ClientConfig, ClientProgressUpdate, run_client_with_observer};
//!
//! let mut total_transferred = 0u64;
//! let mut observer = |update: &ClientProgressUpdate| {
//!     total_transferred = update.overall_transferred();
//!     println!("Progress: {}/{} files", update.index(), update.total());
//! };
//!
//! let config = ClientConfig::builder()
//!     .transfer_args(["source", "dest"])
//!     .build();
//!
//! run_client_with_observer(config, Some(&mut observer))?;
//! ```

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::local_copy::{
    LocalCopyErrorKind, LocalCopyExecution, LocalCopyOptions, LocalCopyPlan, LocalCopyProgress,
    LocalCopyRecord, LocalCopyRecordHandler,
};

use super::ClientError;
use super::error::map_local_copy_error;
use super::summary::{ClientEvent, ClientEventKind, ClientSummary, listing_order};

/// Progress update emitted while executing a client transfer.
#[derive(Clone, Debug)]
pub struct ClientProgressUpdate {
    event: ClientEvent,
    total: usize,
    remaining: usize,
    index: usize,
    total_bytes: Option<u64>,
    final_update: bool,
    overall_transferred: u64,
    overall_total_bytes: Option<u64>,
    overall_elapsed: Duration,
    flist_eof: bool,
    transfer_complete: bool,
}

impl ClientProgressUpdate {
    /// Returns the event associated with this progress update.
    #[must_use]
    pub const fn event(&self) -> &ClientEvent {
        &self.event
    }

    /// Returns the number of remaining progress events after this update.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.remaining
    }

    /// Returns the total number of progress events in the transfer.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.total
    }

    /// Returns the 1-based index of the completed progress event.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Returns the total number of bytes expected for this transfer step, when known.
    pub const fn total_bytes(&self) -> Option<u64> {
        self.total_bytes
    }

    /// Reports whether this update corresponds to the completion of an action.
    #[must_use]
    pub const fn is_final(&self) -> bool {
        self.final_update
    }

    /// Returns the aggregate number of bytes transferred across the entire transfer.
    #[must_use]
    pub const fn overall_transferred(&self) -> u64 {
        self.overall_transferred
    }

    /// Returns the total number of bytes expected for the entire transfer, when known.
    pub const fn overall_total_bytes(&self) -> Option<u64> {
        self.overall_total_bytes
    }

    /// Returns the elapsed time since the transfer began.
    #[must_use]
    pub const fn overall_elapsed(&self) -> Duration {
        self.overall_elapsed
    }

    /// Reports whether the file list is complete (no more INC_RECURSE
    /// sub-lists pending).
    ///
    /// Mirrors upstream's `flist_eof` flag, which controls whether the
    /// per-file progress line ends with `to-chk=...` (complete) or
    /// `ir-chk=...` (incremental-recursive still in flight).
    ///
    /// upstream: progress.c:87-90 rprint_progress
    #[must_use]
    pub const fn flist_eof(&self) -> bool {
        self.flist_eof
    }

    /// Reports whether this update is the synthetic progress2 end-of-transfer
    /// summary rather than a per-file tick.
    ///
    /// Mirrors upstream's `end_progress(0)` call at `NDX_DONE`
    /// (receiver.c:917-922), which prints one final
    /// `(xfr#N, to-chk=0/total)` line under `--info=progress2` even when the
    /// transfer moved no file data (a lone special/symlink, or a no-change
    /// run). It fires only in overall/progress2 rendering; per-file progress
    /// mode has no such terminal line and ignores it.
    #[must_use]
    pub const fn is_transfer_complete(&self) -> bool {
        self.transfer_complete
    }
}

/// Observer invoked for each progress update generated during client execution.
pub trait ClientProgressObserver {
    /// Handles a new progress update.
    fn on_progress(&mut self, update: &ClientProgressUpdate);

    /// Announces a local copy once, before its first entry is processed.
    ///
    /// `created_destination_root` carries the destination root when the copy
    /// creates it. upstream prints its session header at these points, ahead of
    /// every per-entry line: the sender's file-list banner at the top of
    /// `send_file_list()` (flist.c:2848-2852) and the receiver's
    /// `created directory %s` in `get_local_name()` (main.c:882-883).
    fn on_start(&mut self, created_destination_root: Option<&Path>) {
        let _ = created_destination_root;
    }

    /// Called with the total file-list entry count before `on_start`, so a
    /// live progress renderer can emit `N files to consider` at `FLIST >= 2`.
    fn on_flist_count(&mut self, _total: usize) {}

    /// Handles a local-copy entry that opens no per-file progress block, at
    /// the moment the copy processes it.
    ///
    /// Directories, symlinks, devices, up-to-date matches and deletions reach
    /// the observer only through this hook; a regular-file transfer is
    /// announced through [`on_progress`](Self::on_progress) instead. upstream
    /// itemizes these entries as the generator walks them
    /// (generator.c:recv_generator() -> itemize() -> log_item()).
    fn on_entry(&mut self, event: &ClientEvent) {
        let _ = event;
    }
}

impl ClientProgressUpdate {
    /// Creates a progress update from a server-side transfer event.
    ///
    /// Used by the SSH/daemon transfer adapter to convert per-file progress
    /// events from the transfer crate into client progress updates.
    ///
    /// `files_done` is the `xfr#` counter; `files_remaining` and `total_files`
    /// are the `to-chk=M/N` pair, counted by file-list position like upstream
    /// (progress.c:87-90), so they are passed through rather than derived from
    /// `files_done`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_transfer_event(
        event: ClientEvent,
        files_done: usize,
        files_remaining: usize,
        total_files: usize,
        total_bytes: Option<u64>,
        overall_transferred: u64,
        overall_elapsed: Duration,
        flist_eof: bool,
    ) -> Self {
        Self {
            event,
            total: total_files,
            remaining: files_remaining,
            index: files_done,
            total_bytes,
            final_update: true,
            overall_transferred,
            overall_total_bytes: None,
            overall_elapsed,
            flist_eof,
            transfer_complete: false,
        }
    }
}

impl ClientProgressUpdate {
    /// Creates a mid-transfer (non-final) progress update for testing.
    ///
    /// Identical to [`from_transfer_event`](Self::from_transfer_event) except
    /// `is_final()` returns `false`, simulating an in-flight progress tick
    /// before the file transfer completes.
    #[doc(hidden)]
    pub fn from_transfer_event_mid(
        event: ClientEvent,
        files_done: usize,
        total_files: usize,
        total_bytes: Option<u64>,
        overall_transferred: u64,
        overall_total_bytes: Option<u64>,
        overall_elapsed: Duration,
        flist_eof: bool,
    ) -> Self {
        Self {
            event,
            total: total_files,
            remaining: total_files.saturating_sub(files_done),
            index: files_done,
            total_bytes,
            final_update: false,
            overall_transferred,
            overall_total_bytes,
            overall_elapsed,
            flist_eof,
            transfer_complete: false,
        }
    }
}

impl<F> ClientProgressObserver for F
where
    F: FnMut(&ClientProgressUpdate),
{
    fn on_progress(&mut self, update: &ClientProgressUpdate) {
        self(update);
    }
}

pub(crate) struct ClientProgressForwarder<'a> {
    observer: &'a mut dyn ClientProgressObserver,
    // Total file-list entries (the `to-chk=<remaining>/<total>` denominator),
    // including up-to-date ones the generator checks but never transfers.
    total: usize,
    // Number of entries that will actually be transferred. The `to-chk`
    // remaining counts down from this, so the last transferred entry reaches 0
    // even when up-to-date entries (e.g. an unchanged parent dir the local
    // executor visits last) trail it in processing order.
    transferred_total: usize,
    // Running count of entries transferred. Drives `xfr#`; only advances for
    // real regular-file transfers, never for directories, symlinks, devices,
    // FIFOs, hard links or up-to-date matches.
    transferred: usize,
    // Running count of file-list entries walked so far, in emission (flist)
    // order. Mirrors upstream's `current_file_index` (progress.c:191): the
    // `to-chk` numerator is `total - checked`, so it counts down over *every*
    // entry the generator checks - directories and symlinks included - not just
    // the transfers. upstream: progress.c:87-89.
    //
    // The walk order is upstream's file-list order only without INC_RECURSE
    // (`--no-inc-recursive`). A local upstream copy recurses incrementally:
    // each directory's children form one sub-list, numbered when the sender
    // reaches that directory (flist.c:send_extra_file_list()), so its index
    // runs ahead of the walk and `to-chk` differs mid-run. A local copy builds
    // no file list to number that way, so it counts in walk order.
    checked: usize,
    overall_total_bytes: Option<u64>,
    overall_transferred: u64,
    overall_start: Instant,
    in_flight: HashMap<PathBuf, u64>,
    destination_root: Arc<Path>,
    destination_root_created: bool,
    // A dry run checks every entry but moves no data, so no entry opens a
    // progress block. upstream: sender.c:698-702 - under `!do_xfers` the
    // sender logs the item, counts it, and skips the transfer.
    dry_run: bool,
    // The preview's record of each file that will transfer, so a file whose
    // first sign of life is an in-flight tick is announced with its full
    // record before its progress block opens.
    pending_transfers: HashMap<PathBuf, ClientEvent>,
    // The in-flight file already announced from `pending_transfers`.
    announced: Option<PathBuf>,
    // The preview's generator notices, handed out in upstream's print order.
    notices: PreviewNotices,
}

impl<'a> ClientProgressForwarder<'a> {
    pub(crate) fn new(
        observer: &'a mut dyn ClientProgressObserver,
        plan: &LocalCopyPlan,
        mode: LocalCopyExecution,
        mut options: LocalCopyOptions,
        inc_recurse: bool,
    ) -> Result<Self, ClientError> {
        if !options.events_enabled() {
            options = options.collect_events(true);
        }

        // upstream makes no preview pass, so its notices (e.g. `skipping
        // directory`) must not repeat the real run's.
        let preview = logging::discard_events_from(|| {
            plan.execute_with_report(LocalCopyExecution::DryRun, options)
        });
        // A preview that processed every entry but owes an exit code (e.g. a
        // missing source operand) still sizes the copy: upstream reports the
        // operand and transfers the rest (flist.c:3032-3039), so the real run
        // has to happen and is the one that returns the exit code.
        let preview_report = match preview {
            Ok(report) => report,
            Err(mut error) => match error.take_completed_report() {
                Some(report) if !matches!(error.kind(), LocalCopyErrorKind::Interrupted) => report,
                // A signal during the preview: no copy has started, and none
                // may start now, so the run has no rows.
                Some(_) => {
                    let mut summary = ClientSummary::default();
                    summary.set_interrupted();
                    return Err(map_local_copy_error(error).with_completed_summary(summary));
                }
                None => return Err(map_local_copy_error(error)),
            },
        };

        let (summary, records, destination_root) = preview_report.into_parts();
        let destination_root: Arc<Path> = Arc::from(destination_root);
        let events: Vec<_> = records
            .into_iter()
            .map(|record| ClientEvent::from_record_owned(record, Arc::clone(&destination_root)))
            .collect();
        // Denominator counts every checked flist entry (upstream num_files:
        // directories and symlinks included); the numerator counts down over
        // all of them via `checked`. `transferred_total` counts only the
        // regular-file transfers that will print a block and advance `xfr#`.
        let total = events
            .iter()
            .filter(|event| event.kind().is_progress())
            .count();
        let transferred_total = events
            .iter()
            .filter(|event| event.kind().is_progress() && event.opens_progress_block())
            .count();
        let total_bytes = summary.total_source_bytes();
        let dry_run = matches!(mode, LocalCopyExecution::DryRun);
        let order = listing_order(&events, inc_recurse);
        let mut slots: Vec<Option<ClientEvent>> = events.into_iter().map(Some).collect();
        let mut notices = PreviewNotices::with_capacity(order.len());
        let mut pending_transfers =
            HashMap::with_capacity(if dry_run { 0 } else { transferred_total });
        for event in order.into_iter().filter_map(|index| slots[index].take()) {
            if event.is_generator_notice() {
                notices.push(event);
                continue;
            }
            if !event.is_deferred_hardlink() {
                notices.precede(event.relative_path());
            }
            if !dry_run && event.kind().is_progress() && event.opens_progress_block() {
                pending_transfers.insert(event.relative_path().to_path_buf(), event);
            }
        }

        Ok(Self {
            observer,
            total,
            transferred_total,
            transferred: 0,
            checked: 0,
            overall_total_bytes: (total_bytes > 0).then_some(total_bytes),
            overall_transferred: 0,
            overall_start: Instant::now(),
            in_flight: HashMap::new(),
            destination_root,
            destination_root_created: summary.destination_root_created(),
            dry_run,
            pending_transfers,
            announced: None,
            notices,
        })
    }

    /// Tells the observer the copy is starting, before any entry is processed.
    pub(crate) fn start(&mut self) {
        self.observer.on_flist_count(self.total);
        let created = self
            .destination_root_created
            .then_some(&*self.destination_root);
        self.observer.on_start(created);
    }

    pub(crate) fn as_handler_mut(&mut self) -> &mut dyn LocalCopyRecordHandler {
        self
    }

    /// Emits the progress2 end-of-transfer summary line when no regular-file
    /// transfer produced one.
    ///
    /// upstream: receiver.c:917-922 - at `NDX_DONE` the receiver calls
    /// `end_progress(0)` under `--info=progress2`, printing one
    /// `<bytes> <pct>% <rate> <time> (xfr#<n>, to-chk=0/<total>)` line even
    /// when the transfer moved no file data (a lone special/symlink, or a
    /// no-change run). The per-file transfer path already prints this line
    /// whenever at least one regular file transfers, so synthesize it only
    /// when none did (`transferred == 0`). The observer marks the update
    /// `transfer_complete`; per-file progress rendering ignores it because
    /// upstream has no terminal summary outside progress2. A dry run always
    /// takes this path: it counts its transfers but prints no block for them.
    pub(crate) fn finalize(&mut self) {
        self.notices.release_all(&mut *self.observer);
        if self.total == 0 || (self.transferred > 0 && !self.dry_run) {
            return;
        }

        // upstream: progress.c:133 - the final line's percent is
        // `total_transferred_size / total_size`, so an empty flist (size 0,
        // e.g. a lone fifo) renders 100% while a no-change run over sized
        // files renders 0%. Pass `Some(flist_total)` (never `None`) so the
        // renderer computes the ratio instead of `??%`.
        let flist_total = self.overall_total_bytes.unwrap_or(0);
        let elapsed = self.overall_start.elapsed();
        let update = ClientProgressUpdate {
            event: ClientEvent::from_progress(
                Path::new(""),
                self.overall_transferred,
                Some(flist_total),
                elapsed,
                Arc::clone(&self.destination_root),
            ),
            total: self.total,
            remaining: 0,
            index: self.transferred,
            total_bytes: Some(flist_total),
            final_update: true,
            overall_transferred: self.overall_transferred,
            overall_total_bytes: Some(flist_total),
            overall_elapsed: elapsed,
            flist_eof: true,
            transfer_complete: true,
        };
        self.observer.on_progress(&update);
    }
}

impl LocalCopyRecordHandler for ClientProgressForwarder<'_> {
    fn handle(&mut self, record: LocalCopyRecord) {
        let event = ClientEvent::from_record_owned(record, Arc::clone(&self.destination_root));
        let opens_block = !self.dry_run && event.opens_progress_block();
        let announced = self.announced.take();
        if opens_block {
            self.pending_transfers.remove(event.relative_path());
        }
        if event.is_generator_notice() {
            // A notice the preview already ordered is handed out from there.
            if !self.notices.taken_from_preview(event.relative_path()) {
                self.observer.on_entry(&event);
            }
        } else if !opens_block || announced.as_deref() != Some(event.relative_path()) {
            self.notices
                .release_before(event.relative_path(), &mut *self.observer);
            self.observer.on_entry(&event);
        }
        if !event.kind().is_progress() {
            return;
        }

        // upstream: progress.c:191 set_current_file_index - every checked flist
        // entry advances the file index, so `to-chk` counts down over
        // directories and symlinks too, even though they print nothing.
        self.checked = self.checked.saturating_add(1);

        // upstream: receiver.c:992-1050 - only ITEM_TRANSFER (regular file data)
        // entries print a per-file block and bump `xfr#`. Directories, symlinks,
        // devices, FIFOs and hard links are walked (counted above) but return
        // here. An up-to-date match is likewise silent under `--progress`/`-P`
        // (it surfaces only with `-vv`/`-i`), so a no-change run emits nothing.
        if !event.opens_progress_block() {
            return;
        }

        self.transferred = self.transferred.saturating_add(1);
        if self.dry_run {
            self.overall_transferred = self
                .overall_transferred
                .saturating_add(event.bytes_transferred());
            return;
        }
        let index = self.transferred;
        let remaining = self.total.saturating_sub(self.checked);

        let total_bytes = if matches!(event.kind(), ClientEventKind::DataCopied) {
            event.total_bytes()
        } else {
            None
        };

        let path = event.relative_path().to_path_buf();
        let previous = self.in_flight.remove(&path).unwrap_or_default();
        let additional = event.bytes_transferred().saturating_sub(previous);
        if additional > 0 {
            self.overall_transferred = self.overall_transferred.saturating_add(additional);
        }

        let update = ClientProgressUpdate {
            event,
            total: self.total,
            remaining,
            index,
            total_bytes,
            final_update: true,
            overall_transferred: self.overall_transferred,
            overall_total_bytes: self.overall_total_bytes,
            overall_elapsed: self.overall_start.elapsed(),
            // Local copies enumerate the file list eagerly before transferring,
            // so the list is always complete when progress is emitted.
            flist_eof: true,
            transfer_complete: false,
        };

        self.observer.on_progress(&update);
    }

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        if self.total == 0 || self.dry_run {
            return;
        }

        if self.announced.as_deref() != Some(progress.relative_path())
            && let Some(entry) = self.pending_transfers.remove(progress.relative_path())
        {
            self.notices
                .release_before(entry.relative_path(), &mut *self.observer);
            self.observer.on_entry(&entry);
            self.announced = Some(entry.relative_path().to_path_buf());
        }

        // The in-flight file is the next transfer (`xfr#`). Its own flist entry
        // has not been counted into `checked` yet (that happens in `handle`
        // when its final record arrives), so subtract one for it: to-chk mirrors
        // upstream `num_files - current_file_index - 1` for the file now moving.
        let index = (self.transferred + 1).min(self.transferred_total);
        let remaining = self.total.saturating_sub(self.checked + 1);
        let event = ClientEvent::from_progress(
            progress.relative_path(),
            progress.bytes_transferred(),
            progress.total_bytes(),
            progress.elapsed(),
            Arc::clone(&self.destination_root),
        );

        let entry = self
            .in_flight
            .entry(progress.relative_path().to_path_buf())
            .or_insert(0);
        let additional = progress.bytes_transferred().saturating_sub(*entry);
        if additional > 0 {
            self.overall_transferred = self.overall_transferred.saturating_add(additional);
            *entry = (*entry).saturating_add(additional);
        }

        let update = ClientProgressUpdate {
            event,
            total: self.total,
            remaining,
            index,
            total_bytes: progress.total_bytes(),
            final_update: false,
            overall_transferred: self.overall_transferred,
            overall_total_bytes: self.overall_total_bytes,
            overall_elapsed: self.overall_start.elapsed(),
            // Local copies do not use INC_RECURSE: the file list is enumerated
            // eagerly before any progress event is emitted.
            flist_eof: true,
            transfer_complete: false,
        };

        self.observer.on_progress(&update);
    }
}

/// A local copy's generator notices, taken from the dry-run preview so each
/// can be printed where upstream prints it.
///
/// Upstream's generator prints a notice the moment it checks the entry, while
/// the names of the entries around it wait for its next flush (see
/// [`listing_order`]). A live copy only learns an entry is up to date when it
/// reaches it, so the preview's notices are released just ahead of the first
/// entry upstream prints after them, and the live notices are dropped.
struct PreviewNotices {
    queue: VecDeque<ClientEvent>,
    // How many notices upstream prints before each sender-printed entry. Keyed
    // by the path's bytes: hashing those skips `Path`'s per-component hash.
    before: HashMap<OsString, usize>,
    released: usize,
    // Paths whose live notice the preview stands in for.
    previewed: HashSet<OsString>,
}

impl PreviewNotices {
    fn with_capacity(entries: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            before: HashMap::with_capacity(entries),
            released: 0,
            previewed: HashSet::new(),
        }
    }
    fn push(&mut self, notice: ClientEvent) {
        self.previewed
            .insert(notice.relative_path().as_os_str().to_owned());
        self.queue.push_back(notice);
    }

    /// Records that the entry at `path` prints after every notice pushed so far.
    fn precede(&mut self, path: &Path) {
        // With no notice queued there is nothing to release before it.
        if !self.queue.is_empty() {
            self.before
                .insert(path.as_os_str().to_owned(), self.queue.len());
        }
    }

    /// Hands the observer every notice upstream prints before `path`.
    fn release_before(&mut self, path: &Path, observer: &mut dyn ClientProgressObserver) {
        if let Some(&count) = self.before.get(path.as_os_str()) {
            while self.released < count {
                self.release_one(observer);
            }
        }
    }

    fn release_all(&mut self, observer: &mut dyn ClientProgressObserver) {
        while !self.queue.is_empty() {
            self.release_one(observer);
        }
    }

    fn release_one(&mut self, observer: &mut dyn ClientProgressObserver) {
        if let Some(notice) = self.queue.pop_front() {
            observer.on_entry(&notice);
        }
        self.released += 1;
    }

    /// Whether the live notice for `path` was already taken from the preview.
    fn taken_from_preview(&mut self, path: &Path) -> bool {
        self.previewed.remove(path.as_os_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn create_test_update(
        total: usize,
        remaining: usize,
        index: usize,
        final_update: bool,
    ) -> ClientProgressUpdate {
        let event = ClientEvent::from_progress(
            Path::new("test.txt"),
            1024,
            Some(2048),
            Duration::from_secs(1),
            Arc::from(Path::new("/dest")),
        );
        ClientProgressUpdate {
            event,
            total,
            remaining,
            index,
            total_bytes: Some(2048),
            final_update,
            overall_transferred: 5000,
            overall_total_bytes: Some(10000),
            overall_elapsed: Duration::from_secs(5),
            flist_eof: true,
            transfer_complete: false,
        }
    }

    #[test]
    fn remaining_returns_count() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.remaining(), 5);
    }

    #[test]
    fn total_returns_count() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.total(), 10);
    }

    #[test]
    fn index_returns_position() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.index(), 5);
    }

    #[test]
    fn total_bytes_returns_value() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.total_bytes(), Some(2048));
    }

    #[test]
    fn is_final_returns_true_when_final() {
        let update = create_test_update(10, 0, 10, true);
        assert!(update.is_final());
    }

    #[test]
    fn is_final_returns_false_when_not_final() {
        let update = create_test_update(10, 5, 5, false);
        assert!(!update.is_final());
    }

    #[test]
    fn overall_transferred_returns_value() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.overall_transferred(), 5000);
    }

    #[test]
    fn overall_total_bytes_returns_value() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.overall_total_bytes(), Some(10000));
    }

    #[test]
    fn overall_elapsed_returns_duration() {
        let update = create_test_update(10, 5, 5, false);
        assert_eq!(update.overall_elapsed(), Duration::from_secs(5));
    }

    #[test]
    fn event_returns_reference() {
        let update = create_test_update(10, 5, 5, false);
        let _event = update.event();
    }

    #[test]
    fn closure_implements_observer() {
        let mut updates = Vec::new();
        let mut observer = |update: &ClientProgressUpdate| {
            updates.push(update.index());
        };

        let update = create_test_update(10, 5, 5, false);
        observer.on_progress(&update);

        assert_eq!(updates, vec![5]);
    }

    /// upstream: progress.c:88-91 - `flist_eof ? "to" : "ir"` switches the
    /// chk-prefix on the trailing per-file summary. Verify the flag is
    /// surfaced through the public accessor.
    #[test]
    fn flist_eof_default_true_matches_completed_list() {
        let update = create_test_update(10, 5, 5, true);
        assert!(update.flist_eof());
    }

    #[test]
    fn flist_eof_can_be_false_for_inc_recurse() {
        let event = ClientEvent::from_progress(
            Path::new("a"),
            0,
            None,
            Duration::ZERO,
            Arc::from(Path::new("/d")),
        );
        let update = ClientProgressUpdate::from_transfer_event(
            event,
            1,
            1,
            2,
            None,
            0,
            Duration::ZERO,
            false,
        );
        assert!(!update.flist_eof());
    }

    /// upstream: progress.c:87-90 - `to-chk` counts down by file-list
    /// position, not by transferred files: 3.5.1 prints `xfr#3, to-chk=2/7`
    /// when the third transfer sits at index 4 of a 7-entry list.
    #[test]
    fn transfer_event_keeps_file_list_position_for_to_chk() {
        let event = ClientEvent::from_progress(
            Path::new("a/f2"),
            0,
            None,
            Duration::ZERO,
            Arc::from(Path::new("/d")),
        );
        let update = ClientProgressUpdate::from_transfer_event(
            event,
            3,
            2,
            7,
            None,
            0,
            Duration::ZERO,
            true,
        );
        assert_eq!(
            (update.index(), update.remaining(), update.total()),
            (3, 2, 7)
        );
    }
}
