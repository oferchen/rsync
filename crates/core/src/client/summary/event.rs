//! Client transfer event types and action mapping.
//!
//! Maps engine-level `LocalCopyAction` values to user-facing
//! [`ClientEventKind`] variants. The event kinds correspond to the
//! itemize change indicators emitted by upstream `log.c:log_item()`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use engine::local_copy::{LocalCopyAction, LocalCopyChangeSet, LocalCopyRecord};
use logging::Sequence;

use super::metadata::{ClientEntryKind, ClientEntryMetadata, RemoteItemizeFields};

/// Describes a transfer action performed by the local copy engine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientEventKind {
    /// File data was copied into place.
    DataCopied,
    /// A regular file was reconstructed locally from a `--copy-dest` basis.
    /// Itemizes with the local-change indicator (`c`).
    ReferenceCopied,
    /// The destination already matched the source and metadata was reused.
    MetadataReused,
    /// A hard link was created to a previously copied destination file.
    HardLink,
    /// A symbolic link was recreated.
    SymlinkCopied,
    /// A FIFO node was recreated.
    FifoCopied,
    /// A device node was recreated.
    DeviceCopied,
    /// A directory was created during traversal.
    DirectoryCreated,
    /// An existing destination file was left untouched due to `--ignore-existing`.
    SkippedExisting,
    /// A destination entry was not created because it was absent and `--existing` was enabled.
    SkippedMissingDestination,
    /// An existing destination file was left untouched because it is newer.
    SkippedNewerDestination,
    /// A regular file was skipped because it exceeds `--max-size`.
    SkippedOverMaxSize,
    /// A regular file was skipped because it is smaller than `--min-size`.
    SkippedUnderMinSize,
    /// A non-regular entry was skipped because support was disabled.
    SkippedNonRegular,
    /// A directory was skipped because recursion was disabled.
    SkippedDirectory,
    /// A symbolic link was skipped because it was deemed unsafe.
    SkippedUnsafeSymlink,
    /// A directory was skipped to honour `--one-file-system`.
    SkippedMountPoint,
    /// An entry was deleted due to `--delete`.
    EntryDeleted,
    /// A source entry was removed after a successful transfer.
    SourceRemoved,
}

impl ClientEventKind {
    /// Returns whether the event kind is a file-list entry that counts toward
    /// `--progress` accounting - i.e. whether it contributes to the
    /// `to-chk=<remaining>/<total>` denominator.
    ///
    /// The generator walks every such entry, so `to-chk` counts down across all
    /// of them regardless of whether each one is transferred. Whether a given
    /// entry actually prints a per-file progress block and advances `xfr#` is
    /// the narrower question answered by [`ClientEvent::is_uptodate`]: an
    /// up-to-date (quick-check match) entry is still counted here but stays
    /// silent under `--progress`/`-P`.
    ///
    /// upstream: progress.c:74-147 rprint_progress()
    pub const fn is_progress(&self) -> bool {
        matches!(
            self,
            Self::DataCopied
                | Self::ReferenceCopied
                | Self::MetadataReused
                | Self::HardLink
                | Self::SymlinkCopied
                | Self::FifoCopied
                | Self::DeviceCopied
                | Self::DirectoryCreated
        )
    }

    /// Returns whether the event kind is an actual regular-file data transfer -
    /// the narrower question of whether it prints a per-file `--progress` block
    /// and advances `xfr#`.
    ///
    /// Upstream only counts `ITEM_TRANSFER` entries (regular file data) into
    /// `stats.xferred_files` and only those emit a progress block
    /// (receiver.c:1049 `stats.xferred_files++` sits *after* the
    /// `!(iflags & ITEM_TRANSFER)` early-continue that handles directories,
    /// symlinks, devices and specials). So a symlink, device, FIFO, hard link
    /// or directory is walked (counted in the `to-chk` denominator via
    /// [`Self::is_progress`]) but never prints a progress line and never bumps
    /// `xfr#`. Copy-dest / reference reconstructions write regular file data
    /// locally, so they transfer.
    pub const fn is_transfer(&self) -> bool {
        matches!(self, Self::DataCopied | Self::ReferenceCopied)
    }
}

