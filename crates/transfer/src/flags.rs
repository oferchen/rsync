#![deny(unsafe_code)]
//! Parser for the compact server flag string.
//!
//! When rsync invokes a remote server, it encodes the relevant transfer options
//! into a compact single-letter flag string like `-logDtpre.iLsfxC`. This module
//! decodes those flags into structured options.

use thiserror::Error;

/// Tri-state numeric-ids mode, mirroring upstream's `int numeric_ids`
/// (`options.c:107`) which carries three values: `0`, `-1`, and `1`.
///
/// Upstream folds two independent concerns onto that single integer:
///
/// - Wire: the uid/gid name-list is sent and received whenever
///   `numeric_ids <= 0` (`flist.c:3166` send gate, `uidlist.c:500,508` recv
///   gate). Only an explicit client `--numeric-ids` (`> 0`) drops the list
///   from the wire.
/// - Local: name-based id resolution is suppressed whenever
///   `numeric_ids != 0` (`flist.c:808-819` gates `add_uid()` on `!numeric_ids`),
///   so both the daemon-forced and the explicit states preserve numeric
///   owner/group without a name lookup.
///
/// Collapsing these into one bool (as before) made a daemon module's
/// `numeric ids = yes` skip the name-list wire read, desyncing against a real
/// upstream client whose own `numeric_ids` is `0` and therefore still sends the
/// list. `DaemonForced` restores upstream's `-1` semantics: suppress local
/// mapping, keep the wire list.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum NumericIds {
    /// `numeric_ids == 0`: names are resolved locally and the uid/gid name-list
    /// stays on the wire.
    #[default]
    Off,
    /// `numeric_ids == -1`: a daemon module `numeric ids = yes` forced the
    /// option after the client argv was parsed (`clientserver.c:1242-1243`).
    /// Local name resolution is suppressed, but the wire name-list is preserved
    /// so the protocol is not broken for a peer whose own `numeric_ids` is `0`.
    DaemonForced,
    /// `numeric_ids > 0`: the client explicitly requested `--numeric-ids`. Both
    /// local resolution and the wire name-list are dropped.
    Explicit,
}

impl NumericIds {
    /// True when the uid/gid name-list must be dropped from the wire, i.e.
    /// upstream `numeric_ids > 0`. [`Off`](Self::Off) and
    /// [`DaemonForced`](Self::DaemonForced) keep the list (`numeric_ids <= 0`).
    #[must_use]
    pub const fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit)
    }

    /// True when local name resolution is suppressed, i.e. upstream
    /// `numeric_ids != 0` (both [`DaemonForced`](Self::DaemonForced) and
    /// [`Explicit`](Self::Explicit)).
    #[must_use]
    pub const fn maps_numeric(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// True when upstream `!numeric_ids` (`numeric_ids == 0`): names are
    /// resolved and per-entry names are emitted on the wire.
    #[must_use]
    pub const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    /// Builds the client-side state from a parsed `--numeric-ids` flag: an
    /// explicit request maps to [`Explicit`](Self::Explicit), its absence to
    /// [`Off`](Self::Off). Clients never produce [`DaemonForced`](Self::DaemonForced),
    /// which is set only by the daemon after argv parsing.
    #[must_use]
    pub const fn from_client(explicit: bool) -> Self {
        if explicit { Self::Explicit } else { Self::Off }
    }
}

