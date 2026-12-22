// Tests for --relative implied-parent creation across an in-the-way symlink.
//
// upstream: generator.c:1876-1879 recv_generator() receives each implied parent
// as its own file-list entry and decides that level on its own: a non-directory
// found in its place is removed and a real directory created there. Resolving
// the whole parent path in one step instead follows such a component, and the
// directories land wherever it points.

/// Builds `src/a/b/f` plus a destination root whose `a` component is a symlink
/// pointing outside the destination tree, and returns the `-R`-style operands.
#[cfg(unix)]
fn escaping_implied_parent_fixture(temp: &Path) -> (Vec<OsString>, PathBuf, PathBuf) {
    let source_root = temp.join("src");
    fs::create_dir_all(source_root.join("a").join("b")).expect("create source tree");
    fs::write(source_root.join("a").join("b").join("f"), b"payload").expect("write source");

    let destination_root = temp.join("dst");
    fs::create_dir_all(&destination_root).expect("create destination root");
    let outside = temp.join("outside");
    fs::create_dir_all(&outside).expect("create outside tree");
    std::os::unix::fs::symlink(&outside, destination_root.join("a")).expect("plant symlink");

    let operand = source_root.join(".").join("a").join("b").join("f");
    let operands = vec![
        operand.into_os_string(),
        destination_root.clone().into_os_string(),
    ];
    (operands, destination_root, outside)
}

/// The implied parents must be created inside the destination tree, replacing
/// the symlink rather than following it.
///
/// The two halves are load-bearing together: "nothing outside" alone would hold
/// if the transfer never reached parent creation, so the landed file pins that
/// both levels really were created through the obstructed component.
#[cfg(unix)]
#[test]
fn relative_implied_parents_replace_a_symlinked_component_in_place() {
    let temp = create_tempdir();
    let (operands, destination_root, outside) = escaping_implied_parent_fixture(temp.path());
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().relative_paths(true),
    )
    .expect("implied parents are created inside the destination tree");

    let copied = destination_root.join("a").join("b").join("f");
    assert_eq!(fs::read(&copied).expect("read copied"), b"payload");
    assert!(
        destination_root
            .join("a")
            .symlink_metadata()
            .expect("stat replaced component")
            .file_type()
            .is_dir(),
        "the in-the-way symlink must be replaced by a real directory"
    );
    assert_eq!(
        fs::read_dir(&outside).expect("read outside tree").count(),
        0,
        "implied parents must not be created through the symlink"
    );
}

/// Dry run must report the same outcome without touching either tree - in
/// particular without creating the implied parents through the symlink.
#[cfg(unix)]
#[test]
fn relative_implied_parents_dry_run_touches_neither_tree() {
    let temp = create_tempdir();
    let (operands, destination_root, outside) = escaping_implied_parent_fixture(temp.path());
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::DryRun,
        LocalCopyOptions::default().relative_paths(true),
    )
    .expect("dry run succeeds");

    assert!(
        destination_root
            .join("a")
            .symlink_metadata()
            .expect("stat component")
            .file_type()
            .is_symlink(),
        "dry run must leave the symlink in place"
    );
    assert_eq!(
        fs::read_dir(&outside).expect("read outside tree").count(),
        0,
        "dry run must not create anything through the symlink"
    );
}

/// A directory operand below the in-the-way symlink takes the same path: the
/// leaf directory is created inside the destination tree, not refused through
/// the symlink it is about to replace.
///
/// upstream: the implied parent `a` is an earlier flist entry, so
/// `recv_generator()` has already replaced the symlink before it stats `a/b`.
#[cfg(unix)]
#[test]
fn relative_implied_parents_replace_a_symlinked_component_above_a_directory() {
    let temp = create_tempdir();
    let (mut operands, destination_root, outside) = escaping_implied_parent_fixture(temp.path());
    operands[0] = temp
        .path()
        .join("src")
        .join(".")
        .join("a")
        .join("b")
        .into_os_string();
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .relative_paths(true)
            .recursive(true),
    )
    .expect("the directory and its parent are created inside the destination tree");

    let copied = destination_root.join("a").join("b").join("f");
    assert_eq!(fs::read(&copied).expect("read copied"), b"payload");
    assert_eq!(
        fs::read_dir(&outside).expect("read outside tree").count(),
        0,
        "nothing may be created through the symlink"
    );
}

/// A symlink on the way to the operand stands for the directory it names: the
/// copy lists it as that directory and gives it that directory's mode, whether
/// it is a parent of the operand or the anchor before `/././`.
///
/// upstream: flist.c:2506 send_implied_dirs() sets `copy_links`, and
/// flist.c:2929-2942 enters the anchor before it sends ".".
#[cfg(unix)]
#[test]
fn relative_parents_reached_through_a_symlink_keep_the_directory_mode() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = create_tempdir();
    let source = temp.path().join("src");
    fs::create_dir_all(source.join("private/b")).expect("create source");
    fs::write(source.join("private/b/f"), b"payload").expect("write source");
    symlink("private", source.join("ln")).expect("link");
    fs::set_permissions(source.join("private"), fs::Permissions::from_mode(0o700))
        .expect("chmod");

    for (operand, listed, stamped) in [
        ("/./ln/b/f", &["ln", "ln/b", "ln/b/f"], "ln"),
        ("/ln/././b/f", &[".", "b", "b/f"], "."),
    ] {
        let destination = temp.path().join(format!("dst-{}", listed[1].replace('/', "-")));
        fs::create_dir(&destination).expect("create destination");
        let mut source_operand = source.clone().into_os_string();
        source_operand.push(operand);
        let plan = LocalCopyPlan::from_operands_with_relative(
            &[source_operand, destination.clone().into_os_string()],
            true,
        )
        .expect("plan");
        let report = plan
            .execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .recursive(true)
                    .relative_paths(true)
                    .permissions(true)
                    .collect_events(true),
            )
            .expect("copy succeeds");
        let names: Vec<_> = report
            .records()
            .iter()
            .map(|record| record.relative_path().to_path_buf())
            .collect();
        assert_eq!(
            names,
            listed.map(PathBuf::from),
            "rows for {operand}"
        );
        let mode = fs::metadata(destination.join(stamped))
            .expect("stat destination")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "mode of {stamped} for {operand}");
    }
}
