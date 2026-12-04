//! One stat of the opened source per file on a local copy.
//!
//! upstream: `sender.c:738` - `send_files()` stats each opened source once
//! (`do_fstat`) and sizes the transfer from that. The receiver's own
//! descriptor stats (`receiver.c:232`, `:1162`) need an existing basis, which
//! a fresh destination does not have.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;

use test_support::syscall_trace::FdStatTrace;
use test_support::{locate_command_on_path, oc_rsync_bin, test_name};

/// Copies a fresh tree of `files` small files and returns how many stat calls
/// the run made on an open descriptor.
fn descriptor_stats(strace: &Path, root: &Path, files: usize) -> usize {
    let (src, dst) = (root.join("src"), root.join("dst"));
    fs::create_dir_all(&src).expect("src dir");
    for i in 0..files {
        fs::write(src.join(format!("f{i}")), format!("{i}\n")).expect("source file");
    }
    let (output, trace) = FdStatTrace::record(
        strace,
        &root.join("stats.trace"),
        &oc_rsync_bin(),
        [
            "-a".to_owned(),
            format!("{}/", src.display()),
            format!("{}/", dst.display()),
        ],
    )
    .expect("traced copy");
    assert!(
        output.status.success(),
        "copy failed: {}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_dir(&dst).expect("dst dir").count(),
        files,
        "every file must be copied, or the count says nothing"
    );
    trace.calls()
}

// WHY: a descriptor stat is a syscall per file on the hot path of a
// many-file copy, and upstream makes one per source. The difference between
// two tree sizes is the per-file cost alone, free of the run's fixed setup
// stats, so it fails on any extra per-file stat - such as the size query the
// macOS-only read hint used to make on every platform.
#[test]
fn a_local_copy_stats_each_opened_source_once() {
    let Some(strace) = locate_command_on_path("strace") else {
        eprintln!("SKIP {}: strace not on PATH", test_name!());
        return;
    };
    const SMALL: usize = 8;
    const LARGE: usize = 16;
    let (small_dir, large_dir) = (
        tempfile::tempdir().expect("tempdir"),
        tempfile::tempdir().expect("tempdir"),
    );
    let small = descriptor_stats(&strace, small_dir.path(), SMALL);
    let large = descriptor_stats(&strace, large_dir.path(), LARGE);
    assert_eq!(
        large.checked_sub(small),
        Some(LARGE - SMALL),
        "each extra source file must add exactly one descriptor stat \
         ({small} for {SMALL} files, {large} for {LARGE})"
    );
}
