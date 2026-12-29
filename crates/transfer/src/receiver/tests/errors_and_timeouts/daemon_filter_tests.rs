//! Daemon-side filter rules applied from `daemon_filter_rules`. Verifies
//! that the receiver builds a `FilterSet` from the wire-format rules
//! prepended at daemon negotiation time and that include/exclude,
//! anchored, and pure-exclude patterns match upstream rsync semantics.

use super::super::super::ReceiverContext;
use super::super::support::{test_config, test_handshake};

#[test]
fn daemon_filter_set_empty_when_no_rules() {
    let handshake = test_handshake();
    let config = test_config();
    let ctx = ReceiverContext::new_for_test(&handshake, config);
    assert!(ctx.daemon_filter_set().is_none());
}

#[test]
fn daemon_filter_set_built_from_config_rules() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: "*.tmp".into(),
        ..FilterRuleWireFormat::default()
    }];
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    let filters = ctx.daemon_filter_set();
    assert!(
        filters.is_some(),
        "daemon filter set should be built from rules"
    );

    let filters = filters.unwrap();
    assert!(
        !filters.allows(std::path::Path::new("test.tmp"), false),
        "*.tmp should be excluded by daemon filter"
    );
    // *.txt should be allowed (no matching rule)
    assert!(
        filters.allows(std::path::Path::new("test.txt"), false),
        "*.txt should be allowed through daemon filter"
    );
}

#[test]
fn daemon_filter_set_include_and_exclude() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![
        FilterRuleWireFormat {
            rule_type: RuleType::Include,
            pattern: "*.rs".into(),
            ..FilterRuleWireFormat::default()
        },
        FilterRuleWireFormat {
            rule_type: RuleType::Exclude,
            pattern: "*".into(),
            ..FilterRuleWireFormat::default()
        },
    ];
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    let filters = ctx.daemon_filter_set().unwrap();
    // *.rs should be included (explicit include before wildcard exclude)
    assert!(
        filters.allows(std::path::Path::new("main.rs"), false),
        "*.rs should be included by daemon filter"
    );
    // *.txt should be excluded (wildcard exclude)
    assert!(
        !filters.allows(std::path::Path::new("readme.txt"), false),
        "*.txt should be excluded by daemon filter"
    );
}

#[test]
fn daemon_filter_set_anchored_pattern() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: "/secret".into(),
        anchored: true,
        ..FilterRuleWireFormat::default()
    }];
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    let filters = ctx.daemon_filter_set().unwrap();
    // /secret should be excluded (anchored)
    assert!(
        !filters.allows(std::path::Path::new("secret"), false),
        "anchored /secret should be excluded"
    );
    // nested/secret should be allowed (anchored patterns only match at root)
    assert!(
        filters.allows(std::path::Path::new("nested/secret"), false),
        "nested/secret should be allowed (anchored only matches root)"
    );
}

#[test]
fn daemon_filter_rules_prepended_to_receiver_deletion_chain() {
    // Verify that daemon_filter_rules from config are prepended to
    // wire rules when building the filter chain for deletion.
    // This is tested indirectly by verifying the daemon_filter_set
    // is available and that the setup_transfer code path handles
    // the daemon_filter_rules field.
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: "secret_*".into(),
        ..FilterRuleWireFormat::default()
    }];
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    let filters = ctx.daemon_filter_set().unwrap();
    assert!(
        !filters.allows(std::path::Path::new("secret_data.bin"), false),
        "secret_data.bin should be excluded by daemon filter"
    );
    assert!(
        filters.allows(std::path::Path::new("public_data.bin"), false),
        "public_data.bin should be allowed through daemon filter"
    );
}

/// Upstream reports a refused directory once and then sets `skip_dir`, so every
/// entry below it leaves `recv_generator()` before the filter check is reached
/// (`generator.c:1647-1655`). The ancestor probe reproduces that: it is what
/// keeps oc from emitting a second "daemon refused" line - one upstream never
/// prints - for each file inside an already-refused directory.
#[test]
fn refused_directory_swallows_its_contents_without_a_second_report() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: "*.secret".into(),
        ..FilterRuleWireFormat::default()
    }];
    let ctx = ReceiverContext::new_for_test(&handshake, config);
    // The module declares no `dir-merge`, so the gate never touches the
    // destination and the path it is rooted at is immaterial.
    let mut filters = ctx
        .daemon_filter_gate(std::path::Path::new("/nonexistent"))
        .expect("no merge file to read")
        .expect("the module declares a rule");

    assert!(
        filters.refuses_ancestor("dir.secret/inner.txt").unwrap(),
        "a file under a refused directory is dropped silently, not reported again"
    );
    assert!(
        filters
            .refuses_ancestor("dir.secret/deep/inner.txt")
            .unwrap(),
        "the skip applies at every depth below the refused directory"
    );
    assert!(
        !filters.refuses_ancestor("sub/nested.secret").unwrap(),
        "the entry's own name is the outer refusal's business, not the ancestor probe's"
    );
    assert!(
        !filters.refuses_ancestor("top.secret").unwrap(),
        "a top-level entry has no ancestor to inherit a refusal from"
    );
    assert!(
        !filters.refuses_ancestor("sub/fine.txt").unwrap(),
        "an allowed tree must not be swallowed"
    );
}

