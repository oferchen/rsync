//! Compiled, immutable filter set with first-match-wins evaluation.
//!
//! [`FilterSet`] is the central type in the Chain of Responsibility pattern
//! used by this crate. It compiles [`FilterRule`]s into optimised glob matchers
//! and evaluates paths against two independent chains:
//!
//! 1. **Include/Exclude** - controls transfer decisions (sender side).
//! 2. **Protect/Risk** - controls deletion decisions (receiver side).
//!
//! Both chains use first-match-wins semantics. If no rule matches in the
//! include/exclude chain, the path is included by default.
//!
//! upstream: exclude.c:check_filter() - first-match-wins evaluation loop
//! upstream: exclude.c:parse_filter_str() - rule parsing and compilation

use std::path::Path;
use std::sync::Arc;

use crate::compiled::XattrSide;
use crate::{
    FilterAction, FilterError, FilterRule, MergeFileError,
    apple_double::default_patterns as apple_double_default_patterns,
    compiled::{CompiledRule, CompiledXattrRule, apply_clear_rule},
    cvs::default_patterns as cvs_default_patterns,
    decision::{DecisionContext, FilterSetInner},
    merge::{read_rules_recursive, scope_local_clear},
};

/// Compiled, immutable collection of filter rules for fast path matching.
///
/// A `FilterSet` is built from a sequence of [`FilterRule`]s via
/// [`from_rules`](Self::from_rules) (or one of its variants). During
/// construction each rule is compiled into optimised glob matchers and
/// partitioned into two independent lists:
///
/// - **Include/Exclude** -- governs whether a path is transferred.
/// - **Protect/Risk** -- governs whether a path may be deleted on the
///   receiver when `--delete` is active.
///
/// Both lists use first-match-wins evaluation. If no include/exclude rule
/// matches, the path is included by default.
///
/// `FilterSet` is cheaply cloneable (the inner state is behind an [`Arc`]).
///
/// # Examples
///
/// ```
/// use filters::{FilterRule, FilterSet};
/// use std::path::Path;
///
/// let set = FilterSet::from_rules([
///     FilterRule::exclude("*.o"),
///     FilterRule::include("important.o"),
/// ]).unwrap();
///
/// // first-match-wins: "*.o" matches first
/// assert!(!set.allows(Path::new("main.o"), false));
/// // non-matching paths are included by default
/// assert!(set.allows(Path::new("README.md"), false));
/// ```
#[derive(Clone, Debug, Default)]
pub struct FilterSet {
    inner: Arc<FilterSetInner>,
}

impl FilterSet {
    /// Builds a [`FilterSet`] from the supplied rules.
    ///
    /// Rules are compiled in iteration order. Include/Exclude rules are placed
    /// in the transfer list while Protect/Risk rules go into the deletion list.
    /// A [`Clear`](FilterAction::Clear) rule removes all prior rules that
    /// match its side flags.
    ///
    /// # Merge and DirMerge Rules
    ///
    /// Merge rules (`. FILE`) and dir-merge rules (`: FILE`) are skipped when
    /// building the filter set. To automatically expand merge files, use
    /// [`from_rules_with_merge_expansion`](Self::from_rules_with_merge_expansion)
    /// instead.
    ///
    /// # Errors
    ///
    /// Returns [`FilterError`] if any rule's pattern cannot be compiled into a
    /// valid glob matcher.
    pub fn from_rules<I>(rules: I) -> Result<Self, FilterError>
    where
        I: IntoIterator<Item = FilterRule>,
    {
        let mut include_exclude = Vec::new();
        let mut protect_risk = Vec::new();
        let mut xattr = Vec::new();
        // upstream: exclude.c keeps every rule in one list that check_filter()
        // walks first-match-wins. We partition into two chains for matching but
        // stamp each compiled rule with its position in the original stream so
        // the deletion decision can merge the two first-matches back into a
        // single source-ordered pass.
        let mut order = 0usize;

        for rule in rules {
            // upstream: exclude.c:1013 rule_matches() - an `x`-modifier rule
            // matches xattr names only, never a path. Route it into its own
            // chain instead of dropping it so `--filter='-x user.foo'` can be
            // honoured by xattr-name matching (upstream: xattrs.c:265-266).
            if rule.is_xattr_only() {
                // `CompiledXattrRule` owns which actions carry an xattr
                // decision: the four side-bound spellings all collapse onto
                // upstream's include/exclude pair (exclude.c:1345-1358), and a
                // meta action yields None.
                if let Some(compiled) = CompiledXattrRule::new(rule) {
                    xattr.push(compiled);
                }
                continue;
            }
            match rule.action {
                FilterAction::Include | FilterAction::Exclude => {
                    let mut compiled = CompiledRule::new(rule);
                    compiled.order = order;
                    order += 1;
                    include_exclude.push(compiled);
                }
                FilterAction::Protect | FilterAction::Risk => {
                    let mut compiled = CompiledRule::new(rule);
                    compiled.order = order;
                    order += 1;
                    protect_risk.push(compiled);
                }
                FilterAction::Clear => {
                    apply_clear_rule(
                        &mut include_exclude,
                        rule.applies_to_sender,
                        rule.applies_to_receiver,
                    );
                    apply_clear_rule(
                        &mut protect_risk,
                        rule.applies_to_sender,
                        rule.applies_to_receiver,
                    );
                    // upstream: exclude.c:pop_filter_list() clears the whole
                    // active section, including any xattr-name rules.
                    xattr.clear();
                }
                FilterAction::Merge | FilterAction::DirMerge => {}
            }
        }

        Ok(Self {
            inner: Arc::new(FilterSetInner {
                include_exclude,
                protect_risk,
                xattr,
            }),
        })
    }

