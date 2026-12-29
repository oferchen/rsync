//! Process-level exit codes of the abbreviated-xattr request on a pull.
//!
//! Exit 23: a requested value that is gone when the sender answers.
//! upstream: xattrs.c:689-700 `send_xattr_request()` re-reads each requested
//! value by path; on failure `get_xattr_data()` (xattrs.c:200-243) prints the
//! `lgetxattr(...)` line, the caller prints `failed to re-read xattr`, both
//! at FERROR_XFER, and log.c:497-500 turns that into exit 23.
//!
//! The value is removed between the file list and the answer without any
//! timing: a relay between the client and the server sender removes it once
//! 1 MiB of the 32 MiB file `a` has passed. The sender answers `b`'s request
//! only after it has written all of `a`, which cannot happen until the relay
//! resumes. Measured against rsync 3.5.2 as the sender, the client prints
//! the same two lines and exits 23.
//!
//! Exit 2: a request naming an xattr the sender's list does not hold.
//! upstream: xattrs.c:765-770 `recv_xattr_request()` prints
//! `[sender] could not find xattr #%d for %s` and exits RERR_PROTOCOL. A relay
//! rewrites the generator's request for `b` from num 1 to num 5 in place (same
//! length, so the multiplex frame is unchanged). Measured against rsync 3.5.2
//! as the sender: the same line, the sender exits 2 and the client 12.
//!
//! An operand directory swapped for a symlink before the answer: 3.5.2 enters
//! it once with `change_dir()` (flist.c:677-720) and stays, so the value it
//! listed is sent. It is entered again only after an entry of another operand;
//! a daemon then refuses one that left the module. 3.5.2 `continue`s there
//! with the request unread (sender.c:628), so the pull ends with exit 12 and
//! nothing copied. oc-rsync reads the request, leaves out that one entry and
//! exits 23. The same relay swaps the directory. Each cell was measured
//! against rsync 3.5.2 as the sender.

#![cfg(all(target_os = "linux", feature = "xattr"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

const NAME: &str = "user.oc_reread";

