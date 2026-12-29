// Tests for --force behavior: replacing directories with non-directories and vice versa.
//
// From the rsync man page: "This option tells rsync to delete a non-empty directory
// when it is to be replaced by a non-directory. This is only relevant if deletions
// are not active."

/// Copies `source` with `--force` into the directory `operand`, which holds
/// `inner/kept`, and checks that the entry is added and nothing is lost.
fn force_adds_to_the_directory(source: &Path, operand: OsString) {
    let destination = PathBuf::from(&operand);
    fs::create_dir_all(destination.join("inner")).expect("create dest dir");
    fs::write(destination.join("inner/kept"), b"kept").expect("write kept");

    LocalCopyPlan::from_operands(&[source.as_os_str().to_owned(), operand])
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .devices(true)
                .force_replacements(true),
        )
        .expect("copy into the directory");

    let copied = destination.join(source.file_name().expect("source name"));
    let kind = |path: &Path| fs::symlink_metadata(path).expect("stat").file_type();
    assert_eq!(kind(&copied), kind(source), "{}", copied.display());
    let kept = fs::read(destination.join("inner/kept")).expect("the old contents");
    assert_eq!(kept, b"kept", "{}", destination.display());
}

/// A destination that is a directory gets the entry under its own name.
/// `--force` lets the entry replace a directory of that name, not the
/// destination: that would delete everything in it. A slash after the
/// destination changes nothing.
///
/// upstream: rsync 3.5.3 main.c `get_local_name()` enters an existing directory
/// and returns no local name.
#[test]
fn force_keeps_a_destination_directory_and_what_it_holds() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"new").expect("write source");
    for name in ["dest", "dest-with-slash/"] {
        let mut operand = temp.path().as_os_str().to_owned();
        operand.push(std::path::MAIN_SEPARATOR_STR);
        operand.push(name);
        force_adds_to_the_directory(&source, operand);
    }
}

/// [`force_keeps_a_destination_directory_and_what_it_holds`] for a device, which
/// only root can create.
#[cfg(target_os = "linux")]
#[test]
fn force_keeps_a_destination_directory_when_a_device_arrives() {
    use rustix::fs::{CWD, FileType, Mode, makedev, mknodat};

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("null");
    let device = makedev(1, 3);
    if let Err(error) = mknodat(CWD, &source, FileType::CharacterDevice, Mode::RUSR, device) {
        println!("SKIP force_keeps_a_destination_directory_when_a_device_arrives: {error}");
        return;
    }
    force_adds_to_the_directory(&source, temp.path().join("dest").into_os_string());
}

#[test]
fn force_file_replaces_non_empty_directory() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"file-content").expect("write source file");

    let destination = temp.path().join("dest").join("item");
    fs::create_dir_all(destination.join("subdir")).expect("create nested dir");
    fs::write(destination.join("subdir/child.txt"), b"child").expect("write child");
    fs::write(destination.join("existing.txt"), b"existing").expect("write existing");

    let operands = vec![
        source.into_os_string(),
        temp.path().join("dest").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().force_replacements(true),
        )
        .expect("forced replacement succeeds");

    assert!(
        destination.is_file(),
        "directory should be replaced by file"
    );
    assert_eq!(
        fs::read(&destination).expect("read destination"),
        b"file-content"
    );
    assert_eq!(summary.files_copied(), 1);
}

// upstream: generator.c:2595-2623 makes room for the arriving regular file with
// `delete_item(fname, mode, del_opts | DEL_FOR_FILE)`, called with no option
// gate at all; `del_opts` carries DEL_RECURSE only under --delete/--force and
// selects the RECURSION (delete.c:294-300). An EMPTY directory obstacle is
// therefore rmdir'd and the file written, with no --force.
//
// The flist.c:3709-3728 rule this cell used to cite is the MULTI-SOURCE merge -
// see `a_directory_from_another_source_wins_over_a_file` - and a single source
// never reaches it. Measured against rsync 3.5.1.
#[test]
fn force_disabled_file_replaces_an_empty_directory_in_recursive_copy() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("item"), b"replacement").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(dest_root.join("item")).expect("create conflicting directory");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(false),
    )
    .expect("an empty directory obstacle is rmdir'd, not refused");

    assert_eq!(
        fs::read(dest_root.join("item")).expect("the file must replace the directory"),
        b"replacement",
    );
}

