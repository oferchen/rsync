//! A local copy reports its source operands the way upstream's sender does:
//! one notice per operand occurrence, in command-line order, before anything
//! is transferred.
//!
//! upstream: flist.c:2816-2977 - `send_file_list()` walks the operands in the
//! order given. A directory that is not sent without `-r` or `-d` is reported
//! right there (flist.c:2975 `rprintf(FINFO, "skipping directory %s\n", fbuf)`),
//! as is an operand `link_stat()` cannot read (flist.c:2956). Both sit in the
//! same loop, ahead of the sort (flist.c:3070) and of the duplicate removal it
//! performs, so a repeated operand is reported each time and the notices keep
//! operand order whatever the names sort to. Measured with rsync 3.5.2:
//!
//! ```text
//! $ rsync e missing d a dst/        $ rsync d d a dst/
//! skipping directory e              skipping directory d
//! rsync: [sender] link_stat ...     skipping directory d
//! skipping directory d
//! ```
//!
//! oc dropped a repeated operand when it planned the copy and visited the rest
//! in sorted order, so `d d` printed one notice, `e d` reported `d` first, and
//! with `-v` a file that sorts ahead of a skipped directory was named before
//! the notice. The `link_stat` half of the same loop is written straight to
//! stderr, so it is pinned by the binary-level `local_operand_notice_order`
//! tests; the `skipping directory` half is observable here.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use engine::local_copy::{
    LocalCopyAction, LocalCopyExecution, LocalCopyOptions, LocalCopyPlan, LocalCopyReport,
};
use logging::{DiagnosticEvent, LogCode};
use tempfile::tempdir;

/// Runs a copy of `sources` into `dst` without `-r`, collecting records.
fn copy_without_recursion(sources: &[&Path], dst: &Path) -> LocalCopyReport {
    let operands: Vec<OsString> = sources
        .iter()
        .chain([&dst])
        .map(|path| path.as_os_str().to_owned())
        .collect();
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan builds");
    plan.execute_with_report(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .recursive(false)
            .collect_events(true),
    )
    .expect("a skipped directory is not an error")
}

/// The directories the buffered `skipping directory` notices name, in the
/// order they were produced. Each must carry `FINFO`, upstream's code for it.
fn skipped_directory_notices() -> Vec<String> {
    logging::drain_events()
        .into_iter()
        .filter_map(|event| {
            let DiagnosticEvent::Info { code, message, .. } = event else {
                return None;
            };
            let name = message.strip_prefix("skipping directory ")?;
            assert_eq!(code, LogCode::Info, "{message}");
            Some(name.to_owned())
        })
        .collect()
}

/// The run's records as `(action, name)` for the two actions under test.
fn skips_and_copies(report: &LocalCopyReport) -> Vec<(&'static str, String)> {
    report
        .records()
        .iter()
        .filter_map(|record| {
            let action = match record.action() {
                LocalCopyAction::SkippedDirectory => "skipped",
                LocalCopyAction::DataCopied => "copied",
                _ => return None,
            };
            Some((
                action,
                record.relative_path().to_string_lossy().into_owned(),
            ))
        })
        .collect()
}

#[test]
fn skipped_directories_are_noticed_in_command_line_order_not_sorted() {
    let temp = tempdir().expect("tempdir");
    let dst = temp.path().join("dst");
    fs::create_dir(&dst).expect("create dst");
    let zdir = temp.path().join("zdir");
    let adir = temp.path().join("adir");
    fs::create_dir(&zdir).expect("create zdir");
    fs::create_dir(&adir).expect("create adir");
    drop(logging::drain_events());

    copy_without_recursion(&[&zdir, &adir], &dst);

    assert_eq!(
        skipped_directory_notices(),
        ["zdir", "adir"],
        "the notice is printed while the operands are walked, before the sort (flist.c:3070)"
    );
}

#[test]
fn a_skipped_directory_given_twice_is_noticed_twice_as_upstream_checks_each_operand() {
    let temp = tempdir().expect("tempdir");
    let dst = temp.path().join("dst");
    fs::create_dir(&dst).expect("create dst");
    let dir = temp.path().join("dir");
    fs::create_dir(&dir).expect("create dir");
    drop(logging::drain_events());

    copy_without_recursion(&[&dir, &dir], &dst);

    assert_eq!(
        skipped_directory_notices(),
        ["dir", "dir"],
        "the skip is decided per operand, before duplicates are removed (flist.c:2975)"
    );
}

#[test]
fn a_skipped_directory_is_noticed_before_a_file_that_sorts_ahead_of_it_is_copied() {
    let temp = tempdir().expect("tempdir");
    let dst = temp.path().join("dst");
    fs::create_dir(&dst).expect("create dst");
    let dir = temp.path().join("dir");
    fs::create_dir(&dir).expect("create dir");
    // A file sorts before a directory in the file list, and `apple` before
    // `dir` by name, so the sorted walk reached the file first.
    let apple = temp.path().join("apple");
    fs::write(&apple, b"apple").expect("write apple");

    let report = copy_without_recursion(&[&dir, &apple], &dst);

    assert_eq!(
        skips_and_copies(&report),
        [
            ("skipped", "dir".to_owned()),
            ("copied", "apple".to_owned())
        ],
        "every operand notice precedes the transfer (rsync 3.5.2 `-v d a dst/`: \
         `skipping directory d`, then `a`)"
    );
    assert_eq!(
        fs::read(dst.join("apple")).expect("apple is copied"),
        b"apple"
    );
}

#[test]
fn a_readable_operand_given_twice_is_still_copied_once_in_sorted_order() {
    // The control for the tests above: only an operand that reaches no file
    // list is replayed per occurrence. A listed one keeps upstream's duplicate
    // removal (flist.c:3070 flist_sort_and_clean) and its sorted position.
    let temp = tempdir().expect("tempdir");
    let dst = temp.path().join("dst");
    fs::create_dir(&dst).expect("create dst");
    let banana = temp.path().join("banana");
    let apple = temp.path().join("apple");
    fs::write(&banana, b"banana").expect("write banana");
    fs::write(&apple, b"apple").expect("write apple");

    let report = copy_without_recursion(&[&banana, &apple, &banana], &dst);

    assert_eq!(
        skips_and_copies(&report),
        [
            ("copied", "apple".to_owned()),
            ("copied", "banana".to_owned())
        ]
    );
}
