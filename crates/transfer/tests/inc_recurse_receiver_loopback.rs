//! End-to-end loopback of the INC_RECURSE streaming receiver.
//!
//! The live client never negotiates INC_RECURSE on its receive path (it drops
//! the `i` capability letter), so the streaming driver
//! `run_pipelined_incremental_streaming` is otherwise reached only by hermetic
//! unit tests with scripted wire bytes. This test wires a real server sender
//! to a real client receiver over a socket pair, both through
//! `run_server_with_handshake` - the same entry the SSH pull drives - and
//! forces INC_RECURSE the way an upstream client would: the sender's compact
//! flag string carries `-e.i...`, so the sender's `setup_protocol` sets
//! `CF_INC_RECURSE` and the receiver honours the flag verbatim
//! (upstream: compat.c:782). No production hook is involved.
//!
//! The tree holds 3 directories of 5,000 files plus a nested directory, well
//! above upstream's `MIN_FILECNT_LOOKAHEAD` (1,000) and `MAX_FILECNT_LOOKAHEAD`
//! (10,000), so the sender parks on its lookahead window and the transfer can
//! only finish if the receiver frees that window with mid-walk `NDX_DONE`s.
//! A 60-second watchdog turns a deadlock into a test failure.
//!
//! # Upstream Reference
//!
//! - `generator.c:3190` - `check_for_finished_files` writes `NDX_DONE`
//!   for each completed flist during the walk.
//! - `sender.c:582-602` - the sender echoes it and frees the flist.
//! - `rsync.h:154-155` - `MIN_FILECNT_LOOKAHEAD` / `MAX_FILECNT_LOOKAHEAD`.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::io::BufReader;
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use protocol::ProtocolVersion;
use transfer::{
    ServerConfig, ServerRole, ServerStats, TransferStats, perform_handshake_with_max,
    run_server_with_handshake,
};

const DIRS: usize = 3;
const FILES_PER_DIR: usize = 5_000;
const NESTED_FILES: usize = 40;
const WATCHDOG: Duration = Duration::from_secs(60);

/// Deterministic content of varied length; every 997th file is large enough
/// to span several delta blocks.
fn file_content(dir: usize, idx: usize) -> Vec<u8> {
    let len = if idx.is_multiple_of(997) {
        96 * 1024 + idx
    } else {
        (idx * 131 + dir * 17) % 3_000
    };
    let mut state = (dir as u32 + 1).wrapping_mul(2_654_435_761) ^ idx as u32;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8
        })
        .collect()
}

/// Builds the source tree and returns its regular-file count.
fn build_tree(src: &Path) -> usize {
    let mut files = 0;
    for dir in 0..DIRS {
        let d = src.join(format!("dir{dir}"));
        fs::create_dir_all(&d).expect("create dir");
        for idx in 0..FILES_PER_DIR {
            fs::write(d.join(format!("f{idx:05}")), file_content(dir, idx)).expect("write file");
            files += 1;
        }
    }
    let nested = src.join("dir1").join("nested").join("deeper");
    fs::create_dir_all(&nested).expect("create nested dir");
    for idx in 0..NESTED_FILES {
        fs::write(nested.join(format!("n{idx:02}")), file_content(DIRS, idx))
            .expect("write nested file");
        files += 1;
    }
    files
}

