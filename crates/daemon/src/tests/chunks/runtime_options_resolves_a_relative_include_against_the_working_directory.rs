/// A relative `&include` / `&merge` value names a file relative to the
/// daemon's working directory, not to the including config's directory: an
/// operator who launches the daemon elsewhere gets the modules rsync 3.5.2
/// would load, not a same-named file beside the config.
///
/// upstream: params.c:413-427 include_config() - `do_stat(include, &sb)` and
/// `pm_process(include, ...)` take the value as written, and the daemon never
/// changes directory before loading its config (clientserver.c:1726-1756
/// become_daemon(), :1826 load_config()).
#[test]
fn runtime_options_resolves_a_relative_include_against_the_working_directory() {
    let config_dir = tempdir().expect("config dir");
    let launch_dir = tempdir().expect("launch dir");
    for (dir, module) in [(&config_dir, "beside_config"), (&launch_dir, "beside_cwd")] {
        fs::write(
            dir.path().join("modules.conf"),
            format!("[{module}]\npath = /srv/{module}\nuse chroot = no\n"),
        )
        .expect("write include");
        fs::write(
            dir.path().join("extra.inc"),
            format!("[{module}_merged]\npath = /srv/{module}\nuse chroot = no\n"),
        )
        .expect("write merge");
    }
    let main_path = config_dir.path().join("rsyncd.conf");
    fs::write(&main_path, "&include modules.conf\n&merge extra.inc\n").expect("write config");

    let original_cwd = std::env::current_dir().expect("cwd");
    std::env::set_current_dir(launch_dir.path()).expect("enter the launch dir");
    let parsed = RuntimeOptions::parse(&[
        OsString::from("--config"),
        main_path.as_os_str().to_os_string(),
    ]);
    std::env::set_current_dir(original_cwd).expect("restore cwd");
    let options = parsed.expect("parse config with relative include");

    let names: Vec<&str> = options
        .modules()
        .iter()
        .map(ModuleDefinition::name)
        .collect();
    assert_eq!(names, ["beside_cwd", "beside_cwd_merged"]);
}