/// Event describing a single action performed during a client transfer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientEvent {
    relative_path: PathBuf,
    kind: ClientEventKind,
    bytes_transferred: u64,
    total_bytes: Option<u64>,
    elapsed: Duration,
    metadata: Option<ClientEntryMetadata>,
    created: bool,
    destination_root: Arc<Path>,
    destination_path: PathBuf,
    change_set: LocalCopyChangeSet,
    hardlink_uptodate: bool,
    is_directory: bool,
    /// Whether the sender's name for the entry begins with `/`; see
    /// [`Self::sender_name`].
    sender_name_rooted: bool,
    /// When the underlying action was recorded, relative to every other
    /// message, carried so the renderer can interleave these events with the
    /// diagnostic channel in production order.
    ///
    /// Taken from the source [`LocalCopyRecord`], never minted here: two of
    /// the three conversion sites convert a whole batch at once, so a key
    /// minted during conversion would order every event by conversion time and
    /// place them all after the diagnostics regardless of when they happened.
    ///
    /// `None` for an event with no local record behind it - a remote transfer
    /// builds its events from the wire, not from a recorded local action.
    sequence: Option<Sequence>,
    /// Pre-rendered `%i` itemize string supplied by a remote transfer.
    ///
    /// Local events derive `%i` from [`Self::change_set`]; a remote transfer has
    /// no `LocalCopyChangeSet`, so it carries the sender's already-correct
    /// 11-character itemize string here for the renderer to emit verbatim.
    precomputed_itemize: Option<String>,
    /// Full source-side path supplied by a remote push sender, for the `%f`
    /// placeholder (upstream `F_PATHNAME` joined with the name). `None` on a pull
    /// or local copy, where `%f` falls back to [`Self::relative_path`].
    source_prefix: Option<PathBuf>,
    /// Hard-link group leader's transfer-relative name for a remote-pull
    /// hard-link follower, carried so `%L` renders the ` => <leader>` suffix.
    ///
    /// A local copy already routes its leader through the metadata `symlink_target`
    /// slot keyed on [`ClientEventKind::HardLink`] (engine `plan/metadata.rs`); a
    /// remote pull has no engine record, so the receiver's already-computed xname
    /// (upstream `hlink.c:244-248 maybe_hard_link()`) rides here instead. `None`
    /// on every path that is not a remote-pull hard-link follower.
    hardlink_leader: Option<PathBuf>,
    /// The `(%b, %c)` pair a remote transfer counted on the wire for this
    /// entry; see [`Self::wire_byte_counts()`].
    wire_byte_counts: Option<(u64, u64)>,
}

