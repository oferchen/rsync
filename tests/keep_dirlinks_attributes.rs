//! With `-K` a source directory may land on a destination symlink to a
//! directory. The files go behind the symlink, but the directory there keeps
//! its own mode and time.
//!
//! upstream: `rsync.c:556` `set_file_attrs()` changes the name in the directory
//! it holds, never following a symlink there. The refused mode is reported
//! (`rsync.c:841-847`, exit 23); a time that lands on the symlink itself
//! (`util1.c:126` `set_times()`) is not.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, lchown, symlink};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use filetime::FileTime;
use test_support::{capability_missing, file_times::set_file_mtime};

const TARGET_TIME: i64 = 1_000_000_000;
const SOURCE_TIME: i64 = 1_200_000_000;

const ELOOP: i32 = if cfg!(target_os = "linux") { 40 } else { 62 };

#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonPush,
    ReadBatch,
}

const ROUTES: [Route; 5] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonPush,
    Route::ReadBatch,
];

fn is_root() -> bool {
    let scratch = tempfile::tempdir().expect("temp dir");
    fs::metadata(scratch.path()).expect("stat").uid() == 0
}

struct Fixture {
    _scratch: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// `src/d` (mode 700) holds `f` (mode 640); `dst/d` is a symlink to
    /// `dst/real` (mode 755).
    fn new() -> Self {
        let scratch = tempfile::tempdir().expect("temp dir");
        let root = scratch.path().canonicalize().expect("canonical temp dir");
        for dir in ["src/d", "dst/real", "empty"] {
            fs::create_dir_all(root.join(dir)).expect("create directory");
        }
        fs::write(root.join("src/d/f"), b"data").expect("write source");
        symlink("real", root.join("dst/d")).expect("create symlink");
        let fixture = Self {
            _scratch: scratch,
            root,
        };
        fixture.script("rsh", "shift\nexec \"$@\"\n");
        fixture.chmod("src/d/f", 0o640);
        fixture.chmod("src/d", 0o700);
        fixture.chmod("dst/real", 0o755);
        fixture.set_time("src/d", SOURCE_TIME);
        fixture.set_time("dst/real", TARGET_TIME);
        fixture
    }

    fn chmod(&self, name: &str, mode: u32) {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(self.root.join(name), mode).expect("chmod");
    }

    fn set_time(&self, name: &str, seconds: i64) {
        set_file_mtime(self.root.join(name), FileTime::from_unix_time(seconds, 0))
            .expect("set time");
    }

    fn script(&self, name: &str, body: &str) {
        fs::write(self.root.join(name), format!("#!/bin/sh\n{body}")).expect("write script");
        self.chmod(name, 0o755);
    }

    fn stat(&self, name: &str) -> (u32, i64) {
        let meta = fs::metadata(self.root.join(name)).expect("stat");
        (meta.mode() & 0o7777, meta.mtime())
    }

    fn copy(&self, route: Route, option: &str) -> Output {
        let program = env!("CARGO_BIN_EXE_oc-rsync");
        let at = |name: &str| format!("{}/{name}/", self.root.display());
        let run = |options: &[String], operands: &[String]| {
            Command::new(program)
                .args(option.split(' '))
                .args(options)
                .args(operands)
                .output()
                .expect("run oc-rsync")
        };
        let shell = |name: &str| {
            let path = self.root.join(name);
            vec![
                "-e".to_owned(),
                path.display().to_string(),
                format!("--rsync-path={program}"),
            ]
        };
        match route {
            Route::Local => run(&[], &[at("src"), at("dst")]),
            Route::Push => run(&shell("rsh"), &[at("src"), format!("lh:{}", at("dst"))]),
            Route::Pull => run(&shell("rsh"), &[format!("lh:{}", at("src")), at("dst")]),
            Route::DaemonPush => {
                let conf = self.root.join("rsyncd.conf");
                // A daemon started by root would otherwise run as nobody.
                let ids = if is_root() { "uid = 0\ngid = 0\n" } else { "" };
                let module = format!(
                    "use chroot = no\n{ids}[m]\npath = {}\nread only = no\n",
                    self.root.join("dst").display()
                );
                fs::write(&conf, module).expect("write config");
                let daemon = format!(
                    "exec '{program}' --server --daemon --config='{}' .\n",
                    conf.display()
                );
                self.script("daemon", &daemon);
                run(&shell("daemon"), &[at("src"), "lh::m/".to_owned()])
            }
            Route::ReadBatch => {
                let batch = self.root.join("batch").display().to_string();
                let recorded = run(
                    &[format!("--only-write-batch={batch}")],
                    &[at("src"), at("empty")],
                );
                assert!(recorded.status.success(), "{recorded:?}");
                run(&[format!("--read-batch={batch}")], &[at("dst")])
            }
        }
    }

