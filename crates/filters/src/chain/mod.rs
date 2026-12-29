//! Per-directory scoped filter chain with push/pop semantics.
//!
//! [`FilterChain`] extends [`FilterSet`] with per-directory merge file support,
//! implementing upstream rsync's `push_local_filters()` / `pop_local_filters()`
//! pattern from `exclude.c`. When rsync enters a directory, it reads any
//! per-directory merge files (e.g., `.rsync-filter`) and pushes their rules
//! onto a scoped stack. When leaving, the rules are popped. Per-directory rules
//! take priority over global rules (first-match-wins within each layer,
//! innermost directory first).
//!
//! # Chain of Responsibility
//!
//! Evaluation proceeds from the innermost (most recently pushed) directory
//! scope outward to the global base rules. Within each scope, rules use
//! first-match-wins semantics. The first matching rule across all scopes
//! determines the outcome. If no rule matches anywhere, the default is to
//! include the path.
//!
//! # Submodules
//!
//! - `config` - [`DirMergeConfig`] for per-directory merge file behaviour
//! - `scope` - [`DirFilterGuard`] and internal per-directory scope handling
//! - `error` - [`FilterChainError`] for I/O and parse failures
//!
//! # Upstream References
//!
//! - `exclude.c:push_local_filters()` - enter directory, read merge files
//! - `exclude.c:pop_local_filters()` - leave directory, restore state
//! - `exclude.c:change_local_filter_dir()` - depth-tracked push/pop

mod config;
mod error;
mod scope;

#[cfg(test)]
mod parent_scan_tests;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::merge::parent_scan::{ParentDir, anchor_at_parent, parent_scan_dirs};
use crate::merge::parse::{parse_rules_in, parse_rules_no_prefixes, parse_rules_word_split};
use crate::{CvsSession, FilterAction, FilterRule, FilterSet, RuleSource};

pub use config::DirMergeConfig;
pub use error::FilterChainError;
pub use scope::DirFilterGuard;

use scope::{ClearedScope, DirScope, scope_has_deletion_match, scope_has_transfer_match};

/// Per-directory scoped filter chain with push/pop semantics.
///
/// `FilterChain` manages a stack of per-directory filter scopes on top of a
/// global base [`FilterSet`]. When evaluating a path, scopes are checked from
/// innermost (most recently pushed) to outermost, then the global rules.
/// The first matching rule across all layers wins.
///
/// This mirrors upstream rsync's `push_local_filters()` / `pop_local_filters()`
/// from `exclude.c`, which maintains a stack of per-directory merge file rules
/// that are pushed when entering directories and popped when leaving.
///
/// # Examples
///
/// ```
/// use filters::{FilterChain, FilterRule, FilterSet, DirMergeConfig};
/// use std::path::Path;
///
/// let global = FilterSet::from_rules([
///     FilterRule::exclude("*.bak"),
/// ]).unwrap();
///
/// let mut chain = FilterChain::new(global);
/// chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));
///
/// // Global rules apply everywhere
/// assert!(!chain.allows(Path::new("file.bak"), false));
/// assert!(chain.allows(Path::new("file.txt"), false));
/// ```
#[derive(Clone, Debug)]
pub struct FilterChain {
    global: FilterSet,
    merge_configs: Vec<DirMergeConfig>,
    /// Ordered from outermost to innermost; evaluation iterates in reverse.
    scopes: Vec<DirScope>,
    /// Ancestor scopes removed by a `!` (clear-list) rule, tagged with the
    /// depth at which the clear fired so they can be restored when that
    /// directory is left. Mirrors upstream `exclude.c:pop_local_filters()`,
    /// which rebuilds the pre-descent mergelist for sibling directories.
    cleared_scopes: Vec<ClearedScope>,
    current_depth: usize,
    /// Mirrors upstream's `delete_excluded` global. When `true`, per-token
    /// rules expanded from merge files acquire an implicit FILTRULE_SENDER_SIDE
    /// flag so that the receiver's delete-pass does not skip matching files.
    ///
    /// upstream: exclude.c:1478-1481 parse_rule_tok - the OR fires for every
    /// parsed rule under --delete-excluded except the merge/dir-merge wrappers
    /// themselves.
    delete_excluded: bool,
    /// Transfer-root directory used to re-anchor leading-`/` rules read from a
    /// per-directory merge file to the merge file's own directory.
    ///
    /// upstream: exclude.c:297-306 add_rule - under `XFLG_ANCHORED2ABS` a
    /// leading-`/` rule in a per-dir merge file is rewritten so its pattern is
    /// prefixed with the merge file's directory (relative to the module root).
    /// `/file1` read from `foo/.filt` therefore matches `foo/file1`, not a
    /// top-level `file1`. When `None`, no re-anchoring is performed (preserving
    /// the behaviour of callers that pass merge directories already relative to
    /// the transfer root, e.g. unit tests).
    transfer_root: Option<PathBuf>,
    /// The daemon module's own filter rules, consulted before every
    /// per-directory merge-file open.
    ///
    /// upstream: exclude.c:1654-1680 parse_filter_file - when
    /// `daemon_filter_list.head` is set, the merge file's module-relative path
    /// is run through `check_filter(&daemon_filter_list, ...)` and a hidden
    /// file is treated as non-existent: its rules are never read. `None` on
    /// non-daemon transfers, where no such list exists.
    daemon_gate: Option<FilterSet>,
    /// Absolute module root the gate's merge-file paths are made relative to.
    ///
    /// upstream: exclude.c:1655-1662 - the checked name is the merge file's
    /// path with `module_dir` stripped, so an anchored daemon rule such as
    /// `/sub/secret` matches whichever module subdirectory the transfer is
    /// rooted at. When `None`, paths are taken relative to the transfer root.
    daemon_gate_root: Option<PathBuf>,
    /// The session's CVS ignore list, which every `C` rule read out of a
    /// per-directory merge file stands for (exclude.c:1489-1496).
    cvs: CvsSession,
    /// The directory absolute-path rules match under, global and per-directory
    /// alike (exclude.c:1022-1027).
    abs_root: Option<Arc<Path>>,
    /// A daemon module's directory, which upstream strips from `curr_dir`
    /// before an absolute-path rule matches (`module_dirlen`).
    module_root: Option<PathBuf>,
    /// Set by [`finish_merge_setup`](Self::finish_merge_setup): the rules read
    /// above the transfer stay when the walk leaves its first directory.
    keeps_parent_rules: bool,
    /// The rules last read above a source for the merge rules that are read
    /// for every source, with the directory that source is in, so that sources
    /// side by side are read once.
    parent_rules: Option<ParentRules>,
}

/// What the merge files above one directory hold.
#[derive(Clone, Debug)]
struct ParentRules {
    dir: PathBuf,
    scopes: Vec<DirScope>,
    /// The merge files that those files name.
    nested: Vec<DirMergeConfig>,
}

impl FilterChain {
    /// Creates a new filter chain with the given global rules.
    ///
    /// The global rules serve as the base layer. Per-directory scopes are
    /// pushed on top during traversal.
    #[must_use]
    pub fn new(global: FilterSet) -> Self {
        Self {
            global,
            merge_configs: Vec::new(),
            scopes: Vec::new(),
            cleared_scopes: Vec::new(),
            current_depth: 0,
            delete_excluded: false,
            transfer_root: None,
            daemon_gate: None,
            daemon_gate_root: None,
            cvs: CvsSession::default(),
            abs_root: None,
            module_root: None,
            keeps_parent_rules: false,
            parent_rules: None,
        }
    }

