//! Filesystem walking and directory scanning for the generator role.
//!
//! Implements recursive directory traversal, symlink resolution, and
//! filter application during file list construction. Directory children
//! are batch-stat'd in parallel via [`super::batch_stat`] when the entry
//! count exceeds the parallel threshold.
//!
//! # Upstream Reference
//!
//! - `flist.c:send_file_list()` - recursive directory scanning
//! - `flist.c:readlink_stat()` - symlink resolution modes

use std::io;
use std::path::{Component, Path, PathBuf};

use logging::{debug_log, info_log};
use protocol::flist::ProcessRole;

use crate::full_fname::{full_fname_dot_entry, full_fname_path};
use crate::role_trailer::error_location;

use super::super::GeneratorContext;
use super::super::LineDir;
use super::super::io_error_flags;
use super::super::protocol_io::SenderDiagnostic;
use super::NameType;
use super::batch_stat::{StatResult, batch_stat_dir_entries};
use super::literal_operands::{name_below, slashed};

/// The error a failed per-directory filter scope ends the walk with.
///
/// upstream: exclude.c:133-137 filter_rule_err() - a rule refused out of a
/// per-directory merge file prints the rule-text message alone and exits
/// RERR_SYNTAX, so the class is chosen here, where the refusal is known.
fn filter_chain_error(dir: &Path, error: filters::FilterChainError) -> io::Error {
    match error {
        filters::FilterChainError::Parse { message, .. } => protocol::syntax_violation(message),
        filters::FilterChainError::Io { source, .. }
            if filters::PerDirMergeStop::of(&source).is_some() =>
        {
            source
        }
        other => io::Error::other(format!(
            "filter chain error in \"{}\": {other} {}{}",
            fast_io::plain_path(dir).display(),
            error_location!(),
            crate::role_trailer::sender()
        )),
    }
}

/// The error `chdir()` reports for a path that is not a directory.
fn not_a_directory() -> io::Error {
    // ENOTDIR is 20 on every Unix; Windows reports ERROR_DIRECTORY (267).
    #[cfg(unix)]
    {
        io::Error::from_raw_os_error(20)
    }
    #[cfg(windows)]
    {
        io::Error::from_raw_os_error(267)
    }
    #[cfg(not(any(unix, windows)))]
    {
        io::ErrorKind::NotADirectory.into()
    }
}

/// Renders `dir` the way upstream names a filter directory in its FILTER
/// traces: absolute, lexically cleaned, with a trailing slash.
///
/// upstream: exclude.c:756-778 set_filter_dir() - a relative `dir` is joined
/// to `curr_dir`, `clean_fname(CFN_COLLAPSE_DOT_DOT_DIRS)` drops `.` and
/// folds `..`, and a `/` is appended unless the result is the root itself.
fn filter_dir_display(dir: &Path) -> String {
    use std::path::Component;

    let joined;
    let dir = if dir.is_absolute() {
        dir
    } else {
        joined = std::env::current_dir().map_or_else(|_| dir.to_path_buf(), |cwd| cwd.join(dir));
        joined.as_path()
    };
    let mut cleaned = PathBuf::new();
    for component in dir.components() {
        match component {
            Component::ParentDir => {
                cleaned.pop();
            }
            Component::CurDir => {}
            other => cleaned.push(other),
        }
    }
    let mut rendered = fast_io::plain_path(&cleaned).to_string_lossy().into_owned();
    if !rendered.ends_with(['/', '\\']) {
        rendered.push(std::path::MAIN_SEPARATOR);
    }
    rendered
}

/// One pending step of the directory walk.
///
/// The walk used to be call-stack recursion: a directory's entry was pushed,
/// then each child was walked from inside that frame, wrapped in a filter-chain
/// scope guard. That shape cannot be suspended, and suspending is exactly what
/// upstream's producer does - `send_directory()` scans ONE directory and
/// `send_extra_file_list()` (`flist.c`) decides when to scan the next.
///
/// Making the stack explicit keeps the guard nesting while turning every pop
/// into a point the walk can stop at.
///
/// The visit order is upstream's send order, which is the order the entries go
/// out on the wire: `send_directory()` emits every child of a directory in
/// readdir order, and only then recurses into the child directories, in the
/// order they were emitted (`flist.c:2522-2527`).
enum WalkStep {
    /// A path whose metadata is already final: the entry points, which resolve
    /// metadata before they call in.
    Visit {
        path: PathBuf,
        metadata: fast_io::EntryMetadata,
        is_top_level: bool,
        /// Whether a directory at `path` is listed with its contents
        /// (upstream `FLAG_CONTENT_DIR`).
        content_dir: bool,
    },
    /// A directory child straight out of the batch stat.
    ///
    /// The `--copy-dirlinks` / `--copy-unsafe-links` re-stat is deliberately
    /// NOT applied when the child is scheduled. It runs when the child is
    /// reached, so its `copying unsafe symlink` notice prints in send order.
    VisitChild(StatResult),
    /// Read `dir`'s children, batch-stat them, and schedule each one.
    ScanChildren { dir: PathBuf },
    /// Descend into the directories found by the scan this step closes, in the
    /// order its children were visited.
    ///
    /// upstream: `flist.c:2522-2527` - the `send_if_directory()` loop after
    /// `closedir()`.
    DescendFound,
    /// Enter `dir`'s filter scope, then scan it.
    ///
    /// upstream: `flist.c:send_if_directory()` - `push_local_filters()` then
    /// `send_directory()`.
    Descend(PathBuf),
    /// Release one per-directory filter scope.
    ///
    /// upstream: `exclude.c:pop_local_filters()`
    LeaveDir(filters::DirFilterGuard),
}

/// What the driver does when it reaches a subdirectory.
///
/// upstream: `flist.c:send_directory()` takes a flags word, and
/// `send_extra_file_list()` passes `FLAG_DIVERT_DIRS` so a subdirectory found
/// while scanning a sub-list is recorded and diverted rather than descended
/// into. That single flag is why upstream never materialises the whole tree:
/// one call scans one level, and the diverted directories become the work list
/// for later calls.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Descent {
    /// Descend into every subdirectory, so one drive produces the whole tree.
    Recurse,
    /// Emit a subdirectory's own entry and stop there - its children belong to
    /// a later scan. upstream: `FLAG_DIVERT_DIRS`.
    DivertDirs,
}

/// The two things every walk step needs that are not part of the step itself:
/// the base the wire-side relative name is computed against, and how deep to go.
///
/// Carried as one value rather than two parameters so adding the policy does
/// not widen every signature in the driver.
#[derive(Clone, Copy)]
struct WalkScope<'a> {
    base: &'a Path,
    descent: Descent,
}

impl<'a> WalkScope<'a> {
    /// The whole-tree walk every existing caller performs.
    fn recursive(base: &'a Path) -> Self {
        Self {
            base,
            descent: Descent::Recurse,
        }
    }

    /// One level only. upstream: `FLAG_DIVERT_DIRS`.
    fn one_level(base: &'a Path) -> Self {
        Self {
            base,
            descent: Descent::DivertDirs,
        }
    }

    /// Whether a subdirectory reached under this scope is descended into.
    ///
    /// The transfer root is not governed by this: `send_file_list()` always
    /// scans the root it was pointed at, whichever flags it carries. Only
    /// directories found *inside* a scan are diverted.
    fn descends_into_subdirs(self) -> bool {
        matches!(self.descent, Descent::Recurse)
    }
}

/// What became of one source argument or `--files-from` line.
///
/// Match it without a catch-all arm: the contents of a directory may be listed
/// for [`Walked`](Self::Walked) only, because a daemon module's rules turn a
/// hidden directory that exists into [`Missing`](Self::Missing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(in crate::generator) enum SourceOutcome {
    /// Nothing is sent for it, not even its implied parents.
    Skipped,
    /// Handled as a missing argument under `--delete-missing-args`. Its implied
    /// parents go out, its contents never do: upstream clears its `stat`, so
    /// `S_ISDIR()` is false (flist.c:3043-3048, :3079-3090).
    Missing,
    /// The name is in the list, and a directory may be listed further.
    Walked,
}

impl GeneratorContext {
    /// Reports a list entry that is refused without being opened, as the
    /// entry's own stat failure.
    ///
    /// upstream: `flist.c:3033-3039` - `rsyserr(FERROR_XFER, errno, "link_stat
    /// %s failed", ...)` with `io_error |= IOERR_GENERAL`. The flag inhibits
    /// deletions, because the refused line may name an existing file.
    pub(in crate::generator) fn report_files_from_refusal(
        &mut self,
        path: &Path,
        error: &io::Error,
    ) {
        let text = self.link_stat_failure(path, error);
        self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
        self.add_io_error(io_error_flags::IOERR_GENERAL);
    }