    fn assert_file_arrived(&self, context: &str) {
        assert!(self.root.join("dst/d").is_symlink(), "{context}");
        let file = Path::new("dst/real/f");
        assert_eq!(
            fs::read(self.root.join(file)).expect("read the copied file"),
            b"data",
            "{context}"
        );
    }
}

#[test]
fn a_refused_directory_mode_is_reported_and_the_target_keeps_its_own() {
    for route in ROUTES {
        let fixture = Fixture::new();
        let output = fixture.copy(route, "-rpK");
        let context = format!("{route:?}: {output:?}");
        assert_eq!(output.status.code(), Some(23), "{context}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let refusals: Vec<_> = stderr
            .lines()
            .filter(|line| line.contains("failed to set permissions on"))
            .collect();
        assert_eq!(refusals.len(), 1, "{context}");
        // The reason is the symlink, as in rsync, not a mode it cannot have.
        assert!(refusals[0].ends_with(&format!("({ELOOP})")), "{context}");
        assert_eq!(fixture.stat("dst/real").0, 0o755, "{context}");
        // The confined parent of `d/f` follows the symlink inside the tree.
        assert_eq!(fixture.stat("dst/real/f").0, 0o640, "{context}");
        fixture.assert_file_arrived(&context);
    }
}

/// The owner bits a transfer needs are not added through the symlink either,
/// and each refused mode has its own line. With `-m` a local copy raises the
/// mode before the contents and sets the attributes after them, so it meets the
/// refusal twice and must still print one line.
#[test]
fn owner_bits_are_not_added_to_the_target() {
    if is_root() {
        capability_missing("root needs no owner bits");
        return;
    }
    for (option, source_mode, target_mode, set, modify) in [
        ("-rK", 0o755, 0o555, 0, 1),
        ("-rpK", 0o555, 0o755, 1, 1),
        ("-rpmK", 0o555, 0o755, 1, 1),
    ] {
        for route in ROUTES {
            // A replay without -p takes the recorded mode instead (#9343).
            if matches!(route, Route::ReadBatch) && !option.contains('p') {
                continue;
            }
            let fixture = Fixture::new();
            fixture.chmod("src/d", source_mode);
            fixture.chmod("dst/real", target_mode);
            let output = fixture.copy(route, option);
            let left = fixture.stat("dst/real").0;
            // Lets the scratch directory be removed.
            fixture.chmod("src/d", 0o755);
            fixture.chmod("dst/real", 0o755);

            let context = format!("{route:?} {option}: {output:?}");
            assert_eq!(output.status.code(), Some(23), "{context}");
            assert_eq!(left, target_mode, "{context}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            for (line, count) in [
                ("failed to set permissions on", set),
                ("failed to modify permissions on", modify),
            ] {
                assert_eq!(stderr.matches(line).count(), count, "{line}: {context}");
            }
        }
    }
}

/// The refusal is reported without `-K` too. `/proc/tty` (root, mode 555) stands
/// in for a directory of another user; its contents are not touched.
#[cfg(target_os = "linux")]
#[test]
fn refused_owner_bits_of_another_users_directory_are_reported() {
    let target = Path::new("/proc/tty");
    let meta = fs::metadata(target).expect("stat /proc/tty");
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (0, 0o555));
    if is_root() {
        capability_missing("root needs no owner bits");
        return;
    }
    let program = env!("CARGO_BIN_EXE_oc-rsync");
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("src/tty")).expect("create directory");
    let source = fixture.root.join("src/tty").display().to_string();
    let shell = fixture.root.join("rsh").display().to_string();
    for (route, remote, operands) in [
        ("local", false, [source.clone(), "/proc/".to_owned()]),
        ("push", true, [source.clone(), "lh:/proc/".to_owned()]),
        ("pull", true, [format!("lh:{source}"), "/proc/".to_owned()]),
    ] {
        let mut command = Command::new(program);
        command.arg("-r");
        if remote {
            command.args(["-e", &shell, &format!("--rsync-path={program}")]);
        }
        let output = command.args(operands).output().expect("run oc-rsync");
        let context = format!("{route}: {output:?}");
        assert_eq!(output.status.code(), Some(23), "{context}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .matches(
                    "failed to modify permissions on \"/proc/tty\": Operation not permitted (1)"
                )
                .count(),
            1,
            "{context}"
        );
    }
}

