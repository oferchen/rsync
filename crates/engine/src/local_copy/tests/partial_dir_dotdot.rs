// A relative --partial-dir with a `..` component, local copy.
//
// rsync 3.5.2 opens a relative partial-dir basis through
// secure_relative_open() (receiver.c:1082-1086), which refuses a `..`
// component (syscall.c:3377-3381), and receiver.c:1109-1123 then drops it as
// the basis. Its renames into such a dir go through do_rename_at(), which
// fails EINVAL for the same reason (syscall.c:2090-2091) after
// handle_partial_dir(PDIR_CREATE) has made the dir.

/// Lays out `<root>/{src/f, dst/, out/f}` with `out/f` an unrelated file.
fn climbing_partial_dir_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("src").join("f");
    let dest_dir = temp.path().join("dst");
    let unrelated = temp.path().join("out").join("f");
    fs::create_dir_all(source.parent().unwrap()).expect("mkdir src");
    fs::create_dir_all(&dest_dir).expect("mkdir dst");
    fs::create_dir_all(unrelated.parent().unwrap()).expect("mkdir out");
    fs::write(&source, vec![b's'; 6000]).expect("write source");
    fs::write(&unrelated, vec![b'u'; 9000]).expect("write unrelated");
    (temp, source, dest_dir.join("f"), unrelated)
}

/// WHY: a file in a `..` partial dir is not this transfer's partial. Taking it
/// as the in-place basis wrote the new data into it and then failed the
/// commit rename, so the destination was never created and the unrelated
/// file was overwritten. 3.5.2 never opens it as the basis.
#[test]
fn climbing_partial_dir_file_is_never_the_basis() {
    let (_temp, source, destination, unrelated) = climbing_partial_dir_fixture();
    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().with_partial_directory(Some("../out")),
    )
    .expect("copy succeeds");

    assert_eq!(fs::read(&destination).expect("read dest"), vec![b's'; 6000]);
    assert_eq!(
        fs::read(&unrelated).expect("read unrelated"),
        vec![b'u'; 9000],
        "the file in the climbing partial dir is neither used nor consumed"
    );
}

/// WHY: under --delay-updates the completed file is staged into the partial
/// dir. 3.5.2 makes the dir, then its rename fails EINVAL and the temp is
/// unlinked, so nothing outside the destination is written or replaced.
#[test]
fn delay_updates_refuses_to_stage_through_a_climbing_partial_dir() {
    let (temp, source, destination, unrelated) = climbing_partial_dir_fixture();
    fs::remove_file(&unrelated).expect("remove unrelated");
    fs::remove_dir(unrelated.parent().unwrap()).expect("rmdir out");
    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .delay_updates(true)
            .with_partial_directory(Some("../out")),
    );

    assert!(result.is_err(), "the refused stage is a per-file failure");
    assert!(
        unrelated.parent().unwrap().is_dir(),
        "the partial dir is made before the rename is refused"
    );
    assert!(
        !unrelated.exists(),
        "nothing is staged outside the destination"
    );
    assert!(!destination.exists(), "the refused file is not committed");
    let leftovers: Vec<_> = fs::read_dir(temp.path().join("dst"))
        .expect("read dst")
        .collect();
    assert!(leftovers.is_empty(), "the temp is unlinked: {leftovers:?}");
}

/// WHY: an in-tree relative partial dir is still staged into and committed,
/// so the refusal above is specific to the `..` component.
#[test]
fn delay_updates_stages_through_an_in_tree_partial_dir() {
    let (_temp, source, destination, unrelated) = climbing_partial_dir_fixture();
    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .delay_updates(true)
            .with_partial_directory(Some("pd")),
    )
    .expect("copy succeeds");

    assert_eq!(fs::read(&destination).expect("read dest"), vec![b's'; 6000]);
    assert_eq!(
        fs::read(&unrelated).expect("read unrelated"),
        vec![b'u'; 9000]
    );
}
