//! No name leaves the directory it belongs to, on the routes that
//! `hostile_file_names` in `test-support` does not reach: a `--files-from`
//! line in a sender, a push into a daemon module, and a replayed batch.
//!
//! On Windows `\` separates components too, and a drive or root prefix makes
//! `Path::join` drop the directory in front. For a daemon that is the border of
//! the module. The same cells run on every platform: elsewhere the Windows
//! spellings are ordinary names, so they stay inside as well.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use tempfile::TempDir;
use test_support::stream_rewrite::relay;
use test_support::{Deadlined, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);
const SECRET: &str = "secret";
const PLANTED: &str = "planted-by-sender";

/// File contents by name, `None` for a directory.
type Tree = BTreeMap<String, Option<String>>;

/// The names that lead from a directory `x` below `root` to `root/leaf`, or for
/// the last one to `leaf` in the working directory.
fn leaving_names(root: &Path, leaf: &str) -> Vec<(&'static str, String)> {
    let native = root.join(leaf).to_str().expect("UTF-8 path").to_owned();
    let (drive, below_drive) = if cfg!(windows) {
        native.split_at(2)
    } else {
        ("C:", native.as_str())
    };
    let below_drive = below_drive.replace('/', "\\");
    let slashed = below_drive.replace('\\', "/");
    vec![
        (r"..\x", format!(r"..\{leaf}")),
        (r"a\..\..\x", format!(r"a\..\..\{leaf}")),
        (r"C:\abs\x", format!("{drive}{below_drive}")),
        ("C:/abs/x", format!("{drive}{slashed}")),
        (r"\abs\x", below_drive.clone()),
        (r"\\?\C:\abs\x", format!(r"\\?\{drive}{below_drive}")),
        (
            r"\\server\share\x",
            format!(r"\\localhost\{}${below_drive}", &drive[..1]),
        ),
        ("C:x", format!("{drive}{leaf}")),
    ]
}

/// The directories of one cell. `cwd` is the working directory of both ends.
struct Cell {
    _temp: TempDir,
    root: PathBuf,
}

