//! Per-segment parent directory and its content flag under INC_RECURSE.
//!
//! Upstream runs the per-directory delete for a sub-list's parent when that
//! sub-list becomes `cur_flist` (`generator.c:2780-2801`). It finds the parent
//! through `cur_flist->parent_ndx`, a `dir_flist` index, and sweeps only when
//! the parent carries `FLAG_CONTENT_DIR`. These tests pin the two facts the
//! receiver records for that consumer, through the real receive path:
//!
//! - the parent index, including the first list's `-1` rule
//!   (`flist.c:3314-3326`), since a wrong `Some(0)` points the delete at a
//!   directory the list never described;
//! - the content flag as it stands AFTER the implied-parent downgrade
//!   (`flist.c:1848-1864`), since the sender's claim is what lets a hostile
//!   peer widen `--delete` to siblings the client merely traversed.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use protocol::CompatibilityFlags;
use protocol::codec::NDX_FLIST_OFFSET;
use protocol::flist::{FileEntry, FileListWriter};

use super::super::super::file_list::DirSlot;
use super::super::super::{ReceiverContext, TransferStats};
use super::super::support::{test_config, test_handshake};
use crate::config::ServerConfig;

fn encode_entries(entries: &[FileEntry]) -> Vec<u8> {
    let protocol = protocol::ProtocolVersion::try_from(32u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);
    for entry in entries {
        writer.write_entry(&mut data, entry).unwrap();
    }
    writer.write_end(&mut data, None).unwrap();
    data
}

fn inc_recurse_receiver(config: ServerConfig) -> ReceiverContext {
    let mut handshake = test_handshake();
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    ReceiverContext::new_for_test(&handshake, config)
}

fn dir(name: &str) -> FileEntry {
    FileEntry::new_directory(PathBuf::from(name), 0o755)
}

fn file(name: &str) -> FileEntry {
    let mut e = FileEntry::new_file(PathBuf::from(name), 10, 0o100644);
    e.set_mtime(1_700_000_000, 0);
    e
}

fn receive_initial(ctx: &mut ReceiverContext, entries: &[FileEntry]) {
    ctx.receive_file_list(&mut Cursor::new(encode_entries(entries)))
        .expect("initial list must be accepted");
}

fn receive_sub_list(ctx: &mut ReceiverContext, dir_ndx: i32, entries: &[FileEntry]) {
    ctx.receive_one_extra_segment(
        &mut Cursor::new(encode_entries(entries)),
        NDX_FLIST_OFFSET - dir_ndx,
        0,
    )
    .expect("sub-list must be accepted");
}

/// The slot's content flag, or a panic naming what the slot actually is.
fn slot_content_dir(ctx: &ReceiverContext, dir_ndx: i32, expected_name: &str) -> bool {
    match ctx.dir_flist.resolve(dir_ndx) {
        Some(DirSlot::Active {
            name, content_dir, ..
        }) => {
            assert_eq!(name, Path::new(expected_name), "slot {dir_ndx} name");
            *content_dir
        }
        other => panic!("slot {dir_ndx} is not active: {other:?}"),
    }
}

/// A `.`-rooted first list has `dir_flist` slot 0 as its parent, and each
/// sub-list records its header's `dir_ndx` - the `dir_flist` index, not the
/// directory's position in the transfer list.
#[test]
fn dot_rooted_list_and_sub_lists_record_dir_flist_parents() {
    let mut ctx = inc_recurse_receiver(test_config());
    receive_initial(&mut ctx, &[dir("."), file("a.txt"), dir("d"), dir("e")]);
    assert_eq!(ctx.segment_parent_dir_ndx, vec![Some(0)]);

    receive_sub_list(&mut ctx, 2, &[file("e/y.txt")]);
    receive_sub_list(&mut ctx, 1, &[file("d/x.txt")]);

    assert_eq!(
        ctx.segment_parent_dir_ndx,
        vec![Some(0), Some(2), Some(1)],
        "a sub-list's parent is its header dir_ndx, in arrival order"
    );
    assert_eq!(ctx.segment_parent_dir_ndx.len(), ctx.ndx_segments.len());
}

