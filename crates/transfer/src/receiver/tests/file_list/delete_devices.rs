//! Which destination filesystems a `-x --delete` pass may touch.
//!
//! `-x` promises that a transfer stays on the filesystems it was pointed at. A
//! delete pass that lists one directory too many breaks that promise silently:
//! the run exits 0 and files on another filesystem are gone. Upstream decides
//! per directory, in file-list order, from the devices of the top directories
//! reached so far (generator.c:377-387).
//!
//! The devices are injected through `mounted_devices`, so every cell runs
//! without mounting anything. `ROOT` is the destination root's filesystem.

use std::ffi::OsString;
use std::path::Path;

use protocol::CompatibilityFlags;
use protocol::flist::FileEntry;

use super::super::super::ReceiverContext;
use super::super::super::directory::FailedDirectories;
use super::super::super::directory::obstacle::MakeWayFor;
use super::super::super::file_list::DirFlist;
use super::super::super::stats::TransferStats;
use super::super::super::transfer::DeletePassPhase;
use super::super::support::{
    TestDeletionWriter, test_config, test_handshake, test_handshake_with_protocol,
};
use crate::config::ServerConfig;

const ROOT: u64 = 1;
const MOUNT: u64 = 2;
const OTHER: u64 = 3;

/// When the sweep decides and when it unlinks.
#[derive(Clone, Copy, Debug)]
enum Timing {
    Before,
    During,
    Delay,
    After,
}

const TIMINGS: [Timing; 4] = [Timing::Before, Timing::During, Timing::Delay, Timing::After];

fn config(dest: &Path, timing: Timing) -> ServerConfig {
    let mut config = test_config();
    config.flags.delete = true;
    config.flags.one_file_system = 1;
    config.args = vec![OsString::from(dest.as_os_str())];
    config.deletion.delete_before = matches!(timing, Timing::Before);
    config.deletion.delete_after = matches!(timing, Timing::After);
    config.deletion.late_delete = matches!(timing, Timing::Delay | Timing::After);
    config
}

/// An operand directory whose contents are sent.
fn top(name: &str) -> FileEntry {
    let mut entry = dir(name);
    entry.set_top_dir(true);
    entry
}

/// A directory reached by recursion.
fn dir(name: &str) -> FileEntry {
    FileEntry::new_directory(name.into(), 0o755)
}

/// A parent directory implied by `--relative`.
fn implied(name: &str) -> FileEntry {
    let mut entry = top(name);
    entry.set_content_dir(false);
    entry
}

/// Creates each file, and its parents, below `dest`.
fn populate(dest: &Path, files: &[&str]) {
    for file in files {
        let path = dest.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }
}

/// Puts the root on `ROOT` and each listed path on its own device.
fn mount(ctx: &mut ReceiverContext, dest: &Path, mounts: &[(&str, u64)]) {
    ctx.mounted_devices.insert(dest.to_path_buf(), ROOT);
    for (path, device) in mounts {
        ctx.mounted_devices.insert(dest.join(path), *device);
    }
}

fn receiver(config: ServerConfig, list: Vec<FileEntry>) -> ReceiverContext {
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list = list.into();
    ctx
}

/// Runs the whole-list sweep at the phase or phases `timing` uses.
fn sweep(ctx: &mut ReceiverContext, dest: &Path, timing: Timing) -> TransferStats {
    sweep_in(ctx, dest, timing, None)
}

/// [`sweep`] with the held destination directory of a real run.
fn sweep_in(
    ctx: &mut ReceiverContext,
    dest: &Path,
    timing: Timing,
    sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
) -> TransferStats {
    let phases: &[DeletePassPhase] = match timing {
        Timing::Before | Timing::During => &[DeletePassPhase::Early],
        Timing::Delay => &[DeletePassPhase::Early, DeletePassPhase::Late],
        Timing::After => &[DeletePassPhase::Late],
    };
    let mut stats = TransferStats::default();
    for phase in phases {
        ctx.run_receiver_delete_pass(*phase, dest, sandbox, &mut TestDeletionWriter, &mut stats)
            .unwrap();
    }
    stats
}

fn exists(dest: &Path, rel: &str) -> bool {
    dest.join(rel).symlink_metadata().is_ok()
}

/// `rsync -x --delete top dst` with `dst/top` mounted and `dst/top/sub` back on
/// the root's filesystem. The root is not in the list, so its filesystem was
/// never opened and `top/sub/extra` must survive at every timing.
#[test]
fn the_root_filesystem_is_closed_when_the_root_is_not_a_top_dir() {
    for timing in TIMINGS {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["top/stale", "top/sub/extra"]);
        let mut ctx = receiver(config(dest, timing), vec![top("top"), dir("top/sub")]);
        mount(&mut ctx, dest, &[("top", MOUNT), ("top/sub", ROOT)]);

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "top/stale"), "{timing:?}: the sweep ran");
        assert!(exists(dest, "top/sub/extra"), "{timing:?}");
    }
}

