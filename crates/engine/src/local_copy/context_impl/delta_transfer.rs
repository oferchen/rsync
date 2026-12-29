/// How the delta basis relates to the file the writer produces. The one input
/// that decides both upstream flags the delta loop mirrors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeltaBasis {
    /// The writer builds a new file and the basis is a separate, unchanged
    /// file: a temp-file write, a renamed backup, or a fuzzy basis.
    Separate,
    /// The writer rewrites the basis itself in place: `--inplace`, or a
    /// `one_inplace` `--partial-dir` leaf.
    UpdatedInPlace,
    /// The writer rewrites the destination in place while the basis is the
    /// backup copy made of it beforehand: `--inplace --backup`, upstream's
    /// `FNAMECMP_BACKUP`.
    BackupOfInPlace,
    /// The writer builds a new file and the basis is a `--compare-dest`,
    /// `--copy-dest` or `--link-dest` file: upstream's
    /// `FNAMECMP_BASIS_DIR_LOW + j`.
    AltDest,
}

impl DeltaBasis {
    /// Whether the scan may only match blocks the writer has not yet
    /// overwritten, preferring a block at its own offset. upstream:
    /// sender.c:688-689 `updating_basis_file = ... || (inplace &&
    /// fnamecmp_type == FNAMECMP_FNAME)` - false for a backup basis.
    pub(crate) const fn updating_basis_file(self) -> bool {
        matches!(self, Self::UpdatedInPlace)
    }

    /// Whether the writer rewrites the destination in place, so a block already
    /// at its own offset is skipped rather than written and the file is
    /// truncated to its new length. upstream: receiver.c:1296-1298
    /// `updating_basis_or_equiv = one_inplace || (inplace && (fnamecmp == fname
    /// || fnamecmp_type == FNAMECMP_BACKUP))`.
    pub(crate) const fn writes_in_place(self) -> bool {
        matches!(self, Self::UpdatedInPlace | Self::BackupOfInPlace)
    }

    /// Opens the basis for reading.
    ///
    /// A basis in the destination tree is opened by its name below the pinned
    /// destination (receiver.c:1225-1230). An alternate-basis file is an
    /// operator path: its parents go through the ownership walk and its leaf is
    /// never followed, the same rules `basis_stat` applied when it was chosen
    /// (receiver.c:1231-1240, the "operator-supplied basis" arm).
    pub(crate) fn open(self, path: &Path) -> io::Result<fs::File> {
        match self {
            #[cfg(unix)]
            Self::AltDest => fast_io::operator_open_basis_read(path),
            _ => fast_io::destination_at::open_read(path),
        }
    }
}

/// Bundles the sparse-write toggle and rolling zero-run state for a single
/// call to `copy_matched_block`.
pub(super) struct SparseCopy<'state> {
    enabled: bool,
    state: &'state mut SparseWriteState,
}

/// Where a delta pass puts one literal run: the output file and the per-file
/// state a write to it updates.
pub(super) struct LiteralOutput<'a> {
    writer: &'a mut fs::File,
    destination: &'a Path,
    sparse: SparseCopy<'a>,
    /// Where an in-place writer has to seek to first; `None` when it already
    /// stands at the run's offset.
    seek_to: Option<u64>,
    /// The run's offset in the output.
    offset: u64,
    sums: &'a mut WholeFileSums,
    touched: &'a mut BlockTouchTracker,
}

/// The two whole-file sums that decide whether a delta pass verified.
///
/// upstream: the sender sums every byte of the file it sends (match.c:450-522
/// `sum_update()`), the receiver every byte it puts in the output
/// (receiver.c:495-728 `receive_data()`), and receiver.c:561 fails the file
/// when they differ. On a local copy literals are the source's own bytes, so
/// the sums differ only when a block the truncated strong sum matched holds
/// different basis bytes - upstream's false match.
///
/// The digests never leave the process, so their algorithm is unobservable;
/// XXH3-128 is the cheapest collision-resistant choice.
pub(super) struct WholeFileSums {
    sent: Xxh3_128,
    received: Xxh3_128,
}

impl WholeFileSums {
    fn new() -> Self {
        Self {
            sent: Xxh3_128::new(0),
            received: Xxh3_128::new(0),
        }
    }

    fn sent(&mut self, bytes: &[u8]) {
        self.sent.update(bytes);
    }

    fn received(&mut self, bytes: &[u8]) {
        self.received.update(bytes);
    }

    /// Sums the basis bytes a matched block leaves in the output.
    ///
    /// Needed where the block reaches the output without passing through a
    /// buffer: a reflinked extent, or an in-place block already at its offset.
    /// upstream reads them through its map for the same `sum_update()`.
    fn received_from_basis(
        &mut self,
        basis: &mut fs::File,
        offset: u64,
        len: usize,
        buffer: &mut [u8],
        destination: &Path,
    ) -> Result<(), LocalCopyError> {
        let read_error = |error| {
            LocalCopyError::io(
                "read existing destination",
                destination.to_path_buf(),
                error,
            )
        };
        basis.seek(SeekFrom::Start(offset)).map_err(read_error)?;
        let mut remaining = len;
        while remaining > 0 {
            let len = remaining.min(buffer.len());
            let chunk = &mut buffer[..len];
            basis.read_exact(chunk).map_err(read_error)?;
            self.received(chunk);
            remaining -= chunk.len();
        }
        Ok(())
    }

    /// Reports whether the output reproduces the source.
    fn agree(self) -> bool {
        self.sent.finalize() == self.received.finalize()
    }
}

/// Derives the `sum_head` describing the basis a delta body is matched against.
///
/// The three geometry fields are read straight off the index the matcher uses,
/// so the header a `--write-batch` records and the block indices its tokens
/// carry can only ever come from the same block layout.
///
/// upstream: `generator.c:sum_sizes_sqroot()` fills `struct sum_struct`, whose
/// four fields `io.c:write_sum_head()` serialises; `remainder` is the length of
/// the trailing short block, or 0 when the basis divides evenly.
fn batch_sum_head(index: &DeltaSignatureIndex) -> Result<protocol::wire::SumHead, LocalCopyError> {
    let reject = |detail: String| {
        LocalCopyError::io(
            "derive batch sum_head",
            std::path::PathBuf::new(),
            io::Error::new(io::ErrorKind::InvalidData, detail),
        )
    };
    let field = |value: usize, name: &str| {
        u32::try_from(value)
            .map_err(|_| reject(format!("basis {name} {value} exceeds the wire field")))
    };

    let count = field(index.block_count(), "block count")?;
    let blength = field(index.block_length(), "block length")?;
    let s2length = field(index.strong_length(), "strong sum length")?;
    let remainder = match count.checked_sub(1) {
        // upstream: the trailing block is short only when the basis does not
        // divide evenly, in which case `remainder` carries its real length.
        Some(last) => {
            let last_len = field(index.block(last as usize).len(), "trailing block length")?;
            if last_len == blength { 0 } else { last_len }
        }
        None => 0,
    };

    protocol::wire::SumHead::with_blocks(count, blength, s2length, remainder)
        .map_err(|error| reject(error.to_string()))
}