/// A first list not rooted at `.` (e.g. `rsync -r host:d dest`, whose lowest
/// entry is `d`) has no parent: upstream sets `parent_ndx = -1`, so no
/// directory is swept for it even though `dir_flist` slot 0 exists.
#[test]
fn non_dot_rooted_list_has_no_parent() {
    let mut ctx = inc_recurse_receiver(test_config());
    receive_initial(&mut ctx, &[dir("d"), file("d/x.txt")]);

    assert_eq!(ctx.dir_flist.used(), 1, "`d` occupies slot 0");
    assert_eq!(ctx.segment_parent_dir_ndx, vec![None]);
}

/// `-R host:a/b/c` implies parents `a` and `a/b`. A sender that flags them as
/// content dirs must not have that claim survive into `dir_flist`, or the
/// per-directory delete would sweep siblings the client never asked for.
fn relative_implied_config() -> ServerConfig {
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.relative = true;
    config.connection.implied_source_args = vec![b"a/b/c".to_vec()];
    config
}

/// The initial list's slots are appended before the pipeline setup runs the
/// downgrade, so the downgrade itself must reach back into `dir_flist`.
#[test]
fn initial_list_slot_takes_the_post_downgrade_content_flag() {
    let mut ctx = inc_recurse_receiver(relative_implied_config());
    receive_initial(&mut ctx, &[dir("a"), dir("a/b"), dir("a/b/c")]);
    assert!(
        slot_content_dir(&ctx, 0, "a"),
        "fixture: the sender claimed `a` as a content dir"
    );

    // The pipeline setup's pass (build_pipeline_setup).
    ctx.downgrade_implied_parent_dirs().unwrap();

    assert!(!slot_content_dir(&ctx, 0, "a"), "implied parent `a`");
    assert!(!slot_content_dir(&ctx, 1, "a/b"), "implied parent `a/b`");
    assert!(slot_content_dir(&ctx, 2, "a/b/c"), "the requested dir");
}

/// A sub-list's directories are downgraded before their slots are appended,
/// so the slot records the downgraded flag directly.
#[test]
fn sub_list_slot_takes_the_post_downgrade_content_flag() {
    let mut ctx = inc_recurse_receiver(relative_implied_config());
    receive_initial(&mut ctx, &[dir("a")]);
    ctx.downgrade_implied_parent_dirs().unwrap();

    receive_sub_list(&mut ctx, 0, &[dir("a/b")]);
    receive_sub_list(&mut ctx, 1, &[dir("a/b/c")]);

    assert!(!slot_content_dir(&ctx, 1, "a/b"), "implied parent `a/b`");
    assert!(slot_content_dir(&ctx, 2, "a/b/c"), "the requested dir");
    assert_eq!(
        ctx.segment_parent_dir_ndx,
        vec![None, Some(0), Some(1)],
        "a list rooted at `a`, not `.`, has no parent"
    );
}

/// Names the flat entries of `ctx` in the order the generator walk reaches
/// them.
fn walk_order(ctx: &ReceiverContext) -> Vec<String> {
    ctx.in_generator_walk_order(
        ctx.file_list
            .iter()
            .map(|e| e.path().display().to_string())
            .enumerate(),
    )
    .collect()
}

/// A directory is reached at the head of its own sub-list, not where it sits
/// in its parent's list, and sub-lists are walked in arrival order.
///
/// upstream: generator.c:2866-2874 runs recv_generator() for a sub-list's
/// parent (`ndx_start - 1`) before the sub-list's entries; the directory's own
/// slot in its parent's list is `is_dir < 0` (generator.c:1631-1633) and is
/// neither listed nor itemized (generator.c:1638-1644).
#[test]
fn generator_walk_order_moves_each_directory_to_its_sub_list_head() {
    let mut ctx = inc_recurse_receiver(test_config());
    receive_initial(&mut ctx, &[dir("."), file("a.txt"), dir("d"), dir("e")]);
    receive_sub_list(&mut ctx, 2, &[file("e/y.txt")]);
    receive_sub_list(&mut ctx, 1, &[file("d/x.txt")]);

    assert_eq!(
        walk_order(&ctx),
        [".", "a.txt", "e", "e/y.txt", "d", "d/x.txt"],
        "flat order is . a.txt d e e/y.txt d/x.txt; each dir moves to its sub-list"
    );
}

/// Without INC_RECURSE the single list is walked in flat order unchanged.
#[test]
fn generator_walk_order_is_flat_order_for_a_single_list() {
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), test_config());
    receive_initial(
        &mut ctx,
        &[dir("."), dir("d"), file("d/x.txt"), file("z.txt")],
    );

    let flat: Vec<String> = ctx
        .file_list
        .iter()
        .map(|e| e.path().display().to_string())
        .collect();
    assert_eq!(walk_order(&ctx), flat);
}