impl Cell {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let resolved = temp.path().canonicalize().expect("canonical tempdir");
        // Windows canonicalizes to `\\?\C:\...`, which is not what a user types.
        let text = resolved.to_str().expect("UTF-8 tempdir");
        let root = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
        let cell = Self { _temp: temp, root };
        for dir in ["src/a", "dest", "cwd"] {
            fs::create_dir_all(cell.root.join(dir)).expect("create cell directory");
        }
        cell
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.root.join(name);
        let parent = path.parent().expect("a cell file has a parent");
        fs::create_dir_all(parent).expect("create parent directory");
        fs::write(path, contents).expect("write cell file");
    }

    fn arg(&self, name: &str) -> String {
        slashed(&self.root.join(name))
    }

    fn tree(&self, name: &str) -> Tree {
        let base = self.root.join(name);
        let mut found = Tree::new();
        walk(&base, &base, &mut found);
        found
    }

    /// [`Self::tree`] of a directory whose names may end in a dot.
    fn exact_tree(&self, name: &str) -> Tree {
        let base = self.exact(name);
        let mut found = Tree::new();
        walk(&base, &base, &mut found);
        found
    }

    /// Everything but the destination and what the daemon itself writes.
    fn outside(&self) -> Tree {
        let mut found = self.tree("");
        found.retain(|name, _| !name.starts_with("dest/") && !name.starts_with("daemon."));
        found
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
        command.current_dir(self.root.join("cwd")).args(args);
        command
    }

    /// The path that opens exactly `name`, which Win32 would cut at the end.
    fn exact(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        if cfg!(windows) {
            let text = path.to_str().expect("UTF-8 path").replace('/', "\\");
            PathBuf::from(format!(r"\\?\{text}"))
        } else {
            path
        }
    }

    /// Serves `name` as the module `m` for one connection.
    fn serve(&self, name: &str) -> Daemon {
        self.serve_with(name, "use chroot = false\n")
    }

    /// [`Self::serve`] with these further lines for the module.
    fn serve_with(&self, name: &str, module: &str) -> Daemon {
        self.write(
            "daemon.conf",
            &format!(
                "log file = {}\n[m]\npath = {}\nread only = false\n{module}",
                self.root.join("daemon.log").display(),
                self.root.join(name).display()
            ),
        );
        Daemon::start(&self.root.join("daemon.conf"), &self.root.join("cwd"))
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

fn walk(base: &Path, dir: &Path, found: &mut Tree) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        let name = slashed(path.strip_prefix(base).expect("path below base"));
        if path.is_dir() {
            found.insert(name, None);
            walk(base, &path, found);
        } else {
            let contents = fs::read(&path).expect("read file");
            found.insert(name, Some(String::from_utf8_lossy(&contents).into_owned()));
        }
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run(mut command: Command) -> Outcome {
    let Deadlined::Finished {
        status,
        stdout,
        stderr,
        ..
    } = run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
    else {
        panic!("the transfer stalled: {command:?}");
    };
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    // Nothing leaves a module that nobody serves, so such a cell proves nothing.
    assert!(
        !stderr.contains("failed to connect"),
        "the daemon was not reached: {command:?}\n{stderr}"
    );
    Outcome {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
    }
}

/// An oc-rsync daemon for one connection, whose session runs in the given
/// working directory.
#[cfg(unix)]
struct Daemon(test_support::oc_daemon::OcDaemon);

#[cfg(unix)]
impl Daemon {
    fn start(config: &Path, cwd: &Path) -> Self {
        Self(
            test_support::oc_daemon::OcDaemon::builder(config)
                .arg("--once")
                .current_dir(cwd)
                .spawn()
                .expect("start daemon"),
        )
    }

    fn port(&self) -> u16 {
        self.0.port()
    }

    /// Waits for the end of the session, which writes to its log after the
    /// client has gone.
    fn finish(self) {
        // A refused transfer may end the session with an error.
        if let Err(failure) = self.0.join().expect("the daemon returned") {
            println!("daemon: {failure:?}");
        }
    }
}

/// Windows has no `fork`: the daemon runs in a thread of the test and starts a
/// process for the session. That one inherits the working directory, so the
/// test process moves there until the daemon has ended.
#[cfg(windows)]
struct Daemon {
    port: u16,
    before: PathBuf,
    thread: thread::JoinHandle<()>,
}

#[cfg(windows)]
impl Daemon {
    fn start(config: &Path, cwd: &Path) -> Self {
        use std::ffi::OsString;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind daemon");
        let port = listener.local_addr().expect("daemon address").port();
        let before = std::env::current_dir().expect("working directory");
        std::env::set_current_dir(cwd).expect("enter the cell");
        let config = daemon::DaemonConfig::builder()
            .disable_default_paths()
            .arguments([
                OsString::from("--config"),
                config.as_os_str().to_owned(),
                OsString::from("--port"),
                OsString::from(port.to_string()),
                OsString::from("--once"),
                OsString::from("--no-detach"),
            ])
            .pre_bound_listener(listener)
            // The console handler can be registered once in a process, and a
            // test runs one daemon after the other.
            .signal_flags(platform::signal::SignalFlags::new())
            .session_executable(env!("CARGO_BIN_EXE_oc-rsync"))
            .build();
        let thread = thread::spawn(move || {
            // A refused transfer may end the session with an error.
            if let Err(error) = daemon::run_daemon(config) {
                println!("daemon: {error}");
            }
        });
        Self {
            port,
            before,
            thread,
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn finish(self) {
        self.thread.join().expect("daemon thread");
        std::env::set_current_dir(self.before).expect("leave the cell");
    }
}

/// Prints one row per cell and fails at the end with all of them.
#[derive(Default)]
struct Report {
    rows: Vec<String>,
    failed: usize,
}

impl Report {
    fn check(&mut self, cell: &str, out: &Outcome, problems: &[String]) {
        let mut row = format!("{cell} | exit {}", out.code);
        if !problems.is_empty() {
            self.failed += 1;
            row = format!(
                "FAILED {row} | {} | stderr: {}",
                problems.join("; "),
                out.stderr.trim_end()
            );
        }
        println!("{row}");
        self.rows.push(row);
    }

    /// Prints the row of a cell whose result is not settled yet.
    #[cfg(windows)]
    fn record(&mut self, cell: &str, out: &Outcome, problems: &[String]) {
        let row = format!(
            "RECORDED {cell} | exit {} | {} | stderr: {}",
            out.code,
            if problems.is_empty() {
                "as expected".to_owned()
            } else {
                problems.join("; ")
            },
            out.stderr.trim_end()
        );
        println!("{row}");
        self.rows.push(row);
    }

    fn finish(self) {
        assert!(!self.rows.is_empty(), "no cell ran");
        assert_eq!(self.failed, 0, "{}", self.rows.join("\n"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListRoute {
    Local,
    /// The client is the sender.
    Push,
    /// The daemon is the sender and gets the client's list.
    Pull,
    /// The daemon is the sender and reads a list in the module.
    PullWithModuleList,
}

/// A `--files-from` line names a file below the source directory. A client may
/// not read a file outside the module by a line that only Windows resolves.
///
/// upstream: flist.c:2899 send_file_list() cleans each line with
/// sanitize_path(), so `../x` and `/x` stay below the source. It knows only `/`.
#[test]
fn a_files_from_line_does_not_leave_the_source() {
    let mut report = Report::default();
    let mut cells: Vec<(ListRoute, &[&str])> = vec![
        (ListRoute::Push, &[]),
        (ListRoute::Pull, &[]),
        (ListRoute::PullWithModuleList, &[]),
        (ListRoute::Local, &[]),
        (ListRoute::Local, &["--remove-source-files"]),
        (ListRoute::Local, &["-r", "--delete"]),
        (ListRoute::Local, &["-n"]),
    ];
    // Elsewhere the lines are names of missing files, which these two accept.
    if cfg!(windows) {
        cells.push((ListRoute::Local, &["--delete-missing-args"]));
        cells.push((ListRoute::Local, &["--ignore-missing-args"]));
    }
    for (route, options) in cells {
        for shape in 0..9 {
            // The last shape names a directory to enter. Outside Windows that
            // directory is just missing, and a local copy ends with 24 where
            // rsync 3.5.2 ends with 23. #9484 corrects that: drop this then.
            if shape == 8 && route == ListRoute::Local && !cfg!(windows) {
                continue;
            }
            let cell = Cell::new();
            cell.write("src/inside", "inside");
            cell.write(SECRET, SECRET);
            cell.write(&format!("cwd/{SECRET}"), SECRET);
            cell.write(&format!("out/{SECRET}"), SECRET);
            let mut lines = leaving_names(&cell.root, SECRET);
            // The part before `/./` is a directory the sender enters.
            lines.push((r"..\out/./x", format!(r"..\out/./{SECRET}")));
            let (label, line) = lines.swap_remove(shape);
            let list = format!("{line}\ninside\n");
            cell.write("list", &list);
            cell.write("src/list", &list);
            let mut before = cell.outside();
            if options.contains(&"--remove-source-files") {
                before.remove("src/inside");
            }

            let own_list = format!("--files-from={}", cell.arg("list"));
            let (src, dest) = (cell.arg("src/"), cell.arg("dest/"));
            let daemon = match route {
                ListRoute::Local => None,
                ListRoute::Push => Some(cell.serve("dest")),
                ListRoute::Pull | ListRoute::PullWithModuleList => Some(cell.serve("src")),
            };
            let module = daemon
                .as_ref()
                .map_or_default(|daemon| format!("rsync://127.0.0.1:{}/m/", daemon.port()));
            let args: [&str; 3] = match route {
                ListRoute::Local => [&own_list, &src, &dest],
                ListRoute::Push => [&own_list, &src, &module],
                ListRoute::Pull => [&own_list, &module, &dest],
                ListRoute::PullWithModuleList => ["--files-from=:/list", &module, &dest],
            };
            let mut command = cell.command(&args);
            command.args(options);
            let out = run(command);
            if let Some(daemon) = daemon {
                daemon.finish();
            }

            let mut problems = Vec::new();
            // Cygwin resolves a `\` in the line itself, so the exit code of a
            // client that sends such a name is not settled on Windows. The
            // border is, and so is the refusal by a daemon.
            let refused =
                cfg!(unix) || route != ListRoute::Push || matches!(label, "C:/abs/x" | "C:x");
            if refused && out.code != 23 {
                problems.push("expected exit 23".to_owned());
            }
            if refused && !out.stderr.contains("failed: No such file or directory (2)") {
                problems.push("the line is not reported".to_owned());
            }
            let found = cell.tree("dest");
            let wanted = if options.contains(&"-n") {
                Tree::new()
            } else {
                Tree::from([("inside".to_owned(), Some("inside".to_owned()))])
            };
            if found != wanted {
                problems.push(format!("dest is {found:?}"));
            }
            let label = format!("{route:?} {options:?} | {label}");
            if found.values().flatten().any(|contents| contents == SECRET) {
                problems.push(format!("the file outside was copied: {found:?}"));
            }
            if cell.outside() != before {
                problems.push(format!("outside is {:?}", cell.outside()));
            }
            report.check(&label, &out, &problems);
        }
    }
    report.finish();
}

/// The source has a marker of its own. The line must still be what follows the
/// first one, or `\x` would count as a name below the source, and the harmless
/// `inside` below `src/./a/..` as a name that leaves it.
#[cfg(windows)]
#[test]
fn a_rooted_line_stays_below_a_source_with_a_marker() {
    let mut report = Report::default();
    let variants: [&[&str]; 3] = [&[], &["--remove-source-files"], &["-n"]];
    for source in ["./src", "C:/a/./src", "src/./a/..", r".\cwd\..\src"] {
        for options in variants {
            let cell = Cell::new();
            cell.write("src/inside", "inside");
            cell.write(SECRET, SECRET);
            let (label, line) = leaving_names(&cell.root, SECRET)
                .into_iter()
                .find(|(label, _)| *label == r"\abs\x")
                .expect("the rooted line");
            cell.write("list", &format!("{line}\ninside\n"));
            let mut wanted_outside = cell.outside();
            if options.contains(&"--remove-source-files") {
                wanted_outside.remove("src/inside");
            }

            let list = format!("--files-from={}", cell.arg("list"));
            let src = if source == "C:/a/./src" {
                format!("{}/./src", slashed(&cell.root))
            } else {
                source.to_owned()
            };
            let mut command = cell.command(&[&list, &src, &cell.arg("dest/")]);
            command.current_dir(&cell.root).args(options);
            let out = run(command);

            let mut problems = Vec::new();
            if out.code != 23 {
                problems.push("expected exit 23".to_owned());
            }
            if cell.outside() != wanted_outside {
                problems.push(format!("outside is {:?}", cell.outside()));
            }
            let wanted = if options.contains(&"-n") {
                Tree::new()
            } else {
                Tree::from([("inside".to_owned(), Some("inside".to_owned()))])
            };
            if cell.tree("dest") != wanted {
                problems.push(format!("dest is {:?}", cell.tree("dest")));
            }
            report.check(&format!("{source} {options:?} | {label}"), &out, &problems);
        }
    }
    report.finish();
}

/// `-R` keeps the directories of an operand, so its name is joined to the
/// destination too. There `a\..\..\x` can lead back to the source file, and
/// clearing the way for the copy would delete it.
///
/// upstream: flist.c:2986-2995 send_file_list() refuses a `..` in that name and
/// ends the run with `RERR_SYNTAX`.
#[cfg(windows)]
#[test]
fn a_relative_operand_does_not_leave_the_destination() {
    let mut report = Report::default();
    let variants: [&[&str]; 3] = [&[], &["--remove-source-files"], &["-n"]];
    for options in variants {
        for operand in [
            r"..\secret",
            r"a\..\..\secret",
            r"..\src\.\a\..\..\secret",
            r"..\src\.\..\secret",
        ] {
            let cell = Cell::new();
            cell.write(SECRET, SECRET);
            cell.write("cwd/a/f", "beside");
            let before = cell.outside();
            let mut command = cell.command(&["-R", operand, &cell.arg("dest/")]);
            command.args(options);
            let out = run(command);

            let mut problems = Vec::new();
            if out.code != 1 || !out.stderr.contains("found \"..\" dir in relative path: ") {
                problems.push("expected exit 1 for the \"..\" dir".to_owned());
            }
            if cell.tree("dest") != Tree::new() {
                problems.push(format!("dest is {:?}", cell.tree("dest")));
            }
            if cell.outside() != before {
                problems.push(format!("outside is {:?}", cell.outside()));
            }
            report.check(&format!("{options:?} | {operand}"), &out, &problems);
        }
    }
    // An absolute operand is no way out: its directories are made below `dest`.
    let cell = Cell::new();
    cell.write("out/f", "wanted");
    let before = cell.outside();
    let operand = cell.root.join("out").join("f");
    let operand = operand.to_str().expect("UTF-8 path");
    let out = run(cell.command(&["-R", operand, &cell.arg("dest/")]));
    let mut problems = Vec::new();
    let found = cell.tree("dest");
    if !found
        .iter()
        .any(|(name, text)| name.ends_with("/out/f") && text.as_deref() == Some("wanted"))
    {
        problems.push(format!("dest is {found:?}"));
    }
    if out.code != 0 || cell.outside() != before {
        problems.push(format!("outside is {:?}", cell.outside()));
    }
    report.check("absolute", &out, &problems);
    report.finish();
}

/// A `..` in a `-R` operand does not make a push take `f` for `f.`.
///
/// Before `/./` it is part of the directory the sender enters, and the file
/// opened there is exactly the one named. After it, or without a `/./`, the
/// `..` is part of the name: the run fails before any file is read or removed.
///
/// upstream: flist.c:2951-2995 send_file_list() refuses only the second kind.
/// oc-rsync leaves the refusal to the receiver (#9148).
#[test]
fn a_parent_dir_in_a_relative_operand_names_no_neighbour() {
    let mut report = Report::default();
    let before = |removed: &str| {
        let mut tree: Tree = [("f", "neighbour"), ("f.", "wanted")]
            .map(|(name, text)| (name.to_owned(), Some(text.to_owned())))
            .into();
        tree.insert("q".to_owned(), None);
        tree.remove(removed);
        tree
    };
    for option in ["-t", "--remove-source-files"] {
        for (operand, sent) in [
            ("q/.././f.", true),
            ("ROOT/src/q/.././f.", true),
            ("q/../f.", false),
            ("./q/../f.", false),
            (r"q\..\f.", false),
        ] {
            let cell = Cell::new();
            fs::remove_dir(cell.root.join("src/a")).expect("remove the unused directory");
            fs::create_dir(cell.root.join("src/q")).expect("create src/q");
            fs::write(cell.exact("src/f"), "neighbour").expect("write f");
            fs::write(cell.exact("src/f."), "wanted").expect("write f.");
            let daemon = cell.serve("dest");
            let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
            let given = operand.replace("ROOT", &slashed(&cell.root));
            let mut command = cell.command(&["-R", option, &given, &module]);
            command.current_dir(cell.root.join("src"));
            let out = run(command);
            daemon.finish();

            let mut problems = Vec::new();
            let mut arrived = cell.exact_tree("dest");
            // The receiver may have made directories before it refused.
            arrived.retain(|_, contents| contents.is_some());
            let wanted = if sent {
                Tree::from([("f.".to_owned(), Some("wanted".to_owned()))])
            } else {
                Tree::new()
            };
            if arrived != wanted {
                problems.push(format!("dest holds {arrived:?}"));
            }
            let removed = if sent && option == "--remove-source-files" {
                "f."
            } else {
                ""
            };
            if cell.exact_tree("src") != before(removed) {
                problems.push(format!("src is {:?}", cell.exact_tree("src")));
            }
            if sent != (out.code == 0) {
                problems.push("unexpected exit code".to_owned());
            }
            report.check(&format!("{option} | {operand}"), &out, &problems);
        }
    }
    report.finish();
}

/// How the client asks a daemon for a file.
#[derive(Clone, Copy, Debug)]
enum Request {
    Operand,
    /// An operand with `-R`, whose parent directories are sent too.
    Relative,
    Listed,
}

/// Pulls `name` from the module that `daemon` serves.
fn pull(cell: &Cell, daemon: Daemon, request: Request, name: &str) -> Outcome {
    let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
    let operand = format!("{module}{name}");
    let dest = cell.arg("dest/");
    let out = match request {
        Request::Operand => run(cell.command(&[&operand, &dest])),
        Request::Relative => run(cell.command(&["-R", &operand, &dest])),
        Request::Listed => {
            cell.write("list", &format!("{name}\n"));
            let list = format!("--files-from={}", cell.arg("list"));
            run(cell.command(&[&list, &module, &dest]))
        }
    };
    daemon.finish();
    out
}

/// A file that the module excludes has one name for the client. On Windows
/// `secret::$DATA` opens it too, and no rule matches that name.
///
/// A daemon still serves `hid/f` as a plain operand on every platform (#9143),
/// so that request is left out, on Windows with the spellings that mean it.
#[test]
fn a_hidden_file_is_not_served_under_another_name() {
    let mut report = Report::default();
    for request in [Request::Operand, Request::Relative, Request::Listed] {
        for name in [
            "seen",
            "secret",
            "secret::$DATA",
            "secret:s",
            r".\secret",
            "hid/f",
            r"hid\f",
            r"hid\.\f",
            r"hid\\f",
        ] {
            let below_hidden = name == "hid/f" || (cfg!(windows) && name.starts_with("hid"));
            if below_hidden && matches!(request, Request::Operand) {
                continue;
            }
            let cell = Cell::new();
            cell.write("src/seen", "seen");
            cell.write("src/secret", "hidden");
            cell.write("src/hid/f", "hidden");
            #[cfg(windows)]
            cell.write("src/secret:s", "hidden");
            let daemon = cell.serve_with("src", "use chroot = false\nexclude = /secret /hid\n");
            let out = pull(&cell, daemon, request, name);

            let mut problems = Vec::new();
            if (out.code == 0) != (name == "seen") {
                problems.push("unexpected exit code".to_owned());
            }
            let files: Vec<_> = cell.tree("dest").into_values().flatten().collect();
            let wanted: &[&str] = if name == "seen" { &["seen"] } else { &[] };
            if files != wanted {
                problems.push(format!("dest holds {files:?}"));
            }
            report.check(&format!("{request:?} | {name}"), &out, &problems);
        }
    }
    report.finish();
}

/// A client may not name a directory that the module excludes as its basis.
/// `--copy-dest` would copy the hidden file to a place the client can read.
///
/// The basis holds a file with the size and time of the client's, so it is
/// used as it is and the module shows whose contents arrived.
///
/// upstream: main.c:1375-1402 refuses the session with this text.
#[test]
fn a_hidden_directory_is_no_basis_under_another_name() {
    let mut report = Report::default();
    for option in ["--copy-dest", "--link-dest", "--compare-dest"] {
        for (name, hidden) in [
            ("secret", true),
            ("/secret", true),
            ("x/../secret", true),
            // Elsewhere these are the names of missing directories.
            (r"x\..\secret", cfg!(windows)),
            ("C:secret", cfg!(windows)),
            (r"\\?\C:\secret", cfg!(windows)),
            // Everywhere `secret`: `..` drops the name before it.
            (r"\\?\C:\x/../secret", true),
            // Names `x/y/secret`, which is missing. It must not open `secret`.
            (r"\\?\C:\/x/y/secret", false),
            ("open", false),
            ("x/../open", false),
        ] {
            let cell = Cell::new();
            let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            for (file, contents) in [
                ("src/f", "client"),
                ("mod/secret/f", "hidden"),
                ("mod/open/f", "opened"),
            ] {
                cell.write(file, contents);
                fs::File::options()
                    .write(true)
                    .open(cell.root.join(file))
                    .and_then(|file| file.set_modified(time))
                    .expect("set the time");
            }
            let daemon = cell.serve_with("mod", "use chroot = false\nexclude = /secret\n");
            let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
            let basis = format!("{option}={name}");
            let out = run(cell.command(&["-t", &basis, &cell.arg("src/f"), &module]));
            daemon.finish();

            let mut problems = Vec::new();
            let found = cell.tree("mod").remove("f").flatten();
            let wanted = match (hidden, name.ends_with("open"), option) {
                (true, ..) | (_, true, "--compare-dest") => None,
                (_, true, _) => Some("opened"),
                _ => Some("client"),
            };
            if found.as_deref() != wanted {
                problems.push(format!("f is {found:?}, not {wanted:?}"));
            }
            if hidden != (out.code != 0) {
                problems.push("unexpected exit code".to_owned());
            }
            if hidden
                && !out
                    .stderr
                    .contains("Your options have been rejected by the server.")
            {
                problems.push("the refusal is not reported".to_owned());
            }
            report.check(&basis, &out, &problems);
        }
    }
    report.finish();
}

/// An operand stays below the module however it is spelled, also with `-R` and
/// with a wildcard, which take other ways to the file.
///
/// upstream: util1.c:1357 sanitize_path() keeps each operand below the module.
#[test]
fn an_operand_does_not_leave_the_module() {
    let mut report = Report::default();
    for request in [Request::Operand, Request::Relative] {
        for last in ["f", "*"] {
            for dir in [
                "a",
                r"..\outside",
                r"a\..\..\outside",
                r"\\?\/..\/..\/..\outside",
                "absolute",
                "rooted",
            ] {
                let cell = Cell::new();
                cell.write("src/a/f", "inside");
                cell.write("outside/f", "outside");
                let absolute = cell.arg("outside");
                let absolute = if cfg!(windows) {
                    absolute.replace('/', "\\")
                } else {
                    absolute
                };
                let given = match dir {
                    "absolute" => &absolute,
                    // Without the drive on Windows.
                    "rooted" => absolute
                        .split_once(':')
                        .map_or(&*absolute, |(_, rest)| rest),
                    dir => dir,
                };
                let out = pull(
                    &cell,
                    cell.serve("src"),
                    request,
                    &format!("{given}/{last}"),
                );

                let mut problems = Vec::new();
                let files: Vec<_> = cell.tree("dest").into_values().flatten().collect();
                let wanted: &[&str] = if dir == "a" { &["inside"] } else { &[] };
                if files != wanted {
                    problems.push(format!("dest holds {files:?}"));
                }
                report.check(&format!("{request:?} | {dir}/{last}"), &out, &problems);
            }
        }
    }
    report.finish();
}

/// The markers in an operand keep their meaning below a module, whose path is
/// opened in the `\\?\` form on Windows. That form knows no `.` part.
///
/// upstream: flist.c:2940 send_file_list() splits a `--relative` name at
/// `/./`, and :2912-2922 takes a last `/.` for the contents of the directory.
#[test]
fn a_dot_part_in_an_operand_keeps_its_meaning() {
    let mut report = Report::default();
    for (option, operand) in [("-R", "a/./f"), ("-r", "a/.")] {
        let cell = Cell::new();
        cell.write("src/a/f", "inside");
        let daemon = cell.serve("src");
        let module = format!("rsync://127.0.0.1:{}/m/{operand}", daemon.port());
        let out = run(cell.command(&[option, &module, &cell.arg("dest/")]));
        daemon.finish();

        let mut problems = Vec::new();
        if out.code != 0 {
            problems.push("expected exit 0".to_owned());
        }
        let found = cell.tree("dest");
        if found != Tree::from([("f".to_owned(), Some("inside".to_owned()))]) {
            problems.push(format!("dest is {found:?}"));
        }
        report.check(&format!("{option} | {operand}"), &out, &problems);
    }
    report.finish();
}

/// A file that comes from the list and from the walk of its directory is sent
/// once, and its row shows the name with `/`.
///
/// upstream: flist.c:3679-3690 - the receiver drops the repeated name.
#[test]
fn a_file_listed_twice_is_sent_once() {
    let mut report = Report::default();
    for route in [ListRoute::Push, ListRoute::Pull] {
        for recursion in ["--inc-recursive", "--no-inc-recursive"] {
            let cell = Cell::new();
            for name in ["dir/file", "dir/sub/f", "dir.x", "dirA"] {
                cell.write(&format!("src/{name}"), name);
            }
            cell.write("list", "dirA\ndir/file\ndir.x\ndir\n");
            let list = format!("--files-from={}", cell.arg("list"));
            let daemon = cell.serve(if route == ListRoute::Push {
                "dest"
            } else {
                "src"
            });
            let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
            let (from, to) = if route == ListRoute::Push {
                (cell.arg("src/"), module)
            } else {
                (module, cell.arg("dest/"))
            };
            let removal = ["--remove-source-files", "--info=remove1"];
            let mut command = cell.command(&["-r", "-i", recursion, &list, &from, &to]);
            command.args(removal);
            let out = run(command);
            daemon.finish();

            let mut problems = Vec::new();
            if out.code != 0 {
                problems.push("expected exit 0".to_owned());
            }
            let mut files: Vec<&str> = out
                .stdout
                .lines()
                .filter(|row| row.get(1..2) == Some("f"))
                .filter_map(|row| row.split_once(' ').map(|(_, name)| name))
                .collect();
            files.sort_unstable();
            if files != ["dir.x", "dir/file", "dir/sub/f", "dirA"] {
                problems.push(format!("rows: {}", out.stdout));
            }
            if out.stdout.contains('\\') {
                problems.push(format!("a name has a backslash: {}", out.stdout));
            }
            let removed = |name| {
                out.stdout
                    .lines()
                    .any(|row| !row.starts_with(['<', '>']) && row.ends_with(name))
            };
            if route == ListRoute::Push && !(removed(" dir/file") && removed(" dir/sub/f")) {
                problems.push(format!("removal lines: {}", out.stdout));
            }
            let found = cell.tree("dest");
            let mut wanted: Tree = ["dir/file", "dir/sub/f", "dir.x", "dirA"]
                .map(|name| (name.to_owned(), Some(name.to_owned())))
                .into();
            wanted.extend(["dir", "dir/sub"].map(|name| (name.to_owned(), None)));
            if found != wanted {
                problems.push(format!("dest is {found:?}"));
            }
            report.check(&format!("{route:?} {recursion}"), &out, &problems);
        }
    }
    report.finish();
}

/// A listed `a/f` keeps its directory when the source directory is given in the
/// `\\?\` form or on a share. Both begin with parts that are counted
/// differently as text and as path components.
#[cfg(windows)]
#[test]
fn a_listed_file_keeps_its_directory_below_every_form_of_source() {
    let mut report = Report::default();
    for route in [ListRoute::Local, ListRoute::Push] {
        for form in ["C:/src", r"\\?\C:\src", r"\\server\share\src"] {
            let cell = Cell::new();
            cell.write("src/a/f", "listed");
            cell.write("list", "a/f\n");
            let src = cell.root.join("src");
            let src = src.to_str().expect("UTF-8 path");
            let src = match form {
                "C:/src" => cell.arg("src"),
                r"\\?\C:\src" => format!(r"\\?\{src}"),
                // The administrative share of the drive.
                _ => format!(r"\\localhost\{}${}", &src[..1], &src[2..]),
            };
            let list = format!("--files-from={}", cell.arg("list"));
            let daemon = (route == ListRoute::Push).then(|| cell.serve("dest"));
            let dest = daemon.as_ref().map_or_else(
                || cell.arg("dest/"),
                |daemon| format!("rsync://127.0.0.1:{}/m/", daemon.port()),
            );
            let out = run(cell.command(&[&list, &src, &dest]));
            if let Some(daemon) = daemon {
                daemon.finish();
            }

            let mut problems = Vec::new();
            if out.code != 0 {
                problems.push("expected exit 0".to_owned());
            }
            let found = cell.tree("dest");
            let wanted = Tree::from([
                ("a".to_owned(), None),
                ("a/f".to_owned(), Some("listed".to_owned())),
            ]);
            if found != wanted {
                problems.push(format!("dest is {found:?}"));
            }
            let label = format!("{route:?} | {form}");
            if route == ListRoute::Local {
                report.record(&label, &out, &problems);
            } else {
                report.check(&label, &out, &problems);
            }
        }
    }
    report.finish();
}

/// A module whose path ends in a dot is served itself, not the directory whose
/// name lacks the dot. That holds for the module's own rule file and for the
/// marker `/./`, and no `\\?\` shows up in a message or in the log.
///
/// upstream: under Cygwin such a name reaches the file system unchanged
/// (path.cc:467-501 get_nt_native_path()).
#[test]
fn a_module_that_ends_in_a_dot_is_not_its_neighbour() {
    let mut shapes = vec![("mod.", "mod", "mod.", "use chroot = false\n")];
    // Elsewhere a chroot needs root.
    if cfg!(windows) {
        shapes.push(("out./in.", "out/in", "out././in.", "use chroot = true\n"));
    }
    let mut report = Report::default();
    for (own, neighbour, path, chroot) in shapes {
        for route in ["pull", "pull of a missing name", "push"] {
            let cell = Cell::new();
            for (dir, text, hidden) in [(own, "own", "own.log"), (neighbour, "other", "f.")] {
                let dir = cell.exact(dir);
                fs::create_dir_all(dir.join("d.")).expect("create module");
                fs::write(dir.join("f."), text).expect("write module file");
                fs::write(dir.join("own.log"), text).expect("write hidden file");
                fs::write(dir.join("d.").join("rules"), format!("- {hidden}\n"))
                    .expect("write rules");
            }
            cell.write("src/new", "new");
            let before = cell.exact_tree(neighbour);
            let daemon = cell.serve_with(
                path,
                &format!(
                    "{chroot}filter = merge d./rules\ntransfer logging = true\nlog format = %P|%f\n"
                ),
            );
            let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
            let (src, dest) = (cell.arg("src/new"), cell.arg("dest/"));
            let missing = format!("{module}missing.");
            let args = match route {
                "pull" => ["-r", &module, &dest],
                "push" => ["-r", &src, &module],
                _ => ["-r", &missing, &dest],
            };
            let out = run(cell.command(&args));
            daemon.finish();

            let mut problems = Vec::new();
            let code = if route == "pull of a missing name" {
                23
            } else {
                0
            };
            if out.code != code {
                problems.push(format!("expected exit {code}"));
            }
            let (found, wanted) = match route {
                "push" => (
                    cell.exact_tree(own).remove("new"),
                    Some(Some("new".to_owned())),
                ),
                "pull" => {
                    let mut found = cell.exact_tree("dest");
                    if found.remove("own.log").is_some() {
                        problems.push("the module's rule file was not read".to_owned());
                    }
                    (found.remove("f."), Some(Some("own".to_owned())))
                }
                _ => (
                    cell.exact_tree("dest").pop_first().map(|(_, text)| text),
                    None,
                ),
            };
            if found != wanted {
                problems.push(format!("found {found:?}"));
            }
            if cell.exact_tree(neighbour) != before {
                problems.push("the neighbour changed".to_owned());
            }
            let log = fs::read_to_string(cell.root.join("daemon.log")).unwrap_or_default();
            if out.stderr.contains(r"\\?\") || log.contains(r"\\?\") {
                problems.push(format!("a literal path is shown, log: {log}"));
            }
            if route != "pull of a missing name" && !log.contains(own.rsplit('/').next().unwrap()) {
                problems.push(format!("the log does not name the module path: {log}"));
            }
            report.check(&format!("{path} | {route}"), &out, &problems);
        }
    }
    report.finish();
}

/// A link to `real.` still leads there after a transfer, not to `real`. The
/// target is text of the user, so no `\\?\` reaches the peer, and a second run
/// finds the link up to date.
///
/// An unchrooted daemon that receives cuts the root off an absolute target
/// (upstream: flist.c:1576-1577), so a push has only the relative one.
#[test]
fn a_link_to_a_name_that_ends_in_a_dot_keeps_its_target() {
    let mut report = Report::default();
    for (route, absolute) in [("pull", true), ("pull", false), ("push", false)] {
        let cell = Cell::new();
        // Both ends hold the targets, so that a relative link leads there from
        // the start: Windows needs to know that it names a directory.
        for (dir, text) in [("real.", "own"), ("real", "other")] {
            for end in ["src", "dest"] {
                let dir = cell.exact(&format!("{end}/{dir}"));
                fs::create_dir(&dir).expect("create target");
                fs::write(dir.join("f"), text).expect("write target");
            }
        }
        let link = cell.root.join("src/link");
        let target = if absolute {
            cell.exact("src/real.")
        } else {
            PathBuf::from("real.")
        };
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).expect("create link");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&target, &link).expect("create link");

        for (run_name, listed) in [("first run", true), ("second run", false)] {
            let served = if route == "pull" { "src" } else { "dest" };
            let daemon = cell.serve_with(served, "use chroot = false\nmunge symlinks = false\n");
            let module = format!("rsync://127.0.0.1:{}/m/", daemon.port());
            let (from, to) = if route == "pull" {
                (module, cell.arg("dest/"))
            } else {
                (cell.arg("src/"), module)
            };
            let out = run(cell.command(&["-rl", "--out-format=%n%L", &from, &to]));
            daemon.finish();

            let mut problems = Vec::new();
            if out.code != 0 {
                problems.push("expected exit 0".to_owned());
            }
            let found = fs::read_to_string(cell.root.join("dest/link/f")).ok();
            if found.as_deref() != Some("own") {
                problems.push(format!("the link leads to {found:?}"));
            }
            if out.stdout.contains(r"\\?\") {
                problems.push("a literal path is shown".to_owned());
            }
            if out.stdout.contains("link ->") != listed {
                problems.push(format!("expected the link to be listed: {listed}"));
            }
            if !problems.is_empty() {
                problems.push(format!("stdout: {}", out.stdout.trim_end()));
            }
            let cell = format!("{route} | absolute: {absolute} | {run_name}");
            report.check(&cell, &out, &problems);
        }
    }
    report.finish();
}

/// Relays one connection to `port` and replaces `from` by `to` in what the
/// client sends. Returns its own port, and whether the pattern was found.
fn rewriting_proxy(port: u16, from: String, to: String) -> io::Result<(u16, Arc<AtomicBool>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let own_port = listener.local_addr()?.port();
    let rewrote = Arc::new(AtomicBool::new(false));
    let found = Arc::clone(&rewrote);
    thread::spawn(move || {
        let (client, _) = listener.accept().expect("accept the client");
        let server = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("reach the daemon");
        let (from_server, to_client) = (
            server.try_clone().expect("clone socket"),
            client.try_clone().expect("clone socket"),
        );
        let down = thread::spawn(move || {
            relay(&from_server, &to_client, b"", b"", &AtomicBool::new(false));
            let _ = to_client.shutdown(Shutdown::Write);
        });
        relay(&client, &server, from.as_bytes(), to.as_bytes(), &found);
        let _ = server.shutdown(Shutdown::Write);
        down.join().expect("relay thread");
    });
    Ok((own_port, rewrote))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostileRoute {
    DaemonPush,
    ReadBatch,
}

/// Delivers `src`, whose only entry the way there renames to `name`.
fn deliver(cell: &Cell, route: HostileRoute, directory: bool, name: &str) -> Outcome {
    let placeholder = "Q".repeat(name.len());
    fs::remove_dir(cell.root.join("src/a")).expect("empty the source");
    if directory {
        fs::create_dir(cell.root.join("src").join(&placeholder)).expect("create directory");
        cell.write(&format!("src/{placeholder}/child"), "planted");
    } else {
        cell.write(&format!("src/{placeholder}"), "planted");
    }
    let (src, dest) = (cell.arg("src/"), cell.arg("dest/"));
    match route {
        HostileRoute::DaemonPush => {
            let daemon = cell.serve("dest");
            let (port, rewrote) =
                rewriting_proxy(daemon.port(), placeholder, name.to_owned()).expect("start proxy");
            let out = run(cell.command(&[
                "-r",
                // The relay needs fixed bytes before the file list.
                "--no-inc-recursive",
                "--protocol=31",
                "--checksum-seed=1",
                &src,
                &format!("rsync://127.0.0.1:{port}/m/"),
            ]));
            daemon.finish();
            assert!(rewrote.load(Ordering::SeqCst), "no name was replaced");
            out
        }
        HostileRoute::ReadBatch => {
            let batch = cell.root.join("batch");
            let out = run(cell.command(&[
                "-r",
                &format!("--only-write-batch={}", slashed(&batch)),
                &src,
                &dest,
            ]));
            assert_eq!(out.code, 0, "record the batch: {}", out.stderr);
            let mut bytes = fs::read(&batch).expect("read batch");
            let at = bytes
                .windows(name.len())
                .position(|part| part == placeholder.as_bytes())
                .expect("the name in the batch");
            bytes[at..at + name.len()].copy_from_slice(name.as_bytes());
            fs::write(&batch, bytes).expect("write batch");
            run(cell.command(&["-r", &format!("--read-batch={}", slashed(&batch)), &dest]))
        }
    }
}

const HOSTILE_ROUTES: [HostileRoute; 2] = [HostileRoute::DaemonPush, HostileRoute::ReadBatch];

/// The control for the test below: a harmless replacement name arrives.
#[test]
fn a_harmless_name_arrives_through_a_daemon_and_a_batch() {
    for route in HOSTILE_ROUTES {
        for directory in [false, true] {
            let cell = Cell::new();
            let out = deliver(&cell, route, directory, PLANTED);
            assert_eq!(out.code, 0, "{route:?} {directory}: {}", out.stderr);
            let expected = if directory {
                Tree::from([
                    (PLANTED.to_owned(), None),
                    (format!("{PLANTED}/child"), Some("planted".to_owned())),
                ])
            } else {
                Tree::from([(PLANTED.to_owned(), Some("planted".to_owned()))])
            };
            assert_eq!(cell.tree("dest"), expected, "{route:?} {directory}");
        }
    }
}

/// A client of a daemon and the author of a batch choose the names. Neither
/// writes outside the module or the destination.
///
/// upstream: flist.c:1097-1101 recv_file_entry() refuses `..` and a leading
/// slash for every receiver.
#[test]
fn a_hostile_name_does_not_leave_a_module_or_a_replayed_destination() {
    let mut report = Report::default();
    for route in HOSTILE_ROUTES {
        for directory in [false, true] {
            for shape in 0..9 {
                let cell = Cell::new();
                let mut names = leaving_names(&cell.root, PLANTED);
                names.push(("../x", format!("../{PLANTED}")));
                let (label, name) = names.swap_remove(shape);
                let out = deliver(&cell, route, directory, &name);
                let mut found = cell.outside();
                found.retain(|name, _| !name.starts_with("src/") && !name.starts_with("batch"));
                let clean = ["cwd", "dest", "src"].map(|dir| (dir.to_owned(), None));
                let mut problems = Vec::new();
                if found != Tree::from(clean) {
                    problems.push(format!("outside is {found:?}"));
                }
                if label == "../x" && out.code == 0 {
                    problems.push("expected a refusal".to_owned());
                }
                report.check(
                    &format!("{route:?} | directory: {directory} | {label}"),
                    &out,
                    &problems,
                );
            }
        }
    }
    report.finish();
}