/// Relays the server's stdio and changes the source once argv[3] bytes of the
/// server's output have passed: argv[2] is an xattr to remove from argv[1],
/// `unlink` to remove argv[1] or `unreadable` to take its permissions away,
/// or, with a `/`, the directory a symlink replacing argv[1] points to. The
/// client may leave the relay's stdio non-blocking, so both ends are set
/// blocking.
const RELAY: &str = r"import os, subprocess, sys, threading
path, change, threshold = sys.argv[1], sys.argv[2], int(sys.argv[3])
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[4:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def up():
    try:
        while True:
            b = os.read(0, 65536)
            if not b:
                break
            p.stdin.write(b)
            p.stdin.flush()
        p.stdin.close()
    except BrokenPipeError:
        pass
threading.Thread(target=up, daemon=True).start()
seen, removed, out = 0, False, p.stdout.fileno()
while True:
    b = os.read(out, 65536)
    if not b:
        break
    seen += len(b)
    if not removed and seen >= threshold:
        if '/' in change:
            os.rename(path, path + '.moved')
            os.symlink(change, path)
        elif change == 'unlink':
            os.unlink(path)
        elif change == 'unreadable':
            os.chmod(path, 0)
        else:
            os.removexattr(path, change)
        removed = True
    view = memoryview(b)
    while view:
        view = view[os.write(1, view):]
sys.exit(p.wait())
";

/// Relays the server's stdio, rewriting the generator's record for `b` -
/// NDX 2, iflags TRANSFER|IS_NEW|REPORT_XATTR, request num 1, end of list -
/// to request num 5. The record travels in one MSG_DATA frame written in one
/// call, so it is never split across reads. The server's exit code goes to
/// argv[1]; 99 there means the record never passed.
const REWRITE: &str = r"import os, subprocess, sys, threading
OLD, NEW = bytes.fromhex('0200a10100'), bytes.fromhex('0200a10500')
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
hits = []
def up():
    try:
        while True:
            b = os.read(0, 65536)
            if not b:
                break
            if not hits and OLD in b:
                b = b.replace(OLD, NEW, 1)
                hits.append(1)
            p.stdin.write(b)
            p.stdin.flush()
        p.stdin.close()
    except BrokenPipeError:
        pass
threading.Thread(target=up, daemon=True).start()
out = p.stdout.fileno()
while True:
    b = os.read(out, 65536)
    if not b:
        break
    view = memoryview(b)
    while view:
        view = view[os.write(1, view):]
rc = p.wait()
open(sys.argv[1], 'w').write(str(rc if hits else 99))
sys.exit(rc)
";

fn require_python() {
    let python = Command::new("python3")
        .arg("--version")
        .output()
        .expect("python3 must be installed: the relay runs under it");
    assert!(python.status.success(), "python3 --version failed");
}

/// A `src/` holding `b` with one 40-byte user xattr, which is abbreviated on
/// the wire and therefore requested by the generator.
fn source_with_long_xattr(root: &Path) -> (PathBuf, PathBuf) {
    let src = root.join("src");
    fs::create_dir(&src).expect("create src");
    let b = src.join("b");
    fs::write(&b, b"data").expect("write b");
    xattr::set(&b, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
    (src, b)
}

fn pull(root: &Path, rsh: &Path, src: &Path) -> (Option<i32>, String) {
    let binary = oc_rsync_bin();
    let output = Command::new(&binary)
        .current_dir(root)
        .arg("-rX")
        .arg("-e")
        .arg(rsh)
        .arg(format!("--rsync-path={}", binary.display()))
        .arg(format!("localhost:{}/", src.display()))
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("run oc-rsync");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    (output.status.code(), stderr)
}

/// The part of an exit trailer before ` at file(line) [role=version]`, which
/// names oc's own source.
fn trailer_head(line: &str) -> Option<&str> {
    line.split_once(" at ").map(|(head, _)| head)
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

#[test]
fn a_value_removed_before_the_answer_exits_23_with_upstreams_lines() {
    require_python();
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let (src, b) = source_with_long_xattr(root);
    fs::write(src.join("a"), vec![0u8; 32 << 20]).expect("write a");

    let relay = root.join("relay.py");
    fs::write(&relay, RELAY).expect("write relay");
    let rsh = root.join("rsh.sh");
    write_executable(
        &rsh,
        &format!(
            "#!/bin/sh\nshift\nexec python3 -I '{}' '{}' {NAME} 1048576 \"$@\"\n",
            relay.display(),
            b.display()
        ),
    );

    let (code, stderr) = pull(root, &rsh, &src);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(code, Some(23), "stderr:\n{stderr}");
    assert_eq!(lines.len(), 3, "stderr:\n{stderr}");
    assert_eq!(
        lines[0],
        format!(
            "rsync: [sender] get_xattr_data: lgetxattr(\"{}\",\"{NAME}\",0) failed: No data available (61)",
            b.display()
        )
    );
    assert_eq!(lines[1], format!("failed to re-read xattr {NAME} for b"));
    assert_eq!(
        trailer_head(lines[2]),
        Some(
            "oc-rsync error: some files/attrs were not transferred (see previous errors) (code 23)"
        ),
        "stderr:\n{stderr}"
    );
    assert_eq!(
        xattr::get(root.join("dst/b"), NAME).expect("read dst/b"),
        Some(Vec::new()),
        "the receiver stores the empty value it was sent, as 3.5.2 does"
    );
}

#[test]
fn a_request_for_an_unknown_xattr_exits_2_on_the_sender() {
    require_python();
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let (src, _) = source_with_long_xattr(root);

    let relay = root.join("rewrite.py");
    fs::write(&relay, REWRITE).expect("write relay");
    let server_code = root.join("server-code");
    let rsh = root.join("rsh.sh");
    write_executable(
        &rsh,
        &format!(
            "#!/bin/sh\nshift\nexec python3 -I '{}' '{}' \"$@\"\n",
            relay.display(),
            server_code.display()
        ),
    );

    let (code, stderr) = pull(root, &rsh, &src);
    let server = fs::read_to_string(&server_code).unwrap_or_else(|error| {
        panic!("no server exit from the relay: {error}; exit {code:?}, stderr:\n{stderr}")
    });
    assert_eq!(
        server, "2",
        "sender exit (99: request never rewritten); stderr:\n{stderr}"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(code, Some(12), "stderr:\n{stderr}");
    assert_eq!(lines.len(), 6, "stderr:\n{stderr}");
    assert_eq!(lines[0], "[sender] could not find xattr #5 for b");
    assert_eq!(
        trailer_head(lines[1]),
        Some("oc-rsync error: protocol incompatibility (code 2)")
    );
}

/// How the sender of a swap cell is reached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sender {
    RemoteShell,
    /// The same with `--confine-root` set to the directory that holds the
    /// operands.
    Confined,
    /// A daemon module with `use chroot = no`, over the remote shell.
    Daemon,
}

const OLD_VALUE: [u8; 40] = [b'o'; 40];
const LISTED_VALUE: [u8; 40] = [b'a'; 40];
const OUTSIDE_VALUE: [u8; 41] = [b'z'; 41];
const OTHER_VALUE: [u8; 42] = [b'r'; 42];

/// What a pull left behind: `sub/f`, and the files listed after it.
struct Pulled {
    code: Option<i32>,
    stderr: String,
    value: Vec<u8>,
    data: String,
    later_value: Vec<u8>,
    later_file: bool,
}

/// Gives the directory `path` the time `stamp`.
fn stamp_directory(path: &Path, stamp: std::time::SystemTime) {
    fs::File::open(path)
        .and_then(|dir| dir.set_modified(stamp))
        .expect("backdate a directory");
}

/// Pulls `op/`, whose `sub/f` differs from the destination's in its xattr
/// alone, and swaps `swapped`, which is `op` or `op/sub`, for a symlink to its
/// counterpart in `target` before that value is requested: `outside`, or
/// `mod/other` inside the confinement root. The 32 MiB file
/// ahead of it is in `op` too, or, with `other_operand`, in an operand of its
/// own that is named first. That one also has two files that follow `sub/f` in
/// the list: `tail/new`, and `tail/shared` with the value of `sub/f`. With
/// `new_data`, `sub/f` differs in its data as well.
fn pull_with_dir_swapped(
    sender: Sender,
    swapped: &str,
    target: &str,
    other_operand: bool,
    new_data: bool,
) -> Pulled {
    require_python();
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (file, value) in [
        ("mod/op/sub/f", &LISTED_VALUE[..]),
        ("outside/sub/f", &OUTSIDE_VALUE[..]),
        ("mod/other/sub/f", &OTHER_VALUE[..]),
        ("dst/sub/f", &OLD_VALUE[..]),
        ("mod/first/tail/shared", &LISTED_VALUE[..]),
        ("dst/tail/shared", &OLD_VALUE[..]),
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        let old = new_data && file == "dst/sub/f";
        fs::write(&path, if old { "older data" } else { "data" }).expect("write f");
        xattr::set(&path, NAME, value).expect("the temp filesystem must store user xattrs");
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(stamp))
            .expect("backdate f");
    }
    fs::write(root.join("mod/first/tail/new"), b"new").expect("write new");
    let first = if other_operand { "first" } else { "op" };
    fs::create_dir_all(root.join("mod").join(first)).expect("mkdir first");
    fs::write(root.join("mod").join(first).join("a"), vec![0u8; 32 << 20]).expect("write a");
    // A directory whose time differs is itemized too, and the sender enters its
    // operand once more for that row. The times must not depend on the second
    // in which each directory was made.
    for dir in ["op", "op/sub", "first", "first/tail"].map(|dir| Path::new("mod").join(dir)) {
        stamp_directory(&root.join(dir), stamp);
    }
    for dir in ["dst", "dst/sub", "dst/tail"] {
        stamp_directory(&root.join(dir), stamp);
    }
    let conf = root.join("rsyncd.conf");
    fs::write(
        &conf,
        format!(
            "use chroot = no\nreverse lookup = no\n[mod]\npath = {}\n",
            root.join("mod").display()
        ),
    )
    .expect("write rsyncd.conf");

    let binary = oc_rsync_bin();
    let relay = root.join("relay.py");
    fs::write(&relay, RELAY).expect("write relay");
    let server = match sender {
        Sender::RemoteShell | Sender::Confined => "\"$@\"".to_owned(),
        Sender::Daemon => format!(
            "'{}' --server --daemon '--config={}' .",
            binary.display(),
            conf.display()
        ),
    };
    let rsh = root.join("rsh.sh");
    write_executable(
        &rsh,
        &format!(
            "#!/bin/sh\nshift\nexec python3 -I '{}' '{}' '{}' 1048576 {server}\n",
            relay.display(),
            root.join("mod").join(swapped).display(),
            root.join(swapped.replacen("op", target, 1)).display(),
        ),
    );

    let operand = |name: &str| match sender {
        Sender::RemoteShell | Sender::Confined => {
            format!("localhost:{}/{name}/", root.join("mod").display())
        }
        Sender::Daemon => format!("localhost::mod/{name}/"),
    };
    let mut command = Command::new(&binary);
    command
        .current_dir(root)
        .arg("-aX")
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={}", binary.display()));
    if sender == Sender::Confined {
        command.arg(format!("-M--confine-root={}", root.join("mod").display()));
    }
    if other_operand {
        command.arg(operand("first"));
    }
    command.arg(operand("op"));
    let output = command
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("run oc-rsync");
    let code = output.status.code();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        root.join("mod").join(swapped).is_symlink(),
        "the relay never swapped {swapped}; exit {code:?}, stderr:\n{stderr}"
    );
    let value = |name: &str| {
        xattr::get(root.join("dst").join(name), NAME)
            .expect("read the attribute")
            .unwrap_or_else(|| panic!("{name} lost {NAME}; exit {code:?}, stderr:\n{stderr}"))
    };
    Pulled {
        code,
        value: value("sub/f"),
        data: fs::read_to_string(root.join("dst/sub/f")).expect("read dst/sub/f"),
        later_value: value("tail/shared"),
        later_file: root.join("dst/tail/new").exists(),
        stderr,
    }
}

#[test]
fn an_operand_swapped_after_the_list_sends_the_listed_value() {
    for sender in [Sender::RemoteShell, Sender::Daemon] {
        let pulled = pull_with_dir_swapped(sender, "op", "outside", false, false);
        assert_eq!(pulled.code, Some(0), "{sender:?}: {}", pulled.stderr);
        assert_eq!(pulled.stderr, "", "{sender:?}");
        assert_eq!(pulled.value, LISTED_VALUE, "{sender:?}");
    }
}

/// A sender that is not a daemon enters the operand again with a plain
/// `chdir()` (util1.c:1573-1577), so 3.5.2 sends the value it leads to now.
#[test]
fn an_operand_entered_again_over_a_remote_shell_is_followed() {
    let pulled = pull_with_dir_swapped(Sender::RemoteShell, "op", "outside", true, false);
    assert_eq!(pulled.code, Some(0), "stderr:\n{}", pulled.stderr);
    assert_eq!(pulled.stderr, "");
    assert_eq!(
        String::from_utf8_lossy(&pulled.value),
        String::from_utf8_lossy(&OUTSIDE_VALUE)
    );
}

/// WHY: one directory that cannot be entered again must not cost the files
/// listed after it, and nothing from where its name leads now may be sent.
/// The later file that shares the requested value still gets it: that value
/// is asked for once.
fn assert_only_the_lost_entry_is_left_out(sender: Sender, swapped: &str, new_data: bool) {
    let pulled = pull_with_dir_swapped(sender, swapped, "outside", true, new_data);
    let stderr = &pulled.stderr;
    assert_eq!(pulled.code, Some(23), "stderr:\n{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "stderr:\n{stderr}");
    // The text between the two parts is strerror(ELOOP), which differs
    // between glibc and musl.
    let name_end = if sender == Sender::Daemon {
        format!("\"{swapped}\" (in mod) failed: ")
    } else {
        format!("/mod/{swapped}\" failed: ")
    };
    assert!(
        lines[0].starts_with("rsync: [sender] change_dir \"")
            && lines[0].contains(&name_end)
            && lines[0].ends_with(" (40)"),
        "{stderr}"
    );
    assert_eq!(
        trailer_head(lines[1]),
        Some(
            "oc-rsync error: some files/attrs were not transferred (see previous errors) (code 23)"
        ),
        "{stderr}"
    );
    assert_eq!(pulled.value, OLD_VALUE, "the lost entry keeps its value");
    assert_eq!(
        pulled.data,
        if new_data { "older data" } else { "data" },
        "the lost entry keeps its data"
    );
    assert!(pulled.later_file, "a file listed later is copied");
    assert_eq!(pulled.later_value, LISTED_VALUE);
}

#[test]
fn an_attribute_change_in_an_operand_a_daemon_cannot_enter_again_is_left_out() {
    assert_only_the_lost_entry_is_left_out(Sender::Daemon, "op", false);
}

/// Differs from 3.5.2 on purpose (docs/differences-from-rsync-3.5.2.md).
#[test]
fn an_operand_that_now_leaves_the_confine_root_is_left_out() {
    assert_only_the_lost_entry_is_left_out(Sender::Confined, "op", false);
}

/// The same for a directory below the operand: its name must not lead a read
/// out of the root either.
#[test]
fn a_directory_that_now_leaves_the_confine_root_is_left_out() {
    for new_data in [false, true] {
        assert_only_the_lost_entry_is_left_out(Sender::Confined, "op/sub", new_data);
    }
}

/// WHY: the root limits what is read, not the operand, so a directory that now
/// leads elsewhere inside it is followed for the attribute, as in rsync 3.5.2
/// (xattrs.c:200-203).
#[test]
fn a_directory_that_now_leads_elsewhere_inside_the_root_is_followed() {
    let pulled = pull_with_dir_swapped(Sender::Confined, "op/sub", "mod/other", false, false);
    assert_eq!(pulled.code, Some(0), "stderr:\n{}", pulled.stderr);
    assert_eq!(pulled.stderr, "");
    assert_eq!(
        String::from_utf8_lossy(&pulled.value),
        String::from_utf8_lossy(&OTHER_VALUE)
    );
}

/// WHY: a file is opened beneath its operand (sender.c:768-782), so one with
/// new data is left out as a whole: the attribute of the other file must not
/// arrive without the data.
#[test]
fn a_file_with_new_data_is_not_sent_from_elsewhere_inside_the_root() {
    let pulled = pull_with_dir_swapped(Sender::Confined, "op/sub", "mod/other", true, true);
    let stderr = &pulled.stderr;
    assert_eq!(pulled.code, Some(23), "stderr:\n{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "stderr:\n{stderr}");
    assert!(
        lines[0].starts_with("rsync: [sender] send_files failed to open \"")
            && lines[0].contains("/mod/op/sub/f\""),
        "{stderr}"
    );
    assert_eq!(pulled.value, OLD_VALUE);
    assert_eq!(pulled.data, "older data");
    assert!(pulled.later_file, "a file listed later is copied");
    assert_eq!(pulled.later_value, LISTED_VALUE);
}

/// WHY: the root refuses what lies outside it and nothing else. An absolute
/// `--relative` source starts at `/`, above the root; `--copy-links` and a
/// list may lead through a symlink that stays inside it.
#[test]
fn a_confined_sender_reads_every_value_inside_the_root() {
    let binary = oc_rsync_bin();
    for (options, source, name) in [
        ("-aX", "op/", "sub/f"),
        ("-aXR", "op/", "ROOT/op/sub/f"),
        ("-aXL", "links/", "sub/f"),
        ("-aX --files-from=LIST", "", "ln/f"),
    ] {
        let temp = TempDir::new().expect("tempdir");
        let base = temp.path().canonicalize().expect("canonical tempdir");
        let root = base.join("root");
        let name = name.replace(
            "ROOT",
            root.to_str().expect("utf-8").trim_start_matches('/'),
        );
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for (path, value) in [
            (root.join("op/sub/f"), &LISTED_VALUE),
            (base.join("dst").join(&name), &OLD_VALUE),
        ] {
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(&path, b"data").expect("write f");
            xattr::set(&path, NAME, value).expect("the temp filesystem must store user xattrs");
            fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(stamp))
                .expect("backdate f");
        }
        fs::create_dir(root.join("links")).expect("mkdir links");
        std::os::unix::fs::symlink("../op/sub", root.join("links/sub")).expect("symlink");
        std::os::unix::fs::symlink("op/sub", root.join("ln")).expect("symlink");
        let list = base.join("list");
        fs::write(&list, "ln/f\n").expect("write list");
        let rsh = base.join("rsh.sh");
        write_executable(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n");
        let output = Command::new(&binary)
            .args(
                options
                    .replace("LIST", &list.display().to_string())
                    .split(' '),
            )
            .arg("-e")
            .arg(&rsh)
            .arg(format!("--rsync-path={}", binary.display()))
            .arg(format!("-M--confine-root={}", root.display()))
            .arg(format!("localhost:{}/{source}", root.display()))
            .arg(format!("{}/", base.join("dst").display()))
            .output()
            .expect("run oc-rsync");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{options} {source}: {stderr}"
        );
        assert_eq!(
            xattr::get(base.join("dst").join(&name), NAME).expect("read the attribute"),
            Some(LISTED_VALUE.to_vec()),
            "{options} {source}: {stderr}"
        );
    }
}

#[test]
fn a_file_in_an_operand_a_daemon_cannot_enter_again_is_left_out() {
    assert_only_the_lost_entry_is_left_out(Sender::Daemon, "op", true);
}

/// WHY: a value shared by several files is requested with the first of them
/// only. When that file cannot be opened the value has to come with the next one, as
/// rsync 3.5.2 sends it from the shared list (xattrs.c:654-706).
fn assert_the_next_file_gets_the_requested_value(change: &str, exit_code: i32) {
    require_python();
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let (src, b) = source_with_long_xattr(root);
    fs::write(src.join("a"), vec![0u8; 32 << 20]).expect("write a");
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::create_dir(root.join("dst")).expect("mkdir dst");
    for (path, value) in [
        (src.join("c"), &LISTED_VALUE),
        (root.join("dst/c"), &OLD_VALUE),
    ] {
        fs::write(&path, b"data").expect("write c");
        xattr::set(&path, NAME, value).expect("set the attribute");
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(stamp))
            .expect("backdate c");
    }
    let relay = root.join("relay.py");
    fs::write(&relay, RELAY).expect("write relay");
    let rsh = root.join("rsh.sh");
    write_executable(
        &rsh,
        &format!(
            "#!/bin/sh\nshift\nexec python3 -I '{}' '{}' {change} 1048576 \"$@\"\n",
            relay.display(),
            b.display()
        ),
    );

    let binary = oc_rsync_bin();
    let output = Command::new(&binary)
        .current_dir(root)
        .arg("-rtX")
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={}", binary.display()))
        .arg(format!("localhost:{}/", src.display()))
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("run oc-rsync");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(exit_code), "stderr:\n{stderr}");
    assert!(
        !root.join("dst/b").exists(),
        "the relay changed b too late: it was sent; stderr:\n{stderr}"
    );
    assert_eq!(
        xattr::get(root.join("dst/c"), NAME).expect("read dst/c"),
        Some(LISTED_VALUE.to_vec()),
        "stderr:\n{stderr}"
    );
}

