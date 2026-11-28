/// A record grows to this many bytes in memory before its bytes go straight to
/// the batch, when every record before it is already written.
const BATCH_DIRECT_THRESHOLD: usize = 1 << 20;

/// Encodes `ndx` into `buf` and returns the encoded bytes.
fn encode_batch_ndx(
    codec: &mut protocol::codec::NdxCodecEnum,
    ndx: i32,
    buf: &mut [u8; 8],
) -> std::io::Result<usize> {
    let mut rest: &mut [u8] = buf;
    protocol::codec::NdxCodec::write_ndx(codec, &mut rest, ndx)?;
    let left = rest.len();
    Ok(buf.len() - left)
}

/// The data section of the batch file as a byte sink.
struct BatchData<'a>(&'a mut crate::batch::BatchWriter);

impl std::io::Write for BatchData<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.write_data(data).map_err(std::io::Error::other)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> CopyContext<'a> {
    /// Reports whether the batch file lists stream as the walk reads each
    /// directory.
    pub(crate) const fn batch_streams(&self) -> bool {
        self.batch_stream.is_some()
    }

    /// Whether the walk keeps a per-directory `--fuzzy` dirlist for the
    /// hard-link group decisions.
    fn tracks_fuzzy_dirlist(&self) -> bool {
        self.fuzzy_level_enabled() > 0
            && self.options.hard_links_enabled()
            && self.batch_stream.is_some()
    }

    /// Forgets the fuzzy dirlist when the walk enters a directory's entries.
    ///
    /// upstream: generator.c:1765-1773 frees `fuzzy_dirlist[]` when a
    /// directory entry is processed and reads it again on demand.
    pub(crate) fn reset_fuzzy_dirlist(&mut self) {
        self.fuzzy_dirlist.clear();
    }

    /// Reads the fuzzy dirlist of `dir` unless it is the one already held.
    ///
    /// upstream: generator.c:2222-2238 reads it at the first file of a
    /// directory that has no basis, before that file is written.
    pub(crate) fn prime_fuzzy_dirlist(&mut self, dir: &std::path::Path) {
        if !self.tracks_fuzzy_dirlist() || self.fuzzy_dirlist.dir() == Some(dir) {
            return;
        }
        let matcher = matching::FuzzyMatcher::with_level(self.fuzzy_level_enabled());
        self.fuzzy_dirlist.reread(&matcher, dir);
    }

    /// Whether the held fuzzy dirlist offers a basis for a new file at
    /// `destination` of `size` bytes and `mtime` seconds.
    ///
    /// upstream: generator.c:2240 find_fuzzy() sets statret = 0 on a match.
    pub(crate) fn fuzzy_dirlist_has_basis(
        &mut self,
        destination: &std::path::Path,
        size: u64,
        mtime: Option<i64>,
    ) -> bool {
        let (Some(name), Some(dir)) = (destination.file_name(), destination.parent()) else {
            return false;
        };
        self.prime_fuzzy_dirlist(dir);
        let matcher = matching::FuzzyMatcher::with_level(self.fuzzy_level_enabled());
        self.fuzzy_dirlist.dir().is_some()
            && matcher
                .find_in(&self.fuzzy_dirlist, name, size, mtime)
                .is_some()
    }

    /// Stops offering an existing destination file the walk is about to
    /// rewrite as a fuzzy basis.
    ///
    /// upstream: generator.c:2348-2351 sets FLAG_FILE_SENT on the file's
    /// `fuzzy_dirlist[0]` entry, only when that dirlist is held and the
    /// transfer is neither whole-file nor a dry run (:2320-2346).
    pub(crate) fn note_fuzzy_update(&mut self, destination: &std::path::Path) {
        let (Some(name), Some(dir)) = (destination.file_name(), destination.parent()) else {
            return;
        };
        if self.fuzzy_dirlist.dir() == Some(dir) {
            self.fuzzy_dirlist.mark_sent(name);
        }
    }

    /// The traversal index of the entry being itemized.
    pub(crate) const fn batch_entry_index(&self) -> i32 {
        self.batch_entry_index
    }

    /// Notes a top-level entry the list half just recorded: it belongs to the
    /// initial list.
    pub(super) fn note_batch_top_entry(&mut self, id: usize) {
        if let Some(initial) = self
            .batch_stream
            .as_mut()
            .and_then(|stream| stream.initial.as_mut())
        {
            initial.push(id);
        }
    }

    /// Releases the initial list of a non-directory operand, complete once
    /// its one entry is listed.
    ///
    /// upstream: flist.c:send_file_list() - the initial list ends with the
    /// last operand's top-level entry.
    pub(crate) fn complete_batch_initial(
        &mut self,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        self.push_batch_initial()?;
        self.release_batch_lists()
    }

    /// Records the scan of directory `dir`: plans its list and writes every
    /// list and record that is now ready.
    pub(crate) fn stream_batch_scan(
        &mut self,
        dir: &std::path::Path,
        mut listed: Vec<usize>,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        if self.batch_lists_flat() {
            self.note_flat_batch_scan(dir, &listed);
            return Ok(());
        }
        let top_level = dir.as_os_str().is_empty() || dir == std::path::Path::new(".");
        // A top-level scan lists the initial list's own entries.
        self.push_batch_initial()?;
        if !top_level {
            let sort_data = &self.batch_entry_sort_data;
            listed.sort_by(|a, b| {
                let (name_a, dir_a) = &sort_data[*a];
                let (name_b, dir_b) = &sort_data[*b];
                batch_entry_compare(name_a, *dir_a, name_b, *dir_b)
            });
            let entries = &self.batch_pending_entries;
            if let Some(stream) = self.batch_stream.as_mut() {
                stream
                    .planner
                    .push_scan(dir, listed.iter().map(|&i| (i, &entries[i])))
                    .map_err(batch_plan_error)?;
            }
        }
        self.release_batch_lists()
    }

    /// Hands the initial list to the planner once: every top-level entry
    /// listed so far, sorted.
    fn push_batch_initial(&mut self) -> Result<(), crate::local_copy::LocalCopyError> {
        let Some(mut initial) = self
            .batch_stream
            .as_mut()
            .and_then(|stream| stream.initial.take())
        else {
            return Ok(());
        };
        let sort_data = &self.batch_entry_sort_data;
        initial.sort_by(|a, b| {
            let (name_a, dir_a) = &sort_data[*a];
            let (name_b, dir_b) = &sort_data[*b];
            batch_entry_compare(name_a, *dir_a, name_b, *dir_b)
        });
        let entries = &self.batch_pending_entries;
        if let Some(stream) = self.batch_stream.as_mut() {
            stream
                .planner
                .push_initial(initial.iter().map(|&i| (i, &entries[i])))
                .map_err(batch_plan_error)?;
        }
        Ok(())
    }

    /// Encodes and releases every list the planner can place.
    fn release_batch_lists(&mut self) -> Result<(), crate::local_copy::LocalCopyError> {
        if self.batch_lists_flat() {
            return self.write_flat_batch_list();
        }
        loop {
            let Some(stream) = self.batch_stream.as_mut() else {
                return Ok(());
            };
            let Some(list) = stream.planner.pop_ready() else {
                return Ok(());
            };
            // upstream: flist.c:2729-2730 - NDX_FLIST_EOF follows the last
            // sub-list in the same send_extra_file_list() call.
            let last = stream.planner.finished();
            let chunk = self.encode_batch_list(&list, last)?;
            let slots = self.batch_list_slots(&list);
            let members = self.batch_hlink_members(&slots);
            let mut out = Vec::new();
            if let Some(stream) = self.batch_stream.as_mut() {
                let reads = &mut stream.hard_links.reads;
                reads.release(list.ndx_start, list.members.len(), members);
                if last {
                    reads.complete();
                }
                stream
                    .order
                    .release(chunk, list.members.len(), slots, &mut out);
                if last {
                    stream.order.lists_complete(&mut out);
                }
            }
            self.write_batch_emits(out)?;
        }
    }

    /// Encodes one list: its `NDX_FLIST_OFFSET - dir_ndx` announcement, its
    /// entries from `ndx_start`, and its end marker.
    fn encode_batch_list(
        &mut self,
        list: &protocol::flist::StreamedList,
        last: bool,
    ) -> Result<Vec<u8>, crate::local_copy::LocalCopyError> {
        let err = |e: std::io::Error| {
            crate::local_copy::LocalCopyError::io(
                "write batch incremental file list",
                std::path::PathBuf::new(),
                e,
            )
        };
        let io_error = self.batch_flist_io_error();
        // upstream: flist.c:2694-2701 - a list whose scan raised an error ends
        // with it; the transfer root's listing is the initial list.
        let listing = list.parent.map_or(std::path::Path::new("."), |p| {
            self.batch_pending_entries[p].path().as_path()
        });
        let carries_error = io_error != 0
            && self
                .batch_flist_error_dirs
                .iter()
                .any(|d| d.as_path() == listing);
        let codec = self
            .batch_ndx_codec
            .as_mut()
            .expect("batch NDX codec exists on the write-batch path");
        let flist_writer = self
            .batch_flist_writer
            .as_mut()
            .expect("batch flist writer exists on the write-batch path");
        let stream = self
            .batch_stream
            .as_mut()
            .expect("a streamed list has a stream");
        let mut buf = Vec::new();
        if let Some(dir_ndx) = list.parent_dir_ndx {
            protocol::codec::NdxCodec::write_ndx(
                codec,
                &mut buf,
                protocol::codec::NDX_FLIST_OFFSET - dir_ndx,
            )
            .map_err(err)?;
        }
        flist_writer.set_first_ndx(list.ndx_start);
        for (pos, &id) in list.members.iter().enumerate() {
            let mut entry = self.batch_pending_entries[id].clone();
            if let Some((access, default)) =
                self.batch_pending_acls.get_mut(id).and_then(Option::take)
            {
                flist_writer.set_pending_acl(access, default);
            }
            if let Some(idx) = entry.hardlink_idx() {
                // upstream: flist.c:828-854 - the group's first member in send
                // order leads it (XMIT_HLINK_FIRST); every later one names its
                // NDX.
                let group = if idx == u32::MAX { id as u32 } else { idx };
                match stream.group_leader.entry(group) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(list.ndx_start + pos as i32);
                        entry.set_hardlink_idx(u32::MAX);
                    }
                    std::collections::hash_map::Entry::Occupied(leader) => {
                        entry.set_hardlink_idx(*leader.get() as u32);
                    }
                }
            }
            flist_writer.write_entry(&mut buf, &entry).map_err(err)?;
        }
        flist_writer
            .write_end(&mut buf, carries_error.then_some(io_error))
            .map_err(err)?;
        if last {
            protocol::codec::NdxCodec::write_ndx(codec, &mut buf, protocol::codec::NDX_FLIST_EOF)
                .map_err(err)?;
            stream.eof_written = true;
        }
        Ok(buf)
    }

    /// The entries whose records a list carries: the owning directory at the
    /// gap NDX below the list (`.` for the initial list), then every
    /// non-directory member at its own NDX. A member directory's record goes
    /// with its own sub-list.
    ///
    /// upstream: generator.c:1669, 2866-2887 - a directory is itemized at the
    /// gap NDX of its own list.
    fn batch_list_slots(
        &self,
        list: &protocol::flist::StreamedList,
    ) -> Vec<crate::local_copy::batch_order::Slot> {
        use crate::local_copy::batch_order::Slot;
        let mut slots = Vec::with_capacity(list.members.len() + 1);
        if let Some(owner) = list.parent {
            slots.push(Slot {
                id: owner,
                ndx: list.gap_ndx(),
            });
        }
        for (pos, &id) in list.members.iter().enumerate() {
            let entry = &self.batch_pending_entries[id];
            if !entry.is_dir() {
                slots.push(Slot {
                    id,
                    ndx: list.ndx_start + pos as i32,
                });
            } else if list.parent.is_none() && entry.name() == "." {
                slots.push(Slot {
                    id,
                    ndx: list.gap_ndx(),
                });
            }
        }
        slots
    }

    /// Writes stream pieces to the batch file in order.
    fn write_batch_emits(
        &mut self,
        out: Vec<crate::local_copy::batch_order::Emit>,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        use crate::local_copy::batch_order::Emit;
        if out.is_empty() {
            return Ok(());
        }
        let err = |what: &'static str, e: std::io::Error| {
            crate::local_copy::LocalCopyError::io(what, std::path::PathBuf::new(), e)
        };
        let writer = self
            .options
            .get_batch_writer()
            .expect("batch writer set on the write-batch path")
            .clone();
        let codec = self
            .batch_ndx_codec
            .as_mut()
            .expect("batch NDX codec exists on the write-batch path");
        let mut writer = writer.lock().expect("batch writer mutex poisoned");
        for emit in out {
            match emit {
                Emit::List(bytes) => writer
                    .write_data(&bytes)
                    .map_err(|e| err("write batch sub-list", std::io::Error::other(e)))?,
                Emit::Record { ndx, mut bytes } => {
                    let mut ndx_buf = [0u8; 8];
                    let len = encode_batch_ndx(codec, ndx, &mut ndx_buf)
                        .map_err(|e| err("write batch NDX", e))?;
                    writer
                        .write_data(&ndx_buf[..len])
                        .and_then(|()| writer.write_data(&bytes))
                        .map_err(|e| err("write batch delta data", std::io::Error::other(e)))?;
                    // The next file's record is built in this buffer.
                    if let Some(stream) = self.batch_stream.as_mut()
                        && bytes.capacity() > stream.spare.capacity()
                    {
                        bytes.clear();
                        stream.spare = bytes;
                    }
                }
            }
        }
        Ok(())
    }

    /// Hands the file record completed last to the order, now that its
    /// iflags are final.
    fn submit_batch_pending(&mut self) -> Result<(), crate::local_copy::LocalCopyError> {
        let mut out = Vec::new();
        if let Some(stream) = self.batch_stream.as_mut()
            && let Some((id, bytes, _)) = stream.pending.take()
        {
            stream.order.record(id, bytes, &mut out);
            stream.note_held(0);
        }
        self.write_batch_emits(out)
    }

    /// Keeps a stream write error raised where it cannot be returned, for
    /// the next call that can.
    fn defer_batch_stream_error(&mut self, error: crate::local_copy::LocalCopyError) {
        if let Some(stream) = self.batch_stream.as_mut() {
            stream.error.get_or_insert(error);
        }
    }

    /// Marks the entry at traversal index `id` finished: it adds no record.
    pub(crate) fn finish_batch_entry(
        &mut self,
        id: i32,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        let Some(stream) = self.batch_stream.as_mut() else {
            return Ok(());
        };
        if let Some(error) = stream.error.take() {
            return Err(error);
        }
        self.submit_batch_pending()?;
        let mut out = Vec::new();
        if let Some(stream) = self.batch_stream.as_mut() {
            if stream
                .direct
                .is_some_and(|(direct, _)| direct == id as usize)
            {
                stream.direct = None;
            }
            stream.order.finish(id as usize, &mut out);
        }
        self.write_batch_emits(out)
    }

    /// Accepts a finished record for entry `id`: a file's waits for its
    /// transfer report, anything else is ordered at once.
    fn stream_batch_record(
        &mut self,
        id: i32,
        bytes: Vec<u8>,
        iflags_offset: Option<usize>,
        file: bool,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        self.submit_batch_pending()?;
        let Some(stream) = self.batch_stream.as_mut() else {
            return Ok(());
        };
        if file {
            stream.pending = Some((id as usize, bytes, iflags_offset));
            stream.note_held(0);
            return Ok(());
        }
        let mut out = Vec::new();
        stream.order.record(id as usize, bytes, &mut out);
        stream.note_held(0);
        self.write_batch_emits(out)
    }

    /// Writes the current file's record straight to the batch once it is
    /// large and at the head of the stream, so a large file is never held
    /// whole in memory.
    fn stream_batch_record_through(&mut self) -> Result<(), crate::local_copy::LocalCopyError> {
        let len = match (&mut self.batch_stream, &self.batch_delta_buf) {
            (Some(stream), Some(buf)) => {
                let len = buf.get_ref().len();
                stream.note_held(len);
                len
            }
            _ => return Ok(()),
        };
        if len < BATCH_DIRECT_THRESHOLD {
            return Ok(());
        }
        let err = |what: &'static str, e: std::io::Error| {
            crate::local_copy::LocalCopyError::io(what, std::path::PathBuf::new(), e)
        };
        let writer = self
            .options
            .get_batch_writer()
            .expect("batch writer set on the write-batch path")
            .clone();
        if !self.batch_record_is_direct() {
            // The head (iflags, basis, xattr values, sum_head) must be final
            // before any of it is written.
            if !(self.batch_delta_head_final || self.batch_whole_file_sum.is_some()) {
                return Ok(());
            }
            let id = self.batch_current_delta_idx as usize;
            let mut out = Vec::new();
            let stream = self.batch_stream.as_mut().expect("checked above");
            if !stream.order.begin_direct(id, &mut out) {
                return Ok(());
            }
            let ndx = stream.order.ndx(id).expect("a head entry is placed");
            self.write_batch_emits(out)?;
            let head = self.batch_delta_sum_head.encode();
            let start = self.batch_delta_sum_head_offset;
            let buf = self
                .batch_delta_buf
                .as_mut()
                .expect("checked above")
                .get_mut();
            buf[start..start + head.len()].copy_from_slice(&head);
            let word = self
                .batch_delta_iflags_offset
                .map(|off| (off, u16::from_le_bytes([buf[off], buf[off + 1]])));
            let codec = self
                .batch_ndx_codec
                .as_mut()
                .expect("batch NDX codec exists on the write-batch path");
            let mut ndx_buf = [0u8; 8];
            let ndx_len = encode_batch_ndx(codec, ndx, &mut ndx_buf)
                .map_err(|e| err("write batch NDX", e))?;
            let mut guard = writer.lock().expect("batch writer mutex poisoned");
            guard
                .write_data(&ndx_buf[..ndx_len])
                .map_err(|e| err("write batch NDX", std::io::Error::other(e)))?;
            let at = guard
                .data_position()
                .map_err(|e| err("write batch delta data", std::io::Error::other(e)))?;
            guard
                .write_data(buf)
                .map_err(|e| err("write batch delta data", std::io::Error::other(e)))?;
            drop(guard);
            let iflags = word.map(|(off, word)| (at + off as u64, word));
            self.batch_stream.as_mut().expect("checked above").direct = Some((id, iflags));
            // The head is written; nothing may patch the buffer's copy.
            self.batch_delta_iflags_offset = None;
        } else {
            let buf = self.batch_delta_buf.as_ref().expect("checked above");
            writer
                .lock()
                .expect("batch writer mutex poisoned")
                .write_data(buf.get_ref())
                .map_err(|e| err("write batch delta data", std::io::Error::other(e)))?;
        }
        let buf = self.batch_delta_buf.as_mut().expect("checked above");
        buf.get_mut().clear();
        buf.set_position(0);
        Ok(())
    }

    /// Whether a file record still waits for its transfer report bits.
    pub(crate) fn batch_awaits_report(&self) -> bool {
        self.batch_report_slot.is_some()
            || self.batch_stream.as_ref().is_some_and(|stream| {
                stream
                    .pending
                    .as_ref()
                    .is_some_and(|(_, _, word)| word.is_some())
                    || stream.direct.is_some_and(|(_, word)| word.is_some())
            })
    }

    /// Whether the current file's record is being written straight through.
    fn batch_record_is_direct(&self) -> bool {
        self.batch_stream
            .as_ref()
            .and_then(|stream| stream.direct)
            .is_some_and(|(id, _)| id == self.batch_current_delta_idx as usize)
    }

    /// Writes a literal token of the record being written straight through
    /// from the caller's buffer, after the bytes held for it so far. Returns
    /// `false`, writing nothing, when the record is not written straight
    /// through.
    ///
    /// upstream: io.c:2512-2513 - the sender's write_buf() writes the same
    /// buffer to the batch file; token.c:319-327 frames it.
    fn write_direct_batch_literal(&mut self, chunk: &[u8]) -> std::io::Result<bool> {
        if !self.batch_record_is_direct() {
            return Ok(false);
        }
        let (Some(writer), Some(held)) = (
            self.options.get_batch_writer(),
            self.batch_delta_buf.as_mut(),
        ) else {
            return Ok(false);
        };
        let mut guard = writer.lock().expect("batch writer mutex poisoned");
        let mut data = BatchData(&mut guard);
        if !held.get_ref().is_empty() {
            std::io::Write::write_all(&mut data, held.get_ref())?;
            held.get_mut().clear();
            held.set_position(0);
        }
        protocol::wire::delta::write_token_literal(&mut data, chunk)?;
        Ok(true)
    }

    /// Writes what is left of a record written straight through.
    fn finish_batch_record_through(
        &mut self,
        rest: &[u8],
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        self.options
            .get_batch_writer()
            .expect("batch writer set on the write-batch path")
            .lock()
            .expect("batch writer mutex poisoned")
            .write_data(rest)
            .map_err(|e| {
                crate::local_copy::LocalCopyError::io(
                    "write batch delta data",
                    std::path::PathBuf::new(),
                    std::io::Error::other(e),
                )
            })
    }

    /// ORs `report` into the iflags word of a record already written straight
    /// through, in place.
    fn patch_batch_record_through(
        &mut self,
        report: u16,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        let Some((_, Some((at, word)))) = self.batch_stream.as_ref().and_then(|s| s.direct) else {
            return Ok(());
        };
        let patched = word | report;
        if patched == word {
            return Ok(());
        }
        self.options
            .get_batch_writer()
            .expect("batch writer set on the write-batch path")
            .lock()
            .expect("batch writer mutex poisoned")
            .patch_data(at, &patched.to_le_bytes())
            .map_err(|e| {
                crate::local_copy::LocalCopyError::io(
                    "write batch iflags",
                    std::path::PathBuf::new(),
                    std::io::Error::other(e),
                )
            })
    }

    /// Ends the stream: every list is released and every held record written.
    fn close_batch_stream(&mut self) -> Result<(), crate::local_copy::LocalCopyError> {
        if let Some(error) = self.batch_stream.as_mut().and_then(|s| s.error.take()) {
            return Err(error);
        }
        self.submit_batch_pending()?;
        self.check_batch_hlinks_carried()?;
        self.push_batch_initial()?;
        if let Some(stream) = self.batch_stream.as_mut() {
            stream.planner.end_walk();
        }
        self.release_batch_lists()?;
        let mut out = Vec::new();
        if let Some(stream) = self.batch_stream.as_mut() {
            stream.order.close(&mut out);
            out.append(&mut stream.hard_links.tail);
            debug_assert!(stream.order.is_empty(), "a batch record was never written");
            debug_assert!(
                stream.eof_written || stream.flat.is_some(),
                "the last list carries NDX_FLIST_EOF"
            );
            self.batch_list_count = stream.order.list_count();
            #[cfg(test)]
            super::batch_order::record_peak_held(stream.peak_held);
        }
        // Listings the walk never entered go with the stream.
        self.batch_prescan = None;
        self.write_batch_emits(out)
    }

    /// Takes the listings made ahead of the walk, for the lister to extend.
    pub(crate) fn take_batch_prescan(&mut self) -> Option<crate::local_copy::BatchPrescan> {
        self.batch_prescan.take()
    }

    /// Puts the listings back after the lister has used them.
    pub(crate) fn restore_batch_prescan(&mut self, prescan: crate::local_copy::BatchPrescan) {
        self.batch_prescan = Some(prescan);
    }

    /// A copy of the walk's source-side merge-file stack as it is now, for a
    /// lister that follows its own path through the tree.
    pub(crate) fn detached_dir_merge(&self) -> super::context::DirectoryFilterHandles {
        self.dir_merge.detached_copy()
    }

    /// Runs `f` with `stack` as the source-side merge-file stack, so filter
    /// checks and merge-file loading in `f` use it.
    pub(crate) fn with_dir_merge<R>(
        &mut self,
        stack: &mut super::context::DirectoryFilterHandles,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        std::mem::swap(&mut self.dir_merge, stack);
        let result = f(self);
        std::mem::swap(&mut self.dir_merge, stack);
        result
    }

    /// The directory whose scan the next list in send order waits for: its
    /// batch index and path.
    pub(crate) fn next_unscanned_batch_dir(&self) -> Option<(usize, std::path::PathBuf)> {
        let stream = self.batch_stream.as_ref()?;
        if let Some(flat) = &stream.flat {
            return flat.unscanned.last().cloned();
        }
        stream
            .planner
            .next_unscanned()
            .map(|(id, dir)| (id, dir.to_path_buf()))
    }

    /// Whether entry `id`'s record would wait for a list not planned yet.
    pub(crate) fn batch_lists_wanted(&self, id: usize) -> bool {
        self.batch_stream.as_ref().is_some_and(|stream| {
            stream
                .flat
                .as_ref()
                .map_or_else(|| stream.order.lists_wanted(id), |flat| !flat.written)
        })
    }

    /// Whether the batch has one flat file list, listed whole before any
    /// record.
    pub(crate) fn batch_lists_flat(&self) -> bool {
        self.batch_stream
            .as_ref()
            .is_some_and(|stream| stream.flat.is_some())
    }

    /// Notes a flat batch's scan of `dir`: the subdirectories it listed are
    /// still to be listed themselves.
    fn note_flat_batch_scan(&mut self, dir: &std::path::Path, listed: &[usize]) {
        let entries = &self.batch_pending_entries;
        let Some(flat) = self.batch_stream.as_mut().and_then(|s| s.flat.as_mut()) else {
            return;
        };
        if let Some(pos) = flat.unscanned.iter().rposition(|(_, d)| d == dir) {
            flat.unscanned.remove(pos);
        }
        flat.unscanned.extend(
            listed
                .iter()
                .rev()
                .filter(|&&id| entries[id].is_dir() && entries[id].name() != ".")
                .map(|&id| (id, entries[id].path().clone())),
        );
    }

    /// Writes a flat batch's file list once: every entry in sorted order, the
    /// end marker, the id lists and the protocol 28-29 `io_error` word. Every
    /// entry's records then go out at its sorted NDX.
    ///
    /// upstream: flist.c:send_file_list() and flist.c:3074-3078 - the whole
    /// list and its id lists precede sender.c:send_files().
    pub(crate) fn write_flat_batch_list(
        &mut self,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        use crate::local_copy::batch_order::Slot;
        let Some(flat) = self.batch_stream.as_mut().and_then(|s| s.flat.as_mut()) else {
            return Ok(());
        };
        if flat.written {
            return Ok(());
        }
        flat.written = true;
        let err = |e: std::io::Error| {
            crate::local_copy::LocalCopyError::io(
                "write batch file list",
                std::path::PathBuf::new(),
                e,
            )
        };
        let traversal_to_sorted = self.build_batch_sort_mapping();
        let mut sorted = vec![0usize; traversal_to_sorted.len()];
        for (id, &ndx) in traversal_to_sorted.iter().enumerate() {
            sorted[ndx as usize] = id;
        }
        let io_error = self.batch_flist_io_error();
        let mut entries = std::mem::take(&mut self.batch_pending_entries);
        let mut acls = std::mem::take(&mut self.batch_pending_acls);
        let flist_writer = self
            .batch_flist_writer
            .as_mut()
            .expect("batch flist writer exists on the write-batch path");
        let mut buf = Vec::new();
        let mut owners = Vec::with_capacity(sorted.len());
        let mut leaders: std::collections::HashMap<u32, i32> = std::collections::HashMap::new();
        for (ndx, &id) in sorted.iter().enumerate() {
            let entry = &mut entries[id];
            if let Some((access, default)) = acls.get_mut(id).and_then(Option::take) {
                flist_writer.set_pending_acl(access, default);
            }
            if let Some(idx) = entry.hardlink_idx() {
                // upstream: flist.c:828-854 - the group's first member in send
                // order leads it; every later one names its NDX.
                let group = if idx == u32::MAX { id as u32 } else { idx };
                match leaders.entry(group) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(ndx as i32);
                        entry.set_hardlink_idx(u32::MAX);
                    }
                    std::collections::hash_map::Entry::Occupied(leader) => {
                        entry.set_hardlink_idx(*leader.get() as u32);
                    }
                }
            }
            flist_writer.write_entry(&mut buf, entry).map_err(err)?;
            owners.push((entry.uid(), entry.gid()));
        }
        flist_writer
            .write_end(&mut buf, (io_error != 0).then_some(io_error))
            .map_err(err)?;
        drop(entries);
        drop(acls);
        for (uid, gid) in owners {
            self.note_batch_entry_owner(uid, gid);
        }
        self.options
            .get_batch_writer()
            .expect("batch writer set on the write-batch path")
            .lock()
            .expect("batch writer mutex poisoned")
            .write_data(&buf)
            .map_err(|e| err(std::io::Error::other(e)))?;
        self.emit_batch_id_lists()?;
        self.emit_batch_flist_io_error()?;
        let slots: Vec<Slot> = sorted
            .iter()
            .enumerate()
            .map(|(ndx, &id)| Slot {
                id,
                ndx: ndx as i32,
            })
            .collect();
        let members = self.batch_hlink_members(&slots);
        if let Some(stream) = self.batch_stream.as_mut()
            && !members.is_empty()
        {
            stream.hard_links.groups.add_list(members);
        }
        let mut out = Vec::new();
        if let Some(stream) = self.batch_stream.as_mut() {
            stream
                .order
                .release(Vec::new(), sorted.len(), slots, &mut out);
            stream.order.lists_complete(&mut out);
        }
        self.write_batch_emits(out)
    }

    /// Gives directory `dir`, which the walk never lists, an empty sub-list.
    pub(crate) fn release_unlisted_batch_dir(
        &mut self,
        dir: &std::path::Path,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        self.stream_batch_scan(dir, Vec::new())
    }

    /// Notes a listed regular file of a hardlink group: only regular files
    /// take part in the group's data placement.
    ///
    /// upstream: generator.c:2253-2259 parks only a regular file.
    pub(crate) fn note_batch_hlink_listed(&mut self) {
        let id = self.batch_flist_index as usize;
        if let Some(stream) = self.batch_stream.as_mut() {
            stream.hard_links.regular.insert(id);
        }
    }

    /// The hard-linked regular files of a list just released, as
    /// `(group, ndx)`: the generator matches them when it reads the list.
    ///
    /// upstream: io.c:1996 wait_for_receiver() -> hlink.c:200
    /// match_hard_links() -> hlink.c:116 match_gnums()
    fn batch_hlink_members(
        &mut self,
        slots: &[crate::local_copy::batch_order::Slot],
    ) -> Vec<(i32, i32)> {
        let gnums = &self.batch_entry_hlink_gnum;
        let mut members = Vec::new();
        let Some(stream) = self.batch_stream.as_mut() else {
            return members;
        };
        let links = &mut stream.hard_links;
        for slot in slots {
            if let Some(Some(group)) = gnums.get(slot.id)
                && links.regular.contains(&slot.id)
            {
                members.push((*group, slot.ndx));
                links.ids.insert(slot.ndx, slot.id);
            }
        }
        members
    }

    /// Whether [`Self::batch_hlink_step`] decides anything for the regular
    /// file the walk is about to copy: it belongs to a hardlink group.
    pub(crate) fn batch_hlink_is_member(&self) -> bool {
        let id = self.batch_entry_index as usize;
        self.batch_stream.as_ref().is_some_and(|stream| {
            stream
                .order
                .ndx(id)
                .is_some_and(|ndx| stream.hard_links.groups.is_linked(ndx))
        })
    }

    /// What the generator does with the regular file the walk is about to
    /// copy to `destination`, when it belongs to a hardlink group of a
    /// streamed batch.
    ///
    /// upstream: generator.c:1980-1982 hard_link_check(), generator.c:2253-2259
    pub(crate) fn batch_hlink_step(
        &mut self,
        destination: &std::path::Path,
        exists: bool,
    ) -> Option<protocol::flist::HardLinkStep> {
        use protocol::flist::HardLinkStep;
        let id = self.batch_entry_index as usize;
        let Some(stream) = self.batch_stream.as_mut() else {
            // A flat batch built after the walk keeps each member's report
            // for the records it writes at the end.
            if matches!(self.batch_entry_hlink_gnum.get(id), Some(Some(_))) {
                self.batch_hlink_member = Some(crate::local_copy::batch_order::Follower {
                    id,
                    created: std::fs::symlink_metadata(destination).is_err(),
                    xattr: self.batch_xattr_report.is_some(),
                    ..Default::default()
                });
            }
            return None;
        };
        let ndx = stream.order.ndx(id)?;
        if !stream.hard_links.groups.is_linked(ndx) {
            return None;
        }
        let step = stream.hard_links.groups.reach(ndx, exists);
        if step != HardLinkStep::Process {
            // upstream: generator.c:616-621 itemize() - a member whose name
            // is missing is ITEM_IS_NEW; the xattr comparison was made
            // against the same destination (generator.c:612-619).
            self.batch_hlink_member = Some(crate::local_copy::batch_order::Follower {
                id,
                created: std::fs::symlink_metadata(destination).is_err(),
                xattr: self.batch_xattr_report.is_some(),
                ..Default::default()
            });
        }
        self.batch_hlink_data_copied = false;
        Some(step)
    }

    /// Notes what the live copy of the watched hardlink member reported:
    /// itemize()'s `ITEM_REPORT_*` bits for an existing name, and whether it
    /// already shared the group's inode.
    ///
    /// upstream: hlink.c:228-236 maybe_hard_link() - a name already linked
    /// is itemized with an empty xname; otherwise hlink.c:244-248.
    pub(crate) fn note_batch_hlink_report(&mut self, report: u16, uptodate: bool) {
        if let Some(member) = self.batch_hlink_member.as_mut() {
            member.report = report;
            member.uptodate = uptodate;
        }
    }

    /// Leaves the member just reached for later, when its group's data is
    /// carried by another member.
    pub(crate) fn wait_batch_hlink_member(
        &mut self,
        mut member: crate::local_copy::batch_order::WaitingMember,
    ) {
        let Some(follower) = self.batch_hlink_member.take() else {
            return;
        };
        let id = follower.id;
        member.follower = follower;
        if let Some(stream) = self.batch_stream.as_mut()
            && let Some(ndx) = stream.order.ndx(id)
        {
            stream.hard_links.reads.parked(ndx);
            stream.hard_links.waiting.insert(ndx, member);
        }
    }

    /// Notes that the member just processed carries its group's data: a
    /// transfer finishes when the generator reads its completion, a member
    /// already up to date finishes at once.
    ///
    /// upstream: generator.c:2414-2417 (FLAG_FILE_SENT), :2293 and
    /// io.c:1256-1265 (the receiver's FES_SUCCESS)
    pub(crate) fn note_batch_hlink_processed(&mut self) {
        let id = self.batch_entry_index as usize;
        let copied = self.batch_hlink_data_copied;
        let Some(stream) = self.batch_stream.as_mut() else {
            return;
        };
        let Some(ndx) = stream.order.ndx(id) else {
            return;
        };
        let links = &mut stream.hard_links;
        if copied {
            links.groups.sent(ndx);
            links.finished.push(ndx);
        } else {
            links.read.push(ndx);
        }
    }

    /// The generator's clock of a batch that streams its lists under `-H`.
    fn batch_generator_reads(
        &mut self,
    ) -> Option<&mut crate::local_copy::batch_order::BatchStream> {
        if !self.options.hard_links_enabled() {
            return None;
        }
        self.batch_stream
            .as_mut()
            .filter(|stream| stream.flat.is_none())
    }

    /// What the generator does next on its way to the list holding entry
    /// `id`.
    pub(crate) fn batch_generator_next(
        &mut self,
        id: usize,
    ) -> crate::local_copy::generator_reads::GeneratorNext {
        use crate::local_copy::generator_reads::GeneratorNext;
        let Some(stream) = self.batch_generator_reads() else {
            return GeneratorNext::Arrived;
        };
        match stream.order.list_of(id) {
            Some(target) => stream.hard_links.reads.next(target),
            None => GeneratorNext::Arrived,
        }
    }

    /// One generator wait: it reads the completions of every transfer
    /// finished so far, then the next released list. Returns `false` when
    /// the sender has no list out to read.
    ///
    /// upstream: io.c:1965-2001 wait_for_receiver(); the completions it read
    /// are handled after the next file (generator.c:2906
    /// check_for_finished_files()).
    pub(crate) fn batch_generator_wait(&mut self) -> bool {
        let Some(stream) = self.batch_generator_reads() else {
            return false;
        };
        let links = &mut stream.hard_links;
        let finished = std::mem::take(&mut links.finished);
        links.read.extend(finished);
        links.reads.wait(&mut links.groups)
    }

    /// Frees the finished lists ahead of the generator's after a file.
    ///
    /// upstream: generator.c:2906 check_for_finished_files()
    pub(crate) fn batch_generator_file_done(&mut self) {
        if let Some(stream) = self.batch_generator_reads() {
            stream.hard_links.reads.free_finished();
        }
    }

    /// Notes that the entry being copied is transferred: its list stays in
    /// progress until the generator reads the completion.
    ///
    /// upstream: generator.c:2413-2414
    pub(crate) fn note_batch_generator_request(&mut self) {
        let id = self.batch_entry_index as usize;
        if let Some(stream) = self.batch_generator_reads()
            && let Some(ndx) = stream.order.ndx(id)
        {
            stream.hard_links.reads.requested(ndx);
        }
    }

    /// Notes that the entry being copied failed verification: its list is
    /// not freed before the redo.
    ///
    /// upstream: io.c:1270-1278 got_flist_entry_status() FES_REDO
    pub(crate) fn note_batch_generator_redo(&mut self) {
        let id = self.batch_entry_index as usize;
        if let Some(stream) = self.batch_generator_reads()
            && let Some(ndx) = stream.order.ndx(id)
        {
            stream.hard_links.reads.redo(ndx);
        }
    }

    /// Takes the members to link now, each with the traversal index of the
    /// member it links to, in the order they are linked: after the entry
    /// just walked, or every one left at the end of the walk.
    ///
    /// upstream: hlink.c:510-570 finish_hard_link(), generator.c:2932-2937
    pub(crate) fn take_batch_hlinks_to_link(
        &mut self,
        end_of_walk: bool,
    ) -> Vec<(usize, crate::local_copy::batch_order::WaitingMember)> {
        let Some(stream) = self.batch_stream.as_mut() else {
            return Vec::new();
        };
        let links = &mut stream.hard_links;
        let mut linked = Vec::new();
        if end_of_walk {
            let finished = std::mem::take(&mut links.finished);
            links.read.extend(finished);
        }
        for carrier in std::mem::take(&mut links.read) {
            let carrier_id = links.ids[&carrier];
            for ndx in links.groups.done(carrier) {
                if let Some(member) = links.waiting.remove(&ndx) {
                    links.reads.linked(ndx);
                    linked.push((carrier_id, member));
                }
            }
        }
        linked
    }

    /// Puts a waiting member back as the member being copied, so the copy
    /// that links it reports into its record.
    pub(crate) fn resume_batch_hlink_member(
        &mut self,
        follower: crate::local_copy::batch_order::Follower,
    ) {
        self.batch_entry_index = follower.id as i32;
        self.batch_hlink_member = Some(follower);
    }

    /// Writes the record of a member just linked to the member at traversal
    /// index `carrier`: after entry `after`'s records, or after every record
    /// at the end of the walk.
    ///
    /// upstream: hlink.c:541-566 finish_hard_link() itemizes each member with
    /// ITEM_LOCAL_CHANGE|ITEM_XNAME_FOLLOWS and the transferred member's name
    /// (hard_link_one(), hlink.c:244-248); itemize() writes the record
    /// (generator.c:625-634) and the sender copies it into the batch
    /// (sender.c:592-594).
    pub(crate) fn record_batch_hlink_follower(
        &mut self,
        carrier: usize,
        after: Option<usize>,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        let Some(member) = self.batch_hlink_member.take() else {
            return Ok(());
        };
        if !self.batch_itemizes() {
            return Ok(());
        }
        let Some((name, _)) = self.batch_entry_sort_data.get(carrier) else {
            return Ok(());
        };
        let Some(bytes) = hlink_follower_record(&member, name, self.batch_xattr_optim())? else {
            return Ok(());
        };
        self.submit_batch_pending()?;
        let mut out = Vec::new();
        if let Some(stream) = self.batch_stream.as_mut() {
            match after {
                Some(owner) => stream.order.record_after(owner, member.id, bytes, &mut out),
                None => {
                    let ndx = stream
                        .order
                        .ndx(member.id)
                        .expect("a linked member is placed");
                    stream
                        .hard_links
                        .tail
                        .push(crate::local_copy::batch_order::Emit::Record { ndx, bytes });
                }
            }
            stream.note_held(0);
        }
        self.write_batch_emits(out)
    }

    /// Writes the record of a member the walk reached after its group's
    /// data was carried: it is linked at its own place to `to`.
    ///
    /// upstream: generator.c:1980 hard_link_check() finds the group done and
    /// hlink.c:366 links the member there; hlink.c:244-248 itemizes it.
    pub(crate) fn record_batch_hlink_linked(
        &mut self,
        to: i32,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        let Some(member) = self.batch_hlink_member.take() else {
            return Ok(());
        };
        if !self.batch_itemizes() {
            return Ok(());
        }
        let Some(name) = self
            .batch_stream
            .as_ref()
            .and_then(|stream| stream.hard_links.ids.get(&to))
            .and_then(|&id| self.batch_entry_sort_data.get(id))
            .map(|(name, _)| name.clone())
        else {
            return Ok(());
        };
        match hlink_follower_record(&member, &name, self.batch_xattr_optim())? {
            Some(bytes) => self.stream_batch_record(self.batch_entry_index, bytes, None, false),
            None => Ok(()),
        }
    }

    /// Keeps the hardlink member just copied for a flat batch's records, by
    /// traversal index.
    pub(crate) fn keep_batch_hlink_member(&mut self, _group: Option<i32>) {
        if let Some(member) = self.batch_hlink_member.take() {
            self.batch_hlink_members.insert(member.id as i32, member);
        }
    }

    /// Names the walked entry again after linking waiting members.
    pub(crate) fn resume_batch_entry_index(&mut self, index: i32) {
        self.batch_entry_index = index;
    }

    /// Whether a linked member's xattr values stay out of its record.
    ///
    /// upstream: compat.c:767 - want_xattr_optim is protocol 31 and later
    /// without CF_AVOID_XATTR_OPTIM; sender.c:488-490 then skips them for an
    /// ITEM_XNAME_FOLLOWS|ITEM_LOCAL_CHANGE record.
    pub(crate) fn batch_xattr_optim(&self) -> bool {
        self.options.get_batch_writer().is_some_and(|writer| {
            let writer = writer.lock().expect("batch writer mutex poisoned");
            let config = writer.config();
            config.protocol_version >= 31
                && !config.compat_flags.is_some_and(|cf| {
                    protocol::CompatibilityFlags::from_bits(cf as u32)
                        .contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
                })
        })
    }

    /// Whether the batch carries itemize records: protocol 29 and later.
    ///
    /// upstream: generator.c:625 itemize()
    fn batch_itemizes(&self) -> bool {
        self.batch_hard_link_context()
            .is_some_and(|(protocol, _)| protocol >= 29)
    }

    /// Runs `copy` with the batch capture off, so the copy adds no record
    /// and no wire bytes: the member carries no data in the batch.
    ///
    /// upstream: generator.c:2255-2259 - a parked member is not transferred.
    pub(crate) fn without_batch_capture<R>(&mut self, copy: impl FnOnce(&mut Self) -> R) -> R {
        let buf = self.batch_delta_buf.take();
        let tally = self.wire_tally.take();
        let result = copy(self);
        self.batch_delta_buf = buf;
        self.wire_tally = tally;
        result
    }

    /// Builds the current record's data from `source` when the copy linked
    /// it to a member copied earlier, so no data was captured.
    ///
    /// The source must still be the file the walk listed: a changed or
    /// vanished one would give a record that disagrees with the destination,
    /// so it fails as a read error.
    ///
    /// upstream: sender.c:719-733 opens the file the generator asked for;
    /// sender.c:801-803 reports a short read as `read errors mapping`.
    pub(crate) fn record_batch_from_source(
        &mut self,
        source: &std::path::Path,
        listed: &std::fs::Metadata,
    ) -> Result<(), crate::local_copy::LocalCopyError> {
        if self.batch_delta_buf.is_none() {
            return Ok(());
        }
        let mapping_error = |kind: std::io::ErrorKind| {
            crate::local_copy::LocalCopyError::io(
                "read errors mapping",
                source.to_path_buf(),
                std::io::Error::from(kind),
            )
        };
        let file = std::fs::File::open(source).map_err(|e| {
            crate::local_copy::LocalCopyError::io(
                "open source for batch capture",
                source.to_path_buf(),
                e,
            )
        })?;
        let now = file.metadata().map_err(|e| {
            crate::local_copy::LocalCopyError::io(
                "open source for batch capture",
                source.to_path_buf(),
                e,
            )
        })?;
        if now.len() != listed.len() || now.modified().ok() != listed.modified().ok() {
            return Err(mapping_error(std::io::ErrorKind::InvalidData));
        }
        let size = listed.len();
        if self.capture_batch_literals(file, source, size)? != size {
            return Err(mapping_error(std::io::ErrorKind::UnexpectedEof));
        }
        self.finalize_batch_file_delta(source)
    }

    /// Fails when a hardlink group member is still waiting at the end of the
    /// walk: no member carried the group's data.
    fn check_batch_hlinks_carried(&self) -> Result<(), crate::local_copy::LocalCopyError> {
        let stranded = self
            .batch_stream
            .as_ref()
            .map_or(0, |stream| stream.hard_links.groups.waiting().count());
        if stranded == 0 {
            return Ok(());
        }
        Err(crate::local_copy::LocalCopyError::io(
            "write batch hard-link data",
            std::path::PathBuf::new(),
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{stranded} hard-link member(s) left without data"),
            ),
        ))
    }
}