    /// Creates an empty filter chain with no global rules.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(FilterSet::default())
    }

    /// Adds a per-directory merge file configuration.
    ///
    /// When [`enter_directory`](Self::enter_directory) is called, the chain
    /// will look for files matching this configuration's filename and parse
    /// their rules into scoped filter sets.
    pub fn add_merge_config(&mut self, config: DirMergeConfig) {
        self.merge_configs.push(config);
    }

    /// Reports whether any per-directory merge file configurations are
    /// registered on this chain.
    ///
    /// The receiver's delete pass consults this to decide whether it must
    /// reload per-directory merge rules while scanning each destination
    /// directory (mirroring upstream `delete.c`/`exclude.c`
    /// `change_local_filter_dir` -> `push_local_filters`). When no merge
    /// configs exist the shared global rule snapshot is sufficient and the
    /// per-directory reload is skipped.
    #[must_use]
    pub fn has_per_dir_merge(&self) -> bool {
        !self.merge_configs.is_empty()
    }

    /// Marks this chain as operating under `--delete-excluded`.
    ///
    /// When enabled, rules expanded out of per-directory merge files acquire
    /// an implicit sender-side flag, mirroring upstream's per-token OR in
    /// `exclude.c:1478-1481 parse_rule_tok`. Without this, the receiver's
    /// delete-pass would treat merge-expanded excludes as receiver-side
    /// excludes and skip the matching files instead of deleting them.
    #[must_use]
    pub const fn with_delete_excluded(mut self, delete_excluded: bool) -> Self {
        self.delete_excluded = delete_excluded;
        self
    }

    /// Shares `cvs`, the session's CVS ignore list, with the `C` rules this
    /// chain reads out of per-directory merge files.
    #[must_use]
    pub fn with_cvs_session(mut self, cvs: CvsSession) -> Self {
        self.cvs = cvs;
        self
    }

    /// Matches absolute-path (`/` modifier) rules under `root`, as
    /// [`crate::abs_rule_root`] computes it from the side's current directory.
    pub fn set_abs_root(&mut self, root: Option<Arc<Path>>) {
        self.global = std::mem::take(&mut self.global).with_abs_root(root.as_ref());
        self.parent_rules = None;
        for scope in &mut self.scopes {
            scope.filter_set = std::mem::take(&mut scope.filter_set).with_abs_root(root.as_ref());
        }
        self.abs_root = root;
    }

    /// Reports whether implicit per-token sender-side promotion is active.
    #[must_use]
    pub const fn delete_excluded(&self) -> bool {
        self.delete_excluded
    }

    /// Records the transfer-root directory so that leading-`/` rules read from
    /// per-directory merge files are re-anchored to the merge file's directory.
    ///
    /// Callers walking a tree (e.g. the sender generator) pass the same base
    /// directory they strip from each path before calling
    /// [`allows`](Self::allows). With the root set, a `- /file1` rule inside
    /// `<root>/foo/.filt` is rewritten to match `foo/file1`, mirroring upstream
    /// rsync's `XFLG_ANCHORED2ABS` handling in `exclude.c:add_rule`.
    ///
    /// The root is also the side's current directory, so absolute-path rules
    /// match under it (exclude.c:1022-1027).
    pub fn set_transfer_root(&mut self, root: impl Into<PathBuf>) {
        let root = root.into();
        if self.transfer_root.as_ref() == Some(&root) {
            return;
        }
        self.transfer_root = Some(root);
        self.refresh_abs_root();
    }

    /// Records a daemon module's directory, which upstream strips from the
    /// current directory before an absolute-path rule matches
    /// (`curr_dir + module_dirlen + 1`, exclude.c:1022-1027).
    pub fn set_module_root(&mut self, root: impl Into<PathBuf>) {
        self.module_root = Some(root.into());
        self.refresh_abs_root();
    }

    /// Re-derives [`Self::abs_root`] from the transfer and module roots, each
    /// resolved as upstream's getcwd()-filled `curr_dir` is (util1.c).
    fn refresh_abs_root(&mut self) {
        let Some(dir) = self.transfer_root.as_deref().and_then(resolve_dir) else {
            return;
        };
        let module = self.module_root.as_deref().and_then(resolve_dir);
        self.set_abs_root(crate::abs_rule_root(&dir, module.as_deref()));
    }

    /// Installs the daemon module's filter rules as a merge-file open gate.
    ///
    /// Once set, [`enter_directory`](Self::enter_directory) treats a per-dir
    /// merge file whose module-relative path these rules exclude as
    /// non-existent: its rules are never read, so they can hide nothing. The
    /// daemon's `:e` self-exclude lands in this same set, which is why an
    /// `e`-modified dir-merge in a module `filter` directive never loads its
    /// own file.
    ///
    /// upstream: exclude.c:1654-1680 parse_filter_file - a merge file hidden
    /// by `daemon_filter_list` is skipped without tripping fatal-error
    /// handling; exclude.c:1558-1571 - FILTRULE_EXCLUDE_SELF adds the merge
    /// file's basename to the containing list BEFORE the file is read.
    pub fn set_daemon_filter_gate(&mut self, gate: FilterSet) {
        self.daemon_gate = Some(gate);
    }

    /// Records the daemon module's absolute root so the gate installed by
    /// [`set_daemon_filter_gate`](Self::set_daemon_filter_gate) judges each
    /// merge file by its module-relative path, as upstream does.
    ///
    /// upstream: exclude.c:1655-1662 - `dir = line + module_dirlen` strips the
    /// module directory before `check_filter(&daemon_filter_list, ...)`.
    pub fn set_daemon_gate_root(&mut self, root: impl Into<PathBuf>) {
        self.daemon_gate_root = Some(root.into());
    }

    /// Returns `true` when the daemon module's rules hide the transfer operand
    /// `path`, as upstream's sender decides it right after the operand's
    /// `link_stat()`.
    ///
    /// The name is matched relative to the module root: the sender has entered
    /// the operand's directory, and rule_matches() prepends that directory
    /// minus the module prefix to an absolute-path rule (exclude.c:1022-1027).
    /// Under `--relative` each parent directory is checked too, and a hidden
    /// one hides the operand.
    ///
    /// upstream: flist.c:3030-3032 - `is_excluded(fbuf, .., SERVER_FILTERS)`,
    /// which consults only `daemon_filter_list` (exclude.c:1111-1115), and
    /// `relative_paths && path_is_daemon_excluded(fbuf, 1)` (flist.c:575-595).
    #[must_use]
    pub fn daemon_hides_operand(&self, path: &Path, is_dir: bool, relative: bool) -> bool {
        let (Some(gate), Some(root)) = (&self.daemon_gate, &self.daemon_gate_root) else {
            return false;
        };
        let Ok(name) = path.strip_prefix(root) else {
            return false;
        };
        if name.as_os_str().is_empty() {
            return false;
        }
        !gate.allows_name(name, is_dir)
            || (relative
                && name
                    .ancestors()
                    .skip(1)
                    .take_while(|dir| !dir.as_os_str().is_empty())
                    .any(|dir| !gate.allows_name(dir, true)))
    }

    /// Returns `true` when the daemon gate hides the merge file `filename`
    /// inside the directory whose transfer-relative prefix is `rel_dir`.
    ///
    /// upstream: exclude.c:1655-1664 - the checked name is the merge file's
    /// path relative to the module root (`dirbuf` + pattern with `module_dir`
    /// stripped), matched with `name_flags == 0` (never as a directory).
    fn daemon_gate_hides(&self, directory: &Path, rel_dir: Option<&str>, filename: &str) -> bool {
        let Some(gate) = &self.daemon_gate else {
            return false;
        };
        let module_rel_dir = self
            .daemon_gate_root
            .as_ref()
            .and_then(|root| directory.strip_prefix(root).ok())
            .map(path_to_forward_slash);
        let joined = match module_rel_dir.as_deref().or(rel_dir) {
            Some(dir) if !dir.is_empty() => format!("{dir}/{filename}"),
            _ => filename.to_owned(),
        };
        // upstream: exclude.c:1659-1662 strips module_dir off an absolute
        // spelling so the anchored daemon rule still matches; the relative
        // spelling here only needs its leading `/` (an anchor-root merge
        // filename) removed to match the same module-relative form.
        let rel = joined.trim_start_matches('/');
        !gate.allows(Path::new(rel), false)
    }

    /// Returns the directory of a per-dir merge file relative to the transfer
    /// root, as a forward-slash string, or `None` when re-anchoring is not in
    /// effect (no root set, the path is the root itself, or it is not below the
    /// root). The returned prefix never has leading or trailing slashes.
    fn merge_rel_dir(&self, directory: &Path) -> Option<String> {
        let root = self.transfer_root.as_ref()?;
        let rel = directory.strip_prefix(root).ok()?;
        let joined = path_to_forward_slash(rel);
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    /// Returns `true` if the path should be included in the transfer.
    ///
    /// Global rules and per-directory scopes are interleaved by source order:
    /// a global rule defined before a `dir-merge` directive is consulted before
    /// that scope's rules, and one defined after is consulted afterwards
    /// (`directive_order` records the split). Within one merge config, scopes
    /// are evaluated innermost-to-outermost. First matching rule wins; paths
    /// that match no rule are included by default. Mirrors upstream
    /// `exclude.c:check_filter()` walking one list and recursing into a
    /// `FILTRULE_PERDIR_MERGE` entry at its own position.
    ///
    /// This is the traversal-driven sender entry point: synthetic
    /// `pattern/**` descendant matchers (produced for anchored excludes
    /// like `- /bar`) are skipped because the walk itself handles
    /// descendant exclusion by not descending into excluded directories.
    /// Mirrors upstream `exclude.c:rule_matches()` which has no descendant
    /// matching at all.
    ///
    /// Scopes pushed by non-inheriting merge configs (`FILTRULE_NO_INHERIT`,
    /// e.g. `:C`) are consulted only at the depth they were pushed at, so
    /// rules from a parent directory's `.cvsignore` do not leak into a
    /// deeper child walk.
    ///
    /// `is_dir` should be `true` when the path refers to a directory.
    #[must_use]
    pub fn allows(&self, path: &Path, is_dir: bool) -> bool {
        // upstream: exclude.c:1195-1200 check_filter() walks one list and
        // consults a FILTRULE_PERDIR_MERGE entry at its own position. A global
        // rule defined BEFORE the dir-merge directive (smaller order than the
        // directive's recorded position) therefore wins over the merge file's
        // rules; one defined at or after the directive loses to them. Compare
        // the winning scope's directive position against the global first-match
        // order to reproduce that interleaving.
        match self.best_scope(path, is_dir, false) {
            Some(scope)
                if self
                    .global
                    .transfer_match_order_during_traversal(path, is_dir)
                    .is_none_or(|global_order| scope.directive_order <= global_order) =>
            {
                scope.filter_set.allows_during_traversal(path, is_dir)
            }
            _ => self.global.allows_during_traversal(path, is_dir),
        }
    }

    /// Selects the per-directory scope whose rules win under upstream's
    /// source-ordered first-match, or `None` when no applicable scope matches.
    ///
    /// Scopes are scanned innermost-first. Among matching scopes the one with
    /// the smallest [`directive_order`](DirScope::directive_order) wins: an
    /// earlier `dir-merge` directive sits earlier in upstream's single rule
    /// list. Ties (scopes of the same merge config across nested directories)
    /// keep the innermost, preserving upstream's local-before-inherited order
    /// within one mergelist.
    fn best_scope(&self, path: &Path, is_dir: bool, deletion: bool) -> Option<&DirScope> {
        let mut best: Option<&DirScope> = None;
        for scope in self.scopes.iter().rev() {
            if !self.scope_applies_here(scope) || scope.filter_set.is_empty() {
                continue;
            }
            let matched = if deletion {
                scope_has_deletion_match(&scope.filter_set, path, is_dir)
            } else {
                scope_has_transfer_match(&scope.filter_set, path, is_dir)
            };
            if !matched {
                continue;
            }
            match best {
                Some(current) if current.directive_order <= scope.directive_order => {}
                _ => best = Some(scope),
            }
        }
        best
    }

    /// Returns `true` if deleting the path on the receiver is permitted.
    ///
    /// Global rules and per-directory scopes are interleaved by source order
    /// exactly as in [`allows`](Self::allows): a global rule before a
    /// `dir-merge` directive wins over the merge file's rules, one after loses.
    /// A path may be deleted when the deciding rule includes it (or leaves it
    /// unmatched) and no protect rule matches.
    ///
    /// Non-inheriting scopes follow the same depth-restricted lookup as
    /// [`allows`](Self::allows).
    #[must_use]
    pub fn allows_deletion(&self, path: &Path, is_dir: bool) -> bool {
        // upstream: rule_matches() has no `delete_excluded` term. The flag acts
        // once, when a rule is parsed: exclude.c:1479-1481 parse_rule_tok()
        // turns an un-modified include/exclude into a sender-side rule, which
        // the receiver then ignores. CLI rules get that at wire build time and
        // merge-file rules in `apply_merge_implicit_sender_side`, so a rule the
        // user scoped to the receiver (`-r`, `P`) still protects here.
        // upstream: exclude.c:1195-1200 - as on the transfer path, a global rule
        // preceding the dir-merge directive wins over the merge file's rules. The
        // scope decides only when its directive position is at or before the
        // global deletion first-match order.
        let result = match self.best_scope(path, is_dir, true) {
            Some(scope)
                if self
                    .global
                    .deletion_match_order_during_traversal(path, is_dir)
                    .is_none_or(|global_order| scope.directive_order <= global_order) =>
            {
                scope
                    .filter_set
                    .allows_deletion_during_traversal(path, is_dir)
            }
            _ => self.global.allows_deletion(path, is_dir),
        };

        logging::debug_log!(
            Filter,
            3,
            "allows_deletion({:?}, is_dir={is_dir}) delete_excluded={} -> {result}",
            path,
            self.delete_excluded
        );
        result
    }

    /// Returns `true` if the given scope is in effect at the chain's
    /// current depth.
    ///
    /// Inheriting scopes always apply. Non-inheriting scopes only apply
    /// at the depth they were pushed at; deeper directories must look
    /// past them. Mirrors upstream `exclude.c:push_local_filters()` which
    /// substitutes the inherited list with `lp->head = NULL` for
    /// `FILTRULE_NO_INHERIT` rules before descending.
    fn scope_applies_here(&self, scope: &DirScope) -> bool {
        scope.inherits || scope.depth == self.current_depth
    }

    /// Enters a directory, reading any per-directory merge files and pushing
    /// their rules onto the scope stack.
    ///
    /// For each configured merge file, checks whether the file exists in the
    /// given directory. If found, parses its rules and pushes a new scope.
    /// Returns a [`DirFilterGuard`] that pops the scopes when dropped.
    ///
    /// # Arguments
    ///
    /// * `directory` - Absolute path to the directory being entered
    ///
    /// # Errors
    ///
    /// Returns [`FilterChainError`] if a merge file exists but cannot be read
    /// or contains invalid syntax.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `exclude.c:push_local_filters()` which reads each registered
    /// per-dir merge file from the current directory and pushes its rules, and
    /// for the first directory of a walk also the files above it that a rule
    /// named with a `/` asks for (exclude.c:904-908).
    pub fn enter_directory(
        &mut self,
        directory: &Path,
    ) -> Result<DirFilterGuard, FilterChainError> {
        if self.current_depth == 0 {
            self.scan_parents(directory)?;
        }
        self.current_depth += 1;
        let depth = self.current_depth;
        let mut pushed_count = 0;

        // upstream: exclude.c:297-306 - leading-`/` rules in a per-dir merge
        // file are re-anchored to the merge file's directory (relative to the
        // module root). Compute that directory once for every merge file read
        // in this directory.
        let rel_dir_prefix = self.merge_rel_dir(directory);

        for config_index in 0..self.merge_configs.len() {
            let config = &self.merge_configs[config_index];
            let merge_path = directory.join(config.filename());

            // upstream: exclude.c:1654-1680 - a merge file hidden by the
            // daemon's own filter list is treated as non-existent, so a
            // daemon-excluded (or `:e` self-excluded) merge file contributes
            // no rules at all.
            if self.daemon_gate_hides(directory, rel_dir_prefix.as_deref(), config.filename()) {
                continue;
            }

            let source = config.contents_source();
            let content = match crate::read_per_dir_merge_file(&merge_path, source) {
                Ok(Some(content)) => content,
                Ok(None) => continue,
                Err(e) => {
                    self.pop_scopes_at_depth(depth);
                    self.current_depth -= 1;
                    return Err(FilterChainError::Io {
                        path: merge_path,
                        source: e,
                    });
                }
            };

            let rules = match self.parse_merge_rules(config, &content, &merge_path) {
                Ok(rules) => rules,
                Err(e) => {
                    self.pop_scopes_at_depth(depth);
                    self.current_depth -= 1;
                    return Err(e);
                }
            };

            // upstream: exclude.c:1573-1582 - a `:` (FILTRULE_PERDIR_MERGE)
            // directive inside a merge file registers a new per-directory
            // merge that takes effect for the current directory and below.
            // `:C` is the common case: register `.cvsignore` as a CVS-style
            // ignore list (no_inherit, word_split). Standard FilterSet
            // compilation drops DirMerge rules, so handle them here by
            // loading the named file from the current directory and folding
            // its tokens into this scope.
            let (rules, mut dir_merge_descriptors) = split_dir_merge_rules(rules);

            // upstream: exclude.c:1542-1551 parse_filter_str() - a `!`
            // (FILTRULE_CLEAR_LIST) in a per-directory merge file runs
            // `pop_filter_list(listp)` and THEN `listp->head = NULL`, so it
            // drops the mergelist's inherited ancestor rules, not just this
            // directory's own section. Only an inheriting config accumulates
            // ancestor rules to clear (a non-inheriting `:C`-style list is
            // re-read fresh per directory), so gate on `config.inherits()` to
            // match the engine local-copy path (context_impl/transfer.rs, which
            // clears `layers[index]` only when `rule.options().inherit_rules()`).
            let clears_inherited = config.inherits()
                && rules
                    .iter()
                    .any(|r| matches!(r.action(), FilterAction::Clear));

            if rules.is_empty() && dir_merge_descriptors.is_empty() {
                continue;
            }

            let config = &self.merge_configs[config_index];
            let delete_excluded = self.delete_excluded;

            // upstream: exclude.c:1447-1456 - a `dir-merge` directive parsed from
            // inside a side-restricted per-directory merge (e.g. `:s .filt`)
            // inherits the container's FILTRULES_SIDES, so the rules it later
            // loads (and every descendant reload of the registered config) become
            // side-restricted too. Without this, a nested `dir-merge .filt2`
            // declared inside a `:s` merge stays two-sided and its `- *.deep`
            // wrongly protects flist-absent files from receiver-side deletion.
            let (sender, receiver) = config.sides();
            for descriptor in &mut dir_merge_descriptors {
                descriptor.sender_only |= sender;
                descriptor.receiver_only |= receiver;
            }

            // upstream: exclude.c:297-306 add_rule - FILTRULE_ABS_PATH keeps a
            // leading `/` anchored to the transfer root, so a dir-merge declared
            // with the `/` modifier skips the merge-directory re-anchoring.
            let reanchor_dir = if config.is_anchor_root() {
                None
            } else {
                rel_dir_prefix.as_deref()
            };
            let modified_rules: Vec<FilterRule> = rules
                .into_iter()
                .map(|rule| config.apply_modifiers(rule))
                .map(|rule| reanchor_merge_rule(rule, reanchor_dir))
                .map(|rule| apply_merge_implicit_sender_side(rule, delete_excluded))
                .collect();

            // Capture before the mutable-borrow clear below drops the `config`
            // reference into `self.merge_configs`.
            let config_inherits = config.inherits();
            let config_directive_order = config.directive_order();

            let filter_set = match FilterSet::from_rules(modified_rules) {
                Ok(set) => set,
                Err(e) => {
                    self.pop_scopes_at_depth(depth);
                    self.current_depth -= 1;
                    return Err(FilterChainError::Filter(e));
                }
            };

            // upstream: exclude.c:1542-1551 - drop the inherited ancestor rules
            // of THIS mergelist (same `config_index`) before the current
            // directory's own section is pushed. The removed scopes are stashed
            // in `cleared_scopes` and restored when this directory is left, so a
            // sibling directory without a `!` still sees the parent rules
            // (exclude.c:pop_local_filters rebuilds the pre-descent mergelist).
            // Runs even when `filter_set` is empty (a lone `!`), so the clear is
            // never a no-op. FilterSet::from_rules already applied the
            // within-file clear (rules before `!` in this same file).
            if clears_inherited {
                self.clear_inherited_scopes(config_index, depth);
            }

            if !filter_set.is_empty() {
                self.scopes.push(DirScope {
                    depth,
                    filter_set: filter_set.with_abs_root(self.abs_root.as_ref()),
                    inherits: config_inherits,
                    config_index: Some(config_index),
                    directive_order: config_directive_order,
                });
                pushed_count += 1;
            }

            // upstream: exclude.c:1573-1582 - for each `:`/`:C` directive
            // encountered in the merge file body, attempt to load the named
            // file from the current directory now. The dir-merge rule itself
            // carries the modifier flags (cvs_mode, no_inherit) that decide
            // how to parse the file and whether descendant scopes inherit.
            for descriptor in dir_merge_descriptors {
                // upstream: exclude.c:391 - a `dir-merge` directive parsed from
                // inside a merge file is appended to the global
                // `mergelist_parents`, so `push_local_filters()` re-reads it in
                // every descendant directory. An inheriting dir-merge must
                // therefore become a persistent per-directory config, not just
                // a one-shot read of the current directory. Non-inheriting
                // (`:C`, no-inherit) variants stay one-shot to avoid leaking
                // into sibling subtrees. Dedupe by filename like upstream's
                // "already mentioned" guard (exclude.c:359-376).
                if !descriptor.no_inherit
                    && !self
                        .merge_configs
                        .iter()
                        .any(|c| c.filename() == descriptor.filename)
                {
                    self.merge_configs.push(
                        DirMergeConfig::new(descriptor.filename.clone())
                            .with_cvs_mode(descriptor.cvs_mode)
                            .with_inherit(true)
                            .with_sender_only(descriptor.sender_only)
                            .with_receiver_only(descriptor.receiver_only)
                            // upstream: exclude.c - FILTRULE_NO_PREFIXES / ABS_PATH
                            // from the `:`-rule template propagate to the
                            // registered per-directory config.
                            .with_no_prefixes(
                                descriptor.no_prefixes,
                                descriptor.no_prefixes_include,
                            )
                            .with_word_split(descriptor.word_split)
                            .with_anchor_root(descriptor.abs_path)
                            .with_named_by_file(),
                    );
                }
                pushed_count += self.load_inline_dir_merge(directory, depth, &descriptor)?;
            }
        }

        Ok(DirFilterGuard {
            depth,
            pushed_count,
        })
    }

    /// Loads a `:C` style per-directory merge declared inside another merge
    /// file. Returns the number of scopes successfully pushed.
    ///
    /// Reads `directory/<filename>` if present and folds its rules into a
    /// new scope at `depth`. CVS-mode and no-prefix entries are read as
    /// literal patterns; other dir-merge variants reuse the standard rule
    /// parser. The scope inherits to descendant directories
    /// only when the source rule does not carry the no-inherit modifier.
    ///
    /// upstream: exclude.c:1573-1582 - a `:` directive inside a merge file
    /// expands to a fresh per-directory merge for the current scope.
    fn load_inline_dir_merge(
        &mut self,
        directory: &Path,
        depth: usize,
        descriptor: &InlineDirMerge,
    ) -> Result<usize, FilterChainError> {
        let merge_path = directory.join(&descriptor.filename);
        // upstream: exclude.c:1654-1680 - the daemon-list gate guards EVERY
        // parse_filter_file() open, so a dir-merge declared inside another
        // merge file is refused the same way a top-level one is.
        if self.daemon_gate_hides(
            directory,
            self.merge_rel_dir(directory).as_deref(),
            &descriptor.filename,
        ) {
            return Ok(0);
        }
        let source = RuleSource::FileReadEarlier;
        let content = match crate::read_per_dir_merge_file(&merge_path, source) {
            Ok(Some(content)) => content,
            Ok(None) => return Ok(0),
            Err(e) => {
                self.pop_scopes_at_depth(depth);
                self.current_depth -= 1;
                return Err(FilterChainError::Io {
                    path: merge_path,
                    source: e,
                });
            }
        };

        // upstream: exclude.c:1273-1275 - a dir-merge template carrying
        // FILTRULE_NO_PREFIXES (`-`/`+`) skips the short-prefix dispatch and
        // consumes each line as a literal exclude (or include for `+`).
        let report_name = crate::per_dir_merge_report_name(&merge_path);
        let rules = if descriptor.no_prefixes || descriptor.cvs_mode {
            parse_rules_no_prefixes(
                &content,
                &report_name,
                descriptor.no_prefixes_include,
                descriptor.cvs_mode,
                descriptor.word_split || descriptor.cvs_mode,
            )
        } else if descriptor.word_split {
            match parse_rules_word_split(
                &content,
                &report_name,
                descriptor.specifies_side(),
                &self.cvs,
            ) {
                Ok(rules) => rules,
                Err(e) => {
                    self.pop_scopes_at_depth(depth);
                    self.current_depth -= 1;
                    return Err(FilterChainError::from_rules(merge_path, e));
                }
            }
        } else {
            match parse_rules_in(
                &content,
                &report_name,
                descriptor.specifies_side(),
                &self.cvs,
            ) {
                Ok(rules) => rules,
                Err(e) => {
                    self.pop_scopes_at_depth(depth);
                    self.current_depth -= 1;
                    return Err(FilterChainError::from_rules(merge_path, e));
                }
            }
        };

        if rules.is_empty() {
            return Ok(0);
        }

        let delete_excluded = self.delete_excluded;
        let rules: Vec<FilterRule> = rules
            .into_iter()
            .map(|rule| apply_dir_merge_inherited_side(rule, descriptor))
            .map(|rule| apply_merge_implicit_sender_side(rule, delete_excluded))
            .collect();

        let filter_set = match FilterSet::from_rules(rules) {
            Ok(set) => set,
            Err(e) => {
                self.pop_scopes_at_depth(depth);
                self.current_depth -= 1;
                return Err(FilterChainError::Filter(e));
            }
        };

        if filter_set.is_empty() {
            return Ok(0);
        }

        // An inheriting `:` dir-merge is also registered as a persistent config
        // (see enter_directory), so descendant loads run through the main loop
        // under that config's index. Tag this one-shot scope with the same
        // index so a descendant `!` clears it as one mergelist; unregistered
        // (no-inherit) variants have no cross-directory identity.
        let config_index = self
            .merge_configs
            .iter()
            .position(|c| c.filename() == descriptor.filename);
        let directive_order =
            config_index.map_or(0, |index| self.merge_configs[index].directive_order());

        // upstream: exclude.c:1402-1409 - `:C` implies FILTRULE_NO_INHERIT,
        // so the loaded rules apply only to the directory containing the
        // outer merge file, not to descendants. Other dir-merge variants
        // preserve their explicit no-inherit setting.
        self.scopes.push(DirScope {
            depth,
            filter_set: filter_set.with_abs_root(self.abs_root.as_ref()),
            inherits: !descriptor.no_inherit,
            config_index,
            directive_order,
        });
        Ok(1)
    }

    /// Leaves a directory, removing all scopes pushed at the given depth.
    ///
    /// This is called when leaving a directory to restore filter state.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `exclude.c:pop_local_filters()` which restores the filter list
    /// state from before entering the directory.
    pub fn leave_directory(&mut self, guard: DirFilterGuard) {
        self.pop_scopes_at_depth(guard.depth);
        self.restore_cleared_scopes(guard.depth);
        self.current_depth = self.current_depth.saturating_sub(1);
        // upstream: exclude.c:926-966 pop_local_filters() - the state saved
        // before the first directory holds no rules of the directories above.
        // The merge files those rules name go with them: read below the next
        // source, one could include what the rules above that source hide.
        if self.current_depth == 0 && !self.keeps_parent_rules {
            self.pop_scopes_at_depth(0);
            // No scope is left that refers to one of the others by its index.
            self.merge_configs.retain(|config| !config.is_named_above());
        }
    }

    /// Reads the merge files above `first_dir` now and keeps their rules for
    /// as long as the chain lives.
    ///
    /// For a caller that enters each directory on a clone of the chain: called
    /// once on the chain it clones, so no clone reads those files again.
    /// Without it [`enter_directory`](Self::enter_directory) reads them for the
    /// first directory of each walk.
    ///
    /// # Errors
    ///
    /// As [`enter_directory`](Self::enter_directory). A file that exists but
    /// that only this process's own sandbox denies is an error too.
    pub fn finish_merge_setup(&mut self, first_dir: &Path) -> Result<(), FilterChainError> {
        self.keeps_parent_rules = true;
        self.scan_parents(first_dir)
    }

    /// Reports whether merge files above the transfer are still to be read.
    #[must_use]
    pub fn has_pending_parent_scan(&self) -> bool {
        self.merge_configs
            .iter()
            .any(|config| config.parent_scan().is_some())
    }

    /// Reads the merge files in the directories above `first_dir`, each rule
    /// from the directory its name gives, outermost first. Their rules are
    /// inherited by every directory entered below.
    ///
    /// # Errors
    ///
    /// As [`finish_merge_setup`](Self::finish_merge_setup). The chain then
    /// holds a part of the rules above, so every caller ends the run.
    ///
    /// # Upstream Reference
    ///
    /// - `exclude.c:904-908` push_local_filters() - once per rule, ahead of the
    ///   first directory's own file.
    /// - `exclude.c:819-839` setup_merge_file() - `lp->tail = NULL` makes the
    ///   rules inherited ones.
    fn scan_parents(&mut self, first_dir: &Path) -> Result<(), FilterChainError> {
        if !self.has_pending_parent_scan() {
            return Ok(());
        }
        let parent = first_dir.parent().unwrap_or(first_dir);
        self.parent_rules.take_if(|known| known.dir != parent);
        let known = self.parent_rules.is_some();
        let mut repeated = ParentRules {
            dir: parent.to_path_buf(),
            scopes: Vec::new(),
            nested: Vec::new(),
        };
        for index in 0..self.merge_configs.len() {
            let config = &mut self.merge_configs[index];
            let Some(name) = config.parent_scan().map(str::to_owned) else {
                continue;
            };
            let repeats = config.scans_every_source() && !self.keeps_parent_rules;
            if !repeats {
                config.finish_parent_scan();
            } else if known {
                continue;
            }
            let first_new = self.scopes.len();
            let first_nested = self.merge_configs.len();
            for dir in parent_scan_dirs(&name, first_dir, self.module_root.as_deref()) {
                self.load_parent_merge_file(index, &dir)?;
            }
            if repeats {
                let scopes = self.scopes.get(first_new..).unwrap_or_default();
                repeated.scopes.extend_from_slice(scopes);
                let nested = &self.merge_configs[first_nested..];
                repeated.nested.extend_from_slice(nested);
            }
        }
        if let Some(known) = &self.parent_rules {
            self.scopes.extend_from_slice(&known.scopes);
            self.merge_configs.extend_from_slice(&known.nested);
        } else {
            self.parent_rules = Some(repeated);
        }
        Ok(())
    }

    /// Reads the file of merge config `config_index` in the directory `dir`
    /// above the transfer.
    fn load_parent_merge_file(
        &mut self,
        config_index: usize,
        dir: &ParentDir,
    ) -> Result<(), FilterChainError> {
        let config = &self.merge_configs[config_index];
        // upstream: exclude.c:1654-1680 - as for every other merge file.
        if self.daemon_gate_hides(&dir.path, None, config.filename()) {
            return Ok(());
        }
        let path = dir.path.join(config.filename());
        let source = config.contents_source();
        let content = match crate::merge_open::read_parent_merge_file(&path, source) {
            Ok(Some(content)) => content,
            Ok(None) => return Ok(()),
            Err(source) => return Err(FilterChainError::Io { path, source }),
        };
        let rules = self.parse_merge_rules(config, &content, &path)?;
        // upstream: exclude.c:828-836 - without inheritance the rules are
        // parsed, so that a bad one ends the run, and thrown away.
        if !config.inherits() {
            return Ok(());
        }

        let (rules, nested) = split_dir_merge_rules(rules);
        let clears = rules
            .iter()
            .any(|rule| matches!(rule.action(), FilterAction::Clear));
        let rules: Vec<FilterRule> = rules
            .into_iter()
            .map(|rule| config.apply_modifiers(rule))
            .map(|rule| anchor_at_parent(rule, &dir.prefix))
            .map(|rule| apply_merge_implicit_sender_side(rule, self.delete_excluded))
            .collect();
        let filter_set = FilterSet::from_rules(rules).map_err(FilterChainError::Filter)?;
        let scope = DirScope {
            depth: 0,
            filter_set: filter_set.with_abs_root(self.abs_root.as_ref()),
            inherits: true,
            config_index: Some(config_index),
            directive_order: config.directive_order(),
        };
        let (sender, receiver) = config.sides();

        // upstream: exclude.c:1542-1551 - `!` drops what this list holds.
        if clears {
            self.scopes
                .retain(|scope| scope.config_index != Some(config_index));
        }
        if !scope.filter_set.is_empty() {
            self.scopes.push(scope);
        }
        // upstream: exclude.c:1573-1582 - a `:` rule in the file is read from
        // the transfer's first directory on.
        for rule in nested {
            let filename = crate::merge_file_basename(&rule.filename);
            if self.merge_configs.iter().all(|c| c.filename() != filename) {
                self.merge_configs.push(
                    DirMergeConfig::new(filename)
                        .with_cvs_mode(rule.cvs_mode)
                        .with_inherit(!rule.no_inherit)
                        .with_sender_only(rule.sender_only || sender)
                        .with_receiver_only(rule.receiver_only || receiver)
                        .with_no_prefixes(rule.no_prefixes, rule.no_prefixes_include)
                        .with_word_split(rule.word_split)
                        .with_anchor_root(rule.abs_path)
                        .with_named_above()
                        .with_named_by_file(),
                );
            }
        }
        Ok(())
    }

    /// Parses `content`, read from the merge file `path` of `config`.
    fn parse_merge_rules(
        &self,
        config: &DirMergeConfig,
        content: &str,
        path: &Path,
    ) -> Result<Vec<FilterRule>, FilterChainError> {
        let report_name = crate::per_dir_merge_report_name(path);
        let parsed = if config.no_prefixes() || config.cvs_mode() {
            // upstream: exclude.c:1273-1275 - the `-`/`+` modifier on the
            // dir-merge template skips short-prefix dispatch, so each
            // line becomes a literal exclude (or include for `+`). `C`
            // implies NO_PREFIXES | WORD_SPLIT (exclude.c:1402-1409), and
            // its CVS_IGNORE makes a bare `!` clear the list. The `w`
            // modifier (e.g. `:w-`) tokenises on whitespace instead of
            // per line.
            return Ok(parse_rules_no_prefixes(
                content,
                &report_name,
                config.no_prefixes_include(),
                config.cvs_mode(),
                config.word_split() || config.cvs_mode(),
            ));
        } else if config.word_split() {
            // upstream: exclude.c:1786-1787 - the `w` modifier splits the merge
            // file on any whitespace and parses every token as its own
            // rule (comments are not stripped, line 1806).
            parse_rules_word_split(content, &report_name, config.specifies_side(), &self.cvs)
        } else {
            parse_rules_in(content, &report_name, config.specifies_side(), &self.cvs)
        };
        parsed.map_err(|error| FilterChainError::from_rules(path.to_path_buf(), error))
    }

    /// Loads the per-directory merge scopes for `root`/`relative` onto a chain
    /// that carries no scopes yet, entering `root` and then every component of
    /// `relative` in turn.
    ///
    /// This is the random-access form of the walk's
    /// [`enter_directory`](Self::enter_directory) /
    /// [`leave_directory`](Self::leave_directory) stack: a caller that reaches
    /// directories in no particular order takes a fresh clone of its rule chain
    /// and rebuilds the ancestor scopes for the one directory it is about to
    /// judge. `relative` is the directory's path below `root`; an empty path or
    /// `.` loads `root` alone.
    ///
    /// A merge file that does not exist, cannot be opened, or is refused is
    /// skipped, exactly as [`enter_directory`](Self::enter_directory) skips it.
    ///
    /// # Errors
    ///
    /// An error carrying a [`PerDirMergeStop`](crate::PerDirMergeStop), which
    /// must end the run.
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `exclude.c:change_local_filter_dir()`, which pops the merge
    /// state above the requested depth and calls `push_local_filters()` for the
    /// new directory. Upstream can keep a stack because its callers descend in
    /// sorted order; rebuilding from `root` reaches the same state for any
    /// directory without that ordering assumption.
    pub fn reload_for_directory(&mut self, root: &Path, relative: &Path) -> io::Result<()> {
        self.enter_unless_stopped(root)?;
        if relative.as_os_str().is_empty() || relative == Path::new(".") {
            return Ok(());
        }
        let mut cursor = root.to_path_buf();
        for component in relative {
            cursor.push(component);
            self.enter_unless_stopped(&cursor)?;
        }
        Ok(())
    }

    /// Enters `directory` as [`enter_directory`](Self::enter_directory) does,
    /// skipping a merge file that cannot be opened or parsed.
    ///
    /// # Errors
    ///
    /// An error carrying a [`PerDirMergeStop`](crate::PerDirMergeStop), which
    /// must end the run.
    pub fn enter_unless_stopped(&mut self, directory: &Path) -> io::Result<Option<DirFilterGuard>> {
        match self.enter_directory(directory) {
            Ok(guard) => Ok(Some(guard)),
            Err(FilterChainError::Io { source, .. })
                if crate::PerDirMergeStop::of(&source).is_some() =>
            {
                Err(source)
            }
            Err(_) => Ok(None),
        }
    }

    /// Returns `true` if the chain has no rules at all (global, per-directory
    /// scopes, or per-directory merge configs).
    ///
    /// A chain that carries only a dir-merge directive (e.g. a client's `-F`
    /// `.rsync-filter` transmitted to a server-side receiver) has an empty
    /// `global` rule set and no active `scopes` until a directory is entered,
    /// but it is emphatically not empty: the merge config governs which
    /// destination entries the `--delete` pass may remove. Omitting
    /// `merge_configs` here made such a chain read as empty, so the receiver's
    /// deletion path fell back to the wrong chain and deleted dir-merge-protected
    /// entries. Account for `merge_configs` so a merge-only chain is recognised
    /// as populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.global.is_empty() && self.scopes.is_empty() && self.merge_configs.is_empty()
    }

    /// Number of active per-directory filter scopes on the stack.
    #[must_use]
    pub fn scope_depth(&self) -> usize {
        self.scopes.len()
    }

    /// Directory nesting level relative to the transfer root.
    #[must_use]
    pub fn current_depth(&self) -> usize {
        self.current_depth
    }

    /// Base filter set applied before any per-directory rules.
    #[must_use]
    pub fn global(&self) -> &FilterSet {
        &self.global
    }

    /// Removes all scopes at the specified depth.
    fn pop_scopes_at_depth(&mut self, depth: usize) {
        self.scopes.retain(|scope| scope.depth != depth);
    }

    /// Removes the inherited ancestor scopes of the given merge config,
    /// stashing them for restoration when the clearing directory is left.
    ///
    /// Mirrors upstream `exclude.c:1542-1551`, where a per-directory `!`
    /// clears the mergelist's inherited head. Only scopes with the same
    /// `config_index` are removed, matching `pop_filter_list(listp)` operating
    /// on a single list; scopes belonging to other per-directory merge files
    /// (a different `listp`) are left untouched.
    fn clear_inherited_scopes(&mut self, config_index: usize, depth: usize) {
        let mut i = 0;
        while i < self.scopes.len() {
            if self.scopes[i].config_index == Some(config_index) {
                let scope = self.scopes.remove(i);
                self.cleared_scopes.push(ClearedScope { depth, scope });
            } else {
                i += 1;
            }
        }
    }

    /// Restores scopes cleared by a `!` at the given depth, re-establishing the
    /// pre-descent mergelist for sibling directories.
    ///
    /// Mirrors upstream `exclude.c:pop_local_filters()`. Restored scopes are
    /// re-inserted in stack order (by depth, then config index) so evaluation
    /// still walks innermost-to-outermost correctly.
    fn restore_cleared_scopes(&mut self, depth: usize) {
        if !self.cleared_scopes.iter().any(|c| c.depth == depth) {
            return;
        }
        let mut i = 0;
        while i < self.cleared_scopes.len() {
            if self.cleared_scopes[i].depth == depth {
                let restored = self.cleared_scopes.remove(i).scope;
                self.scopes.push(restored);
            } else {
                i += 1;
            }
        }
        self.scopes.sort_by(|a, b| {
            (a.depth, a.config_index.unwrap_or(usize::MAX))
                .cmp(&(b.depth, b.config_index.unwrap_or(usize::MAX)))
        });
    }

    /// Pushes a pre-built filter set as a per-directory scope.
    ///
    /// This is useful for testing or when rules are obtained from sources
    /// other than merge files (e.g., received over the wire from a remote
    /// sender).
    pub fn push_scope(&mut self, filter_set: FilterSet) -> DirFilterGuard {
        self.current_depth += 1;
        let depth = self.current_depth;
        let is_empty = filter_set.is_empty();
        if !is_empty {
            self.scopes.push(DirScope {
                depth,
                filter_set: filter_set.with_abs_root(self.abs_root.as_ref()),
                inherits: true,
                config_index: None,
                directive_order: 0,
            });
        }
        DirFilterGuard {
            depth,
            pushed_count: usize::from(!is_empty),
        }
    }
}

