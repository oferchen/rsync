//! A daemon obeys every option of the client, in whichever word it comes.
//!
//! `-M` sends an option in a word of its own behind the client's letters, and
//! openrsync sends every letter in its own word. A daemon that reads only the
//! first word leaves the others out in silence: with `-M-n` it writes and
//! deletes files in a run that should change nothing.
//!
//! The rows compare the whole destination and the end of the run. With rsync
//! 3.5.2 at hand, each row also runs with its client, and with its client and
//! daemon.
//!
//! upstream: options.c:1757 - one `poptGetNextOpt()` loop reads every word.
#![cfg(unix)]

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use test_support::oc_daemon::OcDaemon;
use test_support::oc_rsync_bin;
use test_support::upstream_compat::{UpstreamVersion, require_upstream_rsync};

const REJECTED: &str = "Your options have been rejected by the server.";
const SOURCE_TIME: u64 = 1_000_000_000;
const DEST_TIME: u64 = 1_300_000_000;

/// The destination as it is before a run.
const UNTOUCHED: &str = "f older 640 dest\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n";
/// The destination after `-rt`: only `f` is transferred.
const UPDATED: &str = "f new 640 source\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Push,
    Pull,
    /// A pull without a destination.
    List,
}
use Direction::{List, Pull, Push};

/// Who runs the client and the daemon; `None` is oc-rsync.
#[derive(Clone, Copy, Debug)]
struct Pair<'a> {
    client: Option<&'a Path>,
    daemon: Option<&'a Path>,
}

const OC: Pair<'static> = Pair {
    client: None,
    daemon: None,
};

/// A source, a destination that differs from it, and a module on either.
struct Cell {
    temp: tempfile::TempDir,
}

impl Cell {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let cell = Self { temp };
        for (name, contents, mode, time) in [
            ("source/f", "new", 0o600, SOURCE_TIME),
            // Same size and time as in the destination, other contents.
            ("source/g", "aaaa", 0o600, SOURCE_TIME),
            ("dest/f", "older", 0o640, DEST_TIME),
            ("dest/g", "bbbb", 0o640, SOURCE_TIME),
            ("dest/x", "extra", 0o640, DEST_TIME),
        ] {
            let path = cell.path(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
            fs::write(&path, contents).expect("write file");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("set the mode");
            let file = fs::File::open(&path).expect("open");
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(time))
                .expect("set the time");
        }
        // A second name of `f` shows whether `f` was written in place.
        fs::hard_link(cell.path("dest/f"), cell.path("dest/h")).expect("hard link");
        symlink("f", cell.path("source/l")).expect("symlink");
        fs::create_dir(cell.path("dest/tnt")).expect("create temp dir");
        cell
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// Every file of the destination: name, contents, mode, and whose time.
    fn dest(&self) -> String {
        let mut rows: Vec<String> = fs::read_dir(self.path("dest"))
            .expect("read dest")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| !path.is_dir())
            .map(|path| {
                if let Ok(target) = fs::read_link(&path) {
                    return format!(
                        "{} -> {}\n",
                        path.file_name().expect("name").display(),
                        target.display()
                    );
                }
                let meta = fs::symlink_metadata(&path).expect("stat");
                let time = meta
                    .modified()
                    .expect("time")
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .expect("after 1970")
                    .as_secs();
                let time = match time {
                    SOURCE_TIME => "source",
                    DEST_TIME => "dest",
                    _ => "run",
                };
                format!(
                    "{} {} {:o} {time}\n",
                    path.file_name().expect("name").display(),
                    fs::read_to_string(&path).expect("read"),
                    meta.permissions().mode() & 0o7777,
                )
            })
            .collect();
        rows.sort();
        rows.concat()
    }

    fn config(&self, direction: Direction, module: &str) -> PathBuf {
        let served = if direction == Push { "dest" } else { "source" };
        let config = self.path("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "log file = {}\nuse chroot = no\n[m]\npath = {}\nread only = no\n{module}\n",
                self.path("log").display(),
                self.path(served).display(),
            ),
        )
        .expect("write config");
        config
    }

    /// Adds the operands to `client` and runs it to its end.
    fn finish(&self, mut client: Command, direction: Direction, url: &str) -> Output {
        match direction {
            Push => client
                .arg(format!("{}/", self.path("source").display()))
                .arg(url),
            Pull => client
                .arg(url)
                .arg(format!("{}/", self.path("dest").display())),
            List => client.arg(url),
        };
        client.output().expect("run client")
    }

    fn run(&self, pair: Pair<'_>, direction: Direction, options: &[&str], module: &str) -> Output {
        self.run_then(pair, direction, options, module, || ())
    }

    /// [`Cell::run`], with `then` called while the daemon still runs.
    fn run_then(
        &self,
        pair: Pair<'_>,
        direction: Direction,
        options: &[&str],
        module: &str,
        then: impl FnOnce(),
    ) -> Output {
        self.run_request(pair, direction, options, module, "", then)
    }

    /// [`Cell::run_then`] for the path `request` below the module.
    fn run_request(
        &self,
        pair: Pair<'_>,
        direction: Direction,
        options: &[&str],
        module: &str,
        request: &str,
        then: impl FnOnce(),
    ) -> Output {
        let config = self.config(direction, module);
        let mut client = Command::new(pair.client.map_or_else(oc_rsync_bin, Path::to_path_buf));
        // Keeps the daemon running until the client has ended.
        let _daemon;
        let url = if let Some(upstream) = pair.daemon {
            let line = format!(
                "{} --config={} --daemon",
                upstream.display(),
                config.display()
            );
            client.env("RSYNC_CONNECT_PROG", line);
            format!("rsync://127.0.0.1/m/{request}")
        } else {
            let daemon = OcDaemon::builder(&config)
                .env("OC_RSYNC_DAEMON_SECCOMP", "0")
                .spawn()
                .expect("spawn daemon");
            let url = format!("rsync://127.0.0.1:{}/m/{request}", daemon.port());
            _daemon = daemon;
            url
        };
        client.arg("--timeout=20").args(options);
        let output = self.finish(client, direction, &url);
        then();
        output
    }
}