/// Consumes an in-place matched block that already sits at its destination
/// offset, advancing the writer past it.
///
/// Without `--sparse` there is nothing to do here: the caller advances
/// `output_position` and the next literal write seeks to it, which is upstream's
/// `flush_write_file` + `do_lseek` arm. With `--sparse` the block must still go
/// through the sparse processor so an interior zero run inside an
/// otherwise-matching block is punched into a hole instead of being seeked over
/// with the rest of the block - that is precisely what `--inplace --sparse`
/// relies on to keep a hole-y basis file sparse.
/// upstream: fileio.c:312-326 skip_matched() - `if (sparse_files > 0)
/// write_file(fd, 1 /*use_seek*/, offset, buf, len)`, else flush + lseek.
fn consume_matched_in_place(
    writer: &mut fs::File,
    sparse_state: &mut SparseWriteState,
    sparse: bool,
    matched_bytes: &[u8],
    destination: &Path,
) -> Result<(), LocalCopyError> {
    if !sparse {
        return Ok(());
    }
    // The writer already sits at this block's offset (the sparse processor is
    // what advances it), so no seek is needed - and seeking here would strand a
    // pending zero run carried over from the previous block.
    skip_matched_sparse(writer, sparse_state, matched_bytes, destination)?;
    Ok(())
}

/// Moves the in-place writer to `output_position` before a non-sparse write.
///
/// Only the dense path needs this: its matched-block fast path leaves the
/// writer behind. Under `--sparse` every byte goes through the sparse
/// processor, which leaves the writer at `output_position` minus its deferred
/// zero run and flushes that run from the current position. Seeking there
/// would start the run late and shift every following byte by its length.
///
/// upstream: receiver.c:606 `write_file()` issues no lseek between tokens;
/// fileio.c:88 `flush_sparse_hole()` flushes from the current position.
fn seek_inplace_writer(
    writer: &mut fs::File,
    output_position: u64,
    destination: &Path,
) -> Result<(), LocalCopyError> {
    writer
        .seek(SeekFrom::Start(output_position))
        .map(drop)
        .map_err(|error| {
            LocalCopyError::io("seek destination file", destination.to_path_buf(), error)
        })
}

