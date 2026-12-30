//! A transfer of one source entry into a destination that does not exist yet.
//!
//! rsync cannot tell from the first file list alone whether a lone
//! directory is copied INTO the destination (it has contents) or written AS
//! it (it is empty), so the receiver reads the next sub-list before it looks
//! at the destination (main.c:1558-1559, flist.c:3445-3471). A lone empty
//! directory, like a lone file, is then written under the destination's last
//! component (main.c:899-927).
//!
//! Every cell runs the real client against a real `--server` peer through a
//! remote-shell shim, both directions, with the child's cwd in a tempdir.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use test_support::{CliOutput, OcRsyncCliRunner};

/// `rsync` runs `$RSYNC_RSH <host> <command...>`: drop the host, run locally.
fn write_rsh(dir: &Path) -> PathBuf {
    let script = dir.join("rsh.sh");
    fs::write(&script, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    script
}

#[derive(Clone, Copy, Debug)]
enum Side {
    Pull,
    Push,
}

/// A fixture root holding `src/` and an existing `out/` with a sibling the
/// transfer must never touch.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::create_dir_all(root.join("out/sib")).expect("mkdir out/sib");
        fs::write(root.join("out/sib/keep"), b"keep").expect("write keep");
        Self { _temp: temp, root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn dir(&self, rel: &str, mode: u32) {
        let p = self.path(rel);
        fs::create_dir_all(&p).expect("mkdir");
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn file(&self, rel: &str, body: &[u8]) {
        fs::write(self.path(rel), body).expect("write");
    }

    /// The new destination spelled relative to the cwd and as an absolute
    /// path, each with the fixture-relative path it lands at.
    fn new_dests(&self) -> [(String, &'static str); 2] {
        [
            ("out/new".to_string(), "out/new"),
            (self.path("out/abs").display().to_string(), "out/abs"),
        ]
    }

    /// Runs `oc-rsync <args> <src> <dest>` with the remote side named per `side`.
    fn run(&self, side: Side, args: &[&str], src: &str, dest: &str) -> CliOutput {
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
        let (src, dest) = match side {
            Side::Pull => (format!("h:{src}"), dest.to_string()),
            Side::Push => (src.to_string(), format!("h:{dest}")),
        };
        OcRsyncCliRunner::new()
            .binary(&binary)
            .cwd(&self.root)
            .args(args)
            .arg("-e")
            .arg(write_rsh(&self.root))
            .arg(format!("--rsync-path={}", binary.display()))
            .arg(src)
            .arg(dest)
            .run()
            .expect("transfer did not finish")
    }
}

const SIDES: [Side; 2] = [Side::Pull, Side::Push];

#[test]
fn a_lone_empty_directory_becomes_the_new_destination() {
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o750);
        fs::File::open(fx.path("src/empty"))
            .and_then(|d| {
                d.set_times(
                    fs::FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(981_169_506)),
                )
            })
            .expect("mtime");
        for (dest, landed) in fx.new_dests() {
            fx.run(side, &["-a"], "src/empty", &dest).assert_success();

            let new = fs::metadata(fx.path(landed)).expect("the destination must exist");
            assert!(
                new.is_dir(),
                "{side:?} {dest}: must be the copied directory"
            );
            assert_eq!(
                new.mode() & 0o7777,
                0o750,
                "{side:?} {dest}: -a keeps the source mode"
            );
            assert_eq!(
                new.mtime(),
                981_169_506,
                "{side:?} {dest}: -a keeps the source mtime"
            );
            assert!(
                !fx.path(landed).join("empty").exists(),
                "{side:?} {dest}: an empty lone directory is written AS the destination, not into it"
            );
        }
    }
}

#[test]
fn a_lone_directory_with_contents_is_copied_into_the_new_destination() {
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/one", 0o755);
        fx.file("src/one/only", b"only");
        for (dest, landed) in fx.new_dests() {
            fx.run(side, &["-r"], "src/one", &dest).assert_success();

            assert_eq!(
                fs::read(fx.path(landed).join("one/only")).ok(),
                Some(b"only".to_vec()),
                "{side:?} {dest}: the read-ahead sub-list makes two entries, so the \
                 destination is created and the directory copied into it"
            );
        }
    }
}