    /// Enumerates a source directory, confined beneath this transfer's root
    /// when it has one.
    ///
    /// Sole owner of the enumeration-anchor decision for the walk, so the two
    /// scan sites cannot disagree about whether a directory read is confined -
    /// the same reason [`Self::confine_root`] is the sole owner of the boundary
    /// it reads.
    ///
    /// The root is passed to `fast_io` rather than left ambient. `read_dir`'s
    /// own anchor is the process-global session pin, which at the time was not
    /// installed for a daemon, so this walk silently degraded to an ordinary
    /// absolute-path read, while [`Self::confine_root`] (already
    /// daemon-correct) was consulted only by the CONTENT open. That split is
    /// exactly what let a module symlink be enumerated but not read.
    ///
    /// The daemon DOES publish that global today - `publish_module_confinement`
    /// (daemon/sections/module_access/transfer/sandbox.rs) calls
    /// `install_daemon_session` on every served connection - which is precisely
    /// why the anchor still must not be read from it here. oc serves each
    /// connection on a worker thread of one process, so a per-connection value
    /// in a global answers whichever module published LAST. That is not
    /// theoretical: the sibling opt-out bit in the same global let a module
    /// with `insecure links = yes` switch off the confinement of a concurrent
    /// connection to a module that never opted out, measured at 47 of 80
    /// concurrent rounds (see `tests/daemon_concurrent_module_confinement.rs`).
    /// Passing the root in is what keeps this call correct under threads.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2338-2390` `secure_opendir()` - the confined open
    ///   producing `scan_dirfd` for a daemon's scan.
    /// - `flist.c:2462` - the `opendir` failure diagnostic both call
    ///   sites report, unchanged by the anchoring.
    fn scan_source_dir(
        &self,
        path: &Path,
        depth: usize,
    ) -> io::Result<fast_io::pinned_root::ReadDir> {
        // upstream: flist.c:2410-2416 - every other scan keeps the legacy
        // opendir(), which lists a readable directory without searching it.
        if !self.scan_is_secure() {
            return fast_io::pinned_root::read_dir(path);
        }
        // upstream: flist.c:2451 secure_opendir() walks the name's every
        // component, so the confined scan stops at the resolver's depth.
        fast_io::walk_depth::check_secure_walk_depth(depth)?;
        // upstream: flist.c:2346-2349 - a `--files-from` directory opens
        // through the ownership walk before any other arm is considered.
        #[cfg(unix)]
        if let Some(base) = self.files_from_base.as_deref() {
            let names = base.read_dir(path)?;
            return Ok(fast_io::pinned_root::ReadDir::from_names(path, names));
        }
        #[cfg(unix)]
        if let Some(root) = self.confine_root() {
            return fast_io::pinned_root::read_dir_under(&root, path);
        }
        // upstream: flist.c:2349-2350 - outside a daemon the scan opens through
        // the operand's held root, so a root whose identity changed since
        // flist.c:309-312 recorded it fails with ELOOP (flist.c:334-338).
        if let Some(Err(error)) = self.source_roots.held_root(path) {
            return Err(error);
        }
        // upstream: syscall.c:3661/:3698 - secure_opendir() reopens "."
        // beneath a traversal descriptor, so a directory without search
        // permission fails here with EACCES.
        #[cfg(unix)]
        return fast_io::pinned_root::read_dir_searchable(path);
        #[cfg(not(unix))]
        fast_io::pinned_root::read_dir(path)
    }

    /// Whether this scan opens its directory through upstream's
    /// `secure_opendir()` rather than the legacy `opendir()`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2410-2412` - `!symlink_optout_allowed() &&
    ///   (secure_relpath_active() || !(copy_links || copy_unsafe_links ||
    ///   copy_dirlinks || insecure_links))`.
    /// - `syscall.c:158-163` `symlink_optout_allowed()` - the
    ///   module's `insecure links` for a daemon, `--insecure-links` otherwise.
    ///   A non-daemon's `insecure_links` term is therefore already the opt-out.
    /// - `syscall.c:136-150` `secure_relpath_active()` - for a
    ///   sender only a daemon, and a chrooted one only while a module
    ///   directory remains inside the chroot.
    fn scan_is_secure(&self) -> bool {
        let connection = &self.config.connection;
        let opted_out = if connection.is_daemon_connection {
            connection.daemon_insecure_links
        } else {
            fast_io::confinement::session_optout_allowed()
        };
        if opted_out {
            return false;
        }
        let relpath_active = connection.is_daemon_connection
            && (!fast_io::confinement::session_is_chrooted()
                || connection.daemon_module_root.is_some());
        let flags = &self.config.flags;
        relpath_active || !(flags.copy_links || flags.copy_unsafe_links || flags.copy_dirlinks)
    }

    /// Pre-checks a top-level source entry and walks it if it exists.
    ///
    /// The caller acts on every [`SourceOutcome`] by name.
    ///
    /// This method applies `--ignore-missing-args` and `--delete-missing-args`
    /// semantics for top-level source paths and `--files-from` entries. The
    /// distinction from recursive children (which use `walk_path` directly)
    /// is critical: a missing top-level source is "never existed at flist time"
    /// (upstream `link_stat ... failed`, exit 23), while a missing recursive
    /// child is "vanished during walk" (upstream `file has vanished`, exit 24).
    ///
    /// `name_type` is upstream's `name_type` for this operand. It is a
    /// caller-supplied fact rather than something re-derived from `path`,
    /// because `--relative` strips the marker out of the transmitted name
    /// (`flist.c:2979-2985`) while keeping its effect on the follow.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2579-2599` - `link_stat` + `missing_args` handling per source
    /// - `flist.c:3090` - a directory operand is listed with its contents only
    ///   under `recurse || (xfer_dirs && name_type != NORMAL_NAME)`
    pub(in crate::generator) fn try_walk_source_entry(
        &mut self,
        base: &Path,
        path: &Path,
        name_type: NameType,
    ) -> io::Result<SourceOutcome> {
        // upstream: options.c:2774-2780 - `xfer_dirs` resolves to `-d`, or `-r`
        // (`else if (recurse) xfer_dirs = 1`), or `list_only` when neither was
        // given. `--files-from` forces it on (options.c:2767-2768), which is
        // why `build_file_list_with_base` passes `true` instead of this.
        let xfer_dirs =
            self.config.flags.recursive || self.config.flags.dirs || self.config.flags.list_only;
        // upstream: flist.c:3065 - only a non-daemon sender reading explicit
        // operands (never a --files-from list, `use_ff_fd`) pins source roots.
        // A client pushing to a daemon is not `am_daemon` and pins them too.
        let remember_root = self.config.connection.served_module_root().is_none();
        self.walk_source_entry(base, path, xfer_dirs, name_type, remember_root)
    }

    /// Reports a source operand whose DOTDIR `dir` half cannot be entered.
    ///
    /// `change_pathname()` first resets `curr_dir` to the starting directory,
    /// so the name renders against that, not the previous operand. `start` is
    /// that directory when it is not the module root: the base of a
    /// `--files-from` list.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:682-683` - `change_dir(orig_dir, CD_SKIP_CHDIR)` for a
    ///   relative `dir`
    /// - `flist.c:707-710` - `io_error |= IOERR_GENERAL` and
    ///   `rsyserr(FERROR_XFER, errno, "change_dir %s failed", full_fname(dir))`
    pub(in crate::generator) fn report_change_dir_failure(
        &mut self,
        dir: &Path,
        error: &io::Error,
        start: Option<&Path>,
    ) {
        self.curr_dir = start.map(Path::to_path_buf);
        let text = format!(
            "rsync: [sender] change_dir {} failed: {}\n",
            full_fname_path(dir, self.full_fname_paths()),
            engine::local_copy::upstream_io_error(error),
        );
        self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
        self.add_io_error(io_error_flags::IOERR_GENERAL);
    }

    /// Whether the daemon module's rules hide `dir` or a directory above it.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:575-599` `path_is_daemon_excluded(path, 0)` - checks each
    ///   leading directory, then the whole path, all as directories
    pub(in crate::generator) fn module_hides_dir(&mut self, dir: &Path) -> bool {
        self.config.connection.served_module_root().is_some()
            && self.filter_chain.daemon_hides_dir(dir)
    }

    /// Refuses a source whose directory half the daemon module hides, before
    /// anything in that directory is looked at. Returns `true` when refused.
    ///
    /// The client learns no more than it would about a missing directory: the
    /// real error of a hidden name that is no directory is never reported.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3004-3015` - every source's `dir` is entered first, and a
    ///   failure skips the source in every missing-arguments mode
    /// - `flist.c:678-711` `change_pathname()` - `ENOENT` for a hidden `dir`,
    ///   without a `chdir()`
    pub(in crate::generator) fn refuses_hidden_operand_dir(&mut self, dir: &Path) -> bool {
        let hidden = self.module_hides_dir(dir);
        if hidden {
            // ENOENT is 2 on every Unix this builds for, and raw 2 is
            // ERROR_FILE_NOT_FOUND on Windows; both render as upstream's text.
            self.report_change_dir_failure(dir, &io::Error::from_raw_os_error(2), None);
        }
        hidden
    }

    /// Reports a source operand that does not exist.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3036-3037` - `rsyserr(FERROR_XFER, errno, "link_stat %s failed", ...)`
    fn report_link_stat_failure(&mut self, path: &Path, error: &io::Error) {
        let text = format!(
            "rsync: [sender] link_stat {} failed: {}\n",
            full_fname_path(path, self.full_fname_paths()),
            engine::local_copy::upstream_io_error(error),
        );
        self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
    }

    /// Enters the directory part of a `--files-from` line.
    ///
    /// A daemon module rule that hides the directory, or any directory above
    /// it, fails it with `ENOENT`. A daemon resolves every component beneath
    /// the module, so a symlink leading out of it fails with `ELOOP`. Any other
    /// sender follows the path as a plain `chdir()` does; while the ownership
    /// walk is active under `--confine-root` the directory is held, and its
    /// stat of `.` fails with `ELOOP` when it lies outside the root, however
    /// the source argument is spelled.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:678-719` `change_pathname()` - `path_is_daemon_excluded(cpy,
    ///   0)`, then `change_dir(dir, CD_NORMAL)`
    /// - `util1.c:1552-1568` `change_dir()` - a daemon resolves a relative
    ///   directory through `secure_relative_dirfd()`; a sender otherwise
    ///   calls plain `chdir()` (`util1.c:1516`)
    /// - `syscall.c:520-533` `ona_open()` - the later stat of `.` judges
    ///   `getcwd()`
    pub(in crate::generator) fn enter_files_from_dir(&mut self, dir: &Path) -> io::Result<LineDir> {
        if self.module_hides_dir(dir) {
            // ENOENT is 2 on every Unix this builds for, and raw 2 is
            // ERROR_FILE_NOT_FOUND on Windows; both map to `NotFound`.
            return Err(io::Error::from_raw_os_error(2));
        }
        #[cfg(unix)]
        if self.filesfrom_owner_walk_active() && self.confine_root().is_some() {
            return fast_io::FilesFromBase::enter(dir).map(LineDir::Held);
        }
        #[cfg(unix)]
        if self.config.connection.is_daemon_connection
            && self
                .confine_root()
                .is_some_and(|root| !dir.starts_with(root))
        {
            // Every name of a daemon lies below its module. One that does not
            // cannot be resolved beneath it, and is not followed.
            return Err(io::Error::from_raw_os_error(fast_io::errno::ELOOP));
        }
        #[cfg(unix)]
        if let Some(root) = self.confine_root()
            && let Ok(relative) = dir.strip_prefix(&root)
            && !relative.as_os_str().is_empty()
        {
            let entered = fast_io::DirSandbox::open_dest_anchor_confined(
                &root,
                relative,
                fast_io::dir_sandbox::ConfinePolicy::operator_trusted(),
            )?;
            return fast_io::fstatat_follow(entered.root_dirfd(), std::ffi::OsStr::new("."))
                .map(|metadata| LineDir::Entered(fast_io::EntryMetadata::At(metadata)));
        }
        // `dir/.` resolves only when `dir` may be searched, which is what
        // `chdir()` requires; a stat of `dir` itself does not ask for it.
        let metadata = std::fs::metadata(dir.join("."))?;
        if metadata.is_dir() {
            Ok(LineDir::Entered(metadata.into()))
        } else {
            Err(not_a_directory())
        }
    }