/// Parsed server options decoded from the compact flag string.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ParsedServerFlags {
    /// Preserve symbolic links (`l` flag, `--links`).
    pub links: bool,
    /// Preserve owner (`o` flag, `--owner`).
    pub owner: bool,
    /// Preserve group (`g` flag, `--group`).
    pub group: bool,
    /// Preserve device files (`D` flag, `--devices`).
    pub devices: bool,
    /// Preserve special files (included in `D` flag, `--specials`).
    pub specials: bool,
    /// Refuse to CREATE devices and special files (`--drop-D`).
    ///
    /// Deliberately separate from `devices`/`specials`: those frame the file
    /// list's rdev fields, so clearing them on one end alone desynchronises the
    /// stream. This flag withholds creation only and never reaches the wire.
    ///
    /// upstream: options.c:721-722, generator.c:2470-2477
    pub drop_devices: bool,
    /// Preserve modification times (`t` flag, `--times`).
    pub times: bool,
    /// Preserve access times (`U` flag, `--atimes`).
    pub atimes: bool,
    /// Preserve permissions (`p` flag, `--perms`).
    pub perms: bool,
    /// Recursive transfer (`r` flag, `--recursive`).
    pub recursive: bool,
    /// Remote shell specified (`-e`, `--rsh`). Set when the compact bundle
    /// carries an `-e` capability argument; the argument itself is opaque
    /// payload decoded by `setup::capability`, never option letters.
    pub rsh: bool,
    /// Archive mode shorthand (`a` flag, `--archive`).
    pub archive: bool,
    /// Verbose output (`v` flag, `--verbose`). True when at least one `v` is
    /// present; see [`verbose_level`](Self::verbose_level) for the count.
    pub verbose: bool,
    /// Count of `v` flags in the packed server flag string. Upstream derives
    /// info/debug levels from this count via `info_verbosity[]`
    /// (options.c:281-283); `-vv` sets `info.name = 2`, which gates the
    /// itemize line for an unchanged entry (`INFO_GTE(NAME, 2)`,
    /// generator.c:671). Collapsing to the `verbose` bool alone loses the
    /// level needed to surface `-ivv` unchanged rows.
    pub verbose_level: u8,
    /// `--quiet` (`q` flag). The client packs it whenever `msgs2stderr` is
    /// nonzero (upstream: options.c:3358-3359); a quiet server then drops
    /// every FINFO line before framing it (upstream: log.c:613-615).
    pub quiet: bool,
    /// Route `-v` name / info output to stderr instead of stdout
    /// (`--msgs2stderr`). Mirrors upstream's `msgs2stderr` FINFO routing;
    /// consumed by the in-order `-v` name emitter on a client pull.
    pub msgs_to_stderr: bool,
    /// Compress during transfer (`z` flag, `--compress`).
    pub compress: bool,
    /// Checksum-based transfer (`c` flag, `--checksum`).
    pub checksum: bool,
    /// Preserve hard links (`H` flag, `--hard-links`).
    pub hard_links: bool,
    /// Preserve ACLs (`A` flag, `--acls`).
    pub acls: bool,
    /// Preserve extended attributes (`X` flag, `--xattrs`). True when at least
    /// one `X` is present; see [`xattrs_level`](Self::xattrs_level) for the count.
    pub xattrs: bool,
    /// Count of `X` flags in the packed server flag string, capped at 2.
    ///
    /// Upstream keeps `preserve_xattrs` as a counter (`options.c:2311`
    /// `preserve_xattrs++`) and doubles the compact letter for the remote
    /// (`options.c:3429-3432`), so the level rides the flag string rather than
    /// a side channel. `-XX` (level 2) transfers the `rsync.%FOO` fake-super
    /// store; collapsing to the `xattrs` bool alone makes `-XX` behave
    /// identically to `-X` (`xattrs.c:277`, `am_sender && preserve_xattrs < 2`).
    pub xattrs_level: u8,
    /// Numeric IDs mode (long-form `--numeric-ids`, or daemon `numeric ids`).
    ///
    /// Not part of the compact flag string; set via long-form args, client
    /// propagation, or a daemon module directive. In upstream, `'n'` means
    /// dry-run, not numeric-ids. See [`NumericIds`] for the tri-state that
    /// separates the wire and local-mapping concerns.
    pub numeric_ids: NumericIds,
    /// Delete extraneous files (long-form `--delete-*` variants).
    ///
    /// Not part of the compact flag string; set via long-form args or explicit
    /// propagation. In upstream, `'d'` means `--dirs`, not delete.
    pub delete: bool,
    /// Force removal of a directory that stands where a non-directory has to be
    /// written (`--force`, upstream `force_delete`).
    ///
    /// Not part of the compact flag string; `server_options()` emits the long
    /// form inside its `am_sender` block so it reaches a server acting as the
    /// receiver. It is the second term of upstream's `DEL_RECURSE` decision -
    /// `delete_mode || force_delete` - and of the `write_del_stats()` gate.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:787` - `{"force", 0, POPT_ARG_VAL, &force_delete, 1, 0, 0}`
    /// - `options.c:3584-3585` - `if (force_delete) args[ac++] = "--force";`
    /// - `generator.c:2963` - `int del_opts = delete_mode || force_delete ? DEL_RECURSE : 0;`
    /// - `generator.c:3412` - `if (delete_mode || force_delete || read_batch) write_del_stats(f_out);`
    pub force: bool,
    /// Dry-run / no-transfer mode (`n` flag, upstream: `!do_xfers`).
    pub dry_run: bool,
    /// List-only mode: render the received file list, suppress all destination
    /// writes, and send no per-file NDX requests.
    ///
    /// Set when the client is invoked with a single source operand and no
    /// destination (`rsync rsync://host/module`). Upstream derives this as the
    /// implied `--list-only` and the generator iterates every flist entry
    /// through `list_file_entry()` without requesting any file data.
    ///
    /// Not part of the compact flag string; set via long-form propagation. In
    /// upstream `'n'` means dry-run, which (unlike list-only) still streams NDX
    /// requests for every file.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2772` - `list_only |= 1` implied-list-only derivation
    /// - `generator.c:2020` - `list_file_entry()` render gate
    pub list_only: bool,
    /// Only-write-batch mode on a server receiver (`--only-write-batch=X`).
    ///
    /// The push client records the batch locally and writes each file's delta
    /// to its own batch fd, not the wire (upstream sender.c:557 `f_xfer =
    /// write_batch < 0 ? batch_fd : f_out`), so the server receiver reads no
    /// delta data off the wire. It must still send REAL block checksums,
    /// because upstream forces `dry_run = 1` only AFTER `do_xfers` is computed
    /// (main.c:2163-2164), leaving `do_xfers = 1` so the generator emits sum heads
    /// the sender needs to build a correct batch. Implies [`dry_run`] (no
    /// destination writes) but diverges from it by sending sum heads instead
    /// of the bare NDX echo.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2060-2062` - `OPT_ONLY_WRITE_BATCH` sets `write_batch = -1`
    /// - `main.c:2163-2164` - `if (write_batch < 0) dry_run = 1`
    /// - `receiver.c:1081` - `write_batch < 0` path logs the item, sends
    ///   `send_msg_success` under inc_recurse, and writes nothing to the dest
    ///
    /// [`dry_run`]: Self::dry_run
    pub only_write_batch: bool,
    /// Transfer directories without recursion (`d` flag, `--dirs`).
    pub dirs: bool,
    /// Whole file transfer, no delta (`W` flag, `--whole-file`).
    pub whole_file: bool,
    /// Sparse file handling (`S` flag, `--sparse`).
    pub sparse: bool,
    /// Preallocate destination file extents before writing (`--preallocate`).
    /// Long-form only (no compact letter); the receiver calls `fallocate()` on
    /// each destination temp file. upstream: options.c:770 / receiver.c:518-522.
    pub preallocate: bool,
    /// One file system level (`x` flag count, `--one-file-system`).
    /// 0 = off, 1 = single -x, 2 = double -xx.
    pub one_file_system: u8,
    /// Relative paths (`R` flag, `--relative`).
    pub relative: bool,
    /// Suppress implied parent directories in `--relative` mode
    /// (long-form `--no-implied-dirs`, upstream `implied_dirs == 0`).
    ///
    /// Stored negated so the `Default` derive leaves it `false` (implied dirs
    /// on, matching upstream's `int implied_dirs = 1` default, options.c:105).
    /// Not part of the compact flag string; set via long-form propagation.
    ///
    /// The sender's file-list builder emits the implied parent directories of a
    /// `--relative` source only when this is `false` OR the protocol forces them
    /// on. Upstream forces `implied_dirs = 1` whenever
    /// `relative_paths && protocol_version >= 30` (flist.c:2857-2858), so at
    /// protocol < 30 the flag is honoured and `--no-implied-dirs` omits the
    /// implied parents from the flist (flist.c:3081 gates the non-incremental
    /// send on `implied_dirs`). At protocol >= 30 the implied dirs are always
    /// sent (flagged), regardless of this field.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:743` - `{"no-implied-dirs", 0, POPT_ARG_VAL, &implied_dirs, 0, ...}`
    /// - `flist.c:2857-2858` - protocol >= 30 force-on
    /// - `flist.c:3081` - `else if (implied_dirs && ...)` send gate
    pub no_implied_dirs: bool,
    /// Keep partially transferred files (`P` flag, `--partial`).
    pub partial: bool,
    /// Update only newer files (`u` flag, `--update`).
    pub update: bool,
    /// Preserve creation times (`N` flag, `--crtimes`).
    pub crtimes: bool,
    /// Ignore modification times for quick-check (`I` flag, `--ignore-times`).
    pub ignore_times: bool,
    /// Copy symlinks as the referent file/dir (`L` flag, `--copy-links`).
    pub copy_links: bool,
    /// Treat dest-side directory symlinks as the directories they point to
    /// (`K` flag, `--keep-dirlinks`).
    ///
    /// Upstream: options.c:735 `{"keep-dirlinks", 'K', ...}` and
    /// generator.c:2153 `gen_entry_stat(fname, file, &sx.st, keep_dirlinks && is_dir)`.
    /// On the receiver this prevents replacing a destination symlink-to-dir
    /// with a real directory and lets per-file operations (basis open, chmod
    /// of the file leaf) follow the dir-symlink instead of being refused by
    /// the dirfd sandbox. Covered by `testsuite/symlink-dirlink-basis.test`.
    pub keep_dirlinks: bool,
    /// Follow symlinks that point at directories on the sender (`k` flag,
    /// `--copy-dirlinks`).
    ///
    /// Upstream: options.c:735 `{"copy-dirlinks", 'k', ...}`. Sender-only
    /// semantics: the file list reports each dir-symlink as the directory
    /// it resolves to. Captured here so the server-side sender process
    /// honours `-k` when the client requested it.
    pub copy_dirlinks: bool,
    /// Copy unsafe symlinks as files (long-form `--copy-unsafe-links`).
    ///
    /// Not part of the compact flag string; set via long-form args.
    pub copy_unsafe_links: bool,
    /// Ignore symlinks that point outside the source tree (long-form `--safe-links`).
    ///
    /// Not part of the compact flag string; set via long-form args.
    pub safe_links: bool,
    /// Append data onto shorter files (long-form `--append`).
    ///
    /// Not part of the compact flag string; set via long-form args.
    pub append: bool,
    /// Re-verify the existing prefix by folding it into the whole-file
    /// checksum (`--append-verify`, upstream `append_mode == 2`).
    ///
    /// Implies [`append`](Self::append). When set, both sender and receiver
    /// `sum_update()` the bytes already present on disk so a corrupted prefix
    /// fails the whole-file checksum and triggers a full re-transmit. Plain
    /// `--append` (`append_mode == 1`) trusts the prefix and never sums it.
    ///
    /// Upstream: `options.c:774` (`append_mode = 2`), `match.c:469` and
    /// `receiver.c:556` (`if (append_mode == 2)` prefix `sum_update`).
    pub append_verify: bool,
    /// Make backups before overwriting (`b` flag, `--backup`).
    ///
    /// Upstream: `options.c:3361` - `argstr[x++] = 'b'`.
    pub backup: bool,
    /// Fuzzy basis file matching level (`y` flag, `--fuzzy`).
    ///
    /// - 0: disabled
    /// - 1: search destination directory for similar files (`-y`)
    /// - 2: also search reference directories (`-yy`)
    ///
    /// Each `y` in the compact flag string increments this counter,
    /// matching upstream `options.c:1966` - `fuzzy_basis++`.
    pub fuzzy_level: u8,
    /// Prune empty directories from destination (`m` flag, `--prune-empty-dirs`).
    pub prune_empty_dirs: bool,
    /// Incremental recursion mode (`i` flag, `--inc-recursive`).
    ///
    /// When enabled, file lists are processed incrementally as entries arrive
    /// rather than waiting for the complete list. This reduces startup latency
    /// for large directory transfers.
    pub incremental_recursion: bool,
    /// Remove source files after successful transfer (long-form `--remove-source-files`).
    ///
    /// Not part of the compact flag string; set via long-form args (upstream
    /// `options.c:3731-3732` emits `--remove-source-files` whenever the client
    /// requested it). When true, the sender unlinks each source file after the
    /// receiver acknowledges a successful transfer.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:410` `successful_send()` - performs the unlink
    /// - `options.c:91` - `remove_source_files` global definition
    pub remove_source_files: bool,
    /// The removal was asked for with the deprecated `--remove-sent-files`
    /// spelling (upstream `remove_source_files == 2`); only ever set together
    /// with [`remove_source_files`](Self::remove_source_files).
    ///
    /// The generator then confirms only what was sent, not the entries it
    /// found already in place.
    ///
    /// upstream: options.c:785 - `--remove-sent-files` stores 2;
    /// generator.c:2414, :2504, :2547, :2634, :2735 test `== 1`.
    pub remove_sent_files: bool,

    /// Treat device files as regular files and stream their contents
    /// (long-form `--copy-devices`).
    ///
    /// Sender-side only. Not part of the compact flag string. When set and the
    /// sender encounters a block/char device, the file-list entry is emitted as
    /// a regular file (mode `S_IFREG | perms`, mtime "now", size = the device's
    /// readable byte length) and the device is read as a byte stream, so the
    /// receiver materialises a plain file holding the device contents rather
    /// than a device node.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1859-1868` `make_file()` - `copy_devices && am_sender &&
    ///   IS_DEVICE(st.st_mode)` converts the entry to `S_IFREG | ACCESSPERMS`,
    ///   sets `st_mtime = time(NULL)`, and records `get_device_size()`.
    /// - `sender.c:831-838` - re-opens the device and streams its bytes.
    /// - `options.c:3736` - `if (copy_devices && !am_sender)` forwards the flag
    ///   to the remote peer only on a pull, so the local sender must carry it
    ///   in-process on a push.
    pub copy_devices: bool,

    /// Create missing destination path components (long-form `--mkpath`).
    ///
    /// Not part of the compact flag string; forwarded by the sending client
    /// only (upstream `options.c:3745-3746` - `if (mkpath_dest_arg &&
    /// am_sender) args[ac++] = "--mkpath"`). Gates the receiver's dest-arg
    /// path creation: without it, upstream `main.c:871` does a single
    /// `do_mkdir(dest_path)` (which fails when an ancestor is missing); with
    /// it, `main.c:791` calls `make_path()` to create the whole chain.
    pub mkpath: bool,

    /// Omit directory modification times (long-form `--omit-dir-times` / `-O`).
    ///
    /// Receiver-side only. Not part of the compact flag string: upstream
    /// `options.c:3376-3377` packs `'O'` into `server_options` only inside the
    /// `if (am_sender)` block, so on a pull the flag is never sent over the
    /// wire and the local client (which IS the receiver) must apply it itself.
    /// When set, the receiver skips a directory's mtime both at creation
    /// (upstream `rsync.c:745` - `omit_dir_times && S_ISDIR` sets
    /// `ATTRS_SKIP_MTIME`) and in the final retouch pass (upstream
    /// `generator.c:3279` - `need_retouch_dir_times = preserve_mtimes &&
    /// !omit_dir_times`).
    pub omit_dir_times: bool,

    /// Omit symlink modification times (long-form `--omit-link-times` / `-J`).
    ///
    /// Receiver-side only. Not part of the compact flag string built by
    /// `build_server_flag_string`: upstream `options.c:3443-3444` packs `'J'`
    /// into `server_options` only inside the `if (am_sender)` block, so on a
    /// pull the flag is never sent over the wire and the local client (which IS
    /// the receiver) must apply it itself. When set, the receiver skips a
    /// symlink's mtime, mirroring upstream `rsync.c:745-746` where `omit_link_times
    /// && S_ISLNK` adds `ATTRS_SKIP_MTIME | ATTRS_SKIP_ATIME | ATTRS_SKIP_CRTIME`
    /// in `set_file_attrs()`.
    pub omit_link_times: bool,

    /// Preserve executability (long-form `--executability` / `-E`).
    ///
    /// Receiver-side in effect, but it reaches the receiver by two different
    /// routes. Upstream `options.c:3422-3423` packs `'E'` into
    /// `server_options` inside the `else if (preserve_executability &&
    /// am_sender)` branch: on a **push** the flag rides the compact string to
    /// the remote server, which is the receiver, so the flag parser has to
    /// accept it; on a **pull** it is never sent, because the local client IS
    /// the receiver and applies it itself. When set without `--perms`, the
    /// receiver copies only the executability bits from the source mode,
    /// mirroring upstream `rsync.c:469-485` (`dest_mode()` layers `-E` on
    /// top when `!preserve_perms`).
    pub preserve_executability: bool,

    /// Engage the opt-in parallel sender-side delta scan for large files
    /// (long-form `--parallel-delta-scan`).
    ///
    /// Local sender-side optimization only: it is **not** part of the compact
    /// flag string and is never forwarded to a remote peer, because it changes
    /// nothing on the wire when the eligibility gate holds. When set, the
    /// generator may split a large, duplicate-free basis file's delta scan
    /// across multiple cores (see
    /// `generator::delta_context::SenderDeltaContext::generate_chunked`). Defaults
    /// to off; the gate additionally requires a duplicate-free basis so the
    /// emitted token stream stays identical to the sequential scan for the
    /// eligible inputs (matched/literal counts and reconstruction are identical
    /// on every input; the literal-token wire framing can differ by a few bytes
    /// at a rare range-boundary seam). Never advertised as producing
    /// byte-identical output on arbitrary inputs.
    pub parallel_delta_scan: bool,

    /// Apply the built-in CVS-ignore rule set (`C` flag, `--cvs-exclude`).
    ///
    /// Sender-side in effect. Upstream `options.c:3439-3440` packs `'C'` into
    /// the compact string whenever `cvs_exclude` is set, on both a push and a
    /// pull. On a **pull** the remote server is the sender and the CVS rules
    /// are NOT transmitted over the wire (`exclude.c:1971` gates the send on
    /// `am_sender`, which the pulling client is not); instead the server must
    /// re-derive them locally, exactly as upstream `recv_filter_list()` does
    /// when `am_sender` (`exclude.c:2008-2012`, appending `:C` then `-C` after
    /// the received rules). Without decoding `C` here the server-sender ran
    /// with `cvs_exclude` off and transferred `CVS/`, `*.o`, `.cvsignore`
    /// matches that upstream skips. On a **push** the client sends the CVS
    /// rules over the wire, so the flag rides along but adds nothing extra.
    pub cvs_exclude: bool,

    /// Info flags after the first `.` separator.
    pub info_flags: InfoFlags,
}