#[test]
fn every_sub_list_after_the_read_ahead_still_arrives() {
    // The read-ahead consumes the first sub-list header. Later headers are
    // encoded as differences from it, so a driver that restarted the read
    // state would misread the next one and lose its files.
    for side in SIDES {
        let fx = Fixture::new();
        for d in ["src/tree", "src/tree/a", "src/tree/b", "src/tree/a/c"] {
            fx.dir(d, 0o755);
        }
        for f in ["src/tree/a/fa", "src/tree/b/fb", "src/tree/a/c/fc"] {
            fx.file(f, f.as_bytes());
        }

        fx.run(side, &["-r"], "src/tree", "out/new")
            .assert_success();

        for f in ["a/fa", "b/fb", "a/c/fc"] {
            assert_eq!(
                fs::read(fx.path(&format!("out/new/tree/{f}"))).ok(),
                Some(format!("src/tree/{f}").into_bytes()),
                "{side:?}: tree/{f} must arrive"
            );
        }
    }
}

#[test]
fn a_lone_directory_with_one_subdirectory_arrives_whole() {
    // The read-ahead sub-list holds only a directory, so the next header
    // follows the one already consumed.
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/solo", 0o755);
        fx.dir("src/solo/sub", 0o755);
        fx.file("src/solo/sub/f", b"f");

        fx.run(side, &["-r"], "src/solo", "out/new")
            .assert_success();

        assert_eq!(
            fs::read(fx.path("out/new/solo/sub/f")).ok(),
            Some(b"f".to_vec()),
            "{side:?}: solo/sub/f must arrive"
        );
    }
}

/// Each way to name the entries gives another first list. What arrives must not
/// depend on how many lists the receiver has read when it makes the destination.
#[test]
fn every_way_to_name_a_directory_fills_a_new_destination() {
    /// Options, sources, destination and the files that must arrive in `out/`.
    type Cell<'a> = (&'a [&'a str], &'a [&'a str], &'a str, &'a [&'a str]);
    let one = "new/one/only";
    let cells: &[Cell<'_>] = &[
        (&["-r"], &["src/one"], "out/new", &[one]),
        (
            &["-r", "--no-inc-recursive"],
            &["src/one"],
            "out/new",
            &[one],
        ),
        (&["-r", "--protocol=29"], &["src/one"], "out/new", &[one]),
        (
            &["-r", "--mkpath"],
            &["src/one"],
            "out/p/new",
            &["p/new/one/only"],
        ),
        (
            &["-r"],
            &["src/one", "src/two"],
            "out/new",
            &[one, "new/two/a", "new/two/b"],
        ),
        (&["-rR"], &["src/one"], "out/new", &["new/src/one/only"]),
        (&["-r", "--files-from=list"], &["src/"], "out/new", &[one]),
        (
            &["-r", "--files-from=list", "--protocol=29"],
            &["src/"],
            "out/new",
            &[one],
        ),
    ];
    for side in SIDES {
        for (args, sources, dest, files) in cells {
            let fx = Fixture::new();
            fx.dir("src/one", 0o755);
            fx.file("src/one/only", b"only");
            fx.dir("src/two", 0o755);
            fx.file("src/two/a", b"a");
            fx.file("src/two/b", b"b");
            fx.file("list", b"one\n");
            let (last, before) = sources.split_last().expect("a source");
            let before = before.iter().map(|source| match side {
                Side::Pull => format!("h:{source}"),
                Side::Push => (*source).to_owned(),
            });
            let args: Vec<String> = args
                .iter()
                .map(|arg| (*arg).to_owned())
                .chain(before)
                .collect();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();

            fx.run(side, &args, last, dest).assert_success();

            for file in *files {
                let landed = fx.path("out").join(file);
                assert!(landed.is_file(), "{side:?} {args:?}: {file} is missing");
            }
        }
    }
}

#[test]
fn delete_into_a_renamed_lone_directory_spares_the_same_named_sibling() {
    // A sibling named like the source directory is not the destination. With
    // the rename applied to the entry but not to the directory list, the
    // delete scan would sweep out/empty instead of out/new.
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o755);
        fx.dir("out/empty", 0o755);
        fx.file("out/empty/keep", b"keep");

        fx.run(side, &["-r", "--delete"], "src/empty", "out/new")
            .assert_success();

        assert!(
            fx.path("out/new").is_dir(),
            "{side:?}: out/new must be created"
        );
        assert_eq!(
            fs::read(fx.path("out/empty/keep")).ok(),
            Some(b"keep".to_vec()),
            "{side:?}: --delete must not reach a sibling of the destination"
        );
        assert!(
            fx.path("out/sib/keep").exists(),
            "{side:?}: out/sib/keep must survive"
        );
    }
}

