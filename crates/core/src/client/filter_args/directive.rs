use std::ffi::{OsStr, OsString};

use crate::client::{DirMergeEnforcedKind, DirMergeOptions, FilterRuleKind, FilterRuleSpec};

/// Represents a parsed filter directive from the CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FilterDirective {
    /// A concrete filter rule.
    Rule(FilterRuleSpec),
    /// A merge directive that loads additional filter rules.
    Merge(MergeDirective),
    /// Clears all existing filter rules.
    Clear,
    /// An empty rule string that contributes no rule.
    ///
    /// upstream: exclude.c:1256-1257 parse_rule_tok returns NULL for an empty rule
    /// (`if (!*s) return NULL`), so parse_filter_str adds nothing and exits 0.
    /// A blank `--filter`/`--exclude`/`--include` value is therefore a no-op,
    /// not a syntax error.
    Noop,
    /// A non-merge `C` rule (`-C`, `+C`, `-sC`, `-C pat`, ...): stands for the
    /// global CVS ignore list (built-in list + `$HOME/.cvsignore` +
    /// `$CVSIGNORE`) under the rule's own prefix and modifiers.
    ///
    /// upstream: exclude.c:1595-1597 get_cvs_excludes() on a non-merge
    /// FILTRULE_CVS_IGNORE rule; check_filter() never matches the rule's own
    /// pattern (exclude.c:1201-1206).
    CvsDefaults(filters::CvsTemplate),
}

/// Describes a filter merge directive including its source and options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MergeDirective {
    source: OsString,
    options: DirMergeOptions,
}

impl MergeDirective {
    /// Builds a merge directive for `source`, seeding the options with the
    /// enforced include/exclude kind when one is supplied.
    pub(crate) fn new(source: OsString, enforced_kind: Option<FilterRuleKind>) -> Self {
        let mut options = DirMergeOptions::default();
        options = match enforced_kind {
            Some(FilterRuleKind::Include) => {
                options.with_enforced_kind(Some(DirMergeEnforcedKind::Include))
            }
            Some(FilterRuleKind::Exclude) => {
                options.with_enforced_kind(Some(DirMergeEnforcedKind::Exclude))
            }
            _ => options,
        };

        Self { source, options }
    }

    /// Replaces the directive's merge options, returning the updated directive.
    pub(crate) const fn with_options(mut self, options: DirMergeOptions) -> Self {
        self.options = options;
        self
    }

    /// Returns the merge file source path.
    pub(crate) fn source(&self) -> &OsStr {
        self.source.as_os_str()
    }

    /// Returns the merge options attached to this directive.
    pub(crate) const fn options(&self) -> &DirMergeOptions {
        &self.options
    }
}

/// Merges a nested directive's options onto the enclosing `base` options. Each
/// field takes the nested value when it differs from the default, otherwise it
/// inherits from `base`.
///
/// Deviation from upstream: `parse_rule_tok()` (exclude.c:1262) inherits only the
/// `FILTRULES_FROM_CONTAINER` bits plus the sides from the enclosing template;
/// this inherits every option field.
pub(crate) fn merge_directive_options(
    base: &DirMergeOptions,
    directive: &MergeDirective,
) -> DirMergeOptions {
    let defaults = DirMergeOptions::default();
    let current = directive.options();

    let inherit = if current.inherit_rules() != defaults.inherit_rules() {
        current.inherit_rules()
    } else {
        base.inherit_rules()
    };

    let exclude_self = if current.excludes_self() != defaults.excludes_self() {
        current.excludes_self()
    } else {
        base.excludes_self()
    };

    let uses_whitespace = if current.uses_whitespace() != defaults.uses_whitespace() {
        current.uses_whitespace()
    } else {
        base.uses_whitespace()
    };

    let allows_comments = if current.allows_comments() != defaults.allows_comments() {
        current.allows_comments()
    } else {
        base.allows_comments()
    };

    let enforced_kind = if current.enforced_kind() != defaults.enforced_kind() {
        current.enforced_kind()
    } else {
        base.enforced_kind()
    };

    let sender_override = current
        .sender_side_override()
        .or_else(|| base.sender_side_override());
    let receiver_override = current
        .receiver_side_override()
        .or_else(|| base.receiver_side_override());

    let anchor_root = if current.anchor_root_enabled() != defaults.anchor_root_enabled() {
        current.anchor_root_enabled()
    } else {
        base.anchor_root_enabled()
    };

    let cvs_mode = if current.is_cvs_mode() != defaults.is_cvs_mode() {
        current.is_cvs_mode()
    } else {
        base.is_cvs_mode()
    };

    let mut merged = DirMergeOptions::default()
        .inherit(inherit)
        .exclude_filter_file(exclude_self)
        .cvs_mode(cvs_mode)
        .anchor_root(anchor_root)
        .with_side_overrides(sender_override, receiver_override)
        .with_enforced_kind(enforced_kind);

    if uses_whitespace {
        merged = merged.use_whitespace();
    }

    if !allows_comments {
        merged = merged.allow_comments(false);
    }

    merged
}