/// The files above the destination are read once, before the first name is
/// judged: a file removed during the run must not uncover what it hid at the
/// start.
///
/// upstream: exclude.c:904-908 push_local_filters() - once per rule.
#[test]
fn rules_above_the_destination_are_read_once() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let temp = tempfile::tempdir().expect("tempdir");
    let dest = temp.path().join("d");
    let rules = temp.path().join(".rules");
    std::fs::create_dir(&dest).expect("destination");
    std::fs::write(&rules, "- secret\n").expect("rules");
    let mut config = test_config();
    config.flags.delete = true;
    config.connection.is_daemon_connection = true;
    config.connection.daemon_module_root = Some(temp.path().into());
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::DirMerge,
        pattern: "/.rules".into(),
        ..FilterRuleWireFormat::default()
    }];
    let ctx = ReceiverContext::new_for_test(&test_handshake(), config);

    let mut gate = ctx
        .daemon_filter_gate(&dest)
        .expect("readable rules")
        .expect("the module declares a rule");
    std::fs::remove_file(&rules).expect("remove");
    assert!(!gate.allows("secret", false).expect("rules are known"));
}

/// Builds a receiver whose daemon module excludes `secret`, the shape the
/// `operator-path-traversal-*-daemon` conformance cells use.
fn ctx_excluding(pattern: &str) -> ReceiverContext {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: pattern.into(),
        ..FilterRuleWireFormat::default()
    }];
    ReceiverContext::new_for_test(&handshake, config)
}

fn refusal(ctx: &ReceiverContext, dest: &str) -> Option<String> {
    ctx.reject_daemon_excluded_destination(std::path::Path::new(dest))
        .err()
        .map(|e| e.to_string())
}

/// THE ESCAPE: on a `path = /` module the daemon `exclude` is the
/// only thing stopping a peer-supplied `..` traversal, because upstream's
/// `abspath_outside_confinement` short-circuits at `rootlen <= 1`
/// (`syscall.c:255-257`). The name check must therefore run on the collapsed
/// path, so `pub/../secret` is refused exactly as a bare `secret` is.
///
/// upstream: `main.c:731-750` `get_local_name()`.
#[test]
fn daemon_excluded_destination_is_refused_after_dot_dot_collapse() {
    let ctx = ctx_excluding("secret");

    let direct = refusal(&ctx, "secret").expect("a directly excluded dest must be refused");
    assert!(
        direct.contains("daemon has excluded destination"),
        "upstream wording expected, got: {direct}"
    );

    let traversed =
        refusal(&ctx, "pub/../secret").expect("a '..' traversal into the excluded subtree escapes");
    assert!(
        traversed.contains("daemon has excluded destination"),
        "upstream wording expected, got: {traversed}"
    );
    // upstream quotes the ORIGINAL argument, not the collapsed copy.
    assert!(
        traversed.contains("\"pub/../secret\""),
        "the original operand must be quoted, got: {traversed}"
    );
}

/// Non-vacuity companion: without this the refusal test would still pass if
/// the check simply refused everything.
#[test]
fn daemon_allows_a_destination_no_rule_excludes() {
    let ctx = ctx_excluding("secret");
    assert!(
        refusal(&ctx, "public/data").is_none(),
        "an unexcluded destination must be accepted"
    );
    assert!(
        refusal(&ctx, ".").is_none(),
        "upstream skips the check entirely for a bare '.'"
    );
}

/// A receiver with no daemon filter must not gain a new refusal path.
#[test]
fn destination_check_is_inert_without_a_daemon_filter() {
    let handshake = test_handshake();
    let ctx = ReceiverContext::new_for_test(&handshake, test_config());
    assert!(refusal(&ctx, "anything/at/all").is_none());
}