/// Per-file output state derived from the client's genuine `--info`/`--itemize`
/// request.
///
/// These are NOT decoded from the compact server flag string: the `-e.<caps>`
/// suffix carries protocol capability letters (compat.c:754-770), not `--info`
/// output flags. Upstream sends the output request as separate long-form args
/// (`--log-format=%i`, options.c:3500-3509), so every field here is set from
/// those long-form args or the client config, never from the packed flag
/// letters.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct InfoFlags {
    /// Itemize changes (`i` info flag).
    pub itemize: bool,
    /// Surface itemize rows for unchanged entries.
    ///
    /// Set when the client requested `-i` at least twice
    /// (`stdout_format_has_i > 1`) or `--info=name2`. Mirrors upstream's
    /// `itemize()` emit gate `... || stdout_format_has_i > 1 || INFO_GTE(NAME, 2)`
    /// (generator.c:671): an up-to-date file whose `iflags` carry no
    /// significant bits still prints a `.f         ` / `.d         ` row.
    pub itemize_unchanged: bool,
    /// A custom client `--out-format` is active, so the client renders per-file
    /// output from collected events.
    ///
    /// On a push the local sender must emit an itemize row for every logged
    /// entry (not just under `-i`/`-v`) so the client can apply the template,
    /// mirroring upstream `log_item()` firing whenever `stdout_format` is set
    /// (log.c:1149-1150).
    pub out_format_active: bool,
    /// The client's resolved per-file format carries the `%i` directive
    /// (upstream `stdout_format_has_i`): true under `-i` with the default
    /// `"%i %n%L"`, or a custom `--out-format` whose string contains `%i`, and
    /// false for an explicit `--out-format` that omits `%i` even under `-i`.
    ///
    /// Gates the receiver's `created directory <dest>` notice, which upstream
    /// prints on a dest-creating pull when `INFO_GTE(NAME,1) || stdout_format_has_i`
    /// (main.c:883). Without this the notice was tied to the `-i` flag alone
    /// and was dropped under a custom `%i`-bearing `--out-format`.
    pub out_format_forwards_i: bool,
    /// The client forwarded a `--log-format`, so upstream's `stdout_format`
    /// is set on this server (options.c:3498-3510 sends it on a push).
    pub log_format: bool,
}

