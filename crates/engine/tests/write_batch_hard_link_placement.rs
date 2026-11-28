//! Where a streamed local `--write-batch -H` puts a hard-link group's data.
//!
//! rsync 3.5.2's generator transfers the member flagged `FLAG_HLINK_LAST`
//! and links the others to it, so a batch must carry the group's data at
//! that member's NDX or a `--read-batch` finds no data for the member it
//! wants. oc writes the data at the last member listed when the walk reaches
//! it, read from that member's source file.
//!
//! - A group inside one directory, and a group across directories inside the
//!   1000-entry lookahead: rsync 3.5.2's `--read-batch -i` rows for oc's
//!   batch equal its rows for its own batch, and the trees match.
//! - A group whose last member is listed beyond the lookahead: 3.5.2 links
//!   the later member at its own place once the transferred one is done, and
//!   its rows for oc's batch equal its rows for its own.
//! - The same group under `-X`: each linked member's record ends with an
//!   empty xattr answer.
//!
//! The cells need the rsync 3.5.2 oracle (`OC_RSYNC_UPSTREAM_BIN_3_5_2`,
//! required under `OC_RSYNC_UPSTREAM_COMPAT=1`).
//!
//! # Upstream Reference
//!
//! - `io.c:1996` wait_for_receiver() -> `hlink.c:200` match_hard_links() ->
//!   `hlink.c:216` match_gnums(): `FLAG_HLINK_LAST` set at :184, cleared on
//!   an earlier list's member at :151
//! - `generator.c:2255-2259` - a missing non-LAST member is parked
//! - `generator.c:1980` - a member after the first goes through
//!   hard_link_check()

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::tempdir;
use test_support::{Deadlined, UpstreamVersion, run_deadlined};

const TIMEOUT: Duration = Duration::from_secs(120);

/// Each path's content (`None` for a directory) and the sorted groups of
/// paths that share an inode.
type Snapshot = (BTreeMap<PathBuf, Option<Vec<u8>>>, Vec<Vec<PathBuf>>);

fn snapshot(root: &Path) -> Snapshot {
    fn walk(
        root: &Path,
        dir: &Path,
        entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
        inodes: &mut BTreeMap<u64, Vec<PathBuf>>,
    ) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("dir entry").path();
            let relative = path.strip_prefix(root).expect("under root").to_path_buf();
            let meta = fs::symlink_metadata(&path).expect("lstat");
            if meta.is_dir() {
                entries.insert(relative, None);
                walk(root, &path, entries, inodes);
            } else {
                entries.insert(relative.clone(), Some(fs::read(&path).expect("read")));
                if meta.nlink() > 1 {
                    inodes.entry(meta.ino()).or_default().push(relative);
                }
            }
        }
    }
    let mut entries = BTreeMap::new();
    let mut inodes = BTreeMap::new();
    walk(root, root, &mut entries, &mut inodes);
    let mut links: Vec<Vec<PathBuf>> = inodes
        .into_values()
        .map(|mut group| {
            group.sort();
            group
        })
        .collect();
    links.sort();
    (entries, links)
}