/// The refused owner bits do not cost the entry its time: it goes to the symlink
/// as in any other run.
#[test]
fn the_symlink_gets_its_time_although_owner_bits_are_refused() {
    if is_root() {
        capability_missing("root needs no owner bits");
        return;
    }
    // A replay without -p takes the recorded mode instead (#9343).
    for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPush] {
        let fixture = Fixture::new();
        fixture.chmod("dst/real", 0o555);
        fixture.set_time("dst/real", TARGET_TIME);
        let output = fixture.copy(route, "-rtK");
        let target = fixture.stat("dst/real");
        // Lets the scratch directory be removed.
        fixture.chmod("dst/real", 0o755);

        let context = format!("{route:?}: {output:?}");
        assert_eq!(output.status.code(), Some(23), "{context}");
        assert_eq!(target, (0o555, TARGET_TIME), "{context}");
        let link = fs::symlink_metadata(fixture.root.join("dst/d")).expect("lstat");
        assert_eq!(link.mtime(), SOURCE_TIME, "{context}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .matches("failed to modify permissions on")
                .count(),
            1,
            "{context}"
        );
    }
}

/// Copies `src/d` (1:2) onto a symlink (0:0) to a directory (3:4) and checks
/// the ids afterwards: `want` on the symlink, 3:4 still on the directory.
fn assert_link_ids(option: &str, want: (u32, u32)) {
    if !is_root() {
        capability_missing("only root can give a file to another user");
        return;
    }
    for route in ROUTES {
        let fixture = Fixture::new();
        chown(fixture.root.join("src/d"), Some(1), Some(2)).expect("chown source");
        chown(fixture.root.join("dst/real"), Some(3), Some(4)).expect("chown target");
        lchown(fixture.root.join("dst/d"), Some(0), Some(0)).expect("chown symlink");

        let output = fixture.copy(route, option);
        let context = format!("{route:?} {option}: {output:?}");
        assert!(output.status.success(), "{context}");
        let link = fs::symlink_metadata(fixture.root.join("dst/d")).expect("lstat");
        assert_eq!((link.uid(), link.gid()), want, "{context}");
        let target = fs::metadata(fixture.root.join("dst/real")).expect("stat");
        assert_eq!((target.uid(), target.gid()), (3, 4), "{context}");
        fixture.assert_file_arrived(&context);
    }
}