/// With a slash the lone entry is `.`, and it is that one that gets the name of the
/// destination. The directory is not there yet when its extraneous files are looked
/// for, and that must neither fail the run nor reach what lies beside it.
#[test]
fn delete_into_a_new_destination_from_an_empty_root_spares_its_siblings() {
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o755);

        let out = fx.run(side, &["-r", "--delete"], "src/empty/", "out/new");

        out.assert_success();
        assert_eq!(out.stderr_str(), "", "{side:?}");
        let mut entries = fs::read_dir(fx.path("out/new")).expect("out/new must exist");
        assert!(entries.next().is_none(), "{side:?}: out/new is empty");
        assert!(fx.path("out/sib/keep").exists(), "{side:?}: sibling gone");
    }
}

#[test]
fn a_dry_run_into_a_new_destination_succeeds_and_writes_nothing() {
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o755);
        fx.dir("src/one", 0o755);
        fx.file("src/one/only", b"only");
        fx.file("src/file", b"f");
        for src in ["src/empty", "src/one", "src/file"] {
            for (dest, landed) in fx.new_dests() {
                fx.run(side, &["-rn"], src, &dest).assert_success();

                assert!(
                    !fx.path(landed).exists(),
                    "{side:?} {src} {dest}: a dry run must not create the destination"
                );
            }
        }
    }
}

#[test]
fn a_renamed_lone_entry_is_reported_under_its_file_list_name() {
    // upstream: log_item() and the -v name line print f_name(file), the name
    // the entry was sent under; local_name only picks where it is written.
    let fx = Fixture::new();
    fx.dir("src/empty", 0o755);
    fx.file("src/file", b"f");

    let dir = fx.run(Side::Pull, &["-ri"], "src/empty", "out/new");
    dir.assert_success();
    assert!(
        dir.stdout_contains("cd+++++++++ empty/"),
        "itemize names the directory as sent:\n{}",
        dir.stdout_str()
    );

    let verbose = fx.run(Side::Pull, &["-v"], "src/file", "out/nf");
    verbose.assert_success();
    assert!(
        verbose.stdout_str().lines().any(|l| l == "file"),
        "-v names the file as sent:\n{}",
        verbose.stdout_str()
    );
}

#[test]
fn listing_mode_ignores_a_missing_destination() {
    // upstream: main.c:754-755 - get_local_name() returns before it looks at
    // the destination in listing mode.
    let fx = Fixture::new();
    fx.dir("src/empty", 0o755);

    let out = fx.run(Side::Pull, &["-r", "--list-only"], "src/empty", "out/new");
    out.assert_success();
    assert!(
        out.stdout_contains(" empty"),
        "the entry is listed:\n{}",
        out.stdout_str()
    );
    assert!(!fx.path("out/new").exists(), "listing mode writes nothing");
}

#[test]
fn a_trailing_slash_source_names_the_new_destination_itself() {
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o750);

        fx.run(side, &["-a"], "src/empty/", "out/new")
            .assert_success();

        let new = fs::metadata(fx.path("out/new")).expect("out/new must exist");
        assert_eq!(
            new.mode() & 0o7777,
            0o750,
            "{side:?}: out/new is the source directory"
        );
    }
}

/// Serves `module` read-write as `m` in inetd mode on the listener reserved
/// for `port`.
fn spawn_daemon(root: &Path, port: u16, module: &Path) -> test_support::inetd_server::InetdServer {
    // A root daemon would drop to nobody, who cannot write the fixture.
    let ids = if platform::privilege::effective_uid() == 0 {
        "uid = 0\ngid = 0\n"
    } else {
        ""
    };
    let conf = root.join("rsyncd.conf");
    fs::write(
        &conf,
        format!(
            "port = {port}\nuse chroot = no\nreverse lookup = no\n{ids}\n[m]\n\tpath = {}\n\tread only = no\n",
            module.display()
        ),
    )
    .expect("write config");
    let command = test_support::inetd_server::InetdCommand::discarding_stderr(PathBuf::from(env!(
        "CARGO_BIN_EXE_oc-rsync"
    )))
    .expect("open /dev/null")
    .arg(format!("--config={}", conf.display()));
    test_support::inetd_server::InetdServer::start_reserved(port, command).expect("start daemon")
}

