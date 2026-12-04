//! The binary's allocator runs with the page-return tuning from
//! `platform::memory`.
//!
//! jemalloc carries a weak default `malloc_conf`, so a build that drops the
//! tuning still links and runs; only RSS at scale shows the loss. This cell
//! asks the real binary's jemalloc which decay settings it is using.
#![cfg(unix)]

use std::process::Command;

#[test]
fn jemalloc_runs_with_the_250ms_decay_tuning() {
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .arg("--version")
        .env("_RJEM_MALLOC_CONF", "stats_print:true")
        .output()
        .expect("run oc-rsync");
    assert!(
        output.status.success(),
        "oc-rsync --version failed: {output:?}"
    );

    let stats = String::from_utf8_lossy(&output.stderr);
    for option in ["opt.dirty_decay_ms: 250", "opt.muzzy_decay_ms: 250"] {
        assert!(
            stats.contains(option),
            "jemalloc stats lack `{option}`:\n{stats}"
        );
    }
}
