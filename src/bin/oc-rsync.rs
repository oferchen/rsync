//! The `oc-rsync` binary entry point.
//!
//! Selects the global allocator per platform, then hands off to the `cli`
//! frontend. Every mode - client, `--server`, `--daemon` - enters through the
//! same `main`, matching upstream's single-binary model where the role is
//! decided by argv rather than by which executable was invoked.

#![deny(unsafe_code)]

// High-performance global allocator, selected per platform.
//
// Unix uses jemalloc so the page-return tuning in `platform::memory` can be
// applied at allocator init. Windows keeps mimalloc, which
// has no comparable jemalloc support on that platform.
#[cfg(unix)]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(windows)]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[path = "client.rs"]
mod client;
mod support;

use std::{env, io, process::ExitCode};

fn main() -> ExitCode {
    platform::windows_gnu_eh::force_link();

    // Raised before any thread or child process exists, so the sender,
    // generator, receiver and daemon children all inherit it. The placement
    // is load-bearing rather than stylistic: raising it later would leave
    // already-spawned workers on the old limit.
    //
    // upstream: main.c:1848 - the first statement of main().
    core::fd_limit::raise_fd_limit();

    // Before any thread exists or any allocation-heavy work runs, so no
    // jemalloc extent is promoted to a huge page first. Best-effort: a kernel
    // without the flag just keeps THP. oc-only; see `platform::memory`.
    let _ = platform::memory::disable_transparent_huge_pages();
    // Before any thread exists, so the environment mutation cannot race; every
    // remote shell, connect program and daemon hook then inherits the result.
    platform::env::unset_display_without_askpass();

    // Still before any thread exists: `setlocale` is not thread-safe.
    // upstream: main.c:1911 `setlocale(LC_CTYPE, "")`.
    cli::init_process_locale();

    // Do NOT hold `StdoutLock`/`StderrLock` here. Both are process-wide
    // reentrant locks owned by the acquiring thread. In TCP-daemon mode `main`
    // parks in the accept loop for the process lifetime while each session runs
    // on a spawned worker thread; a worker's first `println!`/`eprintln!` would
    // then block forever on a lock `main` never releases. `Stdout`/`Stderr`
    // themselves implement `Write` and lock per write call, which is what the
    // daemon workers need.
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    // This process owns its stdio, so diagnostics are written as produced.
    cli::enable_live_stdio();
    client::run_with(env::args_os(), &mut stdout, &mut stderr)
}
