//! What a `--confine-root` server tells about directories outside its root.
//!
//! A pull with `--files-from` names the directories the server enters. rsync
//! 3.5.2 follows a symlink into them with a plain `chdir()` and then judges
//! where it stands before it looks at `.`, at a parent or at a name. A
//! directory outside the root must not give its mode or time to the
//! destination, however the source argument is spelled.
//!
//! Every cell asserts the rsync 3.5.2 result. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), 3.5.2 runs each cell as well, at both ends
//! and at one end each, against the same expectation.
//!
//! upstream: syscall.c:449-462 `ona_open()` reads `getcwd()` under
//! `--confine-root`; flist.c:403-436 `filesfrom_link_stat()`; flist.c:2501-2505
//! `send_implied_dirs()` keeps the walk on for the parents.
#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

/// The errno of a refused symlink. Its text differs between C libraries.
const ELOOP: i32 = if cfg!(target_os = "linux") { 40 } else { 62 };

/// How the source argument names a directory below the root. What a directory
/// gives away must not depend on it.
#[derive(Clone, Copy, Debug)]
enum Spelling {
    /// Relative to the root, the server's working directory.
    Relative,
    Absolute,
    /// Absolute, through a symlink to the root.
    Alias,
    /// Through a descriptor of the root the server inherits, as `rrsync` does.
    #[cfg(target_os = "linux")]
    Descriptor,
}

const SPELLINGS: &[Spelling] = &[
    Spelling::Relative,
    Spelling::Absolute,
    Spelling::Alias,
    #[cfg(target_os = "linux")]
    Spelling::Descriptor,
];

/// Mode and modification time of a directory.
type Attributes = (u32, i64);

const DESTINATION: Attributes = (0o700, 1_000_000_000);
const SOURCE: Attributes = (0o755, 1_100_000_000);
const INSIDE: Attributes = (0o750, 1_200_000_000);
const OUTSIDE: Attributes = (0o751, 1_300_000_000);
const ABOVE: Attributes = (0o711, 1_400_000_000);

/// `above/root` confines the server. `root/src` holds the directory `d`, and
/// symlinks to `root/in` (absolute), to `outside` and to `above`, the last one
/// also in `d`; `root/link` leads to `root/src` and `alias` to `root`.
struct Fixture {
    server: PathBuf,
    _guard: TempDir,
    top: PathBuf,
}

/// What a run printed and left behind.
struct Outcome {
    /// The program that sent.
    server: PathBuf,
    code: Option<i32>,
    stderr: String,
    /// The destination directory itself.
    dot: Attributes,
    /// Everything below it.
    names: Vec<String>,
}

fn set(path: &Path, (mode, mtime): Attributes) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(mtime.unsigned_abs());
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    File::open(path)
        .and_then(|dir| dir.set_modified(time))
        .expect("set the time");
}

fn script(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn names(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).expect("read dir") {
            let entry = entry.expect("entry");
            let name = entry.path().strip_prefix(root).expect("below").to_owned();
            found.push(name.to_str().expect("utf-8 name").to_owned());
            if entry.file_type().expect("type").is_dir() {
                pending.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

impl Fixture {
    fn new(server: &Path) -> Self {
        let guard = create_tempdir();
        let top = guard.path().canonicalize().expect("physical path");
        let root = top.join("above/root");
        for dir in ["src/d", "in"] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        fs::create_dir_all(top.join("outside/sub")).expect("mkdir outside");
        for file in [
            "above/root/src/d/f",
            "above/root/in/f",
            "outside/f",
            "outside/sub/f",
        ] {
            fs::write(top.join(file), file).expect("write");
        }
        symlink("f", root.join("in/l")).expect("symlink l");
        symlink(root.join("in"), root.join("src/in")).expect("symlink in");
        symlink("../../../outside", root.join("src/out")).expect("symlink out");
        symlink("../..", root.join("src/up")).expect("symlink up");
        symlink("../../..", root.join("src/d/up")).expect("symlink d/up");
        symlink("src", root.join("link")).expect("symlink link");
        symlink("above/root", top.join("alias")).expect("symlink alias");
        set(&root.join("src/d"), INSIDE);
        set(&root.join("in"), INSIDE);
        set(&root.join("src"), SOURCE);
        set(&top.join("outside/sub"), OUTSIDE);
        set(&top.join("outside"), OUTSIDE);
        set(&top.join("above"), ABOVE);
        script(
            &top.join("rsh"),
            &format!(
                "#!/bin/sh\nshift 3\ncd \"{0}\" || exit 9\nexec 9<.\nexec \"{1}\" --server --confine-root=\"{0}\" \"$@\"\n",
                root.display(),
                server.display()
            ),
        );
        Self {
            server: server.to_path_buf(),
            _guard: guard,
            top,
        }
    }

    /// The root as `spelling` names it, and as messages show it.
    fn root(&self, spelling: Spelling) -> String {
        match spelling {
            Spelling::Relative | Spelling::Absolute => {
                format!("{}/above/root", self.top.display())
            }
            Spelling::Alias => format!("{}/alias", self.top.display()),
            #[cfg(target_os = "linux")]
            Spelling::Descriptor => "/proc/self/fd/9".to_owned(),
        }
    }

    /// The source argument `source` as the server gets it.
    fn argument(&self, source: &str, spelling: Spelling) -> String {
        match spelling {
            Spelling::Relative => source.to_owned(),
            _ => format!("{}/{source}", self.root(spelling)),
        }
    }

    fn pull(&self, client: &Path, options: &[&str], source: &str, line: &str) -> Outcome {
        let destination = self.top.join("dst");
        fs::create_dir(&destination).expect("mkdir dst");
        set(&destination, DESTINATION);
        fs::write(self.top.join("list"), format!("{line}\n")).expect("write list");
        let output = Command::new(client)
            .current_dir(&self.top)
            .args(["-rtpl", "--files-from=list"])
            .args(options)
            .arg("-e")
            .arg(self.top.join("rsh"))
            .arg(source)
            .arg("dst/")
            .output()
            .expect("spawn client");
        let dot = fs::metadata(&destination).expect("stat dst");
        Outcome {
            server: self.server.clone(),
            code: output.status.code(),
            stderr: String::from_utf8(output.stderr).expect("stderr is utf-8"),
            dot: (dot.mode() & 0o7777, dot.mtime()),
            names: names(&destination),
        }
    }
}

/// oc at both ends, and with the oracle every other client-server pairing.
fn pairings() -> Vec<(PathBuf, PathBuf)> {
    let oc = oc_rsync_bin();
    let mut pairs = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), upstream.clone()));
        pairs.push((oc.clone(), upstream.clone()));
        pairs.push((upstream, oc));
    }
    pairs
}

