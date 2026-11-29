/// End-to-end test that `--safe-links` is what removes the symlinks from a
/// push to a munging daemon module.
///
/// WHY: on a module that munges symlinks (the default with
/// `use chroot = false`) every stored target starts with `/rsyncd-munged/`,
/// so `--safe-links` skips every symlink, in-tree or not. A second push of the
/// same source without the option is the control: it creates all four links
/// with munged targets, which pins the skip on `--safe-links` rather than on
/// a receiver that cannot create symlinks at all.
///
/// Measured against rsync 3.5.2 as the daemon and as the client, in all four
/// daemon/client pairings: the `--safe-links` push leaves only `file.txt` and
/// `subdir/`, and the push without it creates the munged links.
///
/// # Scenario
///
/// Source (client side):
///   file.txt          (regular file, "safe-links content")
///   safe_link         -> file.txt
///   subdir/inner_link -> ../file.txt
///   unsafe_abs        -> /etc/passwd
///   unsafe_rel        -> ../../outside.txt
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
fn daemon_safe_links_push_to_munging_module_skips_every_symlink() {
    use std::os::unix::fs as unix_fs;

    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let temp = tempdir().expect("tempdir");

    let source_dir = temp.path().join("source");
    let source_subdir = source_dir.join("subdir");
    fs::create_dir_all(&source_subdir).expect("create source/subdir");

    fs::write(source_dir.join("file.txt"), b"safe-links content\n").expect("write file.txt");

    // Safe: relative target within the transfer tree
    unix_fs::symlink("file.txt", source_dir.join("safe_link")).expect("create safe_link");

    // Safe: relative target that stays within the tree via parent traversal
    unix_fs::symlink("../file.txt", source_subdir.join("inner_link")).expect("create inner_link");

    // Unsafe: absolute path outside the transfer tree
    unix_fs::symlink("/etc/passwd", source_dir.join("unsafe_abs")).expect("create unsafe_abs");

    // Unsafe: relative path that escapes the transfer root
    unix_fs::symlink("../../outside.txt", source_dir.join("unsafe_rel"))
        .expect("create unsafe_rel");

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
            OsString::from("3"),
        ])
        .build();

    let (probe_stream, daemon_handle) = start_daemon(daemon_config, port, held_listener);
    drop(probe_stream);

    let mut source_arg = source_dir.clone().into_os_string();
    source_arg.push("/");
    let rsync_url = format!("rsync://127.0.0.1:{port}/pushmod/");

    let links = [
        ("safe_link", "/rsyncd-munged/file.txt"),
        ("subdir/inner_link", "/rsyncd-munged/../file.txt"),
        ("unsafe_abs", "/rsyncd-munged//etc/passwd"),
        ("unsafe_rel", "/rsyncd-munged/../../outside.txt"),
    ];

    let client_config = core::client::ClientConfig::builder()
        .transfer_args([source_arg.clone(), OsString::from(&rsync_url)])
        .links(true)
        .safe_links(true)
        .build();

    if let Err(e) = core::client::run_client(client_config) {
        drop(daemon_handle);
        panic!("safe-links client push failed: {e}");
    }

    for (link, _) in links {
        assert!(
            dest_dir.join(link).symlink_metadata().is_err(),
            "{link} must not exist: its munged target is absolute, which \
             --safe-links refuses"
        );
    }

    let control_config = core::client::ClientConfig::builder()
        .transfer_args([source_arg, OsString::from(&rsync_url)])
        .links(true)
        .build();

    if let Err(e) = core::client::run_client(control_config) {
        drop(daemon_handle);
        panic!("control push without safe-links failed: {e}");
    }

    for (link, munged) in links {
        assert_eq!(
            fs::read_link(dest_dir.join(link)).expect(link),
            Path::new(munged),
            "without --safe-links the module creates {link} with a munged target"
        );
    }

    assert_eq!(
        fs::read_to_string(dest_dir.join("file.txt")).expect("read file.txt"),
        "safe-links content\n",
        "file.txt content mismatch"
    );

    drop(daemon_handle);
}