/// Converts an `OsString` into a pattern string, falling back to a lossy
/// conversion when the value is not valid UTF-8.
pub(crate) fn os_string_to_pattern(value: OsString) -> String {
    match value.into_string() {
        Ok(text) => text,
        Err(value) => value.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_directive_new_no_enforced() {
        let directive = MergeDirective::new(OsString::from("filter.txt"), None);
        assert_eq!(directive.source(), OsStr::new("filter.txt"));
        assert_eq!(directive.options().enforced_kind(), None);
    }

    #[test]
    fn merge_directive_new_include_enforced() {
        let directive =
            MergeDirective::new(OsString::from("includes"), Some(FilterRuleKind::Include));
        assert_eq!(directive.source(), OsStr::new("includes"));
        assert_eq!(
            directive.options().enforced_kind(),
            Some(DirMergeEnforcedKind::Include)
        );
    }

    #[test]
    fn merge_directive_new_exclude_enforced() {
        let directive =
            MergeDirective::new(OsString::from("excludes"), Some(FilterRuleKind::Exclude));
        assert_eq!(directive.source(), OsStr::new("excludes"));
        assert_eq!(
            directive.options().enforced_kind(),
            Some(DirMergeEnforcedKind::Exclude)
        );
    }

    #[test]
    fn merge_directive_with_options() {
        let directive = MergeDirective::new(OsString::from("filter"), None);
        let new_options = DirMergeOptions::default().inherit(true);
        let updated = directive.with_options(new_options);
        assert!(updated.options().inherit_rules());
    }

    #[test]
    fn merge_directive_options_returns_reference() {
        let directive = MergeDirective::new(OsString::from("rules.txt"), None);
        let options = directive.options();
        let _ = options.inherit_rules();
    }

    #[test]
    fn filter_directive_eq() {
        let a = FilterDirective::Clear;
        let b = FilterDirective::Clear;
        assert_eq!(a, b);
    }

    #[test]
    fn filter_directive_merge_eq() {
        let a = FilterDirective::Merge(MergeDirective::new(OsString::from("file"), None));
        let b = FilterDirective::Merge(MergeDirective::new(OsString::from("file"), None));
        assert_eq!(a, b);
    }

    #[test]
    fn merge_directive_options_inherit() {
        let base = DirMergeOptions::default().inherit(true);
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert!(merged.inherit_rules());
    }

    #[test]
    fn merge_directive_options_override_inherit() {
        let base = DirMergeOptions::default().inherit(true);
        let directive_options = DirMergeOptions::default().inherit(false);
        let directive =
            MergeDirective::new(OsString::from("rules"), None).with_options(directive_options);
        let merged = merge_directive_options(&base, &directive);
        // Directive overrides base since it differs from default
        assert!(!merged.inherit_rules());
    }

    #[test]
    fn merge_directive_options_exclude_self() {
        let base = DirMergeOptions::default().exclude_filter_file(true);
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert!(merged.excludes_self());
    }

    /// A top-level `merge,C` reaches the parser through this merge, so the CVS
    /// mode must survive it: it is what lets a bare `!` clear the list
    /// (exclude.c:1273-1275).
    #[test]
    fn merge_directive_options_keep_cvs_mode() {
        let directive = MergeDirective::new(OsString::from("rules"), None)
            .with_options(DirMergeOptions::default().cvs_mode(true));
        let merged = merge_directive_options(&DirMergeOptions::default(), &directive);
        assert!(merged.is_cvs_mode());
    }

    #[test]
    fn merge_directive_options_uses_whitespace() {
        let base = DirMergeOptions::default().use_whitespace();
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert!(merged.uses_whitespace());
    }

    #[test]
    fn merge_directive_options_allows_comments() {
        let base = DirMergeOptions::default().allow_comments(false);
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert!(!merged.allows_comments());
    }

    #[test]
    fn merge_directive_options_enforced_kind_from_base() {
        let base =
            DirMergeOptions::default().with_enforced_kind(Some(DirMergeEnforcedKind::Include));
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert_eq!(merged.enforced_kind(), Some(DirMergeEnforcedKind::Include));
    }

    #[test]
    fn merge_directive_options_enforced_kind_override() {
        let base =
            DirMergeOptions::default().with_enforced_kind(Some(DirMergeEnforcedKind::Include));
        let directive = MergeDirective::new(OsString::from("rules"), Some(FilterRuleKind::Exclude));
        let merged = merge_directive_options(&base, &directive);
        // Directive's enforced_kind should override base
        assert_eq!(merged.enforced_kind(), Some(DirMergeEnforcedKind::Exclude));
    }

    #[test]
    fn merge_directive_options_anchor_root() {
        let base = DirMergeOptions::default().anchor_root(true);
        let directive = MergeDirective::new(OsString::from("rules"), None);
        let merged = merge_directive_options(&base, &directive);
        assert!(merged.anchor_root_enabled());
    }

    #[test]
    fn os_string_to_pattern_valid_utf8() {
        let value = OsString::from("hello.txt");
        assert_eq!(os_string_to_pattern(value), "hello.txt");
    }

    #[test]
    fn os_string_to_pattern_empty() {
        let value = OsString::from("");
        assert_eq!(os_string_to_pattern(value), "");
    }

    #[test]
    fn os_string_to_pattern_unicode() {
        let value = OsString::from("日本語.txt");
        assert_eq!(os_string_to_pattern(value), "日本語.txt");
    }

    #[test]
    fn os_string_to_pattern_special_chars() {
        let value = OsString::from("file with spaces.txt");
        assert_eq!(os_string_to_pattern(value), "file with spaces.txt");
    }

    #[test]
    fn merge_directive_source_returns_os_str() {
        let directive = MergeDirective::new(OsString::from("/path/to/filter"), None);
        assert_eq!(directive.source(), OsStr::new("/path/to/filter"));
    }

    #[test]
    fn merge_directive_clone() {
        let directive = MergeDirective::new(OsString::from("filter.txt"), None);
        let cloned = directive.clone();
        assert_eq!(directive, cloned);
    }

    #[test]
    fn filter_directive_clone() {
        let directive = FilterDirective::Clear;
        let cloned = directive.clone();
        assert_eq!(directive, cloned);
    }

    #[test]
    fn filter_directive_debug() {
        let directive = FilterDirective::Clear;
        let debug_str = format!("{directive:?}");
        assert!(debug_str.contains("Clear"));
    }
}