impl InfoFlags {
    /// Whether this server reports each deletion to the client as a
    /// `MSG_DELETED` frame.
    ///
    /// upstream: log.c:1192-1201 `log_delete()` sends the name only under
    /// `INFO_GTE(DEL, 1) || stdout_format`, since the generator may not be
    /// able to flush those frames before the sender's file list is complete;
    /// options.c:2992-2995 sets `stdout_format` from `INFO_GTE(NAME, 1)` when
    /// no format arrived. Reads this thread's output levels, so call it once
    /// they are applied.
    #[must_use]
    pub fn reports_deletions(&self) -> bool {
        self.log_format
            || logging::info_gte(logging::InfoFlag::Del, 1)
            || logging::info_gte(logging::InfoFlag::Name, 1)
    }
}

impl ParsedServerFlags {
    /// Returns upstream's `do_xfers`: whether file data and the per-item
    /// fields that ride with it (sum heads, xattr requests and values) are
    /// exchanged.
    ///
    /// Only `-n` clears it. `--only-write-batch` forces `dry_run` after
    /// `do_xfers` was computed, so it stays set there.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2988-2989` - `if (dry_run) do_xfers = 0;`
    /// - `main.c:2162-2163` - `if (write_batch < 0) dry_run = 1;`
    #[must_use]
    pub const fn do_xfers(&self) -> bool {
        !self.dry_run || self.only_write_batch
    }

    /// Returns whether the receiver must suppress all destination-side writes.
    ///
    /// True for both dry-run (`-n`) and list-only mode. Upstream gates every
    /// filesystem mutation on `!dry_run` and additionally suppresses the
    /// receiver entirely under `list_only` (the generator only renders the
    /// flist). Both modes leave the destination untouched - no mkdir, no
    /// metadata, no symlinks, no hardlinks, no data, no delayed updates.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2772` - `list_only` implies no transfers
    /// - `generator.c:2020` - `list_file_entry()` without per-file requests
    #[must_use]
    pub const fn skip_dest_writes(&self) -> bool {
        self.dry_run || self.list_only
    }

    /// Clears feature-gated flags that are not supported in this build.
    ///
    /// When the remote peer requests ACL preservation (`-A`) or extended
    /// attribute preservation (`-X`), but this binary was compiled without
    /// the corresponding feature (`acl` or `xattr`), the flag is cleared
    /// and the feature name is returned so the caller can emit a warning.
    ///
    /// Deviation from upstream: `options.c:2292-2318` refuses `-A` / `-X`
    /// with an error when `SUPPORT_ACLS` / `SUPPORT_XATTRS` is not compiled
    /// in; this warns and continues without the unsupported feature.
    ///
    /// # Returns
    ///
    /// A `Vec` of human-readable feature names that were requested but
    /// disabled (e.g., `["ACLs", "xattrs"]`). Empty when all requested
    /// features are available.
    pub fn clear_unsupported_features(&mut self) -> Vec<&'static str> {
        #[allow(unused_mut)] // REASON: mutated when acl or xattr features are not enabled
        let mut cleared = Vec::new();

        #[cfg(not(all(any(unix, windows), feature = "acl")))]
        if self.acls {
            self.acls = false;
            cleared.push("ACLs");
        }

        #[cfg(not(all(unix, feature = "xattr")))]
        if self.xattrs {
            self.xattrs = false;
            self.xattrs_level = 0;
            cleared.push("xattrs");
        }