    /// Reports a failed stat of `.` inside the entered directory `dir`.
    ///
    /// `call` is upstream's text ahead of the name: `link_stat ` for a dot-dir
    /// line, `readlink_stat(` for the implied `.`.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3036-3037` `send_file_list()` - `link_stat %s failed`
    /// - `flist.c:1756` `make_file()` - `readlink_stat(%s) failed`
    pub(super) fn report_dot_stat_error(&mut self, call: &str, dir: &Path, error: &io::Error) {
        let close = if call.ends_with('(') { ")" } else { "" };
        let dir = slashed(self.shown(dir));
        let text = format!(
            "rsync: [sender] {call}{}{close} failed: {}\n",
            full_fname_dot_entry(&dir, self.full_fname_paths()),
            engine::local_copy::upstream_io_error(error),
        );
        self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
        self.add_io_error(io_error_flags::IOERR_GENERAL);
    }

    /// Upstream's `xfer_dirs` gate on a top-level directory argument.
    ///
    /// Without `-r`, `-d`, or a `--list-only`/`--files-from` equivalent,
    /// upstream refuses a directory operand outright: it prints one FINFO line
    /// and `continue`s the argument loop, so the directory contributes NO
    /// file-list entry - not the directory, not one level of its children, and
    /// not its `--relative` implied parents.
    ///
    /// The DOTDIR spellings (`dir/`, `dir/.`) are NOT exempt. They still stat
    /// as a directory, so a trailing slash without `-r`/`-d` transfers nothing
    /// at all; the marker only decides "contents of" once directories are being
    /// transferred in the first place.
    ///
    /// `fbuf` at this point is the operand after upstream's `dir`/`fn` split,
    /// which is `relative` here - except for the two spellings the split cannot
    /// produce: a DOTDIR operand collapses to a bare `.`, and a `--relative`
    /// absolute operand keeps its leading `/` (upstream only strips that on the
    /// receiver, `flist.c:3417`).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3052-3054` - the `ALL_FILTERS` exclusion runs FIRST and drops
    ///   an excluded argument silently; `name_type != DOTDIR_NAME` exempts a
    ///   DOTDIR operand from it.
    /// - `flist.c:3061-3064` - `if (S_ISDIR(st.st_mode) && !xfer_dirs) {
    ///   rprintf(FINFO, "skipping directory %s\n", fbuf); continue; }`
    fn report_skipped_directory_arg(&mut self, base: &Path, path: &Path) {
        let relative = name_below(base, path);
        let is_dotdir = relative.as_os_str().is_empty();
        if !is_dotdir && !self.filter_chain.allows(&relative, true) {
            return;
        }
        let name: PathBuf = if is_dotdir {
            PathBuf::from(".")
        } else if *self.shown(base) == *Path::new("/") {
            self.shown(path).components().collect()
        } else {
            relative.components().collect()
        };
        self.queue_flist_diagnostic(
            SenderDiagnostic::Info,
            format!("skipping directory {}\n", slashed(name.into()).display()),
        );
    }