#[test]
fn force_file_replaces_deeply_nested_directory() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"flat").expect("write source");

    let destination = temp.path().join("dest").join("item");
    fs::create_dir_all(destination.join("a/b/c/d")).expect("create deep tree");
    fs::write(destination.join("a/b/c/d/leaf.txt"), b"deep").expect("write leaf");
    fs::write(destination.join("a/top.txt"), b"top").expect("write top");

    let operands = vec![
        source.into_os_string(),
        temp.path().join("dest").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("forced replacement succeeds");

    assert!(
        destination.is_file(),
        "deeply nested directory replaced by file"
    );
    assert_eq!(fs::read(&destination).expect("read"), b"flat");
}

#[test]
fn force_replaces_directory_entry_with_file_during_recursive_copy() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    // Source has "item" as a regular file
    fs::write(source_root.join("item"), b"file-data").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    // Destination has "item" as a directory with contents
    fs::create_dir_all(dest_root.join("item/subdir")).expect("create conflicting directory");
    fs::write(dest_root.join("item/existing.txt"), b"old").expect("write old");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("forced replacement succeeds");

    let item_path = dest_root.join("item");
    assert!(
        item_path.is_file(),
        "directory entry should be replaced by file"
    );
    assert_eq!(fs::read(&item_path).expect("read"), b"file-data");
}

#[test]
fn force_replaces_file_entry_with_directory_during_recursive_copy() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    // Source has "item" as a directory
    fs::create_dir_all(source_root.join("item")).expect("create source dir");
    fs::write(source_root.join("item/child.txt"), b"child").expect("write child");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    // Destination has "item" as a regular file
    fs::write(dest_root.join("item"), b"old-file").expect("write conflicting file");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("forced replacement succeeds");

    let item_path = dest_root.join("item");
    assert!(
        item_path.is_dir(),
        "file entry should be replaced by directory"
    );
    assert_eq!(
        fs::read(item_path.join("child.txt")).expect("read child"),
        b"child"
    );
}

// upstream: generator.c:2595-2623 calls `delete_item(fname, mode, del_opts |
// DEL_FOR_FILE)` UNCONDITIONALLY when a regular file arrives over a
// destination that is not a regular file. `del_opts` carries `DEL_RECURSE`
// only under `--delete`/`--force`, and delete.c:298 says what that flag
// selects: "If DEL_RECURSE is not set, this just reports emptiness". So an
// EMPTY directory is rmdir'd and the file written with no options at all.
//
// This cell used to assert the opposite - that the directory survived and the
// file was silently dropped at exit 0 - citing flist.c:3709-3728. That
// citation is the MULTI-SOURCE merge rule (see
// `a_directory_from_another_source_wins_over_a_file` below); it does not reach
// a single-source recursive copy, where the file is in the flist and the
// generator makes room for it. Measured against rsync 3.5.1.
#[test]
fn force_disabled_recursive_copy_replaces_an_empty_directory() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    // Source has "item" as a regular file
    fs::write(source_root.join("item"), b"file-data").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    // Destination has "item" as a directory
    fs::create_dir_all(dest_root.join("item")).expect("create conflicting directory");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(false),
    )
    .expect("an empty directory obstacle is rmdir'd, not refused");

    assert_eq!(
        fs::read(dest_root.join("item")).expect("the file must replace the directory"),
        b"file-data",
    );
}