/// Recursively lists every entry under `root` as a sorted relative path.
fn list_tree(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("read_dir") {
            let path = entry.expect("dir entry").path();
            out.push(path.strip_prefix(root).expect("under root").to_path_buf());
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Runs one side of the transfer: handshake, then the server entry point.
fn run_side(config: ServerConfig, stream: UnixStream) -> std::io::Result<ServerStats> {
    let mut reader = BufReader::with_capacity(32 * 1024, stream.try_clone()?);
    let mut writer = stream;
    let handshake = perform_handshake_with_max(&mut reader, &mut writer, ProtocolVersion::V32)?;
    run_server_with_handshake(config, handshake, &mut reader, writer, None, None, None)
}

/// Pulls `src/` into `dst` over a socket pair with INC_RECURSE forced, using
/// the short options `opts` on both sides, and returns the receiver's stats.
///
/// Panics if either side fails or the watchdog expires.
fn forced_inc_recurse_pull(src: &Path, dst: &Path, opts: &str) -> TransferStats {
    forced_inc_recurse_pull_with(src, dst, opts, |_, _| {})
}

/// [`forced_inc_recurse_pull`] with a hook that adjusts the sender and
/// receiver configs after parsing, for the client-only flags (`--list-only`,
/// `--only-write-batch`) that core sets on the receiver config directly.
fn forced_inc_recurse_pull_with(
    src: &Path,
    dst: &Path,
    opts: &str,
    configure: impl FnOnce(&mut ServerConfig, &mut ServerConfig),
) -> TransferStats {
    // The `i` letter is what an upstream client sends to request INC_RECURSE
    // (options.c:3789).
    loopback_pull(src, dst, opts, "iLsfxCIvu", configure)
}

/// Pulls `src/` into `dst` over a socket pair, advertising the capability
/// letters `sender_caps` to the sender, and returns the receiver's stats.
///
/// Panics if either side fails or the watchdog expires.
fn loopback_pull(
    src: &Path,
    dst: &Path,
    opts: &str,
    sender_caps: &str,
    configure: impl FnOnce(&mut ServerConfig, &mut ServerConfig),
) -> TransferStats {
    // Sender: `--server --sender -{opts}e.{sender_caps} . src/`.
    let mut src_arg = src.to_path_buf().into_os_string();
    src_arg.push("/");
    let mut sender_cfg = ServerConfig::from_flag_string_and_args(
        ServerRole::Generator,
        format!("-{opts}e.{sender_caps}"),
        vec![src_arg],
    )
    .expect("sender config");

    // Receiver: the client half of an SSH pull (drive.rs `run_pull_transfer`).
    let mut receiver_cfg = ServerConfig::from_flag_string_and_args(
        ServerRole::Receiver,
        format!("-{opts}e.LsfxCIvu"),
        vec![OsString::from(dst.as_os_str())],
    )
    .expect("receiver config");
    receiver_cfg.connection.client_mode = true;
    configure(&mut sender_cfg, &mut receiver_cfg);

    let (sender_sock, receiver_sock) = UnixStream::pair().expect("socket pair");
    let kill_sender = sender_sock.try_clone().expect("clone sender socket");
    let kill_receiver = receiver_sock.try_clone().expect("clone receiver socket");

    let (tx, rx) = mpsc::channel();
    let sender_tx = tx.clone();
    thread::spawn(move || {
        let _ = sender_tx.send(("sender", run_side(sender_cfg, sender_sock)));
    });
    thread::spawn(move || {
        let _ = tx.send(("receiver", run_side(receiver_cfg, receiver_sock)));
    });

    let start = Instant::now();
    let mut receiver_stats = None;
    for _ in 0..2 {
        let remaining = WATCHDOG.saturating_sub(start.elapsed());
        let (side, result) = match rx.recv_timeout(remaining) {
            Ok(done) => done,
            Err(_) => {
                // Unblock both peers so the threads exit, then fail.
                let _ = kill_sender.shutdown(Shutdown::Both);
                let _ = kill_receiver.shutdown(Shutdown::Both);
                panic!(
                    "watchdog: transfer did not finish within {WATCHDOG:?} - \
                     sender and receiver deadlocked"
                );
            }
        };
        let stats = result.unwrap_or_else(|e| panic!("{side} failed: {e}"));
        if let ServerStats::Receiver(stats) = stats {
            receiver_stats = Some(stats);
        }
    }
    receiver_stats.expect("receiver returned receiver stats")
}

/// A forced-INC_RECURSE pull of a multi-segment tree completes through the
/// streaming receiver, reproduces the source byte for byte, and releases
/// sub-list segments mid-walk - the release is what keeps the sender's
/// lookahead window open, so a zero count means the streaming path never ran.
#[test]
fn inc_recurse_receiver_loopback_pulls_multi_segment_tree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    let expected_files = build_tree(&src);

    let stats = forced_inc_recurse_pull(&src, &dst, "rt");

    assert!(
        stats.segments_released_mid_walk > 0,
        "no sub-list segment was released mid-walk: the streaming INC_RECURSE \
         driver did not run (stats: {stats:?})"
    );
    assert_eq!(
        stats.files_transferred, expected_files,
        "every regular file must be transferred exactly once"
    );

    // upstream: flist.c:3339-3352 / flist.c:1639-1640 - the `--stats` tallies
    // are bumped as each entry arrives, so segments released mid-walk must not
    // shrink them. Directories: `.`, `dir0..dir2`, `dir1/nested`, `.../deeper`.
    let expected_size: u64 = (0..DIRS)
        .flat_map(|dir| (0..FILES_PER_DIR).map(move |idx| (dir, idx)))
        .chain((0..NESTED_FILES).map(|idx| (DIRS, idx)))
        .map(|(dir, idx)| file_content(dir, idx).len() as u64)
        .sum();
    assert_eq!(
        (
            stats.num_dirs,
            stats.num_symlinks,
            stats.num_devices,
            stats.num_specials
        ),
        (1 + DIRS as u64 + 2, 0, 0, 0),
        "per-type tallies must count every received directory"
    );
    assert_eq!(
        stats.total_source_bytes, expected_size,
        "total size must sum every regular file"
    );

    let src_entries = list_tree(&src);
    assert_eq!(
        src_entries,
        list_tree(&dst),
        "destination tree shape differs"
    );
    for rel in &src_entries {
        let s = src.join(rel);
        if s.is_file() {
            let d = dst.join(rel);
            assert!(
                fs::read(&s).expect("read src") == fs::read(&d).expect("read dst"),
                "content mismatch for {}",
                rel.display()
            );
        }
    }
}

/// Hard-link groups that span INC_RECURSE sub-lists keep one inode on the
/// receiver.
///
/// Under INC_RECURSE the sender numbers a group by the wire NDX of its first
/// member *in send order*, and that NDX includes the one-slot gap each
/// sub-list opens (flist.c:845-852, flist.c:3614). Numbering from the sorted
/// pre-partition list instead names the wrong entry: upstream's receiver
/// aborts with `hard-link gnum N precedes flist start M` (hlink.c:125-141),
/// and this receiver silently transfers the follower as a separate copy.
///
/// Two shapes are pinned:
/// - `dir2/hl_to_dir0` -> `dir0/f00003`: the leader is in an earlier sibling
///   sub-list, so the follower is unabbreviated.
/// - `dir0/sub/x` -> `dir0/y`: the leader is in the parent directory's
///   sub-list and the follower in a nested one.
#[test]
fn inc_recurse_receiver_loopback_links_hard_links_across_segments() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    for dir in 0..DIRS {
        let d = src.join(format!("dir{dir}"));
        fs::create_dir_all(&d).expect("create dir");
        for idx in 0..5 {
            fs::write(d.join(format!("f{idx:05}")), file_content(dir, idx)).expect("write file");
        }
    }
    let sub = src.join("dir0").join("sub");
    fs::create_dir_all(&sub).expect("create sub dir");
    fs::write(sub.join("x"), b"shared by dir0/y").expect("write sub/x");
    fs::hard_link(sub.join("x"), src.join("dir0").join("y")).expect("link dir0/y");
    fs::hard_link(
        src.join("dir0").join("f00003"),
        src.join("dir2").join("hl_to_dir0"),
    )
    .expect("link dir2/hl_to_dir0");
    // 15 plain files + sub/x; the two followers are linked, not transferred.
    let unique_files = DIRS * 5 + 1;

    let stats = forced_inc_recurse_pull(&src, &dst, "rtH");

    for (leader, follower) in [("dir0/f00003", "dir2/hl_to_dir0"), ("dir0/y", "dir0/sub/x")] {
        let a = fs::metadata(dst.join(leader)).expect("stat leader");
        let b = fs::metadata(dst.join(follower)).expect("stat follower");
        assert_eq!(
            (a.dev(), a.ino()),
            (b.dev(), b.ino()),
            "{follower} must be a hard link to {leader}"
        );
        assert_eq!(
            fs::read(dst.join(follower)).expect("read follower"),
            fs::read(src.join(follower)).expect("read source"),
            "content mismatch for {follower}"
        );
    }
    assert_eq!(
        stats.files_transferred, unique_files,
        "each hard-link group's data must be transferred exactly once"
    );
}

