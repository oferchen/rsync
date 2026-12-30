//! Receiver directory passes under a destination parent swapped after entry.
//!
//! Upstream resolves every per-entry operation against the destination it
//! entered once (`main.c` `get_local_name()` -> `change_dir()`), through the
//! held parent descriptor or a beneath-only walk (`syscall.c:4416`
//! `held_dfd_for()`, `util1.c:214-265` `make_path()`). A directory inside the
//! destination replaced by a symlink to a path outside it must therefore never
//! carry a create, chmod or utimes out of the tree.
//!
//! Each test opens the sandbox on the destination, then swaps `dest/a` for a
//! symlink to `outside/` and runs one receiver pass. The bait under `outside/`
//! must be untouched.
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use filetime::FileTime;
use protocol::ProtocolVersion;
use protocol::flist::FileEntry;

use super::super::ReceiverContext;
use super::support::{TestDeletionWriter, test_handshake};
use crate::config::ServerConfig;
use crate::flags::ParsedServerFlags;
use crate::role::ServerRole;

fn receiver(entries: Vec<FileEntry>) -> ReceiverContext {
    let config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        flag_string: "-lptDre.".to_owned(),
        flags: ParsedServerFlags {
            links: true,
            perms: true,
            times: true,
            devices: true,
            specials: true,
            recursive: true,
            ..Default::default()
        },
        args: vec![OsString::from(".")],
        ..Default::default()
    };
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list = entries.into();
    ctx
}

/// Opens the sandbox on `dest/`, then replaces `dest/a` with a symlink to
/// `outside/`. Returns the sandbox and the `outside/` path.
fn sandbox_then_swap(root: &Path) -> (fast_io::DirSandbox, std::path::PathBuf) {
    let dest = root.join("dest");
    let outside = root.join("outside");
    fs::create_dir_all(dest.join("a")).unwrap();
    fs::create_dir(&outside).unwrap();
    let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();
    fs::remove_dir(dest.join("a")).unwrap();
    symlink(&outside, dest.join("a")).unwrap();
    (sandbox, outside)
}

#[test]
fn a_special_under_a_swapped_parent_creates_nothing_outside() {
    let tmp = tempfile::tempdir().unwrap();
    let (sandbox, outside) = sandbox_then_swap(tmp.path());
    let ctx = receiver(vec![FileEntry::new_fifo("a/x/pipe".into(), 0o640)]);

    let _ = ctx.create_specials_in_range(
        0..1,
        &tmp.path().join("dest"),
        None,
        None,
        Some(&sandbox),
        &mut TestDeletionWriter,
    );

    assert!(
        fs::symlink_metadata(outside.join("x")).is_err(),
        "make_path() for the special's parent followed the swapped symlink"
    );
}

#[test]
fn a_symlink_under_a_swapped_parent_creates_nothing_outside() {
    let tmp = tempfile::tempdir().unwrap();
    let (sandbox, outside) = sandbox_then_swap(tmp.path());
    let ctx = receiver(vec![FileEntry::new_symlink(
        "a/x/link".into(),
        0o777,
        "target".into(),
    )]);

    let _ = ctx.create_symlinks_in_range(
        0..1,
        &tmp.path().join("dest"),
        Some(&sandbox),
        &mut TestDeletionWriter,
    );

    assert!(
        fs::symlink_metadata(outside.join("x")).is_err(),
        "make_path() for the symlink's parent followed the swapped symlink"
    );
}