        cleared
    }

    /// Parses a compact flag string like `-logDtpre.iLsfxC`.
    ///
    /// Returns an error if the string doesn't start with `-` or contains
    /// invalid characters.
    pub fn parse(flag_string: &str) -> Result<Self, ParseFlagError> {
        let bytes = flag_string.as_bytes();
        if bytes.is_empty() || bytes[0] != b'-' {
            return Err(ParseFlagError::MissingLeadingDash);
        }

        let mut flags = Self::default();

        // Split the bundle into the two namespaces upstream's popt keeps apart,
        // rather than scanning one flat string.
        //
        // upstream: options.c:889 `{"rsh", 'e', POPT_ARG_STRING, &shell_cmd, 0,
        // 0, 0}` - `-e` TAKES AN ARGUMENT, so popt binds everything after it as
        // a VALUE and it never re-enters option scanning. `-v` by contrast is
        // `POPT_ARG_NONE` and is counted. The two namespaces happen to share the
        // letter `v`: as an option it increments `verbose`; inside the `-e`
        // argument it is `strchr(client_info, 'v')` -> `do_negotiated_strings`
        // + `CF_VARINT_FLIST_FLAGS` (compat.c:766-769). Collapsing them is what
        // lets a filter over the flat string mistake one for the other.
        //
        // The split point is the first `e`: `maybe_add_e_option`
        // (options.c:3780) is the only writer of an `e` into `argstr`, and it
        // appends last (options.c:3458) after every transfer letter, so the
        // first `e` is always the capability introducer. The payload after it is
        // upstream's `client_info` (compat.c:170-174) - opaque bytes that only
        // `setup::capability` decodes, never option letters. Splitting at `e`
        // rather than at the `.` also keeps a pre-release peer's `-e32.1iLsfx...`
        // version prefix (options.c:3784) out of the transfer-letter scan.
        let letters = match bytes[1..].iter().position(|&byte| byte == b'e') {
            Some(pos) => {
                // upstream: popt sets `shell_cmd` when `-e` carries an argument.
                flags.rsh = true;
                &bytes[1..=pos]
            }
            // No `-e` at all: either a protocol 28/29 peer, for which
            // `maybe_add_e_option` emits nothing (options.c:3777), or a
            // malformed bundle. A bare `.` with no preceding `e` is the second
            // case - popt would reject `.` as an unknown option and abort, so
            // stop there rather than feed a payload to the letter scan.
            None => match bytes[1..].iter().position(|&byte| byte == b'.') {
                Some(dot) => &bytes[1..=dot],
                None => &bytes[1..],
            },
        };

        for &byte in letters {
            flags.parse_transfer_flag(byte);
        }

        if flags.archive {
            flags.recursive = true;
            flags.links = true;
            flags.perms = true;
            flags.times = true;
            flags.group = true;
            flags.owner = true;
            flags.devices = true;
            flags.specials = true;
        }

        Ok(flags)
    }

    const fn parse_transfer_flag(&mut self, byte: u8) {
        match byte {
            b'l' => self.links = true,
            b'o' => self.owner = true,
            b'g' => self.group = true,
            b'D' => {
                self.devices = true;
                self.specials = true;
            }
            b't' => self.times = true,
            b'U' => self.atimes = true,
            b'p' => self.perms = true,
            b'r' => self.recursive = true,
            b'a' => self.archive = true,
            b'v' => {
                self.verbose = true;
                self.verbose_level = self.verbose_level.saturating_add(1);
            }
            b'q' => self.quiet = true,
            b'z' => self.compress = true,
            b'c' => self.checksum = true,
            b'H' => self.hard_links = true,
            b'I' => self.ignore_times = true,
            b'A' => self.acls = true,
            // upstream: options.c:2311 `preserve_xattrs++` - the level is a
            // count, doubled onto the wire as `-XX` by options.c:3429-3432.
            b'X' => {
                self.xattrs = true;
                if self.xattrs_level < 2 {
                    self.xattrs_level += 1;
                }
            }
            // upstream: 'n' = dry_run (!do_xfers), NOT numeric_ids.
            // numeric_ids is long-form only (options.c:3650 sends --numeric-ids).
            b'n' => self.dry_run = true,
            // upstream: 'd' = --dirs (xfer_dirs without recursion), NOT delete.
            // delete is long-form only (options.c:3572-3581 sends --delete-*).
            b'd' => self.dirs = true,
            b'W' => self.whole_file = true,
            b'S' => self.sparse = true,
            b'x' => self.one_file_system = self.one_file_system.saturating_add(1),
            b'R' => self.relative = true,
            b'P' => self.partial = true,
            b'u' => self.update = true,
            // upstream: options.c:3360-3361 - 'b' = backup.
            b'b' => self.backup = true,
            b'N' => self.crtimes = true,
            // upstream: options.c:3376-3379 - `if (am_sender) { if (omit_dir_times
            // > 0) 'O'; if (omit_link_times) 'J'; }`. On a push the local client is
            // the sender, so 'O'/'J' ride to the remote server (the receiver),
            // which must skip re-setting a directory's / symlink's mtime
            // (rsync.c:745-746 adds ATTRS_SKIP_MTIME for `omit_dir_times && S_ISDIR` /
            // `omit_link_times && S_ISLNK`; generator.c:3279 gates
            // need_retouch_dir_times on !omit_dir_times). Without parsing them a
            // pushed -O/-J left the server preserving the source dir/symlink
            // mtimes instead of leaving them at "now".
            b'O' => self.omit_dir_times = true,
            b'J' => self.omit_link_times = true,
            // upstream: options.c:3422-3423 - `'E'` rides the compact flag
            // string in the `else if (preserve_executability && am_sender)`
            // branch, i.e. on a *push*, where the remote server IS the
            // receiver and has to honour it. (On a pull the local client is
            // the receiver and applies `-E` itself, which is why the field's
            // doc calls it receiver-side.) Without parsing it a pushed `-E`
            // left the server receiver with executability preservation off:
            // it neither copied the exec bit nor reported the `p` column.
            b'E' => self.preserve_executability = true,
            // upstream: options.c:727 - 'L' = copy_links (resolve symlinks).
            b'L' => self.copy_links = true,
            // upstream: options.c:735 - 'K' = keep_dirlinks (preserve
            // destination dir-symlinks instead of replacing them). The
            // receiver also routes path-based chmod through the
            // keep_dirlinks bypass so the leaf chmod follows the
            // symlinked parent. Without parsing this, the
            // server runs as if --keep-dirlinks was off and every per-
            // file operation on `dir/file` (basis open, chmod) is
            // refused by the dirfd sandbox because `dir` is a symlink.
            b'K' => self.keep_dirlinks = true,
            // upstream: options.c:735 - 'k' = copy_dirlinks (sender-side
            // follow dir-symlinks). Sender-only knob; recorded for parity
            // so the server-side sender process honours -k.
            b'k' => self.copy_dirlinks = true,
            // upstream: options.c:1966 - fuzzy_basis++ for each 'y'
            b'y' => self.fuzzy_level = self.fuzzy_level.saturating_add(1),
            b'm' => self.prune_empty_dirs = true,
            // upstream: options.c:3439-3440 - `if (cvs_exclude) argstr = 'C'`.
            // A pulling client forwards `C` so the server-sender re-derives the
            // CVS-ignore rules itself (they are not sent on a pull); the
            // generator wires this into its filter chain via
            // `receive_filter_list_if_server`.
            b'C' => self.cvs_exclude = true,
            // Deliberately NOT stored here (each still falls through):
            //  - `s` (options.c:3349-3350, `--secluded-args`) is detected by the
            //    dedicated `detect_secluded_args_flag` scan in the CLI server
            //    entry, which switches argv reading to the protected stream;
            //    routing it through this struct would be redundant.
            //  - `q` (options.c:3358-3359, `--quiet`, sent only when
            //    `quiet && msgs2stderr`) suppresses the sender's own progress
            //    chatter; oc has no such server-side chatter to gate, so it is
            //    cosmetic with no observable effect to reproduce.
            // Unknown flags are ignored for forward compatibility.
            _ => {}
        }
    }
}

/// Error returned when parsing a flag string fails.
#[derive(Debug, Clone, Eq, PartialEq, Error)]
pub enum ParseFlagError {
    /// The flag string did not start with a leading `-`.
    #[error("flag string must start with '-'")]
    MissingLeadingDash,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typical_rsync_flag_string() {
        let flags = ParsedServerFlags::parse("-logDtpre.iLsfxC").unwrap();

        assert!(flags.links);
        assert!(flags.owner);
        assert!(flags.group);
        assert!(flags.devices);
        assert!(flags.specials);
        assert!(flags.times);
        assert!(flags.perms);
        assert!(flags.recursive);
        assert!(flags.rsh);

        // The `.iLsfxC` suffix is the `-e` capability payload (compat.c:170-174,
        // 754-770), NOT `--info` output flags: it must leave every info field at
        // its default. Genuine itemize/output rides `--log-format=%i`
        // (options.c:3500-3509), decoded elsewhere.
        assert_eq!(flags.info_flags, InfoFlags::default());
    }

    /// `do_xfers` decides whether sum heads, xattr requests and xattr values
    /// are on the wire, so both peers must derive it alike: `-n` clears it
    /// (options.c:2988-2989) and `--only-write-batch`, which only forces
    /// `dry_run` afterwards (main.c:2162-2163), leaves it set.
    #[test]
    fn do_xfers_follows_dry_run_but_not_only_write_batch() {
        let flags = |dry_run, only_write_batch| ParsedServerFlags {
            dry_run,
            only_write_batch,
            ..ParsedServerFlags::default()
        };
        assert!(flags(false, false).do_xfers());
        assert!(!flags(true, false).do_xfers(), "-n exchanges no file data");
        assert!(
            flags(true, true).do_xfers(),
            "--only-write-batch still exchanges sum heads and xattr values"
        );
    }

    /// The `-e.<caps>` capability suffix must never be decoded as `--info`
    /// output flags. Upstream's `client_info` (compat.c:170-174) is only
    /// `strchr`-scanned for protocol capability letters (compat.c:754-770); the
    /// `i` letter is `CF_INC_RECURSE`, not `--itemize`, and `L/s/f/x/C/v/u` are
    /// likewise capabilities. Output requests reach the server as separate
    /// long-form args (`--log-format=%i`, options.c:3500-3509). Before the fix
    /// these letters flowed through `parse_info_flag`, so a pull/push flag string
    /// spuriously set `info_flags.itemize` from the inc-recurse `i` capability.
    #[test]
    fn capability_suffix_letters_are_not_info_flags() {
        // Upstream release capability string on a pull/push (options.c:3770-3798).
        let with_caps = ParsedServerFlags::parse("-logDtpre.LsfxCIvu").unwrap();
        assert_eq!(
            with_caps.info_flags,
            InfoFlags::default(),
            "capability letters must not set any info-output flag"
        );

        // The inc-recurse capability `i` must not be read as `--itemize`.
        let with_inc_recurse = ParsedServerFlags::parse("-logDtpre.iLsfxCIvu").unwrap();
        assert!(
            !with_inc_recurse.info_flags.itemize,
            "the inc-recurse `i` capability is not the itemize output flag"
        );
        assert_eq!(with_inc_recurse.info_flags, InfoFlags::default());

        // The private oc `Z` consecutive-match capability letter is likewise
        // inert here - it is negotiated by `setup::capability`, not an info flag.
        let with_private = ParsedServerFlags::parse("-logDtpre.LsfxCIvuZ").unwrap();
        assert_eq!(with_private.info_flags, InfoFlags::default());

        // The surrounding real transfer letters still parse across all three.
        for flags in [&with_caps, &with_inc_recurse, &with_private] {
            assert!(flags.links);
            assert!(flags.recursive);
            assert!(
                flags.rsh,
                "`e` still sets rsh before the capability payload"
            );
        }
    }