/// Applies upstream's per-token implicit FILTRULE_SENDER_SIDE flip to a rule
/// expanded from a merge file when `--delete-excluded` is active.
///
/// Mirrors `exclude.c:1478-1481 parse_rule_tok`: the OR fires for every
/// include/exclude rule produced by the parser unless the user explicitly
/// requested a side via the `s` or `r` modifier, in which case the
/// FILTRULES_SIDES bit is already set and the OR is skipped. Merge and
/// dir-merge wrappers themselves are excluded by the FILTRULE_MERGE_FILE /
/// FILTRULE_PERDIR_MERGE check, which oc-rsync handles by extracting those
/// directives before calling this helper.
fn apply_merge_implicit_sender_side(rule: FilterRule, delete_excluded: bool) -> FilterRule {
    if !delete_excluded {
        return rule;
    }
    if !matches!(rule.action(), FilterAction::Include | FilterAction::Exclude) {
        return rule;
    }
    if rule.specifies_side() {
        return rule;
    }
    rule.with_receiver(false)
}

/// Applies a nested dir-merge's inherited side modifier to a loaded rule.
///
/// When a `dir-merge` directive is side-restricted (its own `s`/`r` modifier,
/// or inherited from a side-restricted container per-directory merge), the
/// rules it loads default to that side unless they carry their own. Only
/// two-sided include/exclude rules are adjusted, matching upstream's
/// `FILTRULES_SIDES` inheritance (exclude.c:1447-1456); a rule that already
/// specifies a side keeps it.
fn apply_dir_merge_inherited_side(rule: FilterRule, descriptor: &InlineDirMerge) -> FilterRule {
    if !descriptor.sender_only && !descriptor.receiver_only {
        return rule;
    }
    if !matches!(rule.action(), FilterAction::Include | FilterAction::Exclude) {
        return rule;
    }
    if rule.specifies_side() {
        return rule;
    }
    rule.with_sides(descriptor.sender_only, descriptor.receiver_only)
}

