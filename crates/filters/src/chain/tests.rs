use super::scope::DirScope;
use super::*;
use std::fs;
use std::path::PathBuf;

#[test]
fn dir_merge_config_defaults() {
    let config = DirMergeConfig::new(".rsync-filter");
    assert_eq!(config.filename(), ".rsync-filter");
    assert!(config.inherits());
}

#[test]
fn dir_merge_config_no_inherit() {
    let config = DirMergeConfig::new(".rsync-filter").with_inherit(false);
    assert!(!config.inherits());
}

#[test]
fn dir_merge_config_sender_only() {
    let config = DirMergeConfig::new(".rsync-filter").with_sender_only(true);
    let rule = config.apply_modifiers(FilterRule::exclude("*.tmp"));
    assert!(rule.applies_to_sender());
    assert!(!rule.applies_to_receiver());
}

#[test]
fn dir_merge_config_receiver_only() {
    let config = DirMergeConfig::new(".rsync-filter").with_receiver_only(true);
    let rule = config.apply_modifiers(FilterRule::exclude("*.tmp"));
    assert!(!rule.applies_to_sender());
    assert!(rule.applies_to_receiver());
}

/// The `/` modifier records `FILTRULE_ABS_PATH` on the config and stops there:
/// upstream never edits the pattern text for it (`exclude.c:1392-1394` sets the
/// flag; `exclude.c:297-305` only uses it to skip the merge-directory prefix).
/// Prepending `/` here would silently anchor every slash-free merge-file rule to
/// the transfer root, which `exclude.c:1016-1021`'s basename branch never does.
#[test]
fn dir_merge_config_anchor_root_does_not_rewrite_the_pattern() {
    let config = DirMergeConfig::new(".rsync-filter").with_anchor_root(true);
    assert!(config.is_anchor_root());
    let rule = config.apply_modifiers(FilterRule::exclude("test"));
    assert_eq!(rule.pattern(), b"test");
    let anchored = config.apply_modifiers(FilterRule::exclude("/test"));
    assert_eq!(anchored.pattern(), b"/test");
}

#[test]
fn dir_merge_config_perishable() {
    let config = DirMergeConfig::new(".rsync-filter").with_perishable(true);
    let rule = config.apply_modifiers(FilterRule::exclude("*.tmp"));
    assert!(rule.is_perishable());
}

#[test]
fn dir_merge_config_clone() {
    let config = DirMergeConfig::new(".rsync-filter").with_inherit(false);
    let cloned = config;
    assert_eq!(cloned.filename(), ".rsync-filter");
    assert!(!cloned.inherits());
}

#[test]
fn filter_chain_empty() {
    let chain = FilterChain::empty();
    assert!(chain.is_empty());
    assert_eq!(chain.scope_depth(), 0);
    assert_eq!(chain.current_depth(), 0);
}

#[test]
fn filter_chain_with_global_rules() {
    let global = FilterSet::from_rules([FilterRule::exclude("*.bak")]).unwrap();
    let chain = FilterChain::new(global);
    assert!(!chain.is_empty());
    assert!(!chain.allows(Path::new("file.bak"), false));
    assert!(chain.allows(Path::new("file.txt"), false));
}

#[test]
fn filter_chain_global_deletion() {
    let global = FilterSet::from_rules([FilterRule::protect("/important")]).unwrap();
    let chain = FilterChain::new(global);
    assert!(!chain.allows_deletion(Path::new("important"), false));
    assert!(chain.allows_deletion(Path::new("other"), false));
}

#[test]
fn filter_chain_push_scope_override() {
    let global = FilterSet::from_rules([FilterRule::exclude("*.log")]).unwrap();
    let mut chain = FilterChain::new(global);

    let dir_rules = FilterSet::from_rules([FilterRule::include("*.log")]).unwrap();
    let guard = chain.push_scope(dir_rules);

    // has_matching_rule returns false for includes, so we fall through to the
    // global rules. Per-directory scopes only stop the lookup when they contain
    // a matching exclude; pure-include scopes need a paired exclude rule.
    assert_eq!(guard.pushed_count(), 1);

    chain.leave_directory(guard);
    assert_eq!(chain.scope_depth(), 0);
}

#[test]
fn filter_chain_push_scope_exclude_overrides_global_include() {
    let global = FilterSet::from_rules([FilterRule::include("*.txt")]).unwrap();
    let mut chain = FilterChain::new(global);

    let dir_rules = FilterSet::from_rules([FilterRule::exclude("*.txt")]).unwrap();
    let guard = chain.push_scope(dir_rules);

    assert!(!chain.allows(Path::new("file.txt"), false));

    chain.leave_directory(guard);

    assert!(chain.allows(Path::new("file.txt"), false));
}

#[test]
fn filter_chain_nested_scopes() {
    let global = FilterSet::from_rules([FilterRule::exclude("*.bak")]).unwrap();
    let mut chain = FilterChain::new(global);

    let outer = FilterSet::from_rules([FilterRule::exclude("*.log")]).unwrap();
    let guard_outer = chain.push_scope(outer);
    assert_eq!(chain.scope_depth(), 1);

    let inner = FilterSet::from_rules([FilterRule::exclude("*.tmp")]).unwrap();
    let guard_inner = chain.push_scope(inner);
    assert_eq!(chain.scope_depth(), 2);

    assert!(!chain.allows(Path::new("file.bak"), false));
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(!chain.allows(Path::new("file.tmp"), false));
    assert!(chain.allows(Path::new("file.txt"), false));

    chain.leave_directory(guard_inner);
    assert_eq!(chain.scope_depth(), 1);

    assert!(!chain.allows(Path::new("file.bak"), false));
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.tmp"), false));

    chain.leave_directory(guard_outer);
    assert_eq!(chain.scope_depth(), 0);

    assert!(!chain.allows(Path::new("file.bak"), false));
    assert!(chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.tmp"), false));
}

#[test]
fn filter_chain_enter_directory_reads_merge_file() {
    let dir = test_support::create_tempdir();
    let filter_content = "- *.tmp\n- *.log\n";
    fs::write(dir.path().join(".rsync-filter"), filter_content).unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    assert!(!chain.allows(Path::new("file.tmp"), false));
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.txt"), false));

    chain.leave_directory(guard);
    assert!(chain.allows(Path::new("file.tmp"), false));
}

#[test]
fn filter_chain_enter_directory_no_merge_file() {
    let dir = test_support::create_tempdir();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 0);

    assert!(chain.allows(Path::new("file.tmp"), false));

    chain.leave_directory(guard);
}

#[test]
fn filter_chain_enter_directory_empty_merge_file() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), "").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 0);

    chain.leave_directory(guard);
}

#[test]
fn filter_chain_enter_directory_comments_only() {
    let dir = test_support::create_tempdir();
    fs::write(
        dir.path().join(".rsync-filter"),
        "# This is a comment\n; Another comment\n\n",
    )
    .unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 0);

    chain.leave_directory(guard);
}

/// #224: a `:e` read out of a per-directory merge file adds its exclude ahead
/// of the nested merge, in the enclosing file's list (exclude.c:1558-1572), so
/// a later `+ .inner` in that same file cannot re-include the merge file.
#[test]
fn filter_chain_nested_exclude_self_precedes_the_rules_after_it() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), ":e .inner\n+ .inner\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert!(!chain.allows(Path::new(".inner"), false));
    chain.leave_directory(guard);
}

#[test]
fn filter_chain_enter_directory_with_include_rules() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), "+ *.important\n- *\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard = chain.enter_directory(dir.path()).unwrap();

    assert!(chain.allows(Path::new("file.important"), false));
    assert!(!chain.allows(Path::new("file.txt"), false));

    chain.leave_directory(guard);
}