/// `rsync -x --delete src/ dst`: the root is the top directory, so its own
/// filesystem is swept and a mount below it is not.
#[test]
fn a_top_root_sweeps_its_own_filesystem_only() {
    for timing in TIMINGS {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["stale", "d/stale", "m/extra"]);
        let mut ctx = receiver(config(dest, timing), vec![top("."), dir("d"), dir("m")]);
        mount(&mut ctx, dest, &[("m", MOUNT)]);

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "stale"), "{timing:?}");
        assert!(!exists(dest, "d/stale"), "{timing:?}");
        assert!(exists(dest, "m/extra"), "{timing:?}");
    }
}

/// A top directory opens its filesystem to the directories after it in the
/// list, never to those before it. Judging every directory against the
/// finished set of devices deletes `a/sub/extra` in the first cell.
#[test]
fn a_top_dir_opens_its_filesystem_only_to_later_directories() {
    for timing in TIMINGS {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["a/stale", "a/sub/extra", "b/stale"]);
        let list = vec![top("a"), dir("a/sub"), top("b")];
        let mut ctx = receiver(config(dest, timing), list);
        mount(&mut ctx, dest, &[("a/sub", MOUNT), ("b", MOUNT)]);

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "a/stale"), "{timing:?}");
        assert!(!exists(dest, "b/stale"), "{timing:?}");
        assert!(exists(dest, "a/sub/extra"), "{timing:?}: b comes later");

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["a/stale", "b/stale", "b/sub/extra"]);
        let list = vec![top("a"), top("b"), dir("b/sub")];
        let mut ctx = receiver(config(dest, timing), list);
        mount(&mut ctx, dest, &[("a", MOUNT), ("b/sub", MOUNT)]);

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "a/stale"), "{timing:?}");
        assert!(!exists(dest, "b/stale"), "{timing:?}");
        assert!(!exists(dest, "b/sub/extra"), "{timing:?}: a came earlier");
    }
}

/// The list names `a.b` before `a` (a directory compares as if it ended in
/// `/`), so the filesystem of `a.b` is open when `a/sub` is reached. A sweep in
/// path order takes `a` first and leaves the stale file.
#[test]
fn the_order_is_that_of_the_file_list_not_of_the_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["a.b/stale", "a/stale", "a/sub/extra"]);
    let list = vec![top("a.b"), top("a"), dir("a/sub")];
    let mut ctx = receiver(config(dest, Timing::During), list);
    mount(&mut ctx, dest, &[("a.b", MOUNT), ("a/sub", MOUNT)]);

    sweep(&mut ctx, dest, Timing::During);

    assert!(!exists(dest, "a.b/stale"));
    assert!(!exists(dest, "a/stale"));
    assert!(!exists(dest, "a/sub/extra"));
}

/// Below protocol 29 names compare as plain bytes, so `d/a` precedes the
/// operand `d/a.b` and is judged before that opens its filesystem. From
/// protocol 29 on `d/a.b` comes first.
///
/// upstream: flist.c:3906 `f_name_cmp()` - `protocol_version >= 29` alone
/// gives a directory its trailing slash.
#[test]
fn the_order_follows_the_protocol() {
    for (protocol, survives) in [(28, true), (32, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["d/stale", "d/a/extra", "d/a.b/stale"]);
        let mut ctx = ReceiverContext::new_for_test(
            &test_handshake_with_protocol(protocol),
            config(dest, Timing::During),
        );
        ctx.file_list = vec![top("d"), dir("d/a"), top("d/a.b")].into();
        mount(&mut ctx, dest, &[("d/a", MOUNT), ("d/a.b", MOUNT)]);

        sweep(&mut ctx, dest, Timing::During);

        assert!(!exists(dest, "d/a.b/stale"), "protocol {protocol}");
        assert_eq!(exists(dest, "d/a/extra"), survives, "protocol {protocol}");
    }
}

/// A parent implied by `--relative` carries the wire's top-directory bit but
/// opens nothing: its own contents were not asked for.
///
/// upstream: flist.c:1499-1504 - `FLAG_IMPLIED_DIR`, not `FLAG_TOP_DIR`.
#[test]
fn an_implied_parent_opens_no_filesystem() {
    for timing in TIMINGS {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["a/b/stale", "c/d/extra"]);
        let list = vec![implied("a"), top("a/b"), top("c"), dir("c/d")];
        let mut ctx = receiver(config(dest, timing), list);
        mount(
            &mut ctx,
            dest,
            &[("a", MOUNT), ("a/b", OTHER), ("c/d", MOUNT)],
        );

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "a/b/stale"), "{timing:?}");
        assert!(exists(dest, "c/d/extra"), "{timing:?}");
    }
}