/// Description of a dir-merge directive parsed from another merge file.
///
/// Captures the pieces of the source [`FilterRule`] that drive how the
/// referenced file should be loaded: the filename (e.g. `.cvsignore`),
/// whether to treat its contents as a CVS-style ignore list, and whether
/// the loaded rules should propagate to descendant directories.
#[derive(Clone, Debug)]
struct InlineDirMerge {
    filename: String,
    cvs_mode: bool,
    no_inherit: bool,
    /// Restricts the rules loaded from this merge to the sender side.
    ///
    /// Set from the source `dir-merge` rule's own `s` modifier, then OR-ed
    /// with the side of the containing per-directory merge so a `dir-merge`
    /// nested inside a `:s` merge inherits sender-side. upstream:
    /// `exclude.c:1447-1456` inherits `FILTRULES_SIDES` from the template.
    sender_only: bool,
    /// Receiver-side counterpart of [`Self::sender_only`] (`r` modifier).
    receiver_only: bool,
    /// `-`/`+` modifier (FILTRULE_NO_PREFIXES): each merged line is a literal
    /// pattern rather than a prefixed rule.
    no_prefixes: bool,
    /// Pairs with [`Self::no_prefixes`]: `true` selects the `+` (include)
    /// variant, `false` the `-` (exclude) variant.
    no_prefixes_include: bool,
    /// `/` modifier (FILTRULE_ABS_PATH): anchor merged rules to the transfer
    /// root rather than the merge file's own directory.
    abs_path: bool,
    /// `w` modifier (FILTRULE_WORD_SPLIT): tokenise the merge file on any
    /// whitespace instead of one rule per line.
    word_split: bool,
}