/// A compressed pull decodes every sub-list's file data with the one zstd
/// stream the sender keeps open for the whole session.
///
/// The sender's compressor is created once and only flushed between files, so
/// the data of the second sub-list continues the frame the first one opened.
/// A decoder created afresh for a later sub-list sees that continuation
/// without a frame header and fails with `Unknown frame descriptor`.
///
/// upstream: token.c:839-924 recv_zstd_token() creates `zstd_dctx` once
/// (`decomp_init_done`, token.c:841-861) and never resets it between files or file lists.
#[cfg(feature = "zstd")]
#[test]
fn inc_recurse_zstd_pull_decodes_every_segment_with_one_stream() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    for dir in 0..DIRS {
        let d = src.join(format!("dir{dir}"));
        fs::create_dir_all(&d).expect("create dir");
        for idx in 0..5 {
            fs::write(d.join(format!("f{idx:05}")), file_content(dir, idx + 1))
                .expect("write file");
        }
    }

    // `z` with the `v` capability on both sides negotiates the first shared
    // entry of "zstd lz4 zlibx zlib" (compat.c:544 negotiate_the_strings()),
    // which is zstd.
    let stats = forced_inc_recurse_pull(&src, &dst, "rtz");

    assert_eq!(stats.files_transferred, DIRS * 5);
    for rel in list_tree(&src) {
        let s = src.join(&rel);
        if s.is_file() {
            assert_eq!(
                fs::read(&s).expect("read src"),
                fs::read(dst.join(&rel)).expect("read dst"),
                "content mismatch for {}",
                rel.display()
            );
        }
    }
}