/// The trailing-slash rule form must keep its `XFLG_DIR2WILD3` meaning
/// (`exclude.c:308-313`): `/excluded/` becomes `<pat>/***`, matching the
/// directory and its contents. Testing BOTH `is_dir` values is why upstream
/// ORs its two `check_filter()` calls - a dir-only rule is invisible to a
/// file-only probe.
#[test]
fn daemon_excluded_destination_honours_dir_only_rules() {
    let ctx = ctx_excluding("excluded/");
    assert!(
        refusal(&ctx, "excluded").is_some(),
        "a dir-only rule must still refuse the directory itself"
    );
}

/// Builds a receiver whose module excludes `secret` and whose client asked for
/// the given `--temp-dir` / `--backup-dir` values.
///
/// Both are given as the module-rooted paths oc stores, because that is what
/// upstream matches: `options.c:2473-2480` sanitises both options IN PLACE
/// (rootdir `NULL` = `module_dir`) BEFORE the filter block at `:2409-2436`
/// re-cleans them for the check. Unlike a basis directory there is no
/// "requested" form to preserve.
fn ctx_with_staging(temp_dir: Option<&str>, backup_dir: Option<&str>) -> ReceiverContext {
    use protocol::filters::{FilterRuleWireFormat, RuleType};
    let handshake = test_handshake();
    let mut config = test_config();
    // ANCHORED, as a module `exclude = /secret` is.
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: "secret".into(),
        anchored: true,
        ..FilterRuleWireFormat::default()
    }];
    config.connection.daemon_module_root = Some("/srv/mod".into());
    config.temp_dir = temp_dir.map(std::path::PathBuf::from);
    config.backup_dir = backup_dir.map(std::path::PathBuf::from);
    ReceiverContext::new_for_test(&handshake, config)
}

fn assert_options_rejected(err: std::io::Error) {
    assert_eq!(
        err.to_string(),
        "Your options have been rejected by the server.",
        "upstream's exact refusal text (clientserver.c:1276)"
    );
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::SyntaxViolation,
            >
        ),
        "the refusal must carry the RERR_SYNTAX marker, or the exit-code mapper's \
         catch-all reports RERR_FILEIO (11) instead of upstream's 1"
    );
}

/// upstream: `options.c:2491-2499` - a peer-supplied `--backup-dir` naming a
/// directory the module excludes refuses the whole session.
///
/// Measured against a real 3.5.0 daemon before the fix: oc wrote the
/// destination's pre-image INTO the excluded subtree and exited 0, where
/// upstream exits 4 with this text.
#[test]
fn daemon_excluded_backup_dir_is_refused() {
    let ctx = ctx_with_staging(None, Some("/srv/mod/secret"));
    assert_options_rejected(
        ctx.reject_daemon_excluded_staging_dirs()
            .expect_err("an excluded --backup-dir must refuse the session"),
    );
}

/// upstream: `options.c:2483-2489` - the SAME block applies the identical rule
/// to `tmpdir`. Pinned separately because a fix that covered only `backup_dir`
/// would leave this operand live, and both tests share one implementation.
#[test]
fn daemon_excluded_temp_dir_is_refused() {
    let ctx = ctx_with_staging(Some("/srv/mod/secret"), None);
    assert_options_rejected(
        ctx.reject_daemon_excluded_staging_dirs()
            .expect_err("an excluded --temp-dir must refuse the session"),
    );
}

/// upstream: `options.c:2485` / `:2429` - `if (!*tmpdir)` / `if (!*backup_dir)`
/// jumps straight to `options_rejected`. An empty value is refused OUTRIGHT,
/// before any filter match, so it cannot slip through on a module whose rules
/// happen not to match the empty name.
#[test]
fn daemon_empty_staging_dir_is_refused_without_matching() {
    let ctx = ctx_with_staging(None, Some(""));
    assert_options_rejected(
        ctx.reject_daemon_excluded_staging_dirs()
            .expect_err("an empty --backup-dir must refuse the session"),
    );
}

/// Non-vacuity companion: with the SAME module filter, staging directories the
/// rules do not exclude must pass. Without this, a refusal that fired
/// unconditionally would look identical to a correct one.
#[test]
fn daemon_allows_staging_dirs_the_module_does_not_exclude() {
    let ctx = ctx_with_staging(Some("/srv/mod/tmp"), Some("/srv/mod/backups"));
    assert!(
        ctx.reject_daemon_excluded_staging_dirs().is_ok(),
        "allowed staging directories must not refuse the session"
    );
}

