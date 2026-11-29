/// End-to-end test for `--safe-links` on a push to a daemon module that
/// sanitizes symlink targets instead of munging them.
///
/// WHY: the receiver evaluates `--safe-links` on the target as stored in its
/// file list, not on the wire bytes. A module with `use chroot = false` and
/// `munge symlinks = false` sanitizes every received target while decoding
/// the file list (flist.c:1557), which strips the leading `/` and every `..`
/// that would climb above the module root. By the time the generator runs
/// `unsafe_symlink()` (generator.c:1988) the stored target is relative and
/// in-tree, so no link is skipped and none can resolve outside the module.
/// This cell fails if the check moves ahead of the sanitize step (the links
/// with rewritten targets would vanish) or if the sanitize step is lost (the
/// targets would be stored verbatim).
///
/// Measured against rsync 3.5.2 as the daemon and as the client, in all four
/// daemon/client pairings: the trees are identical to the one asserted here.
///
/// # Scenario
///
/// Source (client side) and what the daemon module stores:
///   file.txt          (regular file, "hello")
///   subdir/deep.txt   (regular file, "deep")
///   safe_link         -> file.txt           stored as file.txt
///   subdir/inner_link -> ../file.txt        stored as ../file.txt
///   subdir/peer_link  -> deep.txt           stored as deep.txt
///   unsafe_link       -> /etc/passwd        stored as etc/passwd
///   escape_link       -> ../../outside.txt  stored as outside.txt
///   subdir/deep_esc   -> ../../outside.txt  stored as ../outside.txt
///
/// # Upstream Reference
///
/// - `clientserver.c:1071-1075` - `sanitize_paths` is set for a module whose
///   path survives the chroot; `munge_symlinks` comes from the module.
/// - `flist.c:1557` - `sanitize_path(bp, bp, "", lastdir_depth, SP_DEFAULT)`
///   rewrites the target when `sanitize_paths && !munge_symlinks`.
/// - `generator.c:1988` - `safe_symlinks && unsafe_symlink(sl, fname)` reads
///   the stored target.
/// - `util1.c:1664` - `unsafe_symlink(dest, src)` classification.
#[cfg(unix)]
#[test]
fn daemon_safe_links_receive() {
    use std::os::unix::fs as unix_fs;

    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let temp = tempdir().expect("tempdir");

    let source_dir = temp.path().join("source");
    let source_subdir = source_dir.join("subdir");
    fs::create_dir_all(&source_subdir).expect("create source/subdir");

    fs::write(source_dir.join("file.txt"), b"hello\n").expect("write file.txt");
    fs::write(source_subdir.join("deep.txt"), b"deep\n").expect("write deep.txt");

    // Safe symlink: relative target within the transfer tree
    unix_fs::symlink("file.txt", source_dir.join("safe_link")).expect("create safe_link");

    // Safe symlink: relative target that stays within the tree via parent traversal
    unix_fs::symlink("../file.txt", source_subdir.join("inner_link")).expect("create inner_link");

    // Safe symlink: sibling file in the same subdirectory
    unix_fs::symlink("deep.txt", source_subdir.join("peer_link")).expect("create peer_link");

    // Unsafe symlink: absolute path outside the transfer tree
    unix_fs::symlink("/etc/passwd", source_dir.join("unsafe_link")).expect("create unsafe_link");

    // Unsafe symlink: relative path that escapes the transfer root
    unix_fs::symlink("../../outside.txt", source_dir.join("escape_link"))
        .expect("create escape_link");

    // Unsafe symlink: relative path that escapes from a subdirectory
    unix_fs::symlink("../../outside.txt", source_subdir.join("deep_esc")).expect("create deep_esc");

    let dest_dir = temp.path().join("dest");
    fs::create_dir(&dest_dir).expect("create dest");

    let config_file = temp.path().join("rsyncd.conf");
    let config_content = format!(
        "[recvmod]\n\
         path = {}\n\
         read only = false\n\
         use chroot = false\n\
         munge symlinks = false\n",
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
    let rsync_url = format!("rsync://127.0.0.1:{port}/recvmod/");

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
            panic!("safe-links daemon receive failed: {e}");
        }
    }

    let stored = |name: &str| fs::read_link(dest_dir.join(name)).expect(name);

    assert_eq!(
        stored("safe_link"),
        Path::new("file.txt"),
        "an in-tree target is stored unchanged"
    );
    assert_eq!(
        stored("subdir/inner_link"),
        Path::new("../file.txt"),
        "a parent step that stays inside the module is stored unchanged"
    );
    assert_eq!(
        stored("subdir/peer_link"),
        Path::new("deep.txt"),
        "a sibling target is stored unchanged"
    );
    assert_eq!(
        stored("unsafe_link"),
        Path::new("etc/passwd"),
        "an absolute target is made relative to the module root before \
         --safe-links reads it, so the link is created"
    );
    assert_eq!(
        stored("escape_link"),
        Path::new("outside.txt"),
        "parent steps above the module root are dropped before --safe-links \
         reads the target, so the link is created"
    );
    assert_eq!(
        stored("subdir/deep_esc"),
        Path::new("../outside.txt"),
        "only the parent step that stays inside the module survives"
    );

    let file_content = fs::read_to_string(dest_dir.join("file.txt")).expect("read file.txt");
    assert_eq!(file_content, "hello\n", "file.txt content mismatch");

    let deep_content =
        fs::read_to_string(dest_dir.join("subdir/deep.txt")).expect("read subdir/deep.txt");
    assert_eq!(deep_content, "deep\n", "subdir/deep.txt content mismatch");

    // Daemon exits after serving max_sessions connections
    drop(daemon_handle);
}