/// The record of a hardlink member linked to the member named `carrier`:
/// iflags, then the name.
///
/// upstream: hlink.c:244-248 hard_link_one() - ITEM_LOCAL_CHANGE and
/// ITEM_XNAME_FOLLOWS; generator.c:616-621 adds ITEM_IS_NEW for a missing
/// name; generator.c:629-634 writes the shortint iflags and the vstring.
fn hlink_follower_record(
    member: &crate::local_copy::batch_order::Follower,
    carrier: &[u8],
    xattr_optim: bool,
) -> Result<Option<Vec<u8>>, crate::local_copy::LocalCopyError> {
    const ITEM_REPORT_XATTR: u16 = 1 << 8;
    const ITEM_XNAME_FOLLOWS: u16 = 1 << 12;
    const ITEM_IS_NEW: u16 = 1 << 13;
    const ITEM_LOCAL_CHANGE: u16 = 1 << 14;
    let mut iflags = ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS;
    let xname: &[u8] = if member.created {
        iflags |= ITEM_IS_NEW;
        carrier
    } else {
        iflags |= member.report;
        if member.uptodate { b"" } else { carrier }
    };
    if member.xattr {
        iflags |= ITEM_REPORT_XATTR;
    }
    // upstream: generator.c:625-627 - an itemize with an empty xname is
    // written only when a significant bit is set; ITEM_LOCAL_CHANGE and
    // ITEM_XNAME_FOLLOWS are not significant (rsync.h:226-227).
    if xname.is_empty() && iflags & !(ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS) == 0 {
        return Ok(None);
    }
    let mut bytes = iflags.to_le_bytes().to_vec();
    protocol::write_vstring(&mut bytes, xname).map_err(|e| {
        crate::local_copy::LocalCopyError::io(
            "write batch hard-link name",
            std::path::PathBuf::new(),
            e,
        )
    })?;
    // upstream: sender.c:488-490 sends the member's xattr request answer
    // unless want_xattr_optim skips it. The member shares its xattr list with
    // the transferred member, whose values went out first and left every item
    // XSTATE_DONE, so the answer is the bare end-of-list byte
    // (xattrs.c:651-697 send_xattr_request()).
    if member.xattr && !xattr_optim {
        bytes.push(0);
    }
    Ok(Some(bytes))
}

/// Maps a planner refusal to the batch writer's error.
fn batch_plan_error(e: protocol::flist::SubListPlanError) -> crate::local_copy::LocalCopyError {
    crate::local_copy::LocalCopyError::io(
        "write batch incremental file list",
        std::path::PathBuf::new(),
        std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()),
    )
}
