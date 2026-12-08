#[test]
fn execute_respects_exclude_filter() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");
    fs::write(source.join("keep.txt"), b"keep").expect("write keep");
    fs::write(source.join("skip.tmp"), b"skip").expect("write skip");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let filters =
        FilterSet::from_rules([filters::FilterRule::exclude("*.tmp")]).expect("compile filters");
    let options = LocalCopyOptions::default().filters(Some(filters));

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let target_root = dest.join("source");
    assert!(target_root.join("keep.txt").exists());
    assert!(!target_root.join("skip.tmp").exists());
    assert!(summary.files_copied() >= 1);
}

#[test]
fn execute_prunes_empty_directories_when_enabled() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest_without_prune = temp.path().join("dest_without_prune");
    let dest_with_prune = temp.path().join("dest_with_prune");

    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(source.join("empty")).expect("create empty dir");
    fs::write(source.join("keep.txt"), b"payload").expect("write keep");
    fs::write(source.join("empty").join("skip.tmp"), b"skip").expect("write skip");

    fs::create_dir_all(&dest_without_prune).expect("create dest");
    fs::create_dir_all(&dest_with_prune).expect("create dest");

    let operands_without = vec![
        source.clone().into_os_string(),
        dest_without_prune.clone().into_os_string(),
    ];
    let plan_without = LocalCopyPlan::from_operands(&operands_without).expect("plan");
    let filters_without =
        FilterSet::from_rules([filters::FilterRule::exclude("*.tmp")]).expect("compile filters");
    let options_without = LocalCopyOptions::default().filters(Some(filters_without));
    let summary_without = plan_without
        .execute_with_options(LocalCopyExecution::Apply, options_without)
        .expect("copy succeeds");

    let operands_with = vec![
        source.into_os_string(),
        dest_with_prune.clone().into_os_string(),
    ];
    let plan_with = LocalCopyPlan::from_operands(&operands_with).expect("plan");
    let filters_with =
        FilterSet::from_rules([filters::FilterRule::exclude("*.tmp")]).expect("compile filters");
    let options_with = LocalCopyOptions::default()
        .filters(Some(filters_with))
        .prune_empty_dirs(true);
    let summary_with = plan_with
        .execute_with_options(LocalCopyExecution::Apply, options_with)
        .expect("copy succeeds");

    let target_without = dest_without_prune.join("source");
    let target_with = dest_with_prune.join("source");

    assert!(target_without.join("keep.txt").exists());
    assert!(target_with.join("keep.txt").exists());
    assert!(target_without.join("empty").is_dir());
    assert!(!target_with.join("empty").exists());
    assert!(summary_with.directories_created() < summary_without.directories_created());
}

#[test]
fn execute_prunes_empty_directories_with_size_filters() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let destination_root = temp.path().join("dest");
    let nested = source_root.join("nested");

    fs::create_dir_all(&nested).expect("create nested source");
    fs::create_dir_all(&destination_root).expect("create destination root");
    fs::write(nested.join("tiny.bin"), b"x").expect("write small file");

    let operands = vec![
        source_root.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .min_file_size(Some(10))
        .prune_empty_dirs(true);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // When prune_empty_dirs is enabled and all files are below min_file_size,
    // the directories should be pruned because no files were actually kept.
    // This matches upstream rsync behavior: --prune-empty-dirs removes
    // directories that end up empty after size-based filtering.
    let target_root = destination_root.join("source");
    assert!(
        !target_root.join("nested").exists(),
        "nested dir should be pruned (all files below min-size)"
    );
    assert!(!target_root.join("nested").join("tiny.bin").exists());
    assert_eq!(summary.files_copied(), 0);
}

#[test]
fn execute_respects_include_filter_override() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");
    fs::write(source.join("keep.tmp"), b"keep").expect("write keep");
    fs::write(source.join("skip.tmp"), b"skip").expect("write skip");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // With first-match-wins, specific include must come before general exclude
    let filters = FilterSet::from_rules([
        filters::FilterRule::include("keep.tmp"),
        filters::FilterRule::exclude("*.tmp"),
    ])
    .expect("compile filters");
    let options = LocalCopyOptions::default().filters(Some(filters));

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let target_root = dest.join("source");
    assert!(target_root.join("keep.tmp").exists());
    assert!(!target_root.join("skip.tmp").exists());
    assert!(summary.files_copied() >= 1);
}

