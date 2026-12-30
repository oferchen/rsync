use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use logging::debug_log;

use super::pattern::{CompiledPattern, path_match_bytes};
use crate::FilterAction;
use crate::rule_source::OwnedRuleSource;

/// A compiled filter rule with pre-built glob matchers for efficient matching.
///
/// This struct holds the compiled representation of a [`crate::FilterRule`], with
/// glob patterns pre-compiled into matchers for fast path evaluation.
///
/// # Negation
///
/// When `negate` is true, the match result is inverted. This mirrors upstream
/// rsync's `!` modifier behavior from `exclude.c:1005`:
/// ```c
/// int ret_match = ex->rflags & FILTRULE_NEGATE ? 0 : 1;
/// ```
#[derive(Clone, Debug)]
pub(crate) struct CompiledRule {
    pub(crate) action: FilterAction,
    /// The source pattern, retained for `--debug=FILTER` reporting
    /// (upstream: exclude.c:report_filter_result() logs `ent->pattern`).
    pub(crate) pattern: Vec<u8>,
    pub(super) directory_only: bool,
    pub(super) direct_matchers: Vec<CompiledPattern>,
    pub(super) descendant_matchers: Vec<CompiledPattern>,
    /// Descendant matchers (`{core}/**`) that must fire ONLY on the deletion
    /// (receiver) path. Populated for directory-only unanchored wildcard
    /// excludes such as `foo/*/`. Upstream's sender walk prunes the excluded
    /// directory and never emits a `foo/*/**` transfer rule (exclude.c:1037-1038
    /// FILTRULE_DIRECTORY returns "no match" for a non-dir candidate), so these
    /// must stay invisible to the Transfer path to preserve the `foo/*/`
    /// per-directory wildcard semantics. The receiver's
    /// per-candidate deletion scan has no traversal-pruning side effect, so it
    /// needs these descendants live to protect children of an excluded
    /// directory from over-deletion.
    pub(super) deletion_descendant_matchers: Vec<CompiledPattern>,
    pub(crate) applies_to_sender: bool,
    pub(crate) applies_to_receiver: bool,
    pub(crate) perishable: bool,
    pub(crate) negate: bool,
    /// The source pattern ended in `/***` (upstream `FILTRULE_WILD3_SUFFIX`,
    /// exclude.c:340-345). Such a rule's descendant matchers are the
    /// slash-crossing half of upstream's single wildmatch, not a pruning
    /// emulation, so they are consulted unconditionally when the rule is
    /// negated - see [`Self::pattern_matches_impl`].
    pub(super) wild3_suffix: bool,
    /// The source pattern was written with a trailing `/` (upstream
    /// `FILTRULE_DIRECTORY`, exclude.c:287-290). Unlike `directory_only`, a
    /// bare `/***` suffix does not set it. See
    /// [`Self::negated_directory_rule_hits_non_dir`].
    pub(super) trailing_slash: bool,
    /// Source-definition order across the whole rule stream, assigned by
    /// [`FilterSet::from_rules`](crate::FilterSet::from_rules). Upstream keeps
    /// every rule in one list and `check_filter()` walks it first-match-wins
    /// (exclude.c:1192-1211); oc partitions include/exclude and protect/risk into
    /// separate chains, so this index lets the deletion decision merge the two
    /// first-matches back into a single source-ordered pass. Zero for rules
    /// built outside `from_rules` (per-dir implied includes), which never mix
    /// the two chains against one path.
    pub(crate) order: usize,
    /// Provenance of [`Self::pattern`], carried from the parse so the match
    /// trace can decide whether the text may be shown.
    ///
    /// upstream keeps the provenance bit on its own rule (`ent->rflags &
    /// FILTRULE_FROM_FILE`, set at `exclude.c:1264-1265`) precisely because
    /// `report_filter_result` (`exclude.c:1099`) runs at MATCH time, when the
    /// merge file that supplied the rule is long closed.
    pub(crate) source: OwnedRuleSource,
    /// `/` modifier on a non-merge rule (FILTRULE_ABS_PATH): the rule matches
    /// the absolute path, [`Self::abs_root`] joined to the name.
    pub(crate) abs_path: bool,
    /// The transferring side's directory, as rule_matches() prepends it:
    /// `curr_dir + module_dirlen + 1`, so no leading `/` (exclude.c:1022-1027).
    /// `None` until the side sets it, and for the root directory itself.
    pub(crate) abs_root: Option<Arc<Path>>,
}