/// Runs `line` below `source` for every pairing and every spelling of the
/// source argument; `check` gets the root as messages show it.
fn each_run(options: &[&str], source: &str, line: &str, check: impl Fn(&str, &Outcome, &str)) {
    for (client, server) in pairings() {
        for &spelling in SPELLINGS {
            let fixture = Fixture::new(&server);
            let argument = format!("h:{}", fixture.argument(source, spelling));
            let outcome = fixture.pull(&client, options, &argument, line);
            let cell = format!(
                "{options:?} {source} {line}, {spelling:?}, {} from {}: exit {:?}, {}",
                client.display(),
                server.display(),
                outcome.code,
                outcome.stderr
            );
            check(&fixture.root(spelling), &outcome, &cell);
        }
    }
}

/// The run sends nothing, leaves the destination as it was and prints exactly
/// `refusals`, each a call and a name below the root.
fn refuses(source: &str, line: &str, refusals: &[(&str, &str)]) {
    each_run(&[], source, line, |root, outcome, cell| {
        assert_eq!(outcome.dot, DESTINATION, "mode and time leaked: {cell}");
        assert_eq!(outcome.names, [""; 0], "{cell}");
        assert_eq!(outcome.code, Some(23), "{cell}");
        let expected: Vec<String> = refusals
            .iter()
            .map(|(call, name)| {
                let name = format!("\"{root}/{name}\"");
                match *call {
                    "readlink_stat" => format!("rsync: [sender] readlink_stat({name}) failed: "),
                    call => format!("rsync: [sender] {call} {name} failed: "),
                }
            })
            .collect();
        let printed: Vec<&str> = outcome
            .stderr
            .lines()
            .filter(|line| line.starts_with("rsync: [sender] "))
            .collect();
        assert_eq!(printed.len(), expected.len(), "{cell}");
        for (line, expected) in printed.iter().zip(&expected) {
            assert!(line.starts_with(expected), "{expected}: {cell}");
            assert!(line.ends_with(&format!(" ({ELOOP})")), "{cell}");
        }
    });
}

/// The run succeeds and copies exactly `expected`; `dot` is what the
/// destination directory takes from the source, if the list sends it.
fn copies(source: &str, line: &str, dot: Option<Attributes>, expected: &[&str]) {
    each_run(&[], source, line, |_, outcome, cell| {
        assert_eq!(outcome.code, Some(0), "{cell}");
        assert_eq!(outcome.names, expected, "{cell}");
        if let Some(dot) = dot {
            assert_eq!(outcome.dot, dot, "{cell}");
        }
    });
}

/// WHY: `out/./` makes the outside directory the transfer root, so its mode and
/// time would be set on the destination.
#[test]
fn a_dot_dir_line_outside_the_root_gives_no_attributes() {
    refuses("src", "out/./", &[("link_stat", "src/out/.")]);
    refuses("src", "out/sub/./", &[("link_stat", "src/out/sub/.")]);
    refuses("src", "up/./", &[("link_stat", "src/up/.")]);
}