fn output(cmd: &mut Command, what: &str) -> String {
    let Deadlined::Finished {
        status,
        stdout,
        stderr,
    } = run_deadlined(cmd, TIMEOUT).unwrap_or_else(|e| panic!("spawn {what}: {e}"))
    else {
        panic!("{what} timed out after {TIMEOUT:?}");
    };
    assert!(
        status.success(),
        "{what} failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    String::from_utf8(stdout).expect("utf-8 output")
}

/// The itemize rows, without the byte-count trailer; each run names its own
/// destination in the `created directory` line.
fn rows(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .filter(|line| !line.starts_with("sent ") && !line.starts_with("total size is "))
        .map(|line| {
            if line.starts_with("created directory ") {
                "created directory"
            } else {
                line
            }
        })
        .collect()
}

/// Writes a `-rtH` batch of `source` with `writer` and `flags`, replays it
/// with `reader --read-batch -i` and returns the replay's rows and tree.
fn write_then_replay(
    writer: &Path,
    reader: &Path,
    source: &Path,
    root: &Path,
    tag: &str,
    flags: &[&str],
    existing: Option<fn(&Path)>,
) -> (String, Snapshot) {
    let batch = root.join(format!("{tag}.batch"));
    if let Some(existing) = existing {
        existing(&root.join(format!("{tag}.written")));
        existing(&root.join(format!("{tag}.replay")));
    }
    let mut src_arg = source.as_os_str().to_owned();
    src_arg.push("/");
    output(
        Command::new(writer)
            .arg("-rtH")
            .args(flags)
            .arg(format!("--write-batch={}", batch.display()))
            .arg(&src_arg)
            .arg(root.join(format!("{tag}.written"))),
        &format!("{tag} --write-batch"),
    );
    let dest = root.join(format!("{tag}.replay"));
    let rows = output(
        Command::new(reader)
            .arg("-rtHi")
            .args(flags)
            .arg(format!("--read-batch={}", batch.display()))
            .arg(&dest),
        &format!("{tag} --read-batch"),
    );
    (rows, snapshot(&dest))
}

/// rsync 3.5.2 replays oc's batch of `build`'s tree row for row as it
/// replays its own, follower rows included, and both rebuild the source
/// with its links.
fn assert_replay_matches_upstream(build: fn(&Path), flags: &[&str]) {
    assert_replay_onto_matches_upstream(build, None, flags);
}

/// The same, with `existing` laid out in both destinations first.
fn assert_replay_onto_matches_upstream(
    build: fn(&Path),
    existing: Option<fn(&Path)>,
    flags: &[&str],
) {
    compare_replays(build, existing, flags, RowOrder::Exact);
}

/// How the replays' rows are compared.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowOrder {
    /// Row for row.
    Exact,
    /// The same rows, in any order.
    AnyOrder,
}

fn compare_replays(build: fn(&Path), existing: Option<fn(&Path)>, flags: &[&str], order: RowOrder) {
    let Some(oracle) = test_support::require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("src");
    build(&source);
    let expected = snapshot(&source);
    let (ours, ours_tree) = write_then_replay(
        &test_support::oc_rsync_bin(),
        oracle.binary(),
        &source,
        temp.path(),
        "oc",
        flags,
        existing,
    );
    let (theirs, theirs_tree) = write_then_replay(
        oracle.binary(),
        oracle.binary(),
        &source,
        temp.path(),
        "up",
        flags,
        existing,
    );
    assert_eq!(theirs_tree, expected, "3.5.2 replays its own batch");
    assert_eq!(ours_tree, expected, "3.5.2 replays oc's batch");
    let (mut ours_rows, mut theirs_rows) = (rows(&ours), rows(&theirs));
    if order == RowOrder::AnyOrder {
        ours_rows.sort_unstable();
        theirs_rows.sort_unstable();
    }
    assert_eq!(ours_rows, theirs_rows, "3.5.2 --read-batch -i rows");
    assert!(
        rows(&theirs).iter().any(|row| row.starts_with("hf")),
        "the fixture links a member: {theirs}"
    );
}

/// Three linked names in one directory, between unlinked files.
fn build_same_directory_group(root: &Path) {
    fs::create_dir_all(root.join("d")).expect("mkdir");
    fs::write(root.join("d/a"), b"group\n").expect("write");
    fs::hard_link(root.join("d/a"), root.join("d/m")).expect("link");
    fs::hard_link(root.join("d/a"), root.join("d/z")).expect("link");
    for name in ["b", "n", "y"] {
        fs::write(root.join("d").join(name), name).expect("write");
    }
}

/// Linked names in three sibling directories and at the top, all listed
/// well inside the lookahead.
fn build_cross_directory_group(root: &Path) {
    for dir in ["a", "b", "c"] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
        fs::write(root.join(dir).join("own"), dir).expect("write");
    }
    fs::write(root.join("a/x"), b"shared\n").expect("write");
    fs::hard_link(root.join("a/x"), root.join("b/x")).expect("link");
    fs::hard_link(root.join("a/x"), root.join("c/x")).expect("link");
    fs::hard_link(root.join("a/x"), root.join("top")).expect("link");
}

#[test]
fn a_group_in_one_directory_replays_like_upstream() {
    assert_replay_matches_upstream(build_same_directory_group, &[]);
}

/// Without INC_RECURSE the whole list is matched at once, so the group's
/// LAST is its last member in the sorted list.
#[test]
fn a_group_in_one_flat_list_replays_like_upstream() {
    assert_replay_matches_upstream(build_same_directory_group, &["--no-inc-recursive"]);
}

