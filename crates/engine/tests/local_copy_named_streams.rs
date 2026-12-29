//! `-X` in a local copy on Windows, where an extended attribute is a named
//! stream of the file (`file:name:$DATA`).
//!
//! upstream: `xattrs.c:rsync_xal_set()` - attributes are carried only with
//! `--xattrs`, as the filter rules allow, and those the source does not have
//! are removed.

#![cfg(all(windows, feature = "xattr"))]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use engine::local_copy::{
    FilterProgram, FilterProgramEntry, LocalCopyExecution, LocalCopyOptions, LocalCopyPlan,
};
use filetime::FileTime;
use filters::FilterRule;
use tempfile::{TempDir, tempdir};
use test_support::file_times::{mtime_of, set_file_mtime};

const PAST: i64 = 1_500_000_000;

/// The value of the stream `two`, larger than any copy buffer.
fn large() -> Vec<u8> {
    (0..3_000_001u32).map(|at| (at % 251) as u8).collect()
}

fn stream(file: &Path, name: &str) -> PathBuf {
    PathBuf::from(format!("{}:{name}", file.display()))
}

/// The stream `name` of `file`, or `None` when there is none.
fn read_stream(file: &Path, name: &str) -> Option<Vec<u8>> {
    match fs::read(stream(file, name)) {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("read the stream {name}: {error}"),
    }
}

/// `src/f` with the streams `one` and `two` and an old time.
fn source() -> (TempDir, PathBuf, PathBuf) {
    let temp = tempdir().expect("tempdir");
    let file = temp.path().join("src/f");
    fs::create_dir(temp.path().join("src")).expect("create source");
    fs::create_dir(temp.path().join("dst")).expect("create destination");
    fs::write(&file, b"new data").expect("write source");
    fs::write(stream(&file, "one"), b"1").expect("write stream");
    fs::write(stream(&file, "two"), large()).expect("write stream");
    set_file_mtime(&file, FileTime::from_unix_time(PAST, 0)).expect("set time");
    let copied = temp.path().join("dst/src/f");
    (temp, file, copied)
}

fn copy(temp: &TempDir, options: LocalCopyOptions) {
    let operands = ["src", "dst"].map(|name| temp.path().join(name).into_os_string());
    LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(LocalCopyExecution::Apply, options.recursive(true))
        .expect("local copy succeeds");
}

fn time(file: &Path) -> i64 {
    mtime_of(&fs::metadata(file).expect("metadata")).unix_seconds()
}

#[test]
fn without_xattrs_no_stream_is_copied() {
    let (temp, _, copied) = source();
    copy(&temp, LocalCopyOptions::default().whole_file(true));
    assert_eq!(fs::read(&copied).expect("read copy"), b"new data");
    assert_eq!(read_stream(&copied, "one"), None);
    assert_eq!(read_stream(&copied, "two"), None);
}

/// Writing a stream sets the time of the file and needs a file that is not
/// read-only, so the order of the steps shows in the time and in the exit.
#[test]
fn xattrs_copies_streams_and_keeps_time_and_attributes() {
    for (shape, options) in [
        ("whole", LocalCopyOptions::default().whole_file(true)),
        ("delta", LocalCopyOptions::default().whole_file(false)),
        ("inplace", LocalCopyOptions::default().inplace(true)),
        ("delayed", LocalCopyOptions::default().delay_updates(true)),
    ] {
        for existing in [false, true] {
            let (temp, file, copied) = source();
            let mut permissions = fs::metadata(&file).expect("metadata").permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&file, permissions).expect("make read-only");
            if existing {
                fs::create_dir_all(copied.parent().expect("parent")).expect("create dest");
                fs::write(&copied, b"old").expect("write old file");
                fs::write(stream(&copied, "extra"), b"x").expect("write old stream");
                fs::write(stream(&copied, "one"), b"old value").expect("write old stream");
            }

            let options = options.clone().xattrs(true).times(true).permissions(true);
            copy(&temp, options);

            let row = format!("{shape}, existing {existing}");
            assert_eq!(fs::read(&copied).expect("read copy"), b"new data", "{row}");
            assert_eq!(
                read_stream(&copied, "one").as_deref(),
                Some(&b"1"[..]),
                "{row}"
            );
            // No assert_eq: a failure would print the whole value.
            assert!(read_stream(&copied, "two") == Some(large()), "{row}");
            assert_eq!(read_stream(&copied, "extra"), None, "{row}");
            assert_eq!(time(&copied), PAST, "{row}");
            assert!(
                fs::metadata(&copied)
                    .expect("metadata")
                    .permissions()
                    .readonly(),
                "{row}"
            );
        }
    }
}

#[test]
fn a_filter_rule_leaves_a_stream_out() {
    let (temp, _, copied) = source();
    let program = FilterProgram::new([FilterProgramEntry::Rule(
        FilterRule::exclude("two").with_xattr_only(true),
    )])
    .expect("filter program");
    let options = LocalCopyOptions::default()
        .whole_file(true)
        .xattrs(true)
        .with_filter_program(Some(program));
    copy(&temp, options);
    assert_eq!(read_stream(&copied, "one").as_deref(), Some(&b"1"[..]));
    assert_eq!(read_stream(&copied, "two"), None);
}