    /// Gives the set's absolute-path (`/` modifier) rules the directory their
    /// names are relative to, as [`abs_rule_root`] computes it.
    ///
    /// upstream: exclude.c:1022-1027 - such a rule matches `curr_dir +
    /// module_dirlen + 1`, `/` and the name. The sender's `curr_dir` is the
    /// directory its file-list names are relative to; the deleting receiver's
    /// is the destination.
    #[must_use]
    pub fn with_abs_root(mut self, root: Option<&Arc<Path>>) -> Self {
        let has_abs_rule = self
            .inner
            .include_exclude
            .iter()
            .chain(&self.inner.protect_risk)
            .any(|rule| rule.abs_path);
        if has_abs_rule {
            let inner = Arc::make_mut(&mut self.inner);
            for rule in inner
                .include_exclude
                .iter_mut()
                .chain(&mut inner.protect_risk)
            {
                rule.set_abs_root(root);
            }
        }
        self
    }

    /// Returns `true` if the set contains no compiled rules of any kind.
    ///
    /// An empty filter set allows all paths and all deletions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.include_exclude.is_empty()
            && self.inner.protect_risk.is_empty()
            && self.inner.xattr.is_empty()
    }

    /// Returns `true` when the set carries any `x`-modifier (xattr-name) rules.
    ///
    /// Callers gate xattr-name filtering on this so a transfer without any `x`
    /// rules keeps upstream's "no `saw_xattr_filter`" fast path (upstream:
    /// xattrs.c:265 only calls `name_is_excluded` when `saw_xattr_filter`).
    #[must_use]
    pub fn has_xattr_rules(&self) -> bool {
        !self.inner.xattr.is_empty()
    }

    /// Returns `true` when the extended-attribute `name` is allowed by the
    /// `x`-modifier rules.
    ///
    /// Only rules carrying the `x` modifier participate; ordinary path rules
    /// never affect the verdict. Evaluation is first-match-wins and a name that
    /// matches no rule is allowed. Mirrors upstream rsync's
    /// `name_is_excluded(name, NAME_IS_XATTR, ALL_FILTERS)` (exclude.c:1109,
    /// consulted from xattrs.c:266).
    #[must_use]
    pub fn xattr_name_allowed(&self, name: &str, side: XattrSide) -> bool {
        self.inner.xattr_name_allowed(name, side)
    }

    /// Returns `true` if the path should be included in the transfer.
    ///
    /// Evaluates sender-side include/exclude rules in definition order using
    /// first-match-wins semantics. Paths that match no rule are included by
    /// default. Perishable rules are considered during transfer checks.
    ///
    /// `is_dir` should be `true` when the path refers to a directory, which
    /// affects directory-only rules (patterns with a trailing `/`).
    #[must_use]
    pub fn allows(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .decision(path, is_dir, DecisionContext::Transfer)
            .allows_transfer()
    }

    /// Returns `true` if `path`, treated as a bare NAME, is not excluded.
    ///
    /// This is the predicate for a one-shot check against a name no traversal
    /// will revisit - upstream's `check_filter()` over the daemon filter list,
    /// as `get_local_name()` applies it to the client's destination argument
    /// (main.c:742-779). A name matching no rule is allowed, matching
    /// upstream's `return 0`.
    ///
    /// Unlike [`Self::allows`] (which assumes a single-path API caller with no
    /// traversal and so keeps every synthetic descendant matcher live) and
    /// [`Self::allows_during_traversal`] (which drops them all because the walk
    /// prunes subtrees itself), this honours the descendant matchers only for
    /// rules written in directory form. That is what upstream's `XFLG_DIR2WILD3`
    /// rewrite encodes: `- /excluded/` becomes the wildcard `/excluded/***` and
    /// covers the subtree, while `- /excluded` stays an exact compare.
    ///
    /// A leading `/` does not take part in the match, so `/excluded` names what
    /// `excluded` names, and a name that is empty without it matches no rule.
    ///
    /// upstream: exclude.c:1008-1011 - `name = fname + (*fname == '/')`, then
    /// `if (!*name ...) return 0`
    #[must_use]
    pub fn allows_name(&self, path: &Path, is_dir: bool) -> bool {
        if matches!(path.as_os_str().as_encoded_bytes(), b"" | b"/") {
            return true;
        }
        self.inner
            .first_rule_matching_name(path, is_dir)
            .is_none_or(|rule| matches!(rule.action, FilterAction::Include))
    }

    /// Like [`Self::allows`] but tailored for a tree traversal that already
    /// prunes excluded subtrees.
    ///
    /// During a directory walk the sender never descends into an excluded
    /// directory, so it does not need the synthetic descendant matchers
    /// that `- /bar` produces for the `bar/**` case. Suppressing them
    /// matches upstream `exclude.c:rule_matches()` which has no descendant
    /// matching at all - the traversal handles descendants implicitly.
    ///
    /// Use this from sender code that walks the source tree. Single-path
    /// API consumers without a traversal should keep calling
    /// [`Self::allows`].
    #[must_use]
    pub fn allows_during_traversal(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .decision_with_traversal(path, is_dir, DecisionContext::Transfer, true)
            .allows_transfer()
    }

    /// [`Self::allows_during_traversal`] for a name held as raw bytes - a
    /// received file-list name. The bytes are matched as given on every
    /// platform: upstream's `check_server_filter()` sees the received
    /// `thisname` itself (flist.c:1390), so a `\` in it is a name byte.
    #[must_use]
    pub fn allows_name_during_traversal(&self, name: &[u8], is_dir: bool) -> bool {
        self.inner.transfer_allowed_name(name, is_dir)
    }

    /// Returns `true` when any sender-side include/exclude or protect/risk
    /// rule matches the path, ignoring synthetic descendant matchers.
    ///
    /// This is the predicate per-directory scope chains use to detect
    /// whether a scope is silent on a path and should fall through to
    /// outer scopes. It mirrors upstream `exclude.c:rule_matches()`, which
    /// has no descendant matching at all - descendant exclusion in the
    /// sender walk is a side effect of not descending into excluded
    /// directories, not a rule match.
    #[must_use]
    pub(crate) fn has_transfer_rule_match(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .has_matching_rule(path, is_dir, DecisionContext::Transfer)
    }

    /// Returns `true` when any receiver-side include/exclude or protect/risk
    /// rule matches the path, ignoring synthetic descendant matchers.
    ///
    /// Mirrors upstream `exclude.c:rule_matches()` for the receiver side,
    /// matching what `check_filter()` would see when iterating the rule list
    /// during deletion checks. Used by the per-directory chain to detect
    /// scope silence on the deletion path.
    #[must_use]
    pub(crate) fn has_deletion_rule_match(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .has_matching_rule(path, is_dir, DecisionContext::Deletion)
    }

    /// Returns the source-stream `order` of the sender-side rule that decides a
    /// traversal transfer check, or `None` when no rule matches.
    ///
    /// The per-directory [`FilterChain`](crate::FilterChain) uses this to
    /// interleave a `dir-merge` scope against these global rules by source
    /// order, mirroring upstream `check_filter()` (exclude.c:1195-1200).
    #[must_use]
    pub(crate) fn transfer_match_order_during_traversal(
        &self,
        path: &Path,
        is_dir: bool,
    ) -> Option<usize> {
        self.inner.transfer_match_order(path, is_dir)
    }

    /// Returns the source-stream `order` of the receiver-side rule that decides
    /// a traversal deletion check, or `None` when no rule matches.
    ///
    /// Counterpart of [`Self::transfer_match_order_during_traversal`] for the
    /// deletion path.
    #[must_use]
    pub(crate) fn deletion_match_order_during_traversal(
        &self,
        path: &Path,
        is_dir: bool,
    ) -> Option<usize> {
        self.inner.deletion_match_order(path, is_dir)
    }

    /// Returns `true` if deleting the path on the receiver is permitted.
    ///
    /// A path may be deleted when:
    /// 1. It is *included* by receiver-side include/exclude rules (perishable
    ///    rules are ignored for deletion), **and**
    /// 2. No protect rule matches the path.
    ///
    /// This matches upstream rsync's `--delete` semantics combined with
    /// `--filter 'protect ...'`.
    #[must_use]
    pub fn allows_deletion(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .decision(path, is_dir, DecisionContext::Deletion)
            .allows_deletion()
    }

    /// Like [`Self::allows_deletion`] but tailored for a per-directory chain
    /// fall-through that has already pruned non-matching scopes.
    ///
    /// Suppresses the synthetic `pattern/**` descendant matchers that
    /// `CompiledRule::new` bakes into anchored excludes like `- /bar`.
    /// Without this, a per-dir rule installed in `./foo/.cvsignore` would
    /// match `./bar/x` via its synthetic `bar/**` matcher when the chain
    /// commits a sibling-subtree deletion decision, contradicting upstream
    /// `exclude.c:rule_matches()` which has no descendant matching at all.
    ///
    /// Use this from per-directory chain code that commits a deletion
    /// decision after deciding the scope is responsible. Single-path
    /// API consumers should keep calling [`Self::allows_deletion`].
    #[must_use]
    pub fn allows_deletion_during_traversal(&self, path: &Path, is_dir: bool) -> bool {
        self.inner
            .decision_with_traversal(path, is_dir, DecisionContext::Deletion, true)
            .allows_deletion()
    }

    /// Builds a [`FilterSet`] from the supplied rules with CVS exclusions appended.
    ///
    /// CVS exclusions are added at the end of the rule list, giving them lower
    /// priority than explicitly specified rules. This matches upstream rsync's
    /// `--cvs-exclude` (`-C`) behavior.
    ///
    /// The CVS exclusion patterns include common version control directories
    /// (`.git/`, `.svn/`, `CVS/`, etc.), build artifacts (`*.o`, `*.so`), and
    /// editor backup files (`*~`, `*.bak`).
    ///
    /// # Perishable Rules
    ///
    /// When `perishable` is `true`, the CVS patterns are marked as perishable,
    /// meaning they can be overridden by explicit include rules. This matches
    /// rsync protocol version 30+ behavior.
    ///
    /// # Examples
    ///
    /// ```
    /// use filters::{FilterRule, FilterSet};
    /// use std::path::Path;
    ///
    /// let rules = [FilterRule::include("important.o")];
    /// let set = FilterSet::from_rules_with_cvs(rules, true).unwrap();
    ///
    /// // CVS patterns exclude .o files
    /// assert!(!set.allows(Path::new("main.o"), false));
    /// // But explicit includes still work (if perishable)
    /// ```
    pub fn from_rules_with_cvs<I>(rules: I, perishable: bool) -> Result<Self, FilterError>
    where
        I: IntoIterator<Item = FilterRule>,
    {
        let mut all_rules: Vec<FilterRule> = rules.into_iter().collect();
        all_rules.extend(cvs_exclusion_rules(perishable));
        Self::from_rules(all_rules)
    }

    /// Builds a [`FilterSet`] from the supplied rules with AppleDouble
    /// exclusions appended.
    ///
    /// AppleDouble (`._foo`) sidecars are macOS metadata companion files
    /// emitted on filesystems that cannot store extended attributes natively.
    /// Replicating them across machines is rarely useful and frequently
    /// undesirable; the `--apple-double-skip` option appends `._*` to the
    /// filter chain so they are dropped from transfers.
    ///
    /// AppleDouble rules are placed at the end of the rule list so explicit
    /// include rules supplied earlier still win under first-match-wins
    /// evaluation, matching the precedence used by `--cvs-exclude`.
    ///
    /// # Perishable Rules
    ///
    /// When `perishable` is `true`, the AppleDouble pattern is marked as
    /// perishable. This should be `true` for protocol version 30 or higher,
    /// allowing explicit include rules to override the built-in exclusion.
    ///
    /// # Examples
    ///
    /// ```
    /// use filters::{FilterRule, FilterSet};
    /// use std::path::Path;
    ///
    /// let set = FilterSet::from_rules_with_apple_double(
    ///     [FilterRule::include("notes.txt")],
    ///     true,
    /// )
    /// .unwrap();
    ///
    /// assert!(!set.allows(Path::new("._notes.txt"), false));
    /// assert!(set.allows(Path::new("notes.txt"), false));
    /// ```
    pub fn from_rules_with_apple_double<I>(rules: I, perishable: bool) -> Result<Self, FilterError>
    where
        I: IntoIterator<Item = FilterRule>,
    {
        let mut all_rules: Vec<FilterRule> = rules.into_iter().collect();
        all_rules.extend(apple_double_exclusion_rules(perishable));
        Self::from_rules(all_rules)
    }

    /// Builds a [`FilterSet`] from rules, expanding merge file references.
    ///
    /// When a merge rule (`. FILE`) is encountered, the referenced file is
    /// read and its rules are inlined at that position. This process is
    /// recursive up to `max_depth` levels to prevent infinite loops.
    ///
    /// Dir-merge rules (`: FILE`) are skipped since they're processed
    /// per-directory during traversal, not at compilation time.
    ///
    /// # Arguments
    ///
    /// * `rules` - Initial filter rules, may contain merge directives
    /// * `max_depth` - Maximum merge file nesting depth (typically 10)
    ///
    /// # Errors
    ///
    /// Returns [`FilterSetError`] if a merge file cannot be read or parsed,
    /// or if the maximum depth is exceeded.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use filters::{FilterRule, FilterSet};
    ///
    /// let rules = [
    ///     FilterRule::include("*.txt"),
    ///     FilterRule::merge("/etc/rsync/global.rules"),
    ///     FilterRule::exclude("*.tmp"),
    /// ];
    /// let set = FilterSet::from_rules_with_merge_expansion(rules, 10).unwrap();
    /// ```
    pub fn from_rules_with_merge_expansion<I>(
        rules: I,
        max_depth: usize,
    ) -> Result<Self, FilterSetError>
    where
        I: IntoIterator<Item = FilterRule>,
    {
        let expanded = expand_merge_rules(rules.into_iter().collect(), max_depth, 0)?;
        Self::from_rules(expanded).map_err(FilterSetError::Filter)
    }
}