/// An entry that is not listed leaves a gap in the flat indexes, and the
/// directories after it still head their own sub-lists.
///
/// upstream: generator.c:2888-2892 - generate_files() skips an inactive slot
/// and goes on with the index of the next one.
#[test]
fn listing_order_survives_an_entry_that_is_not_listed() {
    let mut config = test_config();
    config.connection.client_mode = true;
    let mut ctx = inc_recurse_receiver(config);
    receive_initial(&mut ctx, &[dir("."), file("gone"), dir("a"), dir("z")]);
    receive_sub_list(&mut ctx, 1, &[file("a/f")]);
    receive_sub_list(&mut ctx, 2, &[file("z/f")]);
    assert_eq!(
        walk_order(&ctx),
        [".", "gone", "a", "a/f", "z", "z/f"],
        "fixture: the slot to clear sits ahead of both directories"
    );
    ctx.file_list[1].tombstone();

    for range in [0..4, 4..5, 5..6] {
        let rows = ctx.collect_list_only_entries_in_range(range);
        ctx.list_only_rows.extend(rows);
    }
    let mut stats = TransferStats::default();
    ctx.publish_list_only_entries(&mut stats, &mut Vec::<u8>::new())
        .expect("publish the listing");

    let names: Vec<String> = stats
        .list_only_entries
        .iter()
        .map(|row| row.path.display().to_string())
        .collect();
    assert_eq!(names, [".", "a", "a/f", "z", "z/f"]);
}

/// A server receiver's directory row goes out at the head of the directory's
/// own sub-list, on that sub-list's gap NDX, never inside its parent's list.
///
/// upstream: generator.c:1668-1670 makes a directory met in its parent's list
/// `is_dir < 0`, so it is only created there (generator.c:1819-1834);
/// generate_files() itemizes it with `ndx = cur_flist->ndx_start - 1` right
/// before the sub-list's entries (generator.c:2780-2787). The pushing client's
/// sender prints rows in wire order, so a row sent at the parent's position
/// lists every directory before its siblings' contents.
#[test]
fn server_dir_rows_go_out_ahead_of_their_sub_list_on_the_gap_ndx() {
    let mut ctx = inc_recurse_receiver(test_config());
    receive_initial(&mut ctx, &[dir("."), file("a.txt"), dir("d"), dir("e")]);
    receive_sub_list(&mut ctx, 2, &[file("e/y.txt")]);
    receive_sub_list(&mut ctx, 1, &[file("d/x.txt")]);

    // Flat: 0 `.`, 1 a.txt, 2 d, 3 e, 4 e/y.txt, 5 d/x.txt.
    let new_dir = 0x8000;
    let plan: Vec<(usize, u32)> = (0..6).map(|idx| (idx, new_dir)).collect();
    let ordered = ctx.order_plan_for_walk(plan, 0..ctx.ndx_segments.len());
    let names: Vec<String> = ordered
        .iter()
        .map(|&(idx, _)| ctx.itemize_row_entry(idx).path().display().to_string())
        .collect();
    assert_eq!(names, [".", "a.txt", "e", "e/y.txt", "d", "d/x.txt"]);

    let gap = |segment: usize| ctx.ndx_segments[segment].1 - 1;
    assert_eq!(ctx.itemize_wire_ndx(0), gap(0), "`.` heads the first list");
    assert_eq!(
        ctx.itemize_wire_ndx(3),
        gap(1),
        "e heads the first sub-list"
    );
    assert_eq!(
        ctx.itemize_wire_ndx(2),
        gap(2),
        "d heads the second sub-list"
    );
    assert_eq!(
        ctx.itemize_wire_ndx(1),
        ctx.flat_to_wire_ndx(1),
        "a file keeps its NDX"
    );
}

/// A pull receiver prints its own rows, so its plan is left in flat order.
#[test]
fn client_receiver_plan_keeps_flat_order() {
    let mut config = test_config();
    config.connection.client_mode = true;
    let mut ctx = inc_recurse_receiver(config);
    receive_initial(&mut ctx, &[dir("."), file("a.txt"), dir("d")]);
    receive_sub_list(&mut ctx, 1, &[file("d/x.txt")]);

    let plan: Vec<(usize, u32)> = (0..4).map(|idx| (idx, 0)).collect();
    assert_eq!(ctx.order_plan_for_walk(plan.clone(), 0..2), plan);
}
