//! Per-directory merge file configuration and modifier application.
//!
//! A [`DirMergeConfig`] captures the filename to search for in each directory
//! and the behavioral modifiers (inherit, exclude-self, sender/receiver-only,
//! anchor-root, perishable) that control how parsed rules are processed.
//!
//! # Upstream Reference
//!
//! Mirrors upstream rsync's dir-merge filter entry (`:` prefix or `dir-merge`
//! keyword) defined in `exclude.c`.

use crate::{FilterRule, RuleSource};

/// Configuration for a per-directory merge file.
///
/// Specifies the filename to search for in each directory and behavioral
/// modifiers that control how rules from the file are processed. This
/// corresponds to upstream rsync's dir-merge filter entry (`:` prefix or
/// `dir-merge` keyword).
///
/// # Examples
///
/// ```
/// use filters::DirMergeConfig;
///
/// // Default: read `.rsync-filter`, inherit rules to subdirectories
/// let config = DirMergeConfig::new(".rsync-filter");
///
/// // No-inherit: rules apply only in the directory where the file is found
/// let config = DirMergeConfig::new(".rsync-filter").with_inherit(false);
/// ```
///
/// The `e` modifier is not a config property: upstream adds the exclude of the
/// merge file's basename to the list that registers the rule, once, ahead of
/// it (exclude.c:1558-1572), so the caller that registers the config adds it.
#[derive(Clone, Debug)]
pub struct DirMergeConfig {
    filename: String,
    /// upstream: exclude.c - FILTRULE_NO_INHERIT flag
    inherit: bool,
    sender_only: bool,
    receiver_only: bool,
    anchor_root: bool,
    perishable: bool,
    /// upstream: exclude.c - `C` modifier on dir-merge rules (FILTRULE_CVS_IGNORE).
    /// Treats the merge file as a CVS-style ignore list: each whitespace
    /// separated token is an exclude rule with no filter prefixes.
    cvs_mode: bool,
    /// upstream: exclude.c:1381-1391 - FILTRULE_NO_PREFIXES (`-`/`+` modifier
    /// on a dir-merge rule). When set, each line in the per-dir merge file is
    /// consumed as a literal pattern: the short-prefix dispatch (`+`, `-`,
    /// `:`, `.`, modifiers) is skipped entirely.
    no_prefixes: bool,
    /// Pairs with [`Self::no_prefixes`] to select the `+` variant.
    ///
    /// When `no_prefixes && no_prefixes_include`, each literal line becomes
    /// an include rule; otherwise it becomes an exclude rule.
    no_prefixes_include: bool,
    /// upstream: exclude.c:1433-1437 - FILTRULE_WORD_SPLIT (`w` modifier on a
    /// dir-merge rule). When set, the per-directory merge file is tokenised on
    /// any whitespace with each token parsed as its own rule, rather than one
    /// rule per line.
    word_split: bool,
    /// Number of order-bearing global rules that preceded this `dir-merge`
    /// directive in the source rule stream.
    ///
    /// upstream: exclude.c:1195-1200 - `check_filter()` walks one list and
    /// consults a `FILTRULE_PERDIR_MERGE` entry at its own position, so a global
    /// rule defined before the directive is checked before the merge file's
    /// rules and one defined after is checked afterwards. This index records
    /// that position (measured in the same units as `CompiledRule::order`) so
    /// the chain can interleave global rules and this scope by source order.
    /// Defaults to `0` (directive precedes all global rules), which reproduces
    /// the historical "per-directory scope always overrides global" behaviour
    /// for callers that do not record a position.
    directive_order: usize,
    /// The rule's name as written, while a name with a `/` still has to be
    /// read in the directories above the transfer.
    ///
    /// upstream: exclude.c:1334-1335 - FILTRULE_FINISH_SETUP, taken off by the
    /// first push_local_filters() (exclude.c:904-908).
    parent_scan: Option<String>,
    /// Whether those directories are read for each source of the transfer
    /// instead of for the first one only.
    scans_every_source: bool,
    /// Whether a file above the transfer named this one, so that it goes with
    /// the rules of that file.
    named_above: bool,
    /// upstream: exclude.c FILTRULE_FROM_FILE - a merge file named this one, so
    /// its name may not be shown.
    named_by_file: bool,
    /// Set on a merge file that a non-inheriting one named: its rule is gone
    /// in the directories below, and no rule of it applies there.
    directory_bound: bool,
}

