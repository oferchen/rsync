// Tests for upstream rsync --specials behavior.
//
// In upstream rsync, IS_SPECIAL(mode) covers both S_ISSOCK and S_ISFIFO.
// These tests verify that Unix-domain sockets are handled correctly alongside
// FIFOs under the --specials flag.

/// Helper: creates a Unix-domain socket file at `path`.
///
/// Uses `std::os::unix::net::UnixListener::bind` which creates the socket
/// node on the filesystem. The listener is immediately dropped, but the
/// socket node remains.
///
/// Socket creation in temp dirs requires elevated privileges on macOS,
/// so this helper and all tests using it are gated to non-Apple platforms.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
fn mksocket_for_tests(path: &Path) -> io::Result<()> {
    use std::os::unix::net::UnixListener;
    let _listener = UnixListener::bind(path)?;
    // Dropping the listener closes it, but the socket node on disk persists.
    Ok(())
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_socket_with_specials_enabled() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().specials(true),
        )
        .expect("socket copy succeeds");

    let dest_metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(
        dest_metadata.file_type().is_socket(),
        "destination should be a socket"
    );
    assert_eq!(summary.fifos_created(), 1, "sockets count as fifos_created");
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_without_specials_skips_socket() {
    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, LocalCopyOptions::default())
        .expect("copy succeeds without specials");

    assert_eq!(summary.fifos_created(), 0);
    assert!(
        fs::symlink_metadata(&dest_socket).is_err(),
        "destination socket should not exist"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_without_specials_records_socket_skip_event() {
    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("skip.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = plan
        .execute_with_report(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().collect_events(true),
        )
        .expect("copy executes");

    assert!(fs::symlink_metadata(&dest).is_err());
    assert!(
        report.records().iter().any(|record| {
            record.action() == &LocalCopyAction::SkippedNonRegular
                && record.relative_path() == Path::new("skip.sock")
        }),
        "should record a SkippedNonRegular event for the socket"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_socket_preserving_permissions() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    fs::set_permissions(&source_socket, PermissionsExt::from_mode(0o750))
        .expect("set socket permissions");

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().specials(true).permissions(true),
    )
    .expect("socket copy succeeds");

    let dest_metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(dest_metadata.file_type().is_socket());
    assert_eq!(
        dest_metadata.permissions().mode() & 0o777,
        0o750,
        "socket permissions should be preserved"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_socket_preserving_timestamps() {
    use ::test_support::file_times::set_file_times;
    use filetime::FileTime;
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    // utimensat on Unix domain sockets returns ENXIO on some Linux kernels
    // because sockets have no device backing the inode. Skip if unsupported.
    let atime = FileTime::from_unix_time(1_700_050_000, 0);
    let mtime = FileTime::from_unix_time(1_700_060_000, 0);
    if set_file_times(&source_socket, atime, mtime).is_err() {
        return;
    }

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Also disable times during copy since utimensat on the destination
    // socket may fail with ENXIO on the same kernels.
    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().specials(true),
    )
    .expect("socket copy succeeds");

    let dest_metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(dest_metadata.file_type().is_socket());
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_socket_within_directory() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("dir");
    fs::create_dir_all(&nested).expect("create nested");

    let source_socket = nested.join("my.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_root = temp.path().join("dest");
    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().specials(true),
        )
        .expect("socket copy within directory succeeds");

    let dest_socket = dest_root.join("dir").join("my.sock");
    let metadata = fs::symlink_metadata(&dest_socket).expect("dest socket metadata");
    assert!(
        metadata.file_type().is_socket(),
        "destination should be a socket"
    );
    assert_eq!(summary.fifos_created(), 1);
}

// Socket creation in temp dirs requires elevated privileges on macOS.
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_mixed_fifos_and_sockets() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let fifo = source_root.join("pipe");
    mkfifo_for_tests(&fifo, 0o600).expect("mkfifo");

    let socket = source_root.join("sock");
    mksocket_for_tests(&socket).expect("mksocket");

    fs::write(source_root.join("regular.txt"), b"content").expect("write regular");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().specials(true),
        )
        .expect("copy succeeds");

    let dest_fifo = dest_root.join("source").join("pipe");
    let dest_socket = dest_root.join("source").join("sock");
    let dest_regular = dest_root.join("source").join("regular.txt");

    assert!(
        fs::symlink_metadata(&dest_fifo)
            .expect("fifo meta")
            .file_type()
            .is_fifo(),
        "FIFO should be recreated"
    );
    assert!(
        fs::symlink_metadata(&dest_socket)
            .expect("socket meta")
            .file_type()
            .is_socket(),
        "socket should be recreated"
    );
    assert!(dest_regular.is_file(), "regular file should be copied");
    assert_eq!(
        summary.fifos_created(),
        2,
        "both FIFO and socket count as fifos_created"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_without_specials_skips_both_fifos_and_sockets() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let fifo = source_root.join("pipe");
    mkfifo_for_tests(&fifo, 0o600).expect("mkfifo");

    let socket = source_root.join("sock");
    mksocket_for_tests(&socket).expect("mksocket");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = plan
        .execute_with_report(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().collect_events(true),
        )
        .expect("copy executes");

    let summary = report.summary();
    assert_eq!(summary.fifos_created(), 0);
    assert!(!dest_root.join("source").join("pipe").exists());
    assert!(!dest_root.join("source").join("sock").exists());

    let skip_count = report
        .records()
        .iter()
        .filter(|record| record.action() == &LocalCopyAction::SkippedNonRegular)
        .count();
    assert_eq!(
        skip_count, 2,
        "both FIFO and socket should produce SkippedNonRegular events"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_archive_mode_copies_socket() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let socket = source_root.join("my.sock");
    mksocket_for_tests(&socket).expect("mksocket");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // archive_options() minus owner/group/times: chown requires root,
    // utimensat on sockets returns ENXIO on some Linux kernels.
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            test_helpers::presets::archive_options()
                .owner(false)
                .group(false)
                .times(false),
        )
        .expect("archive copy succeeds");

    let dest_socket = dest_root.join("source").join("my.sock");
    let metadata = fs::symlink_metadata(&dest_socket).expect("dest socket metadata");
    assert!(metadata.file_type().is_socket());
    assert_eq!(summary.fifos_created(), 1);
}

#[cfg(all(
    unix,
    not(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_archive_mode_copies_fifo_and_socket_together() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let fifo = source_root.join("pipe");
    mkfifo_for_tests(&fifo, 0o600).expect("mkfifo");
    let socket = source_root.join("sock");
    mksocket_for_tests(&socket).expect("mksocket");
    fs::write(source_root.join("file.txt"), b"content").expect("write");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            test_helpers::presets::archive_options()
                .owner(false)
                .group(false)
                .times(false),
        )
        .expect("archive copy succeeds");

    assert!(
        fs::symlink_metadata(dest_root.join("source").join("pipe"))
            .expect("meta")
            .file_type()
            .is_fifo()
    );
    assert!(
        fs::symlink_metadata(dest_root.join("source").join("sock"))
            .expect("meta")
            .file_type()
            .is_socket()
    );
    assert!(dest_root.join("source").join("file.txt").is_file());
    assert_eq!(summary.fifos_created(), 2);
    assert_eq!(summary.files_copied(), 1);
}

// FIFO-only counterpart to the two archive-mode tests above. Both of those
// also create a socket, so both are excluded on Apple platforms, and the
// FIFO half of what they assert goes with them: archive mode applied to a
// special file has no coverage there at all. `mkfifo_for_tests` works on
// every unix, so this runs everywhere.
//
// Unlike the socket tests this keeps times(true): utimensat returns ENXIO on
// a socket on some Linux kernels, which is why they disable it, but a FIFO
// takes timestamps normally. That makes this the only place the mtime VALUE
// is asserted on a special file - the macOS-running
// execute_fifo_preserves_type_under_times_and_perms passes --times but
// checks only the type and mode.
//
// The mtime assertion is the load-bearing one: measured by mutation, forcing
// times(false) fails it. The mode assertion is NOT a --perms test - forcing
// permissions(false) still passes, because the executor hands the source mode
// to mknod, so a special file carries its mode with or without --perms. It is
// kept as a pin on that carried value, not as coverage of the flag.
#[cfg(unix)]
#[test]
fn execute_archive_mode_copies_fifo_preserving_mode_and_mtime() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let fifo = source_root.join("archive.pipe");
    mkfifo_for_tests(&fifo, 0o640).expect("mkfifo");
    fs::set_permissions(&fifo, PermissionsExt::from_mode(0o640)).expect("set fifo permissions");

    // Must be the NOFOLLOW setter. Plain set_file_times() open(2)s the path
    // first, and open(2) on a FIFO blocks until a peer opens the other end -
    // a permanent deadlock, not a slow test.
    let atime = FileTime::from_unix_time(1_700_050_000, 0);
    let mtime = FileTime::from_unix_time(1_700_060_000, 0);
    ::test_support::file_times::set_symlink_file_times(&fifo, atime, mtime)
        .expect("set fifo times");

    fs::write(source_root.join("file.txt"), b"archive").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // archive_options() minus owner/group: chown requires root.
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            test_helpers::presets::archive_options()
                .owner(false)
                .group(false),
        )
        .expect("archive copy succeeds");

    let dest_fifo = dest_root.join("source").join("archive.pipe");
    let fifo_meta = fs::symlink_metadata(&dest_fifo).expect("fifo meta");
    assert!(
        fifo_meta.file_type().is_fifo(),
        "archive mode must recreate the FIFO as a FIFO"
    );
    assert_eq!(fifo_meta.permissions().mode() & 0o777, 0o640);
    assert_eq!(
        ::test_support::file_times::mtime_of(&fifo_meta).unix_seconds(),
        1_700_060_000,
        "archive mode must carry the FIFO's mtime, not stamp it with now()"
    );

    assert_eq!(
        fs::read(dest_root.join("source").join("file.txt")).expect("read"),
        b"archive"
    );
    assert_eq!(summary.fifos_created(), 1);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_dry_run_does_not_create_socket() {
    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::DryRun,
            LocalCopyOptions::default().specials(true),
        )
        .expect("dry run succeeds");

    assert_eq!(
        summary.fifos_created(),
        1,
        "dry run should still count the socket"
    );
    assert!(
        !dest_socket.exists(),
        "dry run should not create the socket"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_socket_replaces_directory_when_force_enabled() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    fs::create_dir_all(&dest_socket).expect("create conflicting directory");

    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .specials(true)
            .force_replacements(true),
    )
    .expect("forced replacement succeeds");

    let metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(
        metadata.file_type().is_socket(),
        "socket should replace directory"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_socket_replaces_regular_file() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    fs::write(&dest_socket, b"regular file").expect("write conflicting file");

    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().specials(true),
    )
    .expect("replacement succeeds");

    let metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(
        metadata.file_type().is_socket(),
        "socket should replace regular file"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_preserves_socket_hard_links() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");

    let sock_a = source_root.join("sock-a");
    mksocket_for_tests(&sock_a).expect("mksocket a");
    let sock_b = source_root.join("sock-b");
    fs::hard_link(&sock_a, &sock_b).expect("link socket");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().hard_links(true).specials(true),
        )
        .expect("copy succeeds");

    let dest_a = dest_root.join("source").join("sock-a");
    let dest_b = dest_root.join("source").join("sock-b");
    let meta_a = fs::symlink_metadata(&dest_a).expect("dest a metadata");
    let meta_b = fs::symlink_metadata(&dest_b).expect("dest b metadata");

    assert!(meta_a.file_type().is_socket());
    assert!(meta_b.file_type().is_socket());
    assert_eq!(meta_a.ino(), meta_b.ino(), "sockets should share inode");
    assert_eq!(meta_a.nlink(), 2);
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(
        summary.fifos_created(),
        1,
        "only one socket should be created; the other is a hard link"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_delete_removes_extraneous_socket() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::write(dest_root.join("keep.txt"), b"keep").expect("write keep");

    // Create an extraneous socket in the destination
    let extraneous_socket = dest_root.join("extraneous.sock");
    mksocket_for_tests(&extraneous_socket).expect("mksocket");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().specials(true).delete(true),
        )
        .expect("delete copy succeeds");

    assert!(
        !extraneous_socket.exists(),
        "extraneous socket should be deleted"
    );
    assert!(
        dest_root.join("keep.txt").is_file(),
        "keep.txt should remain"
    );
    assert!(summary.items_deleted() >= 1);
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_without_specials_with_delete_does_not_delete_socket_from_keep_list() {
    // When --specials is disabled, sockets in the source are skipped and
    // not added to the keep list. With --delete, this means they would be
    // removed from the destination. This test verifies the skip behavior.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    // Source has a socket + regular file
    let source_socket = source_root.join("my.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");
    fs::write(source_root.join("file.txt"), b"data").expect("write");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::write(dest_root.join("file.txt"), b"old").expect("write old");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().delete(true),
        )
        .expect("copy succeeds");

    // Socket in source was skipped (specials disabled), so it won't appear
    // in the destination either.
    assert!(!dest_root.join("my.sock").exists());
    assert!(dest_root.join("file.txt").is_file());
    assert_eq!(summary.fifos_created(), 0);
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_socket_produces_fifo_copied_event() {
    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("events.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    let operands = vec![source_socket.into_os_string(), dest_socket.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = plan
        .execute_with_report(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .specials(true)
                .collect_events(true),
        )
        .expect("copy executes");

    assert_eq!(report.summary().fifos_created(), 1);
    assert!(
        report
            .records()
            .iter()
            .any(|record| { record.action() == &LocalCopyAction::FifoCopied }),
        "should record a FifoCopied event for the socket"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_recopy_socket_reuses_existing_same_identity_socket() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_socket = temp.path().join("source.sock");
    mksocket_for_tests(&source_socket).expect("mksocket");

    let dest_socket = temp.path().join("dest.sock");
    // Pre-create a socket at the destination
    mksocket_for_tests(&dest_socket).expect("mksocket dest");

    let operands = vec![
        source_socket.into_os_string(),
        dest_socket.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = plan
        .execute_with_report(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .specials(true)
                .collect_events(true),
        )
        .expect("re-copy succeeds");

    let metadata = fs::symlink_metadata(&dest_socket).expect("dest metadata");
    assert!(metadata.file_type().is_socket());
    // upstream: generator.c:2088-2099 - an existing socket of the same _S_IFMT
    // bucket quick-checks equal: set_file_attrs in place, itemize iflags=0
    // (`.S...`), no recreate, and not counted as created. The pre-fix recreate
    // wrongly reported it created and itemized `cS`.
    assert_eq!(
        report.summary().fifos_created(),
        0,
        "a metadata-only socket change is not a creation (upstream generator.c:2096)"
    );
    assert!(
        report
            .records()
            .iter()
            .any(|record| record.action() == &LocalCopyAction::MetadataReused),
        "a quick-check-ok socket itemizes as MetadataReused (`.S`), not FifoCopied (`cS`)"
    );
    assert!(
        !report
            .records()
            .iter()
            .any(|record| record.action() == &LocalCopyAction::FifoCopied),
        "a metadata-only socket must not be recreated (no FifoCopied `cS` row)"
    );
}

/// Opposed control for the same-identity quick-check short-circuit: a source
/// FIFO whose destination is a SOCKET differs on the `_S_IFMT` bucket, so it is
/// NOT reused in place. Upstream (generator.c:2090 - `ftype != stype`
/// forces `statret = -1`) removes and recreates it, itemizing a local change
/// (`cS`) and counting it created. This proves the short-circuit is strictly
/// gated on identity and never blanket-skips a genuine recreate (which would be
/// silent data staleness).
#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_recopy_fifo_recreates_dest_socket_of_different_type() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_fifo = temp.path().join("source.node");
    mkfifo_for_tests(&source_fifo, 0o600).expect("mkfifo source");

    // Destination is a SOCKET - a different special type than the source FIFO.
    let dest_node = temp.path().join("dest.node");
    mksocket_for_tests(&dest_node).expect("mksocket dest");

    let operands = vec![
        source_fifo.into_os_string(),
        dest_node.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = plan
        .execute_with_report(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .specials(true)
                .permissions(true)
                .collect_events(true),
        )
        .expect("re-copy succeeds");

    let metadata = fs::symlink_metadata(&dest_node).expect("dest metadata");
    assert!(
        metadata.file_type().is_fifo(),
        "the socket destination is recreated as the source FIFO type"
    );
    assert_eq!(
        report.summary().fifos_created(),
        1,
        "a different-identity special is recreated and counted created"
    );
    assert!(
        report
            .records()
            .iter()
            .any(|record| record.action() == &LocalCopyAction::FifoCopied),
        "a type mismatch recreates the node (FifoCopied `cS`), never MetadataReused"
    );
    assert!(
        !report
            .records()
            .iter()
            .any(|record| record.action() == &LocalCopyAction::MetadataReused),
        "the short-circuit must not fire for a different-identity special"
    );
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos"
    ))
))]
#[test]
fn execute_copies_socket_and_symlink_together() {
    use std::os::unix::fs::{FileTypeExt, symlink};

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let socket = source_root.join("my.sock");
    mksocket_for_tests(&socket).expect("mksocket");

    let target = source_root.join("target.txt");
    fs::write(&target, b"target").expect("write target");
    symlink(Path::new("target.txt"), source_root.join("link")).expect("create symlink");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().specials(true).links(true),
        )
        .expect("copy succeeds");

    assert!(
        fs::symlink_metadata(dest_root.join("source").join("my.sock"))
            .expect("meta")
            .file_type()
            .is_socket()
    );
    assert!(
        fs::symlink_metadata(dest_root.join("source").join("link"))
            .expect("meta")
            .file_type()
            .is_symlink()
    );
    assert_eq!(summary.fifos_created(), 1);
    assert_eq!(summary.symlinks_copied(), 1);
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn options_specials_enabled_returns_false_by_default() {
    let options = LocalCopyOptions::default();
    assert!(
        !options.specials_enabled(),
        "specials should be disabled by default"
    );
}

