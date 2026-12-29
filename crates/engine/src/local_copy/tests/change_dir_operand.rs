// A non-`--relative` operand that ends in a DOTDIR marker (`dir/`, `dir/.`,
// `dir/..`) names a directory upstream must `chdir` into before it stats
// anything (flist.c:2850-2861, 2916-2926). When that fails it reports
// `change_dir "<dir>" failed`, sets IOERR_GENERAL and skips the operand - the
// `--missing-args` handling never runs, because it only follows a failed
// `link_stat` of the `.` half.
//
// Measured against rsync 3.5.1 (`-a --delete-missing-args src/nope/ src/a dst/`
// with `dst/nope/f` present): exit 23,
// `rsync: [sender] change_dir "<cwd>/src/nope" failed: No such file or directory (2)`,
// `dst/a` copied and `dst/nope/f` left in place. Without the slash the same
// operand is a missing-args entry instead.
#[test]
fn change_dir_failure_names_the_dir_half_as_upstream_spells_it() {
    let temp = create_tempdir();
    let base = temp.path();
    fs::write(base.join("file"), b"x").expect("write file");
    fs::create_dir(base.join("dir")).expect("create dir");
    let dir_of = |operand: PathBuf| operand_change_dir_failure(&operand).map(|(dir, _)| dir);

    assert_eq!(
        dir_of(base.join("nope/")),
        Some(base.join("nope")),
        "`nope/` becomes `nope/.`, split at the last `/` (flist.c:2829-2834)"
    );
    assert_eq!(
        dir_of(base.join("nope/.")),
        Some(base.join("nope")),
        "`nope/.` splits the same way"
    );
    // Windows resolves `nope\..` lexically, so the chdir succeeds there even
    // though `nope` is missing; only POSIX walks the missing component.
    #[cfg(unix)]
    assert_eq!(
        dir_of(base.join("nope/..")).map(PathBuf::into_os_string),
        Some(base.join("nope/..").into_os_string()),
        "`nope/..` gains `/.` and keeps `..` in its dir half (flist.c:2835-2842)"
    );
    assert_eq!(
        dir_of(base.join("dir/")),
        None,
        "an enterable dir is no failure"
    );
    assert_eq!(
        dir_of(base.join("nope")),
        None,
        "an unmarked operand takes the link_stat route instead"
    );
}

#[test]
fn change_dir_failure_carries_the_error_chdir_would_report() {
    let temp = create_tempdir();
    let base = temp.path();
    fs::write(base.join("file"), b"x").expect("write file");
    let kind = |operand: PathBuf| operand_change_dir_failure(&operand).map(|(_, e)| e.kind());
    assert_eq!(kind(base.join("nope/")), Some(io::ErrorKind::NotFound));
    assert_eq!(
        kind(base.join("file/")),
        Some(io::ErrorKind::NotADirectory),
        "upstream reports `Not a directory (20)` for a file named with a slash"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses the search-permission check, as it does for chdir().
        let unsearchable = base.join("unsearchable");
        fs::create_dir(&unsearchable).expect("create dir");
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600)).expect("chmod");
        let denied = fs::read_dir(unsearchable.join(".")).is_err();
        let result = kind(base.join("unsearchable/"));
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o700)).expect("restore");
        if denied {
            assert_eq!(
                result,
                Some(io::ErrorKind::PermissionDenied),
                "chdir needs search permission on the dir itself"
            );
        }
    }
}

#[test]
fn delete_missing_args_does_not_reach_a_trailing_slash_operand() {
    let temp = create_tempdir();
    let source_root = temp.path().join("src");
    fs::create_dir(&source_root).expect("create source root");
    let present = source_root.join("a");
    fs::write(&present, b"hi\n").expect("write source");
    let destination_root = temp.path().join("dst");
    let stale_dir = destination_root.join("nope");
    fs::create_dir_all(&stale_dir).expect("create stale dir");
    fs::write(stale_dir.join("f"), b"keep").expect("write stale file");

    let mut missing = source_root.join("nope").into_os_string();
    missing.push("/");
    let operands = vec![
        missing,
        present.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let error = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().delete_missing_args(true),
        )
        .expect_err("an unenterable operand dir is a transfer error (exit 23)");

    assert!(error.is_change_dir_failed(), "got {error}");
    assert_eq!(error.exit_code(), 23);
    assert!(
        error.to_string().starts_with("change_dir \"")
            && error.to_string().contains("nope\" failed: "),
        "upstream's text names the dir half: {error}"
    );
    assert_eq!(
        fs::read(stale_dir.join("f")).expect("stale file survives"),
        b"keep",
        "the missing-args deletion must never run for this operand"
    );
    assert_eq!(
        fs::read(destination_root.join("a")).expect("sibling operand copied"),
        b"hi\n",
        "the transfer continues with the remaining operands"
    );
}

