#[test]
fn parse_config_modules_detects_recursive_include() {
    let dir = tempdir().expect("tempdir");
    let first = dir.path().join("first.conf");
    let second = dir.path().join("second.conf");

    // File inclusion is `&include` (params.c); a bare `include` is only a
    // filter default and never opens a file, so recursion detection must be
    // exercised through the amp form.
    writeln!(
        File::create(&first).expect("create first"),
        "&include {}",
        second.display()
    )
    .expect("write first");
    writeln!(
        File::create(&second).expect("create second"),
        "&include {}",
        first.display()
    )
    .expect("write second");

    let error = parse_config_modules(&first).expect_err("recursive include should fail");
    assert!(error.message().to_string().contains("recursive include"));
}