#[test]
fn filter_chain_nested_directories_with_merge_files() {
    let dir = test_support::create_tempdir();

    let outer = dir.path().join("outer");
    fs::create_dir(&outer).unwrap();
    fs::write(outer.join(".rsync-filter"), "- *.log\n").unwrap();

    let inner = outer.join("inner");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join(".rsync-filter"), "- *.tmp\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let guard_outer = chain.enter_directory(&outer).unwrap();
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.tmp"), false));

    let guard_inner = chain.enter_directory(&inner).unwrap();
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(!chain.allows(Path::new("file.tmp"), false));

    chain.leave_directory(guard_inner);
    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.tmp"), false));

    chain.leave_directory(guard_outer);
    assert!(chain.allows(Path::new("file.log"), false));
    assert!(chain.allows(Path::new("file.tmp"), false));
}

#[test]
fn is_empty_accounts_for_merge_configs() {
    // A chain carrying only a dir-merge directive (the shape a client's `-F`
    // `.rsync-filter` takes when it reaches a server-side receiver: an empty
    // global rule set and no active scopes until a directory is entered) is not
    // empty - the merge config governs which entries the --delete pass may
    // remove. The receiver's deletion path selects the deletion chain via
    // `is_empty()`; if a merge-only chain reads as empty it falls back to the
    // wrong chain and deletes dir-merge-protected entries. Encode that
    // merge_configs make the chain non-empty.
    let mut chain = FilterChain::empty();
    assert!(chain.is_empty(), "a chain with no rules at all is empty");
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));
    assert!(
        !chain.is_empty(),
        "a merge-only chain must not read as empty: its dir-merge protect \
         rules decide deletion candidates",
    );
}

#[test]
fn filter_chain_multiple_merge_configs() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), "- *.log\n").unwrap();
    fs::write(dir.path().join(".exclude"), "- *.tmp\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));
    chain.add_merge_config(DirMergeConfig::new(".exclude"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 2);

    assert!(!chain.allows(Path::new("file.log"), false));
    assert!(!chain.allows(Path::new("file.tmp"), false));
    assert!(chain.allows(Path::new("file.txt"), false));

    chain.leave_directory(guard);
}

#[test]
fn filter_chain_parse_error_in_merge_file() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), "invalid_directive\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let result = chain.enter_directory(dir.path());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("parse"));
}

#[test]
fn filter_chain_modifier_application() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rsync-filter"), "- *.tmp\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter").with_perishable(true));

    let guard = chain.enter_directory(dir.path()).unwrap();

    // perishable does not affect allows(); only delete-excluded processing.
    assert!(!chain.allows(Path::new("file.tmp"), false));

    chain.leave_directory(guard);
}

#[test]
fn dir_filter_guard_depth() {
    let global = FilterSet::default();
    let mut chain = FilterChain::new(global);
    let dir_rules = FilterSet::from_rules([FilterRule::exclude("*.tmp")]).unwrap();
    let guard = chain.push_scope(dir_rules);
    assert_eq!(guard.depth(), 1);
    chain.leave_directory(guard);
}

#[test]
fn dir_filter_guard_pushed_count_empty() {
    let mut chain = FilterChain::empty();
    let guard = chain.push_scope(FilterSet::default());
    assert_eq!(guard.pushed_count(), 0);
    chain.leave_directory(guard);
}

#[test]
fn filter_chain_error_display_io() {
    let err = FilterChainError::Io {
        path: PathBuf::from("/test/.rsync-filter"),
        source: io::Error::other("disk error"),
    };
    let display = err.to_string();
    assert!(display.contains("/test/.rsync-filter"));
    assert!(display.contains("disk error"));
}

#[test]
fn filter_chain_error_display_parse() {
    let err = FilterChainError::Parse {
        path: PathBuf::from("/test/.rsync-filter"),
        message: "bad syntax".to_owned(),
    };
    let display = err.to_string();
    assert!(display.contains("/test/.rsync-filter"));
    assert!(display.contains("bad syntax"));
}

#[test]
fn filter_chain_error_source() {
    let err = FilterChainError::Io {
        path: PathBuf::from("/test"),
        source: io::Error::new(io::ErrorKind::NotFound, "not found"),
    };
    assert!(std::error::Error::source(&err).is_some());

    let err2 = FilterChainError::Parse {
        path: PathBuf::from("/test"),
        message: "bad".to_owned(),
    };
    assert!(std::error::Error::source(&err2).is_none());
}

#[test]
fn filter_chain_scope_push_pop_symmetry() {
    let mut chain = FilterChain::empty();

    for i in 0..5 {
        let rules = FilterSet::from_rules([FilterRule::exclude(format!("*.ext{i}"))]).unwrap();
        let _guard = chain.push_scope(rules);
    }

    assert_eq!(chain.scope_depth(), 5);

    chain.scopes.clear();
    chain.current_depth = 0;
    assert_eq!(chain.scope_depth(), 0);
}

#[test]
fn filter_chain_default_allows_everything() {
    let chain = FilterChain::empty();
    assert!(chain.allows(Path::new("any/path/here.txt"), false));
    assert!(chain.allows(Path::new("directory"), true));
    assert!(chain.allows_deletion(Path::new("anything"), false));
}

#[test]
fn filter_chain_global_rules_persist_across_scopes() {
    let global = FilterSet::from_rules([FilterRule::exclude("*.bak")]).unwrap();
    let mut chain = FilterChain::new(global);

    for _ in 0..3 {
        let dir_rules = FilterSet::from_rules([FilterRule::exclude("*.tmp")]).unwrap();
        let guard = chain.push_scope(dir_rules);
        assert!(!chain.allows(Path::new("file.bak"), false));
        chain.leave_directory(guard);
    }

    assert!(!chain.allows(Path::new("file.bak"), false));
}

#[test]
fn filter_chain_protect_in_scope() {
    let mut chain = FilterChain::empty();
    let dir_rules = FilterSet::from_rules([FilterRule::protect("/important")]).unwrap();
    let guard = chain.push_scope(dir_rules);

    assert!(!chain.allows_deletion(Path::new("important"), false));
    assert!(chain.allows_deletion(Path::new("other"), false));

    chain.leave_directory(guard);
    assert!(chain.allows_deletion(Path::new("important"), false));
}

/// `:C` inside a per-directory merge file must register a CVS-style
/// `.cvsignore` for the current directory only, loading its whitespace
/// tokens as exclude rules. Without this, the `:C` rule is silently dropped
/// by [`FilterSet`] compilation and the named file is never consulted -
/// the failing path that drives the upstream `exclude` / `exclude-lsh`
/// testsuite checks.
///
/// upstream: exclude.c:1402-1409 parse_rule_tok() - the `C` modifier sets
/// no-prefix, word-split, no-inherit and FILTRULE_CVS_IGNORE, an empty merge
/// pattern defaults to `.cvsignore` (exclude.c:1554-1557), and
/// exclude.c:1573-1582 registers the resulting per-dir merge so the named file
/// is read at the current scope.
#[test]
fn dir_merge_inline_colon_c_loads_cvsignore_no_inherit() {
    let parent = test_support::create_tempdir();
    fs::create_dir(parent.path().join("child")).unwrap();
    fs::write(parent.path().join(".filt"), ":C\n").unwrap();
    fs::write(parent.path().join(".cvsignore"), "one-in-one-out\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt"));

    let parent_guard = chain.enter_directory(parent.path()).unwrap();
    assert!(parent_guard.pushed_count() >= 1, "expected `:C` scope push");

    // The `.cvsignore` token excludes `one-in-one-out` inside the parent dir.
    assert!(!chain.allows(Path::new("one-in-one-out"), false));
    assert!(chain.allows(Path::new("other-file"), false));

    // upstream `:C` is FILTRULE_NO_INHERIT: descending into a child
    // directory must not carry the parent's `.cvsignore` rules along.
    let child_guard = chain.enter_directory(&parent.path().join("child")).unwrap();
    assert!(
        chain.allows(Path::new("one-in-one-out"), false),
        "no-inherit `:C` must not propagate parent rules into descendants"
    );
    chain.leave_directory(child_guard);

    chain.leave_directory(parent_guard);
    assert!(chain.allows(Path::new("one-in-one-out"), false));
}