/// Inside a mounted top directory "a mount point" means another device than
/// that directory's, not than the root's: `gone` goes, and `pinned`, which is
/// back on the root's filesystem, stays with its contents.
///
/// upstream: flist.c:1778-1788 compares with `filesystem_dev`.
#[test]
fn mount_points_are_judged_against_the_directory_being_swept() {
    for timing in TIMINGS {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["top/gone/f", "top/pinned/f", "top/deep/in/f"]);
        let mut ctx = receiver(config(dest, timing), vec![top("top")]);
        mount(
            &mut ctx,
            dest,
            &[("top", MOUNT), ("top/pinned", ROOT), ("top/deep/in", ROOT)],
        );

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "top/gone"), "{timing:?}");
        assert!(exists(dest, "top/pinned/f"), "{timing:?}");
        assert!(exists(dest, "top/deep/in/f"), "{timing:?}");
    }
}

/// A dry run reports exactly what the real run would delete.
#[test]
fn a_dry_run_counts_the_same_victims() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["top/stale", "top/sub/extra"]);
    let mut config = config(dest, Timing::During);
    config.flags.dry_run = true;
    let list = vec![top("missing"), top("top"), dir("top/sub")];
    let mut ctx = receiver(config, list);
    mount(&mut ctx, dest, &[("top", MOUNT), ("top/sub", ROOT)]);

    let stats = sweep(&mut ctx, dest, Timing::During);

    assert_eq!(stats.delete_stats.files, 1, "top/stale alone");
    assert!(exists(dest, "top/stale"), "a dry run removes nothing");
}

/// A top directory the run created takes the device the pass is on, so `b`
/// here opens no filesystem and `c/sub/extra` survives. `--delete-after` walks
/// the finished tree, finds `b` on the root's filesystem and opens it.
///
/// upstream: generator.c:2353-2354 against generator.c:451-457.
#[test]
fn a_created_top_dir_opens_no_filesystem_until_a_late_pass() {
    for (timing, survives) in [
        (Timing::Before, true),
        (Timing::During, true),
        (Timing::Delay, true),
        (Timing::After, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["a/stale", "c/stale", "c/sub/extra"]);
        std::fs::create_dir(dest.join("b")).unwrap();
        let list = vec![top("a"), top("b"), top("c"), dir("c/sub")];
        let mut ctx = receiver(config(dest, timing), list);
        mount(
            &mut ctx,
            dest,
            &[("a", MOUNT), ("c", OTHER), ("c/sub", ROOT)],
        );
        ctx.note_created_dir(&top("b"));

        sweep(&mut ctx, dest, timing);

        assert!(!exists(dest, "c/stale"), "{timing:?}");
        assert_eq!(exists(dest, "c/sub/extra"), survives, "{timing:?}");
    }
}