/// upstream 3.5.1 has no `exclude-if-present` rule: `parse_rule_tok` reaches
/// the `case 'e':` arm, `RULE_STRCMP(s, "exclude")` fails on the trailing `-`
/// and the line falls to `filter_rule_err("Unknown filter rule")`
/// (exclude.c:1297-1299, 1362-1363), which exits RERR_SYNTAX. A merge file
/// holding one must therefore refuse the run rather than exclude anything.
#[test]
fn dir_merge_exclude_if_present_line_is_an_unknown_rule() {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join(".rsync-filter");
    fs::write(&filter, b"exclude-if-present=.git\n").expect("write filter");

    let mut visited = Vec::new();
    let error = match load_dir_merge_rules_recursive(
        &filter,
        &DirMergeOptions::default(),
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    ) {
        Ok(_) => panic!("exclude-if-present must not parse as a rule"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("Unknown filter rule"),
        "unexpected error: {error}"
    );
}

#[test]
fn filter_program_clear_discards_previous_rules() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let destination_root = temp.path().join("dest");
    fs::create_dir_all(&source_root).expect("create source");
    fs::create_dir_all(&destination_root).expect("create dest");

    fs::write(source_root.join("keep.txt"), b"keep").expect("write keep");
    fs::write(source_root.join("skip.tmp"), b"tmp").expect("write tmp");
    fs::write(source_root.join("skip.bak"), b"bak").expect("write bak");

    let operands = vec![
        source_root.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let program = FilterProgram::new([
        FilterProgramEntry::Rule(FilterRule::exclude("*.tmp")),
        FilterProgramEntry::Clear,
        FilterProgramEntry::Rule(FilterRule::exclude("*.bak")),
    ])
    .expect("compile filter program");

    let options = LocalCopyOptions::default().with_filter_program(Some(program));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let target_root = destination_root.join("source");
    assert!(target_root.join("keep.txt").exists());
    assert!(
        target_root.join("skip.tmp").exists(),
        "list-clearing rule should discard earlier excludes"
    );
    assert!(!target_root.join("skip.bak").exists());
}

#[test]
fn dir_merge_clear_keyword_discards_previous_rules() {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join("filter.rules");
    fs::write(&filter, b"- keep\nclear\n- skip\n").expect("write filter");

    let mut visited = Vec::new();
    let options = DirMergeOptions::default();
    let entries = load_dir_merge_rules_recursive(
        &filter,
        &options,
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    )
    .expect("parse filter");

    assert_eq!(entries.rules.len(), 1);
    assert!(entries.rules.iter().any(|rule| {
        rule.pattern() == b"skip" && matches!(rule.action(), filters::FilterAction::Exclude)
    }));
}

#[test]
fn dir_merge_clear_keyword_discards_rules_in_whitespace_mode() {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join("filter.rules");
    // `-_skip`, not `-skip`: in word-split mode a token cannot contain a space,
    // so `_` is the only separator available between the prefix and the pattern.
    // MEASURED against rsync 3.5.1 - `--filter='-skip'` exits 1 with
    // "invalid modifier 'k' at position 2", while `--filter='-_skip'` excludes
    // `skip`. The old fixture spelled a rule upstream rejects.
    fs::write(&filter, b"-_keep clear -_skip").expect("write filter");

    let mut visited = Vec::new();
    let options = DirMergeOptions::default().use_whitespace();
    let entries = load_dir_merge_rules_recursive(
        &filter,
        &options,
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    )
    .expect("parse filter");

    assert_eq!(entries.rules.len(), 1);
}

/// The two list-clear checks in `load_dir_merge_rules_recursive` short-circuit
/// before `parse_filter_directive_line` runs, so they carry their own copy of
/// the keyword rule and a parser-level test cannot reach them.
///
/// upstream: exclude.c:1290 - `clear` is matched with `strncmp` (:1219) under
/// the lower-case-only `case 'c':`, so `CLEAR` reaches the unknown-rule arm
/// (:1362). A merge file carries no `FILTRULE_NO_PREFIXES`, so there is no
/// bare-pattern fallback: the line is a hard error, not an exclude.
///
/// MEASURED against rsync 3.5.0, with `- keep` / `CLEAR` in a `.rsync-filter`
/// read via `-rF`:
///   `Unknown filter rule: <rule from .../.rsync-filter line 2>`
///   `rsync error: syntax or usage error (code 1) at exclude.c(136)`
#[test]
fn dir_merge_clear_keyword_is_case_sensitive_in_both_parser_modes() {
    let temp = tempdir().expect("tempdir");

    for (name, body, options) in [
        (
            "lines.rules",
            &b"- keep\nCLEAR\n"[..],
            DirMergeOptions::default(),
        ),
        (
            "words.rules",
            &b"-_keep CLEAR"[..],
            DirMergeOptions::default().use_whitespace(),
        ),
    ] {
        let filter = temp.path().join(name);
        fs::write(&filter, body).expect("write filter");
        let mut visited = Vec::new();
        match load_dir_merge_rules_recursive(
            &filter,
            &options,
            false,
            &mut visited,
            MergeFileOrigin::Argument,
            &filters::CvsSession::default(),
        ) {
            Ok(_) => panic!("{name}: an upper-case CLEAR is neither a directive nor a pattern"),
            Err(error) => assert!(
                error.to_string().contains("Unknown filter rule"),
                "unexpected error for {name}: {error}"
            ),
        }
    }
}

/// Non-vacuity companion for the test above: the same two fixtures with the
/// lower-case spelling DO clear the list, so the case test cannot pass merely
/// because the loader rejects the fixture shape.
#[test]
fn dir_merge_lower_case_clear_still_clears_in_both_parser_modes() {
    let temp = tempdir().expect("tempdir");

    for (name, body, options) in [
        (
            "lines.ok",
            &b"- keep\nclear\n"[..],
            DirMergeOptions::default(),
        ),
        (
            "words.ok",
            &b"-_keep clear"[..],
            DirMergeOptions::default().use_whitespace(),
        ),
    ] {
        let filter = temp.path().join(name);
        fs::write(&filter, body).expect("write filter");
        let mut visited = Vec::new();
        let entries = load_dir_merge_rules_recursive(
            &filter,
            &options,
            false,
            &mut visited,
            MergeFileOrigin::Argument,
            &filters::CvsSession::default(),
        )
        .unwrap_or_else(|error| panic!("{name} must parse: {error}"));
        assert!(
            entries.rules.is_empty() && entries.clear_inherited,
            "{name}: lower-case clear must discard the earlier rule"
        );
    }
}

/// Nested `dir-merge` inside a per-directory merge file should register the
/// referenced filename for lookup in each visited subdirectory, NOT load it
/// eagerly against the enclosing file's directory.
///
/// upstream: exclude.c:1573-1583 - mirrors the testsuite `exclude-lsh.test`
/// fixture where `bar/.filt` declares `dir-merge .filt2`, and the actual
/// `.filt2` exclusion rules live in subdirectories like `bar/baz/.filt2`.
#[test]
fn nested_dir_merge_registers_per_directory_rule() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let destination_root = temp.path().join("dest");
    fs::create_dir_all(&source_root).expect("create source");
    fs::create_dir_all(&destination_root).expect("create dest");

    // bar/.filt declares a nested per-directory merge. Without the fix this
    // tries to load bar/.filt2 (which does not exist) instead of registering
    // .filt2 for subdirectory lookup.
    let bar = source_root.join("bar");
    fs::create_dir_all(&bar).expect("create bar");
    fs::write(bar.join(".filt"), b"dir-merge .filt2\n").expect("write bar/.filt");

    // bar/baz holds the per-subdir filter that the dir-merge should resolve.
    let baz = bar.join("baz");
    fs::create_dir_all(&baz).expect("create baz");
    fs::write(baz.join(".filt2"), b"- *.deep\n").expect("write baz/.filt2");
    fs::write(baz.join("file5.deep"), b"filtout").expect("write file5.deep");
    fs::write(baz.join("keep.txt"), b"keep").expect("write keep");

    let operands = vec![
        source_root.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let program = FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
        PathBuf::from(".filt"),
        DirMergeOptions::default(),
    ))])
    .expect("compile filter program");

    let options = LocalCopyOptions::default().with_filter_program(Some(program));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let target_root = destination_root.join("source");
    let copied_baz = target_root.join("bar").join("baz");
    assert!(
        copied_baz.join("keep.txt").exists(),
        "unfiltered file should be copied"
    );
    assert!(
        !copied_baz.join("file5.deep").exists(),
        "nested dir-merge from bar/.filt should register .filt2 lookup in subdirectories and exclude bar/baz/file5.deep"
    );
}

