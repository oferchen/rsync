//! A local `--write-batch` run with `--relative` lists the parent directories
//! its operands imply.
//!
//! A reader refuses a name whose parent the list does not hold, so a batch
//! without them could not be replayed.
//!
//! # Upstream Reference
//!
//! - `flist.c:2455-2513` `send_implied_dirs()` - one entry per parent.
//! - `flist.c:2940-2942` `send_file_list()` - `.` for a leading `./`.
//! - `flist.c:733-743` `send_file_entry()` - the flags of such an entry.
//! - `generator.c:1735-1758` `recv_generator()` - refuses a missing parent.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use batch::{BatchConfig, BatchFlags, BatchMode, BatchReader, BatchWriter};
use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
use protocol::CompatibilityFlags;
use tempfile::tempdir;

fn config(mode: BatchMode, path: &Path, protocol: i32) -> BatchConfig {
    let config = BatchConfig::new(mode, path.to_string_lossy().into_owned(), protocol);
    if protocol < 30 {
        return config;
    }
    let flags = CompatibilityFlags::SAFE_FILE_LIST | CompatibilityFlags::VARINT_FLIST_FLAGS;
    config.with_compat_flags(flags.bits() as i32)
}

/// Copies `src/<operand>` for each operand with `--relative` while recording,
/// and returns `(name, top_dir, content_dir)` for every directory listed.
fn recorded_dirs(
    protocol: i32,
    implied_dirs: bool,
    operands: &[&str],
) -> Vec<(String, bool, bool)> {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("src");
    fs::create_dir_all(source.join("a/b/c")).expect("create source");
    fs::write(source.join("a/b/c/f"), "data").expect("write source");
    fs::write(source.join("a/b/g"), "data").expect("write source");
    let dest = temp.path().join("dst");
    fs::create_dir(&dest).expect("create destination");
    let batch = temp.path().join("batch");

    let mut writer =
        BatchWriter::new(config(BatchMode::Write, &batch, protocol)).expect("create batch writer");
    writer
        .write_header(BatchFlags {
            recurse: true,
            ..Default::default()
        })
        .expect("write batch header");
    let writer = Arc::new(Mutex::new(writer));
    let mut args: Vec<OsString> = operands
        .iter()
        .map(|operand| {
            let mut arg = source.clone().into_os_string();
            arg.push(operand);
            arg
        })
        .collect();
    args.push(dest.into_os_string());
    LocalCopyPlan::from_operands_with_relative(&args, true)
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .relative_paths(true)
                .implied_dirs(implied_dirs)
                .batch_writer(Some(Arc::clone(&writer))),
        )
        .expect("recording copy succeeds");
    Arc::try_unwrap(writer)
        .expect("writer uniquely owned")
        .into_inner()
        .expect("writer mutex not poisoned")
        .finalize()
        .expect("finalize batch writer");

    let mut reader =
        BatchReader::new(config(BatchMode::Read, &batch, protocol)).expect("open batch reader");
    reader.read_header().expect("read batch header");
    let mut dirs: Vec<_> = reader
        .read_protocol_flist()
        .expect("decode file list")
        .iter()
        .filter(|entry| entry.is_dir())
        .map(|entry| {
            (
                entry.name().to_string(),
                entry.top_dir(),
                entry.content_dir(),
            )
        })
        .collect();
    dirs.sort();
    dirs
}

fn dir(name: &str, top_dir: bool, content_dir: bool) -> (String, bool, bool) {
    (name.to_string(), top_dir, content_dir)
}

/// From protocol 30 on an implied parent is a top directory without content,
/// which keeps a replay's `--delete` away from it.
#[test]
fn implied_parents_are_listed_without_content() {
    for implied_dirs in [true, false] {
        assert_eq!(
            recorded_dirs(32, implied_dirs, &["/./a/b/c"]),
            [
                dir("a", true, false),
                dir("a/b", true, false),
                dir("a/b/c", true, true),
            ],
            "implied_dirs={implied_dirs}"
        );
    }
}

/// Below protocol 30 the list has no way to say "without content": an implied
/// parent carries no flag, and only the operand is a top directory.
#[test]
fn implied_parents_carry_no_flag_below_protocol_30() {
    for protocol in [28, 29] {
        let tops: Vec<_> = recorded_dirs(protocol, true, &["/./a/b/c"])
            .into_iter()
            .map(|(name, top_dir, _)| (name, top_dir))
            .collect();
        assert_eq!(
            tops,
            [
                ("a".to_string(), false),
                ("a/b".to_string(), false),
                ("a/b/c".to_string(), true),
            ],
            "protocol {protocol}"
        );
    }
}

/// Two operands below one parent list it once, and a leading `./` adds ".".
#[test]
fn a_shared_parent_and_the_leading_dot_are_listed_once() {
    assert_eq!(
        recorded_dirs(32, true, &["/././a/b/g", "/./a/b/c"]),
        [
            dir(".", true, false),
            dir("a", true, false),
            dir("a/b", true, false),
            dir("a/b/c", true, true),
        ]
    );
}
