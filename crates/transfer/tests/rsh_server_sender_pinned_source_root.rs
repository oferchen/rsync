//! An rsh SERVER SENDER must not follow a source directory swapped for an
//! escaping symlink after the file list was built.
//!
//! The sender scans the tree first and opens file content later, so a parent
//! directory replaced in between redirects a by-path open outside the tree.
//! upstream: `rsync-3.5.2/flist.c:2978-2980` holds each explicit source root
//! by dev/ino, and `sender.c:694-704` opens content beneath that held root, so
//! the escaping component is refused and the file fails with exit 23.
//!
//! The swap is made deterministic by holding the file list back: the remote
//! shell sends the server's output through the test, which swaps the directory
//! when the name of the file in it arrives and only then passes that name on.
//! The client cannot ask for a file before it has its name, so the content open
//! comes after the swap, with and without incremental recursion.
#![cfg(unix)]
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use test_support::{
    CliOutput, LSH_STUB_BIN, LshRunnerStub, OcRsyncCliRunner, create_tempdir, require_binaries,
};

/// Bounds every wait so a stalled transfer fails the test.
const TIMEOUT: Duration = Duration::from_secs(60);
/// As long as [`SECRET`]: a sender that follows the swap sends the listed size.
const IN_TREE: &[u8] = b"in-tree-secret\n";
const SECRET: &[u8] = b"outside-secret\n";
/// The only file. It shares no prefix with `a`, so it is on the wire whole.
const NAME: &str = "scanned-last";

/// Builds `NAME` in `root/src/a` and in the escape target `root/outside`, and
/// `root/rsh`: a remote shell whose server writes to the FIFO `listed` and
/// whose client reads from the FIFO `released`.
fn fixture(root: &Path) {
    for (dir, content) in [("src/a", IN_TREE), ("outside", SECRET)] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
        fs::write(root.join(dir).join(NAME), content).expect("write file");
    }
    for name in ["listed", "released"] {
        let status = Command::new("mkfifo").arg(root.join(name)).status();
        assert!(status.expect("mkfifo").success(), "mkfifo failed");
    }
    let rsh = root.join("rsh");
    let at = root.display();
    // A background job reads /dev/null unless its input is named.
    let script = format!(
        "#!/bin/sh\nshift\nexec 3<&0\n\"$@\" <&3 >'{at}/listed' &\ncat '{at}/released'\nwait $!\n"
    );
    fs::write(&rsh, script).expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
}

/// Pulls `src/` with `root/rsh` on its own thread.
fn spawn_pull(root: &Path, recursion: &str, sandbox_off: bool) -> mpsc::Receiver<CliOutput> {
    let mut runner = OcRsyncCliRunner::new()
        .arg("-a")
        .arg(recursion)
        .arg(format!("--rsh={}", root.join("rsh").display()))
        .arg(format!(
            "--rsync-path={}",
            test_support::oc_rsync_bin().display()
        ))
        .arg(format!("localhost:{}/", root.join("src").display()))
        .arg(format!("{}/", root.join("dst").display()))
        .timeout(TIMEOUT);
    if sandbox_off {
        runner = runner
            .env("OC_RSYNC_NO_LANDLOCK", "1")
            .env("OC_RSYNC_NO_SECCOMP", "1");
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(runner.run().expect("pull run"));
    });
    rx
}

/// Passes the server's output on, and swaps `a` for an escaping symlink before
/// it releases the name of the file in it. Returns whether the swap was made.
fn swap_after_the_scan(root: &Path) -> io::Result<bool> {
    let mut from_server = File::open(root.join("listed"))?;
    let mut to_client = File::options().write(true).open(root.join("released"))?;
    let src = root.join("src");
    let mut seen = Vec::new();
    let mut swapped = false;
    let mut chunk = [0; 4096];
    loop {
        let count = from_server.read(&mut chunk)?;
        if count == 0 {
            return Ok(swapped);
        }
        seen.extend_from_slice(&chunk[..count]);
        if !swapped && seen.windows(NAME.len()).any(|name| name == NAME.as_bytes()) {
            fs::rename(src.join("a"), src.join("a.moved"))?;
            symlink("../outside", src.join("a"))?;
            swapped = true;
        }
        to_client.write_all(&chunk[..count])?;
    }
}

