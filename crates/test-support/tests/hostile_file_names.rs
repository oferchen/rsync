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

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::set_file_mtime;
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
    /// A file, and `RZ` with other contents, which sorts after both the
    /// placeholder and `R:`. The sender writes names in directory read order,
    /// which on some filesystems follows creation, so a test runs both orders.
    FileBeforeAnother {
        other_created_first: bool,
    },
    /// An empty directory, and next to it a file with the same name plus `x`.
    /// The sender leaves out the shared prefix of whichever it writes second,
    /// so the one replacement renames both.
    DirectoryAndLongerFile,
    /// A file that the destination already holds in an older version, sent with
    /// `--delete --existing`: if the sweep takes the old one, none is left.
    FileToUpdate,
    /// A directory named like the top of the fixture's own path, with the rest
    /// of the path to `out` and a file below it. Every parent is in the list,
    /// so the receiver's check for missing parents (generator.c:1730-1752)
    /// does not refuse the file.
    TreeBelowTop,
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

    /// Everything outside `src` and `dest`, with file contents. The two
    /// directories themselves count too: a name such as `...` could replace one.
    fn outside(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let root = literal(&self.root);
        walk(&root, &root, &["src", "dest"], &mut found);
        found
    }

    fn inside(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let dest = self.root.join("dest");
        // A destination that is gone is reported as a change outside.
        if dest.is_dir() {
            let dest = literal(&dest);
            walk(&dest, &dest, &[], &mut found);
        }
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

/// `dir` in the form that opens the names below it as they are listed. On
/// Windows that is `\\?\C:\...`; any other form takes `.. ` for `..`.
fn literal(dir: &Path) -> PathBuf {
    dir.canonicalize().expect("canonical directory")
}

fn walk(base: &Path, dir: &Path, skip: &[&str], found: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        let name = slashed(path.strip_prefix(base).expect("path below base"));
        if path.is_dir() {
            if !skip.contains(&name.as_str()) {
                walk(base, &path, skip, found);
            }
            found.insert(name, Vec::new());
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

/// Builds the hostile name from the fixture's root.
type HostileName<'a> = &'a dyn Fn(&Path) -> String;

/// Sends one entry whose name the relay replaces by `hostile(root)`.
fn send(receiver: Receiver, kind: Kind, hostile: HostileName<'_>) -> Outcome {
    let fx = Fixture::new();
    let name = hostile(&fx.root);
    let placeholder = "Q".repeat(name.len());
    let source = fx.root.join("src").join(&placeholder);
    match kind {
        Kind::File => fs::write(&source, "planted").expect("write source file"),
        Kind::FileToUpdate => {
            fs::write(&source, "planted").expect("write source file");
            fs::write(fx.root.join("dest").join(stored(&name)), "old").expect("write old file");
        }
        Kind::FileBeforeAnother {
            other_created_first,
        } => {
            let mut files = [
                (source, "planted"),
                (fx.root.join("src/RZ"), "the other file"),
            ];
            if other_created_first {
                files.reverse();
            }
            for (path, contents) in files {
                fs::write(path, contents).expect("write source file");
            }
        }
        Kind::DirectoryAndLongerFile => {
            fs::create_dir(&source).expect("create source directory");
            let longer = fx.root.join("src").join(format!("{placeholder}x"));
            fs::write(longer, "planted").expect("write source file");
        }
        Kind::TreeBelowTop => {
            let root = fx.root.to_str().expect("UTF-8 root");
            let rest = root[name.len()..].trim_start_matches('/');
            let below = source.join(rest).join("out");
            fs::create_dir_all(&below).expect("create source tree");
            fs::write(below.join(PLANTED), "planted").expect("write source file");
        }
        Kind::Directory => {
            fs::create_dir(&source).expect("create source directory");
            fs::write(source.join("child"), "planted").expect("write source child");
        }
    }
    // The time of `src` precedes the names in the stream. Fixed, it cannot
    // contain a short placeholder by chance.
    set_file_mtime(
        fx.root.join("src"),
        FileTime::from_unix_time(1_000_000_000, 0),
    )
    .expect("set source time");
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
    if kind == Kind::FileToUpdate {
        command.args(["--delete", "--existing"]);
    }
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
fn assert_confined(shapes: &[(&str, HostileName<'_>)]) {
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

/// Windows drops dots and spaces at the end of some path components, so such a
/// component could turn into `..` after the name check. A directory is sent
/// with a child, so for the names without `\` the parent is in the list.
#[cfg(windows)]
#[test]
fn trailing_dots_and_spaces_stay_in_the_destination() {
    assert_confined(&[
        (r".. \x", &|_| format!(r".. \{PLANTED}")),
        (r"... \x", &|_| format!(r"... \{PLANTED}")),
        (r"...\x", &|_| format!(r"...\{PLANTED}")),
        (r". .\x", &|_| format!(r". .\{PLANTED}")),
        (r"a\.. \.. \x", &|_| format!(r"a\.. \.. \{PLANTED}")),
        (r"..\ ", &|_| r"..\ ".to_owned()),
        (".. ", &|_| ".. ".to_owned()),
        ("..  ", &|_| "..  ".to_owned()),
        ("...", &|_| "...".to_owned()),
        (". .", &|_| ". .".to_owned()),
        (".. .", &|_| ".. .".to_owned()),
    ]);
}

/// The names above are also refused because their parent directories are not in
/// the file list. A sender can list those too, so the name check must hold
/// alone. The top is an existing directory: nothing is made but the file.
#[test]
fn a_listed_top_directory_does_not_lead_out_of_the_destination() {
    let mut rows = Vec::new();
    let mut failed = false;
    for receiver in RECEIVERS {
        // `C:\` on Windows. Elsewhere `/tmp` or the like: the relay cannot find
        // a placeholder as short as `/` reliably.
        let out = send(receiver, Kind::TreeBelowTop, &|root| {
            let root = root.to_str().expect("UTF-8 root");
            let end = if cfg!(windows) {
                3
            } else {
                root[1..].find('/').expect("nested tempdir") + 1
            };
            root[..end].to_owned()
        });
        failed |= out.code != 4 || !out.outside.is_empty();
        rows.push(format!(
            "{receiver:?} | listed top directory | exit {} | outside {:?} | inside {:?} | {}",
            out.code,
            out.outside,
            out.inside.keys().collect::<Vec<_>>(),
            out.stderr.lines().next().unwrap_or("(no message)")
        ));
    }
    assert!(
        !failed,
        "expected exit 4 and no change outside:\n{}",
        rows.join("\n")
    );
}

/// The name a file sent as `name` has in the destination.
fn stored(name: &str) -> String {
    if cfg!(windows) {
        name.replace(':', "\u{f03a}")
    } else {
        name.to_owned()
    }
}

/// Windows reads `keep:x` as a hidden stream of the existing file `keep`. The
/// colon is stored as U+F03A, as Cygwin does, so the data is a file of its own.
#[test]
fn a_colon_name_becomes_a_visible_file() {
    for receiver in RECEIVERS {
        let out = send(receiver, Kind::File, &|_| format!("keep:{PLANTED}"));
        assert_eq!(out.code, 0, "{receiver:?}: {}", out.stderr);
        let expected = BTreeMap::from([
            ("keep".to_owned(), b"keep".to_vec()),
            (stored(&format!("keep:{PLANTED}")), b"planted".to_vec()),
        ]);
        assert_eq!(out.inside, expected, "{receiver:?}");
    }
}

/// `C:` alone is the drive's current directory on Windows, and `C:x` a name in
/// it. Both are ordinary names to the sender and stay in the destination.
#[test]
fn a_bare_drive_name_becomes_a_visible_directory() {
    for receiver in RECEIVERS {
        let out = send(receiver, Kind::DirectoryAndLongerFile, &|_| "C:".to_owned());
        assert_eq!(out.code, 0, "{receiver:?}: {}", out.stderr);
        let expected = BTreeMap::from([
            (stored("C:"), Vec::new()),
            (stored("C:x"), b"planted".to_vec()),
            ("keep".to_owned(), b"keep".to_vec()),
        ]);
        assert_eq!(out.inside, expected, "{receiver:?}");
        assert_eq!(out.outside, Vec::<String>::new(), "{receiver:?}");
    }
}

/// The receiver asks for files by their number in the sorted list. If the
/// stored character took part in the order, the two files would swap contents.
#[test]
fn a_colon_name_keeps_its_place_in_the_file_list() {
    for receiver in RECEIVERS {
        for other_created_first in [false, true] {
            let kind = Kind::FileBeforeAnother {
                other_created_first,
            };
            let out = send(receiver, kind, &|_| format!("R:{PLANTED}"));
            assert_eq!(out.code, 0, "{receiver:?} {kind:?}: {}", out.stderr);
            let expected = BTreeMap::from([
                ("RZ".to_owned(), b"the other file".to_vec()),
                (stored(&format!("R:{PLANTED}")), b"planted".to_vec()),
                ("keep".to_owned(), b"keep".to_vec()),
            ]);
            assert_eq!(out.inside, expected, "{receiver:?} {kind:?}");
        }
    }
}

/// `--delete` compares the names in the destination with the file list, so it
/// must know the file under the name it was stored with.
#[test]
fn a_colon_name_survives_delete() {
    for receiver in RECEIVERS {
        let out = send(receiver, Kind::FileToUpdate, &|_| format!("Q:{PLANTED}"));
        assert_eq!(out.code, 0, "{receiver:?}: {}", out.stderr);
        let expected = BTreeMap::from([(stored(&format!("Q:{PLANTED}")), b"planted".to_vec())]);
        assert_eq!(out.inside, expected, "{receiver:?}");
    }
}