/// Under INC_RECURSE each directory is deleted in as its sub-list arrives, one
/// call per directory. The open filesystems carry over from call to call.
///
/// The last two cells differ in `--times` only: with directory times to keep,
/// a directory is made on an earlier visit and is then found on its own
/// filesystem, which it opens.
///
/// upstream: generator.c:2253-2271 against generator.c:2353-2354.
#[test]
fn the_open_filesystems_span_inc_recurse_segments() {
    // (directories in sub-list order, mounts, created with --times,
    // survivors, victims)
    type Cell = (
        &'static [&'static str],
        &'static [(&'static str, u64)],
        Option<(&'static str, bool)>,
        &'static [&'static str],
        &'static [&'static str],
    );
    let cells: [Cell; 5] = [
        (
            &["top", "top/sub"],
            &[("top", MOUNT), ("top/sub", ROOT)],
            None,
            &["top/sub/x"],
            &["top/x"],
        ),
        (
            &["a", "a/sub", "b"],
            &[("a/sub", MOUNT), ("b", MOUNT)],
            None,
            &["a/sub/x"],
            &["a/x", "b/x"],
        ),
        (
            &["a", "b", "b/sub"],
            &[("a", MOUNT), ("b/sub", MOUNT)],
            None,
            &[],
            &["a/x", "b/x", "b/sub/x"],
        ),
        (
            &["a", "b", "c", "c/sub"],
            &[("a", MOUNT), ("c", OTHER), ("c/sub", ROOT)],
            Some(("b", false)),
            &["c/sub/x"],
            &["a/x", "c/x"],
        ),
        (
            &["a", "b", "c", "c/sub"],
            &[("a", MOUNT), ("c", OTHER), ("c/sub", ROOT)],
            Some(("b", true)),
            &[],
            &["a/x", "c/x", "c/sub/x"],
        ),
    ];
    for (dirs, mounts, created, survivors, victims) in cells {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        for dir in dirs {
            populate(dest, &[&format!("{dir}/x")]);
        }
        let mut handshake = test_handshake();
        handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
        let mut ctx = ReceiverContext::new_for_test(&handshake, config(dest, Timing::During));
        if let Some((name, times)) = created {
            ctx.config.flags.times = times;
            ctx.note_created_dir(&top(name));
        }
        // The initial list names the top directories; each directory's own
        // sub-list follows and holds the one directory below it, if any.
        let (tops, nested): (Vec<&str>, Vec<&str>) =
            dirs.iter().partition(|name| !name.contains('/'));
        let mut next = tops.len();
        ctx.file_list = tops
            .iter()
            .map(|name| top(name))
            .chain(nested.iter().map(|name| dir(name)))
            .collect::<Vec<_>>()
            .into();
        ctx.dir_flist = DirFlist::with_active(dirs.iter().copied());
        ctx.ndx_segments = vec![(0, 1)];
        ctx.segment_parent_dir_ndx = vec![None];
        for (slot, name) in dirs.iter().enumerate() {
            ctx.ndx_segments.push((next, 100 * (slot as i32 + 1)));
            ctx.segment_parent_dir_ndx.push(Some(slot as i32));
            if tops.contains(name) {
                ctx.dir_flist.mark_top_dir(Path::new(name));
            }
            next += nested
                .iter()
                .filter(|sub| Path::new(sub).parent() == Some(Path::new(name)))
                .count();
        }
        mount(&mut ctx, dest, mounts);

        let mut stats = TransferStats::default();
        for segment in 1..=dirs.len() {
            ctx.delete_in_segment(
                segment,
                dest,
                None,
                &FailedDirectories::new(),
                &mut TestDeletionWriter,
                &mut stats,
            )
            .unwrap();
        }

        for survivor in survivors {
            assert!(exists(dest, survivor), "{survivor} of {dirs:?}");
        }
        for victim in victims {
            assert!(!exists(dest, victim), "{victim} of {dirs:?}");
        }
    }
}

/// A regular file the transfer writes.
fn file(name: &str) -> FileEntry {
    FileEntry::new_file(name.into(), 1, 0o644)
}

/// Clears the directory standing where the file `name` goes. Whether the path
/// is free afterwards.
fn make_room(ctx: &ReceiverContext, dest: &Path, name: &str) -> bool {
    ctx.make_way_for_replacement(
        &mut TestDeletionWriter,
        &dest.join(name),
        Path::new(name),
        dest,
        None,
        MakeWayFor::File,
    )
    .is_ok()
}

/// The reported data loss. `top` is mounted and holds the directory `x` where
/// the source has a file; `x/m` is back on the root's filesystem. Once the
/// delete pass is in `top`, `x/m` is a mount point and keeps its files, and the
/// ordinary `x/sub` goes. The answer must not depend on whether this driver
/// has run its sweep yet: symlinks are made before it, files after.
///
/// With `--delete-after` no pass has run, so the root's device still decides
/// and the ordinary `x/sub` stays too.
///
/// upstream: delete.c:169, :206-214 with the `filesystem_dev` of
/// generator.c:377-387.
#[test]
fn a_directory_in_the_way_is_emptied_on_the_filesystem_of_its_own_directory() {
    for swept in [false, true] {
        for timing in TIMINGS {
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path();
            populate(dest, &["top/x/stale", "top/x/m/extra", "top/x/sub/extra"]);
            let list = vec![top("top"), file("top/x")];
            let mut ctx = receiver(config(dest, timing), list);
            mount(&mut ctx, dest, &[("top", MOUNT), ("top/x/m", ROOT)]);
            let late = matches!(timing, Timing::After);
            if swept && !late {
                sweep(&mut ctx, dest, timing);
            }

            let cell = (timing, swept);
            assert!(!make_room(&ctx, dest, "top/x"), "{cell:?}");
            assert!(!exists(dest, "top/x/stale"), "{cell:?}");
            assert!(exists(dest, "top/x/m/extra"), "{cell:?}");
            assert_eq!(exists(dest, "top/x/sub/extra"), late, "{cell:?}");
        }
    }
}

/// The same obstacle without the inner mount holds nothing foreign, so the file
/// takes its place instead of failing the run.
#[test]
fn an_ordinary_directory_in_the_way_on_a_mounted_operand_is_cleared() {
    for timing in [Timing::Before, Timing::During, Timing::Delay] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["top/x/stale", "top/x/sub/extra"]);
        let mut ctx = receiver(config(dest, timing), vec![top("top"), file("top/x")]);
        mount(&mut ctx, dest, &[("top", MOUNT)]);

        assert!(make_room(&ctx, dest, "top/x"), "{timing:?}");
        assert!(!exists(dest, "top/x"), "{timing:?}");
    }
}