impl CopyContext<'_> {
    /// Copies `source`'s content to `writer` by matching blocks against
    /// `index` and writing literal bytes for the unmatched runs in between.
    ///
    /// Handles inplace mode, sparse writing, compression, and batch delta
    /// capture. In inplace or sparse mode the destination is truncated to
    /// its final length once the loop completes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn copy_file_contents_with_delta(
        &mut self,
        reader: &mut fs::File,
        writer: &mut fs::File,
        buffer: &mut [u8],
        sparse: bool,
        source: &Path,
        destination: &Path,
        relative: &Path,
        index: &DeltaSignatureIndex,
        total_size: u64,
        initial_bytes: u64,
        preallocated_len: u64,
        start: Instant,
        basis: DeltaBasis,
    ) -> Result<FileCopyOutcome, LocalCopyError> {
        let mut sums = WholeFileSums::new();
        // upstream: receiver.c:receive_data() - the matched-block path mirrors
        // upstream's two-condition optimization. When `updating_basis_or_equiv
        // && offset == offset2` (inplace + basis at the same offset as where
        // we are writing), upstream calls skip_matched(), avoiding the copy.
        // Otherwise upstream calls write_file(fd, offset, map, len) to copy
        // the basis bytes to the writer at the current offset. We open a
        // read fd on the basis even in inplace mode so the copy fallback has
        // a source; the fast skip-path still fires for the common case.
        //
        // The scan's restriction and the writer's in-place handling are two
        // upstream flags, derived here from the one basis role. Under
        // `--inplace --backup` the basis is the backup copy: the scan matches
        // anywhere in it, while the writer still rewrites the destination in
        // place and skips blocks already at their own offset.
        let updating_basis_file = basis.updating_basis_file();
        let writes_in_place = basis.writes_in_place();

        // The batch body about to be written references blocks of this basis,
        // so the reserved sum_head must describe exactly this geometry.
        // upstream: match.c:match_sums() writes the sum_head it received from
        // the generator immediately before the tokens built against it.
        self.record_batch_delta_geometry(batch_sum_head(index)?);

        // On NTFS the sparse zero-run seeks below only deallocate blocks once
        // the handle is flagged sparse via FSCTL_SET_SPARSE. Elsewhere this is a
        // no-op (holes are implicit). Best-effort: a non-NTFS volume or a
        // refused control code falls back to a dense write, never an error.
        if sparse {
            let _ = fast_io::mark_file_sparse(writer);
        }

        // A local copy runs both roles in one process, so upstream prints both
        // role's DELTASUM lines. The generator half (basis geometry and the
        // per-chunk sums) is emitted where the signature is built
        // (`executor::file::comparison::build_delta_signature`); these are the
        // sender-half milestones for this file.
        // Order matches upstream's local run, which is a real sender talking to
        // a real receiver over a socketpair: sender.c:859-862, :867-868, then
        // match.c:491-492, then match.c:201-203, :220-223.
        matching::trace_deltasum::trace_send_files_mapped(&source.display(), total_size);
        matching::trace_deltasum::trace_calling_match_sums(&source.display());
        matching::trace_deltasum::trace_built_hash_table();
        matching::trace_deltasum::trace_hash_search_start(index.block_length(), total_size);
        matching::trace_deltasum::trace_hash_search_params(
            index.block_length(),
            total_size,
            index.block_count() as u64,
        );
        // upstream: receiver.c:541-544 - the receiver half maps the same basis.
        // Upstream prints this only once its receiver process reaches
        // `receive_data()`, i.e. AFTER the sender's counters; oc's fused loop
        // opens the basis here, before the scan, so this is the position at
        // which the statement is actually true.
        matching::trace_deltasum::trace_recv_mapped(&relative.display(), total_size);

        // upstream: match.c:142 - the `match at` line reports `n`, the gap since
        // the previous match, so this tracks the end of that match rather than
        // the write cursor.
        let mut last_match = 0u64;

        let mut destination_reader = Some(basis.open(destination).map_err(|error| {
            LocalCopyError::io(
                "read existing destination",
                destination.to_path_buf(),
                error,
            )
        })?);
        let mut total_bytes = 0u64;
        let mut literal_bytes = 0u64;
        // upstream: match.c:450 match_sums() zeroes the per-file counters
        // before scanning; the loop tallies confirmed matches inline, and
        // hash_hits/false_alarms come from replaying upstream's own hash table
        // while the `-vv` `total:` line (match.c:539 match_report()) reports
        // them.
        let mut replay = matching::trace_deltasum::counters_reported()
            .then(|| UpstreamHashTable::new(index, updating_basis_file));
        let mut file_matches = 0u64;
        // Accumulated where matches are produced, never derived from
        // `total_size - literal_bytes`. upstream: match.c:151 `matched()` is the
        // only place `stats.matched_data` grows, so a byte counts as matched
        // exactly when a block match emitted it - bytes that are neither
        // literal nor matched (the prefix an append skips over) count as
        // neither. upstream: match.c:485-486 sets `last_match = s->flength;
        // s->count = 0;` so append mode never reaches `matched()` at all.
        let mut matched_bytes = 0u64;
        let mut sparse_state = SparseWriteState::default();
        sparse_state.set_preallocated_len(preallocated_len);
        // Dense writes are credited here; under --sparse the sparse writer
        // credits its own data spans. In-place matched blocks that already sit
        // at their offset are never credited. upstream: receiver.c:515 resets
        // the tracker per file; fileio.c:269 counts each non-seek write_file().
        let mut touched = BlockTouchTracker::new();
        let mut window: VecDeque<u8> = VecDeque::with_capacity(index.block_length());
        let mut pending_literals = Vec::with_capacity(index.block_length());
        let mut scratch = Vec::with_capacity(index.block_length());
        let mut rolling = RollingChecksum::new();
        let mut outgoing: Option<u8> = None;
        let mut read_buffer = vec![0u8; buffer.len().max(index.block_length())];
        let mut buffer_len = 0usize;
        let mut buffer_pos = 0usize;
        // How many source bytes this loop may still read. upstream sizes its one
        // mover from the fstat of the OPENED handle - `do_fstat(fd, &st)`
        // (sender.c:790) feeding `map_file(fd, st.st_size, ...)` (sender.c:852)
        // - so a tail appended after that stat is never mapped and never sent.
        //
        // `total_bytes` cannot serve as the counter here: it tallies bytes
        // *emitted*, and the rolling window holds up to a block that has been
        // read but not yet emitted, so it lags the reader. Count what the reader
        // consumed instead.
        let expected_remaining = total_size.saturating_sub(initial_bytes);
        let scan_end = matching::literal_scan_end(index, expected_remaining);
        let mut source_bytes_read = 0u64;
        // Inplace mode seeks to this position before each literal write.
        let mut output_position = 0u64;
        let block_len = index.block_length();
        let mut consecutive_false_offsets = 0u32;
        let mut want_i: Option<usize> = (index.block_count() > 0).then_some(0);
        let mut same_offset = if updating_basis_file {
            vec![false; index.block_count()]
        } else {
            Vec::new()
        };
        // Chain entries upstream unlinked for the rest of this file under
        // `--inplace`; see `DeltaSignatureIndex::find_match_inplace`.
        let mut unlinked = same_offset.clone();
        // 256KB interval - smaller than regular copy since delta is more
        // CPU-intensive, but still amortizes clock_gettime syscalls.
        const TIMEOUT_CHECK_INTERVAL: usize = 256 * 1024;
        let mut bytes_since_timeout_check: usize = 0;

        loop {
            self.check_shutdown()?;
            if bytes_since_timeout_check >= TIMEOUT_CHECK_INTERVAL {
                self.enforce_timeout()?;
                bytes_since_timeout_check = 0;
            }
            if buffer_pos == buffer_len {
                // Stop at the length the transfer was sized from rather than at
                // whatever EOF the source now presents. Clamping the read itself
                // - not just breaking between chunks - is what bounds a source
                // that grew: the read buffer is larger than one block, so an
                // unclamped final read pulls in the whole appended tail before
                // any loop guard could look at it. The dense and sparse loops
                // carry the same `min(remaining)` clamp, and the kernel tier
                // takes the bound as an explicit length argument.
                let remaining = expected_remaining.saturating_sub(source_bytes_read);
                if remaining == 0 {
                    break;
                }
                let chunk_len = read_buffer
                    .len()
                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                buffer_len = reader
                    .read(&mut read_buffer[..chunk_len])
                    .map_err(|error| LocalCopyError::io("copy file", source, error))?;
                buffer_pos = 0;
                if buffer_len == 0 {
                    break;
                }
                source_bytes_read = source_bytes_read.saturating_add(buffer_len as u64);
                sums.sent(&read_buffer[..buffer_len]);
            }

            let byte = read_buffer[buffer_pos];
            buffer_pos += 1;
            bytes_since_timeout_check += 1;

            window.push_back(byte);
            if let Some(outgoing_byte) = outgoing.take() {
                debug_assert!(window.len() <= index.block_length());
                rolling.roll_many(&[outgoing_byte], &[byte]).map_err(|_| {
                    LocalCopyError::invalid_argument(LocalCopyArgumentError::UnsupportedFileType)
                })?;
            } else {
                rolling.update(&[byte]);
            }

            if window.len() < index.block_length() {
                continue;
            }

            let mut digest = rolling.digest();
            // upstream: match.c:233-236 - the per-offset rolling sum.
            let mut scan_offset = total_bytes.saturating_add(pending_literals.len() as u64);
            matching::trace_deltasum::trace_scan_offset(scan_offset, digest.sum2(), digest.sum1());
            if let Some(replay) = replay.as_mut() {
                let (front, back) = window.as_slices();
                replay.probe_window(index, digest, scan_offset, front, back);
            }
            let inplace_ok = |idx: usize| -> bool {
                !updating_basis_file
                    || (index.block(idx).index() * block_len as u64) >= scan_offset
                    || same_offset.get(idx).copied().unwrap_or(false)
            };
            let hint_matches = |hint: usize| {
                let (front, back) = window.as_slices();
                inplace_ok(hint) && index.check_block_match_slices(hint, digest, front, back)
            };
            let (mut matched_block, had_weak_candidate, hint) = if updating_basis_file {
                let (front, back) = window.as_slices();
                let (chain, weak) = index.find_match_inplace(
                    digest,
                    front,
                    back,
                    scan_offset,
                    &same_offset,
                    &mut unlinked,
                );
                // upstream: match.c:357-364 - `want_i` only overrides a match
                // the chain found.
                let hint = chain.and(want_i).filter(|&hint| hint_matches(hint));
                (hint.or(chain), weak, hint)
            } else {
                let hint = want_i.filter(|&hint| hint_matches(hint));
                let (matched, weak) = match hint {
                    Some(hint) => (Some(hint), true),
                    None => index.find_match_window_with(digest, &window, inplace_ok),
                };
                (matched, weak, hint)
            };
            // upstream: match.c:309-353 - under --inplace the block at the
            // match's own offset wins, and an all-zero window off a boundary
            // is realigned onto the next boundary's matching block.
            if updating_basis_file && matched_block.is_some() {
                let (front, back) = window.as_slices();
                match index.inplace_alignment(scan_offset, digest, front, back) {
                    matching::InplaceAlignment::Keep => {}
                    matching::InplaceAlignment::Aligned(block) => matched_block = Some(block),
                    matching::InplaceAlignment::Realign { block, skip } => {
                        // upstream: match.c:319 `aligned_offset + l <= len` -
                        // peek the bytes past the window without consuming them.
                        if buffer_len - buffer_pos < skip {
                            read_buffer.copy_within(buffer_pos..buffer_len, 0);
                            buffer_len -= buffer_pos;
                            buffer_pos = 0;
                            while buffer_len < skip {
                                let remaining =
                                    expected_remaining.saturating_sub(source_bytes_read);
                                if remaining == 0 {
                                    break;
                                }
                                let chunk_len = (read_buffer.len() - buffer_len)
                                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                                let read = reader
                                    .read(&mut read_buffer[buffer_len..buffer_len + chunk_len])
                                    .map_err(|error| {
                                        LocalCopyError::io("copy file", source, error)
                                    })?;
                                if read == 0 {
                                    break;
                                }
                                source_bytes_read = source_bytes_read.saturating_add(read as u64);
                                sums.sent(&read_buffer[buffer_len..buffer_len + read]);
                                buffer_len += read;
                            }
                        }
                        if buffer_len - buffer_pos >= skip {
                            let mut shifted: Vec<u8> = window.iter().skip(skip).copied().collect();
                            shifted.extend_from_slice(&read_buffer[buffer_pos..buffer_pos + skip]);
                            let mut probe = RollingChecksum::new();
                            probe.update(&shifted);
                            let shifted_digest = probe.digest();
                            if index.check_block_match_slices(block, shifted_digest, &shifted, &[])
                            {
                                pending_literals.extend(window.drain(..skip));
                                window.extend(shifted[shifted.len() - skip..].iter().copied());
                                buffer_pos += skip;
                                bytes_since_timeout_check += skip;
                                rolling = probe;
                                digest = shifted_digest;
                                scan_offset += skip as u64;
                                matched_block = Some(block);
                            } else {
                                // upstream: match.c:321-326 moved `i` to the
                                // boundary block; `check_want_i` may prefer the hint.
                                matched_block = Some(hint.unwrap_or(block));
                            }
                        }
                    }
                }
            }
            if let Some(block_index) = matched_block {
                consecutive_false_offsets = 0;
                want_i = (block_index + 1 < index.block_count()).then_some(block_index + 1);
                file_matches = file_matches.saturating_add(1);
                if !same_offset.is_empty()
                    && index.block(block_index).index() * block_len as u64 == scan_offset
                {
                    same_offset[block_index] = true;
                }
                if let Some(replay) = replay.as_mut() {
                    replay.mark_same_offset(block_index, scan_offset);
                }
                // upstream: match.c:290-294 then :140-145
                matching::trace_deltasum::trace_potential_match(
                    scan_offset,
                    block_index as u64,
                    digest.value(),
                );
                matching::trace_deltasum::trace_match(
                    scan_offset,
                    last_match,
                    index.block(block_index).index(),
                    index.block(block_index).len(),
                    scan_offset.saturating_sub(last_match),
                );
                last_match = scan_offset + index.block(block_index).len() as u64;
                if !pending_literals.is_empty() {
                    let sent = self.flush_literal_run(
                        &pending_literals,
                        LiteralOutput {
                            writer: &mut *writer,
                            destination,
                            sparse: SparseCopy {
                                enabled: sparse,
                                state: &mut sparse_state,
                            },
                            seek_to: (writes_in_place && !sparse).then_some(output_position),
                            offset: total_bytes,
                            sums: &mut sums,
                            touched: &mut touched,
                        },
                    )?;
                    literal_bytes = literal_bytes.saturating_add(sent);
                    total_bytes = total_bytes.saturating_add(sent);
                    output_position = output_position.saturating_add(sent);
                    let progressed = initial_bytes.saturating_add(total_bytes);
                    self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
                    pending_literals.clear();
                }

                if writes_in_place {
                    scratch.clear();
                    let (front, back) = window.as_slices();
                    scratch.extend_from_slice(front);
                    scratch.extend_from_slice(back);
                }
                let block = index.block(block_index);
                let block_len = block.len();
                let matched = MatchedBlock::new(block, index.block_length());
                let basis_offset = matched.offset();

                // upstream: receiver.c:652-657 - the receiver half reports
                // every matched block it applies: the basis offset it reads
                // from, the output offset it lands at, and ` (seek)` when the
                // in-place fast path means the bytes are already correct. The
                // local loop performs exactly this copy, so the line is a
                // statement about work it really does.
                matching::trace_deltasum::trace_recv_chunk(
                    block.index(),
                    block_len,
                    basis_offset,
                    total_bytes,
                    writes_in_place && basis_offset == output_position,
                );

                // upstream: receiver.c:667-672. The skip-fast-path only fires
                // when basis offset == output position. For any other matched
                // block (re-ordered content, inserted prefix, ...) copy the
                // basis bytes to the current write offset just like upstream
                // does when `offset != offset2`. Without this fallback the
                // writer keeps stale basis bytes at the new position and the
                // final ftruncate clips the file off at the wrong length.
                if writes_in_place && basis_offset == output_position {
                    sums.received_from_basis(
                        destination_reader
                            .as_mut()
                            .expect("destination reader is always open"),
                        basis_offset,
                        block_len,
                        buffer,
                        destination,
                    )?;
                    consume_matched_in_place(
                        writer,
                        &mut sparse_state,
                        sparse,
                        &scratch[..block_len],
                        destination,
                    )?;
                    // The skipped bytes are already correct here, but the sender still
                    // sent this match, so the batch and the byte tally record it.
                    // upstream: match.c:matched() sends every match token; the receiver's
                    // skip_matched() (receiver.c:668) is local to the receiving side.
                    self.write_batch_block_match_token(
                        matched.descriptor().index() as u32,
                        &scratch[..block_len],
                        destination,
                    )?;
                    output_position = output_position.saturating_add(block_len as u64);
                } else if writes_in_place {
                    // Inplace + basis == destination: reading basis at a
                    // back-references offset can race with prior writes that
                    // already overwrote that region. The matched window is
                    // bit-equivalent to the basis block (both rolling and
                    // strong checksums confirmed), so write the verified
                    // source bytes directly rather than re-reading from the
                    // (potentially overwritten) destination basis.
                    if !sparse {
                        seek_inplace_writer(writer, output_position, destination)?;
                    }
                    let matched_bytes = &scratch[..block_len];
                    // These source bytes, not the basis block, are what lands in the
                    // output, so they are what the receiving sum covers.
                    sums.received(matched_bytes);
                    if sparse {
                        let _ = write_sparse_chunk(
                            writer,
                            &mut sparse_state,
                            matched_bytes,
                            destination,
                        )?;
                    } else {
                        writer.write_all(matched_bytes).map_err(|error| {
                            LocalCopyError::destination_write("copy file", destination, error)
                        })?;
                        touched.record(total_bytes, block_len as u64);
                    }
                    self.write_batch_block_match_token(
                        matched.descriptor().index() as u32,
                        matched_bytes,
                        destination,
                    )?;
                    output_position = output_position.saturating_add(block_len as u64);
                } else {
                    self.copy_matched_block(
                        destination_reader
                            .as_mut()
                            .expect("destination reader is always open"),
                        writer,
                        buffer,
                        destination,
                        matched,
                        SparseCopy {
                            enabled: sparse,
                            state: &mut sparse_state,
                        },
                        &mut sums,
                    )?;
                    if !sparse {
                        touched.record(total_bytes, block_len as u64);
                    }
                }

                total_bytes = total_bytes.saturating_add(block_len as u64);
                matched_bytes = matched_bytes.saturating_add(block_len as u64);
                let progressed = initial_bytes.saturating_add(total_bytes);
                self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
                window.clear();
                rolling.reset();
                outgoing = None;
                continue;
            }

            if !had_weak_candidate {
                consecutive_false_offsets = 0;
            } else {
                consecutive_false_offsets += 1;
                if consecutive_false_offsets >= 4 && block_len > 1 {
                    // upstream 3.5.2 CVE-2026-119741: bound strong-checksum
                    // work on consecutive weak collisions by skipping
                    //  bytes as literals.
                    for _ in 0..(block_len - 1) {
                        if let Some(front) = window.pop_front() {
                            pending_literals.push(front);
                        }
                    }
                    let need = block_len - 1;
                    let mut filled = 0usize;
                    while filled < need {
                        if buffer_pos == buffer_len {
                            let remaining = expected_remaining.saturating_sub(source_bytes_read);
                            if remaining == 0 {
                                break;
                            }
                            let chunk_len = read_buffer
                                .len()
                                .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                            buffer_len = reader
                                .read(&mut read_buffer[..chunk_len])
                                .map_err(|error| LocalCopyError::io("copy file", source, error))?;
                            buffer_pos = 0;
                            if buffer_len == 0 {
                                break;
                            }
                            source_bytes_read = source_bytes_read.saturating_add(buffer_len as u64);
                            sums.sent(&read_buffer[..buffer_len]);
                        }
                        let take = (buffer_len - buffer_pos).min(need - filled);
                        window.extend(&read_buffer[buffer_pos..buffer_pos + take]);
                        filled += take;
                        buffer_pos += take;
                        bytes_since_timeout_check += take;
                    }
                    rolling.reset();
                    let (s1, s2) = window.as_slices();
                    rolling.update(s1);
                    if !s2.is_empty() {
                        rolling.update(s2);
                    }
                    consecutive_false_offsets = 3;
                }
            }

            // The run so far goes out before the window moves on, so an
            // unmatched part of any length is copied in pieces: it never sits
            // in memory as a whole, and `--bwlimit` pauses between the pieces.
            // upstream: match.c hash_search(), once per offset.
            let ready = matching::early_literal_flush(
                pending_literals.len(),
                block_len,
                total_bytes.saturating_add(pending_literals.len() as u64),
                scan_end,
            );
            if ready > 0 {
                let sent = self.flush_literal_run(
                    &pending_literals[..ready],
                    LiteralOutput {
                        writer: &mut *writer,
                        destination,
                        sparse: SparseCopy {
                            enabled: sparse,
                            state: &mut sparse_state,
                        },
                        seek_to: (writes_in_place && !sparse).then_some(output_position),
                        offset: total_bytes,
                        sums: &mut sums,
                        touched: &mut touched,
                    },
                )?;
                literal_bytes = literal_bytes.saturating_add(sent);
                total_bytes = total_bytes.saturating_add(sent);
                output_position = output_position.saturating_add(sent);
                // upstream: match.c matched() - `last_match = offset`.
                last_match = total_bytes;
                pending_literals.drain(..ready);
                let progressed = initial_bytes.saturating_add(total_bytes);
                self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
            }

            if let Some(front) = window.pop_front() {
                pending_literals.push(front);
                outgoing = Some(front);
            }
        }

        // EOF tail match against the basis's short final block.
        //
        // Upstream reaches this block by shrinking the rolling window: once
        // `offset + k >= len` there is no next byte to add, so `more` is false
        // and `k` decrements on every step (`match.c:409`, `match.c:419`). Its
        // scan runs to `end = len + 1 - s->sums[s->count-1].len`
        // (`match.c:218`) - bounded by the LAST block's length, not by
        // `blength` - so the window keeps narrowing until it is exactly as long
        // as that final short block. Only then does the candidate pass
        // `l = MIN(blength, len-offset); if (l != s->sums[i].len) continue;`
        // (`match.c:267-278`), because a short block is the only one whose
        // recorded length is below `blength`.
        //
        // Probing whatever the loop happened to leave behind fails twice over.
        //
        // First, the length. Each failed full-window probe pops one byte, so at
        // EOF the window normally holds `block_length - 1` bytes, and
        // `find_tail_match` rejects every candidate on `block.len() != tail_len`
        // - the same length-equality rule as upstream. Only a basis whose final
        // block happens to be exactly `block_length - 1` could even reach the
        // strong-sum comparison.
        //
        // Second, the digest. `outgoing` is recorded when a byte is popped but
        // the rolling sum is not corrected until the *next* push rolls it out,
        // so after the final pop the digest still covers the popped byte. At EOF
        // there is no next push, leaving the digest describing `block_length`
        // bytes while the window holds one fewer. Even the coincidental
        // length match above would fail on sum1/sum2.
        //
        // So drain to the basis's final block length EXPLICITLY and recompute
        // the sum over exactly those bytes. That is upstream's shrinking window
        // expressed as a single probe at the one width that can match, instead
        // of re-probing at every intermediate width.
        //
        // What hid all of this: the window lands on the final block's length,
        // with a digest that happens to agree, only when a match `clear()`ed it
        // with exactly that many bytes left - an identical source, where every
        // full block matches. A fixture built that way passes either way.
        // The window left here was never probed; upstream probes it, shrinking
        // byte by byte (match.c:417-419).
        if let Some(replay) = replay.as_mut() {
            let halves: [&[u8]; 2] = window.as_slices().into();
            let tail_offset = total_bytes.saturating_add(pending_literals.len() as u64);
            replay.probe_shrinking_tail(index, &halves.concat(), tail_offset);
        }
        let short_tail_len = index
            .block_count()
            .checked_sub(1)
            .map(|last| index.block(last).len())
            .filter(|&len| len > 0 && len < index.block_length());
        let tail_matched_block = match short_tail_len {
            // A basis whose length is an exact multiple of the block length has
            // no short final block, so upstream has nothing extra to offer and
            // this is a clean no-op.
            None => None,
            Some(tail_len) => {
                while window.len() > tail_len {
                    if let Some(front) = window.pop_front() {
                        pending_literals.push(front);
                    }
                }
                // A source shorter than the final basis block never reaches the
                // probe: upstream's `end` would be non-positive and its scan
                // would not run either.
                if window.len() == tail_len {
                    // Recompute rather than adjust: the digest carried out of
                    // the loop covers neither the pre-drain window nor the
                    // post-drain one (see the stale-`outgoing` note above), so
                    // there is no increment that would repair it.
                    rolling.reset();
                    let (first, second) = window.as_slices();
                    rolling.update(first);
                    if !second.is_empty() {
                        rolling.update(second);
                    }
                    // upstream: match.c:259-266 - under --inplace a block the
                    // scan has passed is out of the chain unless it was matched
                    // at its own offset; the short final block is no exception.
                    let tail_offset = total_bytes.saturating_add(pending_literals.len() as u64);
                    index
                        .find_tail_match_window(rolling.digest(), &window, &mut scratch)
                        .filter(|&idx| {
                            !updating_basis_file
                                || (!unlinked[idx]
                                    && (index.block(idx).index() * block_len as u64 >= tail_offset
                                        || same_offset[idx]))
                        })
                } else {
                    None
                }
            }
        };
        if let Some(block_index) = tail_matched_block {
            // A matched trailing partial block is one confirmed match.
            file_matches = file_matches.saturating_add(1);
            // upstream: match.c:290-294 then :140-145 - the short final block is
            // reported like any other match, with its own shorter length. Its
            // source offset is the scan cursor: everything before it has either
            // been emitted or is sitting in `pending_literals`.
            {
                let tail_offset = total_bytes.saturating_add(pending_literals.len() as u64);
                let tail_block = index.block(block_index);
                matching::trace_deltasum::trace_potential_match(
                    tail_offset,
                    block_index as u64,
                    rolling.digest().value(),
                );
                matching::trace_deltasum::trace_match(
                    tail_offset,
                    last_match,
                    tail_block.index(),
                    tail_block.len(),
                    tail_offset.saturating_sub(last_match),
                );
                // The tail block is the last match the scan can make, so nothing
                // reads this again; assigned so the invariant "last_match is the
                // end of the most recent match" holds at every exit.
                let _ = last_match;
            }
            if !pending_literals.is_empty() {
                let sent = self.flush_literal_run(
                    &pending_literals,
                    LiteralOutput {
                        writer: &mut *writer,
                        destination,
                        sparse: SparseCopy {
                            enabled: sparse,
                            state: &mut sparse_state,
                        },
                        seek_to: (writes_in_place && !sparse).then_some(output_position),
                        offset: total_bytes,
                        sums: &mut sums,
                        touched: &mut touched,
                    },
                )?;
                literal_bytes = literal_bytes.saturating_add(sent);
                total_bytes = total_bytes.saturating_add(sent);
                output_position = output_position.saturating_add(sent);
                pending_literals.clear();
            }

            let block = index.block(block_index);
            let block_len = block.len();
            let matched = MatchedBlock::new(block, index.block_length());
            let basis_offset = matched.offset();

            // upstream: receiver.c:652-657 - as in the main loop, the applied
            // short final block is reported with its true length.
            matching::trace_deltasum::trace_recv_chunk(
                block.index(),
                block_len,
                basis_offset,
                total_bytes,
                writes_in_place && basis_offset == output_position,
            );

            if writes_in_place && basis_offset == output_position {
                sums.received_from_basis(
                    destination_reader
                        .as_mut()
                        .expect("destination reader is always open"),
                    basis_offset,
                    block_len,
                    buffer,
                    destination,
                )?;
                consume_matched_in_place(
                    writer,
                    &mut sparse_state,
                    sparse,
                    &scratch[..block_len],
                    destination,
                )?;
                // The skipped bytes are already correct here, but the sender still
                // sent this match, so the batch and the byte tally record it.
                // upstream: match.c:matched() sends every match token; the receiver's
                // skip_matched() (receiver.c:668) is local to the receiving side.
                self.write_batch_block_match_token(
                    matched.descriptor().index() as u32,
                    &scratch[..block_len],
                    destination,
                )?;
                output_position = output_position.saturating_add(block_len as u64);
            } else if writes_in_place {
                if !sparse {
                    seek_inplace_writer(writer, output_position, destination)?;
                }
                let matched_bytes = &scratch[..block_len];
                // These source bytes, not the basis block, are what lands in the
                // output, so they are what the receiving sum covers.
                sums.received(matched_bytes);
                if sparse {
                    let _ =
                        write_sparse_chunk(writer, &mut sparse_state, matched_bytes, destination)?;
                } else {
                    writer.write_all(matched_bytes).map_err(|error| {
                        LocalCopyError::destination_write("copy file", destination, error)
                    })?;
                    touched.record(total_bytes, block_len as u64);
                }
                self.write_batch_block_match_token(
                    matched.descriptor().index() as u32,
                    matched_bytes,
                    destination,
                )?;
                output_position = output_position.saturating_add(block_len as u64);
            } else {
                self.copy_matched_block(
                    destination_reader
                        .as_mut()
                        .expect("destination reader is always open"),
                    writer,
                    buffer,
                    destination,
                    matched,
                    SparseCopy {
                        enabled: sparse,
                        state: &mut sparse_state,
                    },
                    &mut sums,
                )?;
                if !sparse {
                    touched.record(total_bytes, block_len as u64);
                }
            }

            total_bytes = total_bytes.saturating_add(block_len as u64);
            matched_bytes = matched_bytes.saturating_add(block_len as u64);
            let progressed = initial_bytes.saturating_add(total_bytes);
            self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
            window.clear();
        } else {
            while let Some(byte) = window.pop_front() {
                pending_literals.push(byte);
            }
        }

        if !pending_literals.is_empty() {
            let sent = self.flush_literal_run(
                &pending_literals,
                LiteralOutput {
                    writer: &mut *writer,
                    destination,
                    sparse: SparseCopy {
                        enabled: sparse,
                        state: &mut sparse_state,
                    },
                    seek_to: (writes_in_place && !sparse).then_some(output_position),
                    offset: total_bytes,
                    sums: &mut sums,
                    touched: &mut touched,
                },
            )?;
            literal_bytes = literal_bytes.saturating_add(sent);
            total_bytes = total_bytes.saturating_add(sent);
            output_position = output_position.saturating_add(sent);
            let progressed = initial_bytes.saturating_add(total_bytes);
            self.notify_progress(relative, Some(total_size), progressed, start.elapsed());
        }

        if sparse {
            // upstream: fileio.c:sparse_end() flushes the trailing zero run then
            // ftruncates to the file's true size. In inplace mode matched blocks
            // are skipped without advancing the writer, so the final length is
            // the delta loop's output_position rather than the sparse writer's
            // stream position; a fresh sparse copy uses the flushed logical end.
            let sparse_end = sparse_state.finish(writer, destination)?;
            let final_position = if writes_in_place {
                output_position
            } else {
                sparse_end
            };
            set_output_length(writer, final_position).map_err(|error| {
                LocalCopyError::io(
                    "truncate destination file",
                    destination.to_path_buf(),
                    error,
                )
            })?;
            self.register_progress();
        } else if writes_in_place {
            // Truncate to the final output size in case the new file is
            // smaller than the old one.
            set_output_length(writer, output_position).map_err(|error| {
                LocalCopyError::io(
                    "truncate destination file",
                    destination.to_path_buf(),
                    error,
                )
            })?;
        }

        // The loop stops at whatever EOF the source presented, so a source that
        // shrank after it was sized leaves `total_bytes` below the length this
        // transfer was sized from. That is upstream's `map_ptr()` read returning
        // 0 with the window unfilled (fileio.c:525-531), which `unmap_file()`
        // hands back as `ENODATA` and the sender reports as one
        // `read errors mapping %s` line plus `io_error |= IOERR_GENERAL`
        // (sender.c:886-894) - `RERR_PARTIAL` (23) at the end of the run.
        //
        // Upstream has a single mover for every transfer, so the diagnosis is
        // unconditional there. Here it is the fourth content path to need the
        // call: the kernel tier, the dense loop and the sparse loop already make
        // it. Without it a `--no-whole-file` copy over a destination that
        // already exists - the one input that routes here - wrote a short file,
        // printed nothing and exited 0.
        self.note_short_source_read(
            source,
            total_bytes,
            total_size.saturating_sub(initial_bytes),
        );

        // upstream: match.c:496-497, :527-530 - the scan-complete marker and the
        // per-file counters. The local loop writes the reconstructed file
        // directly, so it never computes or transfers a whole-file checksum:
        // upstream's `sending file_sum` (match.c:524) and `got file_sum`
        // (receiver.c:723) have no analogue here and are deliberately absent
        // rather than faked.
        matching::trace_deltasum::trace_done_hash_search();
        let probe = replay.as_ref().map_or_default(UpstreamHashTable::counters);
        matching::trace_deltasum::trace_match_counters(
            probe.false_alarms,
            probe.hash_hits,
            file_matches,
        );

        // upstream: match.c:533-535 folds the per-file counters into the run
        // totals after match_sums() returns; do the same so the end-of-run
        // `-vv` `total:` line reports cumulative figures.
        self.summary.record_delta_probe(file_matches, probe);

        let outcome = FileCopyOutcome::new(literal_bytes, matched_bytes, None);
        let touched_blocks = if sparse {
            sparse_state.touched_blocks()
        } else {
            touched.total()
        };

        Ok(outcome
            .with_touched_blocks(touched_blocks)
            .with_verification_failed(!sums.agree()))
    }

    /// Writes one literal (unmatched) run to the output, applying sparse
    /// zero-run detection, compression, and bandwidth-limiter accounting.
    ///
    /// Captures the run as a batch delta literal token when batch mode is
    /// active. Returns the run's length.
    fn flush_literal_run(
        &mut self,
        run: &[u8],
        out: LiteralOutput<'_>,
    ) -> Result<u64, LocalCopyError> {
        let LiteralOutput {
            writer,
            destination,
            sparse,
            seek_to,
            offset,
            sums,
            touched,
        } = out;
        self.enforce_timeout()?;
        self.note_literal();
        if let Some(position) = seek_to {
            seek_inplace_writer(writer, position, destination)?;
        }
        sums.received(run);

        // upstream: receiver.c:595-598 - a local transfer runs a real receiver
        // over a socketpair, so it reports every literal run it applies. This
        // fused loop writes the same run at the same output offset, so it is the
        // one place the local path can say it honestly.
        matching::trace_deltasum::trace_data_recv(run.len(), offset);

        // Capture LITERAL operation to the batch delta buffer if active.
        // upstream: token.c:simple_send_token() - literals are written as
        // write_int(length) + raw bytes, chunked to CHUNK_SIZE (32KB); under
        // -z the batch tee records send_deflated_token()'s framing instead.
        let wire_bytes = self.write_batch_literal_token(run, destination)?;

        if sparse.enabled {
            let _ = write_sparse_chunk(writer, sparse.state, run, destination)?;
        } else {
            writer.write_all(run).map_err(|error| {
                LocalCopyError::destination_write("copy file", destination, error)
            })?;
            touched.record(offset, run.len() as u64);
        }

        self.register_limiter_bytes(wire_bytes)?;

        Ok(run.len() as u64)
    }

    /// Records a block-match token to the batch delta stream, if active.
    ///
    /// Mirrors upstream `token.c:simple_send_token()` which encodes a block
    /// reference as `write_int(-(token+1))`. Under `-z` the compressed encoder
    /// additionally needs the matched bytes: `token.c:475-510` feeds them into
    /// the deflate history so the receiver's dictionary stays in sync, so the
    /// block is read back from `existing` (the basis) for that call only.
    fn capture_batch_block_match(
        &mut self,
        existing: &mut fs::File,
        matched: &MatchedBlock<'_>,
        destination: &Path,
    ) -> Result<(), LocalCopyError> {
        let block_index = matched.descriptor().index() as u32;
        if self.batch_delta_buf.is_none() {
            return self.emit_block_match_token(block_index, None, destination);
        }

        // The token references a basis block by index, so the sum_head this
        // file reserved must already describe that block. Anything else is the
        // stream upstream aborts on at receiver.c:614-616.
        self.check_batch_block_index(block_index)?;

        let mut see_data = Vec::new();
        if self.token_stream.is_some() {
            see_data.resize(matched.descriptor().len(), 0);
            let basis_err = |e: io::Error| {
                LocalCopyError::io(
                    "read basis block for batch token history",
                    destination.to_path_buf(),
                    e,
                )
            };
            existing
                .seek(SeekFrom::Start(matched.offset()))
                .map_err(basis_err)?;
            existing.read_exact(&mut see_data).map_err(basis_err)?;
        }

        self.write_batch_block_match_token(block_index, &see_data, destination)
    }

    /// Copies a matched basis block from `existing` to `writer` at the
    /// block's output position.
    ///
    /// Prefers a same-filesystem reflink clone (REFLINK-3/4) over the
    /// byte-copy loop when available and not writing sparsely.
    pub(super) fn copy_matched_block(
        &mut self,
        existing: &mut fs::File,
        writer: &mut fs::File,
        buffer: &mut [u8],
        destination: &Path,
        matched: MatchedBlock<'_>,
        sparse: SparseCopy<'_>,
        sums: &mut WholeFileSums,
    ) -> Result<(), LocalCopyError> {
        let offset = matched.offset();
        let block_length = matched.descriptor().len();

        self.capture_batch_block_match(existing, &matched, destination)?;

        // REFLINK-3/4: attempt a same-filesystem FICLONERANGE reflink before
        // falling back to the read+write copy loop. On a CoW filesystem this
        // shares the basis extents into the destination with zero data copied.
        // Skipped for sparse output (the reflink cannot reproduce the sparse
        // writer's hole layout) and when `--no-cow` disables reflink. When the
        // clone is unavailable (cross-fs, unaligned, unsupported fs) the helper
        // reports `false` and we fall through to the byte copy. Byte-identical
        // output either way - this is a local-only acceleration with no wire
        // impact.
        if !sparse.enabled
            && self.try_reflink_matched_block(
                existing,
                writer,
                offset,
                block_length,
                destination,
            )?
        {
            return sums.received_from_basis(existing, offset, block_length, buffer, destination);
        }

        existing.seek(SeekFrom::Start(offset)).map_err(|error| {
            LocalCopyError::io(
                "read existing destination",
                destination.to_path_buf(),
                error,
            )
        })?;

        let mut remaining = block_length;
        while remaining > 0 {
            self.enforce_timeout()?;
            let chunk_len = remaining.min(buffer.len());
            let read = existing.read(&mut buffer[..chunk_len]).map_err(|error| {
                LocalCopyError::io(
                    "read existing destination",
                    destination.to_path_buf(),
                    error,
                )
            })?;
            if read == 0 {
                let eof = io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading existing block",
                );
                return Err(LocalCopyError::io(
                    "read existing destination",
                    destination.to_path_buf(),
                    eof,
                ));
            }

            sums.received(&buffer[..read]);
            if sparse.enabled {
                let _ = write_sparse_chunk(writer, sparse.state, &buffer[..read], destination)?;
            } else {
                writer.write_all(&buffer[..read]).map_err(|error| {
                    LocalCopyError::destination_write("copy file", destination, error)
                })?;
            }

            remaining -= read;
        }

        Ok(())
    }

    /// Attempts to reflink `existing[offset..offset+len]` into the writer at
    /// its current position via Linux `FICLONERANGE`.
    ///
    /// Returns `Ok(true)` when the range clone succeeded and the writer's file
    /// position has been advanced past the cloned range (so subsequent
    /// sequential writes land correctly). Returns `Ok(false)` when the clone
    /// was declined - `--no-cow` in effect, the operands are on different
    /// filesystems (REFLINK-3), the range is below the worthwhile threshold,
    /// or the ioctl reported that the filesystem / alignment cannot satisfy the
    /// clone - so the caller falls back to the read+write copy.
    ///
    /// # Correctness
    ///
    /// The destination position is `writer.stream_position()`. On success the
    /// clone copies no bytes but does not move the file offset, so we seek the
    /// writer forward by `len` to match what an equivalent `write_all` would
    /// have left behind. Cross-filesystem clones are never issued: `st_dev` of
    /// the basis and destination are compared up front, and `FICLONERANGE`'s
    /// own `EXDEV`/`EINVAL`/`EOPNOTSUPP` results are mapped to a graceful
    /// fallback by the `fast_io` wrapper. The transfer never fails on a clone
    /// error.
    fn try_reflink_matched_block(
        &self,
        existing: &fs::File,
        writer: &mut fs::File,
        offset: u64,
        len: usize,
        destination: &Path,
    ) -> Result<bool, LocalCopyError> {
        // REFLINK-4: honour the `--cow` / `--no-cow` policy that also gates the
        // whole-file FICLONE fast path.
        if !self.reflink_enabled() {
            return Ok(false);
        }

        let len = len as u64;
        if len < fast_io::CLONE_FILE_RANGE_MIN_BYTES {
            return Ok(false);
        }

        // REFLINK-3: never issue FICLONERANGE across filesystems. The ioctl
        // returns EXDEV cross-mount; comparing st_dev up front avoids the
        // wasted syscall. `None` (device id unavailable) falls through to let
        // the ioctl decide rather than forcing the slow path.
        if fast_io::same_fs::files_same_device(existing, writer) == Some(false) {
            return Ok(false);
        }

        let dst_offset = writer.stream_position().map_err(|error| {
            LocalCopyError::io("seek destination file", destination.to_path_buf(), error)
        })?;

        let cloned = fast_io::try_clone_file_range(existing, offset, writer, dst_offset, len)
            .map_err(|error| LocalCopyError::io("clone basis range", destination, error))?;

        if !cloned {
            return Ok(false);
        }

        // FICLONERANGE leaves the writer's file offset unchanged; advance it so
        // the next sequential write continues after the cloned range.
        writer
            .seek(SeekFrom::Start(dst_offset.saturating_add(len)))
            .map_err(|error| {
                LocalCopyError::io("seek destination file", destination.to_path_buf(), error)
            })?;

        Ok(true)
    }
}