/// Runs `check` for each pair with rsync 3.5.2, then for oc-rsync alone.
///
/// rsync 3.5.2 on both sides comes first, so that an expectation it does not
/// meet fails there.
fn for_each_pair(mut check: impl FnMut(Pair<'_>)) {
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let client = Some(upstream.binary());
        check(Pair {
            client,
            daemon: client,
        });
        check(Pair {
            client,
            daemon: None,
        });
    }
    check(OC);
}

fn assert_run(
    pair: Pair<'_>,
    direction: Direction,
    options: &[&str],
    module: &str,
    code: i32,
    dest: &str,
) -> String {
    let cell = Cell::new();
    let output = cell.run(pair, direction, options, module);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let label = format!("{pair:?} {direction:?} {options:?} {module}: {stderr}");
    assert_eq!(cell.dest(), dest, "{label}");
    assert_eq!(output.status.code(), Some(code), "{label}");
    stderr
}

/// A run without the option and its destination, then the option and the
/// destination with it.
type Row<'a> = (Direction, &'a [&'a str], &'a str, &'a [&'a str], &'a str);

#[test]
fn an_option_in_a_later_word_changes_the_run() {
    let rows: [Row<'_>; 12] = [
        (
            Push,
            &["-rt"],
            UPDATED,
            &["-M--no-times"],
            "f new 640 run\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n",
        ),
        (
            Push,
            &["-rt"],
            UPDATED,
            &["-M--no-t"],
            "f new 640 run\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n",
        ),
        (Push, &["-rt"], UPDATED, &["-M-u"], UNTOUCHED),
        (Push, &["-rt"], UPDATED, &["-M--update"], UNTOUCHED),
        // The letter behind a word that holds a value.
        (Push, &["-rt"], UPDATED, &["-M-B700", "-M-u"], UNTOUCHED),
        (
            Push,
            &["-rt"],
            UPDATED,
            &["-M-b"],
            "f new 640 source\nf~ older 640 dest\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n",
        ),
        (
            Push,
            &["-rt"],
            UPDATED,
            &["-M-I"],
            "f new 640 source\ng aaaa 640 source\nh older 640 dest\nx extra 640 dest\n",
        ),
        (
            Push,
            &["-rt"],
            UPDATED,
            &["-M-p"],
            "f new 600 source\ng bbbb 600 source\nh older 640 dest\nx extra 640 dest\n",
        ),
        (
            Push,
            &["-rtp"],
            "f new 600 source\ng bbbb 600 source\nh older 640 dest\nx extra 640 dest\n",
            &["-M--no-perms"],
            UPDATED,
        ),
        // In place, the second name of the old file gets the new data too.
        (
            Push,
            &["-rt", "--inplace"],
            "f new 640 source\ng bbbb 640 source\nh new 640 source\nx extra 640 dest\n",
            &["-M--no-inplace"],
            UPDATED,
        ),
        (
            Pull,
            &["-rt"],
            UPDATED,
            &["-M-L"],
            "f new 640 source\ng bbbb 640 source\nh older 640 dest\nl new 600 source\nx extra 640 dest\n",
        ),
        (
            Pull,
            &["-rt"],
            UPDATED,
            &["-M--copy-links"],
            "f new 640 source\ng bbbb 640 source\nh older 640 dest\nl new 600 source\nx extra 640 dest\n",
        ),
    ];
    for_each_pair(|pair| {
        for (direction, base, without, option, with) in rows {
            assert_run(pair, direction, base, "", 0, without);
            assert_run(pair, direction, &[base, option].concat(), "", 0, with);
        }
    });
}