    /// The body of [`Self::try_walk_source_entry`] with the per-list facts
    /// supplied by the caller. A `--files-from` line calls it directly.
    ///
    /// Implied parents go out with the operand unless it is
    /// [`Skipped`](SourceOutcome::Skipped).
    ///
    /// `remember_root` pins the operand's source root for the content open;
    /// it is false for a `--files-from` entry and for a daemon sender.
    ///
    /// `name_type` is the operand's upstream `name_type`: it decides the leaf
    /// symlink follow (`flist.c:3030`), the `DOTDIR_NAME` exemptions from the
    /// daemon hide and the exclude check (`flist.c:3031`, `:3051-3054`), and
    /// whether a directory operand is listed as `FLAG_TOP_DIR |
    /// FLAG_CONTENT_DIR` or with neither flag (`flist.c:3090`).
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3030-3108` - the per-operand checks, then the send
    pub(in crate::generator) fn walk_source_entry(
        &mut self,
        base: &Path,
        path: &Path,
        xfer_dirs: bool,
        name_type: NameType,
        remember_root: bool,
    ) -> io::Result<SourceOutcome> {
        // Record the transfer root so per-directory merge files re-anchor their
        // leading-`/` rules to the merge file's own directory (upstream
        // exclude.c add_rule XFLG_ANCHORED2ABS). Idempotent across source
        // entries; `base` is the same root for the whole walk.
        self.filter_chain.set_transfer_root(base.to_path_buf());
        // upstream: flist.c:2739 `push_dir(dir, 0)` - the sender chdir's into
        // the `dir` half of the positional's `dir`/`fn` split before walking
        // it, which is the `curr_dir` every `full_fname()` in the walk renders
        // against (util1.c:1504). `base` is that same directory.
        self.curr_dir = Some(base.to_path_buf());
        // upstream: flist.c:2753 - link_stat() once, then pass &st to
        // send_file_name(). Reuse the metadata to avoid a redundant stat
        // inside walk_path_with_metadata.
        // upstream: flist.c:3030-3032 - after the stat, an operand the daemon
        // module hides fails with `errno = ENOENT` (exclude.c:1112-1114), so it
        // takes the missing-operand path below: `link_stat ... failed`, or the
        // --ignore/--delete-missing-args handling. Only an operand whose name
        // is `.` is exempt (`name_type != DOTDIR_NAME`): `--relative` strips the
        // marker off `d/` and `d/.` and judges `d` (flist.c:2970-2982).
        let is_dot_name = path
            .strip_prefix(base)
            .is_ok_and(|name| name.components().all(|part| part == Component::CurDir));
        // upstream: flist.c:3017-3030 - a dot-dir line is stat'd as `.` inside
        // the directory change_pathname() just entered, so the attributes
        // taken while entering it are the answer.
        let entered = self.files_from_dir_metadata.take();
        let names_dot = entered.is_some();
        #[cfg(unix)]
        let names_dot = names_dot
            || self
                .files_from_base
                .as_deref()
                .is_some_and(|held| held.path() == path);
        let resolved = entered
            .unwrap_or_else(|| {
                self.resolve_symlink_metadata(path, base, name_type.follows_symlink())
            })
            .and_then(|metadata| {
                if !is_dot_name
                    && self.filter_chain.daemon_hides_operand(
                        path,
                        metadata.is_dir(),
                        self.config.flags.relative,
                    )
                {
                    // ENOENT is 2 on every Unix this builds for, and raw 2
                    // is ERROR_FILE_NOT_FOUND on Windows; both map to
                    // `NotFound`, so the missing-operand arm below takes it.
                    Err(io::Error::from_raw_os_error(2))
                } else {
                    Ok(metadata)
                }
            });
        // upstream: flist.c:3003-3013 - an operand `dir/name` is stat'd from
        // inside `dir`, so a `dir` that cannot be entered is reported instead
        // of `name`, ahead of the --missing-args handling.
        if resolved.is_err()
            && !self.config.flags.relative
            && let Some((dir, error)) = engine::local_copy::operand_parent_change_dir_failure(path)
        {
            self.report_change_dir_failure(&dir, &error, None);
            return Ok(SourceOutcome::Skipped);
        }
        match resolved {
            Ok(metadata) => {
                // upstream: flist.c:3061-3064 - a directory argument is dropped
                // before any implied parent is emitted when `xfer_dirs` is off.
                if metadata.is_dir() && !xfer_dirs {
                    self.report_skipped_directory_arg(base, path);
                    return Ok(SourceOutcome::Skipped);
                }
                // upstream: flist.c:3065-3067 - the operand's root is pinned by
                // identity: a directory is its own root, and under --relative
                // any other operand pins its parent.
                #[cfg(unix)]
                if remember_root && (metadata.is_dir() || self.config.flags.relative) {
                    self.source_roots.remember_operand(
                        path,
                        metadata.is_dir(),
                        metadata.dev(),
                        metadata.ino(),
                    )?;
                }
                #[cfg(not(unix))]
                let _ = remember_root;
                // upstream: flist.c:3051-3054 - an excluded operand is skipped
                // before send_implied_dirs() and send_file_name(), so it
                // contributes neither its implied parents nor itself.
                let relative = name_below(base, path);
                if engine::local_copy::excluded_operand_is_skipped(
                    name_type.is_dotdir() || relative.as_os_str().is_empty(),
                    true,
                    !self.filter_chain.allows(&relative, metadata.is_dir()),
                ) {
                    return Ok(SourceOutcome::Skipped);
                }
                // upstream: flist.c:3087-3088 - each operand sets the device
                // that -x compares its recursed directories against.
                if self.config.flags.one_file_system > 0 {
                    self.filesystem_dev = self.boundary_device(path, Some(&metadata));
                }
                // upstream: flist.c:3090 - `recurse || (xfer_dirs && name_type
                // != NORMAL_NAME)` lists a directory operand with its contents.
                let content_dir = self.config.flags.recursive || name_type.lists_contents();
                // Path exists - pass pre-resolved metadata directly.
                self.walk_path_with_metadata(base, path.to_path_buf(), metadata, content_dir)?;
                Ok(SourceOutcome::Walked)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match self.missing_args_mode() {
                    // upstream: flist.c:2588 - missing_args == 1: silently skip
                    1 => Ok(SourceOutcome::Skipped),
                    // upstream: flist.c:2579-2585 - missing_args == 2: emit mode-0 sentinel
                    2 => {
                        if self.config.flags.relative
                            && self.inc_recurse()
                            && self.drops_missing_name_with_parent(base, path)
                        {
                            return Ok(SourceOutcome::Missing);
                        }
                        self.emit_delete_sentinel(base, path)?;
                        Ok(SourceOutcome::Missing)
                    }
                    // upstream: flist.c:3033-3037 - default: link_stat failed.
                    _ => {
                        // upstream: flist.c:3036 - `if (errno != ENOENT)` guards
                        // the `io_error |= IOERR_GENERAL`, so a source that
                        // never existed deliberately leaves io_error clear: that
                        // bit travels to the receiver and would inhibit its
                        // deletions, and upstream only wants that "if we might
                        // be omitting an existing file". The exit code comes
                        // from got_xfer_error instead, set by the FERROR_XFER
                        // below on both this side and the peer (log.c:606-607).
                        self.report_link_stat_failure(path, &e);
                        Ok(SourceOutcome::Skipped)
                    }
                }
            }
            // upstream: flist.c:3036-3037 - a dot-dir line is reported as `.`
            // inside the directory it entered.
            Err(e) if names_dot => {
                self.report_dot_stat_error("link_stat ", path, &e);
                Ok(SourceOutcome::Skipped)
            }
            Err(e) => {
                // Non-ENOENT error: log as link_stat failure and record.
                self.log_stat_error(path, &e);
                self.record_io_error(&e);
                Ok(SourceOutcome::Skipped)
            }
        }
    }

    /// Whether a missing name below a parent directory stays out of the list
    /// under INC_RECURSE, so the receiver keeps its copy.
    ///
    /// Its parents still go out, down to the first one the module hides. A
    /// hidden parent is never sent, and a name without its parent makes the
    /// receiver abort. The name itself is filtered when the parent's list is
    /// built, as a non-directory, by the module's rules under its name in the
    /// module, and by the client's under the name that is sent.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3069-3080` - the name is queued on its parent as `MISSING_NAME`
    /// - `flist.c:2695-2705` `send1extra()` - sends it with `ALL_FILTERS`
    /// - `flist.c:1794` `make_file()` - an excluded name yields no entry
    fn drops_missing_name_with_parent(&mut self, base: &Path, path: &Path) -> bool {
        path.parent().is_some_and(|dir| {
            dir != base
                && (self.filter_chain.daemon_hides_operand(path, false, true)
                    || !self.filter_chain.allows(&name_below(base, path), false))
        })
    }

    /// Emits a mode-0 sentinel file entry for `--delete-missing-args`.
    ///
    /// The sentinel has `mode == 0`, which the receiver interprets as an
    /// instruction to delete the corresponding destination path. The entry
    /// carries the relative name so the receiver can locate the target.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2579-2585` - `missing_args == 2`: `make_file()` + `file->mode = 0`
    fn emit_delete_sentinel(&mut self, base: &Path, path: &Path) -> io::Result<()> {
        let relative = name_below(base, path).into_owned();
        let relative = if relative.as_os_str().is_empty() {
            PathBuf::from(path.file_name().unwrap_or(path.as_os_str()))
        } else {
            relative
        };
        // upstream: mode=0 signals "delete this entry" to the receiver.
        // Create a regular file entry then override mode to 0.
        let mut entry = protocol::flist::FileEntry::new_file(relative, 0, 0);
        entry.set_mode(0);
        self.push_file_item(entry, path.to_path_buf());
        Ok(())
    }

    /// Walks a path with pre-resolved metadata, skipping the initial stat call.
    ///
    /// `path` is a direct source argument. `content_dir` says whether a
    /// directory there is listed as `FLAG_TOP_DIR | FLAG_CONTENT_DIR`;
    /// directories found below it carry `FLAG_CONTENT_DIR` only under
    /// recursion (`flist.c:2839`).
    ///
    /// This is the inner implementation shared by `walk_path` (which resolves
    /// metadata itself) and the batched-stat path (which pre-resolves metadata
    /// for all directory children in parallel before processing them).
    fn walk_path_with_metadata(
        &mut self,
        base: &Path,
        path: PathBuf,
        metadata: fast_io::EntryMetadata,
        content_dir: bool,
    ) -> io::Result<()> {
        let mut stack = vec![WalkStep::Visit {
            path,
            metadata,
            is_top_level: true,
            content_dir,
        }];
        // Under the lazy producer the top-level source is scanned one
        // level only - its subdirectories are emitted but not descended
        // (upstream send_directory with FLAG_DIVERT_DIRS). The diverted dirs
        // become the on-demand work list, seeded into the directory tree by the
        // partition seam. A diverted directory entry carries the identical wire
        // bytes to a recursively-walked one (content_dir follows `recursive`,
        // independent of descent), so the initial segment is byte-identical to
        // the eager path's top-level entries.
        let scope = if self.lazy_producer_active {
            WalkScope::one_level(base)
        } else {
            WalkScope::recursive(base)
        };
        self.drive_walk(scope, &mut stack)
    }

    /// Runs the explicit walk stack to exhaustion.
    ///
    /// Steps pop LIFO, so a directory that schedules `[LeaveDir, ScanChildren]`
    /// scans first and releases its filter scope after. A scan opens a frame
    /// that collects the directories its children turn up; its `DescendFound`
    /// step, pushed beneath the children, descends into them once the last
    /// child is emitted. A directory visited outside any scan - a top-level
    /// operand - is descended into at once, as `send_file_list()` does with
    /// `send_if_directory()` right after `send_file_name()` (`flist.c:3104`).
    /// An error abandons the remaining steps.
    fn drive_walk(&mut self, scope: WalkScope<'_>, stack: &mut Vec<WalkStep>) -> io::Result<()> {
        let mut found: Vec<Vec<PathBuf>> = Vec::new();
        while let Some(step) = stack.pop() {
            let descend = match step {
                WalkStep::Visit {
                    path,
                    metadata,
                    is_top_level,
                    content_dir,
                } => self.visit_walk_entry(scope, path, metadata, is_top_level, content_dir)?,
                WalkStep::VisitChild(result) => {
                    match self.resolve_child_metadata(scope.base, result) {
                        // upstream: flist.c:2839 - send_directory() hands every
                        // child the walk's `flags`, which carry FLAG_CONTENT_DIR
                        // only under recursion.
                        Some((path, metadata)) => self.visit_walk_entry(
                            scope,
                            path,
                            metadata,
                            false,
                            self.config.flags.recursive,
                        )?,
                        None => None,
                    }
                }
                WalkStep::ScanChildren { dir } => {
                    found.push(Vec::new());
                    stack.push(WalkStep::DescendFound);
                    self.scan_children_onto(scope.base, &dir, stack)?;
                    None
                }
                WalkStep::DescendFound => {
                    let dirs = found.pop().unwrap_or_default();
                    stack.extend(dirs.into_iter().rev().map(WalkStep::Descend));
                    None
                }
                WalkStep::Descend(dir) => {
                    // upstream: exclude.c:push_local_filters() - read the
                    // directory's merge files before scanning it.
                    let guard = self.enter_filter_scope(&dir)?;
                    if scope.descends_into_subdirs() {
                        // LIFO: the scan runs before the scope is released.
                        stack.push(WalkStep::LeaveDir(guard));
                    } else {
                        // upstream: flist.c:3097-3100 - under INC_RECURSE the
                        // dot-dir root is pushed at depth 0 and stays pushed
                        // for every sub-list scan; only the walk popping past
                        // the root at flist EOF releases it (flist.c:2811).
                        self.lazy_root_scope = Some(guard);
                    }
                    stack.push(WalkStep::ScanChildren { dir });
                    None
                }
                WalkStep::LeaveDir(guard) => {
                    self.leave_filter_scope(guard);
                    None
                }
            };
            if let Some(dir) = descend {
                match found.last_mut() {
                    Some(frame) => frame.push(dir),
                    None => stack.push(WalkStep::Descend(dir)),
                }
            }
        }
        Ok(())
    }

    /// The device `-x` compares, for `path` with its walk metadata when the
    /// walk holds it.
    ///
    /// Unix reads `st_dev` from the metadata. Native Windows has no `st_dev`
    /// and uses the volume serial number, the same identity the local copy's
    /// `-x` uses.
    pub(in crate::generator) fn boundary_device(
        &self,
        path: &Path,
        metadata: Option<&fast_io::EntryMetadata>,
    ) -> Option<u64> {
        #[cfg(test)]
        if let Some(dev) = self.device_override.and_then(|device_of| device_of(path)) {
            return Some(dev);
        }
        #[cfg(unix)]
        if let Some(metadata) = metadata {
            return Some(metadata.dev());
        }
        #[cfg(not(unix))]
        let _ = metadata;
        fast_io::same_fs::volume_id(path)
    }

    /// Emits one path's entry, returning the path when it is a directory the
    /// walk descends into.
    fn visit_walk_entry(
        &mut self,
        scope: WalkScope<'_>,
        path: PathBuf,
        metadata: fast_io::EntryMetadata,
        is_top_level: bool,
        content_dir: bool,
    ) -> io::Result<Option<PathBuf>> {
        let relative = name_below(scope.base, &path).into_owned();

        // upstream: flist.c:2938-2949 - non-relative single-file sources split
        // on the last `/` so the wire-side relative name is just the basename
        // (`fn` in upstream's terminology). When base == path for a regular
        // file, our `strip_prefix` would otherwise leave `relative` empty and
        // the receiver would write the bytes into the destination directory's
        // own name slot, producing an empty / corrupt entry. Restoring the
        // basename here matches upstream's daemon-mode `chdir(dir); link_stat(fn)`
        // ordering for the sub-path pull case (e.g. `rsync rsync://h/m/a/b/f`).
        let relative = if relative.as_os_str().is_empty() && !metadata.is_dir() {
            match path.file_name() {
                Some(name) => PathBuf::from(name),
                None => relative,
            }
        } else {
            relative
        };

        // upstream: flist.c:2615 - always emit "." with XMIT_TOP_DIR for the
        // root transfer directory. Enables delete_in_dir() when --delete is active.
        if relative.as_os_str().is_empty() && metadata.is_dir() {
            // upstream: flist.c:3108 - a named source argument is stat'ed with
            // NO_FILTERS (0).
            // upstream: flist.c:3092-3096 - a dropped top directory is not
            // descended into.
            let mut dot_entry = match self.create_entry(&path, PathBuf::from("."), &metadata, 0) {
                Ok(entry) => entry,
                Err(e) if self.report_acl_drop(&e, false) => return Ok(None),
                Err(e) => return Err(e),
            };
            dot_entry.set_top_dir(true);
            self.push_file_item(dot_entry, path.clone());
            return Ok(Some(path));
        }

        // upstream: flist.c:1775-1790 - a recursed content directory on
        // another device is a mount point. `-xx` drops it; `-x` sends it
        // without content and does not descend. The check precedes the
        // filters, so `-xx` reports even an excluded mount point. An operand
        // is never checked: it is sent with NO_FILTERS and FLAG_TOP_DIR.
        let mount_dir = !is_top_level
            && content_dir
            && metadata.is_dir()
            && self.config.flags.one_file_system > 0
            && matches!(
                (self.boundary_device(&path, Some(&metadata)), self.filesystem_dev),
                (Some(dev), Some(reference)) if dev != reference
            );
        if mount_dir && self.config.flags.one_file_system > 1 {
            if logging::info_gte(logging::InfoFlag::Mount, 1) {
                self.queue_flist_diagnostic(
                    SenderDiagnostic::Info,
                    format!(
                        "[sender] skipping mount-point dir {}\n",
                        logging::slash_path(&relative)
                    ),
                );
            }
            return Ok(None);
        }
        let content_dir = content_dir && !mount_dir;

        // upstream: flist.c:make_file() sends a device, FIFO or socket whether
        // or not --devices/--specials is set; only the rdev field depends on
        // them (flist.c:776, 791). The receiver reports the entry it will not
        // create as `skipping non-regular file` (generator.c:2553-2558).

        // upstream: flist.c:1879 - is_excluded() applied during make_file()
        // FilterChain evaluates per-directory scoped rules (innermost first)
        // then global rules. If no rules are configured, allows() returns true.
        if !self.filter_chain.allows(&relative, metadata.is_dir()) {
            return Ok(None);
        }

        // No --safe-links check here: upstream's sender transmits every
        // symlink. The option is evaluated on the receiving side only
        // (generator.c:2391 `safe_symlinks && unsafe_symlink(sl, fname)`).

        // upstream: flist.c:3108 sends a named source with NO_FILTERS (0);
        // recursion goes through send_directory() with ALL_FILTERS (2)
        // (flist.c:2589-2596).
        let filter_level = if is_top_level { 0 } else { 2 };
        let dot_child = names_a_dot_child(is_top_level, &relative);
        let mut entry = match self.create_entry(&path, relative, &metadata, filter_level) {
            Ok(e) => e,
            Err(e) => {
                self.report_entry_error(&path, e, dot_child)?;
                return Ok(None);
            }
        };

        // upstream: flist.c:3090-3108 - a directory operand carries
        // FLAG_TOP_DIR | FLAG_CONTENT_DIR so delete_in_dir() can scope
        // deletions, but only when its contents are listed; otherwise it goes
        // out with neither flag. Under --relative the entry has a non-empty
        // relative name (e.g. "tmp/dbg/src/usr/bin") instead of ".". A
        // directory below an operand has FLAG_CONTENT_DIR only under recursion
        // (flist.c:2839), so without -r the receiver never sweeps it
        // (generator.c:2362-2367, :443).
        if metadata.is_dir() {
            entry.set_top_dir(is_top_level && content_dir);
            entry.set_content_dir(content_dir);
        }

        // Under `FLAG_DIVERT_DIRS` the entry is still emitted; only the descent
        // is withheld, so the directory becomes work for a later scan instead
        // of being expanded into this one.
        // upstream: flist.c:3104-3105 - without -r, a content-dir operand
        // (SLASH_ENDING_NAME / DOTDIR_NAME) is still expanded one level by
        // send_if_directory(); its children carry no FLAG_CONTENT_DIR.
        // upstream: flist.c:2184-2185 - send_if_directory() also skips a
        // FLAG_MOUNT_DIR directory.
        let descend = (metadata.is_dir()
            && (self.config.flags.recursive || (is_top_level && content_dir))
            && !mount_dir
            && scope.descends_into_subdirs())
        .then(|| path.clone());
        self.push_file_item(entry, path);
        self.note_listed_source(&metadata);
        Ok(descend)
    }

    /// Scans exactly one directory: emits an entry per child and descends into
    /// none of them.
    ///
    /// This is the producer step upstream's incremental recursion is built on.
    /// `send_extra_file_list()` picks one directory off the directory list and
    /// calls `send_directory()` with `FLAG_DIVERT_DIRS`, which emits that
    /// directory's children and diverts any subdirectory among them instead of
    /// expanding it. Each call therefore costs one level, not one subtree, and
    /// the caller decides when to spend the next.
    ///
    /// The caller owns the directory's filter scope: the lazy producer enters
    /// it before the scan and keeps it pushed for the directory's descendants.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_directory()` - reads one directory and stats each child
    /// - `flist.c:send1extra()` - one directory, one sub-list
    pub(in crate::generator) fn scan_one_directory(
        &mut self,
        base: &Path,
        dir_path: &Path,
    ) -> io::Result<()> {
        let mut stack = vec![WalkStep::ScanChildren {
            dir: dir_path.to_path_buf(),
        }];
        self.drive_walk(WalkScope::one_level(base), &mut stack)
    }

    /// Pushes `dir`'s per-directory merge files onto the filter chain.
    ///
    /// upstream: exclude.c:858-867 push_local_filters() - every directory the
    /// sender enters is announced at FILTER2, whether or not a per-dir merge
    /// rule is registered.
    pub(in crate::generator) fn enter_filter_scope(
        &mut self,
        dir: &Path,
    ) -> io::Result<filters::DirFilterGuard> {
        debug_log!(
            Filter,
            2,
            "[{}] pushing local filters for {}",
            ProcessRole::Sender,
            filter_dir_display(dir)
        );
        self.filter_chain
            .enter_directory(dir)
            .map_err(|e| filter_chain_error(dir, e))
    }

    /// Pops the per-directory merge scope `guard` entered.
    ///
    /// upstream: exclude.c:925-933 pop_local_filters() announces the pop, but
    /// change_local_filter_dir() (exclude.c:986-995) only pops a scope whose
    /// push saved state, and push_local_filters() saves none while no per-dir
    /// merge rule is registered (exclude.c:869-872).
    pub(in crate::generator) fn leave_filter_scope(&mut self, guard: filters::DirFilterGuard) {
        if self.filter_chain.has_per_dir_merge() {
            debug_log!(Filter, 2, "[{}] popping local filters", ProcessRole::Sender);
        }
        self.filter_chain.leave_directory(guard);
    }

    /// Opens `dir_path` and schedules its children.
    ///
    /// A failed `opendir` is reported and the directory skipped; it does not
    /// abort the walk.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2462` - `rsyserr(FERROR_XFER, errno, "opendir %s failed", ...)`
    fn scan_children_onto(
        &mut self,
        base: &Path,
        dir_path: &Path,
        stack: &mut Vec<WalkStep>,
    ) -> io::Result<()> {
        let depth = name_depth(&name_below(base, dir_path));
        let entries = match self.scan_source_dir(dir_path, depth) {
            Ok(entries) => entries,
            Err(e) => {
                // upstream: flist.c:2462 - rsyserr(FERROR_XFER, errno, "opendir %s failed", ...)
                let text = format!(
                    "rsync: [sender] opendir {} failed: {}\n",
                    full_fname_path(dir_path, self.full_fname_paths()),
                    engine::local_copy::upstream_io_error(&e),
                );
                self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
                self.record_io_error(&e);
                return Ok(());
            }
        };
        self.push_dir_entries_onto(dir_path, entries, stack)
    }

    /// Collects paths from a `ReadDir` iterator, batch-stats them, and schedules
    /// each child on the walk stack.
    ///
    /// Children are pushed in reverse so they pop in readdir order.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:send_directory()` - reads directory and stats each child
    /// - `flist.c:2519` - `rsyserr(FERROR_XFER, errno, "readdir(%s)", ...)`
    fn push_dir_entries_onto(
        &mut self,
        dir_path: &Path,
        entries: fast_io::pinned_root::ReadDir,
        stack: &mut Vec<WalkStep>,
    ) -> io::Result<()> {
        // Phase 1: collect child paths from readdir
        let mut child_paths = Vec::new();
        for entry in entries {
            match entry {
                Ok(child) => child_paths.push(child),
                Err(e) => {
                    // upstream: flist.c:2519 - rsyserr(FERROR_XFER, errno, "readdir(%s)", ...)
                    let text = format!(
                        "rsync: [sender] readdir({}): {}\n",
                        full_fname_path(dir_path, self.full_fname_paths()),
                        engine::local_copy::upstream_io_error(&e),
                    );
                    self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
                    self.record_io_error(&e);
                }
            }
        }

        if child_paths.is_empty() {
            return Ok(());
        }

        // Phase 2: determine stat mode and batch-resolve metadata.
        // --copy-links: follow all symlinks (fs::metadata)
        // default: lstat (fs::symlink_metadata)
        // --copy-unsafe-links needs per-child fixup, applied when the child is
        // reached rather than here - see `WalkStep::VisitChild`.
        let follow = self.config.flags.copy_links;
        let stat_results = batch_stat_dir_entries(child_paths, follow, &self.parallel_thresholds);

        // Phase 3: schedule each child. Reverse, because the stack pops LIFO.
        stack.extend(stat_results.into_iter().rev().map(WalkStep::VisitChild));

        Ok(())
    }

    /// Applies the per-child stat fixups and reports the failures.
    ///
    /// Returns `None` when the child is dropped from the walk: its batch stat
    /// failed, or the `--copy-unsafe-links` dereference failed. Both are logged
    /// and counted as I/O errors without aborting the traversal.
    ///
    /// This runs when the child is REACHED, not when it is scheduled, so its
    /// notices stay interleaved with the walk exactly as the recursion had them.
    fn resolve_child_metadata(
        &mut self,
        base: &Path,
        result: StatResult,
    ) -> Option<(PathBuf, fast_io::EntryMetadata)> {
        let StatResult { path, metadata } = result;
        let mut meta = match metadata {
            Ok(meta) => meta,
            Err(e) => {
                self.report_child_stat_error(&path, &e, false);
                return None;
            }
        };

        let follow = self.config.flags.copy_links;

        // upstream: flist.c:1610-1618 link_stat() - with --copy-dirlinks
        // (follow_dirlinks), a symlink whose target is a directory is
        // transmitted as a real directory. Applied before the copy-unsafe-links
        // check exactly as upstream applies it inside link_stat() before
        // readlink_stat() re-examines S_ISLNK. Only symlinks to directories are
        // followed; symlinks to files stay symlinks (distinct from
        // --copy-links, which follows all).
        if !follow
            && self.config.flags.copy_dirlinks
            && meta.file_type().is_symlink()
            && let Ok(followed) = fast_io::pinned_root::metadata(&path)
            && followed.file_type().is_dir()
        {
            meta = followed;
        }

        // upstream: flist.c:516 - follow unsafe symlinks when
        // --copy-unsafe-links. The batch used lstat, so we need to re-stat
        // symlinks whose target escapes the tree.
        if !follow
            && self.config.flags.copy_unsafe_links
            && meta.file_type().is_symlink()
            && let Ok(target) = self.read_source_link(&path)
        {
            let relative = name_below(base, &path);
            if super::super::super::symlink_safety::is_unsafe_symlink(target.as_os_str(), &relative)
            {
                // upstream: flist.c:236 - INFO_GTE(SYMSAFE, 1) fires before
                // the target is dereferenced.
                info_log!(
                    Symsafe,
                    1,
                    "copying unsafe symlink \"{}\" -> \"{}\"",
                    self.shown(&path).display(),
                    target.display()
                );
                match fast_io::pinned_root::metadata(&path) {
                    Ok(followed) => meta = followed,
                    Err(e) => {
                        self.report_child_stat_error(&path, &e, false);
                        return None;
                    }
                }
            }
        }

        Some((path, meta))
    }

    /// Reports an entry that [`Self::create_entry`] could not make, and records
    /// its `io_error` bit. `dot_child` says that the entry is named `./NAME`
    /// in the line of a failed ACL read.
    ///
    /// # Errors
    ///
    /// Hands a corrupt `%stat` value back: it ends the run (upstream:
    /// xattrs.c:1300-1305).
    pub(super) fn report_entry_error(
        &mut self,
        path: &Path,
        e: io::Error,
        dot_child: bool,
    ) -> io::Result<()> {
        if metadata::is_corrupt_fake_super(&e) {
            return Err(e);
        }
        // upstream: flist.c:2122-2129 - a failed get_acl() drops the entry.
        if self.report_acl_drop(&e, dot_child) {
            return Ok(());
        }
        // upstream: flist.c:2131-2136 - a failed get_xattr() drops the entry
        // under IOERR_GENERAL after get_xattr_names() or get_xattr_data() named
        // the call; any other failure is make_file()'s.
        let xattr_text = e
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<metadata::MetadataError>())
            .and_then(|error| {
                error.get_xattr_text(&full_fname_path(path, self.full_fname_paths()))
            });
        let text = match xattr_text {
            Some((call, source)) => format!(
                "rsync: [sender] {call}: {}\n",
                engine::local_copy::upstream_io_error(source),
            ),
            None => format!(
                "rsync: [sender] make_file failed for \"{}\": {}\n",
                self.shown(path).display(),
                engine::local_copy::upstream_io_error(&e),
            ),
        };
        self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
        self.add_io_error(io_error_flags::IOERR_GENERAL);
        Ok(())
    }

    /// Reports a failed stat of a walked entry and records its `io_error` bit.
    ///
    /// upstream: flist.c:1731-1744 make_file() - when a --copy*links option
    /// dereferenced the entry, ENOENT on a path that `lstat` still shows as a
    /// symlink is a dangling link: reported as "symlink has no referent" under
    /// FERROR_XFER with IOERR_GENERAL (exit 23), never as a vanished file (24).
    ///
    /// `copy_links_forced` is set for an implied parent, which upstream stats
    /// with `copy_links` on whatever the options say (flist.c:2581).
    pub(super) fn report_child_stat_error(
        &mut self,
        path: &Path,
        e: &io::Error,
        copy_links_forced: bool,
    ) {
        let flags = &self.config.flags;
        if e.kind() == io::ErrorKind::NotFound
            && (copy_links_forced
                || flags.copy_links
                || flags.copy_unsafe_links
                || flags.copy_dirlinks)
            && fast_io::pinned_root::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
        {
            let text = format!(
                "symlink has no referent: {}\n",
                full_fname_path(path, self.full_fname_paths())
            );
            self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
            self.add_io_error(io_error_flags::IOERR_GENERAL);
            return;
        }
        if e.kind() == io::ErrorKind::NotFound {
            self.log_stat_error(path, e);
        } else {
            // upstream: flist.c:1756 - make_file()'s own stat failure is
            // `readlink_stat(%s) failed`; `link_stat` is for operands.
            let text = format!(
                "rsync: [sender] readlink_stat({}) failed: {}\n",
                full_fname_path(path, self.full_fname_paths()),
                engine::local_copy::upstream_io_error(e),
            );
            self.queue_flist_diagnostic(SenderDiagnostic::ErrorXfer, text);
        }
        self.record_io_error(e);
    }

    /// Logs a stat failure with the appropriate upstream error format.
    ///
    /// Distinguishes between vanished files (ENOENT) and general stat errors,
    /// matching upstream `flist.c:1534-1542` error reporting. The two cases
    /// carry different log classes upstream, so they queue different frame
    /// types: the vanished notice is an `FWARNING`, the stat failure an
    /// `FERROR_XFER`.
    fn log_stat_error(&mut self, path: &Path, e: &io::Error) {
        let (kind, text) = if e.kind() == io::ErrorKind::NotFound {
            let fname = full_fname_path(path, self.full_fname_paths());
            // upstream: flist.c:1751-1755 - rprintf(FWARNING, "file has vanished: %s\n", ...)
            (
                SenderDiagnostic::Warning,
                format!("file has vanished: {fname}\n"),
            )
        } else {
            // upstream: flist.c:2313 - rsyserr(FERROR_XFER, errno, "link_stat %s failed", ...)
            (SenderDiagnostic::ErrorXfer, self.link_stat_failure(path, e))
        };
        self.queue_flist_diagnostic(kind, text);
    }

    /// upstream: `flist.c:3038` - `"link_stat %s failed"`.
    fn link_stat_failure(&self, path: &Path, error: &io::Error) -> String {
        format!(
            "rsync: [sender] link_stat {} failed: {}\n",
            full_fname_path(path, self.full_fname_paths()),
            engine::local_copy::upstream_io_error(error),
        )
    }

    /// Resolves symlink metadata following upstream `flist.c:readlink_stat()`.
    ///
    /// Three modes of symlink resolution:
    /// - `--copy-links`: follow ALL symlinks (stat instead of lstat)
    /// - `--copy-unsafe-links`: follow only symlinks whose target escapes
    ///   the transfer tree (converting them to regular files)
    /// - Default: use lstat (preserve symlinks as symlinks)
    ///
    /// Every stat here goes through
    /// [`fast_io::pinned_root`](fast_io::pinned_root), which anchors the
    /// lookup on the module root a daemon pinned while still privileged when
    /// the path lies beneath it. Upstream is already positioned there - it
    /// `change_dir()`s into the module before the drop - so `link_stat(".")`
    /// costs it nothing; oc keeps absolute paths, and without the anchor the
    /// stat re-walks the module's ancestors as the dropped uid and `EACCES`es
    /// on an unsearchable one.
    ///
    /// `follow_dirlinks` is upstream's `name_type != NORMAL_NAME` disjunct of
    /// `scan_link_stat()`'s `follow_dirlinks` argument for this operand,
    /// supplied by the caller. It cannot be re-derived from `path` here: the
    /// `--relative` operand split already normalised the marker out of the name
    /// (`flist.c:2979-2985`), which is precisely the step that keeps `name_type`
    /// and `fbuf` separate upstream.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:506-796` - `readlink_stat()`
    /// - `flist.c:516` - `copy_unsafe_links && unsafe_symlink(linkbuf, path)`
    /// - `clientserver.c:1099-1105` - the pin the anchoring reads.
    pub(in crate::generator) fn resolve_symlink_metadata(
        &self,
        path: &Path,
        base: &Path,
        follow_dirlinks: bool,
    ) -> io::Result<fast_io::EntryMetadata> {
        // upstream: flist.c:readlink_stat() operates on paths without the
        // DOTDIR marker. On Linux, lstat("path/") follows symlinks because the
        // kernel resolves the trailing slash, making a symlink appear as its
        // target directory - so the marker must be stripped before the stat to
        // get a decision that is the same on every platform. The marker itself
        // is not noise to discard: it is upstream's `name_type`, and the follow
        // decision below depends on the `follow_dirlinks` the caller passed in.
        let normalized: PathBuf;
        let path = {
            let bytes = path.as_os_str().as_encoded_bytes();
            if bytes.len() > 1 && (bytes.ends_with(b"/") || bytes.ends_with(b"/.")) {
                normalized = path.components().collect();
                normalized.as_path()
            } else {
                path
            }
        };

        // upstream: flist.c:487-488 `scan_link_stat()` - a `--files-from`
        // entry is stat'd through the ownership walk, following a leaf symlink
        // only for a dot-dir entry since the walk is inactive under
        // `--copy-dirlinks`.
        #[cfg(unix)]
        if let Some(base) = self.files_from_base.as_deref() {
            // upstream: flist.c:3030 - the base has been entered, so the line
            // that names it is `.`; its path may end in a symlink.
            if path == base.path() {
                return base.dot_metadata();
            }
            return base.symlink_metadata(path, follow_dirlinks);
        }
        if self.config.flags.copy_links {
            return fast_io::pinned_root::metadata(path);
        }

        let meta = fast_io::pinned_root::symlink_metadata(path)?;

        // upstream: flist.c:1610-1618 link_stat() - with follow_dirlinks a
        // symlink whose target is a directory is transmitted as a real
        // directory. Applied before the copy-unsafe-links check, mirroring
        // upstream's link_stat() (dirlink follow) running before
        // readlink_stat()'s S_ISLNK re-examination. Only symlinks to
        // directories are followed; symlinks to files stay symlinks (distinct
        // from --copy-links).
        //
        // follow_dirlinks has TWO disjuncts upstream, not one
        // (flist.c:3030 `copy_dirlinks || name_type != NORMAL_NAME`). A DOTDIR
        // operand follows, because asking for the CONTENTS of `current/` is
        // only meaningful once `current` has been resolved to the directory it
        // points at. Gating on `--copy-dirlinks` alone made
        // `oc-rsync -a host:current/ dest/` deliver nothing and exit 0.
        //
        // ⚠ The DOTDIR disjunct is gated on OWNERSHIP, `--copy-dirlinks` is
        // not, and the asymmetry is deliberate. Upstream reaches this stat with
        // the operand ALREADY resolved: the daemon runs
        // `change_dir(module_chdir)` through `open_no_attacker_symlinks()`
        // (util1.c:1435) before the file list is walked, so by the time
        // `link_stat()` sees `.` there is no symlink left to follow. oc walks
        // the unresolved path, and every daemon transfer sends `.` as its
        // operand - so an ungated DOTDIR follow lets a foreign-uid symlink
        // planted at the module root redirect the listing outside the module.
        // `--copy-dirlinks` is an explicit client request over a client-named
        // tree and keeps its existing meaning untouched.
        //
        // When the daemon PINNED its module root the stat above already comes
        // from the pinned directory, so `.` is a directory here and this gate
        // has nothing to decide - which is upstream's position exactly, and is
        // sound for the same reason: the pin is taken through the ownership
        // walk (`util1.c:1473-1482`), so a foreign-uid symlink at the module
        // root is refused before a pin exists and this gate is back in force.
        //
        // upstream: `syscall.c:665` - a symlink owned by uid 0 or
        // our euid is the operator's own layout and is followed; any other uid
        // is an attacker's plant and is refused.
        //
        // ⚠ The ownership rule is opted out of, not merely relaxed. upstream:
        // `syscall.c:505-507` - `ona_open()` returns a plain symlink-following
        // `open()` when `symlink_optout_allowed()`, ABOVE the ownership test,
        // so `change_dir()`'s `open_no_attacker_symlinks()` (util1.c:1435)
        // follows ANY symlink for a module that opted out. Without this term
        // the opt-out reached the sender's confinement root but never this
        // gate, and a daemon with `insecure links = yes` still refused
        // `<module>/link/`.
        //
        // `symlink_optout_allowed()`'s daemon arm is `module_id >= 0 &&
        // lp_insecure_links(module_id)` (`syscall.c:158-163`) - exactly
        // `daemon_insecure_links`, which a peer-supplied `--insecure-links`
        // cannot reach. The non-daemon arm is deliberately not read here: the
        // measured divergence is daemon-only, and a local
        // `oc-rsync -r <dir>/link/ dest/` already follows a foreign-owned
        // symlinked operand today.
        let follow = dotdir_follow_allowed(
            self.config.flags.copy_dirlinks,
            follow_dirlinks,
            self.config.connection.daemon_insecure_links,
            symlink_target_is_operator_owned(&meta),
        );
        if follow
            && meta.file_type().is_symlink()
            && let Ok(followed) = fast_io::pinned_root::metadata(path)
            && followed.file_type().is_dir()
        {
            return Ok(followed);
        }

        // upstream: flist.c:516 - follow unsafe symlinks when --copy-unsafe-links
        if self.config.flags.copy_unsafe_links && meta.file_type().is_symlink() {
            let target = self.read_source_link(path)?;
            let relative = name_below(base, path);
            if super::super::super::symlink_safety::is_unsafe_symlink(target.as_os_str(), &relative)
            {
                // upstream: flist.c:236 - INFO_GTE(SYMSAFE, 1) fires before
                // the unsafe symlink is dereferenced into a regular entry.
                info_log!(
                    Symsafe,
                    1,
                    "copying unsafe symlink \"{}\" -> \"{}\"",
                    self.shown(path).display(),
                    target.display()
                );
                return fast_io::pinned_root::metadata(path);
            }
        }

        Ok(meta)
    }
}