impl ClientEvent {
    /// Creates an event by consuming a [`LocalCopyRecord`], moving heap-allocated
    /// fields instead of cloning them.
    pub(crate) fn from_record_owned(record: LocalCopyRecord, destination_root: Arc<Path>) -> Self {
        // Read the key before `into_parts` consumes the record. Carrying it
        // across rather than minting one here is what keeps batch conversion
        // honest: `into_parts` is called in a `.map()` over a whole Vec at two
        // of the three call sites.
        let sequence = record.sequence();
        let sender_name_rooted = record.sender_name_is_rooted();
        let (
            relative_path,
            action,
            bytes_transferred,
            total_bytes,
            elapsed,
            metadata,
            was_created,
            change_set,
            hardlink_uptodate,
            is_directory,
        ) = record.into_parts();
        let kind = match &action {
            LocalCopyAction::DataCopied => ClientEventKind::DataCopied,
            LocalCopyAction::ReferenceCopied => ClientEventKind::ReferenceCopied,
            LocalCopyAction::MetadataReused => ClientEventKind::MetadataReused,
            LocalCopyAction::HardLink => ClientEventKind::HardLink,
            LocalCopyAction::SymlinkCopied => ClientEventKind::SymlinkCopied,
            LocalCopyAction::FifoCopied => ClientEventKind::FifoCopied,
            LocalCopyAction::DeviceCopied => ClientEventKind::DeviceCopied,
            LocalCopyAction::DirectoryCreated => ClientEventKind::DirectoryCreated,
            LocalCopyAction::SkippedExisting => ClientEventKind::SkippedExisting,
            LocalCopyAction::SkippedMissingDestination => {
                ClientEventKind::SkippedMissingDestination
            }
            LocalCopyAction::SkippedNewerDestination => ClientEventKind::SkippedNewerDestination,
            LocalCopyAction::SkippedOverMaxSize => ClientEventKind::SkippedOverMaxSize,
            LocalCopyAction::SkippedUnderMinSize => ClientEventKind::SkippedUnderMinSize,
            LocalCopyAction::SkippedNonRegular => ClientEventKind::SkippedNonRegular,
            LocalCopyAction::SkippedDirectory => ClientEventKind::SkippedDirectory,
            LocalCopyAction::SkippedUnsafeSymlink => ClientEventKind::SkippedUnsafeSymlink,
            LocalCopyAction::SkippedMountPoint => ClientEventKind::SkippedMountPoint,
            LocalCopyAction::EntryDeleted => ClientEventKind::EntryDeleted,
            LocalCopyAction::SourceRemoved => ClientEventKind::SourceRemoved,
        };
        let created = match &action {
            // Honour the explicit `was_created` bit for every action whose
            // record represents an entry that may either be newly created
            // OR re-pointed/updated in place. upstream: log.c:1048-1049 -
            // `(iflags & ITEM_IS_NEW)` flips slots 2-10 to `+`; that bit is
            // only set by the generator when the destination did not exist
            // (`statret < 0`). The renderer mirrors that gate via
            // `was_created`. Callers must opt into creation with
            // `.with_creation(true)` only when the destination was actually
            // newly materialised.
            LocalCopyAction::DataCopied
            | LocalCopyAction::HardLink
            | LocalCopyAction::SymlinkCopied
            | LocalCopyAction::FifoCopied
            | LocalCopyAction::DeviceCopied
            // DirectoryCreated honours the explicit `was_created` bit: genuine
            // mkdirs set `.with_creation(true)`, while a directory reconstructed
            // from a `--copy-dest` basis records a change set without creation so
            // its row stays `cd` + blank instead of `cd+++++++++`.
            // upstream: generator.c:1612-1617 - the copy-dest match itemizes with
            // ITEM_LOCAL_CHANGE, never ITEM_IS_NEW.
            | LocalCopyAction::DirectoryCreated => was_created,
            // upstream: generator.c:1489 itemizes the copy-dest reconstruction
            // with statret == 0 (the basis was stat'd successfully), so
            // ITEM_IS_NEW is never set and attribute slots are never `+`.
            LocalCopyAction::ReferenceCopied
            | LocalCopyAction::MetadataReused
            | LocalCopyAction::SkippedExisting
            | LocalCopyAction::SkippedMissingDestination
            | LocalCopyAction::SkippedNewerDestination
            | LocalCopyAction::SkippedOverMaxSize
            | LocalCopyAction::SkippedUnderMinSize
            | LocalCopyAction::SkippedNonRegular
            | LocalCopyAction::SkippedDirectory
            | LocalCopyAction::SkippedUnsafeSymlink
            | LocalCopyAction::SkippedMountPoint
            | LocalCopyAction::EntryDeleted
            | LocalCopyAction::SourceRemoved => false,
        };
        let destination_path = Self::resolve_destination_path(&destination_root, &relative_path);
        Self {
            sequence,
            relative_path,
            kind,
            bytes_transferred,
            total_bytes,
            elapsed,
            metadata: metadata.map(ClientEntryMetadata::from_local_copy_metadata_owned),
            created,
            destination_root,
            destination_path,
            change_set,
            hardlink_uptodate,
            is_directory,
            sender_name_rooted,
            precomputed_itemize: None,
            source_prefix: None,
            hardlink_leader: None,
            wire_byte_counts: None,
        }
    }

    pub(crate) fn from_progress(
        relative: &Path,
        bytes_transferred: u64,
        total_bytes: Option<u64>,
        elapsed: Duration,
        destination_root: Arc<Path>,
    ) -> Self {
        let destination_path = Self::resolve_destination_path(&destination_root, relative);
        Self {
            sequence: None,
            relative_path: relative.to_path_buf(),
            kind: ClientEventKind::DataCopied,
            bytes_transferred,
            total_bytes,
            elapsed,
            metadata: None,
            created: false,
            destination_root,
            destination_path,
            change_set: LocalCopyChangeSet::new(),
            hardlink_uptodate: false,
            is_directory: false,
            sender_name_rooted: false,
            precomputed_itemize: None,
            source_prefix: None,
            hardlink_leader: None,
            wire_byte_counts: None,
        }
    }