/// Directories of the wide tree the non-transfer modes pull: several modest
/// ones plus one that alone exceeds `MAX_FILECNT_LOOKAHEAD` (10,000), so its
/// single sub-list overruns the sender's window by itself.
const WIDE_SMALL_DIRS: usize = 3;
const WIDE_SMALL_FILES: usize = 1_000;
const WIDE_BIG_FILES: usize = 10_500;

/// Builds the wide tree and returns its regular-file count.
fn build_wide_tree(src: &Path) -> usize {
    let mut files = 0;
    let mut fill = |dir: &Path, count: usize| {
        fs::create_dir_all(dir).expect("create dir");
        for idx in 0..count {
            fs::write(dir.join(format!("f{idx:05}")), format!("{idx}\n")).expect("write file");
            files += 1;
        }
    };
    for dir in 0..WIDE_SMALL_DIRS {
        fill(&src.join(format!("small{dir}")), WIDE_SMALL_FILES);
    }
    fill(&src.join("big"), WIDE_BIG_FILES);
    files
}

/// Asserts the receiver ran the lazy per-segment walk: a mid-walk release is
/// the only thing that reopens the sender's window, so a zero count means the
/// eager drain ran (and could only have finished below the window).
fn assert_streamed(stats: &TransferStats) {
    assert!(
        stats.segments_released_mid_walk > 0,
        "no sub-list segment was released mid-walk: the non-transfer mode did \
         not run through the lazy INC_RECURSE consumer"
    );
}

/// `--list-only` over a forced-INC_RECURSE pull of more than
/// `MAX_FILECNT_LOOKAHEAD` entries must finish and list every entry once.
///
/// upstream: generator.c:2016-2022 - `list_only` renders each entry inside
/// recv_generator(), and generate_files() still calls
/// check_for_finished_files() after every entry (generator.c:3357), so each
/// finished sub-list is released with an NDX_DONE during the walk. An eager
/// drain of the whole list first never frees the sender's window and both ends
/// block (io.c:903-910).
#[test]
fn inc_recurse_list_only_streams_past_lookahead_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    build_wide_tree(&src);

    let stats = forced_inc_recurse_pull_with(&src, &dst, "r", |sender, receiver| {
        sender.flags.list_only = true;
        receiver.flags.list_only = true;
    });

    assert_streamed(&stats);
    let mut listed: Vec<PathBuf> = stats
        .list_only_entries
        .iter()
        .map(|e| e.path.clone())
        .filter(|p| p.as_os_str() != ".")
        .collect();
    let listed_len = listed.len();
    listed.sort();
    listed.dedup();
    assert_eq!(listed.len(), listed_len, "an entry was listed twice");
    assert_eq!(
        listed,
        list_tree(&src),
        "listing must cover every source entry"
    );
    assert!(
        list_tree(&dst).is_empty(),
        "--list-only must not write the destination"
    );
}

/// `--dry-run` over a forced-INC_RECURSE pull of more than
/// `MAX_FILECNT_LOOKAHEAD` entries must finish, request every file once, and
/// leave the destination untouched.
///
/// upstream: generator.c:2836-2892 - the `!do_xfers` request is NDX + iflags;
/// check_for_finished_files() (generator.c:3110-3204) still releases each
/// finished sub-list mid-walk, and the sender's echo stream may carry the next
/// sub-list ahead of a file echo (rsync.c:327-436 read_ndx_and_attrs).
#[test]
fn inc_recurse_dry_run_streams_past_lookahead_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    let files = build_wide_tree(&src);

    let stats = forced_inc_recurse_pull(&src, &dst, "rtn");

    assert_streamed(&stats);
    assert_eq!(
        stats.files_transferred, files,
        "a dry run must count every regular file the real run would move"
    );
    assert!(
        list_tree(&dst).is_empty(),
        "--dry-run must not write the destination"
    );
}