/// The cross-directory group with xattrs, one value long enough to be
/// sent abbreviated.
fn build_cross_directory_group_with_xattrs(root: &Path) {
    build_cross_directory_group(root);
    xattr::set(root.join("a/x"), "user.long", &[b'v'; 200]).expect("set xattr");
    xattr::set(root.join("a/own"), "user.short", b"q").expect("set xattr");
}

/// Under -X each linked member's record carries ITEM_REPORT_XATTR and the
/// end of an empty xattr answer: the transferred member already sent the
/// values (sender.c:488-490, xattrs.c:651-697).
///
/// A filesystem without user xattrs fails the cell where it sets them.
#[test]
fn a_group_with_xattrs_replays_like_upstream() {
    assert_replay_matches_upstream(build_cross_directory_group_with_xattrs, &["-X"]);
}

#[test]
fn a_group_across_directories_in_a_flat_list_replays_like_upstream() {
    assert_replay_matches_upstream(build_cross_directory_group, &["--no-inc-recursive"]);
}

#[test]
fn a_group_across_directories_in_the_lookahead_replays_like_upstream() {
    // 3.5.2 prints the follower rows from the records its generator
    // writes once the last member is done (hlink.c:510 finish_hard_link()).
    assert_replay_matches_upstream(build_cross_directory_group, &[]);
}

/// The first member's directory is walked before the last member's is
/// listed: twelve directories of 120 files lie between them, past the
/// 1000-entry lookahead.
fn build_group_past_the_lookahead(root: &Path) {
    fs::create_dir_all(root.join("a")).expect("mkdir");
    fs::write(root.join("a/x"), b"far apart\n").expect("write");
    for d in 1..=12 {
        let dir = root.join(format!("m{d:02}"));
        fs::create_dir_all(&dir).expect("mkdir");
        for f in 1..=120 {
            fs::write(dir.join(format!("f{f:03}")), format!("{d}/{f}\n")).expect("write");
        }
    }
    fs::create_dir_all(root.join("z")).expect("mkdir");
    fs::hard_link(root.join("a/x"), root.join("z/x")).expect("link");
}

/// a/x is the LAST member its list's match_gnums() sees, so it is sent;
/// z/x, listed later, links to the finished name at its own place
/// (hlink.c:366).
#[test]
fn a_group_past_the_lookahead_replays_like_upstream() {
    assert_replay_matches_upstream(build_group_past_the_lookahead, &[]);
}

/// `a/x` and `z/x` with `fill` files in `m/` between them. The root list
/// holds `.`, `a`, `m` and `z`, so the generator has read `4 + 1 + fill`
/// entries once `m/`'s list is in.
fn build_group_around_the_read_floor(root: &Path, fill: usize) {
    for dir in ["a", "m", "z"] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    fs::write(root.join("a/x"), b"linked\n").expect("write");
    for f in 0..fill {
        fs::write(root.join(format!("m/f{f:04}")), format!("{f}\n")).expect("write");
    }
    fs::hard_link(root.join("a/x"), root.join("z/x")).expect("link");
}

/// 495 entries read: the generator keeps reading lists while `file_total <
/// MIN_FILECNT_LOOKAHEAD/2` (generator.c:2861), so it has matched `z/`'s list
/// before it reaches `a/x`. That match clears `a/x`'s LAST (hlink.c:146-151)
/// and `z/x` carries the data.
#[test]
fn a_group_inside_the_generator_read_floor_replays_like_upstream() {
    assert_replay_matches_upstream(|root| build_group_around_the_read_floor(root, 490), &[]);
}

/// 500 entries read: the generator stops reading before `z/`'s list
/// (generator.c:2861), so `a/x` is still LAST when it is reached and carries
/// the data, though the sender has already listed `z/` (sender.c:524).
#[test]
fn a_group_at_the_generator_read_floor_replays_like_upstream() {
    assert_replay_matches_upstream(|root| build_group_around_the_read_floor(root, 495), &[]);
}

/// 1004 entries read once `m/`'s list is in: past the floor, so `a/x` is
/// LAST when reached, whether or not the sender has listed `z/` yet.
#[test]
fn a_group_well_past_the_generator_read_floor_replays_like_upstream() {
    assert_replay_matches_upstream(|root| build_group_around_the_read_floor(root, 999), &[]);
}

/// 1005 entries read once `m/`'s list is in: as at 999.
#[test]
fn a_group_a_lookahead_past_the_read_floor_replays_like_upstream() {
    assert_replay_matches_upstream(|root| build_group_around_the_read_floor(root, 1000), &[]);
}