#[test]
fn the_last_of_two_opposite_options_wins() {
    let private = "f new 600 source\ng bbbb 600 source\nh older 640 dest\nx extra 640 dest\n";
    let run_time = "f new 640 run\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n";
    for_each_pair(|pair| {
        for (options, dest) in [
            (["-rt", "-M--no-times", "-M--times"], UPDATED),
            (["-rt", "-M--times", "-M--no-times"], run_time),
            (["-rt", "-M--no-t", "-M-t"], UPDATED),
            (["-rt", "-M--no-perms", "-M-p"], private),
            (["-rt", "-M-p", "-M--no-perms"], UPDATED),
            (["-rt", "-M--no-r", "-M-r"], UPDATED),
            (["-rt", "-M--no-W", "-M-W"], UPDATED),
        ] {
            assert_run(pair, Push, &options, "", 0, dest);
        }
    });
}

#[test]
fn an_option_value_is_not_read_as_letters() {
    for_each_pair(|pair| {
        // `n` would be a dry run, `t` is in the word already.
        for option in ["-M-B700", "-M-@5", "-M-Ttnt"] {
            assert_run(pair, Push, &["-rt", option], "", 0, UPDATED);
        }
    });
    // `-M` takes no word without a dash, so no client sends these itself.
    for words in [
        "--server -rt -B 700",
        "--server -rt -@ 5",
        "--server -rt -T tnt",
    ] {
        assert_words(Push, &["-rt"], words, UPDATED);
    }
}

/// A file does not replace a filled directory unless `--force` stays on.
#[test]
fn no_force_in_a_later_word_keeps_the_directory() {
    for_each_pair(|pair| {
        for (options, code, kept) in [
            (&["-rt", "--force"][..], 0, false),
            (&["-rt", "--force", "-M--no-force"], 23, true),
            (&["-rt", "-M--no-force", "-M--force"], 0, false),
            (&["-rt", "-M--force", "-M--no-force"], 23, true),
        ] {
            let cell = Cell::new();
            fs::remove_file(cell.path("dest/f")).expect("remove file");
            fs::create_dir(cell.path("dest/f")).expect("create directory");
            fs::write(cell.path("dest/f/in"), "in").expect("write file");
            let output = cell.run(pair, Push, options, "");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                cell.path("dest/f/in").exists(),
                kept,
                "{pair:?} {options:?}: {stderr}"
            );
            assert_eq!(
                output.status.code(),
                Some(code),
                "{pair:?} {options:?}: {stderr}"
            );
        }
    });
}