/// upstream gates the whole block on `daemon_filter_list.head`
/// (`options.c:2418`), so a receiver with no module filter list - every client
/// and SSH-server receiver - must never refuse, even on a name that would
/// otherwise match.
#[test]
fn receiver_without_a_daemon_filter_list_never_refuses_staging_dirs() {
    let handshake = test_handshake();
    let mut config = test_config();
    config.connection.daemon_module_root = Some("/srv/mod".into());
    config.backup_dir = Some("/srv/mod/secret".into());
    let ctx = ReceiverContext::new_for_test(&handshake, config);
    assert!(
        ctx.reject_daemon_excluded_staging_dirs().is_ok(),
        "with no daemon filter list the check must be inert"
    );
}

/// Builds a receiver for the module at `root` that excludes the anchored
/// `hidden`, with `path` as the basis directory the daemon opens.
fn ctx_with_basis(root: &str, hidden: &str, path: &str) -> ReceiverContext {
    use engine::local_copy::{ReferenceDirectory, ReferenceDirectoryKind};
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    // ANCHORED, as a module `exclude = /secret` is.
    config.daemon_filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Exclude,
        pattern: hidden.into(),
        anchored: true,
        ..FilterRuleWireFormat::default()
    }];
    config.connection.daemon_module_root = Some(root.into());
    config.reference_directories =
        vec![ReferenceDirectory::new(ReferenceDirectoryKind::Link, path)];
    ReceiverContext::new_for_test(&handshake, config)
}

/// upstream: `main.c:1261-1288` - a daemon receiver runs every `basis_dir[]`
/// entry through the module filter list and refuses the whole session when one
/// matches, with `"Your options have been rejected by the server."` and
/// `RERR_SYNTAX`.
///
/// This is a READ barrier distinct from the destination check: `--copy-dest`
/// at an excluded directory copies excluded content into a destination the
/// client can then pull back.
#[test]
fn a_hidden_basis_dir_is_refused_with_code_1() {
    let ctx = ctx_with_basis("/srv/mod", "secret", "/srv/mod/secret");
    let err = ctx
        .reject_daemon_excluded_basis_dirs()
        .expect_err("an excluded alternate-basis directory must refuse the session");

    assert_eq!(
        err.to_string(),
        "Your options have been rejected by the server.",
        "upstream's exact refusal text (main.c:1285)"
    );
    // `crates/transfer` sits below `crates/core`, so the ExitCode mapping
    // itself is pinned in `core::exit_code`. What is observable here is the
    // marker that selects it - without the tag the refusal would fall through
    // the mapper's catch-all to RERR_FILEIO (11) instead of upstream's 1.
    assert!(
        crate::OptionsRejected::of(&err).is_some(),
        "the refusal must carry the RERR_SYNTAX marker"
    );
    assert_eq!(crate::error::rerr_for_io_error(&err), 1);
}

/// The rules see the directory that is opened, by its name below the module.
///
/// upstream: main.c:1254 puts an absolute value below `module_dir`, and
/// main.c:1272 cuts the module's path off again.
#[test]
fn a_basis_dir_is_judged_by_its_name_below_the_module() {
    for (root, hidden, path, refused) in [
        ("/srv/mod", "secret", "/srv/mod/secret", true),
        ("/srv/mod", "sub/secret", "/srv/mod/sub/secret", true),
        ("/srv/mod", "secret", "/srv/mod/secret/a/b", true),
        ("/srv/mod", "secret", "/srv/mod/sub/secret", false),
        ("/srv/mod", "secret", "/srv/mod/secret2", false),
        ("/srv/mod", "secret", "/srv/mod", false),
        // `path = /`: a rule begins at the root of the filesystem.
        ("/", "srv/secret", "/srv/secret", true),
        ("/", "srv/secret", "/srv/open", false),
    ] {
        let ctx = ctx_with_basis(root, hidden, path);
        let outcome = ctx.reject_daemon_excluded_basis_dirs();
        assert_eq!(
            outcome.is_err_and(|err| crate::OptionsRejected::of(&err).is_some()),
            refused,
            "`exclude = /{hidden}` in the module at {root}, basis {path}"
        );
    }
}

/// upstream: main.c:1276-1284 - only an absolute `--partial-dir` is refused
/// here. A relative one is checked with each file.
#[test]
fn a_hidden_absolute_partial_dir_is_refused_like_a_basis_dir() {
    let check = |dir: &str| {
        let mut ctx = ctx_with_staging(None, None);
        ctx.config.partial_dir = Some(dir.into());
        ctx.reject_daemon_excluded_staging_dirs()
    };
    let err = check("/srv/mod/secret").expect_err("a hidden --partial-dir is refused");
    assert!(crate::OptionsRejected::of(&err).is_some());
    assert!(check("/srv/mod/open").is_ok());
    assert!(check("secret").is_ok());
}