/// Two sources, `plain/` and `with_item/`, over a destination that already has
/// a directory `item`. `with_item` holds `item` as a file, or as a directory
/// when `collide` is set (`plain` then holds the file). Returns the exit code
/// with the path of `item`.
fn copy_two_sources_over_a_directory(
    collide: bool,
    populated: bool,
    options: LocalCopyOptions,
) -> (tempfile::TempDir, std::path::PathBuf, i32) {
    let temp = tempdir().expect("tempdir");
    let plain = temp.path().join("plain");
    let with_item = temp.path().join("with_item");
    fs::create_dir_all(&plain).expect("create plain");
    fs::write(plain.join("other"), b"other").expect("write other");
    fs::create_dir_all(&with_item).expect("create with_item");
    if collide {
        fs::write(plain.join("item"), b"file-data").expect("write colliding file");
        fs::create_dir_all(with_item.join("item")).expect("create colliding directory");
        fs::write(with_item.join("item").join("child"), b"child").expect("write child");
    } else {
        fs::write(with_item.join("item"), b"file-data").expect("write item");
    }

    let dest_root = temp.path().join("dest");
    let item = dest_root.join("item");
    fs::create_dir_all(&item).expect("create conflicting directory");
    if populated {
        fs::write(item.join("old"), b"old").expect("write old");
    }

    let mut operands: Vec<_> = [plain, with_item]
        .into_iter()
        .map(|source| {
            let mut operand = source.into_os_string();
            operand.push(std::path::MAIN_SEPARATOR.to_string());
            operand
        })
        .collect();
    operands.push(dest_root.clone().into_os_string());
    let exit_code = LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(LocalCopyExecution::Apply, options)
        .map_or_else(|error| error.exit_code(), |_| 0);
    assert_eq!(
        fs::read(dest_root.join("other")).expect("read other"),
        b"other",
        "the other source still lands"
    );
    (temp, item, exit_code)
}

/// A name only one source holds makes way exactly as in a single-source copy.
/// Skipping it leaves the file uncopied at exit 0.
///
/// upstream: generator.c:2595-2623 calls `delete_item()` whatever the number of
/// operands; DEL_RECURSE comes from --delete or --force alone.
#[test]
fn a_file_from_one_of_two_sources_makes_way() {
    let delete = LocalCopyOptions::default().delete(true);
    let force = LocalCopyOptions::default().force_replacements(true);
    for (name, populated, options) in [
        (
            "no option, empty directory",
            false,
            LocalCopyOptions::default(),
        ),
        ("--delete, empty directory", false, delete.clone()),
        ("--delete, populated directory", true, delete),
        ("--force, populated directory", true, force),
    ] {
        let (_temp, item, exit_code) = copy_two_sources_over_a_directory(false, populated, options);
        assert_eq!(exit_code, 0, "{name}");
        assert_eq!(
            fs::read(&item).unwrap_or_else(|error| panic!("{name}: item not copied: {error}")),
            b"file-data",
            "{name}"
        );
    }
}

/// Without --delete or --force a populated directory is refused, never emptied,
/// and the run says so with exit 23.
///
/// upstream: delete.c:380-396 prints "could not make way for new regular file".
#[test]
fn a_file_from_one_of_two_sources_does_not_empty_a_directory_unasked() {
    let (_temp, item, exit_code) =
        copy_two_sources_over_a_directory(false, true, LocalCopyOptions::default());
    assert_eq!(exit_code, 23, "the file was not copied");
    assert_eq!(fs::read(item.join("old")).expect("old stays"), b"old");
}

/// The control: when the other source holds a DIRECTORY of that name, the file
/// is dropped from the list and never makes way, under any option.
///
/// upstream: flist.c:3709-3728 flist_sort_and_clean().
#[test]
fn a_directory_from_another_source_wins_over_a_file() {
    for options in [
        LocalCopyOptions::default(),
        LocalCopyOptions::default().delete(true),
        LocalCopyOptions::default().force_replacements(true),
    ] {
        let (_temp, item, exit_code) = copy_two_sources_over_a_directory(true, false, options);
        assert_eq!(exit_code, 0);
        assert_eq!(
            fs::read(item.join("child")).expect("the directory's contents land"),
            b"child"
        );
    }
}