    /// The `-e` argument boundary is the `e`, not the `.`.
    ///
    /// upstream: options.c:889 `{"rsh", 'e', POPT_ARG_STRING, &shell_cmd, ...}` -
    /// popt binds EVERYTHING after `-e` as the option's argument. A pre-release
    /// peer emits its `VER.SUB` in front of the capability letters
    /// (`maybe_add_e_option`, options.c:3784: `snprintf(buf + x, ..., "%d.%d",
    /// PROTOCOL_VERSION, SUBPROTOCOL_VERSION)`), so the payload can begin with
    /// digits and the `.` is no longer the first byte after the `e`. Stopping the
    /// transfer-letter scan at the `.` instead would feed those digits to
    /// `parse_transfer_flag`; stopping at the `e` is what upstream does.
    #[test]
    fn pre_release_version_prefix_is_part_of_the_e_argument() {
        // `-e32.1<caps>` - a 3.5.0dev-style peer advertising protocol 32 sub 1.
        let flags = ParsedServerFlags::parse("-logDtpre32.1iLsfxCIvu").unwrap();

        assert!(flags.rsh, "the `-e` argument is present");
        assert!(flags.links && flags.owner && flags.group && flags.recursive);
        assert_eq!(
            flags.verbose_level, 0,
            "no `-v` was requested: the `v` lives inside the -e argument",
        );
        assert_eq!(
            flags.info_flags,
            InfoFlags::default(),
            "nothing after the `e` may reach the option-letter scan",
        );
    }

    /// Sanity floor for the guard above: a genuine itemize request, modeled the
    /// way it actually reaches the server (as an explicit `info_flags.itemize`,
    /// set from the long-form `--log-format=%i` in the CLI/daemon server path),
    /// does set the output flag - so the guard is not vacuously green because
    /// nothing can ever set it.
    #[test]
    fn genuine_info_itemize_still_sets_the_flag() {
        let mut flags = ParsedServerFlags::parse("-logDtpre.iLsfxCIvu").unwrap();
        assert!(!flags.info_flags.itemize);
        flags.info_flags.itemize = true;
        assert!(flags.info_flags.itemize);
    }

    /// GUARD: a `--server` compact flag string carrying the
    /// sender-side omit-times letters must set `omit_dir_times`/`omit_link_times`
    /// so the receiver honours the client-negotiated request. Upstream
    /// `server_options()` packs `'O'` (omit_dir_times) and `'J'` (omit_link_times)
    /// on a push (options.c:3376-3379); the oc receiver must decode them so a
    /// pushed `-O`/`-J` leaves the destination dir/symlink mtime at "now" rather
    /// than copying the source mtime. Before the fix these letters fell through
    /// `_ => {}` and were silently dropped (measured: oc-oc push preserved the
    /// source mtimes while upstream did not).
    #[test]
    fn parses_omit_dir_and_link_times_letters() {
        let flags = ParsedServerFlags::parse("-lOJogDtpre.iLsfxC").unwrap();

        assert!(flags.omit_dir_times, "'O' must set omit_dir_times");
        assert!(flags.omit_link_times, "'J' must set omit_link_times");
        // The surrounding letters still parse (O/J are not swallowing them).
        assert!(flags.links);
        assert!(flags.owner);
        assert!(flags.group);
        assert!(flags.times);
        assert!(flags.recursive);
    }

    /// A flag string without `O`/`J` must leave both omit-times knobs off, so
    /// the guard above cannot pass vacuously.
    #[test]
    fn omit_times_default_off_without_letters() {
        let flags = ParsedServerFlags::parse("-logDtpre.iLsfxC").unwrap();

        assert!(!flags.omit_dir_times);
        assert!(!flags.omit_link_times);
    }

    #[test]
    fn parses_archive_mode() {
        let flags = ParsedServerFlags::parse("-av").unwrap();

        assert!(flags.archive);
        assert!(flags.verbose);
        // Archive (-a) implies -rlptgoD.
        assert!(flags.recursive);
        assert!(flags.links);
        assert!(flags.perms);
        assert!(flags.times);
        assert!(flags.group);
        assert!(flags.owner);
        assert!(flags.devices);
        assert!(flags.specials);
    }