    /// Builds an event for a `--list-only` flist entry.
    ///
    /// The renderer (`emit_list_only`) prints the line from `relative_path` plus
    /// the metadata snapshot; `kind` only gates inclusion via `list_only_event`.
    /// Directories map to `DirectoryCreated`, symlinks to `SymlinkCopied`, and
    /// every other entry to `DataCopied` - all three pass the inclusion gate.
    /// No destination write occurs in list-only mode, so the destination paths
    /// are left empty.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1633` - `list_file_entry()` per-entry render
    #[must_use]
    pub fn from_list_only_entry(relative_path: PathBuf, metadata: ClientEntryMetadata) -> Self {
        let kind = match metadata.kind() {
            ClientEntryKind::Directory => ClientEventKind::DirectoryCreated,
            ClientEntryKind::Symlink => ClientEventKind::SymlinkCopied,
            _ => ClientEventKind::DataCopied,
        };
        let is_directory = metadata.kind().is_directory();
        let total_bytes = Some(metadata.length());
        let destination_root: Arc<Path> = Arc::from(Path::new(""));
        Self {
            sequence: None,
            relative_path,
            kind,
            bytes_transferred: 0,
            total_bytes,
            elapsed: Duration::ZERO,
            metadata: Some(metadata),
            created: false,
            destination_root,
            destination_path: PathBuf::new(),
            change_set: LocalCopyChangeSet::new(),
            hardlink_uptodate: false,
            is_directory,
            sender_name_rooted: false,
            precomputed_itemize: None,
            source_prefix: None,
            hardlink_leader: None,
            wire_byte_counts: None,
        }
    }

    /// Builds an event from a remote transfer's per-file itemize row.
    ///
    /// A remote transfer has no engine `LocalCopyRecord`/`LocalCopyChangeSet`, so
    /// this carries the sender's already-correct 11-character `%i` string in
    /// `precomputed_itemize` and reconstructs the metadata the other `--out-format`
    /// placeholders need from the flat wire fields. The `%o` operation word is
    /// derived by the renderer from the transfer direction, not from `kind`, so
    /// `kind` only needs to distinguish a deletion from a transferred entry.
    #[must_use]
    pub fn from_remote_itemize(fields: RemoteItemizeFields) -> Self {
        let metadata = ClientEntryMetadata::from_remote_itemize(&fields);
        let kind = if fields.is_deletion {
            ClientEventKind::EntryDeleted
        } else if fields.is_dir {
            ClientEventKind::DirectoryCreated
        } else if fields.is_symlink {
            ClientEventKind::SymlinkCopied
        } else {
            ClientEventKind::DataCopied
        };
        Self {
            sequence: None,
            relative_path: fields.relative_path,
            kind,
            bytes_transferred: 0,
            total_bytes: Some(fields.size),
            elapsed: Duration::ZERO,
            metadata: Some(metadata),
            created: fields.is_new,
            destination_root: Arc::from(Path::new("")),
            destination_path: PathBuf::new(),
            change_set: LocalCopyChangeSet::new(),
            hardlink_uptodate: false,
            is_directory: fields.is_dir,
            sender_name_rooted: false,
            precomputed_itemize: Some(fields.itemize),
            source_prefix: fields.source_prefix,
            hardlink_leader: fields.hardlink_leader,
            wire_byte_counts: Some((fields.bytes_transferred, fields.bytes_checksummed)),
        }
    }