/// Error returned by [`FilterSet::from_rules_with_merge_expansion`].
///
/// Wraps either a merge-file I/O or parse error, or a glob compilation error
/// from one of the expanded rules.
#[derive(Debug)]
pub enum FilterSetError {
    /// A merge file could not be read, parsed, or exceeded the depth limit.
    Merge(MergeFileError),
    /// A filter rule's pattern could not be compiled into a glob matcher.
    Filter(FilterError),
}

impl std::fmt::Display for FilterSetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Merge(e) => write!(f, "merge file error: {e}"),
            Self::Filter(e) => write!(f, "filter error: {e}"),
        }
    }
}

impl std::error::Error for FilterSetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Merge(e) => Some(e),
            Self::Filter(e) => Some(e),
        }
    }
}

impl From<MergeFileError> for FilterSetError {
    fn from(e: MergeFileError) -> Self {
        Self::Merge(e)
    }
}

impl From<FilterError> for FilterSetError {
    fn from(e: FilterError) -> Self {
        Self::Filter(e)
    }
}

/// Recursively expands merge rules by reading and inlining their contents.
///
/// Each merge file is treated as its own clear-rules scope: a `Clear` (`!`)
/// rule inside the merge file clears only rules accumulated from that file
/// (and any nested merge files expanded from it), not rules supplied by the
/// parent scope. This mirrors upstream `exclude.c:pop_filter_list()`, which
/// only removes the local section of the rule list and leaves inherited
/// (parent-scope) rules in place.
///
/// upstream: exclude.c:671-687 pop_filter_list() - frees the local section of
/// the rule list, leaving inherited rules intact.
fn expand_merge_rules(
    rules: Vec<FilterRule>,
    max_depth: usize,
    current_depth: usize,
) -> Result<Vec<FilterRule>, MergeFileError> {
    if current_depth > max_depth {
        return Err(MergeFileError {
            path: "<expansion>".to_string(),
            line: None,
            message: format!("maximum merge depth ({max_depth}) exceeded"),
            stop: None,
        });
    }

    let mut expanded = Vec::with_capacity(rules.len());

    for rule in rules {
        match rule.action() {
            FilterAction::Merge => {
                let merge_path = crate::byte_path::pattern_path(rule.pattern());
                let nested =
                    read_rules_recursive(&merge_path, max_depth.saturating_sub(current_depth))?;
                let nested_expanded = expand_merge_rules(nested, max_depth, current_depth + 1)?;
                expanded.extend(scope_local_clear(nested_expanded));
            }
            FilterAction::DirMerge => {
                // Processed per-directory during traversal, not at compile time.
            }
            _ => {
                expanded.push(rule);
            }
        }
    }

    Ok(expanded)
}