/// `-n` on the daemon only ends at the first file that has to be sent.
///
/// The daemon changes nothing. What the client deletes on its own side is what
/// its user asked for. At protocol 29 the client does not say whether the dry
/// run is its own, so the daemon only obeys it.
#[test]
fn a_dry_run_of_the_daemon_alone_sends_no_file() {
    let client_deleted = &*UNTOUCHED.replace("h older 640 dest\nx extra 640 dest\n", "");
    for_each_pair(|pair| {
        for files in [1, 40] {
            for direction in [Push, Pull] {
                for protocol in ["--protocol=33", "--protocol=30", "--protocol=29"] {
                    let told = protocol == "--protocol=33";
                    // Left out, because the client waits until it is stopped:
                    // rsync 3.5.2 sends too little for one file, and at
                    // protocol 29 oc-rsync cannot know that it should refuse.
                    // At protocol 30 a client of oc-rsync sees only that the
                    // connection closes; rsync 3.5.2 lets it read a wrong
                    // value instead.
                    let left_out = match pair.daemon {
                        Some(_) => files == 1,
                        None => !told,
                    };
                    if direction == Push && left_out {
                        continue;
                    }
                    // The daemon ends with 2. A client that pulls is told so
                    // from protocol 31 on (cleanup.c:262-277); below, the
                    // closed connection is an error of its own. That holds
                    // for old files in the destination, as here: without them
                    // a client of rsync 3.5.2 stops by itself, with other
                    // codes below protocol 31.
                    let code = if direction == Push || told { 2 } else { 12 };
                    // Below protocol 31 a daemon of oc-rsync closes a refused
                    // pull about 5 seconds late (#9456), so one row is enough.
                    let rows = if told { 4 } else { 1 };
                    for (options, dest) in [
                        (&["-M-n"][..], UNTOUCHED),
                        (&["-M--dry-run"], UNTOUCHED),
                        (&["-M-B700", "-M-vn"], UNTOUCHED),
                        (
                            &["--delete", "-M-n"],
                            if direction == Pull {
                                client_deleted
                            } else {
                                UNTOUCHED
                            },
                        ),
                    ]
                    .into_iter()
                    .take(rows)
                    {
                        let cell = Cell::new();
                        for number in 1..files {
                            fs::write(cell.path(&format!("source/n{number}")), "n").expect("write");
                        }
                        let options = [&["-rt", protocol][..], options].concat();
                        let output = cell.run(pair, direction, &options, "");
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        let label = format!("{pair:?} {direction:?} {options:?} {files}: {stderr}");
                        assert_eq!(cell.dest(), dest, "{label}");
                        assert_eq!(output.status.code(), Some(code), "{label}");
                        assert_eq!(
                            stderr.contains(REJECTED),
                            pair.daemon.is_none() && told,
                            "{label}"
                        );
                    }
                }
            }
        }
    });
}