/// A mount point at the name of a new file cannot be removed, so emptying it
/// would lose its files and still not deliver the new one. rsync 3.5.2 does
/// that; the refusal comes before the first deletion here. `top/x` is measured
/// against `top`, so it is refused also when it is back on the root's
/// filesystem, and an ordinary directory below a mount point is not
/// (see the tests around this one).
#[test]
fn a_mount_point_at_the_name_of_a_file_keeps_its_files() {
    let cells: [(&str, &[(&str, u64)]); 3] = [
        ("x", &[("x", MOUNT)]),
        ("top/x", &[("top/x", MOUNT)]),
        ("top/x", &[("top", MOUNT), ("top/x", ROOT)]),
    ];
    for (name, mounts) in cells {
        for level in [1, 2] {
            for timing in TIMINGS {
                let tmp = tempfile::tempdir().unwrap();
                let dest = tmp.path();
                let kept = [format!("{name}/in"), format!("{name}/d/in")];
                populate(dest, &[&kept[0], &kept[1]]);
                let mut config = config(dest, timing);
                config.flags.one_file_system = level;
                let mut ctx = receiver(config, vec![top("top"), file(name)]);
                mount(&mut ctx, dest, mounts);

                let cell = (name, mounts, level, timing);
                assert!(!make_room(&ctx, dest, name), "{cell:?}");
                for path in &kept {
                    assert!(exists(dest, path), "{path} of {cell:?}");
                }
            }
        }
    }
}

/// Without `-x` the filesystems do not matter, as in rsync 3.5.2.
#[test]
fn without_one_file_system_a_mount_point_in_the_way_is_emptied() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["x/in"]);
    let mut config = config(dest, Timing::During);
    config.flags.one_file_system = 0;
    let mut ctx = receiver(config, vec![file("x")]);
    mount(&mut ctx, dest, &[("x", MOUNT)]);

    make_room(&ctx, dest, "x");
    assert!(!exists(dest, "x/in"));
}

/// `--delete-before` has listed `z` by the time `top/x` is replaced, so the
/// root's device decides there; a pass during the walk is still in `top`.
///
/// upstream: generator.c:3290-3291 against generator.c:2362-2365.
#[test]
fn delete_before_decides_by_the_last_directory_of_the_list() {
    for (timing, survives) in [
        (Timing::Before, true),
        (Timing::During, false),
        (Timing::Delay, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["top/x/sub/extra", "z/stale"]);
        let list = vec![top("top"), file("top/x"), top("z")];
        let mut ctx = receiver(config(dest, timing), list);
        mount(&mut ctx, dest, &[("top", MOUNT)]);
        sweep(&mut ctx, dest, timing);

        assert_eq!(make_room(&ctx, dest, "top/x"), !survives, "{timing:?}");
        assert_eq!(exists(dest, "top/x/sub/extra"), survives, "{timing:?}");
    }
}

/// `--delete-missing-args`: `zz` is gone from the source and sorts ahead of the
/// directory `top`. Only `--delete-before` has been in `top` by then, which
/// makes `zz/sub`, on the root's filesystem, a mount point.
///
/// upstream: generator.c:2157-2163.
#[test]
fn a_missing_operand_is_deleted_on_the_filesystem_of_the_pass() {
    for (timing, survives) in [
        (Timing::Before, true),
        (Timing::During, false),
        (Timing::Delay, false),
        (Timing::After, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["zz/stale", "zz/sub/extra", "top/f"]);
        let mut missing = file("zz");
        missing.set_mode(0);
        let mut config = config(dest, timing);
        config.file_selection.delete_missing_args = true;
        let mut ctx = receiver(config, vec![missing, top("top"), file("top/f")]);
        mount(&mut ctx, dest, &[("top", MOUNT)]);

        ctx.process_missing_args_sentinels(dest, None, &mut TestDeletionWriter)
            .unwrap();

        assert!(!exists(dest, "zz/stale"), "{timing:?}");
        assert_eq!(exists(dest, "zz/sub/extra"), survives, "{timing:?}");
    }
}

/// A missing operand may itself be a mount point: it is entered. A mount inside
/// it is not, also when it is on the filesystem of the pass.
///
/// upstream: generator.c:2157-2161 calls delete_item() without a look at the
/// mount flag; delete.c:206-214 applies to its contents only.
#[test]
fn a_missing_operand_on_a_mount_point_is_entered() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["zz/old", "zz/m/old", "top/f"]);
    let mut missing = file("zz");
    missing.set_mode(0);
    let mut config = config(dest, Timing::During);
    config.file_selection.delete_missing_args = true;
    let mut ctx = receiver(config, vec![missing, top("top"), file("top/f")]);
    mount(&mut ctx, dest, &[("zz", MOUNT), ("zz/m", ROOT)]);

    ctx.process_missing_args_sentinels(dest, None, &mut TestDeletionWriter)
        .unwrap();

    assert!(!exists(dest, "zz/old"));
    assert!(exists(dest, "zz/m/old"));
}