impl InlineDirMerge {
    /// See [`DirMergeConfig::specifies_side`].
    const fn specifies_side(&self) -> bool {
        self.sender_only || self.receiver_only
    }
}

/// `dir` as the kernel resolves it, or made absolute when it does not exist.
fn resolve_dir(dir: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .ok()
}

/// Joins a relative path's normal components with `/`, ignoring any leading
/// `./`, `..`, or root components. Produces the module-root-relative directory
/// string used to re-anchor merge-file rules.
fn path_to_forward_slash(path: &Path) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.components() {
        if let Component::Normal(part) = component
            && let Some(s) = part.to_str()
        {
            parts.push(s);
        }
    }
    parts.join("/")
}

/// Re-anchors a single rule read from a per-directory merge file.
///
/// upstream: exclude.c:297-306 add_rule - under `XFLG_ANCHORED2ABS`, a rule
/// whose pattern begins with `/` is rewritten to be anchored at the merge
/// file's directory rather than the module root. oc-rsync expresses root
/// anchoring as a leading `/` in the pattern, so `/file1` from merge directory
/// `foo` becomes `/foo/file1`. Rules without a leading `/` (and the root merge
/// file, where `rel_dir` is `None`) are returned unchanged.
fn reanchor_merge_rule(mut rule: FilterRule, rel_dir: Option<&str>) -> FilterRule {
    if let Some(dir) = rel_dir
        && rule.pattern.first() == Some(&b'/')
    {
        // `/{dir}{pattern}`: the pattern's own leading `/` supplies the
        // separator between `dir` and the rest.
        let mut reanchored = Vec::with_capacity(1 + dir.len() + rule.pattern.len());
        reanchored.push(b'/');
        reanchored.extend_from_slice(dir.as_bytes());
        reanchored.extend_from_slice(&rule.pattern);
        rule.pattern = reanchored;
    }
    rule
}