#[test]
fn a_daemon_module_receives_a_lone_directory_under_the_destination_name() {
    let port = test_support::inetd_server::reserve_port().expect("reserve a loopback port");
    let fx = Fixture::new();
    fx.dir("src/empty", 0o750);
    fx.dir("src/one", 0o755);
    fx.file("src/one/only", b"only");
    fx.dir("mod/sub", 0o755);
    let _daemon = spawn_daemon(&fx.root, port, &fx.path("mod"));

    for (src, dest) in [("src/empty", "sub/new"), ("src/one", "sub/new2")] {
        OcRsyncCliRunner::new()
            .binary(PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync")))
            .cwd(&fx.root)
            .arg("-rp")
            .arg(src)
            .arg(format!("rsync://127.0.0.1:{port}/m/{dest}"))
            .run()
            .expect("push did not finish")
            .assert_success();
    }

    assert!(
        fx.path("mod/sub/new").is_dir(),
        "the empty directory becomes sub/new"
    );
    assert_eq!(
        fs::metadata(fx.path("mod/sub/new"))
            .expect("stat sub/new")
            .mode()
            & 0o7777,
        0o750,
        "-p gives sub/new the source mode, not the mkdir default"
    );
    assert!(
        !fx.path("mod/sub/new/empty").exists(),
        "an empty lone directory is not nested inside the destination"
    );
    assert_eq!(
        fs::read(fx.path("mod/sub/new2/one/only")).ok(),
        Some(b"only".to_vec()),
        "a lone directory with contents is copied into the created destination"
    );
}

/// A way to bring `src/<operand>` to a destination on the receiving side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Pull,
    Push,
    DaemonPull,
    DaemonPush,
    ReadBatch,
    Local,
}

/// A [`Fixture`] with something already at the destination, served as module
/// `m` for the daemon legs.
struct Occupied {
    fx: Fixture,
    port: u16,
    _daemon: Option<test_support::inetd_server::InetdServer>,
}

const KEPT: &[u8] = b"kept\n";

impl Occupied {
    fn new(leg: Leg) -> Self {
        let fx = Fixture::new();
        fx.dir("src/empty", 0o755);
        fx.dir("src/one", 0o755);
        fx.file("src/one/only", b"only");
        fx.file("src/file", b"f");
        fx.file("out/exfile", KEPT);
        std::os::unix::fs::symlink("exfile", fx.path("out/lfile")).expect("symlink");
        std::os::unix::fs::symlink("nowhere", fx.path("out/dangle")).expect("symlink");
        let (port, daemon) = if matches!(leg, Leg::DaemonPull | Leg::DaemonPush) {
            let port = test_support::inetd_server::reserve_port().expect("reserve a loopback port");
            (port, Some(spawn_daemon(&fx.root, port, &fx.root)))
        } else {
            (0, None)
        };
        Self {
            fx,
            port,
            _daemon: daemon,
        }
    }

    /// Copies `src` to `dest`, both relative to the fixture root, over `leg`.
    fn run(&self, leg: Leg, args: &[&str], src: &str, dest: &str) -> CliOutput {
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
        let client = || {
            OcRsyncCliRunner::new()
                .binary(&binary)
                .cwd(&self.fx.root)
                .args(args)
        };
        let module = |path: &str| format!("rsync://127.0.0.1:{}/m/{path}", self.port);
        match leg {
            Leg::Pull => return self.fx.run(Side::Pull, args, src, dest),
            Leg::Push => return self.fx.run(Side::Push, args, src, dest),
            Leg::DaemonPull => client().arg(module(src)).arg(dest),
            Leg::DaemonPush => client().arg(src).arg(module(dest)),
            Leg::Local => client().arg(src).arg(dest),
            Leg::ReadBatch => {
                OcRsyncCliRunner::new()
                    .binary(&binary)
                    .cwd(&self.fx.root)
                    .args(["-r", "--write-batch=batch", src, "recorded/"])
                    .run()
                    .expect("recording did not finish")
                    .assert_success();
                client().arg("--read-batch=batch").arg(dest)
            }
        }
        .run()
        .expect("transfer did not finish")
    }