/// `a/c` is listed last, so the delayed replay measures `a/y` against its
/// filesystem and keeps `a/y/sub`. The mount `a/y/mnt` is on that very
/// filesystem and is not entered either: `-x` asks to stay on one filesystem.
///
/// upstream: generator.c:317-339 and :377-387.
#[test]
fn a_delayed_replay_enters_no_mount_of_the_last_filesystem() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(
        dest,
        &[
            "a/old",
            "a/y/old",
            "a/y/sub/old",
            "a/y/mnt/old",
            "a/c/z/old",
        ],
    );
    let mut ctx = receiver(config(dest, Timing::Delay), vec![top("a"), top("a/c")]);
    mount(
        &mut ctx,
        dest,
        &[("a", MOUNT), ("a/c", OTHER), ("a/y/mnt", OTHER)],
    );

    sweep(&mut ctx, dest, Timing::Delay);

    for victim in ["a/old", "a/y/old", "a/c/z"] {
        assert!(!exists(dest, victim), "{victim}");
    }
    for survivor in ["a/y/sub/old", "a/y/mnt/old"] {
        assert!(exists(dest, survivor), "{survivor}");
    }
}

/// Under INC_RECURSE the directory's sub-list is swept just before its entries
/// are made, so the sweep's own position decides.
#[test]
fn make_room_follows_the_segment_being_walked() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["top/x/m/extra", "top/x/sub/extra"]);
    let mut handshake = test_handshake();
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config(dest, Timing::During));
    ctx.file_list = vec![top("top"), file("top/x")].into();
    ctx.dir_flist = DirFlist::with_active(["top"]);
    ctx.dir_flist.mark_top_dir(Path::new("top"));
    ctx.ndx_segments = vec![(0, 1), (1, 101)];
    ctx.segment_parent_dir_ndx = vec![None, Some(0)];
    mount(&mut ctx, dest, &[("top", MOUNT), ("top/x/m", ROOT)]);
    ctx.delete_in_segment(
        1,
        dest,
        None,
        &FailedDirectories::new(),
        &mut TestDeletionWriter,
        &mut TransferStats::default(),
    )
    .unwrap();

    assert!(!make_room(&ctx, dest, "top/x"));
    assert!(exists(dest, "top/x/m/extra"));
    assert!(!exists(dest, "top/x/sub"));
}

/// A nested directory that could not be emptied, or not even listed, still gets
/// its rmdir: upstream takes the kernel's answer instead of assuming one. An
/// unreadable empty directory therefore goes, and its parent with it. A busy
/// mount point takes the same path and fails the run.
///
/// upstream: delete.c:169-173 and :232-244.
#[cfg(unix)]
#[test]
fn a_nested_directory_that_cannot_be_listed_still_gets_its_rmdir() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    let locked = dest.join("top/gone/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut ctx = receiver(config(dest, Timing::During), vec![top("top")]);
    mount(&mut ctx, dest, &[]);

    sweep(&mut ctx, dest, Timing::During);

    assert!(!exists(dest, "top/gone"));
}

/// A dry run's rmdir reports success, so a doomed directory's subdirectory is
/// counted although a mount point inside pins it; the top one is not.
///
/// upstream: delete.c:232-244, syscall.c:1951-1953.
#[test]
fn a_dry_run_counts_a_nested_directory_that_a_mount_point_pins() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["top/gone/sub/m/f"]);
    let mut config = config(dest, Timing::During);
    config.flags.dry_run = true;
    let mut ctx = receiver(config, vec![top("top")]);
    mount(&mut ctx, dest, &[("top/gone/sub/m", OTHER)]);

    let stats = sweep(&mut ctx, dest, Timing::During);

    assert_eq!(stats.delete_stats.dirs, 1);
}

/// Runs `action` with the MOUNT notices on and returns the mount-point lines.
fn mount_notices(action: impl FnOnce()) -> Vec<String> {
    let mut verbosity = logging::VerbosityConfig::default();
    verbosity.apply_info_flag("mount1").unwrap();
    logging::init(verbosity);
    logging::drain_events();
    action();
    logging::drain_events()
        .into_iter()
        .filter_map(|event| match event {
            logging::DiagnosticEvent::Info { message, .. } => Some(message),
            _ => None,
        })
        .filter(|line| line.contains("mount"))
        .collect()
}