/// `:C` inside a per-directory merge file must be a no-op when the
/// referenced `.cvsignore` is absent, matching upstream's silent skip
/// for missing per-dir merge files.
///
/// upstream: exclude.c:push_local_filters() - missing files are skipped
/// without error.
#[test]
fn dir_merge_inline_colon_c_missing_cvsignore_is_noop() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".filt"), ":C\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 0, "missing `.cvsignore` is silent");
    assert!(chain.allows(Path::new("anything"), false));

    chain.leave_directory(guard);
}

/// A leading-`/` rule read from a per-directory merge file is anchored at
/// the merge file's own directory, not the transfer root. With the
/// transfer root recorded, `- /file1` inside `<root>/foo/.filt` must match
/// `foo/file1` and leave a top-level `file1` untouched.
///
/// upstream: exclude.c:297-306 add_rule under XFLG_ANCHORED2ABS prepends
/// the merge directory (relative to the module root) to a leading-`/`
/// pattern. oc-rsync expresses root anchoring as a leading `/`, so the
/// rewrite is `/file1` -> `/foo/file1`.
#[test]
fn dir_merge_leading_slash_rule_reanchors_to_merge_dir() {
    let root = test_support::create_tempdir();
    fs::create_dir(root.path().join("foo")).unwrap();
    fs::write(root.path().join("foo/.filt"), "- /file1\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt"));
    chain.set_transfer_root(root.path());

    let root_guard = chain.enter_directory(root.path()).unwrap();
    let foo_guard = chain.enter_directory(&root.path().join("foo")).unwrap();
    assert_eq!(
        foo_guard.pushed_count(),
        1,
        "expected `foo/.filt` scope push"
    );

    // `- /file1` from `foo/.filt` re-anchors to `/foo/file1`.
    assert!(
        !chain.allows(Path::new("foo/file1"), false),
        "re-anchored rule must exclude foo/file1"
    );
    // A top-level `file1` is at the module root, not below `foo`, so the
    // re-anchored rule must not touch it.
    assert!(
        chain.allows(Path::new("file1"), false),
        "re-anchored rule must not exclude top-level file1"
    );

    chain.leave_directory(foo_guard);
    chain.leave_directory(root_guard);
}

/// A `dir-merge` directive parsed from inside a per-directory merge file
/// becomes a persistent per-directory config that is re-read in every
/// descendant directory, not a one-shot read of the declaring directory.
/// Sibling subtrees each load their own copy of the named file.
///
/// upstream: exclude.c:391 appends a `dir-merge` parsed from a merge file
/// to the global `mergelist_parents`, so `push_local_filters()` re-reads
/// it at every directory below the declaration.
#[test]
fn dir_merge_nested_directive_inherits_into_every_descendant() {
    let root = test_support::create_tempdir();
    fs::create_dir_all(root.path().join("bar/d1")).unwrap();
    fs::create_dir_all(root.path().join("bar/d2")).unwrap();
    fs::write(root.path().join("bar/.filt"), "dir-merge .filt2\n").unwrap();
    fs::write(root.path().join("bar/d1/.filt2"), "- a.deep\n").unwrap();
    fs::write(root.path().join("bar/d2/.filt2"), "- b.deep\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt"));
    chain.set_transfer_root(root.path());

    let root_guard = chain.enter_directory(root.path()).unwrap();
    // Reading `bar/.filt` registers the nested `dir-merge .filt2`.
    let bar_guard = chain.enter_directory(&root.path().join("bar")).unwrap();

    // First descendant re-reads its own `.filt2`.
    let d1_guard = chain.enter_directory(&root.path().join("bar/d1")).unwrap();
    assert!(
        !chain.allows(Path::new("bar/d1/a.deep"), false),
        "bar/d1/.filt2 must exclude a.deep"
    );
    assert!(
        chain.allows(Path::new("bar/d1/b.deep"), false),
        "b.deep is only named in the sibling d2/.filt2"
    );
    chain.leave_directory(d1_guard);

    // Sibling descendant re-reads its own `.filt2`; without persistent
    // registration the nested dir-merge would have been one-shot at `bar`
    // and this exclusion would never fire.
    let d2_guard = chain.enter_directory(&root.path().join("bar/d2")).unwrap();
    assert!(
        !chain.allows(Path::new("bar/d2/b.deep"), false),
        "bar/d2/.filt2 must be re-read and exclude b.deep"
    );
    chain.leave_directory(d2_guard);

    chain.leave_directory(bar_guard);
    chain.leave_directory(root_guard);
}

/// An inner scope's anchored exclude (`- /foo`) synthesizes a
/// `foo/**` descendant matcher in the compiled rule. When the outer
/// scope's `- down` rule is the only rule that *actually* applies to
/// `foo/down`, the inner scope must NOT short-circuit fall-through
/// merely because its descendant matcher pretends to match.
///
/// Upstream `exclude.c:rule_matches()` has no descendant matching at
/// all; descendant exclusion is a side effect of the sender walk not
/// descending into excluded directories. The per-directory chain must
/// reflect that and fall through whenever a scope contains no real
/// user-written rule for the path.
///
/// Pre-fix behaviour: the inner scope's `foo/**` descendant matcher
/// would advertise a deletion-side match in `has_matching_rule`,
/// causing the chain to consult the inner scope's traversal-mode
/// `allows_during_traversal` (which skips descendants and so says
/// include) and short-circuit before the outer `- down` rule fired,
/// leaking `foo/down` into the destination.
#[test]
fn filter_chain_inner_scope_descendant_does_not_block_outer_fall_through() {
    // Outer (global) rule that excludes any path with basename `down`.
    let global = FilterSet::from_rules([FilterRule::exclude("down")]).unwrap();
    let mut chain = FilterChain::new(global);

    // Inner scope with `- /foo`: direct matcher is `foo`, descendant
    // matcher is the synthetic `foo/**`. Only the descendant matcher
    // touches `foo/down`, and it must not stop fall-through.
    let inner = FilterSet::from_rules([FilterRule::exclude("/foo")]).unwrap();
    let _guard = chain.push_scope(inner);

    assert!(!chain.allows(Path::new("foo/down"), true));
    assert!(!chain.allows(Path::new("foo/down"), false));
}

/// Root-level filter chain with `exclude down` must exclude every
/// directory whose basename is `down`, regardless of nesting depth and
/// regardless of whether an intervening per-directory scope contributes
/// a rule. Mirrors the upstream `exclude` testsuite expectation that a
/// root-anchored exclude propagates through `.filt` scopes that are
/// silent on the same path.
#[test]
fn filter_chain_root_exclude_down_propagates_to_nested_dirs() {
    let global = FilterSet::from_rules([FilterRule::exclude("down")]).unwrap();
    let mut chain = FilterChain::new(global);

    // Simulate descent into `foo/` with a per-dir scope that says nothing
    // about `down`.
    let foo_scope =
        FilterSet::from_rules([FilterRule::include(".filt"), FilterRule::exclude("/file1")])
            .unwrap();
    let foo_guard = chain.push_scope(foo_scope);
    assert!(!chain.allows(Path::new("foo/down"), true));
    chain.leave_directory(foo_guard);

    // Simulate descent into `bar/down/to/foo/` with several intervening
    // per-dir scopes that are silent on `down`.
    let bar_scope = FilterSet::from_rules([
        FilterRule::exclude("home-cvs-exclude"),
        FilterRule::include("to"),
    ])
    .unwrap();
    let bar_guard = chain.push_scope(bar_scope);

    let bar_down_to_scope = FilterSet::from_rules([FilterRule::exclude(".filt2")]).unwrap();
    let bar_down_to_guard = chain.push_scope(bar_down_to_scope);

    let bar_down_to_foo_scope = FilterSet::from_rules([FilterRule::include("*.junk")]).unwrap();
    let bar_down_to_foo_guard = chain.push_scope(bar_down_to_foo_scope);

    // Even though none of the per-dir scopes match `down`, the outer
    // `exclude down` rule must still apply.
    assert!(!chain.allows(Path::new("bar/down"), true));
    assert!(!chain.allows(Path::new("foo/down"), true));

    chain.leave_directory(bar_down_to_foo_guard);
    chain.leave_directory(bar_down_to_guard);
    chain.leave_directory(bar_guard);
}

