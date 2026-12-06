// upstream: token.c:232-286 set_compression() - the per-file suffix comparison
// is compiled out (`#if 0`, "No compression algorithms currently allow
// mid-stream changing of the level"), so rsync 3.5.2 compresses a file whose
// suffix is on the skip list exactly like any other. Its byte counts for `-z`
// therefore do not depend on the file name, and neither may ours.
#[test]
fn compression_does_not_depend_on_the_file_suffix() {
    let content = vec![b'A'; 16 * 1024];
    let compressed_bytes = |name: &str| {
        let temp = tempdir().expect("tempdir");
        let source = temp.path().join(name);
        let destination = temp.path().join("dest");
        fs::write(&source, &content).expect("write source");
        let operands = vec![
            source.into_os_string(),
            destination.clone().into_os_string(),
        ];
        let summary = LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().compress(true),
            )
            .expect("copy succeeds");
        assert_eq!(fs::read(&destination).expect("read dest"), content);
        assert!(summary.compression_used(), "{name} was not compressed");
        summary.compressed_bytes()
    };

    let plain = compressed_bytes("notes.txt");
    assert!(plain > 0 && plain < content.len() as u64);
    for name in ["archive.gz", "photo.JPG", "movie.mp4", "bundle.zst"] {
        assert_eq!(compressed_bytes(name), plain, "{name}");
    }
}