    /// Nothing at the destination was replaced, moved aside or written through.
    fn assert_untouched(&self, cell: &str) {
        let exfile = self.fx.path("out/exfile");
        assert!(
            fs::symlink_metadata(&exfile).is_ok_and(|m| m.is_file()),
            "{cell}: out/exfile must still be a regular file"
        );
        assert_eq!(fs::read(&exfile).expect("read exfile"), KEPT, "{cell}");
        for (link, target) in [("out/lfile", "exfile"), ("out/dangle", "nowhere")] {
            assert_eq!(
                fs::read_link(self.fx.path(link)).ok().as_deref(),
                Some(Path::new(target)),
                "{cell}: {link} must still be the same symlink"
            );
        }
        assert!(
            !self.fx.path("out/nowhere").exists(),
            "{cell}: nothing may be made through the dangling symlink"
        );
        assert!(
            !self.fx.path("out/exfile~").exists(),
            "{cell}: -b must not move the file aside"
        );
    }
}

fn assert_refused(out: &CliOutput, cell: &str, code: i32, line: &str) {
    let stderr = out.stderr_str();
    out.assert_exit(code);
    assert!(
        stderr.lines().any(|l| l == line),
        "{cell}: expected the line {line:?} in:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("(code {code})")) && stderr.contains("[Receiver="),
        "{cell}: the unforked receiver ends the run:\n{stderr}"
    );
}

/// upstream: main.c:835-846 - get_local_name() refuses an existing
/// non-directory, reached directly or through a symlink, for a list of more
/// than one entry or a lone directory. It runs before anything else looks at
/// the destination, so no option that skips or forces updates changes it.
/// Without the refusal the file is replaced by a directory and the run exits 0.
fn an_existing_file_is_never_replaced_by_a_directory(leg: Leg) {
    const LONE: &str = "ERROR: cannot overwrite non-directory with a directory";
    const MANY: &str = "ERROR: destination must be a directory when copying more than 1 file";
    let at = Occupied::new(leg);
    let options: &[&[&str]] = &[
        &["-r"],
        &["-a"],
        &["-rn"],
        &["-r", "--ignore-existing"],
        &["-r", "--force"],
        &["-rb"],
        &["-r", "--mkpath"],
    ];
    for dest in ["out/exfile", "out/lfile"] {
        for (src, line) in [("src/empty", LONE), ("src/empty/", LONE), ("src/one", MANY)] {
            for args in options {
                let cell = format!("{leg:?} {args:?} {src} -> {dest}");
                let out = at.run(leg, args, src, dest);
                assert_refused(&out, &cell, 3, line);
                at.assert_untouched(&cell);
            }
        }
    }
}

#[test]
fn a_pull_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::Pull);
}

#[test]
fn a_push_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::Push);
}

#[test]
fn a_daemon_pull_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::DaemonPull);
}

#[test]
fn a_daemon_push_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::DaemonPush);
}

#[test]
fn a_batch_replay_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::ReadBatch);
}

#[test]
fn a_local_copy_keeps_an_existing_file_at_the_destination() {
    an_existing_file_is_never_replaced_by_a_directory(Leg::Local);
}

#[test]
fn a_dangling_symlink_destination_fails_the_mkdir() {
    // upstream: main.c:871-875 - stat() says ENOENT, so do_mkdir() runs and
    // fails with EEXIST on the symlink: RERR_FILEIO, and nothing is made
    // through it. The slash is lopped before the message (main.c:863-864).
    for leg in [Leg::Pull, Leg::Push, Leg::ReadBatch] {
        let at = Occupied::new(leg);
        let line = format!(
            "rsync: [Receiver] mkdir \"{}\" failed: File exists (17)",
            at.fx.path("out/dangle").display()
        );
        for (args, src, dest) in [
            (&["-r"][..], "src/one", "out/dangle"),
            (&["-r"], "src/file", "out/dangle/"),
            (&["-r", "--mkpath"], "src/one", "out/dangle"),
            (&["-r", "--mkpath"], "src/empty", "out/dangle/"),
        ] {
            let cell = format!("{leg:?} {args:?} {src} -> {dest}");
            let out = at.run(leg, args, src, dest);
            out.assert_exit(11);
            assert!(
                out.stderr_str()
                    .lines()
                    .any(|l| l.trim_start_matches("oc-") == line),
                "{cell}: expected {line:?} in:\n{}",
                out.stderr_str()
            );
            at.assert_untouched(&cell);
        }
    }
}