/// Without a file to send, a dry run on one side is no problem.
#[test]
fn a_dry_run_of_the_daemon_alone_ends_normally_without_a_file_to_send() {
    for_each_pair(|pair| {
        for protocol in ["--protocol=33", "--protocol=29"] {
            for (direction, options) in [
                (List, &["-r", "-M-n"][..]),
                (List, &["-M-n"]),
                (Pull, &["-r", "--list-only", "-M-n"]),
                (Push, &["-rt", "-M-n"]),
                (Pull, &["-rt", "-M-n"]),
                (Push, &["-rt", "--delete", "-M-n"]),
                (Pull, &["-rt", "--delete", "-M-n"]),
            ] {
                let cell = Cell::new();
                if !options.contains(&"--list-only") && direction != List {
                    // Leave one unchanged file and a new directory.
                    for name in ["source/f", "source/l", "dest/f", "dest/h", "dest/x"] {
                        fs::remove_file(cell.path(name)).expect("remove");
                    }
                    fs::create_dir(cell.path("source/new")).expect("create directory");
                }
                let before = cell.dest();
                let output = cell.run(pair, direction, &[options, &[protocol]].concat(), "");
                let stderr = String::from_utf8_lossy(&output.stderr);
                let label = format!("{pair:?} {direction:?} {options:?} {protocol}: {stderr}");
                assert_eq!(cell.dest(), before, "{label}");
                assert_eq!(output.status.code(), Some(0), "{label}");
                let listed = String::from_utf8_lossy(&output.stdout).contains(" g\n");
                assert_eq!(listed, before == UNTOUCHED, "{label}");
            }
        }
    });
}

/// Passes one connection on to the daemon at `port`, with `words` in place of
/// the client's options. Returns the port to connect to.
///
/// The client sends a greeting line, the module line, and its arguments up to
/// an empty one. `end` ends each argument: a newline below protocol 30, a NUL
/// from there on.
fn replace_option_words(port: u16, words: &'static str, end: char) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let here = listener.local_addr().expect("address").port();
    thread::spawn(move || -> io::Result<()> {
        let client = listener.accept()?.0;
        let mut daemon = TcpStream::connect(("127.0.0.1", port))?;
        let (mut from_daemon, mut to_client) = (daemon.try_clone()?, client.try_clone()?);
        let down = thread::spawn(move || {
            let _ = io::copy(&mut from_daemon, &mut to_client);
            let _ = to_client.shutdown(Shutdown::Write);
        });
        let mut client = BufReader::new(client);
        let mut line = String::new();
        for _ in 0..2 {
            line.clear();
            client.read_line(&mut line)?;
            daemon.write_all(line.as_bytes())?;
        }
        let last_word = format!(".{end}");
        let mut word = Vec::new();
        while word != last_word.as_bytes() {
            word.clear();
            if client.read_until(end as u8, &mut word)? == 0 {
                return Ok(());
            }
        }
        for word in words.split(' ').chain(["."]) {
            daemon.write_all(format!("{word}{end}").as_bytes())?;
        }
        let mut rest = [0; 4096];
        loop {
            let count = client.read(&mut rest)?;
            if count == 0 {
                break;
            }
            daemon.write_all(&rest[..count])?;
        }
        daemon.shutdown(Shutdown::Write)?;
        let _ = down.join();
        Ok(())
    });
    here
}

/// The clients whose option words are replaced: rsync 3.5.2 and oc-rsync.
fn clients() -> Vec<PathBuf> {
    require_upstream_rsync(UpstreamVersion::V3_5_2)
        .map(|rsync| rsync.binary().to_path_buf())
        .into_iter()
        .chain([oc_rsync_bin()])
        .collect()
}

/// Runs each client with `options`, but lets the daemon read `words`.
fn assert_words(direction: Direction, options: &[&str], words: &'static str, dest: &str) {
    assert_words_at(direction, options, words, ("", "."), dest);
}

/// [`assert_words`] for a path below the module, and the path that the hook
/// sees for it.
fn assert_words_at(
    direction: Direction,
    options: &[&str],
    words: &'static str,
    (request, path): (&str, &str),
    dest: &str,
) {
    for client in clients() {
        let cell = Cell::new();
        let config = cell.config(direction, &hook_line(&cell));
        let daemon = OcDaemon::builder(&config)
            .env("OC_RSYNC_DAEMON_SECCOMP", "0")
            .spawn()
            .expect("spawn daemon");
        let port = replace_option_words(daemon.port(), words, '\n');
        let mut command = Command::new(&client);
        command
            .args(["--protocol=29", "--timeout=20"])
            .args(options);
        let url = format!("rsync://127.0.0.1:{port}/m/{request}");
        let output = cell.finish(command, direction, &url);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let label = format!("{} {direction:?} {words}: {stderr}", client.display());
        assert_eq!(cell.dest(), dest, "{label}");
        let seen = hook_words(&cell).join(" ");
        assert_eq!(seen, format!("rsyncd {words} . {path}"), "{label}");
        // A client that waits in vain ends with 30 here.
        assert_eq!(output.status.code(), Some(0), "{label}");
    }
}