impl DirMergeConfig {
    /// Creates a new configuration for a per-directory merge file.
    ///
    /// By default, rules are inherited by subdirectories and the file itself
    /// is not excluded from transfer.
    #[must_use]
    pub fn new(filename: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            inherit: true,
            sender_only: false,
            receiver_only: false,
            anchor_root: false,
            perishable: false,
            cvs_mode: false,
            no_prefixes: false,
            no_prefixes_include: false,
            word_split: false,
            directive_order: 0,
            parent_scan: None,
            scans_every_source: false,
            named_above: false,
            named_by_file: false,
            directory_bound: false,
        }
    }

    /// Creates the configuration for a per-directory merge rule whose name is
    /// given as written.
    ///
    /// Each directory is searched for the last component. A name with a `/` is
    /// also read once in the directories above the transfer, from the one it
    /// names down.
    ///
    /// upstream: exclude.c:785-847 setup_merge_file()
    #[must_use]
    pub fn from_rule_name(name: &str) -> Self {
        Self {
            parent_scan: name.contains('/').then(|| name.to_owned()),
            ..Self::new(crate::merge_file_basename(name))
        }
    }

    /// Reads the directories above the transfer again for each of its sources.
    ///
    /// For a daemon module's own rules: what they hide must not depend on the
    /// order in which a client names its sources.
    #[must_use]
    pub const fn with_scan_for_every_source(mut self, every_source: bool) -> Self {
        self.scans_every_source = every_source;
        self
    }

    /// The name whose directories above the first one it is read in are still
    /// to be read.
    pub(super) fn parent_scan(&self) -> Option<&str> {
        self.parent_scan.as_deref()
    }

    /// [`parent_scan`](Self::parent_scan), which is over with this call.
    pub(super) fn take_parent_scan(&mut self) -> Option<String> {
        self.parent_scan.take()
    }

    /// Whether [`with_scan_for_every_source`](Self::with_scan_for_every_source)
    /// is in effect.
    pub(super) const fn scans_every_source(&self) -> bool {
        self.scans_every_source
    }

    /// Marks a merge file that a file above the transfer named.
    #[must_use]
    pub(super) const fn with_named_above(mut self) -> Self {
        self.named_above = true;
        self
    }

    /// Whether [`with_named_above`](Self::with_named_above) is in effect.
    pub(super) const fn is_named_above(&self) -> bool {
        self.named_above
    }

    /// The provenance of the file's contents.
    pub(super) const fn contents_source(&self) -> RuleSource<'static> {
        if self.named_by_file {
            RuleSource::FileReadEarlier
        } else {
            RuleSource::Argument
        }
    }

    /// Records the source-stream position of this `dir-merge` directive.
    ///
    /// `order` is the count of order-bearing global rules (include/exclude/
    /// protect/risk) that preceded the directive, matching the units of
    /// `CompiledRule::order`. Global rules with a smaller order are checked
    /// before this scope's rules; those with an equal-or-greater order are
    /// checked after. Mirrors upstream `exclude.c:1195-1200`, where a
    /// `FILTRULE_PERDIR_MERGE` entry is consulted at its own list position.
    #[must_use]
    pub const fn with_directive_order(mut self, order: usize) -> Self {
        self.directive_order = order;
        self
    }

    /// Returns the source-stream position recorded by
    /// [`with_directive_order`](Self::with_directive_order).
    #[must_use]
    pub(super) const fn directive_order(&self) -> usize {
        self.directive_order
    }

    /// Sets whether rules from this merge file are inherited by subdirectories.
    ///
    /// When `false`, rules only apply within the directory containing the merge
    /// file. When `true` (default), rules propagate to all descendant directories
    /// unless overridden by a deeper merge file.
    ///
    /// Corresponds to upstream rsync's `n` modifier (no-inherit).
    #[must_use]
    pub const fn with_inherit(mut self, inherit: bool) -> Self {
        self.inherit = inherit;
        self
    }

    /// Restricts rules to the sender side only.
    ///
    /// Corresponds to upstream rsync's `s` modifier.
    #[must_use]
    pub const fn with_sender_only(mut self, sender_only: bool) -> Self {
        self.sender_only = sender_only;
        self
    }

    /// Restricts rules to the receiver side only.
    ///
    /// Corresponds to upstream rsync's `r` modifier.
    #[must_use]
    pub const fn with_receiver_only(mut self, receiver_only: bool) -> Self {
        self.receiver_only = receiver_only;
        self
    }

    /// Anchors patterns to the transfer root.
    #[must_use]
    pub const fn with_anchor_root(mut self, anchor: bool) -> Self {
        self.anchor_root = anchor;
        self
    }

    /// Returns whether patterns are anchored to the transfer root (the `/`
    /// FILTRULE_ABS_PATH modifier on the dir-merge rule).
    #[must_use]
    pub const fn is_anchor_root(&self) -> bool {
        self.anchor_root
    }

    /// Marks parsed rules as perishable.
    #[must_use]
    pub const fn with_perishable(mut self, perishable: bool) -> Self {
        self.perishable = perishable;
        self
    }

    /// Configures this merge file as a CVS-style ignore list.
    ///
    /// When enabled, the file's contents are parsed as whitespace-separated
    /// tokens; each token becomes an exclude rule with no filter prefix
    /// honoured. This mirrors upstream rsync's `C` modifier on dir-merge rules
    /// (`FILTRULE_CVS_IGNORE`), which is set when the wire delivers
    /// `:C .cvsignore`.
    ///
    /// upstream: exclude.c:1402-1409 - `C` modifier sets FILTRULE_NO_PREFIXES |
    /// FILTRULE_WORD_SPLIT | FILTRULE_NO_INHERIT | FILTRULE_CVS_IGNORE.
    #[must_use]
    pub const fn with_cvs_mode(mut self, cvs_mode: bool) -> Self {
        self.cvs_mode = cvs_mode;
        self
    }

    /// Per-directory merge filename configured for this rule.
    #[must_use]
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Whether the rules of a file that is read count in the directories below
    /// it.
    pub(super) const fn reaches_below(&self) -> bool {
        self.inherit && !self.directory_bound
    }

    /// Returns whether rules are inherited by subdirectories.
    #[must_use]
    pub const fn inherits(&self) -> bool {
        self.inherit
    }

    /// Returns whether this dir-merge uses CVS-style parsing.
    #[must_use]
    pub const fn cvs_mode(&self) -> bool {
        self.cvs_mode
    }

    /// Sets the `w` (word-split) modifier on this dir-merge.
    ///
    /// When enabled, the per-directory merge file is tokenised on any
    /// whitespace (space, tab, newline) with each token parsed as its own
    /// rule, mirroring upstream rsync's FILTRULE_WORD_SPLIT.
    ///
    /// upstream: exclude.c:1433-1437 - `w` modifier sets FILTRULE_WORD_SPLIT.
    #[must_use]
    pub const fn with_word_split(mut self, word_split: bool) -> Self {
        self.word_split = word_split;
        self
    }

    /// Returns whether this dir-merge tokenises its merge file on whitespace.
    #[must_use]
    pub const fn word_split(&self) -> bool {
        self.word_split
    }

    /// Marks this dir-merge as having FILTRULE_NO_PREFIXES set (the `-`/`+`
    /// modifier on a `:` rule). Per-dir merge file contents are then consumed
    /// as literal patterns rather than being run through the normal rule
    /// parser. `include` selects the `+` variant (literal includes); the
    /// default and `-` variant emit literal excludes.
    ///
    /// upstream: exclude.c:1273-1275 parse_rule_tok - prefix dispatch is
    /// skipped when FILTRULE_NO_PREFIXES is set on the template.
    #[must_use]
    pub const fn with_no_prefixes(mut self, no_prefixes: bool, include: bool) -> Self {
        self.no_prefixes = no_prefixes;
        self.no_prefixes_include = include;
        self
    }

    /// Returns whether FILTRULE_NO_PREFIXES applies to this dir-merge.
    #[must_use]
    pub const fn no_prefixes(&self) -> bool {
        self.no_prefixes
    }

    /// Returns whether literal lines should be treated as includes (true) or
    /// excludes (false) when [`Self::no_prefixes`] is set.
    #[must_use]
    pub const fn no_prefixes_include(&self) -> bool {
        self.no_prefixes_include
    }

    /// Reports whether the merge rule named a side (`s` or `r`), which
    /// refuses a rule in the file that names one too (exclude.c:1447-1456).
    #[must_use]
    pub(super) const fn specifies_side(&self) -> bool {
        self.sender_only || self.receiver_only
    }

    /// The configuration of a `dir-merge` rule read from this merge file.
    ///
    /// The rule takes over the container's flags that upstream hands down to
    /// every rule of a merge file, and the container's place in the rule list,
    /// because upstream stores it inside the container's own list.
    ///
    /// `levels_above` says how far the file that holds the rule lies above the
    /// first directory the new one is read in. A name with a `/` is also looked
    /// for above that directory, and so is any name out of a file that lies
    /// above it, from the directory of that file down.
    ///
    /// upstream: exclude.c:1229-1231 FILTRULES_FROM_CONTAINER
    /// upstream: exclude.c:1261-1263 parse_rule_tok()
    /// upstream: exclude.c:1447-1456 parse_rule_tok() - FILTRULES_SIDES
    /// upstream: exclude.c:1573-1582, :696-750 parse_merge_name() - under
    /// `parent_dirscan` the name is made absolute
    pub(super) fn nested(&self, rule: &FilterRule, levels_above: usize) -> Self {
        let sender_only = rule.applies_to_sender() && !rule.applies_to_receiver();
        let receiver_only = rule.applies_to_receiver() && !rule.applies_to_sender();
        let (no_prefixes, include) = rule.no_prefixes();
        // The merge-file layer reads lines as `str`, so a file name that is
        // not UTF-8 is rendered through it here.
        let mut name = String::from_utf8_lossy(rule.pattern()).into_owned();
        if !name.starts_with('/') {
            name.insert_str(0, &"../".repeat(levels_above));
        }
        let mut nested = Self::from_rule_name(&name)
            .with_directive_order(self.directive_order)
            .with_cvs_mode(rule.is_cvs_mode())
            .with_inherit(!rule.is_no_inherit())
            .with_sender_only(self.sender_only || sender_only)
            .with_receiver_only(self.receiver_only || receiver_only)
            .with_perishable(self.perishable || rule.is_perishable())
            .with_no_prefixes(no_prefixes, include)
            .with_word_split(rule.is_word_split())
            .with_anchor_root(self.anchor_root || rule.is_abs_path());
        nested.directory_bound = !self.reaches_below();
        nested.named_by_file = true;
        nested
    }

    /// Reports whether only the directory that registered this merge file
    /// reads it.
    ///
    /// upstream: exclude.c:901-902 push_local_filters() - `FILTRULE_NO_INHERIT`
    /// empties the container's list below its directory, and the nested rule
    /// goes with it.
    pub(super) const fn is_directory_bound(&self) -> bool {
        self.directory_bound
    }

    /// Applies configured modifiers to a parsed rule.
    ///
    /// [`anchor_root`](Self::with_anchor_root) marks every rule the merge
    /// file yields `FILTRULE_ABS_PATH` (a member of `FILTRULES_FROM_CONTAINER`,
    /// copied in `parse_rule_tok`), which matches it against the absolute path
    /// and makes `add_rule` skip the merge-directory prefix. That skip is the
    /// chain's `reanchor_dir`, which reads
    /// [`is_anchor_root`](Self::is_anchor_root) directly. The pattern is never
    /// rewritten.
    ///
    /// upstream: exclude.c:1229-1231 FILTRULES_FROM_CONTAINER
    /// upstream: exclude.c:1261-1263 parse_rule_tok()
    /// upstream: exclude.c:297-306 add_rule()
    /// upstream: exclude.c:1016-1021 rule_matches()
    pub(super) fn apply_modifiers(&self, mut rule: FilterRule) -> FilterRule {
        if self.perishable {
            rule = rule.with_perishable(true);
        }
        if self.anchor_root {
            rule = rule.with_abs_path(true);
        }
        if self.specifies_side() {
            rule = rule.with_sides(self.sender_only, self.receiver_only);
        }
        rule
    }
}