/// Under `-xx` a mount point is not in the listing, so it does not pin its
/// parent: the rmdir decides. A dry run's rmdir reports success and counts both
/// directories; the real one meets the mount point, which is never entered.
///
/// upstream: flist.c:1778-1786, delete.c:173-175, syscall.c:1951-1953.
#[test]
fn a_doubled_x_leaves_the_parent_of_a_mount_point_to_its_rmdir() {
    for (level, dirs_in_dry_run) in [(1, 1), (2, 2)] {
        for dry_run in [true, false] {
            for timing in TIMINGS {
                let tmp = tempfile::tempdir().unwrap();
                let dest = tmp.path();
                populate(dest, &["top/gone/sub/m/in/f", "top/gone/sub/old"]);
                let mut config = config(dest, timing);
                config.flags.one_file_system = level;
                config.flags.dry_run = dry_run;
                let mut ctx = receiver(config, vec![top("top")]);
                mount(&mut ctx, dest, &[("top/gone/sub/m", OTHER)]);

                let stats = sweep(&mut ctx, dest, timing);

                let cell = (level, dry_run, timing);
                let dirs = if dry_run { dirs_in_dry_run } else { 0 };
                assert_eq!(stats.delete_stats.dirs, dirs, "{cell:?}");
                assert_eq!(stats.delete_stats.files, 1, "{cell:?}");
                assert_eq!(exists(dest, "top/gone/sub/old"), dry_run, "{cell:?}");
                assert!(exists(dest, "top/gone/sub/m/in/f"), "{cell:?}");
            }
        }
    }
}

/// The listing names the mount points it leaves out, also those the source
/// has; a single `-x` names only an extraneous one, as not deletable.
///
/// upstream: flist.c:1781-1784 against generator.c:398-403.
#[test]
fn a_doubled_x_names_a_mount_point_as_skipped_from_the_listing() {
    for (level, expected) in [
        (
            1,
            vec![
                "cannot delete mount point: m",
                "cannot delete mount point: top/m",
            ],
        ),
        (
            2,
            vec![
                "[generator] skipping mount-point dir m",
                "[generator] skipping mount-point dir top/kept",
                "[generator] skipping mount-point dir top/m",
            ],
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["m/f", "top/kept/extra", "top/m/f", "top/stale"]);
        let mut config = config(dest, Timing::During);
        config.flags.one_file_system = level;
        let mut ctx = receiver(config, vec![top("."), dir("top"), dir("top/kept")]);
        mount(
            &mut ctx,
            dest,
            &[("m", OTHER), ("top/kept", OTHER), ("top/m", OTHER)],
        );

        let mut lines = mount_notices(|| {
            sweep(&mut ctx, dest, Timing::During);
        });

        lines.sort();
        assert_eq!(lines, expected);
        assert!(!exists(dest, "top/stale"), "level {level}");
        assert!(exists(dest, "top/kept/extra"), "level {level}");
        assert!(exists(dest, "top/m/f"), "level {level}");
    }
}

/// A directory in the way keeps the mount inside it under `-xx` too.
#[test]
fn a_doubled_x_keeps_the_mount_inside_a_directory_in_the_way() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest, &["top/x/stale", "top/x/m/in/f"]);
    let mut config = config(dest, Timing::During);
    config.flags.one_file_system = 2;
    let mut ctx = receiver(config, vec![top("top"), file("top/x")]);
    mount(&mut ctx, dest, &[("top/x/m", OTHER)]);

    assert!(!make_room(&ctx, dest, "top/x"));
    assert!(!exists(dest, "top/x/stale"));
    assert!(exists(dest, "top/x/m/in/f"));
}

/// `--delete-missing-args` without `--delete` only asks whether the directory
/// lists anything. Under `-xx` a mount point inside does not count, so the dry
/// run deletes the directory and the real rmdir keeps it.
///
/// upstream: delete.c:173-178.
#[test]
fn a_doubled_x_missing_operand_is_left_to_its_rmdir() {
    for (level, dry_run, deleted) in [(1, true, 0), (2, true, 1), (2, false, 0)] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest, &["zz/m/f", "top/f"]);
        let mut missing = file("zz");
        missing.set_mode(0);
        let mut config = config(dest, Timing::During);
        config.flags.delete = false;
        config.flags.dry_run = dry_run;
        config.flags.one_file_system = level;
        config.file_selection.delete_missing_args = true;
        let mut ctx = receiver(config, vec![missing, top("top"), file("top/f")]);
        mount(&mut ctx, dest, &[("zz/m", OTHER)]);

        ctx.process_missing_args_sentinels(dest, None, &mut TestDeletionWriter)
            .unwrap();

        let cell = (level, dry_run);
        assert_eq!(ctx.effective_del_stats().dirs, deleted, "{cell:?}");
        assert!(exists(dest, "zz/m/f"), "{cell:?}");
    }
}