/// Builds the repro tree under `root` and returns the trailing-slash
/// source operand plus the destination directory. The root `.rsync-filter`
/// (protecting `*.bak`, descending all dirs) is transferred to the destination;
/// the destination is pre-seeded with an extraneous `normal.bak` at the root and
/// `sub/x.bak` one level down, neither of which appears in the source flist.
fn seed_perdir_delete_repro(root: &Path) -> (OsString, PathBuf) {
    let source = root.join("source");
    let dest = root.join("dest");
    fs::create_dir_all(source.join("sub")).expect("create source/sub");
    fs::create_dir_all(dest.join("sub")).expect("create dest/sub");
    fs::write(source.join("keep.txt"), b"keep").expect("write keep");
    fs::write(source.join("sub/keep2.txt"), b"keep2").expect("write keep2");
    // A per-dir merge rule that protects *.bak and descends every directory.
    fs::write(source.join(".rsync-filter"), b"- *.bak\n+ */\n").expect("write .rsync-filter");
    fs::write(dest.join("normal.bak"), b"bak").expect("seed dest/normal.bak");
    fs::write(dest.join("sub/x.bak"), b"bak").expect("seed dest/sub/x.bak");

    let mut source_operand = source.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    (source_operand, dest)
}

fn perdir_delete_program() -> FilterProgram {
    FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
        PathBuf::from(".rsync-filter"),
        DirMergeOptions::default(),
    ))])
    .expect("compile filter program")
}

