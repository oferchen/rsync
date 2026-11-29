/// End-to-end test for `--safe-links` on a push to a munging daemon module.
///
/// WHY: a module with `use chroot = false` munges symlinks by default, and
/// the receiver evaluates `--safe-links` on the munged target. Munging
/// prepends `/rsyncd-munged/`, `unsafe_symlink()` refuses every absolute
/// target, so the daemon skips every symlink of the push - the in-tree ones
/// included. Creating any of them here would mean the check ran on the wire
/// target and the daemon no longer matches rsync.
///
/// Measured against rsync 3.5.2 as the daemon and as the client, in all four
/// daemon/client pairings: only the regular file arrives, and each link is
/// reported as `ignoring unsafe symlink "safe_link" ->
/// "/rsyncd-munged/file.txt"`.
///
/// # Scenario
///
/// Source (client side):
///   file.txt          (regular file, "hello")
///   safe_link         -> file.txt
///   subdir/inner_link -> ../file.txt
///   unsafe_link       -> /etc/passwd
///   escape_link       -> ../../outside.txt
///
/// Destination (daemon module, initially empty):
///   file.txt          - present
///   subdir/           - present, empty
///   every symlink     - absent
///
/// # Upstream Reference
///
/// - `clientserver.c:1074-1075` - `munge_symlinks` defaults to `!use_chroot`.
/// - `flist.c:1525-1528` - the receiver prepends `SYMLINK_PREFIX` while
///   decoding the file list.
/// - `generator.c:1988` - `safe_symlinks && unsafe_symlink(sl, fname)` reads
///   the munged target.
/// - `util1.c:1670` - every absolute target is unsafe.
#[cfg(unix)]
#[test]
fn daemon_safe_links_filters_unsafe_symlinks_on_push() {
    use std::os::unix::fs as unix_fs;

    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let temp = tempdir().expect("tempdir");

    let source_dir = temp.path().join("source");
    let source_subdir = source_dir.join("subdir");
    fs::create_dir_all(&source_subdir).expect("create source/subdir");

    fs::write(source_dir.join("file.txt"), b"hello\n").expect("write file.txt");

    // Safe symlink: relative target within the transfer tree
    unix_fs::symlink("file.txt", source_dir.join("safe_link")).expect("create safe_link");

    // Safe symlink: relative target that stays within the tree via parent traversal
    unix_fs::symlink("../file.txt", source_subdir.join("inner_link")).expect("create inner_link");

    // Unsafe symlink: absolute path outside the transfer tree
    unix_fs::symlink("/etc/passwd", source_dir.join("unsafe_link")).expect("create unsafe_link");

    // Unsafe symlink: relative path that escapes the transfer root
    unix_fs::symlink("../../outside.txt", source_dir.join("escape_link"))
        .expect("create escape_link");

    let dest_dir = temp.path().join("dest");
    fs::create_dir(&dest_dir).expect("create dest");

    let config_file = temp.path().join("rsyncd.conf");
    let config_content = format!(
        "[pushmod]\n\
         path = {}\n\
         read only = false\n\
         use chroot = false\n",
        dest_dir.display()
    );
    fs::write(&config_file, config_content).expect("write daemon config");

    let (port, held_listener) = allocate_test_port();

    let daemon_config = DaemonConfig::builder()
        .disable_default_paths()
        .arguments([
            OsString::from("--config"),
            config_file.as_os_str().to_owned(),
            OsString::from("--port"),
            OsString::from(port.to_string()),
            OsString::from("--max-sessions"),
            OsString::from("2"),
        ])
        .build();

    let (probe_stream, daemon_handle) = start_daemon(daemon_config, port, held_listener);

    // Drop the probe connection so the daemon worker finishes quickly
    drop(probe_stream);

    let mut source_arg = source_dir.clone().into_os_string();
    source_arg.push("/");
    let rsync_url = format!("rsync://127.0.0.1:{port}/pushmod/");

    let client_config = core::client::ClientConfig::builder()
        .transfer_args([source_arg, OsString::from(&rsync_url)])
        .links(true)
        .safe_links(true)
        .build();

    let result = core::client::run_client(client_config);

    match &result {
        Ok(_summary) => {}
        Err(e) => {
            drop(daemon_handle);
            panic!("safe-links client push failed: {e}");
        }
    }

    for link in [
        "safe_link",
        "subdir/inner_link",
        "unsafe_link",
        "escape_link",
    ] {
        assert!(
            dest_dir.join(link).symlink_metadata().is_err(),
            "{link} must not exist: its munged target is absolute, which \
             --safe-links refuses"
        );
    }
    assert!(
        dest_dir.join("subdir").is_dir(),
        "the directory holding a skipped symlink is still created"
    );

    let file_content = fs::read_to_string(dest_dir.join("file.txt")).expect("read file.txt");
    assert_eq!(file_content, "hello\n", "file.txt content mismatch");

    // Daemon exits after serving max_sessions connections
    drop(daemon_handle);
}