/// Under `-xx` the missing operand `zz` is a mount point. `zz/in` is on another
/// filesystem than the pass and is not listed. `zz/r` is on that of the pass:
/// it is not entered, but it is listed, so `zz` is not empty and no rmdir is
/// tried on the busy mount point. The dry run shows it, because it counts what
/// it would remove.
///
/// upstream: flist.c:1778-1786 and delete.c:206-214.
#[test]
fn a_doubled_x_lists_a_mount_of_the_filesystem_of_the_pass() {
    for delete in [false, true] {
        for (inside, deleted) in [(&["zz/in/f", "zz/r/f"][..], 0), (&["zz/in/f"][..], 1)] {
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path();
            populate(dest, inside);
            populate(dest, &["top/f"]);
            let mut missing = file("zz");
            missing.set_mode(0);
            let mut config = config(dest, Timing::During);
            config.flags.delete = delete;
            config.flags.dry_run = true;
            config.flags.one_file_system = 2;
            config.file_selection.delete_missing_args = true;
            let mut ctx = receiver(config, vec![missing, top("top"), file("top/f")]);
            mount(&mut ctx, dest, &[("zz", MOUNT), ("zz/r", ROOT)]);

            ctx.process_missing_args_sentinels(dest, None, &mut TestDeletionWriter)
                .unwrap();

            let cell = (delete, inside);
            assert_eq!(ctx.effective_del_stats().dirs, deleted, "{cell:?}");
        }
    }
}

/// The destination is a symlink that is pointed at another tree after the run
/// entered it. The mount point is found in the directory that was entered, so
/// it stays, although the path now leads to an ordinary directory of that name.
///
/// upstream: main.c:809 enters the destination, and generator.c:451 stats every
/// directory of the pass relative to it.
#[test]
fn a_swapped_destination_link_does_not_open_a_mount_point() {
    struct Unpin;
    impl Drop for Unpin {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }

    for timing in TIMINGS {
        let temp = tempfile::tempdir().unwrap();
        let (entered, other) = (temp.path().join("a"), temp.path().join("b"));
        populate(&entered, &["gone", "mnt/old", "mnt/sub/old"]);
        populate(&other, &["gone", "mnt/old"]);
        let mnt = std::fs::metadata(entered.join("mnt")).unwrap();
        let mount_inode = std::os::unix::fs::MetadataExt::ino(&mnt);
        let dest = temp.path().join("d");
        std::os::unix::fs::symlink(&entered, &dest).unwrap();
        let anchor = fast_io::operator_open_destination(&dest).unwrap();
        fast_io::confinement::pin_destination_root(&dest, anchor).unwrap();
        let _unpin = Unpin;
        let sandbox = fast_io::DirSandbox::open_dest_anchor(&dest, Path::new("")).unwrap();
        let sandbox = std::sync::Arc::new(sandbox);

        let mut ctx = receiver(config(&dest, timing), vec![top(".")]);
        mount(&mut ctx, &dest, &[]);
        ctx.mounted_inode = Some((mount_inode, MOUNT));
        std::fs::remove_file(&dest).unwrap();
        std::os::unix::fs::symlink(&other, &dest).unwrap();

        sweep_in(&mut ctx, &dest, timing, Some(&sandbox));

        assert!(!exists(&entered, "gone"), "{timing:?}: the pass must run");
        for kept in ["mnt/old", "mnt/sub/old"] {
            assert!(exists(&entered, kept), "{timing:?}: {kept} must survive");
        }
    }
}

/// Under `-x` a directory is deleted only when its device is known. Without
/// search permission on its parent it can be listed but not looked up, so
/// nothing says that it is no mount point: it is kept, not counted, and the
/// failed lookup makes the run exit 23. A dry run shows the decision alone,
/// since a real removal would fail on the same permission.
///
/// upstream: flist.c:1755-1758 `make_file()` - `readlink_stat(%s) failed` and
/// `io_error |= IOERR_GENERAL`; the entry never enters the dirlist.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_looked_up_is_not_deleted() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        test_support::capability_missing("root is never refused a lookup");
        return;
    }
    let set_mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    for (mode, deleted) in [(0o700, 1), (0o600, 0)] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        let parent = dest.join("top/parent");
        std::fs::create_dir_all(parent.join("extra")).unwrap();
        let mut config = config(dest, Timing::During);
        config.flags.dry_run = true;
        let mut ctx = receiver(config, vec![top("top"), dir("top/parent")]);
        mount(&mut ctx, dest, &[]);

        set_mode(&parent, mode);
        let stats = sweep(&mut ctx, dest, Timing::During);
        set_mode(&parent, 0o700);

        assert_eq!(stats.delete_stats.dirs, deleted, "mode {mode:o}");
        let failed = ctx.delete_io_error.get() & crate::generator::io_error_flags::IOERR_GENERAL;
        assert_eq!(failed != 0, deleted == 0, "mode {mode:o}");
    }
}
