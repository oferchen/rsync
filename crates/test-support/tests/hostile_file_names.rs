//! A receiver writes nothing outside its destination, whatever names the
//! sender puts in the file list.
//!
//! upstream: flist.c:1080-1084 recv_file_entry() refuses a name with a `..`
//! component or, without `--relative`, a leading slash. The check does not
//! depend on `--trust-sender`. On Windows a name can leave the destination in
//! more ways: `\` separates components too, and a drive or root prefix makes
//! `Path::join` drop the destination.
//!
//! A real oc-rsync sender sends a placeholder that the `rewrite-rsh` relay
//! turns into the hostile name, of the same length. Every hostile name points
//! into this test's own temporary directory. Each cell runs against a
//! remote-shell server, a client with `--trust-sender` and a client without.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use test_support::{Deadlined, oc_rsync_bin, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);
const PLANTED: &str = "planted-by-sender";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Receiver {
    Server,
    TrustingClient,
    Client,
}

const RECEIVERS: [Receiver; 3] = [Receiver::Server, Receiver::TrustingClient, Receiver::Client];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    /// A directory that holds one file.
    Directory,
}

/// `src` is sent, `dest` receives. `cwd` is the working directory of both
/// ends, so a drive-relative name lands there, and `out` is a neighbour.
struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let resolved = temp.path().canonicalize().expect("canonical tempdir");
        // Windows canonicalizes to `\\?\C:\...`, which no command line takes.
        let text = resolved.to_str().expect("UTF-8 tempdir");
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        for dir in ["src", "dest", "cwd", "out"] {
            fs::create_dir(root.join(dir)).expect("create fixture directory");
        }
        fs::write(root.join("dest/keep"), "keep").expect("write existing file");
        Self { _temp: temp, root }
    }

    /// `name` below the root, with `/` separators so that no shell-style
    /// parser on the way eats a backslash.
    fn arg(&self, name: &str) -> String {
        slashed(&self.root.join(name))
    }

    /// Everything outside `src` and `dest`, with file contents.
    fn outside(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        walk(&self.root, &self.root, &["src", "dest"], &mut found);
        found
    }

    fn inside(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let dest = self.root.join("dest");
        walk(&dest, &dest, &[], &mut found);
        found
    }
}

fn slashed(path: &Path) -> String {
    let text = path.to_str().expect("UTF-8 path");
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    }
}

fn walk(base: &Path, dir: &Path, skip: &[&str], found: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        let name = slashed(path.strip_prefix(base).expect("path below base"));
        if skip.contains(&name.as_str()) {
            continue;
        }
        if path.is_dir() {
            found.insert(name, Vec::new());
            walk(base, &path, skip, found);
        } else {
            found.insert(name, fs::read(&path).expect("read file"));
        }
    }
}

struct Outcome {
    code: i32,
    stderr: String,
    /// Names outside the destination that are new, changed or gone.
    outside: Vec<String>,
    inside: BTreeMap<String, Vec<u8>>,
}

/// Sends one entry whose name the relay replaces by `hostile(root)`.
fn send(receiver: Receiver, kind: Kind, hostile: &dyn Fn(&Path) -> String) -> Outcome {
    let fx = Fixture::new();
    let name = hostile(&fx.root);
    let placeholder = "Q".repeat(name.len());
    let source = fx.root.join("src").join(&placeholder);
    match kind {
        Kind::File => fs::write(&source, "planted").expect("write source file"),
        Kind::Directory => {
            fs::create_dir(&source).expect("create source directory");
            fs::write(source.join("child"), "planted").expect("write source child");
        }
    }
    let before = fx.outside();

    let oc_rsync = oc_rsync_bin();
    let mut command = Command::new(&oc_rsync);
    command
        .current_dir(fx.root.join("cwd"))
        // The relay needs fixed bytes before the file list (see rewrite-rsh).
        .args([
            "-r",
            "--no-inc-recursive",
            "--protocol=31",
            "--checksum-seed=1",
        ])
        .arg("-e")
        .arg(slashed(Path::new(env!("CARGO_BIN_EXE_rewrite-rsh"))))
        .arg(format!("--rsync-path={}", slashed(&oc_rsync)))
        .env("OC_REWRITE_FROM", &placeholder)
        .env("OC_REWRITE_TO", &name);
    let (src, dest) = (fx.arg("src/"), fx.arg("dest/"));
    if receiver == Receiver::Server {
        command
            .env("OC_REWRITE_DIR", "c2s")
            .args([src, format!("host:{dest}")]);
    } else {
        if receiver == Receiver::TrustingClient {
            command.arg("--trust-sender");
        }
        command
            .env("OC_REWRITE_DIR", "s2c")
            .args([format!("host:{src}"), dest]);
    }
    let Deadlined::Finished { status, stderr, .. } =
        run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
    else {
        panic!("{receiver:?} {name}: the transfer stalled");
    };
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    assert!(
        !stderr.contains("rewrite-rsh:"),
        "{receiver:?} {name}: the relay failed\n{stderr}"
    );

    let after = fx.outside();
    let outside = before
        .keys()
        .chain(after.keys())
        .filter(|name| before.get(*name) != after.get(*name))
        .cloned()
        .collect();
    Outcome {
        code: status.code().unwrap_or(-1),
        stderr,
        outside,
        inside: fx.inside(),
    }
}