/// Creates filter rules for the default CVS exclusion patterns.
///
/// These rules exclude common version control directories, build artifacts,
/// and editor backup files. The patterns match upstream rsync's `--cvs-exclude`
/// (`-C`) option.
///
/// # Arguments
///
/// * `perishable` - If `true`, marks rules as perishable (can be overridden).
///   This should be `true` for rsync protocol version 30+.
///
/// # Examples
///
/// ```
/// use filters::cvs_exclusion_rules;
///
/// let rules: Vec<_> = cvs_exclusion_rules(false).collect();
/// assert!(!rules.is_empty());
/// ```
pub fn cvs_exclusion_rules(perishable: bool) -> impl Iterator<Item = FilterRule> {
    cvs_default_patterns().map(move |pattern| {
        let mut rule = FilterRule::exclude(pattern.to_owned());
        if perishable {
            rule = rule.with_perishable(true);
        }
        rule
    })
}

/// Creates filter rules for the default AppleDouble exclusion pattern.
///
/// The single canonical pattern is `._*`, which matches any file whose name
/// begins with `._`. This is the pattern macOS uses to store FinderInfo,
/// resource forks, and extended attributes alongside files on filesystems
/// that cannot represent them natively. The patterns mirror the format
/// surfaced by [`crate::apple_double::default_patterns`].
///
/// # Arguments
///
/// * `perishable` - If `true`, marks the rules as perishable (overridable by
///   explicit include rules). This should be `true` for rsync protocol
///   version 30 or higher to mirror the behaviour of `--cvs-exclude`.
///
/// # Examples
///
/// ```
/// use filters::apple_double_exclusion_rules;
///
/// let rules: Vec<_> = apple_double_exclusion_rules(false).collect();
/// assert_eq!(rules.len(), 1);
/// ```
pub fn apple_double_exclusion_rules(perishable: bool) -> impl Iterator<Item = FilterRule> {
    apple_double_default_patterns().map(move |pattern| {
        let mut rule = FilterRule::exclude(pattern.to_owned());
        if perishable {
            rule = rule.with_perishable(true);
        }
        rule
    })
}