/// `--only-write-batch` over a forced-INC_RECURSE pull of more than
/// `MAX_FILECNT_LOOKAHEAD` entries must finish, drain every delta, and leave
/// the destination untouched.
///
/// upstream: main.c:2163-2164 forces `dry_run` with `do_xfers` still set, so the
/// generator sends real sum heads and a pull receiver drains each delta with
/// discard_receive_data() (receiver.c:1075-1086); the per-sub-list NDX_DONE
/// release is the same check_for_finished_files() walk.
#[test]
fn inc_recurse_only_write_batch_streams_past_lookahead_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    build_wide_tree(&src);

    let stats = forced_inc_recurse_pull_with(&src, &dst, "rt", |_, receiver| {
        receiver.flags.only_write_batch = true;
        receiver.flags.dry_run = true;
    });

    assert_streamed(&stats);
    assert!(
        list_tree(&dst).is_empty(),
        "--only-write-batch must not write the destination"
    );
}

/// A real transfer of a tree holding one directory larger than
/// `MAX_FILECNT_LOOKAHEAD` must finish and reproduce every file.
///
/// The directory's sub-list alone fills the sender's window, so the sender
/// queues nothing behind it until the receiver releases the list ahead of it.
/// upstream: generator.c:3340-3378 walks `cur_flist` on its own `used` count and
/// only waits for the next list after finishing it; a receiver that waits for
/// the next sub-list before walking the big one never sends that release.
#[test]
fn inc_recurse_transfer_streams_directory_larger_than_lookahead_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&dst).expect("create dst");
    let files = build_wide_tree(&src);

    let stats = forced_inc_recurse_pull(&src, &dst, "rt");

    assert_streamed(&stats);
    assert_eq!(
        stats.files_transferred, files,
        "every file must be transferred"
    );
    assert_eq!(
        list_tree(&src),
        list_tree(&dst),
        "destination tree shape differs"
    );
}

/// Builds a small tree whose sub-lists all fit in the sender's window: nested
/// and empty directories, a symlink, and files at several depths.
fn build_small_tree(src: &Path) {
    for dir in ["a/b/c", "d", "empty"] {
        fs::create_dir_all(src.join(dir)).expect("create dir");
    }
    for idx in 0..12 {
        fs::write(src.join(format!("a/f{idx:02}")), file_content(0, idx)).expect("write file");
        fs::write(src.join(format!("d/g{idx:02}")), file_content(1, idx)).expect("write file");
    }
    fs::write(src.join("a/b/c/deep"), b"deep\n").expect("write deep");
    fs::write(src.join("top"), b"top\n").expect("write top");
    std::os::unix::fs::symlink("top", src.join("link")).expect("symlink");
}

/// Pulls `src` twice in one non-transfer mode - once with INC_RECURSE forced
/// (per-segment walk) and once without (the whole list received up front) -
/// into fresh destinations, and returns both receiver stats.
fn pull_both_ways(
    src: &Path,
    opts: &str,
    configure: impl Fn(&mut ServerConfig, &mut ServerConfig),
) -> (TransferStats, TransferStats) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (inc_dst, flat_dst) = (tmp.path().join("inc"), tmp.path().join("flat"));
    fs::create_dir_all(&inc_dst).expect("create dst");
    fs::create_dir_all(&flat_dst).expect("create dst");
    let streamed = loopback_pull(src, &inc_dst, opts, "iLsfxCIvu", &configure);
    let whole = loopback_pull(src, &flat_dst, opts, "LsfxCIvu", &configure);
    assert!(
        list_tree(&inc_dst).is_empty() && list_tree(&flat_dst).is_empty(),
        "a non-transfer mode must not write the destination"
    );
    (streamed, whole)
}