/// The same rule under --relative, where the two names meet through the `/./`
/// marker. Both operand orders keep the directory and its contents.
///
/// upstream: flist.c:3709-3728 flist_sort_and_clean().
#[test]
fn a_directory_from_another_relative_source_wins_over_a_file() {
    for directory_first in [false, true] {
        for options in [
            LocalCopyOptions::default(),
            LocalCopyOptions::default().delete(true),
        ] {
            let temp = tempdir().expect("tempdir");
            let with_file = temp.path().join("f");
            let with_dir = temp.path().join("d");
            fs::create_dir_all(&with_file).expect("create f");
            fs::write(with_file.join("x"), b"file-data").expect("write file");
            fs::create_dir_all(with_dir.join("x")).expect("create d/x");
            fs::write(with_dir.join("x").join("child"), b"child").expect("write child");
            let dest_root = temp.path().join("dest");
            fs::create_dir_all(dest_root.join("x")).expect("create dest/x");
            fs::write(dest_root.join("x").join("old"), b"old").expect("write old");

            let mut operands: Vec<_> = [&with_file, &with_dir]
                .into_iter()
                .map(|root| root.join(".").join("x").into_os_string())
                .collect();
            if directory_first {
                operands.reverse();
            }
            operands.push(dest_root.clone().into_os_string());
            LocalCopyPlan::from_operands(&operands)
                .expect("plan")
                .execute_with_options(LocalCopyExecution::Apply, options.relative_paths(true))
                .unwrap_or_else(|error| {
                    panic!("directory_first={directory_first}: the file is dropped: {error}")
                });
            assert_eq!(
                fs::read(dest_root.join("x").join("child")).expect("the directory's contents stay"),
                b"child",
                "directory_first={directory_first}"
            );
        }
    }
}

/// The same rule when the directory is a symlink the options follow: the list
/// holds it as a directory.
///
/// upstream: flist.c:3709-3728 flist_sort_and_clean().
#[cfg(unix)]
#[test]
fn a_followed_symlink_to_a_directory_wins_over_a_file() {
    for options in [
        LocalCopyOptions::default(),
        LocalCopyOptions::default().delete(true),
    ] {
        // The link is met inside a source directory, or is the operand itself.
        for (options, below) in [
            (options.clone().copy_links(true), ""),
            (options.clone().copy_links(true), "x"),
            (options.clone().links(true).copy_dirlinks(true), ""),
            (options.links(true).copy_dirlinks(true), "x"),
        ] {
            let temp = tempdir().expect("tempdir");
            let with_link = temp.path().join("l");
            let with_file = temp.path().join("f");
            let target = temp.path().join("target");
            for dir in [&with_link, &with_file, &target] {
                fs::create_dir_all(dir).expect("create source directory");
            }
            fs::write(target.join("child"), b"child").expect("write child");
            std::os::unix::fs::symlink(&target, with_link.join("x")).expect("create symlink");
            fs::write(with_file.join("x"), b"file-data").expect("write file");
            let dest_root = temp.path().join("dest");
            fs::create_dir_all(dest_root.join("x")).expect("create dest/x");
            fs::write(dest_root.join("x").join("old"), b"old").expect("write old");

            let operands = [
                with_link.join(below).into_os_string(),
                with_file.join("").into_os_string(),
                dest_root.clone().into_os_string(),
            ];
            LocalCopyPlan::from_operands(&operands)
                .expect("plan")
                .execute_with_options(LocalCopyExecution::Apply, options)
                .expect("the file is dropped, not refused");
            assert_eq!(
                fs::read(dest_root.join("x").join("child")).expect("the directory's contents stay"),
                b"child",
                "operand below the source directory: {below:?}"
            );
        }
    }
}