/// Non-vacuity companion: with the SAME module filter, a basis the rules do not
/// exclude must pass. Without this a refusal that fired unconditionally - or a
/// fixture that could not produce a pass - would look identical.
#[test]
fn daemon_allows_a_basis_dir_the_module_does_not_exclude() {
    let ctx = ctx_with_basis("/srv/mod", "secret", "/srv/mod/nosuch");
    assert!(
        ctx.reject_daemon_excluded_basis_dirs().is_ok(),
        "an allowed basis must not refuse the session"
    );
}

/// A receiver with no daemon filter list at all must never refuse: upstream
/// gates the whole block on `daemon_filter_list.head` (`main.c:1261`), so the
/// client and SSH-server receivers keep passing basis dirs through untouched.
#[test]
fn no_daemon_filter_list_never_refuses_a_basis_dir() {
    use engine::local_copy::{ReferenceDirectory, ReferenceDirectoryKind};

    let handshake = test_handshake();
    let mut config = test_config();
    config.reference_directories = vec![ReferenceDirectory::new(
        ReferenceDirectoryKind::Link,
        "secret",
    )];
    let ctx = ReceiverContext::new_for_test(&handshake, config);
    assert!(
        ctx.reject_daemon_excluded_basis_dirs().is_ok(),
        "without a module filter list there is no rule to enforce"
    );
}

/// A module rule must refuse a pushed name that is not valid UTF-8 exactly as
/// it refuses any other. Upstream matches the raw name bytes
/// (`generator.c:1662` `check_filter(&daemon_filter_list, ..., fname, ...)`,
/// `exclude.c` `wildmatch` on the bytes). Probing the gate with a lossy name
/// hands it an empty string, which no rule matches, so the module's exclude is
/// silently bypassed: the file is accepted and the directory is created.
#[cfg(unix)]
#[test]
fn daemon_rules_refuse_non_utf8_names() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use metadata::MetadataOptions;
    use protocol::flist::FileEntry;

    use crate::receiver::stats::TransferStats;

    let named = |bytes: &[u8]| std::path::PathBuf::from(OsStr::from_bytes(bytes));
    let dest = tempfile::tempdir().expect("tempdir");
    let opts = MetadataOptions::default();

    let mut ctx = ctx_excluding("sec*");
    ctx.file_list = vec![
        FileEntry::new_directory(named(b"secdir\xef"), 0o755),
        FileEntry::new_directory("okdir".into(), 0o755),
        FileEntry::new_file(named(b"secret\xef"), 4, 0o644),
        FileEntry::new_file("ok".into(), 4, 0o644),
    ]
    .into();

    let mut writer: Vec<u8> = Vec::new();
    ctx.create_directories(
        dest.path(),
        &opts,
        None,
        None,
        &mut crate::receiver::directory::FailedDirectories::new(),
        &mut writer,
        #[cfg(unix)]
        None,
    )
    .expect("create_directories");
    assert!(
        dest.path().join("okdir").is_dir(),
        "the control dir is created"
    );
    assert!(
        !dest.path().join(named(b"secdir\xef")).exists(),
        "the module excludes sec*, so the non-UTF-8 dir must not be created"
    );

    let mut errors = Vec::new();
    let mut stats = TransferStats::default();
    let candidates = ctx
        .build_files_to_transfer(
            &mut writer,
            dest.path(),
            #[cfg(unix)]
            None,
            &opts,
            None,
            &mut errors,
            &mut stats,
            None,
            None,
        )
        .expect("candidate pass");
    let names: Vec<&std::path::Path> = candidates
        .iter()
        .map(|&(idx, _, _)| ctx.file_list[idx].path().as_path())
        .collect();
    assert_eq!(
        names,
        [std::path::Path::new("ok")],
        "the module excludes sec*, so only the control file is a candidate"
    );
}

/// The refusal carries the name's raw bytes, as upstream's `rprintf` of `fname`
/// does (generator.c:1670-1672); the pushing client escapes it for display.
/// A lossy rendering would show the user a different name than the one sent.
#[test]
fn daemon_refusal_line_keeps_the_raw_name_bytes() {
    assert_eq!(
        ReceiverContext::daemon_refusal_line("file", b"secret\xef"),
        b"ERROR: daemon refused to receive file \"secret\xef\"\n"
    );
}