/// `--list-only` rendered segment by segment lists the same entries, in the
/// same order and with the same attributes, as the whole-list rendering.
///
/// upstream: generator.c:2016-2022 lists each entry as recv_generator() reaches
/// it, and generate_files() reaches them in file-list order one sub-list at a
/// time (generator.c:3340-3379); the listing upstream 3.5.1 prints for an
/// incremental pull is the same sorted-tree order as a non-incremental one.
#[test]
fn inc_recurse_list_only_matches_whole_list_listing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    build_small_tree(&src);

    let (streamed, whole) = pull_both_ways(&src, "rl", |sender, receiver| {
        sender.flags.list_only = true;
        receiver.flags.list_only = true;
    });

    let render = |stats: &TransferStats| -> Vec<String> {
        stats
            .list_only_entries
            .iter()
            .map(|e| {
                format!(
                    "{:o} {} {} {} {:?}",
                    e.mode,
                    e.size,
                    e.mtime,
                    e.path.display(),
                    e.symlink_target
                )
            })
            .collect()
    };
    assert!(
        streamed.segments_released_mid_walk > 0,
        "the INC_RECURSE pull must take the per-segment walk"
    );
    assert_eq!(
        render(&streamed),
        render(&whole),
        "per-segment listing must equal the whole-list listing"
    );
}

/// `--dry-run` tallied segment by segment reports what the whole-list dry run
/// reports: the same files requested, bytes, and created entries.
///
/// upstream: receiver.c:1049 counts each `!do_xfers` request and
/// receiver.c:999-1012 each ITEM_IS_NEW, whichever sub-list the entry is in.
#[test]
fn inc_recurse_dry_run_matches_whole_list_tallies() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    build_small_tree(&src);

    let (streamed, whole) = pull_both_ways(&src, "rltn", |_, _| {});

    assert!(
        streamed.segments_released_mid_walk > 0,
        "the INC_RECURSE pull must take the per-segment walk"
    );
    let tallies = |stats: &TransferStats| {
        (
            stats.files_transferred,
            stats.transferred_file_size,
            stats.directories_created,
            format!("{:?}", stats.created_stats),
        )
    };
    assert_eq!(tallies(&streamed), tallies(&whole));
    assert_eq!(
        streamed.files_transferred, 26,
        "every regular file is requested"
    );
}

/// Sets `--delete` on both ends of a loopback pull, plus whatever `extra`
/// adds to the receiver (a server sender gets `--delete` in its arguments too).
fn with_delete(extra: impl Fn(&mut ServerConfig)) -> impl Fn(&mut ServerConfig, &mut ServerConfig) {
    move |sender, receiver| {
        sender.flags.delete = true;
        receiver.flags.delete = true;
        extra(receiver);
    }
}

/// Writes `content` to `path` with the mtime of `like`, so a `-t` quick check
/// (same size and mtime) leaves the destination file alone.
fn write_matching(path: &Path, content: &[u8], like: &Path) {
    fs::write(path, content).expect("write dest file");
    let mtime = fs::metadata(like)
        .expect("stat src")
        .modified()
        .expect("mtime");
    fs::File::options()
        .write(true)
        .open(path)
        .expect("open dest file")
        .set_modified(mtime)
        .expect("set mtime");
}

/// Builds `src/{a/keep, b/wanted}` and a destination holding one extraneous
/// file per directory plus an up-to-date copy of `b/wanted`. Returns the
/// destination inode of `b/wanted`.
///
/// Three sub-lists arrive: `.` (listing `a` and `b`), then `a`, then `b`. When
/// the root is walked only the first has been read, so a keep-set wider than
/// one sub-list sees `b` with no children and condemns `b/wanted`.
fn build_bait_tree(src: &Path, dst: &Path) -> u64 {
    for dir in ["a", "b"] {
        fs::create_dir_all(src.join(dir)).expect("create src dir");
        fs::create_dir_all(dst.join(dir)).expect("create dst dir");
    }
    fs::write(src.join("a/keep"), b"keep").expect("write keep");
    fs::write(src.join("b/wanted"), b"wanted, not yet received").expect("write wanted");
    write_matching(
        &dst.join("b/wanted"),
        b"wanted, not yet received",
        &src.join("b/wanted"),
    );
    for extra in ["extra_root", "a/extra_a", "b/extra_b"] {
        fs::write(dst.join(extra), b"extraneous").expect("write extra");
    }
    fs::metadata(dst.join("b/wanted"))
        .expect("stat wanted")
        .ino()
}