/// With `--delete-after`, a per-dir-merge `.rsync-filter` rule
/// protects matching destination files from deletion, and the ROOT directory's
/// rule INHERITS into subdirectories - so `sub/x.bak` survives even though only
/// the root carries a `.rsync-filter`. The destination merge files are present
/// by the time the delete pass runs, so the ancestor rule is loaded and the
/// isolated delete chain carries it down the tree. Deleting `sub/x.bak` here
/// would be silent data loss.
///
/// upstream: `rsync -avF --delete-after` keeps both `normal.bak` and
/// `sub/x.bak` (delete.c:106 push_local_filters + exclude.c:900 inherited head).
#[test]
fn perdir_merge_delete_after_inherits_into_subdirs() {
    let temp = tempdir().expect("tempdir");
    let (source_operand, dest) = seed_perdir_delete_repro(temp.path());
    let operands = vec![source_operand, dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .delete(true)
        .delete_after(true)
        .with_filter_program(Some(perdir_delete_program()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("normal.bak").exists(),
        "--delete-after: root .rsync-filter `- *.bak` must protect normal.bak",
    );
    assert!(
        dest.join("sub/x.bak").exists(),
        "--delete-after: ancestor .rsync-filter rule must inherit and protect sub/x.bak (bug #273 data loss)",
    );
    assert!(dest.join("keep.txt").exists());
    assert!(dest.join("sub/keep2.txt").exists());
}

/// With `--delete` (delete-DURING), the destination `.rsync-filter`
/// has not been written yet when the per-directory delete sweep runs (it arrives
/// with the transfer), so the isolated delete chain is empty and BOTH `.bak`
/// files are removed - matching upstream, which is why the manual recommends
/// `--delete-after` for per-dir-merge protection. Protecting them here (the old
/// behaviour, which leaked source-side rules into the during sweep) would
/// diverge from upstream.
///
/// upstream: `rsync -avF --delete` deletes both `normal.bak` and `sub/x.bak`
/// (rsync.1.md:4419 - the receiver has not merged the dir's rules yet).
#[test]
fn perdir_merge_delete_during_matches_upstream_no_protection() {
    let temp = tempdir().expect("tempdir");
    let (source_operand, dest) = seed_perdir_delete_repro(temp.path());
    let operands = vec![source_operand, dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .delete(true)
        .with_filter_program(Some(perdir_delete_program()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        !dest.join("normal.bak").exists(),
        "--delete (during): normal.bak must be deleted (dest .rsync-filter not present yet)",
    );
    assert!(
        !dest.join("sub/x.bak").exists(),
        "--delete (during): sub/x.bak must be deleted (no source-side rule leak into the during sweep)",
    );
    assert!(dest.join("keep.txt").exists());
    assert!(dest.join("sub/keep2.txt").exists());
}

/// A merge file's over-long rule must be DISCARDED, not retained.
///
/// upstream: exclude.c:1533-1538 in `parse_filter_str`'s token loop -
/// `if (pat_len >= MAXPATHLEN) { rprintf(FERROR, "discarding over-long
/// filter: %s\n", ...); free_filter(rule); continue; }`. The `continue` is the
/// substance: the rule contributes nothing and parsing exits 0.
///
/// MEASURED against the real rsync 3.5.0 binary, with a `.rsync-filter`
/// holding `- ` plus 1100 `*` and a `-aF` local copy of two files:
///   upstream: prints the diagnostic, dst gets `.rsync-filter a.txt b.txt`
///   oc before: silent, dst EMPTY, exit 0
/// A long run of `*` MATCHES EVERYTHING, so retaining the rule upstream drops
/// suppressed the entire transfer. The missing message was the visible half of
/// a data divergence, which is why this asserts on the RULE SET rather than on
/// the diagnostic text.
#[test]
fn a_merge_files_over_long_rule_is_discarded() {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join("overlong.rules");
    let pattern = "*".repeat(fast_io::path_limit::max_path_len() + 76);
    fs::write(&filter, format!("- {pattern}\n")).expect("write filter");

    let mut visited = Vec::new();
    let entries = load_dir_merge_rules_recursive(
        &filter,
        &DirMergeOptions::default(),
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    )
    .expect("an over-long rule is discarded, not a syntax error");

    assert!(
        entries.rules.is_empty(),
        "upstream discards the rule; retaining it would exclude every file",
    );
}

/// The non-vacuity companion: an ORDINARY rule from the same loader must
/// survive. Without it the pin above would also pass if the loader had simply
/// stopped producing rules at all.
#[test]
fn a_merge_files_ordinary_rule_is_kept() {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join("ordinary.rules");
    fs::write(&filter, b"- *.tmp\n").expect("write filter");

    let mut visited = Vec::new();
    let entries = load_dir_merge_rules_recursive(
        &filter,
        &DirMergeOptions::default(),
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    )
    .expect("parse filter");

    assert_eq!(entries.rules.len(), 1, "an ordinary rule must be kept");
}

/// A source tree whose root `.excl` holds an unprefixed line, which
/// `parse_rule_tok` refuses as `Unknown filter rule` (exclude.c:1362-1363),
/// plus a second, clean operand. Returns (tree, source, other).
fn tree_with_a_refused_root_merge_file() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let other = temp.path().join("other");
    fs::create_dir_all(source.join("bar")).expect("create source");
    fs::create_dir_all(&other).expect("create other");
    fs::write(source.join(".excl"), b"file3\n").expect("write .excl");
    fs::write(source.join("bar").join("f"), b"f").expect("write f");
    fs::write(other.join("o"), b"o").expect("write o");
    (temp, source, other)
}

fn copy_with_root_dir_merge(operands: &[OsString], inc_recurse: bool) -> LocalCopyError {
    let plan = LocalCopyPlan::from_operands(operands).expect("plan");
    let program = FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
        PathBuf::from(".excl"),
        DirMergeOptions::default(),
    ))])
    .expect("compile filter program");
    let options = LocalCopyOptions::default()
        .with_filter_program(Some(program))
        .inc_recurse(inc_recurse);
    match plan.execute_with_options(LocalCopyExecution::Apply, options) {
        Ok(_) => panic!("the refused rule must end the copy"),
        Err(error) => error,
    }
}