/// Only the owner was asked for, so the symlink keeps its group.
///
/// upstream: `rsync.c:667-694` fills the other id from the directory behind the
/// symlink and would set group 4 here.
#[test]
fn owner_alone_leaves_the_group_of_the_symlink() {
    assert_link_ids("-roK --numeric-ids", (1, 0));
}

/// Only the group was asked for, so the symlink keeps its owner; upstream would
/// set owner 3 here.
#[test]
fn group_alone_leaves_the_owner_of_the_symlink() {
    assert_link_ids("-rgK --numeric-ids", (0, 2));
}

/// A directory whose owner bits cannot be raised still gets its xattrs and its
/// file, and the refusal is reported. Without `-K`, as above: user 2 copies onto
/// a directory of user 1 that others may write to.
///
/// upstream: `generator.c:2331` runs `set_file_attrs()` before the raise at
/// `generator.c:2343`.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_raise_does_not_cost_the_directory_its_xattrs() {
    if !is_root() {
        capability_missing("only root can copy as another user");
        return;
    }
    let tool = |name: &str, args: &[&str], path: &Path| {
        Command::new(name).args(args).arg(path).output().ok()
    };
    for option in ["-rX", "-rX --no-inc-recursive"] {
        for route in ["local", "push", "pull"] {
            let fixture = Fixture::new();
            let root = &fixture.root;
            let program = root.join("oc-rsync");
            fs::copy(env!("CARGO_BIN_EXE_oc-rsync"), &program).expect("copy the program");
            fs::remove_file(root.join("dst/d")).expect("remove the symlink");
            fs::create_dir(root.join("dst/d")).expect("create directory");
            for (name, uid) in [("src/d/f", 2), ("src/d", 2), ("src", 2), ("dst/d", 1)] {
                chown(root.join(name), Some(uid), Some(uid)).expect("chown");
            }
            for (name, mode) in [
                ("src/d", 0o577),
                ("dst/d", 0o577),
                ("dst", 0o777),
                ("", 0o755),
            ] {
                fixture.chmod(name, mode);
            }
            let set = ["-n", "user.new", "-v", "s"];
            if !tool("setfattr", &set, &root.join("src/d")).is_some_and(|o| o.status.success()) {
                capability_missing("setfattr is missing or the filesystem refuses user xattrs");
                return;
            }

            let (source, destination) = (root.join("src"), root.join("dst"));
            let (source, destination) = (source.display(), destination.display());
            let operands = match route {
                "local" => [format!("{source}/"), format!("{destination}/")],
                "push" => [format!("{source}/"), format!("lh:{destination}/")],
                _ => [format!("lh:{source}/"), format!("{destination}/")],
            };
            let mut command = Command::new(&program);
            command
                .args(option.split(' '))
                .current_dir(root)
                .uid(2)
                .gid(2);
            if route != "local" {
                command.arg("-e").arg(root.join("rsh"));
                command.arg(format!("--rsync-path={}", program.display()));
            }
            let output = command.args(operands).output().expect("run oc-rsync");

            let context = format!("{route} {option}: {output:?}");
            assert_eq!(output.status.code(), Some(23), "{context}");
            assert_eq!(
                String::from_utf8_lossy(&output.stderr)
                    .matches("failed to modify permissions on")
                    .count(),
                1,
                "{context}"
            );
            let value = tool(
                "getfattr",
                &["--only-values", "-n", "user.new"],
                &root.join("dst/d"),
            )
            .expect("run getfattr");
            assert_eq!(value.stdout, b"s", "{context}");
            assert_eq!(
                fs::read(root.join("dst/d/f")).expect("read"),
                b"data",
                "{context}"
            );
        }
    }
}

/// The access and default ACL of `path`, with numeric ids.
#[cfg(target_os = "linux")]
fn acl(path: &Path) -> String {
    let output = Command::new("getfacl")
        .args(["-cpn"])
        .arg(path)
        .output()
        .expect("run getfacl");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("getfacl prints ASCII")
}