/// openrsync, the rsync of macOS, sends every option in a word of its own.
///
/// The daemon stores a pushed symlink with a prefix that disables it, because
/// the module has no chroot (clientserver.c:1110-1111).
#[test]
fn the_words_of_openrsync_are_all_read() {
    let archive = |link: &str| {
        format!(
            "f new 600 source\ng bbbb 600 source\nh older 640 dest\nl -> {link}\nx extra 640 dest\n"
        )
    };
    let words = "--server -g -l -o -p -D -r -t --dirs";
    assert_words(Push, &["-a"], words, &archive("/rsyncd-munged/f"));
    assert_words(Push, &["-rt"], "--server -r -t --dirs", UPDATED);
    assert_words(
        Push,
        &["-rtn", "--delete-before"],
        "--server --delete-before -n -r -t --dirs",
        UNTOUCHED,
    );
    let words = "--server --sender -g -l -o -p -D -r -t --dirs";
    assert_words(Pull, &["-a"], words, &archive("f"));
}

/// The value of `--timeout` may come in a word of its own. The daemon tells
/// the client which timeout is in force: the shorter of the client's and the
/// module's.
///
/// upstream: options.c:2991, clientserver.c:1333-1334, main.c:1429-1430, and
/// io.c:1876-1880 for the line that the client prints.
#[test]
fn a_timeout_value_in_a_word_of_its_own_is_read() {
    let words = "--server --sender -te.LsfxCIvu --dirs --timeout 15";
    for client in clients() {
        for (module, told) in [("timeout = 60", 15), ("timeout = 12", 12)] {
            let cell = Cell::new();
            let config = cell.config(Pull, module);
            let daemon = OcDaemon::builder(&config)
                .env("OC_RSYNC_DAEMON_SECCOMP", "0")
                .spawn()
                .expect("spawn daemon");
            let port = replace_option_words(daemon.port(), words, '\0');
            let mut command = Command::new(&client);
            command.args(["-tvv", "--dirs", "--timeout=20"]);
            let output = cell.finish(command, Pull, &format!("rsync://127.0.0.1:{port}/m/"));
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let label = format!("{} {module}: {stdout}{stderr}", client.display());
            assert_eq!(output.status.code(), Some(0), "{label}");
            let line = format!("Setting --timeout={told} to match server");
            // The client may print it behind `receiving file list ... `.
            assert!(
                stdout.lines().any(|found| found.ends_with(&line)),
                "{label}"
            );
        }
    }
}

#[test]
fn a_dry_run_of_both_sides_ends_normally() {
    for_each_pair(|pair| {
        for direction in [Push, Pull] {
            for options in [&["-rtn", "--delete"][..], &["-rtn", "--delete", "-M-n"]] {
                assert_run(pair, direction, options, "", 0, UNTOUCHED);
            }
        }
    });
}

/// The words that a pre-xfer hook found in `RSYNC_ARG<n>`, by number from 0.
fn hook_words(cell: &Cell) -> Vec<String> {
    let text = fs::read_to_string(cell.path("hook")).expect("the hook ran");
    let mut words: Vec<(usize, &str)> = text
        .lines()
        .map(|line| {
            let (number, word) = line.split_once('=').expect("number and word");
            (number.parse().expect("a number"), word)
        })
        .collect();
    words.sort_unstable();
    let numbers: Vec<usize> = words.iter().map(|(number, _)| *number).collect();
    assert_eq!(numbers, (0..words.len()).collect::<Vec<_>>(), "{words:?}");
    words.into_iter().map(|(_, word)| word.to_owned()).collect()
}