/// The data-loss guard for per-directory delete under INC_RECURSE: a
/// `--delete-during` pull deletes every extraneous entry, and an up-to-date
/// destination file whose sub-list has not arrived when the walk starts is
/// never touched - not deleted and re-sent, but the same inode.
///
/// upstream: generator.c:3317-3335 deletes in each sub-list's parent as that
/// sub-list becomes `cur_flist`, and generator.c:408 probes only that list, so
/// a name is judged only once its directory's complete list is in hand.
#[test]
fn inc_recurse_delete_during_spares_a_wanted_file_of_a_later_segment() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    let wanted_ino = build_bait_tree(&src, &dst);

    let stats = forced_inc_recurse_pull_with(&src, &dst, "rt", with_delete(|_| {}));

    assert_streamed(&stats);
    for extra in ["extra_root", "a/extra_a", "b/extra_b"] {
        assert!(
            fs::symlink_metadata(dst.join(extra)).is_err(),
            "extraneous {extra} must be deleted"
        );
    }
    assert_eq!(
        fs::metadata(dst.join("b/wanted"))
            .expect("b/wanted survives")
            .ino(),
        wanted_ino,
        "b/wanted was deleted and re-sent: a keep-set wider than its own \
         sub-list judged it before its sub-list arrived"
    );
    assert_eq!(
        stats.delete_stats.files, 3,
        "exactly the three extraneous files are deleted, counted across \
         segments into one NDX_DEL_STATS tally"
    );
    assert_eq!(list_tree(&src), list_tree(&dst), "destination tree differs");
}

/// `--delete-delay` decides per sub-list but unlinks after the walk; the end
/// state and the tally match `--delete-during`.
///
/// upstream: generator.c:413-414 remember_delete() inside the per-sub-list
/// delete_in_dir(), generator.c:3449-3450 do_delayed_deletions() after it.
#[test]
fn inc_recurse_delete_delay_matches_delete_during() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    let wanted_ino = build_bait_tree(&src, &dst);

    let stats = forced_inc_recurse_pull_with(
        &src,
        &dst,
        "rt",
        with_delete(|receiver| receiver.deletion.late_delete = true),
    );

    assert_streamed(&stats);
    assert_eq!(list_tree(&src), list_tree(&dst), "destination tree differs");
    assert_eq!(
        fs::metadata(dst.join("b/wanted"))
            .expect("b/wanted survives")
            .ino(),
        wanted_ino,
        "b/wanted must never be condemned"
    );
    assert_eq!(stats.delete_stats.files, 3);
}

/// An empty source directory still gets its (empty) sub-list, and walking it
/// deletes every destination entry inside.
///
/// upstream: generator.c:3317 runs delete_in_dir() for every sub-list with a
/// parent, whatever its length.
#[test]
fn inc_recurse_delete_empties_a_directory_whose_sub_list_is_empty() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("empty")).expect("create src dir");
    fs::create_dir_all(src.join("full")).expect("create src dir");
    fs::write(src.join("full/f"), b"f").expect("write f");
    fs::create_dir_all(dst.join("empty/stale_dir")).expect("create dst dir");
    fs::write(dst.join("empty/stale"), b"stale").expect("write stale");

    let stats = forced_inc_recurse_pull_with(&src, &dst, "rt", with_delete(|_| {}));

    assert_eq!(list_tree(&src), list_tree(&dst), "destination tree differs");
    assert_eq!(
        (stats.delete_stats.files, stats.delete_stats.dirs),
        (1, 1),
        "the stale file and directory are both deleted"
    );
}

/// A source directory the sender cannot read is a general I/O error, and no
/// directory walked once the receiver knows of it deletes anything, because
/// the source listing may be incomplete. The oc sender scans the whole tree
/// before its first list, so the error is known before any directory is
/// walked and every extraneous entry survives.
///
/// upstream: generator.c:365-372 tests the global `io_error` as each
/// delete_in_dir() starts, and flist.c:3293-3314 folds each list's trailer into it
/// as the list is read.
#[test]
fn inc_recurse_delete_skips_every_directory_after_a_source_io_error() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    for dir in ["a", "b/locked", "c"] {
        fs::create_dir_all(src.join(dir)).expect("create src dir");
        fs::create_dir_all(dst.join(dir)).expect("create dst dir");
    }
    for dir in ["a", "c"] {
        fs::write(src.join(dir).join("k"), b"k").expect("write k");
        fs::write(dst.join(dir).join("x"), b"x").expect("write x");
    }
    let locked = src.join("b/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
    if fs::read_dir(&locked).is_ok() {
        // A privileged user reads it anyway; there is no error to observe.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");
        return;
    }

    let stats = forced_inc_recurse_pull_with(&src, &dst, "rt", with_delete(|_| {}));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");

    assert_ne!(
        stats.io_error & 1,
        0,
        "the unreadable directory is an I/O error"
    );
    for dir in ["a", "c"] {
        assert!(
            dst.join(dir).join("x").exists(),
            "{dir}/x must survive: the error is known before {dir} is walked"
        );
    }
}