/// Gives `path` an access and a default ACL entry for `uid`, or says no when
/// there is no `setfacl` or the filesystem refuses ACLs.
#[cfg(target_os = "linux")]
fn grant(path: &Path, uid: &str) -> bool {
    [&["-m"][..], &["-d", "-m"]].iter().all(|options| {
        Command::new("setfacl")
            .args(*options)
            .arg(uid)
            .arg(path)
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

/// The source's ACL does not replace the one behind the symlink, and the
/// refused mode does not change its mask either.
///
/// upstream: `rsync.c:573` opens the entry without following a symlink and
/// `rsync.c:843` sets the mode of the name itself. The refused ACL has no line
/// of its own here, and exits 23 only with a refused mode (#9539).
#[cfg(target_os = "linux")]
#[test]
fn the_target_keeps_its_own_acl() {
    for option in ["-rAK", "-rpAK"] {
        for route in ROUTES {
            let fixture = Fixture::new();
            let target = fixture.root.join("dst/real");
            if !grant(&fixture.root.join("src/d"), "u:1:rwx") || !grant(&target, "u:2:r-x") {
                capability_missing("setfacl is missing or the filesystem refuses ACLs");
                return;
            }
            let before = acl(&target);
            assert!(before.contains("user:2:r-x"), "{before}");

            let output = fixture.copy(route, option);
            let context = format!("{route:?} {option}: {output:?}");
            assert_eq!(acl(&target), before, "{context}");
            fixture.assert_file_arrived(&context);
            if option.contains('p') {
                assert_eq!(output.status.code(), Some(23), "{context}");
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr)
                        .matches("failed to set permissions on")
                        .count(),
                    1,
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn a_directory_time_does_not_reach_the_target() {
    for route in ROUTES {
        let fixture = Fixture::new();
        // The file is there already, so that writing it does not touch the time.
        fs::write(fixture.root.join("dst/real/f"), b"data").expect("write old file");
        for file in ["src/d/f", "dst/real/f"] {
            fixture.set_time(file, SOURCE_TIME);
        }
        fixture.set_time("src/d", SOURCE_TIME);
        fixture.set_time("dst/real", TARGET_TIME);

        let output = fixture.copy(route, "-rtK");
        let context = format!("{route:?}: {output:?}");
        assert!(output.status.success(), "{context}");
        assert_eq!(fixture.stat("dst/real").1, TARGET_TIME, "{context}");
        fixture.assert_file_arrived(&context);
    }
}

/// A deletion behind the symlink changes the time of the directory there, and
/// nothing puts a time back on it: neither the source's nor the old one.
///
/// upstream: `generator.c:3092` stats and re-times the symlink.
#[test]
fn a_deletion_behind_the_symlink_leaves_its_time_alone() {
    for when in ["before", "during", "delay", "after"] {
        for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPush] {
            let fixture = Fixture::new();
            fs::write(fixture.root.join("dst/real/f"), b"data").expect("write old file");
            fs::write(fixture.root.join("dst/real/old"), b"old").expect("write extra file");
            for file in ["src/d/f", "dst/real/f"] {
                fixture.set_time(file, SOURCE_TIME);
            }
            fixture.set_time("src/d", SOURCE_TIME);
            fixture.set_time("dst/real", TARGET_TIME);

            let options = format!("-rtK --exclude=/real --delete-{when}");
            let output = fixture.copy(route, &options);
            let context = format!("{route:?} {when}: {output:?}");
            assert!(output.status.success(), "{context}");
            assert!(!fixture.root.join("dst/real/old").exists(), "{context}");
            let target = fixture.stat("dst/real").1;
            assert!(
                target != SOURCE_TIME && target != TARGET_TIME,
                "{target} {context}"
            );
            let link = fs::symlink_metadata(fixture.root.join("dst/d")).expect("lstat");
            assert_eq!(link.mtime(), SOURCE_TIME, "{context}");
        }
    }
}
