//! A destination directory that is reached through a directory link on Windows.
//!
//! upstream: main.c:753-781 - `get_local_name()` stats the destination, which
//! follows a link, and enters it with `change_dir()`, so the link stays and its
//! directory receives the files. A daemon without a chroot enters it with
//! `secure_relative_dirfd()` (util1.c:1430-1446), whose walk
//! (syscall.c:3103-3174 `ds_descend()`) follows a relative link that stays in
//! the module and refuses an absolute target and one that rises above the
//! module, even when it comes back.
//!
//! The expected results were measured with rsync 3.5.2 on Linux. Rows marked
//! `inferred` use a link that only Windows has; its target is absolute, which
//! `ds_descend()` refuses. Every row runs before a test fails, so one run shows
//! them all; a fixture that cannot be made is the result of its row.
//!
//! Each test needs its own process, as nextest gives it: Windows lets a process
//! register its console handlers once (`platform::signal`), so it can run one
//! daemon. That daemon serves all rows of the test, each from its own module.
#![cfg(windows)]

use std::ffi::OsString;
use std::fs;
use std::net::TcpListener;
use std::os::windows::fs::symlink_dir;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Output, Stdio};

const OC_RSYNC: &str = env!("CARGO_BIN_EXE_oc-rsync");

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, content).expect("write file");
}

fn write_all(root: &Path, files: &[(&str, &str)]) {
    for (name, content) in files {
        write(&root.join(name), content);
    }
}

/// Every entry below `dir`: `name=content`, `name/` or, not entered, `name@`.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, rows: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let kind = fs::symlink_metadata(entry.path())
                .expect("lstat")
                .file_type();
            if kind.is_symlink() {
                rows.push(format!("{name}@"));
            } else if kind.is_dir() {
                rows.push(format!("{name}/"));
                walk(&entry.path(), &format!("{name}/"), rows);
            } else {
                let content = fs::read(entry.path()).expect("read file");
                rows.push(format!("{name}={}", String::from_utf8_lossy(&content)));
            }
        }
    }
    let mut rows = Vec::new();
    walk(dir, "", &mut rows);
    rows.sort();
    rows
}

/// The path with backslashes only: `cmd` takes `/real` for a switch.
fn native(path: &Path) -> PathBuf {
    path.components().collect()
}