/// oc replays its own batch of the same tree with the group linked.
#[test]
fn a_group_past_the_lookahead_replays_with_oc() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("src");
    build_group_past_the_lookahead(&source);
    let expected = snapshot(&source);
    let (_, own) = write_then_replay(
        &test_support::oc_rsync_bin(),
        &test_support::oc_rsync_bin(),
        &source,
        temp.path(),
        "oc-own",
        &[],
        None,
    );
    assert_eq!(
        own, expected,
        "oc replays its own batch with the group linked"
    );
}

/// Two members already in the destination: `a/x` with an older mtime and
/// `b/x` with mode 0600.
fn existing_members(dest: &Path) {
    for dir in ["a", "b"] {
        fs::create_dir_all(dest.join(dir)).expect("mkdir");
    }
    fs::write(dest.join("a/x"), b"shared\n").expect("write");
    fs::write(dest.join("b/x"), b"shared\n").expect("write");
    let set = |path: PathBuf, secs: i64| {
        test_support::file_times::set_file_mtime(path, filetime::FileTime::from_unix_time(secs, 0))
            .expect("mtime");
    };
    set(dest.join("a/x"), 1_546_300_800);
    set(dest.join("b/x"), 1_577_836_800);
    for dir in ["", "a", "b"] {
        set(dest.join(dir), DIR_TIME);
    }
    fs::set_permissions(
        dest.join("b/x"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .expect("chmod");
}

/// The directories' mtime in both trees, so only the members differ.
const DIR_TIME: i64 = 1_600_000_000;

/// The cross-directory group with its members' source mtime pinned, so an
/// existing member differs only where the fixture says.
fn build_cross_directory_group_dated(root: &Path) {
    build_cross_directory_group(root);
    for dir in ["", "a", "b", "c"] {
        test_support::file_times::set_file_mtime(
            root.join(dir),
            filetime::FileTime::from_unix_time(DIR_TIME, 0),
        )
        .expect("mtime");
    }
    test_support::file_times::set_file_mtime(
        root.join("a/x"),
        filetime::FileTime::from_unix_time(1_577_836_800, 0),
    )
    .expect("mtime");
}

/// An existing member carries the data: rsync 3.5.2 transfers `a/x`
/// (`>f..t`), and `b/x`, `c/x` and `top` join its transfer and are linked
/// when it is done, `b/x` reporting its mode (`hf...p`).
///
/// upstream: generator.c:2253-2259 parks only a missing member;
/// hlink.c:336-353 joins a transfer in progress; hlink.c:541-566 links the
/// chain; hlink.c:224-252 itemizes an existing name against its own stat.
#[test]
fn an_existing_member_carries_the_data_like_upstream() {
    assert_replay_onto_matches_upstream(
        build_cross_directory_group_dated,
        Some(existing_members),
        &["-p"],
    );
}

/// The same in one flat list.
#[test]
fn an_existing_member_carries_the_data_in_a_flat_list_like_upstream() {
    assert_replay_onto_matches_upstream(
        build_cross_directory_group_dated,
        Some(existing_members),
        &["-p", "--no-inc-recursive"],
    );
}

/// The cross-directory group followed by `count` files that sort after it,
/// in `m/`.
fn build_group_before(root: &Path, count: usize) {
    build_cross_directory_group(root);
    fs::create_dir_all(root.join("m")).expect("mkdir");
    for i in 0..count {
        fs::write(root.join("m").join(format!("f{i}")), i.to_string()).expect("write");
    }
}

/// 3,000 files after the group's last member: rsync 3.5.2 reads the
/// transfer's completion only at the end of the pass, so the linked members'
/// records come after every other record (generator.c:2932-2937).
#[test]
fn followers_of_a_group_go_out_at_the_end_of_the_pass_like_upstream() {
    assert_replay_matches_upstream(|root| build_group_before(root, 3_000), &[]);
}

/// 20,000 files after the group: rsync 3.5.2's generator reads the
/// completion when its 64 KiB output buffer first fills (io.c:1574), about
/// 10,350 files in, which oc does not model. The linked members' rows and
/// records are the same; only their place in the stream differs (see the
/// deviation in the pull request).
#[test]
fn followers_past_the_first_output_flush_carry_the_same_records_as_upstream() {
    compare_replays(
        |root| build_group_before(root, 20_000),
        None,
        &[],
        RowOrder::AnyOrder,
    );
}