    #[test]
    fn parses_minimal_flags() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert!(flags.recursive);
        assert!(!flags.links);
        assert!(!flags.verbose);
        assert_eq!(flags.verbose_level, 0);
    }

    /// upstream: options.c:3358-3359 - a quiet client packs `q`; the server
    /// must see it to drop FINFO before framing (log.c:613-615).
    #[test]
    fn parses_quiet_from_packed_flags() {
        assert!(ParsedServerFlags::parse("-vq").unwrap().quiet);
        assert!(!ParsedServerFlags::parse("-v").unwrap().quiet);
    }

    #[test]
    fn counts_verbose_level_from_packed_flags() {
        // upstream sends `-vv` as packed `v` letters in the server flag
        // string; the count must survive so info.name reaches 2 (INFO_GTE
        // NAME 2) and `-ivv` surfaces unchanged itemize rows. The `v` inside
        // the trailing `-e.` capability section (`iLsfxCIvu`) must NOT count.
        assert_eq!(ParsedServerFlags::parse("-v").unwrap().verbose_level, 1);
        assert_eq!(ParsedServerFlags::parse("-vv").unwrap().verbose_level, 2);
        assert_eq!(ParsedServerFlags::parse("-vvv").unwrap().verbose_level, 3);
        let packed = ParsedServerFlags::parse("-vvlogDtpre.iLsfxCIvu").unwrap();
        assert_eq!(packed.verbose_level, 2);
        assert!(packed.verbose);
    }

    #[test]
    fn parses_empty_info_section() {
        let flags = ParsedServerFlags::parse("-logDtpre.").unwrap();
        assert!(flags.links);
        assert!(!flags.info_flags.itemize);
    }

    #[test]
    fn rejects_missing_leading_dash() {
        let result = ParsedServerFlags::parse("logDtpre");
        assert_eq!(result.unwrap_err(), ParseFlagError::MissingLeadingDash);
    }

    /// `-XX` must survive the flag string as a level, not collapse onto the
    /// `xattrs` bool: the sender consults `preserve_xattrs < 2` to decide
    /// whether the `rsync.%FOO` fake-super store reaches the wire
    /// (`xattrs.c:277`). Losing the count here makes `-XX` a synonym for `-X`.
    #[test]
    fn xattrs_level_counts_doubled_x() {
        assert_eq!(ParsedServerFlags::parse("-rlt").unwrap().xattrs_level, 0);

        let single = ParsedServerFlags::parse("-rltX").unwrap();
        assert!(single.xattrs);
        assert_eq!(single.xattrs_level, 1);

        let double = ParsedServerFlags::parse("-rltXX").unwrap();
        assert!(double.xattrs);
        assert_eq!(double.xattrs_level, 2);
    }

    /// Upstream caps the transmitted level at two letters (options.c:3429-3432),
    /// so a peer that sends more must not overflow the counter.
    #[test]
    fn xattrs_level_saturates_at_two() {
        assert_eq!(ParsedServerFlags::parse("-XXXX").unwrap().xattrs_level, 2);
    }

    #[test]
    fn ignores_unknown_flags() {
        let flags = ParsedServerFlags::parse("-rQZv").unwrap();
        assert!(flags.recursive);
        assert!(flags.verbose);
    }

    #[test]
    fn parses_checksum_and_compress() {
        let flags = ParsedServerFlags::parse("-cz").unwrap();
        assert!(flags.checksum);
        assert!(flags.compress);
    }

    #[test]
    fn parses_extended_attributes_and_acls() {
        let flags = ParsedServerFlags::parse("-AX").unwrap();
        assert!(flags.acls);
        assert!(flags.xattrs);
    }

    #[test]
    fn parses_fuzzy_flag() {
        let flags = ParsedServerFlags::parse("-ry").unwrap();
        assert!(flags.recursive);
        assert_eq!(flags.fuzzy_level, 1);
    }

    #[test]
    fn parses_double_fuzzy_flag() {
        let flags = ParsedServerFlags::parse("-ryy").unwrap();
        assert!(flags.recursive);
        assert_eq!(flags.fuzzy_level, 2);
    }

    #[test]
    fn fuzzy_level_defaults_to_zero() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert_eq!(flags.fuzzy_level, 0);
    }

    #[test]
    fn parses_prune_empty_dirs_flag() {
        let flags = ParsedServerFlags::parse("-rm").unwrap();
        assert!(flags.recursive);
        assert!(flags.prune_empty_dirs);
    }

    #[test]
    fn parses_single_one_file_system_flag() {
        let flags = ParsedServerFlags::parse("-rx").unwrap();
        assert!(flags.recursive);
        assert_eq!(flags.one_file_system, 1);
    }

    #[test]
    fn parses_double_one_file_system_flag() {
        let flags = ParsedServerFlags::parse("-rxx").unwrap();
        assert!(flags.recursive);
        assert_eq!(flags.one_file_system, 2);
    }

    #[test]
    fn one_file_system_not_set_by_default() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert_eq!(flags.one_file_system, 0);
    }

    #[test]
    fn parses_executability_flag_from_a_push_flag_string() {
        // upstream: options.c:3422-3423 - a pushing client packs 'E' into the
        // compact string, e.g. `--server -tEre.iLsfxCIvu`.
        let flags = ParsedServerFlags::parse("-tEre.iLsfxCIvu").unwrap();
        assert!(flags.preserve_executability);
        assert!(flags.times);
        assert!(flags.recursive);
        assert!(
            !ParsedServerFlags::parse("-tre.")
                .unwrap()
                .preserve_executability
        );
    }

    #[test]
    fn parses_crtimes_flag() {
        let flags = ParsedServerFlags::parse("-tN").unwrap();
        assert!(flags.times);
        assert!(flags.crtimes);
    }

    #[test]
    fn crtimes_not_set_by_default() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert!(!flags.crtimes);
    }

    #[test]
    fn parses_backup_flag() {
        let flags = ParsedServerFlags::parse("-rb").unwrap();
        assert!(flags.recursive);
        assert!(flags.backup);
    }

    /// The client emits `-K` in the compact flag string whenever
    /// `--keep-dirlinks` is active (upstream `options.c:3371-3372`). Without
    /// recognising the byte the receiver runs
    /// with `keep_dirlinks=false`, so the dirfd sandbox refuses every
    /// chmod through a destination dir-symlink and the
    /// `symlink-dirlink-basis` test fails before any delta transfer.
    #[test]
    fn parses_keep_dirlinks_flag() {
        let flags = ParsedServerFlags::parse("-KRlptv").unwrap();
        assert!(flags.keep_dirlinks);
        assert!(flags.relative);
        assert!(flags.links);
        assert!(flags.perms);
        assert!(flags.times);
        assert!(flags.verbose);
    }

    #[test]
    fn keep_dirlinks_not_set_by_default() {
        let flags = ParsedServerFlags::parse("-rlptv").unwrap();
        assert!(!flags.keep_dirlinks);
    }

    /// upstream: options.c:734 - 'k' is `--copy-dirlinks`, captured for
    /// parity even though it only affects the sender. The receiver
    /// process must still ignore unknown bytes silently rather than
    /// reject the flag string.
    #[test]
    fn parses_copy_dirlinks_flag() {
        let flags = ParsedServerFlags::parse("-rk").unwrap();
        assert!(flags.recursive);
        assert!(flags.copy_dirlinks);
        assert!(!flags.keep_dirlinks);
    }

    #[test]
    fn backup_not_set_by_default() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert!(!flags.backup);
    }

    /// `--remove-source-files` is long-form only and is propagated via the
    /// `remove_source_files` field on `ParsedServerFlags`. The compact flag
    /// parser does not set it; the field must default to `false`.
    ///
    /// upstream: options.c:91 - `remove_source_files` global definition.
    #[test]
    fn remove_source_files_not_set_by_default() {
        let flags = ParsedServerFlags::parse("-r").unwrap();
        assert!(!flags.remove_source_files);
    }

    /// When neither ACLs nor xattrs are requested, clearing unsupported features
    /// returns an empty list and leaves all flags unchanged.
    #[test]
    fn clear_unsupported_features_noop_when_not_requested() {
        let mut flags = ParsedServerFlags::parse("-r").unwrap();
        assert!(!flags.acls);
        assert!(!flags.xattrs);
        let cleared = flags.clear_unsupported_features();
        assert!(cleared.is_empty());
        assert!(!flags.acls);
        assert!(!flags.xattrs);
    }

    /// When ACLs are requested and the `acl` feature is compiled in (Unix),
    /// no clearing occurs. When the feature is absent, the flag is cleared
    /// and the feature name is returned.
    ///
    /// upstream: options.c:2292-2307 - SUPPORT_ACLS guard
    #[test]
    fn clear_unsupported_features_handles_acls() {
        let mut flags = ParsedServerFlags::parse("-A").unwrap();
        assert!(flags.acls);
        let cleared = flags.clear_unsupported_features();

        #[cfg(all(any(unix, windows), feature = "acl"))]
        {
            assert!(cleared.is_empty());
            assert!(flags.acls);
        }

        #[cfg(not(all(any(unix, windows), feature = "acl")))]
        {
            assert_eq!(cleared, vec!["ACLs"]);
            assert!(!flags.acls);
        }
    }

    /// When xattrs are requested and the `xattr` feature is compiled in (Unix),
    /// no clearing occurs. When the feature is absent, the flag is cleared
    /// and the feature name is returned.
    ///
    /// upstream: options.c:2309-2318 - SUPPORT_XATTRS guard
    #[test]
    fn clear_unsupported_features_handles_xattrs() {
        let mut flags = ParsedServerFlags::parse("-X").unwrap();
        assert!(flags.xattrs);
        let cleared = flags.clear_unsupported_features();

        #[cfg(all(unix, feature = "xattr"))]
        {
            assert!(cleared.is_empty());
            assert!(flags.xattrs);
        }

        #[cfg(not(all(unix, feature = "xattr")))]
        {
            assert_eq!(cleared, vec!["xattrs"]);
            assert!(!flags.xattrs);
        }
    }

    /// When both ACLs and xattrs are requested but the platform lacks support,
    /// both are cleared and reported.
    ///
    /// upstream: options.c:2292-2318 - both guards apply independently
    #[test]
    fn clear_unsupported_features_handles_both_acl_and_xattr() {
        let mut flags = ParsedServerFlags::parse("-AX").unwrap();
        assert!(flags.acls);
        assert!(flags.xattrs);
        let cleared = flags.clear_unsupported_features();

        for name in &cleared {
            assert!(
                *name == "ACLs" || *name == "xattrs",
                "unexpected cleared feature: {name}"
            );
        }

        #[cfg(all(any(unix, windows), feature = "acl"))]
        assert!(flags.acls, "ACLs should remain when feature is available");
        #[cfg(not(all(any(unix, windows), feature = "acl")))]
        assert!(!flags.acls, "ACLs should be cleared when feature is absent");

        #[cfg(all(unix, feature = "xattr"))]
        assert!(
            flags.xattrs,
            "xattrs should remain when feature is available"
        );
        #[cfg(not(all(unix, feature = "xattr")))]
        assert!(
            !flags.xattrs,
            "xattrs should be cleared when feature is absent"
        );
    }

    /// Clearing unsupported features is idempotent - calling it twice
    /// produces an empty result on the second call.
    #[test]
    fn clear_unsupported_features_idempotent() {
        let mut flags = ParsedServerFlags::parse("-AX").unwrap();
        let _ = flags.clear_unsupported_features();
        let second = flags.clear_unsupported_features();
        assert!(
            second.is_empty(),
            "second call should return empty: {second:?}"
        );
    }

    /// Other transfer flags are not affected by clear_unsupported_features.
    #[test]
    fn clear_unsupported_features_preserves_other_flags() {
        let mut flags = ParsedServerFlags::parse("-rAXz").unwrap();
        let _ = flags.clear_unsupported_features();
        assert!(flags.recursive, "recursive should be preserved");
        assert!(flags.compress, "compress should be preserved");
    }

    /// A pulling client packs `C` into the compact string (upstream
    /// `options.c:3439-3440`) so the server-sender re-derives the CVS excludes.
    /// Before this arm the byte fell through to `_ => {}` and
    /// `--cvs-exclude` was silently ignored on a pull from an oc server.
    #[test]
    fn parses_cvs_exclude_flag() {
        let flags = ParsedServerFlags::parse("-rltC").unwrap();
        assert!(flags.cvs_exclude);
        assert!(flags.recursive);
        // The real pull flag string carries `C` right before the `.` section.
        let packed = ParsedServerFlags::parse("-logDtprCe.iLsfxC").unwrap();
        assert!(packed.cvs_exclude);
    }

    #[test]
    fn cvs_exclude_off_by_default() {
        assert!(!ParsedServerFlags::parse("-rlt").unwrap().cvs_exclude);
    }

    /// The `s` (secluded-args) letter is intentionally not stored on this
    /// struct - the CLI server's dedicated secluded-args detection handles it.
    /// `q` sets only `quiet` (log.c:613-615 drops FINFO on a quiet server).
    /// Neither may set an unrelated flag, and the surrounding real flags must
    /// still parse.
    #[test]
    fn secluded_letter_is_inert_and_quiet_sets_only_quiet() {
        let flags = ParsedServerFlags::parse("-sqrlt").unwrap();
        assert!(flags.recursive);
        assert!(flags.links);
        assert!(flags.times);
        assert!(!flags.cvs_exclude);
        // No transfer flag is spuriously toggled by `s`/`q`.
        assert_eq!(
            flags,
            ParsedServerFlags {
                recursive: true,
                links: true,
                times: true,
                quiet: true,
                ..ParsedServerFlags::default()
            }
        );
    }
}