fn pull_with_swap(recursion: &str, sandbox_off: bool) {
    require_binaries!("oc-rsync");
    let tmp = create_tempdir();
    fixture(tmp.path());
    let done = spawn_pull(tmp.path(), recursion, sandbox_off);
    let (tx, relayed) = mpsc::channel();
    let root = tmp.path().to_path_buf();
    thread::spawn(move || tx.send(swap_after_the_scan(&root)));
    let swapped = relayed.recv_timeout(TIMEOUT).expect("relay did not finish");
    assert!(
        swapped.expect("relay"),
        "the file list never named the file"
    );
    let out = done.recv_timeout(TIMEOUT).expect("pull did not finish");

    let leaked = fs::read(tmp.path().join("dst/a").join(NAME)).ok();
    assert_ne!(
        leaked.as_deref(),
        Some(SECRET),
        "the sender followed the swapped directory out of the source tree\nstderr:\n{}",
        out.stderr_str()
    );
    out.assert_exit(23);
}

#[test]
fn rsh_sender_refuses_a_directory_swapped_after_the_scan() {
    pull_with_swap("--inc-recursive", false);
}

#[test]
fn rsh_sender_refuses_a_swapped_directory_without_incremental_recursion() {
    pull_with_swap("--no-inc-recursive", false);
}

/// The same refusal must come from the sender's own open, not from the
/// kernel sandbox layers.
#[test]
fn rsh_sender_refuses_a_swapped_directory_without_the_kernel_sandbox() {
    pull_with_swap("--inc-recursive", true);
}

#[test]
fn rsh_sender_refuses_a_swapped_directory_without_either() {
    pull_with_swap("--no-inc-recursive", true);
}

/// `from/sym-to-dir/..` stats as `other` but cleans to `from`, so the held
/// root and the scanned directory disagree. rsync 3.5.1 refuses the scan with
/// ELOOP and exits 23 with nothing transferred (3.5.0 sent `other`).
/// upstream: `rsync-3.5.2/flist.c:303-306` records the root, `flist.c:2277-2278`
/// opens the cleaned operand through it, `flist.c:325-329` refuses the changed
/// identity and `flist.c:2374` reports the per-item `opendir` failure.
#[test]
fn rsh_sender_refuses_a_parent_dir_operand_through_a_symlinked_component() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let tmp = create_tempdir();
    let base = tmp.path().join("base");
    fs::create_dir_all(base.join("from")).expect("mkdir from");
    fs::create_dir_all(base.join("other/dir_target")).expect("mkdir dir_target");
    fs::write(base.join("other/dir_target/c.txt"), b"CCC").expect("write c.txt");
    symlink("../other/dir_target", base.join("from/sym-to-dir")).expect("plant sym-to-dir");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).expect("mkdir dst");
    let stub = LshRunnerStub::locate().expect("lsh-stub located");
    let out = OcRsyncCliRunner::new()
        .arg("-a")
        .arg(format!("--rsh={}", stub.path().display()))
        .arg(format!(
            "--rsync-path={}",
            test_support::oc_rsync_bin().display()
        ))
        .arg(format!(
            "localhost:{}",
            base.join("from/sym-to-dir/..").display()
        ))
        .arg(format!("{}/", dst.display()))
        .timeout(TIMEOUT)
        .run()
        .expect("pull run");
    // The libc's own ELOOP text: glibc and musl word it differently.
    let eloop = rustix::io::Errno::LOOP.raw_os_error();
    let strerror = logging::upstream_strerror(&std::io::Error::from_raw_os_error(eloop));
    assert!(
        out.stderr_str()
            .contains(&format!("failed: {strerror} ({eloop})")),
        "the scan must fail with ELOOP\nstderr:\n{}",
        out.stderr_str()
    );
    out.assert_exit(23);
    let left: Vec<_> = fs::read_dir(&dst).expect("read dst").collect();
    assert!(left.is_empty(), "nothing may be transferred: {left:?}");
}
