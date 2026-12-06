use super::common::*;
use super::*;

/// upstream: options.c:781 - only `--skip-compress` sets the list; rsync
/// reads no skip-compress environment variable, so even a value that would be
/// an invalid specification must be ignored.
#[test]
fn skip_compress_environment_variable_is_ignored() {
    let _lock = ENV_LOCK.lock().expect("env mutex poisoned");
    let _guard = EnvGuard::set("RSYNC_SKIP_COMPRESS", OsStr::new("["));
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("file.txt");
    let destination = tmp.path().join("dest.txt");
    std::fs::write(&source, b"payload").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-z"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    assert!(stdout.is_empty());
    assert!(stderr.is_empty());
    assert_eq!(std::fs::read(destination).expect("read dest"), b"payload");
}

#[test]
fn compress_level_invalid_value_reports_error() {
    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-level=fast"),
    ]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("rsync: --compress-level=fast: invalid numeric value"));
}

#[test]
fn compress_threads_invalid_value_reports_error() {
    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-threads=abc"),
    ]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("rsync: --compress-threads=abc: invalid numeric value"));
}

#[test]
fn compress_threads_negative_reports_error() {
    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-threads=-1"),
    ]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("--compress-threads=-1 must be between 0 and 64"));
}

#[test]
fn compress_level_out_of_range_is_clamped() {
    // upstream: token.c:init_compression_level() clamps out-of-range levels to
    // the codec's valid range instead of rejecting them.
    let parsed = parse_args([
        OsString::from(RSYNC),
        OsString::from("--compress-level=12"),
        OsString::from("source"),
        OsString::from("dest"),
    ])
    .expect("--compress-level=12 should clamp, not error");

    assert!(
        parsed.compress,
        "--compress-level=12 should enable compression"
    );
    assert_eq!(parsed.compress_level, Some(OsString::from("12")));
}

/// upstream: token.c:144 `add_nocompress_suffixes()` and :107 `add_suffix()`
/// have no error path - `[foo` and `[]` are a literal `[`, any byte is a
/// suffix letter - so rsync 3.5.2 runs the transfer for every value below
/// (measured: exit 0, no diagnostic).
#[test]
fn skip_compress_accepts_every_value() {
    let values = ["gz", "mp[3", "mp[]", "]", "gz,zip", "caf\u{e9}", ""]
        .into_iter()
        .map(OsString::from);
    #[cfg(unix)]
    let values = values.chain([std::os::unix::ffi::OsStringExt::from_vec(vec![0xff])]);

    for value in values {
        let tmp = test_support::create_tempdir();
        let source = tmp.path().join("file.gz");
        let destination = tmp.path().join("dest.gz");
        std::fs::write(&source, b"payload").expect("write source");
        let mut option = OsString::from("--skip-compress=");
        option.push(&value);

        let (code, stdout, stderr) = run_with_args([
            OsString::from(RSYNC),
            OsString::from("-z"),
            option,
            source.into_os_string(),
            destination.clone().into_os_string(),
        ]);

        assert_eq!(code, 0, "{value:?}: {}", String::from_utf8_lossy(&stderr));
        assert!(stdout.is_empty(), "{value:?}");
        assert!(
            stderr.is_empty(),
            "{value:?}: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(std::fs::read(destination).expect("read dest"), b"payload");
    }
}

#[test]
fn compress_flag_is_accepted_for_local_copies() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("compress.txt");
    let destination = tmp.path().join("compress.out");
    std::fs::write(&source, b"compressed").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-z"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stdout.is_empty());
    assert!(stderr.is_empty());
    assert_eq!(
        std::fs::read(destination).expect("read destination"),
        b"compressed"
    );
}

#[test]
fn compress_level_flag_is_accepted_for_local_copies() {
    let _lock = ENV_LOCK.lock().expect("env mutex poisoned");
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("compress.txt");
    let destination = tmp.path().join("compress.out");
    std::fs::write(&source, b"payload").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-level=6"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stdout.is_empty());
    assert!(stderr.is_empty());
    assert_eq!(
        std::fs::read(destination).expect("read destination"),
        b"payload"
    );
}

#[test]
fn compress_level_zero_disables_local_compression() {
    let _lock = ENV_LOCK.lock().expect("env mutex poisoned");
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("compress.txt");
    let destination = tmp.path().join("compress.out");
    std::fs::write(&source, b"payload").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-level=0"),
        OsString::from("-z"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stdout.is_empty());
    assert!(stderr.is_empty());
    assert_eq!(
        std::fs::read(destination).expect("read destination"),
        b"payload"
    );
}
