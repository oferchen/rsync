//! A `--files-from` list that opens but cannot be read ends every route with an
//! error: exit 12 where the sender reads it, exit 11 on a pull.
//!
//! A directory is such a list: it opens like a file, and the first read fails.
//! So is a descriptor that is open for writing only. The run must not look like
//! one that had nothing to copy, and must not touch either side.
//!
//! Local copy and push also run rsync 3.5.2 against the same expectation where
//! it is installed. The pull is that of rsync 3.5.3.
//!
//! upstream: io.c `safe_read()` exits `RERR_STREAMIO`; `filesfrom_error()`, for
//! a pull, exits `RERR_FILEIO`.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use test_support::{
    UpstreamRsync, UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonPull,
}

/// What the run gets as its list.
#[derive(Clone, Copy, Debug, PartialEq)]
enum List {
    /// The name of a directory.
    Directory,
    /// A directory on standard input.
    DirectoryOnStdin,
    /// A file on standard input that is open for writing only.
    WriteOnly,
}

/// rsync 3.5.2 as a second opinion. Elsewhere `poll()` refuses a directory, and
/// the message differs.
fn upstream() -> Option<UpstreamRsync> {
    if cfg!(target_os = "linux") {
        require_upstream_rsync(UpstreamVersion::V3_5_2)
    } else {
        None
    }
}

/// How a run ended.
struct Outcome {
    code: Option<i32>,
    /// The `rsync: ` lines without the program name and the working directory.
    lines: Vec<String>,
    /// All of standard error, for a failed assertion.
    stderr: String,
}

/// Runs `program` with `list` as the list.
fn copy(program: &Path, route: Route, list: List, option: &str) -> Outcome {
    copy_from("src/", program, route, list, &[option], false)
}

/// [`copy`] from the directory `source`.
///
/// With `extra` the destination exists and holds files that the source does not
/// have; they must all be there afterwards.
fn copy_from(
    source: &str,
    program: &Path,
    route: Route,
    list: List,
    options: &[&str],
    extra: bool,
) -> Outcome {
    let guard = create_tempdir();
    let root = guard.path();
    fs::create_dir(root.join("src")).expect("mkdir src");
    fs::write(root.join("src/a"), "a").expect("write");
    fs::create_dir(root.join("list")).expect("mkdir list");
    let shell = root.join("rsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");

    let mut command = Command::new(program);
    command
        .args(options)
        .arg("--remove-source-files")
        .current_dir(root);
    let (name, stdin) = match list {
        List::Directory => ("list", Stdio::null()),
        List::DirectoryOnStdin => {
            let list = File::open(root.join("list")).expect("open the directory");
            ("-", list.into())
        }
        List::WriteOnly => {
            let list = File::create(root.join("write-only")).expect("create");
            ("-", list.into())
        }
    };
    command.arg(format!("--files-from={name}")).stdin(stdin);
    let (src, dst) = (root.join(source), root.join("dst/"));
    let kept = [dst.join("extra"), dst.join("d/extra")];
    if extra {
        fs::create_dir_all(dst.join("d")).expect("mkdir dst/d");
        for file in &kept {
            fs::write(file, "extra").expect("write");
        }
    }
    let remote = |path: &Path| format!("h:{}", path.display());
    match route {
        Route::Local => command.arg(&src).arg(&dst),
        Route::Push => command.arg(&src).arg(remote(&dst)),
        Route::Pull => command.arg(remote(&src)).arg(&dst),
        Route::DaemonPull => {
            let conf = format!("use chroot = no\n[m]\npath = {}\n", root.display());
            fs::write(root.join("conf"), conf).expect("write conf");
            let daemon = format!(
                "{} --daemon --config={}",
                program.display(),
                root.join("conf").display()
            );
            command.env("RSYNC_CONNECT_PROG", daemon);
            command.arg(format!("rsync://h/m/{source}")).arg(&dst)
        }
    };
    if matches!(route, Route::Push | Route::Pull) {
        command
            .arg("-e")
            .arg(&shell)
            .arg("--rsync-path")
            .arg(program);
    }
    let output = command.output().expect("run");
    if extra {
        for file in &kept {
            assert!(file.exists(), "{route:?} {options:?}: {file:?} is gone");
        }
        assert!(!dst.join("a").exists(), "{route:?} {options:?}: copied");
    } else {
        assert!(!dst.exists(), "{route:?}: the destination was created");
    }
    assert!(root.join("src/a").exists(), "{route:?}: the source is gone");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let lines = stderr
        .lines()
        .filter_map(|line| line.split_once("rsync: "))
        .map(|(_, text)| text.replace(&format!("{}/", root.display()), ""))
        .collect();
    Outcome {
        code: output.status.code(),
        lines,
        stderr,
    }
}