/// Splits parsed rules into ordinary entries plus dir-merge descriptors.
///
/// Standard [`FilterSet`] compilation discards [`FilterAction::DirMerge`]
/// rules because they neither match paths nor encode a single decision.
/// Pull them out here so the caller can load each referenced file inline,
/// mirroring upstream's `:` directive that registers a fresh per-directory
/// merge from inside another merge file.
///
/// upstream: exclude.c:1573-1582 - `FILTRULE_PERDIR_MERGE` inside
/// `parse_filter_str()` adds a new per-dir rule rather than expanding the
/// file at parse time.
fn split_dir_merge_rules(rules: Vec<FilterRule>) -> (Vec<FilterRule>, Vec<InlineDirMerge>) {
    let mut keep = Vec::with_capacity(rules.len());
    let mut dir_merges = Vec::new();
    for rule in rules {
        if matches!(rule.action(), FilterAction::DirMerge) {
            let (no_prefixes, no_prefixes_include) = rule.no_prefixes();
            dir_merges.push(InlineDirMerge {
                // The merge-file layer is still text-based (its parser reads
                // lines as `str`), so the filename is rendered through UTF-8
                // here; a non-UTF-8 dir-merge FILENAME remains a known seam of
                // that layer, not of the byte-pattern model.
                filename: String::from_utf8_lossy(rule.pattern()).into_owned(),
                cvs_mode: rule.is_cvs_mode(),
                no_inherit: rule.is_no_inherit(),
                sender_only: rule.applies_to_sender() && !rule.applies_to_receiver(),
                receiver_only: rule.applies_to_receiver() && !rule.applies_to_sender(),
                no_prefixes,
                no_prefixes_include,
                abs_path: rule.is_abs_path(),
                word_split: rule.is_word_split(),
            });
        } else {
            keep.push(rule);
        }
    }
    (keep, dir_merges)
}