impl CompiledRule {
    /// Records the directory an absolute-path rule's names are relative to.
    pub(crate) fn set_abs_root(&mut self, root: Option<&Arc<Path>>) {
        if self.abs_path {
            self.abs_root = root.cloned();
        }
    }

    /// The string rule_matches() tests: the name, or for an absolute-path rule
    /// the directory joined to it.
    ///
    /// upstream: exclude.c:1022-1027 prepends `curr_dir + module_dirlen + 1`
    /// and `/` when the rule has FILTRULE_ABS_PATH and the name is relative. A
    /// slashless pattern still reaches only the last component, as upstream's
    /// name-only branch (exclude.c:1016-1021) does.
    ///
    /// `root` stands in for [`Self::abs_root`] when the caller holds the
    /// directory itself, as the local copy does for each side.
    fn subject<'a>(&self, path: &'a Path, root: Option<&Path>) -> Cow<'a, Path> {
        if !self.abs_path {
            return Cow::Borrowed(path);
        }
        match root.or(self.abs_root.as_deref()) {
            Some(root) if !path.has_root() => Cow::Owned(root.join(path)),
            _ => Cow::Borrowed(path),
        }
    }

    /// Tests whether a path matches this rule's pattern.
    ///
    /// When `negate` is true, the match result is inverted: returns true when
    /// the pattern does NOT match. This mirrors upstream rsync's `!` modifier
    /// behavior from `exclude.c:1005`.
    ///
    /// When `check_descendants` is false, only direct matchers are evaluated -
    /// descendant matchers are skipped. This matches upstream rsync's
    /// `rule_matches()` in exclude.c which has NO descendant matching at all;
    /// descendant exclusion is a side-effect of the sender walk not descending
    /// into excluded directories. The receiver deletion path needs descendants
    /// because it evaluates paths individually without traversal context.
    pub(crate) fn matches(&self, path: &Path, is_dir: bool, check_descendants: bool) -> bool {
        self.matches_in(path, is_dir, check_descendants, None)
    }

    /// [`Self::matches`] with an absolute-path rule's directory given by the
    /// caller (see [`Self::subject`]).
    pub(crate) fn matches_in(
        &self,
        path: &Path,
        is_dir: bool,
        check_descendants: bool,
        root: Option<&Path>,
    ) -> bool {
        self.matches_bytes(&path_match_bytes(path), is_dir, check_descendants, root)
    }

    /// The match core: `name` is the candidate as upstream's `rule_matches()`
    /// sees it, a `/`-separated byte string. A received file-list name is
    /// passed as its own bytes, so no platform rendering folds a `\` in it:
    /// upstream runs `check_filter()` on the received `thisname` itself
    /// (flist.c:1387-1393), on every platform.
    pub(crate) fn matches_bytes(
        &self,
        name: &[u8],
        is_dir: bool,
        check_descendants: bool,
        root: Option<&Path>,
    ) -> bool {
        self.negated_directory_rule_hits_non_dir(is_dir)
            || self.matches_ignoring_directory_flag(
                &self.subject_bytes(name, root),
                is_dir,
                check_descendants,
            )
    }

    /// [`Self::subject`] for a byte candidate: an absolute-path rule matches the
    /// directory joined to a relative name (exclude.c:1022-1027). Allocates only
    /// for such a rule.
    fn subject_bytes<'a>(&self, name: &'a [u8], root: Option<&Path>) -> Cow<'a, [u8]> {
        if !self.abs_path || name.first() == Some(&b'/') {
            return Cow::Borrowed(name);
        }
        match root.or(self.abs_root.as_deref()) {
            Some(root) => {
                let mut joined = path_match_bytes(root).into_owned();
                if joined.last() != Some(&b'/') {
                    joined.push(b'/');
                }
                joined.extend_from_slice(name);
                Cow::Owned(joined)
            }
            None => Cow::Borrowed(name),
        }
    }

    /// Returns `true` when this is a `!`-negated rule written with a trailing
    /// `/` and the candidate is not a directory.
    ///
    /// upstream: exclude.c:1037-1038 rule_matches() - a `FILTRULE_DIRECTORY`
    /// rule returns `!ret_match` for a non-directory before any wildmatch, and
    /// `ret_match` is 0 under `!` (exclude.c:1005). So a negated directory rule
    /// matches EVERY non-directory, whatever its pattern - including one whose
    /// `/***` stem would otherwise wildmatch the file.
    const fn negated_directory_rule_hits_non_dir(&self, is_dir: bool) -> bool {
        self.negate && self.trailing_slash && !is_dir
    }

    /// [`Self::matches`] without the `FILTRULE_DIRECTORY` non-directory
    /// short-circuit.
    fn matches_ignoring_directory_flag(
        &self,
        body: &[u8],
        is_dir: bool,
        check_descendants: bool,
    ) -> bool {
        let pattern_matched = self.pattern_matches_impl(body, is_dir, check_descendants);

        // upstream: exclude.c:1005 - ret_match = ex->rflags & FILTRULE_NEGATE ? 0 : 1
        if self.negate {
            debug_log!(
                Filter,
                2,
                "negated rule: pattern_matched={}, returning {}",
                pattern_matched,
                !pattern_matched
            );
            !pattern_matched
        } else {
            pattern_matched
        }
    }

    /// Like [`Self::matches`] but for a bare NAME that no traversal will
    /// revisit, gating descendants on this rule's own directory form.
    ///
    /// The synthetic `pattern/**` matchers stand in for upstream's
    /// `XFLG_DIR2WILD3` rewrite, which appends `/***` to a *directory-form*
    /// rule only (exclude.c:308-314). A rule written without the trailing
    /// slash keeps upstream's exact `strcmp` semantics (exclude.c:1067-1069), so its
    /// descendants must stay dormant here. `directory_only` is exactly the
    /// record of which form the rule was written in.
    ///
    /// The same rewrite clears `FILTRULE_DIRECTORY` on every non-include rule
    /// (exclude.c:308-310 `BITS_SETnUNSET`), so only an include keeps the
    /// negated-directory short-circuit of [`Self::matches`].
    ///
    /// One leading `/` is no part of the name (exclude.c:1008), but it does keep
    /// the directory off an absolute-path rule's subject.
    pub(crate) fn matches_name(&self, path: &Path, is_dir: bool) -> bool {
        let keeps_directory_flag = matches!(self.action, FilterAction::Include);
        let subject = self.subject(path, None);
        let bytes = path_match_bytes(&subject);
        (keeps_directory_flag && self.negated_directory_rule_hits_non_dir(is_dir))
            || self.matches_ignoring_directory_flag(
                bytes.strip_prefix(b"/").unwrap_or(&bytes),
                is_dir,
                self.directory_only,
            )
    }

    /// Like [`Self::matches`] but for the receiver's deletion scan.
    ///
    /// Adds the `deletion_descendant_matchers` set on top of the regular
    /// matchers. Those descendants encode the
    /// upstream invariant that an excluded directory protects its descendants
    /// from deletion (the generator never descends into it). They are
    /// consulted independently of `check_descendants` because the deletion
    /// scan evaluates each candidate in isolation - it has no traversal-pruning
    /// side effect to suppress, and the local-copy delete pass calls with
    /// `check_descendants = false`. Keeping them out of [`Self::matches`]
    /// preserves the `foo/*/` per-directory wildcard transfer semantics.
    ///
    /// upstream: exclude.c:rule_matches() / name_is_excluded() subtree pruning
    pub(crate) fn matches_for_deletion(
        &self,
        path: &Path,
        is_dir: bool,
        check_descendants: bool,
    ) -> bool {
        self.matches_for_deletion_in(path, is_dir, check_descendants, None)
    }

    /// [`Self::matches_for_deletion`] with an absolute-path rule's directory
    /// given by the caller (see [`Self::subject`]).
    pub(crate) fn matches_for_deletion_in(
        &self,
        path: &Path,
        is_dir: bool,
        check_descendants: bool,
        root: Option<&Path>,
    ) -> bool {
        if self.negated_directory_rule_hits_non_dir(is_dir) {
            return true;
        }
        let path = self.subject(path, root);
        let pattern_matched =
            self.pattern_matches_impl(&path_match_bytes(&path), is_dir, check_descendants)
                || self.deletion_descendant_matches(&path);

        if self.negate {
            !pattern_matched
        } else {
            pattern_matched
        }
    }

    /// Returns `true` when a deletion-only descendant matcher fires for `path`.
    fn deletion_descendant_matches(&self, path: &Path) -> bool {
        self.deletion_descendant_matchers
            .iter()
            .any(|matcher| matcher.is_match(path))
    }

    /// Internal pattern matching without negate logic.
    fn pattern_matches_impl(&self, body: &[u8], is_dir: bool, check_descendants: bool) -> bool {
        // upstream: exclude.c:1005/1062 - a `!`-negated rule inverts ONE
        // wildmatch of the whole pattern. For a `/***` (WILD3) rule that
        // wildmatch spans the directory stem AND every descendant, so the
        // descendant reach must be part of the value that negate inverts. The
        // descendant set is otherwise a subtree-pruning emulation consulted only
        // on single-path/deletion queries; a negated WILD3 rule has no subtree
        // to prune (its action fires on NON-match), so consult it unconditionally
        // to mirror upstream's full match.
        //
        // upstream: exclude.c:1037-1038 - a rule written with a trailing slash
        // (`FILTRULE_DIRECTORY`) returns no match for a non-directory before
        // any wildmatch, so the `/***` reach of `dir/***/` never covers a
        // file. Only the caller's own pruning emulation may still consult the
        // descendant set for one.
        let wild3_reach = self.wild3_suffix && (is_dir || !self.trailing_slash);
        let check_descendants = check_descendants || wild3_reach;
        for matcher in &self.direct_matchers {
            if matcher.is_match_bytes(body) && (!self.directory_only || is_dir) {
                debug_log!(
                    Filter,
                    2,
                    "direct pattern matched: {:?}",
                    String::from_utf8_lossy(body)
                );
                return true;
            }
        }

        // upstream: exclude.c:rule_matches() has no descendant matching.
        // Sender-side (Transfer context) skips descendants because the walk
        // implicitly handles them by not descending into excluded directories.
        // Receiver-side (Deletion context) needs descendants because it
        // evaluates paths individually without traversal.
        if check_descendants && !self.descendant_matchers.is_empty() {
            for matcher in &self.descendant_matchers {
                if matcher.is_match_bytes(body) {
                    debug_log!(
                        Filter,
                        2,
                        "descendant pattern matched: {:?}",
                        String::from_utf8_lossy(body)
                    );
                    return true;
                }
            }
        }

        debug_log!(
            Filter,
            3,
            "no pattern match for: {:?}",
            String::from_utf8_lossy(body)
        );
        false
    }

    /// Returns `true` if this rule was compiled from a directory-only pattern
    /// (one with a trailing `/`).
    pub(crate) const fn is_directory_only(&self) -> bool {
        self.directory_only
    }

    /// Returns `true` if the source pattern was written with a trailing `/`
    /// (upstream `FILTRULE_DIRECTORY`, exclude.c:287-290). Unlike
    /// [`Self::is_directory_only`], a stripped `/***` suffix
    /// (`FILTRULE_WILD3_SUFFIX`, exclude.c:340-345) does not set it.
    pub(crate) const fn has_trailing_slash(&self) -> bool {
        self.trailing_slash
    }

    /// Clears applicability flags for this rule based on context.
    ///
    /// When a `!` (clear) rule is processed, it removes matching rules from
    /// either the sender side, receiver side, or both. This method handles
    /// the flag clearing and returns whether the rule should be retained.
    ///
    /// # Arguments
    ///
    /// * `sender` - If true, clear the sender applicability flag
    /// * `receiver` - If true, clear the receiver applicability flag
    ///
    /// # Returns
    ///
    /// `true` if the rule still applies to at least one side (should be kept),
    /// `false` if the rule no longer applies to any side (should be removed).
    pub(crate) const fn clear_sides(&mut self, sender: bool, receiver: bool) -> bool {
        if sender {
            self.applies_to_sender = false;
        }
        if receiver {
            self.applies_to_receiver = false;
        }
        self.applies_to_sender || self.applies_to_receiver
    }
}