#[test]
fn force_dry_run_does_not_modify_directory() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"replacement").expect("write source");

    let destination = temp.path().join("dest").join("item");
    fs::create_dir_all(destination.join("inner")).expect("create dest dir structure");
    fs::write(destination.join("inner/keep.txt"), b"keep").expect("write keep");

    let operands = vec![
        source.into_os_string(),
        temp.path().join("dest").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::DryRun,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("dry-run succeeds");

    assert!(
        destination.is_dir(),
        "directory should not be modified in dry-run"
    );
    assert_eq!(
        fs::read(destination.join("inner/keep.txt")).expect("read"),
        b"keep"
    );
}

#[test]
fn force_dry_run_make_room_for_empty_directory_is_silent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"replacement").expect("write source");

    let destination = temp.path().join("dest");
    fs::create_dir_all(destination.join("item")).expect("create dest dir");

    let operands = vec![source.into_os_string(), destination.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .force_replacements(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    let summary = report.summary();
    // upstream: generator.c:2595-2612 clears the conflicting directory with
    // DEL_FOR_FILE; delete.c:401 delete_item() removes the make-room target
    // silently and uncounted. An empty directory has no contents to recurse
    // over, so no deletion is itemized or counted.
    assert_eq!(
        summary.items_deleted(),
        0,
        "make-room removal of an empty directory is silent and uncounted"
    );
    assert_eq!(summary.files_copied(), 1, "should report one file copy");
}

#[cfg(unix)]
#[test]
fn force_symlink_replaces_non_empty_directory() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let link_target = temp.path().join("target.txt");
    fs::write(&link_target, b"target").expect("write target");

    let source_link = temp.path().join("link");
    symlink(&link_target, &source_link).expect("create symlink");

    let destination = temp.path().join("dest").join("link");
    fs::create_dir_all(destination.join("contents")).expect("create dest dir");
    fs::write(destination.join("contents/file.txt"), b"old").expect("write file");

    let operands = vec![
        source_link.into_os_string(),
        temp.path().join("dest").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .links(true)
            .force_replacements(true),
    )
    .expect("forced replacement succeeds");

    let metadata = fs::symlink_metadata(&destination).expect("dest metadata");
    assert!(
        metadata.file_type().is_symlink(),
        "directory should be replaced by symlink"
    );
    assert_eq!(fs::read_link(&destination).expect("read link"), link_target);
}

// upstream: generator.c:2951-2965 atomic_create() - `dir_in_the_way` forces
// `skip_atomic`, so a directory obstacle takes the `delete_item()` arm whether
// or not --backup is set, and `del_opts` selects only the RECURSION. An EMPTY
// directory is therefore rmdir'd and the symlink created in its place at exit
// 0, with no --force.
//
// This cell used to assert that the run FAILED with the oc-only
// `ReplaceDirectoryWithSymlink` argument error. Upstream has no such error and
// never aborts a run for an obstacle; a POPULATED directory is refused per
// entry at exit 23 instead (tests/local_directory_obstacle_removal.rs pins
// that half end to end). Measured against rsync 3.5.0.
#[cfg(unix)]
#[test]
fn force_disabled_symlink_replaces_an_empty_directory_in_recursive_copy() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    let link_target = temp.path().join("target.txt");
    fs::write(&link_target, b"target").expect("write target");
    symlink(&link_target, source_root.join("link")).expect("create symlink");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(dest_root.join("link")).expect("create conflicting directory");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .links(true)
            .force_replacements(false),
    )
    .expect("an empty directory obstacle is rmdir'd, not refused");

    assert_eq!(
        fs::read_link(dest_root.join("link")).expect("the symlink must replace the directory"),
        link_target,
    );
}