fn hook_line(cell: &Cell) -> String {
    let file = cell.path("hook");
    format!(
        "pre-xfer exec = env | sed -n s/^RSYNC_ARG//p > {}",
        file.display()
    )
}

/// The hook gets the client's words as they were sent, not as they are read.
///
/// upstream: clientserver.c:658-664 write_pre_exec_args() passes on the argv
/// of read_args().
#[test]
fn the_pre_xfer_hook_gets_the_words_as_sent() {
    let options = ["-rt", "-M-n", "-M--no-times"];
    let mut seen = Vec::new();
    for_each_pair(|pair| {
        let cell = Cell::new();
        cell.run(pair, Pull, &options, &hook_line(&cell));
        let words = hook_words(&cell);
        assert_eq!(
            words[..3],
            ["rsyncd", "--server", "--sender"],
            "{pair:?}: {words:?}"
        );
        // The path of the module follows the dot.
        assert_eq!(
            words[4..words.len() - 1],
            ["--timeout=20", "-n", "--no-times", "."],
            "{pair:?}: {words:?}"
        );
        seen.push((pair.client.is_some(), words));
    });
    // The same client sends the same words to both daemons, so the numbers and
    // the path must be the same too.
    let of_upstream: Vec<_> = seen.iter().filter(|(upstream, _)| *upstream).collect();
    assert!(
        of_upstream.windows(2).all(|pair| pair[0] == pair[1]),
        "{of_upstream:?}"
    );
}

/// A wildcard is expanded in the paths only, once for the hook and the
/// transfer, and the hook still gets the option words as sent.
///
/// upstream: io.c:1621-1644 read_args() expands what follows the `.` and
/// copies what comes before it.
#[test]
fn a_wildcard_leaves_the_words_of_the_hook_as_sent() {
    for_each_pair(|pair| {
        for (direction, option, sent, request, paths) in [
            (Pull, "-M-n", "-n", "[fg]", &["f", "g"][..]),
            (Push, "-M--no-times", "--no-times", "t*", &["tnt"]),
        ] {
            let cell = Cell::new();
            let options = ["-rt", "--protocol=33", option];
            let line = hook_line(&cell);
            let output = cell.run_request(pair, direction, &options, &line, request, || ());
            let stderr = String::from_utf8_lossy(&output.stderr);
            let label = format!("{pair:?} {direction:?} {request}: {stderr}");
            let words = hook_words(&cell);
            let dot = words.iter().position(|word| word == ".").expect("a dot");
            assert!(
                words[..dot].iter().any(|word| word == sent),
                "{label}: {words:?}"
            );
            // The matches come in the order of the directory.
            let mut seen = words[dot + 1..].to_vec();
            seen.sort();
            assert_eq!(seen, paths, "{label}");
            // The dry run changes nothing, and the push goes one level down.
            assert_eq!(cell.dest(), UNTOUCHED, "{label}");
            let pushed = cell.path("dest/tnt/f");
            if direction == Pull {
                // As in a_dry_run_of_the_daemon_alone_sends_no_file().
                assert_eq!(output.status.code(), Some(2), "{label}");
                assert!(!pushed.exists(), "{label}");
            } else {
                assert_eq!(output.status.code(), Some(0), "{label}");
                assert_eq!(fs::read_to_string(&pushed).expect("f"), "new", "{label}");
                let time = fs::metadata(&pushed).expect("stat").modified();
                let source = SystemTime::UNIX_EPOCH + Duration::from_secs(SOURCE_TIME);
                assert_ne!(time.expect("time"), source, "{label}");
                assert!(!cell.path("dest/t*").exists(), "{label}");
            }
        }
    });
    // The words of openrsync.
    let words = "--server --sender -r -t --dirs";
    assert_words_at(Pull, &["-rt"], words, ("f*", "f"), UPDATED);
    let words = "--server -r -t --dirs";
    assert_words_at(Push, &["-rt"], words, ("t*", "tnt"), UNTOUCHED);
}