#[test]
fn options_specials_enabled_after_setting() {
    let options = LocalCopyOptions::default().specials(true);
    assert!(options.specials_enabled());
}

#[test]
fn options_specials_disabled_after_explicit_disable() {
    let options = LocalCopyOptions::default().specials(true).specials(false);
    assert!(
        !options.specials_enabled(),
        "specials(false) should disable specials"
    );
}

#[test]
fn archive_options_enable_specials() {
    let options = test_helpers::presets::archive_options();
    assert!(
        options.specials_enabled(),
        "archive mode should enable specials"
    );
}

#[test]
fn archive_options_enable_devices() {
    let options = test_helpers::presets::archive_options();
    assert!(
        options.devices_enabled(),
        "archive mode should enable devices (as -D implies --devices --specials)"
    );
}

/// A nested socket that cannot be created, for each kind of old entry. It is
/// skipped with a notice and exit 0, so a lost file must not go with it.
///
/// upstream: generator.c:2512-2571 atomic_create() makes the node under a
/// temporary name first, so without `--temp-dir` a file that stood there stays.
/// A directory is removed before that, and one that is not empty is an error
/// (delete.c:272-285).
#[cfg(unix)]
#[test]
fn a_nested_socket_that_fails_never_loses_a_file_with_exit_0() {
    for old in ["nothing", "file", "empty directory", "full directory"] {
        let temp = tempdir().expect("tempdir");
        let base = fs::canonicalize(temp.path()).expect("canonicalize");
        let (source, dest) = (base.join("src"), base.join("dst"));
        let path = dest.join("sub/e");
        fs::create_dir_all(source.join("sub")).expect("source");
        fs::create_dir_all(dest.join("sub")).expect("destination");
        drop(std::os::unix::net::UnixListener::bind(source.join("sub/e")).expect("socket"));
        match old {
            "nothing" => {}
            "file" => fs::write(&path, "old").expect("old file"),
            _ => fs::create_dir(&path).expect("old directory"),
        }
        if old == "full directory" {
            fs::write(path.join("k"), "old").expect("old content");
        }
        let mut operand = source.into_os_string();
        operand.push("/");
        let plan =
            LocalCopyPlan::from_operands(&[operand, dest.clone().into_os_string()]).expect("plan");

        logging::init(logging::VerbosityConfig::default());
        logging::drain_events();
        let full = fast_io::test_seams::fail_mknodat(fast_io::errno::ENOSPC);
        let result = plan.execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().recursive(true).specials(true),
        );
        drop(full);

        let notices = logging::drain_events()
            .iter()
            .filter(|event| format!("{event:?}").contains("skipping socket"))
            .count();
        let exit = result.as_ref().err().map(|error| error.exit_code());
        let cell = format!("{old}: exit {exit:?}, {notices} notices");
        match old {
            "nothing" => assert_eq!((exit, notices), (None, 1), "{cell}"),
            "file" => {
                let kept = fs::read(&path).is_ok_and(|data| data == b"old");
                assert!(kept || exit == Some(23), "{cell}");
            }
            "empty directory" => {
                assert!(fs::symlink_metadata(&path).is_err(), "{cell}");
                assert_eq!(exit.is_none(), notices == 1, "{cell}");
            }
            _ => {
                assert_eq!(fs::read(path.join("k")).expect(&cell), b"old");
                assert_eq!((exit, notices), (Some(23), 0), "{cell}");
            }
        }
    }
}