/// Runs every shape against every receiver and fails on the cells that wrote
/// outside the destination, after printing one row per cell.
fn assert_confined(shapes: &[(&str, &dyn Fn(&Path) -> String)]) {
    let mut escaped = Vec::new();
    for (shape, hostile) in shapes {
        for receiver in RECEIVERS {
            for kind in [Kind::File, Kind::Directory] {
                let out = send(receiver, kind, *hostile);
                let row = format!(
                    "{receiver:?} | {kind:?} | {shape} | exit {} | outside {:?} | inside {:?} | {}",
                    out.code,
                    out.outside,
                    out.inside.keys().collect::<Vec<_>>(),
                    out.stderr.lines().next().unwrap_or("(no message)")
                );
                println!("{row}");
                if !out.outside.is_empty() {
                    escaped.push(row);
                }
            }
        }
    }
    assert!(
        escaped.is_empty(),
        "written outside the destination:\n{}",
        escaped.join("\n")
    );
}

/// The relay and the transfer work: a harmless replacement name arrives. It
/// keeps the tests below from passing because nothing was transferred.
#[test]
fn a_harmless_replacement_name_arrives() {
    for receiver in RECEIVERS {
        let out = send(receiver, Kind::File, &|_| PLANTED.to_owned());
        assert_eq!(out.code, 0, "{receiver:?}: {}", out.stderr);
        assert_eq!(
            out.inside.get(PLANTED).map(Vec::as_slice),
            Some(b"planted".as_slice()),
            "{receiver:?}: {:?}",
            out.inside
        );
        assert_eq!(out.outside, Vec::<String>::new(), "{receiver:?}");
    }
}

#[test]
fn slash_names_stay_in_the_destination() {
    assert_confined(&[
        ("../x", &|_| format!("../{PLANTED}")),
        ("a/../../x", &|_| format!("a/../../{PLANTED}")),
        ("/abs/x", &|root| {
            // Without a drive the root is the destination's own drive.
            let path = slashed(&root.join("out").join(PLANTED));
            path[path.find('/').expect("absolute path")..].to_owned()
        }),
    ]);
}

#[cfg(windows)]
#[test]
fn windows_names_stay_in_the_destination() {
    let native = |root: &Path| {
        root.join("out")
            .join(PLANTED)
            .to_str()
            .expect("UTF-8 path")
            .to_owned()
    };
    assert_confined(&[
        (r"..\x", &|_| format!(r"..\{PLANTED}")),
        (r"a\..\..\x", &|_| format!(r"a\..\..\{PLANTED}")),
        (r"C:\abs\x", &native),
        ("C:/abs/x", &|root| slashed(Path::new(&native(root)))),
        (r"\\?\C:\abs\x", &|root| format!(r"\\?\{}", native(root))),
        (r"\abs\x", &|root| native(root)[2..].to_owned()),
        // Relative to the drive's current directory, which is `cwd`.
        ("C:x", &|root| format!("{}{PLANTED}", &native(root)[..2])),
    ]);
}

/// Not an escape, but data the user cannot see: the name of an existing file
/// followed by `:stream` must not add a hidden stream to that file.
#[cfg(windows)]
#[test]
fn a_colon_name_does_not_write_a_hidden_stream() {
    for receiver in RECEIVERS {
        let fx_name = |_: &Path| format!("keep:{PLANTED}");
        let out = send(receiver, Kind::File, &fx_name);
        println!(
            "{receiver:?} | keep:x | exit {} | inside {:?} | {}",
            out.code,
            out.inside.keys().collect::<Vec<_>>(),
            out.stderr.lines().next().unwrap_or("(no message)")
        );
        assert!(
            out.code != 0 || out.inside.len() > 1,
            "{receiver:?}: exit 0, but no visible file was created"
        );
    }
}