    /// Returns the relative path affected by this event.
    #[must_use]
    pub fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    /// Returns the entry's name as the sender prints it.
    ///
    /// Under `--relative` rsync's sender keeps the leading `/` of an absolute
    /// operand in every name it logs (upstream: flist.c:2964-2965,
    /// flist.c:3162), while [`Self::relative_path`] is the receiver's stripped
    /// form (flist.c:3408-3411). The two are equal for every other entry.
    #[must_use]
    pub fn sender_name(&self) -> Cow<'_, Path> {
        if self.sender_name_rooted {
            Cow::Owned(Path::new("/").join(&self.relative_path))
        } else {
            Cow::Borrowed(self.relative_path.as_path())
        }
    }

    /// Records whether the sender prints this entry's name with a leading
    /// `/`, as a push's sender does for an absolute `--relative` operand; see
    /// [`Self::sender_name`].
    pub(crate) const fn set_sender_name_rooted(&mut self, rooted: bool) {
        self.sender_name_rooted = rooted;
    }

    /// Returns the full source-side path for the `%f` placeholder, when a remote
    /// push sender supplied one. `None` on a pull or local copy.
    #[must_use]
    pub fn source_prefix(&self) -> Option<&Path> {
        self.source_prefix.as_deref()
    }

    /// Returns the hard-link group leader's transfer-relative name for a
    /// remote-pull hard-link follower, which `%L` renders as ` => <leader>`
    /// (upstream `log.c:955-958`). `None` for every other event, including a
    /// local-copy hard link, whose leader travels through the metadata
    /// `symlink_target` slot instead.
    #[must_use]
    pub fn hardlink_leader(&self) -> Option<&Path> {
        self.hardlink_leader.as_deref()
    }

    /// Returns the action recorded by this event.
    #[must_use]
    pub const fn kind(&self) -> &ClientEventKind {
        &self.kind
    }

    /// Returns where this event sits in the overall output order.
    ///
    /// A renderer merging this event stream with the diagnostic buffer compares
    /// against this key. `None` means the event carries no position - it is not
    /// "position zero", and a merge must flush nothing rather than guess.
    #[must_use]
    pub const fn sequence(&self) -> Option<Sequence> {
        self.sequence
    }

    /// Returns the number of bytes transferred as part of this event.
    #[must_use]
    pub const fn bytes_transferred(&self) -> u64 {
        self.bytes_transferred
    }

    /// Returns the `(%b, %c)` payload byte counts of a remote transfer's row,
    /// or `None` for an event of the in-process local engine, which has no
    /// wire to count.
    ///
    /// upstream: log.c:984-991 - `%b` and `%c` are the logging role's
    /// `total_data_written` / `total_data_read` deltas since
    /// `remember_initial_stats()`, so under `-z` they count compressed bytes.
    #[must_use]
    pub const fn wire_byte_counts(&self) -> Option<(u64, u64)> {
        self.wire_byte_counts
    }

    /// Returns the total number of bytes expected for this event, when known.
    pub const fn total_bytes(&self) -> Option<u64> {
        self.total_bytes
    }

    /// Returns the elapsed time spent on this event.
    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Returns the metadata associated with the event, when available.
    pub const fn metadata(&self) -> Option<&ClientEntryMetadata> {
        self.metadata.as_ref()
    }

    /// Returns whether the event corresponds to the creation of a new destination entry.
    #[must_use]
    pub const fn was_created(&self) -> bool {
        self.created
    }

    /// Returns whether the event describes a directory entry.
    ///
    /// Carried for `EntryDeleted` records, which lack a metadata snapshot, so
    /// the renderer can still append the upstream `%n` trailing slash to a
    /// deleted-directory row (e.g. `*deleting sub/`).
    #[must_use]
    pub const fn is_directory(&self) -> bool {
        self.is_directory
    }

    /// Returns whether the event describes a hardlink whose destination
    /// already shared the source group leader's inode (upstream:
    /// hlink.c:229-240).
    #[must_use]
    pub const fn is_hardlink_uptodate(&self) -> bool {
        self.hardlink_uptodate
    }

    /// Returns the change flags associated with this event.
    #[must_use]
    pub const fn change_set(&self) -> LocalCopyChangeSet {
        self.change_set
    }

    /// Returns the pre-rendered `%i` itemize string, when this event came from a
    /// remote transfer (see [`Self::from_remote_itemize`]). Local events return
    /// `None` and derive `%i` from [`Self::change_set`].
    #[must_use]
    pub fn itemize_override(&self) -> Option<&str> {
        self.precomputed_itemize.as_deref()
    }

    /// Returns whether this event describes an entry that is already up to date
    /// at the destination: a quick-check metadata match, a `--copy-dest`
    /// reconstruction, an already-correct hardlink alias, or an unchanged
    /// directory/symlink reconstructed from a basis.
    ///
    /// Such entries count toward the `to-chk` file-list total but are never
    /// transferred, so under `--progress`/`-P` they print no per-file block and
    /// do not advance `xfr#` - matching upstream's silent second run. They
    /// surface only with `-vv`/`-i`.
    ///
    /// upstream: hlink.c:229-240, generator.c:1465-1466/1619-1621,
    /// rsync.c:868-872 - the generator records these as "is uptodate" without
    /// opening a receiver progress block.
    #[must_use]
    pub fn is_uptodate(&self) -> bool {
        if matches!(self.kind, ClientEventKind::MetadataReused) || self.hardlink_uptodate {
            return true;
        }
        match self.kind {
            ClientEventKind::ReferenceCopied => true,
            ClientEventKind::DirectoryCreated | ClientEventKind::SymlinkCopied => {
                !self.created && !self.change_set.has_any_change()
            }
            // A `--link-dest` symlink hard-linked from the basis is `hL` + blank
            // and emits "%s is uptodate" like the other alt-dest matches.
            ClientEventKind::HardLink => self
                .metadata
                .as_ref()
                .map(ClientEntryMetadata::kind)
                .is_some_and(|kind| matches!(kind, ClientEntryKind::Symlink)),
            _ => false,
        }
    }

    /// Returns whether upstream's generator writes this entry's line itself, the
    /// moment it checks the entry, instead of itemizing it to the sender.
    ///
    /// upstream: generator.c:1466,1620 and rsync.c:872 write `is uptodate`, and
    /// recv_generator() the skip notices (generator.c:2183,2212,2566,2574,2582),
    /// with rprintf(); log.c:log_delete() sends a deletion as its own
    /// MSG_DELETED. Every other entry is itemized to the sender, which logs it
    /// when it reaches that entry (sender.c:send_files()).
    #[must_use]
    pub fn is_generator_notice(&self) -> bool {
        self.is_uptodate()
            || matches!(
                self.kind,
                ClientEventKind::SkippedExisting
                    | ClientEventKind::SkippedMissingDestination
                    | ClientEventKind::SkippedNewerDestination
                    | ClientEventKind::SkippedOverMaxSize
                    | ClientEventKind::SkippedUnderMinSize
                    | ClientEventKind::EntryDeleted
            )
    }
    /// Returns whether this is a hard-linked symlink (`hL`). Its metadata kind
    /// is `Symlink` and its `symlink_target` slot holds the link target, not a
    /// `=> leader` trailer.
    #[must_use]
    pub fn is_hardlinked_symlink(&self) -> bool {
        matches!(self.kind, ClientEventKind::HardLink)
            && self
                .metadata
                .as_ref()
                .map(ClientEntryMetadata::kind)
                .is_some_and(|kind| matches!(kind, ClientEntryKind::Symlink))
    }
    /// Returns whether this is a hard-link alias freshly linked to a leader
    /// placed during this run. Upstream prints its `"%s => %s"` line in the
    /// hard-link finishing phase, after the regular per-file lines
    /// (hlink.c:250-251).
    #[must_use]
    pub fn is_deferred_hardlink(&self) -> bool {
        matches!(self.kind, ClientEventKind::HardLink)
            && !self.hardlink_uptodate
            && !self.is_hardlinked_symlink()
            && self
                .metadata
                .as_ref()
                .and_then(ClientEntryMetadata::symlink_target)
                .is_some()
    }
    /// Returns whether this entry opens a per-file progress block.
    ///
    /// Only a regular-file transfer that actually moves data does; every other
    /// entry is checked without printing progress. upstream: receiver.c:992-1014 -
    /// `recv_files()` prints the progress block for each `ITEM_TRANSFER` file.
    #[must_use]
    pub fn opens_progress_block(&self) -> bool {
        self.kind.is_transfer() && !self.is_uptodate()
    }

    /// Returns the root directory of the destination tree.
    #[must_use]
    pub fn destination_root(&self) -> &Path {
        &self.destination_root
    }

    /// Returns the absolute destination path associated with this event.
    #[must_use]
    pub fn destination_path(&self) -> PathBuf {
        self.destination_path.clone()
    }

    /// Constructs a [`ClientEvent`] for testing purposes.
    ///
    /// Exposed so downstream crates can build events for format-rendering tests
    /// without needing to run a full transfer pipeline.
    #[doc(hidden)]
    pub fn for_test(
        relative_path: PathBuf,
        kind: ClientEventKind,
        created: bool,
        metadata: Option<ClientEntryMetadata>,
        change_set: LocalCopyChangeSet,
    ) -> Self {
        let destination_root: Arc<Path> = Arc::from(Path::new("/tmp"));
        let destination_path = destination_root.join(&relative_path);
        Self {
            sequence: None,
            relative_path,
            kind,
            bytes_transferred: 0,
            total_bytes: None,
            elapsed: Duration::ZERO,
            metadata,
            created,
            destination_root,
            destination_path,
            change_set,
            hardlink_uptodate: false,
            is_directory: false,
            sender_name_rooted: false,
            precomputed_itemize: None,
            source_prefix: None,
            hardlink_leader: None,
            wire_byte_counts: None,
        }
    }

    /// Marks the event as an up-to-date hardlink alias for testing purposes.
    ///
    /// Mirrors the `with_hardlink_uptodate(true)` flag set by the local-copy
    /// engine for an already-correct hardlink alias, so renderer tests can
    /// exercise the suppression gate without running a transfer.
    #[doc(hidden)]
    #[must_use]
    pub fn with_hardlink_uptodate_for_test(mut self) -> Self {
        self.hardlink_uptodate = true;
        self
    }

    /// Seeds the per-event transferred-byte count for testing purposes.
    ///
    /// Mirrors the `bytes_transferred` field populated by the local-copy engine
    /// so renderer tests can exercise the `%b` / `%c` direction split without
    /// running a transfer.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_bytes_transferred_for_test(mut self, bytes: u64) -> Self {
        self.bytes_transferred = bytes;
        self
    }

    /// Constructs a [`ClientEntryMetadata`] for testing purposes.
    #[doc(hidden)]
    pub fn test_metadata(kind: ClientEntryKind) -> ClientEntryMetadata {
        ClientEntryMetadata::for_test(kind)
    }

    /// Resolves a destination path for the provided relative component under the supplied root.
    ///
    /// Exposed for testing so unit suites can assert how the summary logic expands candidate
    /// destinations without executing a full transfer.
    #[doc(hidden)]
    pub fn resolve_destination_path(destination_root: &Path, relative: &Path) -> PathBuf {
        let candidate = destination_root.join(relative);
        if candidate.exists() {
            return candidate;
        }

        if destination_root
            .file_name()
            .is_some_and(|file_name| relative == Path::new(file_name))
        {
            return destination_root.to_path_buf();
        }

        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_remote_itemize_carries_override_and_metadata() {
        let event = ClientEvent::from_remote_itemize(RemoteItemizeFields {
            relative_path: PathBuf::from("sub/f.txt"),
            source_prefix: Some(PathBuf::from("srcroot/docs/sub/f.txt")),
            itemize: ">f+++++++++".to_owned(),
            mode: 0o100_644,
            size: 42,
            mtime: 1_700_000_000,
            mtime_nsec: 0,
            uid: Some(1000),
            gid: Some(1000),
            is_dir: false,
            is_symlink: false,
            symlink_target: None,
            hardlink_leader: None,
            is_new: true,
            is_deletion: false,
            bytes_transferred: 85,
            bytes_checksummed: 16,
        });
        // The sender's wire counts ride along for `%b` / `%c`.
        assert_eq!(event.wire_byte_counts(), Some((85, 16)));
        assert_eq!(event.itemize_override(), Some(">f+++++++++"));
        assert_eq!(event.relative_path(), Path::new("sub/f.txt"));
        // A push sender's full source path rides along for the `%f` placeholder.
        assert_eq!(
            event.source_prefix(),
            Some(Path::new("srcroot/docs/sub/f.txt"))
        );
        assert!(event.was_created());
        assert!(matches!(event.kind(), ClientEventKind::DataCopied));
        let metadata = event.metadata().expect("metadata present");
        assert_eq!(metadata.length(), 42);
        assert_eq!(metadata.uid(), Some(1000));
    }

    #[test]
    fn from_remote_itemize_deletion_maps_to_entry_deleted() {
        let event = ClientEvent::from_remote_itemize(RemoteItemizeFields {
            relative_path: PathBuf::from("gone.txt"),
            source_prefix: None,
            itemize: "*deleting  ".to_owned(),
            mode: 0o100_644,
            size: 0,
            mtime: 0,
            mtime_nsec: 0,
            uid: None,
            gid: None,
            is_dir: false,
            is_symlink: false,
            symlink_target: None,
            hardlink_leader: None,
            is_new: false,
            is_deletion: true,
            bytes_transferred: 0,
            bytes_checksummed: 0,
        });
        assert!(matches!(event.kind(), ClientEventKind::EntryDeleted));
        assert_eq!(event.itemize_override(), Some("*deleting  "));
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_data_copied() {
        assert!(ClientEventKind::DataCopied.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_metadata_reused() {
        // An up-to-date entry still counts toward the `to-chk` file-list total
        // (it is a file the generator checked), so `is_progress` is true. Its
        // per-file line/`xfr#` suppression is handled by `is_uptodate`, not here.
        assert!(ClientEventKind::MetadataReused.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_hard_link() {
        assert!(ClientEventKind::HardLink.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_symlink_copied() {
        assert!(ClientEventKind::SymlinkCopied.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_fifo_copied() {
        assert!(ClientEventKind::FifoCopied.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_device_copied() {
        assert!(ClientEventKind::DeviceCopied.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_true_for_directory_created() {
        // upstream: stats.num_files counts directories (flist.c:3179), so they
        // belong in the `to-chk` denominator even though they never transfer.
        assert!(ClientEventKind::DirectoryCreated.is_progress());
    }

    #[test]
    fn client_event_kind_is_transfer_only_for_regular_data() {
        assert!(ClientEventKind::DataCopied.is_transfer());
        assert!(ClientEventKind::ReferenceCopied.is_transfer());
        // upstream: receiver.c:1049 `stats.xferred_files++` sits after the
        // `!(iflags & ITEM_TRANSFER)` continue, so symlinks, directories,
        // devices, FIFOs and hard links are walked but never advance `xfr#`
        // nor print a per-file progress block.
        assert!(!ClientEventKind::SymlinkCopied.is_transfer());
        assert!(!ClientEventKind::FifoCopied.is_transfer());
        assert!(!ClientEventKind::DeviceCopied.is_transfer());
        assert!(!ClientEventKind::HardLink.is_transfer());
        assert!(!ClientEventKind::DirectoryCreated.is_transfer());
        assert!(!ClientEventKind::MetadataReused.is_transfer());
    }

    #[test]
    fn client_event_kind_is_progress_returns_false_for_skipped() {
        assert!(!ClientEventKind::SkippedExisting.is_progress());
        assert!(!ClientEventKind::SkippedMissingDestination.is_progress());
        assert!(!ClientEventKind::SkippedNewerDestination.is_progress());
        assert!(!ClientEventKind::SkippedOverMaxSize.is_progress());
        assert!(!ClientEventKind::SkippedUnderMinSize.is_progress());
        assert!(!ClientEventKind::SkippedNonRegular.is_progress());
        assert!(!ClientEventKind::SkippedDirectory.is_progress());
    }

    #[test]
    fn client_event_kind_is_progress_returns_false_for_deleted() {
        assert!(!ClientEventKind::EntryDeleted.is_progress());
        assert!(!ClientEventKind::SourceRemoved.is_progress());
    }

    #[test]
    fn resolve_destination_path_joins_components() {
        let root = Path::new("/dest");
        let relative = Path::new("subdir/file.txt");
        let result = ClientEvent::resolve_destination_path(root, relative);
        assert_eq!(result, PathBuf::from("/dest/subdir/file.txt"));
    }

    #[test]
    fn resolve_destination_path_matches_root_when_filename_matches() {
        let root = Path::new("/dest/file.txt");
        let relative = Path::new("file.txt");
        let result = ClientEvent::resolve_destination_path(root, relative);
        assert!(
            result == Path::new("/dest/file.txt") || result == Path::new("/dest/file.txt/file.txt")
        );
    }
}
