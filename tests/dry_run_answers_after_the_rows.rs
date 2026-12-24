//! The receiver of a dry run does not wait for the answer to its newest row,
//! and writes the end mark right behind its last one.
//!
//! openrsync, the stock rsync of macOS, answers a row only once it has read
//! the next one or the end mark. A receiver that waits for each answer hangs
//! with it. The sender here holds its answers back too, at protocol 29 like
//! openrsync, as the client of a push and as the daemon of a pull.
//!
//! upstream: generator.c:2917-2919 - generate_files() writes `NDX_DONE` right
//! after the last row.
#![cfg(unix)]

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, SystemTime};

use test_support::oc_daemon::OcDaemon;
use test_support::oc_rsync_bin;
use test_support::upstream_compat::{UpstreamVersion, require_upstream_rsync};

const LIST_TIME: u32 = 1_000_000_000;
/// Ends a test that fails; a run that works never waits this long.
const STUCK: Duration = Duration::from_secs(20);

const DONE: i32 = -1;
/// The `NDX_DONE`s of a protocol 29 receiver: three phases and the goodbye.
const DONES: usize = 4;

/// upstream: rsync.h:245-260 `ITEM_*`.
const REPORT_TIME: u16 = 0x0008;
const REPORT_SIZE: u16 = 0x0004;
const IS_NEW: u16 = 0x2000;
const LOCAL_CHANGE: u16 = 0x4000;
const TRANSFER: u16 = 0x8000;

const DIRECTORY: u32 = 0o040_755;
const FILE: u32 = 0o100_644;

/// Which answers the sender keeps back.
#[derive(Clone, Copy, Debug)]
enum Hold {
    /// Every one, until the end mark.
    All,
    /// The one to the newest row, until the next row, like openrsync.
    Newest,
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// `--daemon` on a TCP socket.
    Tcp,
    /// `--server --daemon` on standard input and output.
    StdioDaemon,
    /// `--server` on standard input and output.
    RemoteShell,
}

/// The sender's end of a protocol 29 connection. The server's output is
/// multiplexed, the client's is not.
struct Sender<'a> {
    stream: &'a mut dyn Stream,
    is_server: bool,
    /// Bytes read and not yet used.
    data: Vec<u8>,
}

impl<'a> Sender<'a> {
    fn new(stream: &'a mut dyn Stream, is_server: bool) -> Self {
        Self {
            stream,
            is_server,
            data: Vec::new(),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.is_server {
            return self.stream.write_all(bytes);
        }
        for piece in bytes.chunks(0xffff) {
            // MPLEX_BASE + MSG_DATA
            let header = (7 << 24) | piece.len() as u32;
            let mut frame = header.to_le_bytes().to_vec();
            frame.extend(piece);
            self.stream.write_all(&frame)?;
        }
        Ok(())
    }

    /// Reads until `data` holds `len` bytes.
    fn fill(&mut self, len: usize) -> io::Result<()> {
        while self.data.len() < len {
            let mut word = [0u8; 4];
            if self.is_server {
                self.stream.read_exact(&mut word[..1])?;
                self.data.push(word[0]);
                continue;
            }
            self.stream.read_exact(&mut word)?;
            let header = u32::from_le_bytes(word);
            let mut payload = vec![0u8; (header & 0x00ff_ffff) as usize];
            self.stream.read_exact(&mut payload)?;
            if header >> 24 != 7 {
                let text = String::from_utf8_lossy(&payload).into_owned();
                return Err(io::Error::other(format!("message: {text}")));
            }
            self.data.extend(payload);
        }
        Ok(())
    }

    /// upstream: flist.c:704 send_file_entry(), flist.c:2750 send_file_list()
    fn send_list(&mut self, entries: &[Entry]) -> io::Result<()> {
        const LONG_NAME: u8 = 1 << 6;
        let mut list = Vec::new();
        for (name, size, mode) in entries {
            list.push(LONG_NAME);
            list.extend((name.len() as u32).to_le_bytes());
            list.extend(name.as_bytes());
            list.extend(size.to_le_bytes());
            list.extend(LIST_TIME.to_le_bytes());
            list.extend(mode.to_le_bytes());
        }
        list.push(0);
        // No I/O error.
        list.extend(0u32.to_le_bytes());
        self.write(&list)
    }

    /// Answers the rows of a dry run to its end, and returns them.
    ///
    /// upstream: sender.c:540-549 - an end mark for each one read; main.c:329
    /// handle_stats() - a server then sends five totals
    fn answer(&mut self, hold: Hold) -> io::Result<Vec<(i32, u16)>> {
        let mut rows = Vec::new();
        let mut held = Vec::new();
        let mut dones = 0;
        while dones < DONES {
            self.fill(4)?;
            let ndx = i32::from_le_bytes(self.data[..4].try_into().expect("four bytes"));
            if ndx == DONE {
                self.data.drain(..4);
                dones += 1;
                // The goodbye gets no answer.
                if dones < DONES {
                    held.extend(DONE.to_le_bytes());
                    if dones == DONES - 1 && self.is_server {
                        held.extend([0u8; 5 * 4]);
                    }
                    self.write(&std::mem::take(&mut held))?;
                }
                continue;
            }
            assert_eq!(dones, 0, "row {ndx} after the end mark");
            self.fill(6)?;
            if matches!(hold, Hold::Newest) && !held.is_empty() {
                self.write(&std::mem::take(&mut held))?;
            }
            rows.push((ndx, u16::from_le_bytes([self.data[4], self.data[5]])));
            held.extend(self.data.drain(..6));
        }
        Ok(rows)
    }
}

/// Name, size and mode.
type Entry = (String, u32, u32);

/// A running server and the client's end of its connection.
struct Server {
    stream: Box<dyn Stream>,
    child: Option<Child>,
    /// Stops the daemon when dropped.
    _daemon: Option<OcDaemon>,
}

impl Server {
    fn start(program: &Path, kind: Kind, root: &Path) -> Self {
        let config = root.join("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "log file = {}\nuse chroot = no\n[m]\npath = {}\nread only = no\n",
                root.join("log").display(),
                root.join("dest").display(),
            ),
        )
        .expect("write config");
        if matches!(kind, Kind::Tcp) {
            let daemon = OcDaemon::builder(&config)
                .env("OC_RSYNC_DAEMON_SECCOMP", "0")
                .spawn()
                .expect("spawn daemon");
            let stream = TcpStream::connect(("127.0.0.1", daemon.port())).expect("connect");
            stream.set_read_timeout(Some(STUCK)).expect("read timeout");
            return Self {
                stream: Box::new(stream),
                child: None,
                _daemon: Some(daemon),
            };
        }
        let (ours, theirs) = UnixStream::pair().expect("socket pair");
        ours.set_read_timeout(Some(STUCK)).expect("read timeout");
        let mut command = Command::new(program);
        if matches!(kind, Kind::StdioDaemon) {
            command
                .args(["--server", "--daemon"])
                .arg(format!("--config={}", config.display()))
                .arg(".");
        } else {
            command.args(["--server", "-ntr", "."]);
            command.arg(format!("{}/", root.join("dest").display()));
        }
        let child = command
            .env("OC_RSYNC_DAEMON_SECCOMP", "0")
            .stdin(OwnedFd::from(theirs.try_clone().expect("clone")))
            .stdout(OwnedFd::from(theirs))
            .spawn()
            .expect("spawn server");
        Self {
            stream: Box::new(ours),
            child: Some(child),
            _daemon: None,
        }
    }