// Creates no socket, so the Apple exclusion the neighbouring socket tests
// carry does not apply: mkfifo_for_tests has an Apple arm and force-replacing
// a populated directory is not platform-specific. Without this, replacing a
// NON-EMPTY directory with a FIFO is covered on no Apple platform - the
// macOS-running execute_fifo_replaces_directory_when_force_enabled uses an
// empty one, so the recursive-removal half goes untested there.
#[cfg(unix)]
#[test]
fn force_fifo_replaces_non_empty_directory() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_fifo = temp.path().join("source.pipe");
    mkfifo_for_tests(&source_fifo, 0o600).expect("mkfifo");

    let destination = temp.path().join("dest").join("source.pipe");
    fs::create_dir_all(destination.join("subdir")).expect("create dest dir");
    fs::write(destination.join("subdir/file.txt"), b"old").expect("write file");

    let operands = vec![
        source_fifo.into_os_string(),
        temp.path().join("dest").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .specials(true)
            .force_replacements(true),
    )
    .expect("forced replacement succeeds");

    let metadata = fs::symlink_metadata(&destination).expect("dest metadata");
    assert!(
        metadata.file_type().is_fifo(),
        "directory should be replaced by FIFO"
    );
}

#[test]
fn force_handles_multiple_type_conflicts_in_one_copy() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");

    // Source: "alpha" is a file, "beta" is a directory
    fs::write(source_root.join("alpha"), b"alpha-file").expect("write alpha");
    fs::create_dir_all(source_root.join("beta")).expect("create beta dir");
    fs::write(source_root.join("beta/inside.txt"), b"inside").expect("write inside");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Destination: "alpha" is a directory, "beta" is a file (opposite types)
    fs::create_dir_all(dest_root.join("alpha/child")).expect("create alpha dir");
    fs::write(dest_root.join("alpha/child/deep.txt"), b"deep").expect("write deep");
    fs::write(dest_root.join("beta"), b"beta-file").expect("write beta");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("forced replacement with multiple conflicts succeeds");

    assert!(
        dest_root.join("alpha").is_file(),
        "alpha: directory should become file"
    );
    assert_eq!(
        fs::read(dest_root.join("alpha")).expect("read alpha"),
        b"alpha-file"
    );

    assert!(
        dest_root.join("beta").is_dir(),
        "beta: file should become directory"
    );
    assert_eq!(
        fs::read(dest_root.join("beta/inside.txt")).expect("read inside"),
        b"inside"
    );
}

#[test]
fn force_replaces_file_in_parent_path_with_directory() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("parent/child")).expect("create source tree");
    fs::write(source_root.join("parent/child/file.txt"), b"nested").expect("write nested");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    // Create "parent" as a file at the destination, blocking directory creation
    fs::write(dest_root.join("parent"), b"blocker").expect("write blocker file");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().force_replacements(true),
    )
    .expect("forced replacement of parent path succeeds");

    assert!(
        dest_root.join("parent").is_dir(),
        "parent file should become directory"
    );
    assert_eq!(
        fs::read(dest_root.join("parent/child/file.txt")).expect("read nested"),
        b"nested"
    );
}

#[test]
fn force_replacement_counts_deletion() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("item");
    fs::write(&source, b"new-content").expect("write source");

    let dest_root = temp.path().join("dest");
    let destination = dest_root.join("item");
    fs::create_dir_all(destination.join("old-contents")).expect("create dest dir");
    fs::write(destination.join("old-contents/file.txt"), b"old").expect("write old");

    let operands = vec![source.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .force_replacements(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("forced replacement succeeds");

    let summary = report.summary();
    // upstream: the make-room removal of the conflicting directory node is
    // silent (DEL_FOR_FILE), but delete.c:151 delete_dir_contents() recurses
    // with DEL_MAKE_ROOM stripped, so its non-empty contents are counted like
    // ordinary deletions.
    assert!(
        summary.items_deleted() >= 1,
        "should count the conflicting directory's contents as deletions"
    );
    assert_eq!(summary.files_copied(), 1, "should count the file copy");
}

#[test]
fn force_with_no_type_conflict_copies_normally() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    // No conflicting entries at destination

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().force_replacements(true),
        )
        .expect("copy succeeds");

    assert!(dest_root.join("source").join("file.txt").is_file());
    assert_eq!(
        fs::read(dest_root.join("source").join("file.txt")).expect("read"),
        b"content"
    );
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 0, "no deletions when no conflict");
}