#[cfg(test)]
mod tests {
    use crate::rule_source::OwnedRuleSource;
    use std::path::Path;

    use crate::compiled::CompiledRule;
    use crate::{FilterAction, FilterRule};

    #[test]
    fn compiled_rule_matches_simple() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"*.bak".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("file.bak"), false, true));
        assert!(compiled.matches(Path::new("dir/file.bak"), false, true));
        assert!(!compiled.matches(Path::new("file.txt"), false, true));
    }

    #[test]
    fn compiled_rule_matches_anchored() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"/build".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("build"), false, true));
        assert!(!compiled.matches(Path::new("src/build"), false, true));
    }

    #[test]
    fn compiled_rule_matches_directory_only() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"node_modules/".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("node_modules"), true, true));
        assert!(!compiled.matches(Path::new("node_modules"), false, true));
    }

    #[test]
    fn compiled_rule_matches_descendant() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"build/".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("build"), true, true));
        assert!(compiled.matches(Path::new("build/output.o"), false, true));
        assert!(compiled.matches(Path::new("build/subdir/file.txt"), false, true));
    }

    #[test]
    fn compiled_rule_protect_action() {
        let rule = FilterRule {
            action: FilterAction::Protect,
            pattern: b"important.dat".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert_eq!(compiled.action, FilterAction::Protect);
        assert!(compiled.matches(Path::new("important.dat"), false, true));
    }

    #[test]
    fn compiled_rule_risk_action() {
        let rule = FilterRule {
            action: FilterAction::Risk,
            pattern: b"temp.dat".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert_eq!(compiled.action, FilterAction::Risk);
    }

    #[test]
    fn compiled_rule_include_matches() {
        let rule = FilterRule {
            action: FilterAction::Include,
            pattern: b"*.txt".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert_eq!(compiled.action, FilterAction::Include);
        assert!(compiled.matches(Path::new("readme.txt"), false, true));
    }

    #[test]
    fn compiled_rule_complex_glob() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"**/*.o".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("build/main.o"), false, true));
        assert!(compiled.matches(Path::new("src/lib/util.o"), false, true));
    }

    /// Verifies `--exclude='/*'` matches root-level items but NOT nested paths.
    ///
    /// upstream: exclude.c:rule_matches - an anchored wildcard `/*` matches
    /// single-component root-level names only. `down/file.txt` must NOT match
    /// because the pattern is anchored and `*` does not cross `/` boundaries.
    #[test]
    fn anchored_wildcard_exclude_does_not_match_nested_paths() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"/*".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        // Root-level items match the anchored `*` pattern.
        assert!(compiled.matches(Path::new("file.txt"), false, true));
        assert!(compiled.matches(Path::new("down"), true, true));

        // Nested paths must NOT match: descendant matchers (`*/**`) must not
        // match any nested path.
        assert!(!compiled.matches(Path::new("down/file.txt"), false, true));
        assert!(!compiled.matches(Path::new("down/sub/deep.txt"), false, true));
    }

    /// Verifies `--exclude=/build` matches the directory and its descendants.
    ///
    /// Anchored literal excludes generate descendant matchers (`build/**`) so
    /// that paths like `build/output.o` are excluded when checked individually
    /// (e.g., by the receiver which does not perform traversal-skip).
    #[test]
    fn anchored_literal_exclude_matches_descendants() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"/build".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        assert!(compiled.matches(Path::new("build"), false, true));
        assert!(compiled.matches(Path::new("build/output.o"), false, true));
        assert!(!compiled.matches(Path::new("src/build"), false, true));
    }

    #[test]
    fn compiled_rule_negate_inverts_match() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"*.txt".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);
        assert!(compiled.matches(Path::new("file.txt"), false, true));
        assert!(!compiled.matches(Path::new("file.log"), false, true));

        let rule_negated = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"*.txt".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: true,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled_negated = CompiledRule::new(rule_negated);
        assert!(!compiled_negated.matches(Path::new("file.txt"), false, true));
        assert!(compiled_negated.matches(Path::new("file.log"), false, true));
    }

    #[test]
    fn compiled_rule_negate_with_directory_only() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"cache/".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: true,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        assert!(!compiled.matches(Path::new("cache"), true, true));
        assert!(compiled.matches(Path::new("build"), true, true));
        // directory_only means a file named "cache" never matches the pattern,
        // so the negated rule returns true for it.
        assert!(compiled.matches(Path::new("cache"), false, true));
    }

    #[test]
    fn compiled_rule_negate_with_anchored() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"/important".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: true,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        assert!(!compiled.matches(Path::new("important"), false, true));
        assert!(compiled.matches(Path::new("other"), false, true));
        // Anchored pattern does not match a nested path, so negation gives true.
        assert!(compiled.matches(Path::new("dir/important"), false, true));
    }

    /// Verifies `--include '*/'` matches directories but NOT files inside them.
    ///
    /// upstream: `--include '*/' --exclude '*'` should only include directory
    /// entries, not their file contents. Files must match their own rules.
    #[test]
    fn include_dir_wildcard_does_not_match_file_descendants() {
        let rule = FilterRule {
            action: FilterAction::Include,
            pattern: b"*/".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        assert!(compiled.matches(Path::new("subdir"), true, true));
        assert!(compiled.matches(Path::new("deep/nested"), true, true));

        // Files inside matched directories still need their own rules to match;
        // an include of `*/` alone does not pull file descendants in.
        assert!(!compiled.matches(Path::new("file.txt"), false, true));
        assert!(!compiled.matches(Path::new("subdir/debug.log"), false, true));
        assert!(!compiled.matches(Path::new("subdir/report.csv"), false, true));
    }

    /// Verifies that an `exclude = ?` daemon-config rule does not block
    /// deletion of multi-character filenames. The upstream daemon-delete-stats
    /// test ships with a global `exclude = ? foobar.baz` directive; the single-
    /// character glob `?` must only match a single-character filename, never
    /// `delete.txt` or any longer name.
    ///
    /// Regression test for the upstream-testsuite `daemon-delete-stats` failure.
    #[test]
    fn single_char_wildcard_does_not_match_multichar_names() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"?".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        // The bare ? glob matches single-character names only.
        assert!(compiled.matches(Path::new("a"), false, true));
        // Multi-character names must not match either at the root or at depth.
        assert!(!compiled.matches(Path::new("delete.txt"), false, true));
        assert!(!compiled.matches(Path::new("keep.txt"), false, true));
        assert!(!compiled.matches(Path::new("subdir/delete.txt"), false, true));
    }

    /// upstream: exclude.c:1033-1036 - `FILTRULE_WILD3_SUFFIX` causes `dir/***`
    /// to match both the directory itself (when `is_dir=true`) and everything
    /// inside it. `dir/**` (double star) only matches contents, not the
    /// directory entry itself.
    #[test]
    fn wild3_suffix_matches_dir_and_contents() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"new/lose/***".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        // The directory itself is excluded (directory-only match on stem).
        assert!(compiled.matches(Path::new("new/lose"), true, true));
        // Contents are excluded via descendant matchers.
        assert!(compiled.matches(Path::new("new/lose/this"), false, true));
        assert!(compiled.matches(Path::new("new/lose/this"), true, true));
        // A file named "new/lose" is NOT excluded (directory-only).
        assert!(!compiled.matches(Path::new("new/lose"), false, true));
        // Sibling entries are not affected.
        assert!(!compiled.matches(Path::new("new/keep"), true, true));
    }

    /// Anchored literal exclude `/bar` generates descendant pattern `bar/**`.
    /// With `check_descendants = false` (Transfer/sender context), children
    /// like `bar/.filt` must NOT match - matching upstream rsync's
    /// `rule_matches()` in exclude.c which has no descendant matching.
    /// With `check_descendants = true` (Deletion/receiver context), children
    /// do match via the descendant pattern.
    #[test]
    fn check_descendants_false_skips_descendant_matchers() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"/bar".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        // The directory itself matches via direct matcher in both contexts.
        assert!(compiled.matches(Path::new("bar"), true, true));
        assert!(compiled.matches(Path::new("bar"), true, false));

        // Descendant `bar/.filt` matches only when check_descendants = true
        // (Deletion/receiver context).
        assert!(compiled.matches(Path::new("bar/.filt"), false, true));

        // With check_descendants = false (Transfer/sender context), the
        // descendant pattern `bar/**` is skipped - upstream parity.
        assert!(!compiled.matches(Path::new("bar/.filt"), false, false));
        assert!(!compiled.matches(Path::new("bar/subdir/file"), false, false));
    }

    /// `dir/**` (double star without trailing `*`) should exclude contents
    /// but NOT the directory itself - contrast with `dir/***`.
    #[test]
    fn double_star_suffix_does_not_match_dir_itself() {
        let rule = FilterRule {
            action: FilterAction::Exclude,
            pattern: b"new/keep/**".to_vec(),
            applies_to_sender: true,
            applies_to_receiver: true,
            sides_named: false,
            perishable: false,
            xattr_only: false,
            negate: false,
            exclude_only: false,
            no_inherit: false,
            cvs_mode: false,
            abs_path: false,
            word_split: false,
            no_prefixes: false,
            no_prefixes_include: false,
            source: OwnedRuleSource::Argument,
        };
        let compiled = CompiledRule::new(rule);

        // The directory entry itself is NOT excluded.
        assert!(!compiled.matches(Path::new("new/keep"), true, true));
        // Contents are excluded.
        assert!(compiled.matches(Path::new("new/keep/this"), false, true));
        assert!(compiled.matches(Path::new("new/keep/this"), true, true));
    }
}