    /// Agrees on protocol 29 and reads the checksum seed.
    fn greet(&mut self, kind: Kind) -> io::Result<()> {
        let mut word = [0u8; 4];
        if matches!(kind, Kind::RemoteShell) {
            self.stream.write_all(&29u32.to_le_bytes())?;
            self.stream.read_exact(&mut word)?;
        } else {
            read_line(&mut *self.stream)?;
            self.stream.write_all(b"@RSYNCD: 29\nm\n")?;
            let answer = read_line(&mut *self.stream)?;
            assert_eq!(answer, "@RSYNCD: OK\n");
            self.stream.write_all(b"--server\n-ntr\n.\nm/\n\n")?;
        }
        self.stream.read_exact(&mut word)
    }

    fn end(self) {
        drop(self.stream);
        if let Some(mut child) = self.child {
            let status = child.wait().expect("wait for the server");
            assert!(status.success(), "{status}");
        }
    }
}

fn read_line(stream: &mut dyn Stream) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while byte[0] != b'\n' {
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// A destination that holds one old file, `f`.
fn destination() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let dest = temp.path().join("dest");
    fs::create_dir(&dest).expect("create dest");
    fs::write(dest.join("f"), "older").expect("write f");
    let list_time = SystemTime::UNIX_EPOCH + Duration::from_secs(LIST_TIME.into());
    fs::File::open(dest.join("f"))
        .and_then(|file| file.set_modified(list_time))
        .expect("set the time of f");
    temp
}

fn assert_untouched(root: &Path) {
    let dest = root.join("dest");
    let names: Vec<_> = fs::read_dir(&dest)
        .expect("read dest")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["f"], "a dry run creates nothing");
    assert_eq!(fs::read(dest.join("f")).expect("read f"), b"older");
}

fn with_root(entries: &[Entry]) -> Vec<Entry> {
    let mut list = vec![(".".to_owned(), 0, DIRECTORY)];
    list.extend_from_slice(entries);
    list
}