fn operand(path: &Path, trailing_slash: bool) -> OsString {
    let mut operand = path.as_os_str().to_owned();
    if trailing_slash {
        operand.push("/");
    }
    operand
}

/// upstream: the sender reads a contents operand's merge files while building
/// the first file list (flist.c:2117 push_local_filters()), and the receiver
/// creates the destination only once that list arrives (main.c:808-822). A
/// refused rule there exits RERR_SYNTAX before anything exists, so the
/// destination must still be absent afterwards.
#[test]
fn a_refused_rule_in_an_operand_merge_file_leaves_the_destination_absent() {
    let (temp, source, _) = tree_with_a_refused_root_merge_file();
    let dest = temp.path().join("dest");
    for (contents, slash) in [(true, true), (false, true), (true, false), (false, false)] {
        let error =
            copy_with_root_dir_merge(&[operand(&source, contents), operand(&dest, slash)], true);
        assert!(
            matches!(error.kind(), LocalCopyErrorKind::FilterSyntax { .. }),
            "{error}"
        );
        assert!(
            !dest.exists(),
            "contents={contents} dest/={slash}: the refusal must precede the destination mkdir"
        );
    }
}

/// With INC_RECURSE a named directory among several operands is listed
/// without its children, which follow in a later file list (flist.c:3096), so
/// upstream creates the destination before it reads that directory's merge
/// file. Without INC_RECURSE the whole tree is listed first and nothing is
/// created. Both arms are pinned so the operand-level read cannot widen or
/// narrow past upstream's.
#[test]
fn a_named_operand_among_several_reads_its_merge_file_after_the_mkdir_only_with_inc_recurse() {
    for inc_recurse in [true, false] {
        let (temp, source, other) = tree_with_a_refused_root_merge_file();
        let dest = temp.path().join("dest");
        let error = copy_with_root_dir_merge(
            &[
                operand(&other, false),
                operand(&source, false),
                operand(&dest, true),
            ],
            inc_recurse,
        );
        assert!(
            matches!(error.kind(), LocalCopyErrorKind::FilterSyntax { .. }),
            "{error}"
        );
        assert_eq!(dest.exists(), inc_recurse, "inc_recurse={inc_recurse}");
    }
}

