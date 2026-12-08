use super::*;

/// A merge named inside a merge file resolves from the base directory, not the
/// naming file's directory: parse_merge_name() joins it onto the still-empty
/// `dirbuf` (exclude.c:696-745). A name with no slash at all is returned
/// unchanged (exclude.c:704-715) and opens from the cwd, so the outer name
/// carries one.
#[test]
fn apply_merge_directive_resolves_relative_paths() {
    let temp = test_support::create_tempdir();
    let outer = temp.path().join("outer.rules");
    let subdir = temp.path().join("nested");
    std::fs::create_dir(&subdir).expect("create nested dir");
    let child = subdir.join("child.rules");
    let grand = subdir.join("grand.rules");

    std::fs::write(&outer, b"+ outer\nmerge nested/child.rules\n").expect("write outer");
    std::fs::write(&child, b"+ child\nmerge nested/grand.rules\n").expect("write child");
    std::fs::write(&grand, b"+ grand\n").expect("write grand");

    let mut rules = Vec::new();
    let mut visited = Vec::new();
    let directive = MergeDirective::new(OsString::from("./outer.rules"), None)
        .with_options(DirMergeOptions::default().allow_list_clearing(true));
    super::apply_merge_directive(
        directive,
        temp.path(),
        &mut rules,
        &mut visited,
        filters::RuleSource::Argument,
        &filters::CvsSession::default(),
    )
    .expect("merge succeeds");

    assert!(visited.is_empty());
    let patterns: Vec<_> = rules.iter().map(|rule| rule.pattern().to_owned()).collect();
    assert_eq!(patterns, vec!["outer", "child", "grand"]);
}

#[test]
fn apply_merge_directive_respects_forced_include() {
    let temp = test_support::create_tempdir();
    let path = temp.path().join("filters.rules");
    std::fs::write(&path, b"alpha\n!\nbeta\n").expect("write filters");

    let mut rules = vec![FilterRuleSpec::exclude("existing".to_owned())];
    let mut visited = Vec::new();
    let directive = MergeDirective::new(path.into_os_string(), Some(FilterRuleKind::Include))
        .with_options(
            DirMergeOptions::default()
                .with_enforced_kind(Some(DirMergeEnforcedKind::Include))
                .allow_list_clearing(true),
        );
    super::apply_merge_directive(
        directive,
        temp.path(),
        &mut rules,
        &mut visited,
        filters::RuleSource::Argument,
        &filters::CvsSession::default(),
    )
    .expect("merge succeeds");

    assert!(visited.is_empty());
    // upstream: exclude.c:1542-1551 - a clear inside a merge file runs
    // `pop_filter_list(listp); listp->head = NULL` on the list the file is
    // parsed into, so the "existing" rule ahead of it goes too.
    let patterns: Vec<_> = rules.iter().map(|rule| rule.pattern().to_owned()).collect();
    assert_eq!(patterns, vec!["beta"]);
}

/// Patterns a merge file with `options` adds after an earlier `existing`
/// exclude.
fn merged_patterns(body: &[u8], options: DirMergeOptions) -> Vec<String> {
    let temp = test_support::create_tempdir();
    let path = temp.path().join("filters.rules");
    std::fs::write(&path, body).expect("write filters");

    let mut rules = vec![FilterRuleSpec::exclude("existing".to_owned())];
    let mut visited = Vec::new();
    let directive = MergeDirective::new(path.into_os_string(), None).with_options(options);
    super::apply_merge_directive(
        directive,
        temp.path(),
        &mut rules,
        &mut visited,
        filters::RuleSource::Argument,
        &filters::CvsSession::default(),
    )
    .expect("merge succeeds");
    assert!(visited.is_empty());
    rules.iter().map(|rule| rule.pattern().to_owned()).collect()
}

/// upstream: exclude.c:1772 parse_filter_file() splits a word-split file at C
/// `isspace`; U+00A0 is not one, so `foo\u{a0}bar` stays one pattern while a
/// vertical tab separates.
#[test]
fn apply_word_split_merge_splits_on_c_isspace_only() {
    let options = DirMergeOptions::default()
        .with_enforced_kind(Some(DirMergeEnforcedKind::Exclude))
        .use_whitespace()
        .allow_comments(false);
    assert_eq!(
        merged_patterns("foo\u{a0}bar one\x0btwo".as_bytes(), options),
        vec!["existing", "foo\u{a0}bar", "one", "two"]
    );
}