#[test]
fn a_vanished_file_leaves_its_requested_value_to_the_next_file() {
    assert_the_next_file_gets_the_requested_value("unlink", 24);
}

/// Root opens the file whatever its mode is, so this needs a normal user.
#[test]
fn an_unreadable_file_leaves_its_requested_value_to_the_next_file() {
    let temp = TempDir::new().expect("tempdir");
    let probe = temp.path().join("probe");
    fs::write(&probe, b"").expect("write probe");
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o000)).expect("chmod probe");
    if fs::File::open(&probe).is_ok() {
        println!(
            "SKIP an_unreadable_file_leaves_its_requested_value_to_the_next_file: root opens a file of mode 000"
        );
        return;
    }
    assert_the_next_file_gets_the_requested_value("unreadable", 23);
}

/// Two operands whose directories alternate in the merged list, with enough
/// entries that the list is sent in several parts: each requested value comes
/// from the operand its entry belongs to.
#[test]
fn values_of_two_operands_in_a_list_sent_in_parts_match_the_source() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let mut expected = Vec::new();
    for dir in 0..120 {
        let operand = if dir % 2 == 0 { "one" } else { "two" };
        for file in 0..25 {
            let name = format!("d{dir:03}/f{file:02}");
            let listed = format!("{operand}/{name}/").repeat(4);
            for (tree, value) in [(operand, listed.as_str()), ("dst", OLD_TEXT)] {
                let path = root.join(tree).join(&name);
                fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
                fs::write(&path, b"data").expect("write");
                xattr::set(&path, NAME, value.as_bytes())
                    .expect("the temp filesystem must store user xattrs");
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_modified(stamp))
                    .expect("backdate");
            }
            expected.push((name, listed));
        }
    }
    let rsh = root.join("rsh.sh");
    write_executable(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n");
    let binary = oc_rsync_bin();
    let output = Command::new(&binary)
        .current_dir(root)
        .arg("-aX")
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={}", binary.display()))
        .arg(format!("localhost:{}/", root.join("one").display()))
        .arg(format!("localhost:{}/", root.join("two").display()))
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("run oc-rsync");
    assert_eq!(
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ),
        (Some(0), "".into())
    );
    for (name, listed) in expected {
        let value = xattr::get(root.join("dst").join(&name), NAME)
            .expect("read the attribute")
            .expect("the attribute is kept");
        assert_eq!(String::from_utf8_lossy(&value), listed, "{name}");
    }
}

const OLD_TEXT: &str = "the value an earlier run left, longer than the abbreviation limit";