/// One empty directory takes the place of a symlink that points nowhere, as a file
/// does: the symlink is no directory to enter, and refusing it leaves the source
/// uncopied. Nothing is made where the symlink points, and `-b` keeps the symlink.
///
/// upstream: main.c get_local_name() returns the last component of the
/// destination, and generator.c recv_generator() replaces what has that name
#[test]
fn a_lone_directory_takes_the_place_of_a_dangling_symlink() {
    for leg in [
        Leg::Pull,
        Leg::Push,
        Leg::DaemonPull,
        Leg::DaemonPush,
        Leg::ReadBatch,
    ] {
        let at = Occupied::new(leg);
        for args in [&["-rn"][..], &["-r", "--ignore-existing"]] {
            at.run(leg, args, "src/empty", "out/dangle")
                .assert_success();
            at.assert_untouched(&format!("{leg:?} {args:?}"));
        }

        at.run(leg, &["-r", "-b"], "src/empty", "out/dangle")
            .assert_success();

        let made = fs::symlink_metadata(at.fx.path("out/dangle")).expect("stat");
        assert!(made.is_dir(), "{leg:?}: {made:?}");
        let mut entries = fs::read_dir(at.fx.path("out/dangle")).expect("list");
        assert!(entries.next().is_none(), "{leg:?}: the directory is empty");
        let backup = fs::read_link(at.fx.path("out/dangle~")).ok();
        assert_eq!(backup.as_deref(), Some(Path::new("nowhere")), "{leg:?}");
        assert!(!at.fx.path("out/nowhere").exists(), "{leg:?}");
    }
}

/// upstream: main.c:899-927 writes a lone file under the destination's last
/// component, so a symlink with that name is an entry in the file's way. The
/// generator removes it before it itemizes (generator.c:2595-2612), whether or
/// not the symlink resolves: the row is a new file's, in a dry run too, and the
/// symlink's target is never compared or written.
#[test]
fn a_lone_file_over_a_symlink_is_itemized_as_new() {
    for leg in [Leg::Pull, Leg::Push, Leg::DaemonPull, Leg::DaemonPush] {
        let row = match leg {
            Leg::Push | Leg::DaemonPush => "<f+++++++++ file",
            _ => ">f+++++++++ file",
        };
        for dest in ["out/dangle", "out/lfile"] {
            let at = Occupied::new(leg);
            for args in [&["-ai", "-n"][..], &["-ai", "--list-only"], &["-ai"]] {
                let cell = format!("{leg:?} {args:?} src/file -> {dest}");
                let out = at.run(leg, args, "src/file", dest);
                out.assert_success();
                let stdout = out.stdout_str();
                if args.contains(&"--list-only") {
                    assert!(
                        stdout
                            .lines()
                            .any(|l| l.starts_with("-rw") && l.ends_with(" file")),
                        "{cell}: expected a listing line in:\n{stdout}"
                    );
                } else {
                    assert_eq!(stdout.lines().collect::<Vec<_>>(), [row], "{cell}");
                }
                if args.len() == 2 {
                    at.assert_untouched(&cell);
                }
            }
            assert!(
                fs::symlink_metadata(at.fx.path(dest)).is_ok_and(|m| m.is_file()),
                "{leg:?} {dest}: the file replaces the symlink"
            );
            assert_eq!(fs::read(at.fx.path(dest)).expect("read dest"), b"f");
            assert_eq!(
                fs::read(at.fx.path("out/exfile")).expect("read exfile"),
                KEPT,
                "{leg:?} {dest}: nothing is written through the symlink"
            );
            assert!(!at.fx.path("out/nowhere").exists(), "{leg:?} {dest}");
        }
    }
}