// An operand `dir/name` is stat'd from inside `dir` (flist.c:2860-2871,
// 2926-2936), so a `dir` that cannot be entered is the reported failure.
//
// Measured against rsync 3.5.2 (`-r src/nodir/f out/`, `src/plain/f`,
// `src/noperm/f`): exit 23 and
// `rsync: [sender] change_dir "<cwd>/src/nodir" failed: No such file or directory (2)`,
// `... "<cwd>/src/plain" failed: Not a directory (20)`,
// `... "<cwd>/src/noperm" failed: Permission denied (13)`.
#[test]
fn parent_change_dir_failure_names_the_dir_that_cannot_be_entered() {
    let temp = create_tempdir();
    let base = temp.path();
    fs::write(base.join("file"), b"x").expect("write file");
    fs::create_dir(base.join("dir")).expect("create dir");
    let failure = |operand: PathBuf| {
        operand_parent_change_dir_failure(&operand).map(|(dir, error)| (dir, error.kind()))
    };

    assert_eq!(
        failure(base.join("nope/f")),
        Some((base.join("nope"), io::ErrorKind::NotFound))
    );
    assert_eq!(
        failure(base.join("nope/sub/f")),
        Some((base.join("nope/sub"), io::ErrorKind::NotFound)),
        "the split is at the LAST `/`, so the whole dir half is named"
    );
    assert_eq!(
        failure(base.join("file/f")),
        Some((base.join("file"), io::ErrorKind::NotADirectory))
    );
    assert_eq!(
        failure(base.join("dir/missing")),
        None,
        "an enterable dir leaves the operand's own link_stat failure standing"
    );
    assert_eq!(
        failure(PathBuf::from("missing")),
        None,
        "an operand without a dir half is stat'd where the sender already is"
    );
}

#[test]
fn delete_missing_args_does_not_reach_an_operand_below_a_missing_dir() {
    let temp = create_tempdir();
    let source_root = temp.path().join("src");
    fs::create_dir(&source_root).expect("create source root");
    let present = source_root.join("a");
    fs::write(&present, b"hi\n").expect("write source");
    let destination_root = temp.path().join("dst");
    fs::create_dir(&destination_root).expect("create destination");
    fs::write(destination_root.join("f"), b"keep").expect("write stale file");

    let operands = vec![
        source_root.join("nope/f").into_os_string(),
        present.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let error = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().delete_missing_args(true),
        )
        .expect_err("an unenterable operand dir is a transfer error (exit 23)");

    assert!(error.is_change_dir_failed(), "got {error}");
    assert_eq!(error.exit_code(), 23);
    assert!(
        error.to_string().starts_with("change_dir \"")
            && error.to_string().contains("nope\" failed: "),
        "upstream's text names the dir half, not the operand: {error}"
    );
    assert_eq!(
        fs::read(destination_root.join("f")).expect("stale file survives"),
        b"keep",
        "the missing-args deletion must never run for this operand"
    );
    assert_eq!(
        fs::read(destination_root.join("a")).expect("sibling operand copied"),
        b"hi\n",
        "the transfer continues with the remaining operands"
    );
}

// Measured against rsync 3.5.2 (`-rR c <operand> dst/`):
// `rsync: [sender] change_dir "<cwd>/no" failed: ...` for `no/./b`, `./no/./b`,
// `no/./` and `no/./b/./x`; `"<cwd>/c/no"` for `c//no/./b`; `"<cwd>/c/../no"`
// for `c/../no/./b`; and a `link_stat` line for `c/./no` and `no/.`.
#[test]
fn relative_change_dir_failure_names_the_part_before_the_first_pivot() {
    let temp = create_tempdir();
    let base = temp.path();
    fs::write(base.join("file"), b"x").expect("write file");
    fs::create_dir(base.join("dir")).expect("create dir");
    let failure = |operand: &str| {
        let mut path = base.as_os_str().to_os_string();
        path.push("/");
        path.push(operand);
        relative_operand_change_dir_failure(Path::new(&path))
            .map(|(dir, error)| (dir, error.kind()))
    };
    let missing = |dir: &str| Some((base.join(dir), io::ErrorKind::NotFound));

    assert_eq!(failure("no/./b"), missing("no"));
    assert_eq!(failure("no/./"), missing("no"));
    assert_eq!(failure("no/./b/./x"), missing("no"));
    assert_eq!(failure("dir//no/./b"), missing("dir/no"));
    assert_eq!(
        failure("file/./b"),
        Some((base.join("file"), io::ErrorKind::NotADirectory))
    );
    assert_eq!(failure("dir/./no"), None);
    assert_eq!(failure("no/."), None);
    assert_eq!(failure("no/b"), None);
    assert_eq!(
        relative_operand_change_dir_failure(Path::new("./no-such-dir/./b"))
            .map(|(dir, _)| dir.into_os_string()),
        Some("no-such-dir".into()),
        "a leading `./` is cleaned away"
    );
}