/// `touch_up_dirs()` re-applies a read-only mode and the sender's mtime to
/// `a/b`; with `a` swapped, neither may reach `outside/b`.
#[test]
fn touch_up_dirs_never_retouches_a_directory_outside_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let (sandbox, outside) = sandbox_then_swap(tmp.path());
    let bait = outside.join("b");
    fs::create_dir(&bait).unwrap();
    fs::set_permissions(&bait, fs::Permissions::from_mode(0o755)).unwrap();
    let bait_mtime = FileTime::from_unix_time(5_000_000, 0);
    test_support::file_times::set_file_mtime(&bait, bait_mtime).unwrap();

    let mut dir = FileEntry::new_directory("a/b".into(), 0o555);
    dir.set_mtime(1_000_000, 0);
    let ctx = receiver(vec![dir]);

    ctx.touch_up_dirs(
        &tmp.path().join("dest"),
        Some(&sandbox),
        &mut TestDeletionWriter,
        &crate::receiver::directory::FailedDirectories::new(),
    );

    let meta = fs::metadata(&bait).unwrap();
    assert_eq!(
        test_support::file_times::mtime_of(&meta),
        bait_mtime,
        "touch_up_dirs() re-timed a directory outside the destination"
    );
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o755,
        "touch_up_dirs() chmodded a directory outside the destination"
    );
}