#[test]
fn force_overwrite_file_with_file_is_normal_copy() {
    // When source and destination are both files, --force should not trigger
    // any directory removal. Use --ignore-times to ensure the copy happens
    // even if timestamps match.
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("file.txt");
    fs::write(&source, b"new-content").expect("write source");

    let destination = temp.path().join("dest.txt");
    fs::write(&destination, b"old-content").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .force_replacements(true)
                .ignore_times(true),
        )
        .expect("copy succeeds");

    assert_eq!(fs::read(&destination).expect("read"), b"new-content");
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        summary.items_deleted(),
        0,
        "no force deletion needed for same-type overwrite"
    );
}

/// A make-room clear grants u+w to each owned read-only directory it lists
/// (delete.c:229-230), so rsync 3.5.2 replaces a 0555 tree holding a 0555
/// subdirectory with the incoming file and exits 0.
#[cfg(unix)]
#[test]
fn delete_replaces_a_read_only_directory_tree_with_a_file() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("src");
    fs::create_dir_all(&source).expect("create source");
    fs::write(source.join("d"), b"replacement").expect("write source");

    let destination = temp.path().join("dst");
    fs::create_dir_all(destination.join("d/s")).expect("create obstacle");
    fs::write(destination.join("d/f"), b"f").expect("write f");
    fs::write(destination.join("d/s/g"), b"g").expect("write g");
    for dir in ["d/s", "d"] {
        fs::set_permissions(destination.join(dir), fs::Permissions::from_mode(0o555))
            .expect("chmod");
    }

    let mut source_operand = source.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, destination.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().delete(true),
    )
    .expect("make room succeeds");

    assert_eq!(
        fs::read(destination.join("d")).expect("read replacement"),
        b"replacement"
    );
}

/// A file that `--max-size` or `--min-size` leaves out must not remove the
/// directory at its name: nothing would be written in its place, so the
/// directory's contents would simply be lost.
///
/// upstream: generator.c:2562-2577 leaves for `cleanup` before the make-way
/// `delete_item()` at generator.c:2595-2623.
#[test]
fn a_file_outside_the_size_limits_leaves_the_directory_at_its_name() {
    let force = LocalCopyOptions::default().force_replacements(true);
    for (limit, options) in [
        ("max", force.clone().max_file_size(Some(1))),
        ("min", force.min_file_size(Some(1000))),
    ] {
        for populated in [true, false] {
            let temp = tempdir().expect("tempdir");
            let source_root = temp.path().join("source");
            fs::create_dir_all(&source_root).expect("create source root");
            fs::write(source_root.join("item"), b"file-data").expect("write source file");
            let obstacle = temp.path().join("dest").join("item");
            fs::create_dir_all(&obstacle).expect("create conflicting directory");
            if populated {
                fs::write(obstacle.join("old"), b"old").expect("write old");
            }

            let mut source_operand = source_root.into_os_string();
            source_operand.push(std::path::MAIN_SEPARATOR.to_string());
            let operands = vec![source_operand, temp.path().join("dest").into_os_string()];
            let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
            plan.execute_with_options(LocalCopyExecution::Apply, options.clone())
                .expect("a size skip is not an error");

            assert!(
                obstacle.is_dir(),
                "{limit}, populated={populated}: the directory must stay"
            );
            assert_eq!(
                obstacle.join("old").exists(),
                populated,
                "{limit}, populated={populated}: its contents must stay"
            );
        }
    }
}