/// Patterns a merge file with `options` yields, and whether it cleared the
/// inherited list.
fn loaded_patterns(body: &[u8], options: DirMergeOptions) -> (Vec<String>, bool) {
    let temp = tempdir().expect("tempdir");
    let filter = temp.path().join("filter.rules");
    fs::write(&filter, body).expect("write filter");
    let mut visited = Vec::new();
    let entries = load_dir_merge_rules_recursive(
        &filter,
        &options,
        false,
        &mut visited,
        MergeFileOrigin::Argument,
        &filters::CvsSession::default(),
    )
    .expect("parse filter");
    let patterns = entries
        .rules
        .iter()
        .map(|rule| rule.pattern_text().into_owned())
        .collect();
    (patterns, entries.clear_inherited)
}

/// upstream: exclude.c:1273-1275 parse_rule_tok() - a `:-` file skips prefix
/// and keyword parsing, so `!` and `clear` are exclude patterns.
///
/// MEASURED against rsync 3.5.2, local copy with `--filter=': .ex'` spelled
/// `:- .ex` and `.ex` holding `*.tmp`, `!`, `a.o`, `clear`, `b.bak`: files
/// named `!` and `clear` are excluded and `*.tmp` stays in force.
#[test]
fn no_prefix_dir_merge_keeps_bang_and_clear_literal() {
    let lines = DirMergeOptions::default().with_enforced_kind(Some(DirMergeEnforcedKind::Exclude));
    let words = lines.clone().use_whitespace().allow_comments(false);
    for (options, body) in [
        (lines, &b"*.tmp\n!\na.o\nclear\nb.bak\n"[..]),
        (words, &b"*.tmp ! a.o clear b.bak"[..]),
    ] {
        assert_eq!(
            loaded_patterns(body, options),
            (
                vec!["*.tmp", "!", "a.o", "clear", "b.bak"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                false
            )
        );
    }
}

/// upstream: exclude.c:1273-1275 - a `C` template makes a bare `!` clear the
/// list, while `clear` and `!x` stay patterns.
#[test]
fn cvs_dir_merge_bang_clears_but_clear_is_a_pattern() {
    let options = DirMergeOptions::default()
        .with_enforced_kind(Some(DirMergeEnforcedKind::Exclude))
        .use_whitespace()
        .allow_comments(false)
        .cvs_mode(true);
    assert_eq!(
        loaded_patterns(b"x.tmp ! clear !x", options),
        (vec!["clear".to_owned(), "!x".to_owned()], true)
    );
}

/// upstream: exclude.c:1772 parse_filter_file() - a word-split file splits at
/// C `isspace`, so U+00A0 stays inside a pattern and a vertical tab separates.
#[test]
fn word_split_dir_merge_splits_on_c_isspace_only() {
    let options = DirMergeOptions::default()
        .with_enforced_kind(Some(DirMergeEnforcedKind::Exclude))
        .use_whitespace()
        .allow_comments(false);
    assert_eq!(
        loaded_patterns("foo\u{a0}bar one\x0btwo".as_bytes(), options),
        (
            vec![
                "foo\u{a0}bar".to_owned(),
                "one".to_owned(),
                "two".to_owned()
            ],
            false
        )
    );
}