/// A push goes to the path that the client names, also where the value of an
/// option is `.` and looks like the mark in front of the paths.
///
/// upstream: options.c:3675 and :3688 send the value in a word of its own.
#[test]
fn a_dot_as_an_option_value_does_not_move_the_destination() {
    for_each_pair(|pair| {
        for (option, sent) in [
            ("--temp-dir=.", "--temp-dir"),
            ("--link-dest=.", "--link-dest"),
            ("--copy-dest=.", "--copy-dest"),
        ] {
            let cell = Cell::new();
            let line = hook_line(&cell);
            let output = cell.run_request(pair, Push, &["-rt", option], &line, "tnt/", || ());
            let stderr = String::from_utf8_lossy(&output.stderr);
            let label = format!("{pair:?} {option}: {stderr}");
            assert_eq!(output.status.code(), Some(0), "{label}");
            assert_eq!(cell.dest(), UNTOUCHED, "{label}");
            let pushed = fs::read_to_string(cell.path("dest/tnt/f"));
            assert_eq!(pushed.expect("f"), "new", "{label}");
            if pair.client.is_some() {
                let words = hook_words(&cell);
                let end = [sent, ".", ".", "tnt/"];
                assert!(
                    words.ends_with(&end.map(str::to_owned)),
                    "{label}: {words:?}"
                );
            }
        }
    });
}

/// `refuse options` judges the words as sent, before they are folded.
#[test]
fn a_refused_option_is_refused_in_a_later_word() {
    for_each_pair(|pair| {
        for (module, option) in [
            ("refuse options = delete", "-M--delete"),
            ("refuse options = update", "-M-u"),
            ("refuse options = u", "-M--update"),
            ("refuse options = perms", "-M-p"),
            // Folded, this word is gone and only the letter `t` is missing.
            ("refuse options = no-times", "-M--no-times"),
        ] {
            let stderr = assert_run(pair, Push, &["-rt", option], module, 4, UNTOUCHED);
            assert!(
                stderr.contains("The server is configured to refuse"),
                "{pair:?} {module} {option}: {stderr}"
            );
        }
        let module = "refuse options = delete";
        assert_run(
            pair,
            Push,
            &["-rt", "-M-b"],
            module,
            0,
            "f new 640 source\nf~ older 640 dest\ng bbbb 640 source\nh older 640 dest\nx extra 640 dest\n",
        );
    });
}

#[test]
fn an_unknown_option_in_a_later_word_is_refused() {
    for_each_pair(|pair| {
        let stderr = assert_run(pair, Push, &["-rt", "-M-!"], "", 4, UNTOUCHED);
        assert!(
            stderr.contains("on remote machine: -!: unknown option"),
            "{pair:?}: {stderr}"
        );
    });
}

/// The hook also runs for a client whose options are refused, with the exit
/// code of the refusal.
///
/// upstream: clientserver.c:1004-1033 - the process that runs the hook waits for
/// the one that parses the options, however that one ends.
#[test]
fn the_post_xfer_hook_runs_after_an_unknown_option() {
    for_each_pair(|pair| {
        let cell = Cell::new();
        let report = cell.path("hook");
        // The report appears only when it is complete.
        let module = format!(
            "post-xfer exec = echo $RSYNC_EXIT_STATUS > {0}.new; mv {0}.new {0}",
            report.display()
        );
        // The client does not wait for the hook.
        let appears = || {
            let start = Instant::now();
            while !report.exists() {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "{pair:?}: the hook did not run"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        let output = cell.run_then(pair, Push, &["-rt", "-M-!"], &module, appears);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(4), "{pair:?}: {stderr}");
        assert_eq!(cell.dest(), UNTOUCHED, "{pair:?}: {stderr}");
        let status = fs::read_to_string(&report).expect("read the report");
        assert_eq!(status, "4\n", "{pair:?}: {stderr}");
    });
}