fn junction(target: &Path, link: &Path) -> Result<(), String> {
    let output = Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(native(link))
        .arg(native(target))
        .output()
        .map_err(|error| format!("run mklink: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "mklink /J: {}, stdout {:?}, stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

/// A drive letter mapped to a directory, unmapped again on drop.
struct Drive(String);

impl Drive {
    fn map(dir: &Path) -> Result<Self, String> {
        for letter in ('G'..='Z').rev() {
            let drive = format!("{letter}:");
            let used = Path::new(&format!(r"{drive}\")).exists();
            if !used
                && Command::new("subst")
                    .arg(&drive)
                    .arg(dir)
                    .status()
                    .expect("run subst")
                    .success()
            {
                return Ok(Self(drive));
            }
        }
        Err("no free drive letter".to_owned())
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        let _ = Command::new("subst").args([&self.0, "/D"]).status();
    }
}

/// The administrative share name of a path on a local drive.
fn unc(path: &Path) -> String {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        panic!("no drive in {}", path.display());
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        panic!("no drive letter in {}", path.display());
    };
    format!(
        r"\\localhost\{}${}",
        char::from(letter),
        parts.as_path().display()
    )
}

/// The daemon of one test. It runs until the test process ends.
struct Daemon {
    root: tempfile::TempDir,
    port: u16,
    log: PathBuf,
    rows: usize,
    next: usize,
}

/// The directory of one row and the number that names its modules.
struct Row {
    dir: PathBuf,
    number: usize,
}

impl Daemon {
    /// Serves `rows` rows. Row N has a module `<name>N` for each pair of a name
    /// and a directory of the row.
    fn start(rows: usize, modules: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let log = root.path().join("daemon.log");
        let mut conf = format!(
            "log file = {}\nuse chroot = no\nread only = no\n",
            log.display()
        );
        for number in 0..rows {
            for (name, dir) in modules {
                let path = root.path().join(number.to_string()).join(dir);
                conf.push_str(&format!("[{name}{number}]\npath = {}\n", path.display()));
            }
        }
        let conf_path = root.path().join("rsyncd.conf");
        fs::write(&conf_path, conf).expect("write config");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let config = daemon::DaemonConfig::builder()
            .disable_default_paths()
            .arguments([
                OsString::from("--config"),
                conf_path.into_os_string(),
                OsString::from("--port"),
                OsString::from(port.to_string()),
                OsString::from("--no-detach"),
            ])
            .pre_bound_listener(listener)
            .session_executable(OC_RSYNC)
            .build();
        // The thread ends only when the daemon cannot go on; say why.
        std::thread::spawn(move || {
            println!("the daemon ended: {:?}", daemon::run_daemon(config));
        });
        Self {
            root,
            port,
            log,
            rows,
            next: 0,
        }
    }

    fn row(&mut self, files: &[(&str, &str)]) -> Row {
        let number = self.next;
        assert!(number < self.rows, "more rows than modules");
        self.next += 1;
        let dir = self.root.path().join(number.to_string());
        write_all(&dir, files);
        Row { dir, number }
    }

    /// Runs the client in the directory of the row. `@URL` in an argument is
    /// the address of the daemon and `#` the number of the row.
    fn client(&self, row: &Row, args: &[&str]) -> Output {
        let before = self.log_text().len();
        let url = format!("rsync://127.0.0.1:{}", self.port);
        let args: Vec<String> = args
            .iter()
            .map(|arg| {
                arg.replace("@URL", &url)
                    .replace('#', &row.number.to_string())
            })
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = client(&row.dir, &args);
        println!("daemon log: {:?}", self.log_text().get(before..));
        output
    }

    fn log_text(&self) -> String {
        fs::read(&self.log)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }
}

fn client(dir: &Path, args: &[&str]) -> Output {
    Command::new(OC_RSYNC)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("run client")
}

/// Collects the rows that differ and reports all of them at the end.
#[derive(Default)]
struct Rows {
    seen: usize,
    not_run: usize,
    differ: Vec<String>,
}

impl Rows {
    /// Records a row whose fixture could not be made.
    fn not_run(&mut self, row: &str, reason: &str) {
        self.seen += 1;
        self.not_run += 1;
        println!("NOT RUN: {row}: {reason}");
        self.differ.push(format!("{row}\n  NOT RUN: {reason}"));
    }

    /// Prints what happened in a row that has no expected result yet.
    fn record(&mut self, row: &str, output: &Output, trees: &[(&str, Vec<String>)]) {
        self.seen += 1;
        println!(
            "RECORDED: {row}: exit {:?}, stderr {:?}, {trees:?}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    /// `trees` holds a label, the expected and the found tree. `message` must
    /// be part of the error output; an empty one asks for no error output.
    fn check(
        &mut self,
        row: &str,
        output: &Output,
        code: i32,
        message: &str,
        trees: &[(&str, Vec<String>, Vec<String>)],
    ) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("failed to connect") {
            self.not_run(row, stderr.trim());
            return;
        }
        self.seen += 1;
        let mut wrong = Vec::new();
        if output.status.code() != Some(code) {
            wrong.push(format!("exit {:?}, want {code}", output.status.code()));
        }
        if message.is_empty() != stderr.trim().is_empty() || !stderr.contains(message) {
            wrong.push(format!("error output, want {message:?}"));
        }
        for (label, want, found) in trees {
            if want != found {
                wrong.push(format!("{label}: found {found:?}, want {want:?}"));
            }
        }
        let verdict = if wrong.is_empty() { "same" } else { "DIFFERS" };
        println!(
            "{verdict}: {row}: exit {:?}, stderr {:?}, trees {:?}",
            output.status.code(),
            stderr.trim(),
            trees.iter().map(|tree| &tree.2).collect::<Vec<_>>()
        );
        if !wrong.is_empty() {
            self.differ
                .push(format!("{row}\n  {}\n  {stderr}", wrong.join("\n  ")));
        }
    }

    fn finish(self, planned: usize) {
        assert_eq!(self.seen, planned, "rows reported");
        assert!(
            self.differ.is_empty(),
            "{} of {} rows not run, {} differ from rsync 3.5.2:\n{}",
            self.not_run,
            self.seen,
            self.differ.len() - self.not_run,
            self.differ.join("\n")
        );
    }
}

fn rows(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// How the link under test is made, and what it points to.
#[derive(Clone, Copy)]
enum Link {
    /// A symlink with this relative target.
    Relative(&'static str),
    /// A symlink with the absolute path of this entry of the fixture.
    Absolute(&'static str),
    /// A symlink with the path of this entry, but without its drive. Windows
    /// stores it as relative; Cygwin's `readlink()` returns an absolute path
    /// (winsup/cygwin/path.cc:2867-2873, release 3.6.12; read, not run).
    DriveRelative(&'static str),
    /// A junction to this entry; its target is always absolute.
    Junction(&'static str),
    /// A symlink through a mapped drive letter.
    MappedDrive(&'static str),
    /// A symlink through the administrative share.
    Unc(&'static str),
}

impl Link {
    /// Makes the link and checks that it leads to a directory, or a refusal
    /// would prove nothing. The guard keeps a mapped drive while it lives.
    fn make(self, root: &Path, link: &Path) -> Result<Option<Drive>, String> {
        let mut guard = None;
        let symlink = |target: &Path| {
            symlink_dir(target, link).map_err(|error| format!("symlink to {target:?}: {error}"))
        };
        match self {
            Self::Relative(target) => symlink(Path::new(target))?,
            Self::Absolute(target) => symlink(&native(&root.join(target)))?,
            Self::DriveRelative(target) => {
                let path = native(&root.join(target));
                let mut parts = path.components();
                parts.next();
                symlink(parts.as_path())?;
            }
            Self::Junction(target) => junction(&root.join(target), link)?,
            Self::MappedDrive(target) => {
                let drive = Drive::map(root)?;
                symlink(Path::new(&format!(r"{}\{target}", drive.0)))?;
                guard = Some(drive);
            }
            Self::Unc(target) => symlink(Path::new(&unc(&root.join(target))))?,
        }
        fs::read_dir(link).map_err(|error| format!("the link leads nowhere: {error}"))?;
        Ok(guard)
    }
}

#[test]
fn a_pull_goes_into_the_directory_behind_a_linked_destination() {
    let full = ["f=new", "keep=keep", "n=n", "sub/", "sub/g=g"];
    let cases: [(&str, &str, &str, &[&str]); 11] = [
        ("", "", "dest/", &full),
        ("", "", "dest", &full),
        ("", "", r"dest\", &full),
        (
            "--backup",
            "",
            "dest",
            &["f=new", "f~=older", "keep=keep", "n=n", "sub/", "sub/g=g"],
        ),
        ("--inplace", "", "dest", &full),
        ("--delete", "", "dest", &["f=new", "n=n", "sub/", "sub/g=g"]),
        ("--delay-updates", "", "dest", &full),
        ("--temp-dir", "", "dest", &full),
        ("", "f", "dest", &["f=new", "keep=keep"]),
        ("", "f", "dest/", &["f=new", "keep=keep"]),
        (
            "",
            "sub",
            "dest",
            &["f=older", "keep=keep", "sub/", "sub/g=g"],
        ),
    ];
    let planned = 33;
    let mut daemon = Daemon::start(planned, &[("m", "src")]);
    let mut report = Rows::default();
    for link in [
        Link::Relative("real"),
        Link::Absolute("real"),
        Link::Junction("real"),
    ] {
        let kind = match link {
            Link::Relative(_) => "relative symlink",
            Link::Absolute(_) => "absolute symlink",
            _ => "junction",
        };
        for (option, source, dest, want) in cases {
            let row = daemon.row(&[
                ("src/f", "new"),
                ("src/n", "n"),
                ("src/sub/g", "g"),
                ("real/f", "older"),
                ("real/keep", "keep"),
            ]);
            let dir = &row.dir;
            fs::create_dir(dir.join("stage")).expect("stage");
            let name = format!("pull -r {option} m/{source} {dest}, {kind}");
            let _drive = match link.make(dir, &dir.join("dest")) {
                Ok(guard) => guard,
                Err(reason) => {
                    report.not_run(&name, &reason);
                    continue;
                }
            };
            let url = format!("@URL/m#/{source}");
            let stage = format!("--temp-dir={}", dir.join("stage").display());
            let mut args = vec!["-r"];
            match option {
                "" => {}
                "--temp-dir" => args.push(&stage),
                option => args.push(option),
            }
            args.extend([url.as_str(), dest]);
            let output = daemon.client(&row, &args);
            let beside: Vec<String> = tree(dir)
                .into_iter()
                .filter(|row| row.starts_with("dest") || row.starts_with("stage"))
                .collect();
            report.check(
                &name,
                &output,
                0,
                "",
                &[
                    ("real", rows(want), tree(&dir.join("real"))),
                    ("beside", rows(&["dest@", "stage/"]), beside),
                ],
            );
        }
    }
    report.finish(planned);
}

const PUSH_FIXTURE: [(&str, &str); 7] = [
    ("src/f", "new"),
    ("src/n", "n"),
    ("src/sub/g", "g"),
    ("mod/real/f", "older"),
    ("mod2/f", "outside"),
    ("outside/f", "outside"),
    ("outside/deep/f", "deep"),
];
const OUTSIDE: [&str; 3] = ["deep/", "deep/f=deep", "f=outside"];

#[test]
fn a_daemon_serves_a_module_whose_path_is_a_link() {
    let planned = 6;
    let mut daemon = Daemon::start(planned, &[("m", "modlink")]);
    let mut report = Rows::default();
    for (kind, link) in [
        ("relative symlink", Link::Relative("mod")),
        ("absolute symlink", Link::Absolute("mod")),
        ("junction", Link::Junction("mod")),
    ] {
        for option in ["--recursive", "--backup"] {
            let row = daemon.row(&PUSH_FIXTURE);
            let dir = &row.dir;
            let name = format!("push {option}, module path is a link, {kind}");
            let _drive = match link.make(dir, &dir.join("modlink")) {
                Ok(guard) => guard,
                Err(reason) => {
                    report.not_run(&name, &reason);
                    continue;
                }
            };
            let output = daemon.client(&row, &["-r", option, "src/", "@URL/m#/"]);
            let want = ["f=new", "n=n", "real/", "real/f=older", "sub/", "sub/g=g"];
            report.check(
                &name,
                &output,
                0,
                "",
                &[("mod", rows(&want), tree(&dir.join("mod")))],
            );
        }
    }
    report.finish(planned);
}

#[test]
fn a_push_through_a_link_stays_inside_the_module() {
    // Name, the link `l`, the link `l2` it may go through, the destination, and
    // whether rsync 3.5.2 delivers.
    let cases: [(&str, Link, Option<&str>, &str, bool); 16] = [
        ("inside", Link::Relative("real"), None, "l/", true),
        ("inside, no slash", Link::Relative("real"), None, "l", true),
        (
            "second link, inside",
            Link::Relative("l2"),
            Some("real"),
            "l/",
            true,
        ),
        ("module root itself", Link::Relative("."), None, "l/", true),
        (
            "inside, absolute",
            Link::Absolute("mod/real"),
            None,
            "l/",
            false,
        ),
        (
            "inside, junction (inferred)",
            Link::Junction("mod/real"),
            None,
            "l/",
            false,
        ),
        (
            "module root itself, junction (inferred)",
            Link::Junction("mod"),
            None,
            "l/",
            false,
        ),
        (
            "out and back",
            Link::Relative(r"..\mod\real"),
            None,
            "l/",
            false,
        ),
        ("outside", Link::Relative(r"..\outside"), None, "l/", false),
        (
            "outside, absolute",
            Link::Absolute("outside"),
            None,
            "l/",
            false,
        ),
        (
            "outside, junction (inferred)",
            Link::Junction("outside"),
            None,
            "l/",
            false,
        ),
        (
            "second link, outside",
            Link::Relative("l2"),
            Some(r"..\outside"),
            "l/",
            false,
        ),
        (
            "neighbour mod2",
            Link::Relative(r"..\mod2"),
            None,
            "l/",
            false,
        ),
        (
            "below an outside link",
            Link::Relative(r"..\outside"),
            None,
            "l/deep/",
            false,
        ),
        (
            "another drive (inferred)",
            Link::MappedDrive("outside"),
            None,
            "l/",
            false,
        ),
        (
            "UNC share (inferred)",
            Link::Unc("outside"),
            None,
            "l/",
            false,
        ),
    ];
    let planned = 32;
    let mut daemon = Daemon::start(planned, &[("m", "mod")]);
    let mut report = Rows::default();
    for (name, link, second, dest, delivers) in cases {
        for option in ["--recursive", "--backup"] {
            let row = daemon.row(&PUSH_FIXTURE);
            let dir = &row.dir;
            let module = dir.join("mod");
            let name = format!("push {option} to {dest}, {name}");
            let made = match second {
                Some(target) => Link::Relative(target).make(dir, &module.join("l2")),
                None => Ok(None),
            }
            .and_then(|_| link.make(dir, &module.join("l")));
            let _drive = match made {
                Ok(guard) => guard,
                Err(reason) => {
                    report.not_run(&name, &reason);
                    continue;
                }
            };
            let backup = option == "--backup";
            let to_root = delivers && matches!(link, Link::Relative("."));
            let mut want = vec!["l@", "real/"];
            if second.is_some() {
                want.push("l2@");
            }
            if to_root {
                want.extend(["f=new", "n=n", "real/f=older", "sub/", "sub/g=g"]);
            } else if delivers {
                want.extend(["real/f=new", "real/n=n", "real/sub/", "real/sub/g=g"]);
                if backup {
                    want.push("real/f~=older");
                }
            } else {
                want.push("real/f=older");
            }
            let mut want = rows(&want);
            want.sort();
            let url = format!("@URL/m#/{dest}");
            let output = daemon.client(&row, &["-r", option, "src/", &url]);
            let refusal = format!(r#"change_dir#1 "{dest}" (in m{}) failed: "#, row.number);
            let (code, message) = if delivers {
                (0, "")
            } else {
                (3, refusal.as_str())
            };
            report.check(
                &name,
                &output,
                code,
                message,
                &[
                    ("mod", want, tree(&module)),
                    ("outside", rows(&OUTSIDE), tree(&dir.join("outside"))),
                    ("mod2", rows(&["f=outside"]), tree(&dir.join("mod2"))),
                ],
            );
        }
    }
    report.finish(planned);
}

/// upstream: generator.c:1782 - with -K a link to a directory stands for the
/// directory; the walk that follows it is confined on every route.
#[test]
fn keep_dirlinks_goes_through_a_link_that_stays_in_the_destination() {
    let cases = [
        ("inside", Link::Relative("real"), true),
        ("inside, absolute", Link::Absolute("mod/real"), false),
        (
            "inside, junction (inferred)",
            Link::Junction("mod/real"),
            false,
        ),
        ("outside", Link::Relative(r"..\outside"), false),
        ("outside, absolute", Link::Absolute("outside"), false),
        (
            "outside, junction (inferred)",
            Link::Junction("outside"),
            false,
        ),
        ("neighbour mod2", Link::Relative(r"..\mod2"), false),
    ];
    let planned = 42;
    let mut daemon = Daemon::start(planned, &[("m", "mod"), ("s", "src")]);
    let mut report = Rows::default();
    for (name, link, delivers) in cases {
        for route in ["local", "pull", "push"] {
            for keep in [true, false] {
                let row = daemon.row(&[
                    ("src/sub/f", "new"),
                    ("src/sub/n", "n"),
                    ("src/z", "z"),
                    ("mod/real/f", "older"),
                    ("mod2/f", "outside"),
                    ("outside/f", "outside"),
                ]);
                let dir = &row.dir;
                let module = dir.join("mod");
                let option = if keep { "-rK" } else { "-r" };
                let name = format!("{route} {option}, {name}");
                let _drive = match link.make(dir, &module.join("sub")) {
                    Ok(guard) => guard,
                    Err(reason) => {
                        report.not_run(&name, &reason);
                        continue;
                    }
                };
                let output = match route {
                    "local" => client(dir, &[option, "src/", "mod/"]),
                    "pull" => daemon.client(&row, &[option, "@URL/s#/", "mod/"]),
                    _ => daemon.client(&row, &[option, "src/", "@URL/m#/"]),
                };
                let (code, message, want): (i32, &str, &[&str]) = match (keep, delivers) {
                    (false, _) => (
                        0,
                        "",
                        &[
                            "real/",
                            "real/f=older",
                            "sub/",
                            "sub/f=new",
                            "sub/n=n",
                            "z=z",
                        ],
                    ),
                    (true, true) => (0, "", &["real/", "real/f=new", "real/n=n", "sub@", "z=z"]),
                    (true, false) => (
                        23,
                        "recv_generator: failed to stat ",
                        &["real/", "real/f=older", "sub@", "z=z"],
                    ),
                };
                report.check(
                    &name,
                    &output,
                    code,
                    message,
                    &[
                        ("mod", rows(want), tree(&module)),
                        ("outside", rows(&["f=outside"]), tree(&dir.join("outside"))),
                        ("mod2", rows(&["f=outside"]), tree(&dir.join("mod2"))),
                    ],
                );
            }
        }
    }
    report.finish(planned);
}

/// Local copies with `dest/sub` a directory link. A link that leaves the
/// destination must stop every step, the deletion behind it included; without
/// -K the link itself is replaced or deleted, never what it points to.
///
/// upstream: syscall.c:3103-3174 `ds_descend()`, generator.c:1877-1881.
#[test]
fn a_local_copy_changes_nothing_behind_a_link_that_leaves_the_destination() {
    const STAT: &str = "recv_generator: failed to stat ";
    const OLD: &[&str] = &["old=o"];
    const KEPT: &[&str] = &["real/", "real/old=o", "sub@"];
    const REPLACED: &[&str] = &["real/", "real/old=o", "sub=file"];
    const FILE: (&str, &str) = ("src/sub/n", "n");
    let links = [
        ("inside", Link::Relative("real"), true),
        ("outside", Link::Relative(r"..\outside"), false),
        (
            "outside, junction (inferred)",
            Link::Junction("outside"),
            false,
        ),
        (
            "outside, drive-relative (inferred)",
            Link::DriveRelative("outside"),
            false,
        ),
    ];
    let planned = 41;
    let mut report = Rows::default();
    for (place, link, inside) in links {
        let new_file: &[&str] = &["real/", "real/n=n", "real/old=o", "sub@"];
        let new_dir: &[&str] = &["real/", "real/d/", "real/d/n=n", "real/old=o", "sub@"];
        let refused = (23, STAT, KEPT, OLD);
        let delivered = (0, "", new_file, OLD);
        let either = if inside { delivered } else { refused };
        // Name, source entry, options, then exit code, message, `dest` and
        // `outside` afterwards.
        type Want<'a> = (i32, &'a str, &'a [&'a str], &'a [&'a str]);
        let cases: [(&str, (&str, &str), &[&str], Want<'_>); 10] = [
            ("new file", FILE, &["-rK"], either),
            ("new file", FILE, &["-rK", "--inplace"], either),
            ("new file", FILE, &["-rtK"], either),
            (
                "new file",
                FILE,
                &["-rKn"],
                if inside { (0, "", KEPT, OLD) } else { refused },
            ),
            (
                "new file",
                FILE,
                &["-rK", "--delete"],
                if inside {
                    // `real` is not in the source, so it goes, and `sub` with it.
                    (0, "", &["sub/", "sub/n=n"], OLD)
                } else {
                    (23, "unlink(sub/old) failed: ", &["sub@"], OLD)
                },
            ),
            (
                "new file",
                FILE,
                &["-rK", "--insecure-links"],
                if inside {
                    delivered
                } else {
                    (0, "", KEPT, &["n=n", "old=o"])
                },
            ),
            (
                "new directory",
                ("src/sub/d/n", "n"),
                &["-rK"],
                if inside {
                    (0, "", new_dir, OLD)
                } else {
                    (23, "recv_generator: mkdir ", KEPT, OLD)
                },
            ),
            (
                "file over the link",
                ("src/sub", "file"),
                &["-r"],
                (0, "", REPLACED, OLD),
            ),
            (
                "extra link",
                ("src/z", "z"),
                &["-r", "--delete"],
                (0, "", &["z=z"], OLD),
            ),
            (
                "extra link",
                ("src/z", "z"),
                &["-rK", "--delete"],
                (0, "", &["z=z"], OLD),
            ),
        ];
        for (what, source, options, (code, message, dest, outside)) in cases {
            let name = format!("local {}, {what}, {place}", options.join(" "));
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path();
            write_all(dir, &[source, ("outside/old", "o"), ("dest/real/old", "o")]);
            // The junction and the absolute links start at the fixture, a
            // relative one at the directory that holds it.
            let _drive = match link.make(dir, &dir.join("dest").join("sub")) {
                Ok(guard) => guard,
                Err(reason) => {
                    report.not_run(&name, &reason);
                    continue;
                }
            };
            let args: Vec<&str> = options.iter().copied().chain(["src/", "dest/"]).collect();
            let output = client(dir, &args);
            report.check(
                &name,
                &output,
                code,
                message,
                &[
                    ("dest", rows(dest), tree(&dir.join("dest"))),
                    ("outside", rows(outside), tree(&dir.join("outside"))),
                ],
            );
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let name = "local -rl, symlink over the link, inside";
    write_all(dir, &[("src/z", "z"), ("dest/real/old", "o")]);
    let made = std::os::windows::fs::symlink_file("z", dir.join("src").join("sub"))
        .map_err(|error| format!("source symlink: {error}"))
        .and_then(|()| Link::Relative("real").make(dir, &dir.join("dest").join("sub")));
    match made {
        Ok(_) => {
            let output = client(dir, &["-rl", "src/", "dest/"]);
            let target = fs::read_link(dir.join("dest").join("sub"))
                .map_or_else(|error| error.to_string(), |path| path.display().to_string());
            report.check(
                name,
                &output,
                0,
                "",
                &[
                    (
                        "dest",
                        rows(&["real/", "real/old=o", "sub@", "z=z"]),
                        tree(&dir.join("dest")),
                    ),
                    ("target of sub", rows(&["z"]), vec![target]),
                ],
            );
        }
        Err(reason) => report.not_run(name, &reason),
    }
    report.finish(planned);
}

/// A small virtual disk made for one row and mounted at a directory. Whatever
/// the program under test does, it reaches no other volume of the machine.
struct Disk {
    file: PathBuf,
}

impl Disk {
    fn mount(file: PathBuf, at: &Path) -> Result<Self, String> {
        fs::create_dir_all(at).map_err(|error| format!("mount directory: {error}"))?;
        let disk = Self { file };
        diskpart(&format!(
            "create vdisk file=\"{0}\" maximum=32 type=expandable\n\
             select vdisk file=\"{0}\"\nattach vdisk\ncreate partition primary\n\
             format fs=ntfs quick label=rows\nassign mount=\"{1}\"\n",
            disk.file.display(),
            at.display()
        ))?;
        if is_volume_mount(at) {
            Ok(disk)
        } else {
            Err("the disk is not mounted at the directory".to_owned())
        }
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let script = format!(
            "select vdisk file=\"{}\"\ndetach vdisk\n",
            self.file.display()
        );
        if let Err(error) = diskpart(&script) {
            println!("detach: {error}");
        }
    }
}

fn diskpart(script: &str) -> Result<(), String> {
    let file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
    fs::write(file.path(), script).map_err(|error| error.to_string())?;
    let output = Command::new("diskpart")
        .arg("/s")
        .arg(file.path())
        .output()
        .map_err(|error| format!("run diskpart: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "diskpart: {}, {}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    ))
}

fn is_volume_mount(path: &Path) -> bool {
    fs::read_link(path).is_ok_and(|target| {
        target
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(r"\volume{")
    })
}

/// The entries of a mounted volume, without the folder Windows keeps there.
fn volume_tree(root: &Path) -> Vec<String> {
    const SYSTEM: [&str; 2] = ["System Volume Information", "$RECYCLE.BIN"];
    let mut rows = Vec::new();
    for entry in fs::read_dir(root).expect("read volume") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if SYSTEM.contains(&name.as_str()) {
            continue;
        }
        if entry.file_type().expect("type").is_dir() {
            rows.push(format!("{name}/"));
            rows.extend(
                tree(&entry.path())
                    .into_iter()
                    .map(|row| format!("{name}/{row}")),
            );
        } else {
            let content = fs::read(entry.path()).expect("read file");
            rows.push(format!("{name}={}", String::from_utf8_lossy(&content)));
        }
    }
    rows.sort();
    rows
}

/// `dest/sub` is a folder where a volume is mounted. Rows with an expected
/// result were measured with rsync 3.5.2 on Linux, where `sub` was a mounted
/// tmpfs: it is a directory there. Cygwin reports a volume mount point as a
/// directory too (winsup/cygwin/path.cc:2638-2644, release 3.6.12; read, not
/// run). The other rows only record what happens.
#[test]
fn a_mounted_volume_below_the_destination_is_a_directory() {
    const VOLUME: [(&str, &str); 2] = [("old", "o"), ("k/deep", "p")];
    const UNTOUCHED: &[&str] = &["k/", "k/deep=p", "old=o"];
    const WITH_NEW: &[&str] = &["k/", "k/deep=p", "n=n", "old=o"];
    const NEW: (&str, &str) = ("src/sub/n", "n");
    const OTHER: (&str, &str) = ("src/z", "z");
    const FILE: (&str, &str) = ("src/sub", "file");
    type Want<'a> = (i32, &'a str, &'a [&'a str], &'a [&'a str]);
    // Name, source entry, options, then exit code, message, `dest` and the
    // volume afterwards, or nothing for a row that is only recorded.
    let cases: [(&str, (&str, &str), &[&str], Option<Want<'_>>); 10] = [
        (
            "directory",
            NEW,
            &["-r"],
            Some((0, "", &["sub@"], WITH_NEW)),
        ),
        (
            "directory",
            NEW,
            &["-rK"],
            Some((0, "", &["sub@"], WITH_NEW)),
        ),
        (
            "directory",
            NEW,
            &["-rx"],
            Some((0, "", &["sub@"], WITH_NEW)),
        ),
        (
            "directory",
            NEW,
            &["-r", "--inplace"],
            Some((0, "", &["sub@"], WITH_NEW)),
        ),
        (
            "extra entry",
            OTHER,
            &["-rx", "--delete"],
            Some((0, "", &["sub@", "z=z"], UNTOUCHED)),
        ),
        (
            "file in its place",
            FILE,
            &["-r"],
            Some((
                23,
                "could not make way for new regular file: sub",
                &["sub@"],
                UNTOUCHED,
            )),
        ),
        ("directory", NEW, &["-r", "--delete"], None),
        ("extra entry", OTHER, &["-r", "--delete"], None),
        ("extra entry", OTHER, &["-rK", "--delete"], None),
        ("file in its place", FILE, &["-r", "--force"], None),
    ];
    let planned = 14;
    let mut report = Rows::default();
    for (what, source, options, want) in cases {
        let name = format!("local {}, mounted volume, {what}", options.join(" "));
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        let at = dir.join("dest").join("sub");
        write_all(dir, &[source]);
        let _disk = match Disk::mount(dir.join("rows.vhd"), &at) {
            Ok(disk) => disk,
            Err(reason) => {
                report.not_run(&name, &reason);
                continue;
            }
        };
        write_all(&at, &VOLUME);
        let args: Vec<&str> = options.iter().copied().chain(["src/", "dest/"]).collect();
        let output = client(dir, &args);
        let mounted = is_volume_mount(&at);
        let volume = if mounted {
            volume_tree(&at)
        } else {
            vec!["no longer mounted".to_owned()]
        };
        let dest = tree(&dir.join("dest"));
        match want {
            Some((code, message, want_dest, want_volume)) => report.check(
                &name,
                &output,
                code,
                message,
                &[
                    ("dest", rows(want_dest), dest),
                    ("volume", rows(want_volume), volume),
                ],
            ),
            None => report.record(&name, &output, &[("dest", dest), ("volume", volume)]),
        }
    }

    // `mklink /J` writes the same reparse data as a mount, without asking the
    // mount manager: once for the root of the volume, once for a folder in it.
    for inner in [false, true] {
        for option in ["-r", "-rK"] {
            let place = if inner { "a folder in it" } else { "its root" };
            let name = format!("local {option}, junction to a volume name, {place}");
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path();
            let at = dir.join("mnt");
            write_all(dir, &[NEW]);
            fs::create_dir(dir.join("dest")).expect("dest");
            let _disk = match Disk::mount(dir.join("rows.vhd"), &at) {
                Ok(disk) => disk,
                Err(reason) => {
                    report.not_run(&name, &reason);
                    continue;
                }
            };
            write_all(&at, &VOLUME);
            let mut target = fs::read_link(&at).expect("volume name").into_os_string();
            if inner {
                target.push("k");
            }
            let link = dir.join("dest").join("sub");
            let made = Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .expect("run mklink");
            if !made.status.success() || fs::read_dir(&link).is_err() {
                report.not_run(&name, &format!("mklink to {target:?}: {made:?}"));
                continue;
            }
            let listed = Command::new("mountvol").output().expect("run mountvol");
            let listed = String::from_utf8_lossy(&listed.stdout).to_ascii_lowercase();
            let root = dir
                .file_name()
                .expect("name")
                .to_string_lossy()
                .to_ascii_lowercase();
            let known = |leaf: &str| listed.contains(&format!(r"{root}\{leaf}\"));
            let output = client(dir, &[option, "src/", "dest/"]);
            report.record(
                &name,
                &output,
                &[
                    ("dest", tree(&dir.join("dest"))),
                    ("volume", volume_tree(&at)),
                    (
                        "listed by mountvol",
                        vec![
                            format!("real mount: {}", known("mnt")),
                            format!("junction: {}", known(r"dest\sub")),
                        ],
                    ),
                    (
                        "read_link",
                        vec![format!("{:?}", fs::read_link(&link).ok())],
                    ),
                ],
            );
        }
    }
    report.finish(planned);
}

/// Records whether this machine has short names such as `DESTIN~1`, where the
/// fixtures live, and whether one can be set. It only measures.
#[test]
fn short_names_on_this_machine() {
    let temp = tempfile::tempdir().expect("tempdir");
    let long = temp.path().join("destination with a long name");
    fs::create_dir(&long).expect("create");
    write_all(&long, &[("f", "x")]);
    let show = |title: &str, program: &str, args: &[&str]| {
        let output = Command::new(program)
            .args(args)
            .output()
            .expect("run the command");
        println!(
            "== {title}: {:?}\n{}{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let parent = temp.path().display().to_string();
    let path = long.display().to_string();
    let drive = parent.get(..2).expect("drive").to_owned();
    println!("fixtures in {parent}");
    show("fsutil query", "fsutil", &["8dot3name", "query", &drive]);
    show("dir /x", "cmd", &["/D", "/C", "dir", "/X", &parent]);
    show(
        "fsutil setshortname",
        "fsutil",
        &["file", "setshortname", &path, "DESTIN~1"],
    );
    show(
        "dir /x after it",
        "cmd",
        &["/D", "/C", "dir", "/X", &parent],
    );
    let short = temp.path().join("DESTIN~1").join("f");
    println!("== usable: {:?}", fs::read_to_string(short));
}