#[cfg(test)]
mod delivery_classification {
    use super::*;

    /// CLASS GUARD for the "long-form-only flag was never bridged" defect.
    ///
    /// `ParsedServerFlags` exists to be *parsed from the compact flag string*.
    /// That is what made the defect invisible three times: everything around a
    /// given field arrives for free, so a field the string CANNOT carry looks
    /// no different from one it can. `--preallocate`, `--remove-source-files`
    /// and (in `DeletionConfig`) `--ignore-errors` were each dropped this way.
    ///
    /// The exhaustive destructure below is the guard. Adding a field to
    /// `ParsedServerFlags` stops the build with `error[E0027]` until the author
    /// puts it in one of the four groups, which forces the question "how does
    /// this reach the peer, and the LOCAL receiver on a pull?" to be answered
    /// once, here, instead of being discovered by an operator.
    ///
    /// The classification was MEASURED, not inspected: each option was set on a
    /// `ClientConfig`, round-tripped through `build_server_flag_string` ->
    /// `from_flag_string_and_args`, then through `apply_common_server_flags`.
    /// An automated text-analysis pass over `parse()` was tried first and
    /// returned 44 of 56 fields as "never assigned", including `compress`,
    /// `delete` and `dry_run` - obviously wrong. That is why these are hand
    /// classifications: the automation gives a confidently incorrect answer.
    ///
    /// ⚠ `build_server_flag_string` alone is NOT the wire. It is role-agnostic
    /// on purpose, so measuring only through it makes the role-gated letters
    /// look absent when they are emitted one layer up. Group 3 below is exactly
    /// that set; check the role-aware emitters before concluding anything is
    /// missing from the wire.
    #[test]
    fn every_parsed_server_flags_field_is_classified() {
        #[allow(unused_variables)]
        let ParsedServerFlags {
            // -- DECODED FROM THE FLAG STRING (parse_transfer_flag assigns it,
            //    and build_server_flag_string emits the letter). ------------
            links,
            owner,
            group,
            devices,
            specials,
            times,
            atimes,
            perms,
            recursive,
            rsh,
            archive,
            verbose,
            verbose_level,
            quiet,
            compress,
            checksum,
            hard_links,
            acls,
            xattrs,
            xattrs_level,
            dry_run,
            dirs,
            whole_file,
            sparse,
            one_file_system,
            relative,
            update,
            crtimes,
            ignore_times,
            backup,
            cvs_exclude,

            // -- CARRIED BY apply_common_server_flags (no compact letter, so
            //    the string cannot deliver it and a bridge is mandatory). ---
            preallocate,
            remove_source_files,
            remove_sent_files,
            no_implied_dirs,
            copy_unsafe_links,
            safe_links,
            append,
            append_verify,
            copy_devices,
            info_flags,

            // -- EMITTED ONLY BY THE ROLE-AWARE EMITTERS. Upstream packs these
            //    inside the direction branches of server_options()
            //    (options.c:3370-3390 `if (am_sender) { K m O J y } else { L k
            //    }`, plus :3422-3423 `else if (preserve_executability &&
            //    am_sender) 'E'`), so the letter's presence depends on which
            //    side we are. `build_server_flag_string` is deliberately
            //    role-agnostic and therefore cannot pack them; the two emitters
            //    that know the role do:
            //    `core::client::remote::invocation::builder` (SSH argv) and
            //    `daemon_transfer::orchestration::arguments` (daemon argv,
            //    where upstream's `am_sender` is oc's `!is_sender`).
            //    A new field belonging here must be added to BOTH of those with
            //    upstream's own condition - not to build_server_flag_string, and
            //    not to the bridge, which would drop the role gate.
            keep_dirlinks,
            copy_dirlinks,
            copy_links,
            preserve_executability,
            fuzzy_level,
            omit_dir_times,
            omit_link_times,
            prune_empty_dirs,

            // -- ⚠ NEITHER MECHANISM. No compact letter, no bridge. Each needs
            //    a decision. `partial` is forwarded as a
            //    long arg so it is delivered, just not through these two.
            //    `parallel_delta_scan` is an oc extension with no upstream
            //    letter, so a bridge is its only possible route.
            //    `drop_devices` needs no decision: it is deliberately
            //    client-local, which is what makes the argv byte-identical.
            //    The server decodes `--drop-D` only so a restricted shell can
            //    inject it (upstream's rrsync forces it; see
            //    cli/src/frontend/server/flags.rs:478).
            partial,
            parallel_delta_scan,
            drop_devices,
            mkpath,
            incremental_recursion,
            msgs_to_stderr,
            numeric_ids,
            delete,
            //    `force` is delivered the way `partial` is: `server_options()`
            //    emits the long `--force` (options.c:3584-3585) and the server
            //    long-flag parser decodes it onto the config, while a pull
            //    bridges `ClientConfig::force_replacements()` onto the local
            //    receiver alongside `delete`.
            force,
            list_only,
            only_write_batch,
        } = ParsedServerFlags::default();
    }
}