/// WHY: exit 1 told a script that its options were wrong, exit 23 that a part
/// was copied, and a descriptor that cannot be read passed for an empty list.
#[test]
fn a_list_that_cannot_be_read_ends_the_run() {
    let upstream = upstream();
    for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPull] {
        let sends = matches!(route, Route::Local | Route::Push);
        let (code, failure) = if sends {
            (12, "[sender] safe_read failed to read 1 bytes")
        } else {
            (11, "[Receiver] failed to read --files-from input")
        };
        let programs = [
            Some(oc_rsync_bin()),
            upstream
                .as_ref()
                .filter(|_| sends)
                .map(|u| u.binary().to_path_buf()),
        ];
        for program in programs.into_iter().flatten() {
            for (list, errno) in [
                (List::Directory, "Is a directory (21)"),
                (List::DirectoryOnStdin, "Is a directory (21)"),
                (List::WriteOnly, "Bad file descriptor (9)"),
            ] {
                for option in ["-r", "-rvvv"] {
                    let run = copy(&program, route, list, option);
                    let cell = format!(
                        "{} {route:?} {list:?} {option}: {}",
                        program.display(),
                        run.stderr
                    );
                    assert_eq!(run.code, Some(code), "{cell}");
                    let line = format!("{failure}: {errno}");
                    assert_eq!(run.lines.first(), Some(&line), "{cell}");
                }
            }
        }
    }
}

/// WHY: a local sender enters its source before it reads the list, so a source
/// that does not exist is the error to report.
#[test]
fn a_missing_source_is_reported_before_the_list() {
    let failed = "[sender] change_dir \"none/\" failed: No such file or directory (2)";
    let upstream = upstream();
    for route in [Route::Local, Route::Push] {
        for list in [List::Directory, List::DirectoryOnStdin] {
            let cell = format!("{route:?}, {list:?}");
            let programs = [
                Some(oc_rsync_bin()),
                upstream.as_ref().map(|u| u.binary().to_path_buf()),
            ];
            for program in programs.into_iter().flatten() {
                let run = copy_from("none/", &program, route, list, &["-r"], false);
                let cell = format!("{cell}, {}: {}", program.display(), run.stderr);
                assert_eq!(run.code, Some(3), "{cell}");
                assert_eq!(
                    run.lines.first().map(String::as_str),
                    Some(failed),
                    "{cell}"
                );
            }
        }
    }
}

/// WHY: the options that delete, and those that split a local copy into a sender
/// and a server process, must not turn an unreadable list into an empty one.
/// rsync stops before it looks at the destination.
#[test]
fn nothing_is_deleted_when_the_list_cannot_be_read() {
    let list = "[sender] safe_read failed to read 1 bytes: Is a directory (21)";
    let source = "[sender] change_dir \"none/\" failed: No such file or directory (2)";
    let upstream = upstream();
    for options in [
        ["-r", "--delete"],
        ["-r", "--delete-before"],
        ["-r", "--delete-after"],
        ["-rvvv", "--delete"],
        ["--debug=genr", "--delete"],
        ["-M--debug=genr", "--delete"],
        // rsync 3.5.2 has no --nice.
        ["-M--nice=1", "--delete"],
    ] {
        let options = ["-r", options[0], options[1]];
        let upstream = upstream.as_ref().filter(|_| options[1] != "-M--nice=1");
        for (from, code, line) in [("src/", 12, list), ("none/", 3, source)] {
            for route in [Route::Local, Route::Push] {
                let programs = [
                    Some(oc_rsync_bin()),
                    upstream.map(|u| u.binary().to_path_buf()),
                ];
                for program in programs.into_iter().flatten() {
                    let run = copy_from(from, &program, route, List::Directory, &options, true);
                    let cell = format!(
                        "{from} {route:?} {options:?} {}: {}",
                        program.display(),
                        run.stderr
                    );
                    assert_eq!(run.code, Some(code), "{cell}");
                    assert_eq!(run.lines.first().map(String::as_str), Some(line), "{cell}");
                }
            }
        }
    }
}

/// Runs a pull or a push whose list is a directory and whose other end fails,
/// and returns the exit code and standard error.
fn copy_without_a_peer(program: &Path, route: Route) -> (Option<i32>, String) {
    let guard = create_tempdir();
    let root = guard.path();
    for dir in ["src", "dst", "list"] {
        fs::create_dir(root.join(dir)).expect("mkdir");
    }
    let shell = root.join("rsh");
    fs::write(&shell, "#!/bin/sh\nexit 127\n").expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");
    let conf = root.join("conf");
    fs::write(&conf, "use chroot = no\n").expect("write conf");

    let mut command = Command::new(program);
    command
        .current_dir(root)
        .args(["-r", "--files-from=list"]);
    if route != Route::DaemonPull {
        command.arg("-e").arg(&shell);
    }
    let operands = match route {
        Route::Push => ["src/", "h:dst/"],
        Route::DaemonPull => {
            let daemon = format!("{} --daemon --config={}", program.display(), conf.display());
            command.env("RSYNC_CONNECT_PROG", daemon);
            ["rsync://h/none/", "dst/"]
        }
        _ => ["h:src/", "dst/"],
    };
    let output = command.args(operands).output().expect("run");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stderr)
}