/// The directory an absolute-path rule's names are relative to, as
/// rule_matches() prepends it: `curr_dir + module_dirlen + 1`
/// (exclude.c:1022-1027).
///
/// `dir` is the side's current directory, absolute; `module_root` is a daemon
/// module's directory, whose prefix upstream strips. `None` when nothing is
/// left - the root itself, or the module root - where upstream prepends
/// nothing (`curr_dir_len > module_dirlen + 1` fails).
///
/// On Windows `dir` may carry the `\\?\` prefix, from `canonicalize` or from a
/// root opened in the literal form. A rule is matched against `C:/dir`, which
/// is what its author can write.
#[must_use]
pub fn abs_rule_root(dir: &Path, module_root: Option<&Path>) -> Option<Arc<Path>> {
    let relative = match module_root {
        Some(module) => dir.strip_prefix(module).ok()?,
        None => dir.strip_prefix("/").unwrap_or(dir),
    };
    (!relative.as_os_str().is_empty()).then(|| Arc::from(fast_io::plain_path(relative).as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three spellings a daemon operator can write for the same directory,
    /// and what upstream's `check_filter()` does with each, measured against
    /// real rsync 3.5.0 (`exclude = ...` on a module, pushing to
    /// `excluded/x2.tx`):
    ///
    /// | rule           | `excluded` | `excluded/x2.tx` |
    /// |----------------|------------|------------------|
    /// | `/excluded`    | excluded   | **allowed**      |
    /// | `/excluded/`   | excluded   | excluded         |
    /// | `/excluded/***`| excluded   | excluded         |
    ///
    /// The bare form is an exact `strcmp` (exclude.c:1067-1069); the other two are
    /// the same `pattern/***` wildcard after `XFLG_DIR2WILD3`
    /// (exclude.c:308-314). A predicate that answers the same for all three
    /// rows is wrong in one direction or the other, which is why neither
    /// `allows` nor `allows_during_traversal` can serve here.
    fn name_set(pattern: &str) -> FilterSet {
        FilterSet::from_rules(vec![FilterRule::exclude(pattern.to_owned())]).unwrap()
    }

    #[test]
    fn allows_name_bare_rule_does_not_reach_into_the_directory() {
        let set = name_set("/excluded");
        assert!(
            !set.allows_name(Path::new("excluded"), true),
            "the exact name must still be excluded"
        );
        assert!(
            set.allows_name(Path::new("excluded/x2.tx"), false),
            "a bare rule is an exact strcmp upstream - it must NOT cover descendants"
        );
    }

    #[test]
    fn allows_name_directory_forms_cover_the_subtree() {
        for pattern in ["/excluded/", "/excluded/***"] {
            let set = name_set(pattern);
            assert!(
                !set.allows_name(Path::new("excluded"), true),
                "{pattern}: the directory itself must be excluded"
            );
            assert!(
                !set.allows_name(Path::new("excluded/x2.tx"), false),
                "{pattern}: DIR2WILD3 makes this the subtree wildcard"
            );
        }
    }

    /// A client may spell a module path with a leading `/`. Matching it as
    /// typed would let `/excluded` past the rule that hides `excluded`.
    ///
    /// upstream: exclude.c:1008 - `name = fname + (*fname == '/')`
    #[test]
    fn allows_name_ignores_one_leading_slash() {
        for pattern in ["/excluded", "excluded", "/excluded/", "/excluded/***"] {
            let set = name_set(pattern);
            assert!(!set.allows_name(Path::new("/excluded"), true), "{pattern}");
            assert!(set.allows_name(Path::new("/other"), true), "{pattern}");
        }
        assert!(!name_set("/excluded/").allows_name(Path::new("/excluded/x"), false));
        assert!(name_set("/excluded").allows_name(Path::new("/excluded/x"), false));
    }

    /// The module root has no name, so no rule can hide it.
    ///
    /// upstream: exclude.c:1010-1011 - `if (!*name || ...) return 0`
    #[test]
    fn allows_name_never_hides_the_root() {
        for pattern in ["*", "**", "/***"] {
            let set = name_set(pattern);
            assert!(set.allows_name(Path::new("/"), true), "{pattern}");
            assert!(set.allows_name(Path::new(""), true), "{pattern}");
            assert!(!set.allows_name(Path::new("/x"), true), "{pattern}");
        }
    }

    #[test]
    fn allows_name_permits_a_name_no_rule_matches() {
        let set = name_set("/excluded/***");
        assert!(
            set.allows_name(Path::new("allowed.txt"), false),
            "upstream check_filter() returns 0 for an unmatched name"
        );
    }

    #[test]
    fn allows_name_honours_an_earlier_include() {
        let set = FilterSet::from_rules(vec![
            FilterRule::include("excluded/keep.txt".to_owned()),
            FilterRule::exclude("/excluded/***".to_owned()),
        ])
        .unwrap();
        assert!(
            set.allows_name(Path::new("excluded/keep.txt"), false),
            "first match wins - the include precedes the exclude"
        );
        assert!(!set.allows_name(Path::new("excluded/other.txt"), false));
    }

    #[test]
    fn filter_set_default_is_empty() {
        let set = FilterSet::default();
        assert!(set.is_empty());
    }

    #[test]
    fn filter_set_from_empty_rules() {
        let set = FilterSet::from_rules(vec![]).unwrap();
        assert!(set.is_empty());
    }

    #[test]
    fn filter_set_with_include_not_empty() {
        let set = FilterSet::from_rules(vec![FilterRule::include("*.txt".to_owned())]).unwrap();
        assert!(!set.is_empty());
    }

    #[test]
    fn filter_set_with_exclude_not_empty() {
        let set = FilterSet::from_rules(vec![FilterRule::exclude("*.bak".to_owned())]).unwrap();
        assert!(!set.is_empty());
    }

    #[test]
    fn filter_set_allows_by_default() {
        let set = FilterSet::default();
        assert!(set.allows(Path::new("file.txt"), false));
    }

    #[test]
    fn filter_set_allows_deletion_by_default() {
        let set = FilterSet::default();
        assert!(set.allows_deletion(Path::new("file.txt"), false));
    }

    #[test]
    fn filter_set_exclude_blocks() {
        let set = FilterSet::from_rules(vec![FilterRule::exclude("*.bak".to_owned())]).unwrap();
        assert!(!set.allows(Path::new("file.bak"), false));
    }

    #[test]
    fn filter_set_exclude_allows_non_matching() {
        let set = FilterSet::from_rules(vec![FilterRule::exclude("*.bak".to_owned())]).unwrap();
        assert!(set.allows(Path::new("file.txt"), false));
    }

    #[test]
    fn filter_set_include_allows() {
        // First-match-wins: include must precede exclude to create an exception.
        let rules = vec![
            FilterRule::include("*.txt".to_owned()),
            FilterRule::exclude("*".to_owned()),
        ];
        let set = FilterSet::from_rules(rules).unwrap();
        assert!(set.allows(Path::new("file.txt"), false));
    }

    #[test]
    fn filter_set_protect_blocks_deletion() {
        let set =
            FilterSet::from_rules(vec![FilterRule::protect("/important".to_owned())]).unwrap();
        assert!(!set.allows_deletion(Path::new("important"), false));
    }

    #[test]
    fn cvs_exclusion_rules_not_empty() {
        assert!(cvs_exclusion_rules(false).next().is_some());
    }

    #[test]
    fn cvs_exclusion_rules_perishable_flag() {
        let perishable_rules: Vec<_> = cvs_exclusion_rules(true).collect();
        let non_perishable_rules: Vec<_> = cvs_exclusion_rules(false).collect();

        for rule in &perishable_rules {
            assert!(rule.is_perishable());
        }
        for rule in &non_perishable_rules {
            assert!(!rule.is_perishable());
        }
    }

    #[test]
    fn from_rules_with_cvs_excludes_git() {
        let set = FilterSet::from_rules_with_cvs(vec![], false).unwrap();
        assert!(!set.allows(Path::new(".git"), true));
    }

    #[test]
    fn from_rules_with_cvs_excludes_svn() {
        let set = FilterSet::from_rules_with_cvs(vec![], false).unwrap();
        assert!(!set.allows(Path::new(".svn"), true));
    }

    #[test]
    fn from_rules_with_cvs_excludes_object_files() {
        let set = FilterSet::from_rules_with_cvs(vec![], false).unwrap();
        assert!(!set.allows(Path::new("main.o"), false));
        assert!(!set.allows(Path::new("lib.so"), false));
        assert!(!set.allows(Path::new("program.exe"), false));
    }

    #[test]
    fn from_rules_with_cvs_excludes_backup_files() {
        let set = FilterSet::from_rules_with_cvs(vec![], false).unwrap();
        assert!(!set.allows(Path::new("file.bak"), false));
        assert!(!set.allows(Path::new("file.BAK"), false));
        assert!(!set.allows(Path::new("file~"), false));
        assert!(!set.allows(Path::new("file.orig"), false));
    }

    #[test]
    fn from_rules_with_cvs_allows_normal_files() {
        let set = FilterSet::from_rules_with_cvs(vec![], false).unwrap();
        assert!(set.allows(Path::new("main.c"), false));
        assert!(set.allows(Path::new("README.md"), false));
        assert!(set.allows(Path::new("Cargo.toml"), false));
    }

    #[test]
    fn from_rules_with_cvs_explicit_rules_higher_priority() {
        // Explicit rules sit ahead of the CVS defaults, so first-match-wins
        // allows them to override the built-in exclusions.
        let rules = vec![FilterRule::include("*.o")];
        let set = FilterSet::from_rules_with_cvs(rules, false).unwrap();
        assert!(set.allows(Path::new("main.o"), false));
    }

    #[test]
    fn from_rules_with_cvs_explicit_exclude_still_works() {
        let rules = vec![FilterRule::exclude("*.txt")];
        let set = FilterSet::from_rules_with_cvs(rules, false).unwrap();
        assert!(!set.allows(Path::new("notes.txt"), false));
        assert!(!set.allows(Path::new("main.o"), false));
    }

    #[test]
    fn apple_double_exclusion_rules_not_empty() {
        assert!(apple_double_exclusion_rules(false).next().is_some());
    }

    #[test]
    fn apple_double_exclusion_rules_perishable_flag() {
        let perishable_rules: Vec<_> = apple_double_exclusion_rules(true).collect();
        let non_perishable_rules: Vec<_> = apple_double_exclusion_rules(false).collect();

        for rule in &perishable_rules {
            assert!(rule.is_perishable());
        }
        for rule in &non_perishable_rules {
            assert!(!rule.is_perishable());
        }
    }

    #[test]
    fn from_rules_with_apple_double_excludes_top_level_sidecar() {
        let set = FilterSet::from_rules_with_apple_double(vec![], false).unwrap();
        assert!(!set.allows(Path::new("._notes.txt"), false));
        assert!(!set.allows(Path::new("._DS_Store"), false));
    }

    #[test]
    fn from_rules_with_apple_double_excludes_nested_sidecar() {
        let set = FilterSet::from_rules_with_apple_double(vec![], false).unwrap();
        assert!(!set.allows(Path::new("subdir/._inner.txt"), false));
        assert!(!set.allows(Path::new("a/b/c/._deep"), false));
    }

    #[test]
    fn from_rules_with_apple_double_allows_normal_files() {
        let set = FilterSet::from_rules_with_apple_double(vec![], false).unwrap();
        assert!(set.allows(Path::new("notes.txt"), false));
        assert!(set.allows(Path::new("subdir/inner.txt"), false));
        assert!(set.allows(Path::new(".hidden"), false));
    }

    #[test]
    fn from_rules_with_apple_double_explicit_include_higher_priority() {
        // First-match-wins lets the explicit include override the AppleDouble
        // exclusion appended at the tail of the rule list.
        let rules = vec![FilterRule::include("._keep")];
        let set = FilterSet::from_rules_with_apple_double(rules, false).unwrap();
        assert!(set.allows(Path::new("._keep"), false));
        assert!(!set.allows(Path::new("._other"), false));
    }

    /// upstream: exclude.c:1033-1036 - `- new/lose/***` excludes the directory
    /// itself and everything inside. `- new/keep/**` excludes only contents.
    /// Regression test for exclude-lsh upstream testsuite failure.
    #[test]
    fn wild3_suffix_vs_double_star_in_filter_set() {
        let rules = vec![
            FilterRule::exclude("new/keep/**"),
            FilterRule::exclude("new/lose/***"),
        ];
        let set = FilterSet::from_rules(rules).unwrap();

        // `/**` excludes contents but NOT the directory itself.
        assert!(set.allows(Path::new("new/keep"), true));
        assert!(!set.allows(Path::new("new/keep/this"), false));
        assert!(!set.allows(Path::new("new/keep/this"), true));

        // `/***` excludes both the directory and its contents.
        assert!(!set.allows(Path::new("new/lose"), true));
        assert!(!set.allows(Path::new("new/lose/this"), false));
        // A file named "new/lose" is still allowed (directory-only match).
        assert!(set.allows(Path::new("new/lose"), false));
    }

    /// upstream: exclude.c:1013 - rule_matches() gates every rule on
    /// `!(name_flags & NAME_IS_XATTR) ^ !(ex->rflags & FILTRULE_XATTR)`. An
    /// `x`-modifier rule must match xattr NAMES (and only xattr names), so a
    /// `-x user.foo` rule excludes the `user.foo` xattr during an `-X`
    /// transfer. This regression-guards FLT-1, where `x`-modifier rules were
    /// silently dropped from the compiled set and the xattr filter was a no-op.
    #[test]
    fn xattr_modifier_rule_excludes_matching_xattr_name() {
        let set =
            FilterSet::from_rules([FilterRule::exclude("user.foo").with_xattr_only(true)]).unwrap();

        assert!(set.has_xattr_rules());
        // The named xattr is excluded...
        assert!(!set.xattr_name_allowed("user.foo", XattrSide::Receiver));
        // ...while an unrelated xattr name is still allowed (default include).
        assert!(set.xattr_name_allowed("user.bar", XattrSide::Receiver));
        // ...and the rule must NOT leak into path matching: a *file* called
        // "user.foo" is unaffected by the xattr-only rule.
        assert!(set.allows(Path::new("user.foo"), false));
    }

    /// upstream: exclude.c:1013 - the include (`+x`) variant makes an otherwise
    /// excluded xattr name pass, first-match-wins.
    #[test]
    fn xattr_modifier_include_wins_over_later_exclude() {
        let set = FilterSet::from_rules([
            FilterRule::include("user.keep").with_xattr_only(true),
            FilterRule::exclude("user.*").with_xattr_only(true),
        ])
        .unwrap();

        assert!(set.xattr_name_allowed("user.keep", XattrSide::Receiver));
        assert!(!set.xattr_name_allowed("user.drop", XattrSide::Receiver));
    }

    /// upstream: exclude.c:1013 - a rule WITHOUT the `x` modifier never
    /// participates in xattr-name matching. It governs paths only.
    #[test]
    fn plain_rule_does_not_affect_xattr_names() {
        let set = FilterSet::from_rules([FilterRule::exclude("user.foo")]).unwrap();

        assert!(!set.has_xattr_rules());
        // The plain rule excludes the *file* path "user.foo"...
        assert!(!set.allows(Path::new("user.foo"), false));
        // ...but leaves the xattr NAME "user.foo" allowed - no `x` modifier.
        assert!(set.xattr_name_allowed("user.foo", XattrSide::Receiver));
    }

    /// An empty set (or one with only path rules) allows every xattr name and
    /// reports no xattr rules, so callers keep upstream's `saw_xattr_filter`
    /// fast path.
    #[test]
    fn xattr_name_allowed_defaults_to_true() {
        let set = FilterSet::default();
        assert!(!set.has_xattr_rules());
        assert!(set.xattr_name_allowed("user.anything", XattrSide::Receiver));
    }

    /// Whether an absolute-path (`/` modifier) `pattern` excludes `name` when
    /// the side's directory is `root` below the module root.
    fn abs_rule_excludes(pattern: &str, root: Option<&str>, name: &str, is_dir: bool) -> bool {
        let root = root.map(|dir| Arc::<Path>::from(Path::new(dir)));
        let set = FilterSet::from_rules([FilterRule::exclude(pattern).with_abs_path(true)])
            .unwrap()
            .with_abs_root(root.as_ref());
        !set.allows(Path::new(name), is_dir)
    }

    /// An absolute-path rule names the directory as its author writes it. The
    /// root reaches the matcher from `canonicalize` or from a literal root, both
    /// of which add the `\\?\` prefix on Windows; a rule that saw it would
    /// match nothing, and the file it excludes would be copied.
    #[cfg(windows)]
    #[test]
    fn an_abs_path_rule_does_not_see_the_literal_prefix() {
        for (dir, pattern) in [
            (r"C:\src", "/C:/src/f"),
            (r"\\?\C:\src", "/C:/src/f"),
            (r"\\?\C:\src\d.", "/C:/src/d./f"),
        ] {
            let root = abs_rule_root(Path::new(dir), None).expect("a directory below the root");
            let root = root.to_str().expect("UTF-8");
            assert!(!root.contains('?'), "{dir} gave {root}");
            assert!(
                abs_rule_excludes(pattern, Some(root), "f", false),
                "{pattern} below {dir}"
            );
            assert!(!abs_rule_excludes("/C:/other/f", Some(root), "f", false));
        }
    }

    /// A client may write `\` in an operand of a Windows daemon. The rules must
    /// judge it as the same name with `/`.
    #[cfg(windows)]
    #[test]
    fn a_backslash_separates_a_name_for_a_rule() {
        for pattern in ["/hid/secret", "/hid/***", "hid/s*"] {
            let set = FilterSet::from_rules([FilterRule::exclude(pattern)]).unwrap();
            for name in ["hid/secret", r"hid\secret"] {
                assert!(!set.allows_name(Path::new(name), false), "{pattern} {name}");
                assert!(!set.allows(Path::new(name), false), "{pattern} {name}");
            }
        }
    }

    /// A daemon module rule with an interior slash carries FILTRULE_ABS_PATH
    /// but no anchor (exclude.c:297-306). rule_matches() tests it against the
    /// module-relative path, `curr_dir + module_dirlen + 1` joined to the name
    /// (exclude.c:1022-1027), and an unanchored pattern with `slash_cnt`
    /// slashes matches the last `slash_cnt + 1` elements of that path
    /// (exclude.c:1041-1050). So `hid/f` names `hid/f` at every depth, whatever
    /// directory of the module the transfer starts in.
    #[test]
    fn an_unanchored_abs_path_rule_matches_the_module_relative_tail() {
        for name in ["hid/f", "x/hid/f", "x/y/hid/f"] {
            assert!(
                abs_rule_excludes("hid/f", None, name, false),
                "hid/f vs {name}"
            );
            assert!(
                abs_rule_excludes("hid/**", None, name, false),
                "hid/** vs {name}"
            );
        }
        for name in ["xhid/f", "hid/f2", "x/hid/f2"] {
            assert!(
                !abs_rule_excludes("hid/f", None, name, false),
                "hid/f vs {name}"
            );
        }
        for name in ["hid/f", "y/hid/f"] {
            assert!(
                abs_rule_excludes("hid/f", Some("x"), name, false),
                "x: hid/f vs {name}"
            );
        }
        assert!(abs_rule_excludes("y/hid/***", None, "x/y/hid", true));
        assert!(abs_rule_excludes("y/hid/***", None, "x/y/hid/f", false));
        assert!(!abs_rule_excludes("y/hid/***", None, "x/hid/f", false));
        assert!(abs_rule_excludes("y/hid/f", Some("x"), "y/hid/f", false));
    }

    /// The controls next to the unanchored rows: a leading `/` anchors at the
    /// module root (exclude.c:1041-1044), so `/hid/f` names only the module's
    /// own `hid/f` and nothing below `x`; `x/hid/f` matches the last three
    /// elements, so `a/x/hid/f` too but not `x/y/hid/f`.
    #[test]
    fn an_anchored_abs_path_rule_matches_from_the_module_root() {
        assert!(abs_rule_excludes("/hid/f", None, "hid/f", false));
        assert!(!abs_rule_excludes("/hid/f", None, "x/hid/f", false));
        assert!(!abs_rule_excludes("/hid/f", Some("x"), "hid/f", false));
        assert!(abs_rule_excludes("/x/hid/f", Some("x"), "hid/f", false));
        assert!(abs_rule_excludes("x/hid/f", None, "x/hid/f", false));
        assert!(abs_rule_excludes("x/hid/f", None, "a/x/hid/f", false));
        assert!(!abs_rule_excludes("x/hid/f", None, "x/y/hid/f", false));
    }
}