/// Non-vacuity companion: the same pass through an intact `a/` does retouch
/// `a/b`, so the refusal above is a real defence and not a pass that never
/// acts.
#[test]
fn touch_up_dirs_retouches_a_nested_directory_inside_the_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir_all(dest.join("a/b")).unwrap();
    let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();

    let mut dir = FileEntry::new_directory("a/b".into(), 0o555);
    dir.set_mtime(1_000_000, 0);
    let ctx = receiver(vec![dir]);

    ctx.touch_up_dirs(
        &dest,
        Some(&sandbox),
        &mut TestDeletionWriter,
        &crate::receiver::directory::FailedDirectories::new(),
    );

    let meta = fs::metadata(dest.join("a/b")).unwrap();
    assert_eq!(
        test_support::file_times::mtime_of(&meta),
        FileTime::from_unix_time(1_000_000, 0)
    );
    if !metadata::am_root() {
        assert_eq!(meta.permissions().mode() & 0o777, 0o555);
    }
    fs::set_permissions(dest.join("a/b"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// WHY: `--ignore-existing` leaves a symlink that has the name of a directory in
/// place and goes on with the entries below it. The symlink is resolved again
/// for each of them: once it leaves the destination, nothing is requested.
#[test]
fn a_kept_symlink_that_moves_outside_is_refused_for_the_files_below() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(dest.join("in")).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink("in", dest.join("sub")).unwrap();
    let sandbox = fast_io::DirSandbox::open_root(&dest).unwrap();

    let mut ctx = receiver(vec![
        FileEntry::new_directory("sub".into(), 0o755),
        FileEntry::new_file("sub/g".into(), 4, 0o100644),
    ]);
    ctx.config.file_selection.ignore_existing = true;
    let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
    let mut failed = crate::receiver::directory::FailedDirectories::new();
    let kept = ctx
        .create_directory_incremental(
            &dest,
            &ctx.file_list[0],
            &mut writer,
            &metadata::MetadataOptions::default(),
            &mut failed,
            None,
            None,
            Some(&sandbox),
        )
        .unwrap();
    assert!(kept.is_none() && failed.is_kept("sub"));

    let mut requested = || {
        ctx.build_files_to_transfer(
            &mut writer,
            &dest,
            Some(&sandbox),
            &metadata::MetadataOptions::default(),
            Some(&failed),
            &mut Vec::new(),
            &mut crate::receiver::stats::TransferStats::default(),
            None,
            None,
        )
        .unwrap()
        .len()
    };
    assert_eq!(
        requested(),
        1,
        "a symlink inside the destination is followed"
    );

    fs::remove_file(dest.join("sub")).unwrap();
    symlink(&outside, dest.join("sub")).unwrap();
    assert_eq!(requested(), 0, "a symlink that leaves it is refused");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

/// The time an entry outside the destination has before a pass, and the one
/// the sender asks for.
const BAIT_TIME: i64 = 5_000_000;
const SENT_TIME: i64 = 1_000_000;

/// Creates the up-to-date entry `name` in `dir`: the passes then create nothing
/// and only stamp it, so the attribute step alone decides what happens.
fn plant_up_to_date(dir: &Path, name: &str) {
    let path = dir.join(name);
    if name == "link" {
        symlink("target", &path).unwrap();
    } else {
        metadata::create_fifo_node_from_parts(&path, 0o600, false, false).unwrap();
    }
    let time = FileTime::from_unix_time(BAIT_TIME, 0);
    test_support::file_times::set_symlink_file_times(&path, time, time).unwrap();
}

/// Runs the symlink and the special pass for `a/link` and `a/pipe` below
/// `dest`, with the root the pipeline setup records. No sandbox is passed: it
/// would refuse a swapped `a` before the attribute step is reached.
fn stamp_below(dest: &Path, keep_dirlinks: bool) {
    let mut link = FileEntry::new_symlink("a/link".into(), 0o777, "target".into());
    let mut pipe = FileEntry::new_fifo("a/pipe".into(), 0o640);
    link.set_mtime(SENT_TIME, 0);
    pipe.set_mtime(SENT_TIME, 0);
    let mut ctx = receiver(vec![link, pipe]);
    ctx.config.flags.keep_dirlinks = keep_dirlinks;
    ctx.destination_root = Some(std::sync::Arc::new(metadata::DestinationRoot::new(
        dest.to_path_buf(),
    )));
    ctx.create_symlinks_in_range(0..1, dest, None, &mut TestDeletionWriter)
        .unwrap();
    ctx.create_specials_in_range(1..2, dest, None, None, None, &mut TestDeletionWriter)
        .unwrap();
}

fn time_and_mode(path: &Path) -> (i64, u32) {
    let meta = fs::symlink_metadata(path).unwrap();
    (
        test_support::file_times::mtime_of(&meta).unix_seconds(),
        meta.permissions().mode() & 0o777,
    )
}

/// Trusting the destination the operator typed must not extend below it: with
/// `dest/a` swapped for a symlink out of the tree, the stamp of an entry in it
/// is refused, with and without `--keep-dirlinks`.
/// upstream: rsync.c:556 set_file_attrs() -> held_dfd_for().
#[test]
fn attributes_never_leave_the_tree_through_a_swapped_parent() {
    for keep_dirlinks in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (_sandbox, outside) = sandbox_then_swap(tmp.path());
        plant_up_to_date(&outside, "link");
        plant_up_to_date(&outside, "pipe");

        stamp_below(&tmp.path().join("dest"), keep_dirlinks);

        assert_eq!(
            time_and_mode(&outside.join("link")).0,
            BAIT_TIME,
            "keep_dirlinks={keep_dirlinks}: a symlink outside the tree was re-timed"
        );
        assert_eq!(
            time_and_mode(&outside.join("pipe")),
            (BAIT_TIME, 0o600),
            "keep_dirlinks={keep_dirlinks}: a FIFO outside the tree was changed"
        );
    }
}

/// Companion to the refusal above: the same pass does stamp the entries when
/// `a` is intact, although the operator reached `dest` through a symlink.
#[test]
fn attributes_reach_entries_below_a_symlinked_destination_path() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("disk/dest/a");
    fs::create_dir_all(&real).unwrap();
    symlink(tmp.path().join("disk"), tmp.path().join("data")).unwrap();
    plant_up_to_date(&real, "link");
    plant_up_to_date(&real, "pipe");

    stamp_below(&tmp.path().join("data/dest"), false);

    assert_eq!(time_and_mode(&real.join("link")).0, SENT_TIME);
    assert_eq!(time_and_mode(&real.join("pipe")), (SENT_TIME, 0o640));
}

/// `--chmod` leaves a symlink alone.
/// upstream: flist.c:1244 `chmod_modes && !S_ISLNK(mode)`.
#[test]
fn chmod_does_not_reach_a_symlink() {
    let mut ctx = receiver(Vec::new());
    ctx.config.chmod = Some(metadata::ChmodModifiers::parse("g+w").unwrap());
    assert!(ctx.symlink_metadata_options().chmod().is_none());
}