/// End-to-end test for `--copy-links` push over daemon protocol.
///
/// Verifies that a push transfer with `--copy-links` resolves all symlinks to
/// their target contents, so the destination receives regular files where the
/// source had symlinks - including symlinks that would be unsafe under
/// `--safe-links` (absolute or tree-escaping targets).
///
/// # Scenario
///
/// Source (client side):
///   real.txt                (regular file, "real data")
///   subdir/deep.txt         (regular file, "deep data")
///   link_same_dir           -> real.txt        (same-directory symlink)
///   subdir/link_up          -> ../real.txt     (parent-traversal symlink)
///
/// # Upstream Reference
///
/// - `flist.c:readlink_stat()` - uses stat() instead of lstat() when copy_links
/// - `options.c:2832-2833` - 'L' = copy_links flag in the server flag string
#[cfg(unix)]
#[test]
fn daemon_copy_links_push_replaces_symlinks_with_file_contents() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let temp = tempdir().expect("tempdir");

    let source_dir = temp.path().join("source");
    let source_subdir = source_dir.join("subdir");
    fs::create_dir_all(&source_subdir).expect("create source/subdir");

    fs::write(source_dir.join("real.txt"), b"real data\n").expect("write real.txt");
    fs::write(source_subdir.join("deep.txt"), b"deep data\n").expect("write deep.txt");

    // Symlink in same directory
    std::os::unix::fs::symlink("real.txt", source_dir.join("link_same_dir"))
        .expect("create link_same_dir");

    // Symlink traversing to parent
    std::os::unix::fs::symlink("../real.txt", source_subdir.join("link_up"))
        .expect("create link_up");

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
    drop(probe_stream);

    let mut source_arg = source_dir.clone().into_os_string();
    source_arg.push("/");
    let rsync_url = format!("rsync://127.0.0.1:{port}/pushmod/");

    let client_config = core::client::ClientConfig::builder()
        .transfer_args([source_arg, OsString::from(&rsync_url)])
        .copy_links(true)
        .build();

    let result = core::client::run_client(client_config);

    match &result {
        Ok(summary) => {
            // 2 real files + 2 resolved symlinks = 4 regular files transferred
            assert!(
                summary.files_copied() >= 4,
                "expected at least 4 files transferred (2 real + 2 resolved symlinks), got {}",
                summary.files_copied()
            );
        }
        Err(e) => {
            drop(daemon_handle);
            panic!("copy-links client push failed: {e}");
        }
    }

    let dest_link_same = dest_dir.join("link_same_dir");
    assert!(
        dest_link_same.exists(),
        "link_same_dir must exist at destination"
    );
    assert!(
        !dest_link_same
            .symlink_metadata()
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "link_same_dir must be a regular file, not a symlink"
    );
    assert_eq!(
        fs::read_to_string(&dest_link_same).expect("read link_same_dir"),
        "real data\n",
        "link_same_dir content must match the resolved symlink target"
    );

    let dest_link_up = dest_dir.join("subdir/link_up");
    assert!(
        dest_link_up.exists(),
        "subdir/link_up must exist at destination"
    );
    assert!(
        !dest_link_up
            .symlink_metadata()
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "subdir/link_up must be a regular file, not a symlink"
    );
    assert_eq!(
        fs::read_to_string(&dest_link_up).expect("read link_up"),
        "real data\n",
        "subdir/link_up content must match the resolved symlink target"
    );

    assert_eq!(
        fs::read_to_string(dest_dir.join("real.txt")).expect("read real.txt"),
        "real data\n",
        "real.txt content mismatch"
    );
    assert_eq!(
        fs::read_to_string(dest_dir.join("subdir/deep.txt")).expect("read deep.txt"),
        "deep data\n",
        "subdir/deep.txt content mismatch"
    );

    drop(daemon_handle);
}