/// A `--delete` pull of more than `MAX_FILECNT_LOOKAHEAD` entries streams:
/// the batch driver it used to fall back to drains every sub-list before the
/// walk and deadlocks against the sender's window. Every directory's
/// extraneous entry is deleted and every source file arrives.
///
/// upstream: generator.c:3317-3335 deletes per sub-list inside the same walk
/// that releases each finished list (generator.c:3357).
#[test]
fn inc_recurse_delete_streams_past_lookahead_window() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    let files = build_wide_tree(&src);
    let dirs: Vec<PathBuf> = list_tree(&src)
        .into_iter()
        .filter(|rel| src.join(rel).is_dir())
        .collect();
    for dir in &dirs {
        fs::create_dir_all(dst.join(dir)).expect("create dst dir");
        fs::write(dst.join(dir).join("zz_extra"), b"x").expect("write extra");
    }

    let stats = forced_inc_recurse_pull_with(&src, &dst, "rt", with_delete(|_| {}));

    assert_streamed(&stats);
    assert_eq!(stats.files_transferred, files);
    assert_eq!(stats.delete_stats.files as usize, dirs.len());
    assert_eq!(list_tree(&src), list_tree(&dst), "destination tree differs");
}

/// A `--delete` pull deletes the same entries and reports the same tally
/// whether or not INC_RECURSE splits the list.
#[test]
fn inc_recurse_delete_matches_whole_list_delete() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("src");
    build_small_tree(&src);
    let dsts = [tmp.path().join("inc"), tmp.path().join("flat")];
    for dst in &dsts {
        fs::create_dir_all(dst.join("a/b/stale_dir")).expect("create dst dirs");
        for extra in ["x_root", "a/x_a", "a/b/c/x_deep", "empty/x_empty"] {
            fs::create_dir_all(dst.join(extra).parent().expect("parent"))
                .expect("create dst parent");
            fs::write(dst.join(extra), b"x").expect("write extra");
        }
    }

    let streamed = loopback_pull(&src, &dsts[0], "rlt", "iLsfxCIvu", with_delete(|_| {}));
    let whole = loopback_pull(&src, &dsts[1], "rlt", "LsfxCIvu", with_delete(|_| {}));

    assert_streamed(&streamed);
    assert_eq!(list_tree(&dsts[0]), list_tree(&src));
    assert_eq!(list_tree(&dsts[1]), list_tree(&src));
    assert_eq!(
        format!("{:?}", streamed.delete_stats),
        format!("{:?}", whole.delete_stats)
    );
}

/// With `-H --delete` the receiver reads ahead before it deletes, so a source
/// directory further on that cannot be read stops the deletion at the top.
///
/// WHY: without the lookahead the extra files at the top are gone before the
/// error is known, exit 23 either way. The error has to arrive with the list of
/// the directory that failed, so the sender lists each directory when it sends
/// it; that producer does not take `-H`, which only the receiver needs here. The
/// run without `-H` proves that the error does come too late for the top.
///
/// The error is a symlink loop under `--copy-links`, which root cannot read
/// either.
///
/// upstream: generator.c `generate_files()` - `while (!flist_eof && file_total <
/// MIN_FILECNT_LOOKAHEAD/2) wait_for_receiver();`
#[test]
fn hard_links_read_ahead_before_deleting() {
    let _lazy = platform::env::EnvGuard::set("OC_RSYNC_LAZY_FLIST", "1");
    for (opts, kept) in [("rH", true), ("r", false)] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        for dir in [src.join("a"), src.join("zz"), dst.join("stale")] {
            fs::create_dir_all(dir).expect("create dir");
        }
        fs::write(src.join("a/f"), b"f").expect("write source file");
        std::os::unix::fs::symlink("loop", src.join("zz/loop")).expect("create loop");
        fs::write(dst.join("stale/s"), b"old").expect("write extra file");

        let stats = forced_inc_recurse_pull_with(&src, &dst, opts, |sender, receiver| {
            sender.flags.hard_links = false;
            sender.flags.copy_links = true;
            sender.flags.delete = true;
            receiver.flags.copy_links = true;
            receiver.flags.delete = true;
        });

        assert_ne!(stats.io_error, 0, "-{opts}: the source error must arrive");
        assert!(dst.join("a/f").exists(), "-{opts}: the rest is copied");
        assert_eq!(dst.join("stale/s").exists(), kept, "-{opts}: extra file");
    }
}