/// A non-inheriting (`:C`-style) scope at depth N must not block outer
/// inherited rules from applying at depth N. When the non-inheriting
/// scope has no rule matching the path, evaluation must fall through to
/// outer inherited scopes. Mirrors upstream's recursive
/// `check_filter()` which returns 0 when no rule matches in the
/// mergelist, letting the caller continue iterating the outer list.
#[test]
fn filter_chain_non_inheriting_scope_falls_through_to_outer_inherited() {
    let global = FilterSet::from_rules([FilterRule::exclude("down")]).unwrap();
    let mut chain = FilterChain::new(global);

    // Outer inheriting scope (depth 1) with an unrelated rule.
    let outer = FilterSet::from_rules([FilterRule::exclude("*.bak")]).unwrap();
    let outer_guard = chain.push_scope(outer);

    // Inner non-inheriting scope (depth 2) silent on `down`.
    let inner_set = FilterSet::from_rules([FilterRule::exclude("*.junk")]).unwrap();
    chain.current_depth += 1;
    let inner_depth = chain.current_depth;
    chain.scopes.push(DirScope {
        depth: inner_depth,
        filter_set: inner_set,
        inherits: false,
        config_index: None,
        directive_order: 0,
    });

    // At depth 2 with a no-inherit inner scope that does not match
    // `down`, the outer scope (depth 1) is also silent, and global
    // `exclude down` must apply.
    assert!(!chain.allows(Path::new("down"), true));
    // Sanity: rules from each layer still fire on their own patterns.
    assert!(!chain.allows(Path::new("file.junk"), false));
    assert!(!chain.allows(Path::new("file.bak"), false));

    // Pop the inner non-inheriting scope manually.
    chain.scopes.retain(|s| s.depth != inner_depth);
    chain.current_depth -= 1;

    chain.leave_directory(outer_guard);
}

/// The Deletion-side scope fall-through uses the same descendant-free
/// match predicate as the Transfer side. Without this, a scope that
/// looks "silent" on a path via direct matchers would still claim a
/// match via a synthetic `pattern/**` descendant matcher in the
/// deletion code path, breaking outer-scope evaluation.
#[test]
fn filter_chain_deletion_falls_through_when_only_descendant_matches() {
    // Outer (global) rule protects `foo/x` from deletion via a real
    // protect rule that fires on the path's basename.
    let global = FilterSet::from_rules([FilterRule::protect("x")]).unwrap();
    let mut chain = FilterChain::new(global);

    // Inner scope's `- /foo` synthesizes a `foo/**` descendant matcher.
    // Direct matchers are silent on `foo/x`. With the fix the scope is
    // detected as silent (no real rule match) and evaluation falls
    // through to the outer protect rule.
    let inner = FilterSet::from_rules([FilterRule::exclude("/foo")]).unwrap();
    let _guard = chain.push_scope(inner);

    assert!(!chain.allows_deletion(Path::new("foo/x"), false));
}

/// A per-directory scope whose predicate match is decided by an include
/// rule must not be overridden in the deletion commit by an earlier
/// exclude rule's synthetic descendant matcher. The bug was that the
/// chain's commit step in [`FilterChain::allows_deletion`] called
/// `FilterSet::allows_deletion`, which re-enables synthetic
/// `pattern/**` descendant matchers. An earlier `- /bar` rule then
/// fired its `bar/**` synthetic against `bar/x` and beat the later
/// include rule that the descendant-free predicate had selected.
///
/// Mirrors upstream `exclude.c:rule_matches()`, which has NO descendant
/// matching: descendant exclusion is a side effect of the sender walk
/// not descending into excluded directories, never a rule match in its
/// own right. The receiver-side deletion commit through a per-dir
/// scope must therefore honour the same descendant-free semantics.
#[test]
fn filter_chain_per_dir_deletion_does_not_block_via_synthetic_descendant() {
    let global = FilterSet::default();
    let mut chain = FilterChain::new(global);

    // Scope rule order matters: the anchored `- /bar` is first, so
    // its synthetic `bar/**` descendant would beat the later include
    // if descendants were active during the scope commit.
    let scope =
        FilterSet::from_rules([FilterRule::exclude("/bar"), FilterRule::include("x")]).unwrap();
    let _guard = chain.push_scope(scope);

    // Descendant-free predicate sees `+ x` match (via `**/x`), so the
    // chain routes the deletion decision through this scope. The
    // commit must agree: with descendants suppressed, `+ x` is still
    // the first matching rule and `bar/x` is deletable.
    assert!(
        chain.allows_deletion(Path::new("bar/x"), false),
        "scope commit must not let synthetic `bar/**` override the include rule"
    );
}

