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
//! them all.
#![cfg(windows)]

use std::ffi::OsString;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::os::windows::fs::symlink_dir;
use std::path::{Component, Path, Prefix};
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

fn junction(target: &Path, link: &Path) {
    let output = Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run mklink");
    assert!(output.status.success(), "mklink /J: {output:?}");
}

/// A drive letter mapped to a directory, unmapped again on drop.
struct Drive(String);

impl Drive {
    fn map(dir: &Path) -> Self {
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
                return Self(drive);
            }
        }
        panic!("no free drive letter");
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

/// Runs the client in `dir` against a daemon that serves the module `m` for one
/// connection. `@URL` in an argument becomes the address of the daemon.
fn with_daemon(dir: &Path, module: &Path, args: &[&str]) -> Output {
    let conf = dir.join("rsyncd.conf");
    fs::write(
        &conf,
        format!(
            "log file = {}\n[m]\npath = {}\nuse chroot = no\nread only = no\n",
            dir.join("daemon.log").display(),
            module.display()
        ),
    )
    .expect("write config");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let config = daemon::DaemonConfig::builder()
        .disable_default_paths()
        .arguments([
            OsString::from("--config"),
            conf.into_os_string(),
            OsString::from("--port"),
            OsString::from(port.to_string()),
            OsString::from("--once"),
            OsString::from("--no-detach"),
        ])
        .pre_bound_listener(listener)
        .session_executable(OC_RSYNC)
        .build();
    let daemon = std::thread::spawn(move || daemon::run_daemon(config));

    let url = format!("rsync://127.0.0.1:{port}");
    let args: Vec<String> = args.iter().map(|arg| arg.replace("@URL", &url)).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = client(dir, &args);
    // `--once` ends after one connection. A client that stopped before it
    // connected would leave the daemon waiting, so make that connection here.
    drop(TcpStream::connect(("127.0.0.1", port)));
    // The exit of the daemon is not under test; the client reports the errors.
    let _ = daemon.join().expect("daemon thread");
    output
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
    differ: Vec<String>,
}

impl Rows {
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
        self.seen += 1;
        let stderr = String::from_utf8_lossy(&output.stderr);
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

    fn finish(self) {
        assert!(
            self.differ.is_empty(),
            "{} of {} rows differ from rsync 3.5.2:\n{}",
            self.differ.len(),
            self.seen,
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
    /// A junction to this entry; its target is always absolute.
    Junction(&'static str),
    /// A symlink through a mapped drive letter.
    MappedDrive(&'static str),
    /// A symlink through the administrative share.
    Unc(&'static str),
}

impl Link {
    /// Makes the link. The guard keeps a mapped drive for as long as it lives.
    fn make(self, root: &Path, link: &Path) -> Option<Drive> {
        match self {
            Self::Relative(target) => symlink_dir(target, link).expect("relative link"),
            Self::Absolute(target) => symlink_dir(root.join(target), link).expect("absolute link"),
            Self::Junction(target) => junction(&root.join(target), link),
            Self::MappedDrive(target) => {
                let drive = Drive::map(root);
                symlink_dir(format!(r"{}\{target}", drive.0), link).expect("drive link");
                return Some(drive);
            }
            Self::Unc(target) => {
                symlink_dir(unc(&root.join(target)), link).expect("share link");
            }
        }
        None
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
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path();
            write_all(
                dir,
                &[
                    ("src/f", "new"),
                    ("src/n", "n"),
                    ("src/sub/g", "g"),
                    ("real/f", "older"),
                    ("real/keep", "keep"),
                ],
            );
            fs::create_dir(dir.join("stage")).expect("stage");
            let _drive = link.make(dir, &dir.join("dest"));
            let url = format!("@URL/m/{source}");
            let stage = format!("--temp-dir={}", dir.join("stage").display());
            let mut args = vec!["-r"];
            match option {
                "" => {}
                "--temp-dir" => args.push(&stage),
                option => args.push(option),
            }
            args.extend([url.as_str(), dest]);
            let output = with_daemon(dir, &dir.join("src"), &args);
            let beside: Vec<String> = tree(dir)
                .into_iter()
                .filter(|row| row.starts_with("dest") || row.starts_with("stage"))
                .collect();
            report.check(
                &format!("pull -r {option} m/{source} {dest}, {kind}"),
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
    report.finish();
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
    let mut report = Rows::default();
    for (kind, link) in [
        ("relative symlink", Link::Relative("mod")),
        ("absolute symlink", Link::Absolute("mod")),
        ("junction", Link::Junction("mod")),
    ] {
        for option in ["--recursive", "--backup"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path();
            write_all(dir, &PUSH_FIXTURE);
            let _drive = link.make(dir, &dir.join("modlink"));
            let output = with_daemon(
                dir,
                &dir.join("modlink"),
                &["-r", option, "src/", "@URL/m/"],
            );
            let want = ["f=new", "n=n", "real/", "real/f=older", "sub/", "sub/g=g"];
            report.check(
                &format!("push {option}, module path is a link, {kind}"),
                &output,
                0,
                "",
                &[("mod", rows(&want), tree(&dir.join("mod")))],
            );
        }
    }
    report.finish();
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
    let mut report = Rows::default();
    for (name, link, second, dest, delivers) in cases {
        for option in ["--recursive", "--backup"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path();
            write_all(dir, &PUSH_FIXTURE);
            let module = dir.join("mod");
            if let Some(target) = second {
                symlink_dir(target, module.join("l2")).expect("second link");
            }
            let _drive = link.make(dir, &module.join("l"));
            // The link must work, or a refusal would prove nothing.
            fs::read_dir(module.join("l"))
                .unwrap_or_else(|error| panic!("{name}: link does not resolve: {error}"));
            let backup = option == "--backup";
            let to_root = delivers && name == "module root itself";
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
            let url = format!("@URL/m/{dest}");
            let output = with_daemon(dir, &module, &["-r", option, "src/", &url]);
            let refusal = format!(r#"change_dir#1 "{dest}" (in m) failed: "#);
            let (code, message) = if delivers {
                (0, "")
            } else {
                (3, refusal.as_str())
            };
            report.check(
                &format!("push {option} to {dest}, {name}"),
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
    report.finish();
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
    let mut report = Rows::default();
    for (name, link, delivers) in cases {
        for route in ["local", "pull", "push"] {
            for keep in [true, false] {
                let temp = tempfile::tempdir().expect("tempdir");
                let dir = temp.path();
                write_all(
                    dir,
                    &[
                        ("src/sub/f", "new"),
                        ("src/sub/n", "n"),
                        ("src/z", "z"),
                        ("mod/real/f", "older"),
                        ("mod2/f", "outside"),
                        ("outside/f", "outside"),
                    ],
                );
                let module = dir.join("mod");
                let _drive = link.make(dir, &module.join("sub"));
                fs::read_dir(module.join("sub"))
                    .unwrap_or_else(|error| panic!("{name}: link does not resolve: {error}"));
                let option = if keep { "-rK" } else { "-r" };
                let output = match route {
                    "local" => client(dir, &[option, "src/", "mod/"]),
                    "pull" => with_daemon(dir, &dir.join("src"), &[option, "@URL/m/", "mod/"]),
                    _ => with_daemon(dir, &module, &[option, "src/", "@URL/m/"]),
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
                    &format!("{route} {option}, {name}"),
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
    report.finish();
}