/// upstream: main.c:899-927 - a lone file is written under the destination's
/// last component in a dry run too, so the generator looks at that name: a
/// missing one is a new file, an existing file is compared. Taking the
/// destination for a directory to enter ends the run with exit 3 instead.
#[test]
fn a_dry_run_of_one_file_itemizes_against_the_destination_name() {
    for leg in [
        Leg::Pull,
        Leg::Push,
        Leg::DaemonPull,
        Leg::DaemonPush,
        Leg::Local,
    ] {
        let at = Occupied::new(leg);
        let sent = match leg {
            Leg::Push | Leg::DaemonPush => '<',
            _ => '>',
        };
        for (name, change) in [("out/new", "f+++++++++"), ("out/exfile", "f.sT......")] {
            // A daemon destination is relative to the module.
            let dest = match leg {
                Leg::DaemonPush => name.to_owned(),
                _ => at.fx.path(name).display().to_string(),
            };
            let row = format!("{sent}{change} file\n");
            for (args, want) in [(&["-n"][..], ""), (&["-n", "-i"], row.as_str())] {
                let cell = format!("{leg:?} {args:?} src/file -> {name}");
                let out = at.run(leg, args, "src/file", &dest);
                assert_eq!(out.stderr_str(), "", "{cell}");
                out.assert_success();
                assert_eq!(out.stdout_str(), want, "{cell}");
                at.assert_untouched(&cell);
                assert!(
                    fs::symlink_metadata(at.fx.path("out/new")).is_err(),
                    "{cell}: a dry run makes nothing"
                );
            }
        }
    }
}

/// The lines get_local_name() announced, in order.
fn notices(out: &CliOutput) -> Vec<String> {
    out.stdout_str()
        .lines()
        .filter(|l| l.starts_with("created "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_made_destination_is_announced_like_upstream() {
    // upstream: main.c:789-805 names the directories make_path() made, under
    // the operand less its last component for a lone entry; main.c:882-883
    // announces the mkdir, before the dry-run bump. A real run's make_path()
    // leaves no mkdir to do, a dry run's does.
    let cells: &[(&[&str], &str, &str, &[&str])] = &[
        (&["-ri"], "src/one", "new", &["created directory new"]),
        (&["-rin"], "src/one", "dry", &["created directory dry"]),
        (&["-rin"], "src/empty/", "dry/", &["created directory dry"]),
        (&["-rin"], "src/empty", "dry", &[]),
        (&["-rn"], "src/one", "dry", &[]),
        (
            &["-ri", "--mkpath"],
            "src/one",
            "a/b/new",
            &["created 3 directories for a/b/new"],
        ),
        (
            &["-rin", "--mkpath"],
            "src/one",
            "c/b/new",
            &[
                "created 3 directories for c/b/new",
                "created directory c/b/new",
            ],
        ),
        (
            &["-ri", "--mkpath"],
            "src/empty",
            "d/new",
            &["created 1 directory for d"],
        ),
        (
            &["-rin", "--mkpath"],
            "src/file",
            "e/f/new",
            &["created 2 directories for e/f"],
        ),
    ];
    for leg in [Leg::Pull, Leg::Push, Leg::DaemonPull, Leg::DaemonPush] {
        let at = Occupied::new(leg);
        for (args, src, dest, want) in cells {
            let out = at.run(leg, args, src, dest);
            out.assert_success();
            assert_eq!(
                notices(&out),
                *want,
                "{leg:?} {args:?} {src} -> {dest}:\n{}",
                out.stdout_str()
            );
        }
    }
}

#[test]
fn a_destination_mkpath_made_counts_as_existing() {
    // upstream: main.c:801-834 - after make_path() the second stat finds the
    // directory, so FLAG_DIR_CREATED stays clear: the root row is not
    // `cd+++++++++ ./` and --stats does not count it. main.c:878-880 sets the
    // flag only on a `.` entry, so `src/one` into a new root counts `one` alone.
    for side in SIDES {
        let fx = Fixture::new();
        fx.dir("src/one", 0o755);
        fx.file("src/one/only", b"only");
        for (args, src, dest, root_row, created) in [
            (
                &["-ri", "--stats", "--mkpath"][..],
                "src/one/",
                "out/p/new",
                false,
                "1 (reg: 1)",
            ),
            (
                &["-ri", "--stats"],
                "src/one/",
                "out/new",
                true,
                "2 (reg: 1, dir: 1)",
            ),
            (
                &["-ri", "--stats"],
                "src/one",
                "out/into",
                false,
                "2 (reg: 1, dir: 1)",
            ),
        ] {
            let out = fx.run(side, args, src, dest);
            out.assert_success();
            let stdout = out.stdout_str();
            assert_eq!(
                stdout.lines().any(|l| l == "cd+++++++++ ./"),
                root_row,
                "{side:?} {src} -> {dest}:\n{stdout}"
            );
            assert!(
                stdout.contains(&format!("Number of created files: {created}\n")),
                "{side:?} {src} -> {dest}: expected {created} in:\n{stdout}"
            );
        }
    }
}