// upstream: exclude.c:1273-1275 parse_rule_tok - when FILTRULE_NO_PREFIXES is
// set on the template, every per-dir merge line is consumed as a literal
// pattern. `+ foo`, `- bar`, `include baz` become LITERAL excludes - not
// include/exclude rules - so paths matching those literal strings are blocked.
#[test]
fn dir_merge_no_prefixes_minus_literal_excludes() {
    let dir = test_support::create_tempdir();
    let filter_content = "+ foo\n- bar\ninclude baz\n";
    fs::write(dir.path().join(".filt"), filter_content).unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt").with_no_prefixes(true, false));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    // Each literal line excludes the EXACT verbatim pattern, so a file
    // named "foo" (without `+ ` prefix) is NOT excluded by `+ foo`.
    assert!(chain.allows(Path::new("foo"), false));
    assert!(chain.allows(Path::new("bar"), false));
    assert!(chain.allows(Path::new("baz"), false));

    // But a file whose pattern matches the literal IS excluded. Patterns
    // containing spaces match path components by name; rsync's matcher
    // treats them as literal globs.
    assert!(!chain.allows(Path::new("+ foo"), false));
    assert!(!chain.allows(Path::new("- bar"), false));
    assert!(!chain.allows(Path::new("include baz"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1273-1275 with FILTRULE_INCLUDE - the `+` variant of
// the no-prefixes modifier emits literal include rules instead of excludes.
#[test]
fn dir_merge_no_prefixes_plus_literal_includes() {
    let dir = test_support::create_tempdir();
    let filter_content = "+ foo\n- bar\ninclude baz\n";
    fs::write(dir.path().join(".filt"), filter_content).unwrap();

    let global = FilterSet::from_rules([FilterRule::exclude("*")]).unwrap();
    let mut chain = FilterChain::new(global);
    chain.add_merge_config(DirMergeConfig::new(".filt").with_no_prefixes(true, true));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    // Literal include lines beat the global `- *` for files matching the
    // literal verbatim pattern.
    assert!(chain.allows(Path::new("+ foo"), false));
    assert!(chain.allows(Path::new("- bar"), false));
    assert!(chain.allows(Path::new("include baz"), false));

    // Files NOT matching the literals are still excluded by the global rule.
    assert!(!chain.allows(Path::new("other"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1273-1275 - without FILTRULE_CVS_IGNORE the bare `!`
// line is just another literal pattern (no FILTRULE_CLEAR_LIST escape).
#[test]
fn dir_merge_no_prefixes_bang_is_literal_without_cvs() {
    let dir = test_support::create_tempdir();
    let filter_content = "- foo\n!\n- bar\n";
    fs::write(dir.path().join(".filt"), filter_content).unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt").with_no_prefixes(true, false));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    // List was NOT cleared - both literal excludes still bind, AND `!`
    // itself binds as a literal exclude of the filename "!".
    assert!(!chain.allows(Path::new("- foo"), false));
    assert!(!chain.allows(Path::new("- bar"), false));
    assert!(!chain.allows(Path::new("!"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1273-1275 - a `:C` template carries
// FILTRULE_CVS_IGNORE, so a bare `!` word triggers FILTRULE_CLEAR_LIST and
// clears the words parsed before it. This is the rule a server sender
// synthesizes for `-C` (exclude.c:2007-2008), which carries only the CVS
// flag; `C` implies NO_PREFIXES and WORD_SPLIT (exclude.c:1402-1409).
//
// MEASURED against rsync 3.5.2, pull and push with `-C`, an empty
// `$HOME/.cvsignore` and `src/.cvsignore` holding `x.tmp ! z.q`: `x.tmp` and
// `!` transfer, `z.q` does not.
#[test]
fn cvs_dir_merge_bang_clears_list() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".cvsignore"), "foo\n! bar\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".cvsignore").with_cvs_mode(true));

    let guard = chain.enter_directory(dir.path()).unwrap();

    assert!(chain.allows(Path::new("foo"), false));
    assert!(chain.allows(Path::new("!"), false));
    assert!(!chain.allows(Path::new("bar"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1786 parse_filter_file() splits a `:C` file at C
// `isspace`; U+00A0 is not one, so `foo\u{a0}bar` is one pattern.
#[test]
fn cvs_dir_merge_splits_on_c_isspace_only() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".cvsignore"), "foo\u{a0}bar one\x0btwo").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".cvsignore").with_cvs_mode(true));

    let guard = chain.enter_directory(dir.path()).unwrap();

    assert!(!chain.allows(Path::new("foo\u{a0}bar"), false));
    assert!(chain.allows(Path::new("foo"), false));
    assert!(chain.allows(Path::new("bar"), false));
    assert!(!chain.allows(Path::new("one"), false));
    assert!(!chain.allows(Path::new("two"), false));

    chain.leave_directory(guard);
}

/// upstream: exclude.c:1478-1481 parse_rule_tok - under --delete-excluded,
/// tokens expanded from a `:C .cvsignore` per-directory merge acquire the
/// implicit FILTRULE_SENDER_SIDE flag. The receiver's delete-pass then
/// observes `applies_to_receiver=false`, so the receiver-side rule
/// no longer fires and the delete-pass proceeds (file is deleted).
#[test]
fn cvs_dir_merge_expands_to_sender_side_under_delete_excluded() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".cvsignore"), "*.junk *.bak").unwrap();

    let config = DirMergeConfig::new(".cvsignore").with_cvs_mode(true);
    let mut chain = FilterChain::empty().with_delete_excluded(true);
    chain.add_merge_config(config);

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);
    assert!(chain.delete_excluded());

    // Sender-side traversal still excludes these patterns from transfer,
    // matching upstream's `parse_rule_tok` OR'ing on FILTRULE_SENDER_SIDE.
    assert!(!chain.allows(Path::new("file.junk"), false));
    assert!(!chain.allows(Path::new("file.bak"), false));

    // Receiver-side deletion is no longer blocked because the rule lost
    // its applies_to_receiver bit; without the implicit flip the rule
    // would have matched on the receiver side and skipped deletion.
    assert!(
        chain.allows_deletion(Path::new("file.junk"), false),
        "merge-expanded rule must not block receiver deletion under delete-excluded"
    );
    assert!(
        chain.allows_deletion(Path::new("file.bak"), false),
        "merge-expanded rule must not block receiver deletion under delete-excluded"
    );

    chain.leave_directory(guard);
}

/// Without --delete-excluded the implicit flip must NOT fire, so the
/// expanded exclude rules continue to apply to both sides exactly as
/// upstream's `add_rule()` leaves them in the default case. The receiver
/// then matches the rule and skips deletion (default behaviour).
#[test]
fn cvs_dir_merge_preserves_both_sides_without_delete_excluded() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".cvsignore"), "*.junk").unwrap();

    let config = DirMergeConfig::new(".cvsignore").with_cvs_mode(true);
    let mut chain = FilterChain::empty();
    chain.add_merge_config(config);
    assert!(!chain.delete_excluded());

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    // Both sides still see the exclude when --delete-excluded is off.
    assert!(!chain.allows(Path::new("file.junk"), false));
    assert!(!chain.allows_deletion(Path::new("file.junk"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1433-1437, 1786 - a `:w` dir-merge (FILTRULE_WORD_SPLIT)
// tokenises its merge file on any whitespace and parses each token as its own
// rule. With the `_` separator standing in for the space between a rule's
// prefix and its pattern, `-_*.log -_*.tmp -_*.bak` on one line becomes three
// separate excludes. Without word-split the whole line is one malformed rule
// and none of the three patterns take effect (the remote-sender bug this
// guards against).
#[test]
fn dir_merge_word_split_parses_whitespace_separated_rules() {
    let dir = test_support::create_tempdir();
    // Tab and space mixed, and split across two lines, to prove any whitespace
    // acts as a token boundary (upstream isspace()).
    fs::write(dir.path().join(".filt"), "-_*.log\t-_*.tmp -_*.bak\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".filt").with_word_split(true));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    assert!(!chain.allows(Path::new("a.log"), false));
    assert!(!chain.allows(Path::new("b.tmp"), false));
    assert!(!chain.allows(Path::new("c.bak"), false));
    assert!(chain.allows(Path::new("keep.dat"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1273-1275, 1786 - `:w-` combines FILTRULE_WORD_SPLIT with
// FILTRULE_NO_PREFIXES: the file is tokenised on whitespace and each token is a
// literal exclude pattern (no `-`/`+` prefix). `*.log *.tmp *.bak` becomes three
// literal excludes.
#[test]
fn dir_merge_word_split_no_prefixes_literal_excludes() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".filt"), "*.log\t*.tmp *.bak\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(
        DirMergeConfig::new(".filt")
            .with_word_split(true)
            .with_no_prefixes(true, false),
    );

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);

    assert!(!chain.allows(Path::new("a.log"), false));
    assert!(!chain.allows(Path::new("b.tmp"), false));
    assert!(!chain.allows(Path::new("c.bak"), false));
    assert!(chain.allows(Path::new("keep.dat"), false));

    chain.leave_directory(guard);
}

// upstream: exclude.c:1041-1044 rule_matches() anchored match - a leading-`/`
// exclude anchors to the transfer root and must NOT match the same basename
// nested in a subdirectory. This mirrors the remote-sender path where the rule
// arrives over the wire and is compiled into the chain's global set.
#[test]
fn anchored_root_exclude_does_not_match_nested_basename() {
    let global = FilterSet::from_rules([FilterRule::exclude("/drop.txt")]).unwrap();
    let chain = FilterChain::new(global);

    // Top-level `drop.txt` is excluded.
    assert!(!chain.allows(Path::new("drop.txt"), false));
    // Nested `sub/drop.txt` is NOT excluded by the anchored rule.
    assert!(chain.allows(Path::new("sub/drop.txt"), false));
    assert!(chain.allows(Path::new("keep.txt"), false));
}

// upstream: exclude.c:1542-1551 parse_filter_str() - a `!` (FILTRULE_CLEAR_LIST)
// in a per-directory merge file runs `pop_filter_list(listp)` and THEN sets
// `listp->head = NULL`, so it drops the mergelist's INHERITED ancestor rules,
// not just the current directory's own section. Here a parent `.rsync-filter`
// excludes `secret.txt`; a child `.rsync-filter` clears the list with `!` and
// re-includes `secret.txt`. On the protocol FilterChain path the inherited
// parent exclude must be gone so the file transfers - matching the engine
// local-copy path (context_impl/transfer.rs, which clears `layers[index]` on a
// `clear_inherited` directive). The two oc paths must agree on this outcome.
#[test]
fn dir_merge_bang_clears_inherited_ancestor_rules() {
    let root = test_support::create_tempdir();
    let parent = root.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join(".rsync-filter"), "- secret.txt\n").unwrap();

    let child = parent.join("child");
    fs::create_dir(&child).unwrap();
    // `!` clears the inherited parent exclude; `+ secret.txt` re-includes it.
    fs::write(child.join(".rsync-filter"), "!\n+ secret.txt\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let parent_guard = chain.enter_directory(&parent).unwrap();
    // In the parent, the inherited exclude applies.
    assert!(
        !chain.allows(Path::new("secret.txt"), false),
        "parent .rsync-filter must exclude secret.txt",
    );

    let child_guard = chain.enter_directory(&child).unwrap();
    // In the child, `!` cleared the inherited parent exclude, so the child's
    // `+ secret.txt` (and the absence of any surviving exclude) lets it through.
    assert!(
        chain.allows(Path::new("secret.txt"), false),
        "child `!` must clear the inherited parent exclude so secret.txt transfers",
    );

    chain.leave_directory(child_guard);
    chain.leave_directory(parent_guard);
}

// upstream: exclude.c:pop_local_filters() - leaving a directory restores the
// pre-descent mergelist, so a `!` in one child must NOT permanently destroy the
// parent's inherited rules for a SIBLING child that has no clear. This guards
// against over-broadening the clear (it is scoped to the clearing directory and
// its descendants only).
#[test]
fn dir_merge_bang_clear_is_restored_for_sibling() {
    let root = test_support::create_tempdir();
    let parent = root.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join(".rsync-filter"), "- secret.txt\n").unwrap();

    // clearing_child clears the inherited exclude with a lone `!`.
    let clearing = parent.join("clearing");
    fs::create_dir(&clearing).unwrap();
    fs::write(clearing.join(".rsync-filter"), "!\n").unwrap();

    // plain_child has no .rsync-filter and must still see the parent exclude.
    let plain = parent.join("plain");
    fs::create_dir(&plain).unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));

    let parent_guard = chain.enter_directory(&parent).unwrap();

    let clearing_guard = chain.enter_directory(&clearing).unwrap();
    assert!(
        chain.allows(Path::new("secret.txt"), false),
        "lone `!` in clearing child must drop the inherited parent exclude",
    );
    chain.leave_directory(clearing_guard);

    // Sibling with no clear: the parent exclude must be back in force.
    let plain_guard = chain.enter_directory(&plain).unwrap();
    assert!(
        !chain.allows(Path::new("secret.txt"), false),
        "sibling child without `!` must still inherit the parent exclude",
    );
    chain.leave_directory(plain_guard);

    // Back in the parent proper, the exclude also still applies.
    assert!(!chain.allows(Path::new("secret.txt"), false));
    chain.leave_directory(parent_guard);
}

// A `!` in one per-directory mergelist must NOT clear a DIFFERENT mergelist's
// inherited rules. upstream: exclude.c:pop_filter_list() operates on a single
// `listp`, so `!` in `.rsync-filter` leaves a separate `.cvsignore`-style list
// untouched. Encodes the precise (per-config) scope of the clear.
#[test]
fn dir_merge_bang_only_clears_its_own_mergelist() {
    let root = test_support::create_tempdir();
    let parent = root.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join(".rsync-filter"), "- from_rf.txt\n").unwrap();
    fs::write(parent.join(".extra-filter"), "- from_extra.txt\n").unwrap();

    let child = parent.join("child");
    fs::create_dir(&child).unwrap();
    // `!` in .rsync-filter clears only the .rsync-filter mergelist.
    fs::write(child.join(".rsync-filter"), "!\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rsync-filter"));
    chain.add_merge_config(DirMergeConfig::new(".extra-filter"));

    let parent_guard = chain.enter_directory(&parent).unwrap();
    let child_guard = chain.enter_directory(&child).unwrap();
    // The .rsync-filter exclude is cleared...
    assert!(
        chain.allows(Path::new("from_rf.txt"), false),
        "`!` in .rsync-filter must clear its own inherited exclude",
    );
    // ...but the separate .extra-filter mergelist is untouched.
    assert!(
        !chain.allows(Path::new("from_extra.txt"), false),
        "`!` in .rsync-filter must NOT clear the separate .extra-filter list",
    );
    chain.leave_directory(child_guard);
    chain.leave_directory(parent_guard);
}

/// A merge file the daemon filter list hides is treated as NON-EXISTENT: its
/// rules are never read, so they can hide nothing.
///
/// upstream: exclude.c:1654-1680 - parse_filter_file() checks the merge
/// file's module-relative name against `daemon_filter_list` before the open
/// and returns silently on a hit. MEASURED against a real rsync 3.5.1 daemon
/// (module `filter = - .rules dir-merge .rules`, `.rules` holding `- bait`):
/// `bait` is SERVED, because the daemon's own exclude keeps the merge file
/// from being read. Reading the file and hiding `bait` is the divergence this
/// gate closes.
#[test]
fn daemon_gate_treats_hidden_merge_file_as_missing() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rules"), "- bait\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rules"));
    chain.set_daemon_filter_gate(FilterSet::from_rules([FilterRule::exclude(".rules")]).unwrap());

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(
        guard.pushed_count(),
        0,
        "a gated merge file must push no scope"
    );
    assert!(
        chain.allows(Path::new("bait"), false),
        "rules from an unread merge file must hide nothing"
    );
    chain.leave_directory(guard);
}

/// NON-VACUITY COMPANION: the identical fixture without the gate reads the
/// file and hides `bait`, so the test above passes because of the gate and not
/// because the fixture was inert.
#[test]
fn without_a_daemon_gate_the_merge_file_is_read() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".rules"), "- bait\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rules"));

    let guard = chain.enter_directory(dir.path()).unwrap();
    assert!(!chain.allows(Path::new("bait"), false));
    chain.leave_directory(guard);
}