/// WHY: the user has to repair the connection first, and its exit code says what
/// is wrong with it. rsync reads the list after the handshake.
#[test]
fn a_failed_connection_is_reported_before_the_list() {
    let programs = [
        Some(oc_rsync_bin()),
        upstream().map(|u| u.binary().to_path_buf()),
    ];
    for program in programs.into_iter().flatten() {
        for (route, code) in [
            (Route::Push, 127),
            (Route::Pull, 127),
            (Route::DaemonPull, 5),
        ] {
            let (exit, stderr) = copy_without_a_peer(&program, route);
            let cell = format!("{} {route:?}: {stderr}", program.display());
            assert_eq!(exit, Some(code), "{cell}");
            assert!(!stderr.contains("Is a directory"), "{cell}");
        }
    }
}

/// Runs `command` with the names `a` and `b` in a pipe on standard input.
fn run_with_pipe(command: &mut Command) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run");
    let mut list = child.stdin.take().expect("piped");
    list.write_all(b"a\nb\n").expect("write the list");
    drop(list);
    child.wait_with_output().expect("wait")
}

/// Runs `command` with the names `a` and `b` in the FIFO `fifo`.
///
/// Whoever opens the FIFO again gets an empty list. Without a writer a second
/// open would wait for ever, and so would the test.
fn run_with_fifo(command: &mut Command, fifo: &Path) -> Output {
    let made = Command::new("mkfifo").arg(fifo).status();
    assert!(made.expect("run mkfifo").success(), "mkfifo");
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut list = "a\nb\n";
            while !finished.load(Ordering::Acquire) {
                let mut fifo = File::options().write(true).open(fifo).expect("open");
                fifo.write_all(list.as_bytes()).expect("write the list");
                list = "";
                drop(fifo);
                thread::yield_now();
            }
        });
        let output = command.stdin(Stdio::null()).output().expect("run");
        finished.store(true, Ordering::Release);
        // The writer can be waiting for a reader.
        let reader = File::options().read(true).write(true).open(fifo);
        writer.join().expect("writer");
        drop(reader);
        output
    })
}

/// WHY: `--files-from=<(...)` names a pipe, which gives its names once. A push
/// and a pull read it once for the options and again for the transfer, so they
/// copied nothing. With a FIFO they never ended.
#[test]
fn a_list_from_a_pipe_reaches_the_transfer() {
    for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPull] {
        for fifo in [false, true] {
            let guard = create_tempdir();
            let root = guard.path();
            fs::create_dir(root.join("src")).expect("mkdir");
            for name in ["a", "b", "c"] {
                fs::write(root.join("src").join(name), name).expect("write");
            }
            let shell = root.join("rsh");
            fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
            fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");
            let conf = root.join("conf");
            let module = format!("use chroot = no\n[m]\npath = {}\n", root.display());
            fs::write(&conf, module).expect("write conf");

            let program = oc_rsync_bin();
            let (src, dst) = (root.join("src/"), root.join("dst/"));
            let remote = |path: &Path| format!("h:{}", path.display());
            let mut command = Command::new(&program);
            command.current_dir(root).arg("-r");
            match route {
                Route::Local => command.arg(&src).arg(&dst),
                Route::Push => command.arg(&src).arg(remote(&dst)),
                Route::Pull => command.arg(remote(&src)).arg(&dst),
                Route::DaemonPull => {
                    let daemon =
                        format!("{} --daemon --config={}", program.display(), conf.display());
                    command.env("RSYNC_CONNECT_PROG", daemon);
                    command.arg("rsync://h/m/src/").arg(&dst)
                }
            };
            if matches!(route, Route::Push | Route::Pull) {
                command
                    .arg("-e")
                    .arg(&shell)
                    .arg("--rsync-path")
                    .arg(&program);
            }
            let output = if fifo {
                command.arg("--files-from=list");
                run_with_fifo(&mut command, &root.join("list"))
            } else {
                command.arg("--files-from=/dev/fd/0");
                run_with_pipe(&mut command)
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            let cell = format!("{route:?}, FIFO {fifo}: {stderr}");
            assert!(output.status.success(), "{cell}");
            for (name, copied) in [("a", true), ("b", true), ("c", false)] {
                assert_eq!(dst.join(name).exists(), copied, "{cell}: {name}");
            }
        }
    }
}