/// WHY: a leading `./` sends the directory the name is relative to, ahead of
/// the name. The name was refused and the directory was not.
#[test]
fn an_implied_dot_outside_the_root_gives_no_attributes() {
    refuses(
        "src",
        "out/././f",
        &[("readlink_stat", "src/out/."), ("link_stat", "src/out/f")],
    );
    refuses("src", "out/f", &[("link_stat", "src/out/f")]);
}

/// WHY: the same directory can be named by the source argument.
#[test]
fn a_source_argument_outside_the_root_gives_no_attributes() {
    for source in ["src/out/", "src/out", "src/out/sub"] {
        let dir = source.trim_end_matches('/');
        refuses(source, "./", &[("link_stat", &format!("{dir}/."))]);
        refuses(
            source,
            "./f",
            &[
                ("readlink_stat", &format!("{dir}/.")),
                ("link_stat", &format!("{dir}/f")),
            ],
        );
    }
}

/// WHY: a line may pass through the directory above the root and end inside.
/// That directory is no part of the root, and without it 3.5.2 does not send
/// the line.
#[test]
fn a_parent_above_the_root_is_not_sent() {
    refuses("src", "up/root/src/d/f", &[("readlink_stat", "src/up")]);
    copies(
        "src",
        "up/root/./src/d/f",
        None,
        &["src", "src/d", "src/d/f"],
    );
}

/// WHY: the same below a listed directory, where the line itself can still be
/// looked at. A receiver ends the whole run on a name whose parent is not in
/// the list, so neither the line nor `in` may be sent without `up`, and a second
/// line may not take that parent for sent. Without incremental recursion a 3.5.2
/// server does send them: the run ends with exit 2, and the good line `d/f` is
/// lost as well. From our server it arrives.
#[test]
fn a_parent_above_the_root_on_the_second_level_is_not_sent() {
    let (up, root_again) = ("src/d/up", "src/d/up/root");
    let oc = oc_rsync_bin();
    for (options, lines, refused) in [
        (&[][..], "d/up/root/in/f", &[up][..]),
        (&[], "d/up/root/in/f\nd/up/root/in/l", &[up, up]),
        (&["--no-inc-recursive"], "d/up/root/in/f", &[up, root_again]),
        (
            &["--no-inc-recursive"],
            "d/up/root/in/f\nd/up/root/in/l",
            &[up, root_again, up, root_again],
        ),
    ] {
        let list = format!("{lines}\nd/f");
        each_run(options, "src", &list, |root, outcome, cell| {
            let aborts = !options.is_empty() && outcome.server != oc;
            let copied: &[&str] = if aborts { &["d"] } else { &["d", "d/f"] };
            assert_eq!(outcome.names, copied, "{cell}");
            assert_eq!(outcome.code, Some(if aborts { 2 } else { 23 }), "{cell}");
            let refused = if aborts { &refused[..2] } else { refused };
            let printed: Vec<&str> = outcome
                .stderr
                .lines()
                .filter(|line| line.starts_with("rsync: [sender] "))
                .collect();
            assert_eq!(printed.len(), refused.len(), "{cell}");
            for (line, name) in printed.iter().zip(refused) {
                let expected = format!("rsync: [sender] readlink_stat(\"{root}/{name}\") failed: ");
                assert!(line.starts_with(&expected), "{expected}: {cell}");
                assert!(line.ends_with(&format!(" ({ELOOP})")), "{cell}");
            }
        });
    }
}

/// WHY: a module is named by its path, and that path may lead through a
/// symlink. The files below it are inside the module all the same.
#[test]
fn a_module_path_through_a_symlink_serves_its_files() {
    for (client, server) in pairings() {
        let fixture = Fixture::new(&server);
        let config = fixture.top.join("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "use chroot = no\n[m]\npath = {}/alias\n",
                fixture.top.display()
            ),
        )
        .expect("write config");
        script(
            &fixture.top.join("rsh"),
            &format!(
                "#!/bin/sh\nexec \"{}\" --config=\"{}\" --server --daemon .\n",
                server.display(),
                config.display()
            ),
        );
        let outcome = fixture.pull(&client, &[], "h::m/src", "d/f");
        let cell = format!(
            "{} from {}: {}",
            client.display(),
            server.display(),
            outcome.stderr
        );
        assert_eq!(outcome.code, Some(0), "{cell}");
        assert_eq!(outcome.names, ["d", "d/f"], "{cell}");
    }
}

/// WHY: the root is a boundary, not a ban on symlinks. One that stays inside,
/// even by an absolute target, is entered, listed and read.
#[test]
fn a_symlink_that_stays_inside_the_root_is_followed() {
    copies("src", "in/./", Some(INSIDE), &["f", "l"]);
    copies("src", "in/././f", Some(INSIDE), &["f"]);
    copies("src", "in/", None, &["in", "in/f", "in/l"]);
    copies("src", "d/././f", Some(INSIDE), &["f"]);
    copies("src/in", "./", Some(INSIDE), &["f", "l"]);
    copies("link", "./d/f", Some(SOURCE), &["d", "d/f"]);
}