/// The gate matches the merge file's TRANSFER-RELATIVE path, so an anchored
/// daemon rule hides one directory's copy while a sibling's stays readable.
///
/// upstream: exclude.c:1655-1663 - the checked name is `dirbuf` + pattern with
/// the module dir stripped, i.e. the module-relative spelling the daemon's own
/// anchored rules are written against.
#[test]
fn daemon_gate_matches_the_transfer_relative_merge_path() {
    let root = test_support::create_tempdir();
    let sub = root.path().join("sub");
    let other = root.path().join("other");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(sub.join(".rules"), "- bait\n").unwrap();
    fs::write(other.join(".rules"), "- bait\n").unwrap();

    let mut chain = FilterChain::empty();
    chain.set_transfer_root(root.path());
    chain.add_merge_config(DirMergeConfig::new(".rules"));
    chain.set_daemon_filter_gate(
        FilterSet::from_rules([FilterRule::exclude("/sub/.rules")]).unwrap(),
    );

    let sub_guard = chain.enter_directory(&sub).unwrap();
    assert!(
        chain.allows(Path::new("sub/bait"), false),
        "the anchored daemon rule must gate sub's merge file"
    );
    chain.leave_directory(sub_guard);

    let other_guard = chain.enter_directory(&other).unwrap();
    assert!(
        !chain.allows(Path::new("other/bait"), false),
        "a sibling directory's merge file must still be read"
    );
    chain.leave_directory(other_guard);
}

