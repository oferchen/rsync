/// Only `motd file` feeds the greeting: `motd` is not an rsyncd.conf
/// parameter upstream (daemon-parm.txt), so it is reported and ignored. The file
/// is named here and read later, for each connection.
#[test]
fn runtime_options_loads_motd_from_config_directives() {
    let dir = tempdir().expect("motd dir");
    let config_path = dir.path().join("rsyncd.conf");
    let motd_path = dir.path().join("motd.txt");

    fs::write(
        &config_path,
        format!(
            "motd file = {}\nmotd = Inline note\n[docs]\npath = /srv/docs\nuse chroot = no\n",
            motd_path.display()
        ),
    )
    .expect("write config");

    let options = RuntimeOptions::parse(&[
        OsString::from("--config"),
        config_path.as_os_str().to_os_string(),
    ])
    .expect("parse config with motd directives");

    let mut expected = Motd::default();
    expected.set_file(Some(motd_path));
    assert_eq!(*options.motd(), expected);
}
