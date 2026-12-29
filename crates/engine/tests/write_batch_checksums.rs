//! A local `--write-batch` run with `--checksum` records the whole-file sum of
//! every regular file it lists.
//!
//! The replay compares those sums with its destination. A zero sum matches
//! nothing, so the replay asked for files the batch holds no update for.
//!
//! # Upstream Reference
//!
//! - `flist.c:1884-1885` `make_file()` - hashes each regular file listed.
//! - `flist.c:1003-1011` `send_file_entry()` - writes the sum.
//! - `compat.c:418-420` `getenv_nstr()` - MD5 in a batch, MD4 below protocol 30.
//! - `checksum.c:513-642` `file_checksum()` - takes no seed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use batch::{BatchConfig, BatchFlags, BatchMode, BatchReader, BatchWriter};
use checksums::strong::{Md4, Md5};
use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
use protocol::CompatibilityFlags;
use tempfile::tempdir;

fn config(mode: BatchMode, path: &Path, protocol: i32) -> BatchConfig {
    let config =
        BatchConfig::new(mode, path.to_string_lossy().into_owned(), protocol).with_checksum_seed(7);
    if protocol < 30 {
        return config;
    }
    let flags = CompatibilityFlags::SAFE_FILE_LIST
        | CompatibilityFlags::CHECKSUM_SEED_FIX
        | CompatibilityFlags::VARINT_FLIST_FLAGS;
    config.with_compat_flags(flags.bits() as i32)
}

/// Runs a recording copy of `operands` and returns the sums in the batch's
/// file list by file name.
fn recorded_sums(
    batch: &Path,
    protocol: i32,
    execution: LocalCopyExecution,
    list_only: bool,
    operands: &[OsString],
) -> BTreeMap<String, Vec<u8>> {
    let mut writer =
        BatchWriter::new(config(BatchMode::Write, batch, protocol)).expect("create batch writer");
    writer
        .write_header(BatchFlags {
            recurse: true,
            always_checksum: true,
            ..Default::default()
        })
        .expect("write batch header");
    let writer = Arc::new(Mutex::new(writer));
    let options = LocalCopyOptions::default()
        .recursive(true)
        .checksum(true)
        .list_only(list_only)
        .batch_writer(Some(Arc::clone(&writer)));
    LocalCopyPlan::from_operands(operands)
        .expect("plan")
        .execute_with_options(execution, options)
        .expect("recording copy succeeds");
    Arc::try_unwrap(writer)
        .expect("writer uniquely owned")
        .into_inner()
        .expect("writer mutex not poisoned")
        .finalize()
        .expect("finalize batch writer");

    let mut reader =
        BatchReader::new(config(BatchMode::Read, batch, protocol)).expect("open batch reader");
    reader.read_header().expect("read batch header");
    reader
        .read_protocol_flist()
        .expect("decode file list")
        .iter()
        .filter(|entry| entry.is_file())
        .map(|entry| {
            (
                entry.name().to_string(),
                entry.checksum().expect("a sum per regular file").to_vec(),
            )
        })
        .collect()
}

fn sum(protocol: i32, data: &[u8]) -> Vec<u8> {
    if protocol < 30 {
        Md4::digest(data).as_ref().to_vec()
    } else {
        Md5::digest(data).as_ref().to_vec()
    }
}

/// 0, 64 and 1024 bytes: rsync's MD4 treats exact multiples of its block
/// apart (checksum.c:630).
fn contents() -> [(&'static str, Vec<u8>); 5] {
    [
        ("empty", Vec::new()),
        ("block", vec![b'b'; 64]),
        ("kib", vec![b'k'; 1024]),
        ("new", b"not at the destination".to_vec()),
        ("sub/deep", b"below a directory".to_vec()),
    ]
}

#[test]
fn every_listed_file_carries_its_sum() {
    for protocol in [28, 29, 30, 32] {
        for (execution, list_only) in [
            (LocalCopyExecution::Apply, false),
            (LocalCopyExecution::DryRun, false),
            (LocalCopyExecution::DryRun, true),
        ] {
            let temp = tempdir().expect("tempdir");
            let (source, dest) = (temp.path().join("src"), temp.path().join("dst"));
            fs::create_dir_all(source.join("sub")).expect("create source");
            fs::create_dir_all(dest.join("sub")).expect("create destination");
            for (name, data) in contents() {
                fs::write(source.join(name), &data).expect("write source");
                if name != "new" {
                    fs::write(dest.join(name), &data).expect("write destination");
                }
            }
            let mut operand = source.into_os_string();
            operand.push("/");
            let sums = recorded_sums(
                &temp.path().join("batch"),
                protocol,
                execution,
                list_only,
                &[operand, dest.into_os_string()],
            );
            let expected: BTreeMap<String, Vec<u8>> = contents()
                .into_iter()
                .map(|(name, data)| (name.to_string(), sum(protocol, &data)))
                .collect();
            assert_eq!(
                sums, expected,
                "protocol {protocol}, {execution:?}, list_only={list_only}"
            );
        }
    }
}

/// A file named on the command line is listed outside any directory walk.
#[test]
fn file_operands_carry_their_sums() {
    let temp = tempdir().expect("tempdir");
    let dest = temp.path().join("dst");
    fs::create_dir(&dest).expect("create destination");
    let mut operands = Vec::new();
    for (name, data) in [("one", "up to date"), ("two", "is new")] {
        fs::write(temp.path().join(name), data).expect("write source");
        operands.push(temp.path().join(name).into_os_string());
    }
    fs::write(dest.join("one"), "up to date").expect("write destination");
    operands.push(dest.into_os_string());
    let sums = recorded_sums(
        &temp.path().join("batch"),
        32,
        LocalCopyExecution::Apply,
        false,
        &operands,
    );
    assert_eq!(sums["one"], sum(32, b"up to date"));
    assert_eq!(sums["two"], sum(32, b"is new"));
}