/// With the module root recorded, the gate judges a merge file by its
/// MODULE-relative path even when the transfer is rooted in a module
/// subdirectory, so an anchored daemon rule written against the module still
/// matches.
///
/// upstream: exclude.c:1655-1662 - `dir = line + module_dirlen` strips the
/// module directory, not the transfer root, before `check_filter()`.
#[test]
fn daemon_gate_root_matches_the_module_relative_merge_path() {
    let module = test_support::create_tempdir();
    let target = module.path().join("sub");
    fs::create_dir(&target).unwrap();
    fs::write(target.join(".rules"), "- bait\n").unwrap();
    let gate = || FilterSet::from_rules([FilterRule::exclude("/sub/.rules")]).unwrap();

    let mut chain = FilterChain::empty();
    chain.set_transfer_root(&target);
    chain.add_merge_config(DirMergeConfig::new(".rules"));
    chain.set_daemon_filter_gate(gate());
    chain.set_daemon_gate_root(module.path());
    let guard = chain.enter_directory(&target).unwrap();
    assert!(
        chain.allows(Path::new("bait"), false),
        "the module-anchored rule must gate sub/.rules when the transfer is rooted at sub"
    );
    chain.leave_directory(guard);

    // NON-VACUITY: without the module root the same chain judges `.rules`
    // transfer-relative, the anchored rule misses, and the file is read.
    let mut ungated = FilterChain::empty();
    ungated.set_transfer_root(&target);
    ungated.add_merge_config(DirMergeConfig::new(".rules"));
    ungated.set_daemon_filter_gate(gate());
    let guard = ungated.enter_directory(&target).unwrap();
    assert!(!ungated.allows(Path::new("bait"), false));
    ungated.leave_directory(guard);
}

/// A pulled operand is judged by the daemon module's rules on its
/// module-relative name, and under `--relative` by each parent directory too.
///
/// upstream: flist.c:3030-3032 - `is_excluded(fbuf, .., SERVER_FILTERS)` and
/// `relative_paths && path_is_daemon_excluded(fbuf, 1)` (flist.c:575-595).
#[test]
fn daemon_hides_operand_matches_the_module_relative_name() {
    let module = test_support::create_tempdir();
    let root = module.path();
    let mut chain = FilterChain::empty();
    assert!(
        !chain.daemon_hides_operand(&root.join("a1"), false, false),
        "no daemon gate hides nothing"
    );

    chain.set_daemon_filter_gate(
        FilterSet::from_rules([
            FilterRule::exclude("/a1"),
            FilterRule::exclude("/d"),
            FilterRule::exclude("/s/x"),
        ])
        .unwrap(),
    );
    assert!(
        !chain.daemon_hides_operand(&root.join("a1"), false, false),
        "without the module root the operand cannot be placed in the module"
    );

    chain.set_daemon_gate_root(root);
    assert!(chain.daemon_hides_operand(&root.join("a1"), false, false));
    assert!(!chain.daemon_hides_operand(&root.join("keep"), false, false));
    assert!(
        !chain.daemon_hides_operand(&root.join("x/a1"), false, false),
        "an anchored rule names only the module root's a1"
    );
    assert!(chain.daemon_hides_operand(&root.join("d"), true, false));
    assert!(
        !chain.daemon_hides_operand(root, true, false),
        "the module root itself is never hidden"
    );
    assert!(
        !chain.daemon_hides_operand(&root.join("d/x"), false, false),
        "without --relative only the operand's own name is checked"
    );
    assert!(
        chain.daemon_hides_operand(&root.join("d/x"), false, true),
        "under --relative a hidden parent hides the operand"
    );
    for spelling in ["d//x", "d/./x", "./d/x", "d/x/"] {
        assert!(
            chain.daemon_hides_operand(&root.join(spelling), false, true),
            "`{spelling}` names the same hidden entry"
        );
    }
    // No rule hides `s`, so only the operand's own name can be refused here.
    for spelling in ["s//x", "s/./x", "./s/x", "s/x/"] {
        assert!(
            chain.daemon_hides_operand(&root.join(spelling), false, false),
            "`{spelling}` names the entry the rule `/s/x` hides"
        );
    }
}

/// Every spelling of a hidden name is hidden, below an absolute module root and
/// below `.`, and the answers kept from the previous name never change the
/// answer for the next one, in whatever order the names come.
#[test]
fn daemon_hides_operand_judges_each_name_by_itself() {
    // The name, whether it is hidden as a file, and whether as a directory.
    let names = [
        ("a", false, false),
        ("a/c", false, true),
        ("a/c/d", true, true),
        ("a/c/d/f", true, true),
        ("a/c2", true, true),
        ("a/c2/d/f", true, true),
        ("a/c3/d/f", false, false),
        ("a//c/d", true, true),
        ("a/./c/d", true, true),
        ("a/./x/d", false, false),
        ("./a/c", false, true),
        ("./a/c/d", true, true),
        ("././a/c2", true, true),
        ("b", false, false),
        ("b/hid", false, false),
        ("b/hid/d/f", false, false),
        ("./b/hid/d", false, false),
        ("b/c/d/f", false, false),
        ("c/hid/d", true, true),
        ("c/d/hid", true, true),
        ("c/d/x", false, false),
        ("hid", true, true),
        ("hid/c", true, true),
        ("./hid", true, true),
        (".", false, false),
        ("./", false, false),
    ];
    for root in [Path::new("/m"), Path::new(".")] {
        let mut fresh = FilterChain::empty();
        fresh.set_daemon_filter_gate(
            FilterSet::from_rules([
                FilterRule::include("/b/hid"),
                FilterRule::exclude("hid"),
                FilterRule::exclude("/a/c/"),
                FilterRule::exclude("/a/c2"),
            ])
            .unwrap(),
        );
        fresh.set_daemon_gate_root(root);
        for first in names {
            for second in names {
                let mut chain = fresh.clone();
                for (name, as_file, as_dir) in [first, second, first] {
                    for path in [root.join(name), PathBuf::from(name)] {
                        let context = format!("{path:?} below {root:?}, {first:?}, {second:?}");
                        let operand = chain.daemon_hides_operand(&path, false, true);
                        assert_eq!(operand, as_file, "as a file: {context}");
                        let operand = chain.daemon_hides_operand(&path, true, true);
                        assert_eq!(operand, as_dir, "as a directory: {context}");
                        assert_eq!(chain.daemon_hides_dir(&path), as_dir, "{context}");
                    }
                }
            }
        }
    }
}

/// New rules, or another module root, are asked anew.
#[test]
fn daemon_hides_dir_forgets_its_answers_with_the_rules() {
    let gate = |pattern: &str| FilterSet::from_rules([FilterRule::exclude(pattern)]).unwrap();
    let mut chain = FilterChain::empty();
    chain.set_daemon_gate_root("/m");
    chain.set_daemon_filter_gate(gate("/a/b"));
    assert!(chain.daemon_hides_dir(Path::new("/m/a/b/c")));
    chain.set_daemon_filter_gate(gate("/other"));
    assert!(!chain.daemon_hides_dir(Path::new("/m/a/b/c")));
    chain.set_daemon_filter_gate(gate("/b"));
    assert!(!chain.daemon_hides_dir(Path::new("/m/a/b/c")));
    chain.set_daemon_gate_root("/m/a");
    assert!(chain.daemon_hides_dir(Path::new("/m/a/b/c")));
    assert!(
        !chain.daemon_hides_dir(Path::new("/b/c")),
        "outside the module"
    );
    assert!(!chain.daemon_hides_operand(Path::new("/b"), true, true));
}