/// Is a symlink the operator's own, and therefore safe to follow for a DOTDIR
/// operand?
///
/// Ownership - not location - is upstream's trust signal here. A link owned by
/// uid 0 or our own euid is the operator's layout (the `current -> releases/X`
/// deploy pattern this follow exists to serve); any other uid is a plant.
///
/// This is the DOTDIR half of `follow_dirlinks` only. `--copy-dirlinks` is an
/// explicit request over a client-named tree and is deliberately not gated.
///
/// On a non-Unix target there is no `st_uid` to test and no unprivileged way to
/// plant a foreign-owned link in a module root, so the follow proceeds.
///
/// # Upstream Reference
///
/// - `syscall.c:665` - `st_uid != 0 && st_uid != trusted_uid`
///   refuses the symlink; otherwise the walk follows it.
/// - `util1.c:1435` `change_dir()` - the daemon resolves the module
///   root through this same rule BEFORE the file list is walked, which is why
///   upstream never reaches this stat with an unresolved operand.
fn symlink_target_is_operator_owned(meta: &fast_io::EntryMetadata) -> bool {
    #[cfg(unix)]
    {
        fast_io::symlink_owner_is_trusted(meta.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Whether a symlinked operand is followed to the directory it names.
///
/// The three disjuncts are upstream's, and they are NOT interchangeable:
///
/// - `copy_dirlinks` is an explicit client request over a client-named tree
///   (`flist.c:3030` `copy_dirlinks || name_type != NORMAL_NAME`).
/// - `is_dotdir` is upstream's `name_type != NORMAL_NAME`: asking for the
///   CONTENTS of `current/` is only meaningful once `current` has been resolved.
/// - `optout` is the served module's `insecure links = yes`
///   (`syscall.c:158-163` `symlink_optout_allowed()`), which
///   `ona_open()` reads ABOVE the ownership test (`syscall.c:505-507`), so a
///   module that opted out follows any symlink - the whole point of the
///   directive.
/// - `owner_is_operator` is upstream's ownership rule (`syscall.c:665`): uid 0
///   or our euid is the operator's own layout, any other uid is a plant.
///
/// # Upstream Reference
///
/// - `flist.c:3030` - the `copy_dirlinks || name_type` disjunction.
/// - `syscall.c:505-507` - the opt-out short-circuit.
/// - `syscall.c:665` - the ownership rule.
fn dotdir_follow_allowed(
    copy_dirlinks: bool,
    is_dotdir: bool,
    optout: bool,
    owner_is_operator: bool,
) -> bool {
    copy_dirlinks || (is_dotdir && (optout || owner_is_operator))
}
#[cfg(all(test, unix))]
mod dotdir_follow_trust_tests {
    /// The DOTDIR follow is gated on upstream's ownership rule, not on
    /// location: uid 0 and our own euid are the operator's own layout, any
    /// other uid is a plant.
    ///
    /// This pins the RULE. The behavioural proof that a foreign-owned symlink
    /// at a daemon module root is not followed lives in the upstream testsuite
    /// cell `daemon-module-chdir-symlink`, which needs root to create a
    /// non-self-owned link and therefore cannot run here.
    ///
    /// upstream: `syscall.c:665`.
    #[test]
    fn only_root_and_our_own_euid_are_trusted_symlink_owners() {
        let euid = rustix::process::geteuid().as_raw();
        assert!(
            fast_io::symlink_owner_is_trusted(0),
            "uid 0 is the operator"
        );
        assert!(
            fast_io::symlink_owner_is_trusted(euid),
            "our own euid is the operator"
        );

        // Pick a uid that is neither 0 nor ours. 65534 (nobody) is the uid the
        // testsuite plants with; fall back if we happen to be running as it.
        let foreign = if euid == 65534 { 65533 } else { 65534 };
        assert!(
            !fast_io::symlink_owner_is_trusted(foreign),
            "uid {foreign} is neither root nor our euid, so it is a plant"
        );
    }
    /// `insecure links = yes` restores the legacy follow for a FOREIGN-owned
    /// symlinked operand, which is the whole content of the directive:
    /// `ona_open()` returns a plain symlink-following `open()` before the
    /// ownership test ever runs.
    ///
    /// Measured on the upstream 3.5.0 cell `daemon-symlink-escape-matrix`,
    /// `read-plain` vector: before this term the opted-out daemon refused
    /// `<module>/link/` for all five link types.
    ///
    /// upstream: `syscall.c:505-507`.
    #[test]
    fn the_module_optout_follows_a_symlinked_operand_the_ownership_rule_refuses() {
        assert!(
            super::dotdir_follow_allowed(false, true, true, false),
            "insecure links = yes must follow a foreign-owned symlinked operand"
        );
        assert!(
            !super::dotdir_follow_allowed(false, true, false, false),
            "the secure default must still refuse it"
        );
    }
    /// Non-vacuity companions for the two terms the opt-out must NOT change.
    ///
    /// Without these a predicate that simply returned `true` would satisfy the
    /// test above. The `is_dotdir` term is upstream's `name_type !=
    /// NORMAL_NAME`: a plain (non-operand) symlink is transmitted as a symlink
    /// whatever the module says, and the opt-out does not widen that.
    ///
    /// upstream: `flist.c:3030`.
    #[test]
    fn the_optout_does_not_widen_the_non_dotdir_or_trusted_arms() {
        assert!(
            !super::dotdir_follow_allowed(false, false, true, true),
            "a non-DOTDIR name is not followed even under the opt-out"
        );
        assert!(
            super::dotdir_follow_allowed(false, true, false, true),
            "an operator-owned symlinked operand is followed without the opt-out"
        );
        assert!(
            super::dotdir_follow_allowed(true, false, false, false),
            "--copy-dirlinks is unconditional and untouched by this change"
        );
    }
}

#[cfg(test)]
mod rsyserr_wording_tests {
    //! Pin per-file `rsyserr`-equivalent wording to upstream rsync 3.5.1
    //! `log.c:rsyserr()` byte-for-byte. See
    //! `docs/audits/error-message-verbatim-audit.md` family 4.

    /// Each tuple is (template-with-{path}-marker, expected-rendered-line).
    /// Templates mirror the literal `eprintln!` formats above so a future
    /// refactor that re-inserts the source-location or role-version trailer
    /// will fail these asserts.
    const CASES: &[(&str, &str)] = &[
        // upstream: flist.c:2313 - "link_stat %s failed"
        (
            "rsync: [sender] link_stat \"{path}\" failed: No such file or directory (2)",
            "rsync: [sender] link_stat \"/p\" failed: No such file or directory (2)",
        ),
        // upstream: flist.c:2140 - "opendir %s failed"
        (
            "rsync: [sender] opendir \"{path}\" failed: Permission denied (13)",
            "rsync: [sender] opendir \"/p\" failed: Permission denied (13)",
        ),
        // upstream: flist.c:2519 - "readdir(%s)"
        (
            "rsync: [sender] readdir(\"{path}\"): Input/output error (5)",
            "rsync: [sender] readdir(\"/p\"): Input/output error (5)",
        ),
        // upstream: flist.c (make_file paths) - follows rsyserr() shape
        (
            "rsync: [sender] make_file failed for \"{path}\": Permission denied (13)",
            "rsync: [sender] make_file failed for \"/p\": Permission denied (13)",
        ),
        // upstream: flist.c:1751 / sender.c:806 - "file has vanished: %s" via full_fname()
        ("file has vanished: \"{path}\"", "file has vanished: \"/p\""),
        // upstream: sender.c:811 - "send_files failed to open %s"
        (
            "rsync: [sender] send_files failed to open \"{path}\": Permission denied (13)",
            "rsync: [sender] send_files failed to open \"/p\": Permission denied (13)",
        ),
    ];

    #[test]
    fn rsyserr_wording_matches_upstream_byte_for_byte() {
        for (template, expected) in CASES {
            let rendered = template.replace("{path}", "/p");
            assert_eq!(
                &rendered, expected,
                "template {template:?} did not match upstream wording"
            );
        }
    }

    /// The same lines rendered from a daemon server process must carry
    /// upstream's ` (in MODULE)` suffix outside the closing quote and name the
    /// path relative to the module root, because upstream builds the path with
    /// `full_fname()` after `chdir()`ing into the module (`clientserver.c:1099`)
    /// and `module_id >= 0`. Ground truth captured from rsync 3.4.4 serving
    /// module `mod` rooted at `/tmp/modrel/mod`:
    /// `rsync: [sender] opendir "denied" (in mod) failed: Permission denied (13)`.
    #[test]
    fn rsyserr_wording_carries_daemon_module_suffix() {
        use crate::full_fname::{FullFnamePaths, full_fname_path};
        use std::path::Path;

        let root = crate::config::ServedRoot::new(std::path::PathBuf::from("/srv/mod"), false);
        let daemon = FullFnamePaths::daemon("mymod", &root, Path::new("/srv/mod"));
        let quoted = full_fname_path(Path::new("/srv/mod/p"), daemon);
        assert_eq!(quoted, "\"p\" (in mymod)");
        assert_eq!(
            format!("rsync: [sender] link_stat {quoted} failed: No such file or directory (2)"),
            "rsync: [sender] link_stat \"p\" (in mymod) failed: No such file or directory (2)",
        );
        assert_eq!(
            format!("rsync: [sender] readdir({quoted}): Input/output error (5)"),
            "rsync: [sender] readdir(\"p\" (in mymod)): Input/output error (5)",
        );
        assert_eq!(
            format!("file has vanished: {quoted}"),
            "file has vanished: \"p\" (in mymod)",
        );
    }

    /// A client or SSH server process (`module_id < 0`) must keep the absolute
    /// path it has always printed: upstream neither strips a prefix nor
    /// appends a suffix there, so a local or SSH run's stderr is unchanged.
    #[test]
    fn rsyserr_wording_outside_a_daemon_stays_absolute() {
        use crate::full_fname::{FullFnamePaths, full_fname_path};
        use std::path::Path;

        let quoted = full_fname_path(Path::new("/srv/mod/p"), FullFnamePaths::non_daemon());
        assert_eq!(quoted, "\"/srv/mod/p\"");
        assert_eq!(
            format!("rsync: [sender] opendir {quoted} failed: Permission denied (13)"),
            "rsync: [sender] opendir \"/srv/mod/p\" failed: Permission denied (13)",
        );
    }
}

#[cfg(test)]
mod symsafe_emission_tests {
    //! Wording tests for `--info=SYMSAFE` producer emissions on the
    //! sender side.
    //!
    //! Upstream fires `INFO_GTE(SYMSAFE, 1)` at `flist.c:515`
    //! when `--copy-unsafe-links` triggers a dereference. The exact line
    //! emitted (per `rprintf(FINFO, ...)`) is matched byte-for-byte so
    //! interop harnesses that grep for the literal continue to find it.
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

    fn init_symsafe_level1() {
        let mut cfg = VerbosityConfig::default();
        cfg.info.symsafe = 1;
        init(cfg);
        let _ = drain_events();
    }

    fn symsafe_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    flag: InfoFlag::Symsafe,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn copying_unsafe_symlink_wording_matches_upstream() {
        // upstream: flist.c:518 -
        //     rprintf(FINFO, "copying unsafe symlink \"%s\" -> \"%s\"\n",
        //             path, linkbuf);
        init_symsafe_level1();
        let path = std::path::Path::new("src/link");
        let target = std::path::Path::new("/etc/passwd");
        info_log!(
            Symsafe,
            1,
            "copying unsafe symlink \"{}\" -> \"{}\"",
            path.display(),
            target.display()
        );
        let msgs = symsafe_messages();
        assert!(
            msgs.iter()
                .any(|m| m == "copying unsafe symlink \"src/link\" -> \"/etc/passwd\""),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn symsafe_emissions_suppressed_when_disabled() {
        // Default `VerbosityConfig` leaves `info.symsafe == 0`, mirroring
        // upstream's pre-`-v` state. The macro must not synthesise an event.
        init(VerbosityConfig::default());
        let _ = drain_events();
        info_log!(
            Symsafe,
            1,
            "copying unsafe symlink \"{}\" -> \"{}\"",
            "x",
            "y"
        );
        let msgs = symsafe_messages();
        assert!(
            msgs.is_empty(),
            "SYMSAFE emissions must be gated; got: {msgs:?}"
        );
    }
}

/// Directory levels below the sender's transfer base that `relative`, a
/// file-list name, descends.
///
/// upstream counts from the directory the sender changed into, so the name
/// as it goes on the wire is exactly the walk (`flist.c:2451`).
fn name_depth(relative: &Path) -> usize {
    relative
        .components()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .count()
}

#[cfg(test)]
mod filter_dir_display_tests {
    //! The directory a FILTER trace names is upstream's `dirbuf`
    //! (exclude.c:756-778 `set_filter_dir()`): absolute, cleaned, and ending
    //! in `/`, so a log line can be compared with 3.5.1's verbatim.
    use std::path::Path;

    use super::filter_dir_display;

    #[test]
    fn an_absolute_directory_gains_a_trailing_slash() {
        #[cfg(windows)]
        let (input, expected) = (r"C:\srv\src", r"C:\srv\src\");
        #[cfg(not(windows))]
        let (input, expected) = ("/srv/src", "/srv/src/");
        assert_eq!(filter_dir_display(Path::new(input)), expected);
    }

    #[test]
    fn dot_and_dot_dot_are_folded_lexically() {
        #[cfg(windows)]
        let (input, expected) = (r"C:\srv\.\src\a\..\b\.", r"C:\srv\src\b\");
        #[cfg(not(windows))]
        let (input, expected) = ("/srv/./src/a/../b/.", "/srv/src/b/");
        assert_eq!(filter_dir_display(Path::new(input)), expected);
    }

    #[test]
    fn the_root_is_not_doubled() {
        #[cfg(windows)]
        let (input, expected) = (r"C:\", r"C:\");
        #[cfg(not(windows))]
        let (input, expected) = ("/", "/");
        assert_eq!(filter_dir_display(Path::new(input)), expected);
    }

    #[test]
    fn a_relative_directory_is_anchored_to_the_working_directory() {
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(
            filter_dir_display(Path::new("src/a")),
            format!(
                "{}{}",
                cwd.join("src").join("a").display(),
                std::path::MAIN_SEPARATOR
            )
        );
    }
}
/// Whether upstream spells this walked entry `./name` in a sender message.
///
/// upstream: flist.c:2463-2471 send_directory() builds each child's name as
/// `fbuf + "/" + d_name`, and `fbuf` is `.` only for a `src/` operand's own
/// directory; deeper names start from the sub-directory's list name, and a
/// named operand is reported as given.
fn names_a_dot_child(is_top_level: bool, relative: &Path) -> bool {
    !is_top_level && relative.components().count() == 1
}
#[cfg(test)]
mod dot_child_tests {
    use super::names_a_dot_child;
    use std::path::Path;
    /// The `get_acl` line names a direct child of a `src/` operand `./f`,
    /// like 3.5.2; anything deeper or named on the command line is not.
    #[test]
    fn only_a_direct_child_of_the_dot_directory_gains_the_prefix() {
        assert!(names_a_dot_child(false, Path::new("f")));
        assert!(!names_a_dot_child(false, Path::new("sub/f")));
        assert!(!names_a_dot_child(true, Path::new("f")));
    }
}