/// Runs a dry-run push of `entries` below `.` and returns the rows.
fn push(program: &Path, kind: Kind, entries: &[Entry], hold: Hold) -> Vec<(i32, u16)> {
    let root = destination();
    let mut server = Server::start(program, kind, root.path());
    let rows = server
        .greet(kind)
        .and_then(|()| {
            let mut sender = Sender::new(&mut *server.stream, false);
            sender.send_list(&with_root(entries))?;
            sender.answer(hold)
        })
        .unwrap_or_else(|err| panic!("{} {kind:?} {hold:?}: {err}", program.display()));
    server.end();
    assert_untouched(root.path());
    rows
}

/// Serves one pull as a protocol 29 daemon.
fn serve(listener: &TcpListener, entries: &[Entry], hold: Hold) -> io::Result<Vec<(i32, u16)>> {
    let (mut stream, _) = listener.accept()?;
    stream.set_read_timeout(Some(STUCK))?;
    stream.write_all(b"@RSYNCD: 29\n")?;
    read_line(&mut stream)?;
    assert_eq!(read_line(&mut stream)?, "m\n");
    stream.write_all(b"@RSYNCD: OK\n")?;
    while read_line(&mut stream)? != "\n" {}
    // The checksum seed.
    stream.write_all(&7u32.to_le_bytes())?;
    let mut sender = Sender::new(&mut stream, true);
    // An empty filter list.
    sender.fill(4)?;
    assert_eq!(sender.data.split_off(0), [0; 4]);
    sender.send_list(&with_root(entries))?;
    sender.answer(hold)
}

/// Runs a dry-run pull of `entries` below `.` and returns the rows.
fn pull(program: &Path, entries: &[Entry], hold: Hold) -> Vec<(i32, u16)> {
    let root = destination();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (rows, output): (_, Output) = thread::scope(|scope| {
        let client = scope.spawn(|| {
            Command::new(program)
                .args(["-rtn", &format!("rsync://127.0.0.1:{port}/m/")])
                .arg(format!("{}/", root.path().join("dest").display()))
                .output()
                .expect("run client")
        });
        let rows = serve(&listener, entries, hold);
        (rows, client.join().expect("client thread"))
    });
    let stderr = String::from_utf8_lossy(&output.stderr);
    let label = format!("{} pull {hold:?}: {stderr}", program.display());
    let rows = rows.unwrap_or_else(|err| panic!("{label}{err}"));
    assert_eq!(output.status.code(), Some(0), "{label}");
    assert_untouched(root.path());
    rows
}

/// The programs under test: rsync 3.5.2 first, so that an expectation it does
/// not meet fails there. Its standalone daemon differs from its stdio daemon
/// only in the accept loop.
fn programs() -> Vec<(PathBuf, &'static [Kind])> {
    let mut programs: Vec<(PathBuf, &'static [Kind])> = Vec::new();
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        programs.push((
            upstream.binary().to_path_buf(),
            &[Kind::StdioDaemon, Kind::RemoteShell],
        ));
    }
    programs.push((
        oc_rsync_bin(),
        &[Kind::Tcp, Kind::StdioDaemon, Kind::RemoteShell],
    ));
    programs
}

/// Runs `entries` on every route and compares the rows.
fn assert_rows(entries: &[Entry], hold: Hold, expected: &[(i32, u16)]) {
    for (program, kinds) in programs() {
        for &kind in kinds {
            assert!(
                push(&program, kind, entries, hold) == expected,
                "{} {kind:?} {hold:?}: other rows than expected",
                program.display()
            );
        }
        assert!(
            pull(&program, entries, hold) == expected,
            "{} pull {hold:?}: other rows than expected",
            program.display()
        );
    }
}

/// The root's own row: its time differs from the one in the list.
const ROOT: (i32, u16) = (0, REPORT_TIME);

fn new_files(count: i32) -> (Vec<Entry>, Vec<(i32, u16)>) {
    let files = (0..count).map(|n| (format!("g{n:05}"), 3, FILE)).collect();
    let mut rows = vec![ROOT];
    rows.extend((1..=count).map(|ndx| (ndx, TRANSFER | IS_NEW)));
    (files, rows)
}

#[test]
fn a_sender_may_answer_only_after_the_end_mark() {
    let unchanged = ("f".to_owned(), 5, FILE);
    let changed = ("f".to_owned(), 3, FILE);
    let new_directory = ("d".to_owned(), 0, DIRECTORY);
    assert_rows(&[unchanged], Hold::All, &[ROOT]);
    assert_rows(&[changed], Hold::All, &[ROOT, (1, TRANSFER | REPORT_SIZE)]);
    assert_rows(
        &[new_directory],
        Hold::All,
        &[ROOT, (1, LOCAL_CHANGE | IS_NEW)],
    );
    let (files, rows) = new_files(5);
    assert_rows(&files, Hold::All, &rows);
}

/// WHY: the rows fill more than the buffers of a pipe, so the receiver has to
/// read answers on the way, but never the one that is kept back.
#[test]
fn a_sender_may_keep_back_the_newest_answer_of_20000() {
    let (files, rows) = new_files(20_000);
    assert_rows(&files, Hold::Newest, &rows);
}