/// #226: a rule that names a side inside a `:s`/`:r` file is upstream's
/// `filter_rule_err` (exclude.c:1447-1456), never silently given the file's
/// side; the error names the file's line, not its text (exclude.c:133-137).
#[test]
fn filter_chain_sided_merge_file_refuses_a_sided_rule() {
    for (modifier, line) in [
        ("s", "-r foo"),
        ("r", "S foo"),
        ("s", "hide foo"),
        ("r", ":s .g"),
    ] {
        let dir = test_support::create_tempdir();
        fs::write(dir.path().join(".f"), format!("- ok\n{line}\n")).unwrap();
        let config = DirMergeConfig::new(".f");
        let config = if modifier == "s" {
            config.with_sender_only(true)
        } else {
            config.with_receiver_only(true)
        };
        let mut chain = FilterChain::empty();
        chain.add_merge_config(config);

        let error = chain
            .enter_directory(dir.path())
            .expect_err(line)
            .to_string();
        assert!(
            error.contains("specified-side merge file contains specified-side filter: <rule from ")
                && error.contains("line 2>")
                && !error.contains(line),
            "{line}: {error}"
        );
    }
}

/// Non-vacuity for the refusal above: a rule without a side takes the file's.
#[test]
fn filter_chain_sided_merge_file_gives_unsided_rules_its_side() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".f"), "- foo\n").unwrap();
    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".f").with_sender_only(true));
    let guard = chain.enter_directory(dir.path()).unwrap();
    assert_eq!(guard.pushed_count(), 1);
    chain.leave_directory(guard);
}

/// Going on without the rules of a FIFO would let `--delete` remove what they
/// protect, and waiting for a writer would block the run.
#[cfg(unix)]
#[test]
fn a_fifo_under_a_merge_files_name_stops_the_run() {
    let dir = test_support::create_tempdir();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join(".more"), "- secret\n").unwrap();
    fast_io::mkfifo(&sub.join(".rules"), 0o600_u32).unwrap();

    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".rules"));
    chain.add_merge_config(DirMergeConfig::new(".more"));
    let error = chain
        .reload_for_directory(dir.path(), Path::new("sub"))
        .expect_err("a FIFO has no rules to go by");
    let stop = crate::PerDirMergeStop::of(&error).expect("names the file");
    assert_eq!(
        stop.to_string(),
        format!(
            "failed to open exclude file {}/.rules: it is a FIFO",
            sub.display()
        )
    );
}

/// The rules of a file that opens and cannot be read may protect what `--delete`
/// is about to remove. A file that the contents of another one named is not
/// shown: whoever wrote that one could learn what exists where.
///
/// upstream: exclude.c parse_filter_file() - the lines after `ferror()`.
#[cfg(unix)]
#[test]
fn a_merge_file_that_cannot_be_read_stops_the_run() {
    let dir = test_support::create_tempdir();
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(sub.join(".unread")).unwrap();
    std::fs::write(sub.join(".names"), ": .unread\n").unwrap();
    // Registers `.unread` ahead of the directory that holds it.
    std::fs::write(dir.path().join(".names-above"), ": .unread\n").unwrap();

    let error = std::io::Error::from_raw_os_error(fast_io::errno::EISDIR);
    let shown = format!(
        "failed to read filter file {}/.unread: {}",
        sub.display(),
        logging::upstream_errno_text(&error)
    );
    let withheld = "failed to read filter file <rule from a file read earlier>";
    for (name, line) in [
        (".unread", shown.as_str()),
        (".names", withheld),
        (".names-above", withheld),
    ] {
        let mut chain = FilterChain::empty();
        chain.add_merge_config(DirMergeConfig::new(name));
        let error = chain
            .reload_for_directory(dir.path(), Path::new("sub"))
            .expect_err(name);
        let stop = crate::PerDirMergeStop::of(&error).expect(name);
        assert_eq!(stop.to_string(), line, "{name}");
    }
}

/// A `-C` rule in a merge file stands for `$HOME/.cvsignore` too. The receiving
/// side goes on after a rule it cannot parse, so this must reach it as a stop.
///
/// upstream: exclude.c get_cvs_excludes().
#[test]
fn a_cvs_rule_whose_list_cannot_be_read_stops_the_run() {
    let dir = test_support::create_tempdir();
    fs::write(dir.path().join(".lines"), "- a\n-C\n").unwrap();
    fs::write(dir.path().join(".words"), "-_a -C\n").unwrap();
    let error = std::io::Error::other("disk");
    let name = Path::new("/home/.cvsignore");
    let unread = crate::PerDirMergeStop::unread(name, &error, crate::RuleSource::Argument);

    for config in [
        DirMergeConfig::new(".lines"),
        DirMergeConfig::new(".words").with_word_split(true),
    ] {
        let session = crate::CvsSession::unread(unread.clone());
        let mut chain = FilterChain::empty().with_cvs_session(session);
        chain.add_merge_config(config);
        let error = chain
            .reload_for_directory(dir.path(), Path::new(""))
            .expect_err("the list is unknown");
        let stop = crate::PerDirMergeStop::of(&error).expect("a stop");
        assert_eq!(stop.to_string(), unread.to_string());
    }
}

/// upstream: exclude.c:1721-1740 - what cannot be opened adds no rules, and the
/// directory's other merge files still count.
#[cfg(unix)]
#[test]
fn a_socket_or_a_missing_merge_file_adds_no_rules() {
    let dir = test_support::create_tempdir();
    std::fs::create_dir(dir.path().join(".dir")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(dir.path().join(".socket")).unwrap();
    std::fs::write(dir.path().join(".more"), "- secret\n").unwrap();

    let mut chain = FilterChain::empty();
    for name in [
        ".socket",
        ".dir/below-nothing",
        ".more/below-a-file",
        ".more",
    ] {
        chain.add_merge_config(DirMergeConfig::new(name));
    }
    let _guard = chain.enter_directory(dir.path()).unwrap();
    assert!(!chain.allows(Path::new("secret"), false));
}

/// An absolute-path rule is matched under the directory as it was named, not
/// as its symlinks resolve; `..` is collapsed in the text (util1.c:1520-1530,
/// :1604, exclude.c:1022-1027).
#[cfg(unix)]
#[test]
fn absolute_rule_matches_the_directory_as_it_was_named() {
    let temp = test_support::create_tempdir();
    let module = temp.path().join("m");
    fs::create_dir_all(module.join("s")).unwrap();
    std::os::unix::fs::symlink("s", module.join("alias")).unwrap();
    std::os::unix::fs::symlink("m", temp.path().join("ml")).unwrap();
    for root in [&module, &temp.path().join("ml")] {
        for (dir, named) in [
            ("s", "s"),
            ("alias", "alias"),
            (".//alias/", "alias"),
            ("alias/../s", "s"),
            ("s/../alias", "alias"),
        ] {
            for rule in ["s", "alias"] {
                let hidden = |pattern: String, in_module: bool| {
                    let rules = [FilterRule::exclude(pattern).with_abs_path(true)];
                    let mut chain = FilterChain::new(FilterSet::from_rules(rules).unwrap());
                    if in_module {
                        chain.set_module_root(root);
                    }
                    chain.set_transfer_root(root.join(dir));
                    !chain.allows(Path::new("x"), false)
                };
                let label = format!("rule for {rule}/x in {root:?} from {dir}");
                assert_eq!(hidden(format!("/{rule}/x"), true), rule == named, "{label}");
                let absolute = format!("{}/{rule}/x", root.display());
                assert_eq!(hidden(absolute, false), rule == named, "client {label}");
            }
        }
    }
}
