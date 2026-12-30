/// An unreadable `motd file` leaves the daemon startable.
///
/// upstream: clientserver.c `exchange_protocols()` opens the motd per
/// CONNECTION. Config parsing has no motd open at all, so an unreadable motd
/// cannot stop the daemon from reaching `listen()`.
///
/// Propagating the read error here instead killed the daemon during config
/// parse - what the 3.5.0 `daemon-config-symlink` cell observes as `rsyncd
/// exited before listening`.
#[test]
fn runtime_options_unreadable_motd_is_not_fatal() {
    let dir = tempdir().expect("motd dir");
    let config_path = dir.path().join("rsyncd.conf");

    // A directory cannot be read as a file, and unlike a refused symlink it
    // fails identically on every platform and needs no second uid.
    let motd_path = dir.path().join("motd.txt");
    fs::create_dir(&motd_path).expect("motd as a directory");

    // upstream: clientserver.c:199-204 opens the value as given, so the test
    // names the motd by its absolute path.
    fs::write(
        &config_path,
        format!(
            "motd file = {}\n[docs]\npath = /srv/docs\nuse chroot = no\n",
            motd_path.display()
        ),
    )
    .expect("write config");

    let options = RuntimeOptions::parse(&[
        OsString::from("--config"),
        config_path.as_os_str().to_os_string(),
    ])
    .expect("an unreadable motd must not fail the parse");

    let mut expected = Motd::default();
    expected.set_file(Some(motd_path));
    assert_eq!(*options.motd(), expected);
    assert_eq!(options.modules().len(), 1, "the module is still configured");
}
