// Comprehensive tests for --append flag behavior.
//
// The --append flag tells rsync to append data to existing partial files
// rather than re-transferring the entire file. This is useful for:
// - Resuming interrupted transfers
// - Appending to growing log files
// - Avoiding re-transfer of data that already exists
//
// Key behaviors tested:
// 1. Data is appended to existing partial files
// 2. File offset is correct after append
// 3. Works with verification (--append-verify)
// 4. Full files (dest >= source size) are not re-transferred
// 5. Empty destination files work correctly
// 6. Mismatch detection with verification
// 7. Works correctly with various file sizes

#[test]
fn append_adds_remaining_data_to_partial_file() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"complete content here").expect("write source");
    // Destination has partial content (prefix of source)
    fs::write(&destination, b"complete").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"complete content here"
    );
}

#[test]
fn append_skips_when_destination_equals_source_size() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let content = b"already complete content";
    fs::write(&source, content).expect("write source");
    fs::write(&destination, content).expect("write dest");

    // Set same mtime to trigger skip
    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source, timestamp).expect("set source mtime");
    set_file_mtime(&destination, timestamp).expect("set dest mtime");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true).times(true),
        )
        .expect("copy succeeds");

    // File should be skipped (complete)
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(fs::read(&destination).expect("read dest"), content);
}

#[test]
fn append_skips_when_destination_larger_than_source() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"short content").expect("write source");
    let original_dest = b"much longer destination file content here";
    fs::write(&destination, original_dest).expect("write larger dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // Upstream rsync: when dest >= source size in append mode, the file is skipped.
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        original_dest,
        "destination should be preserved when it is larger than source in append mode"
    );
}

#[test]
fn append_creates_file_when_destination_missing() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("new_dest.txt");

    fs::write(&source, b"new file content").expect("write source");
    // No destination file exists

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert!(destination.exists());
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"new file content"
    );
}

#[test]
fn append_handles_empty_destination() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("empty.txt");

    fs::write(&source, b"full content").expect("write source");
    fs::write(&destination, b"").expect("write empty dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), b"full content");
}

#[test]
fn append_correct_offset_with_small_partial() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let full_content = b"0123456789ABCDEFGHIJ";
    let partial_content = b"0123456789"; // First 10 bytes
    fs::write(&source, full_content).expect("write source");
    fs::write(&destination, partial_content).expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), full_content);
}

#[test]
fn append_correct_offset_with_large_partial() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    let full_content: Vec<u8> = (0..=255).cycle().take(1024 * 1024).collect();
    let partial_size = 512 * 1024;
    let partial_content = &full_content[..partial_size];

    fs::write(&source, &full_content).expect("write source");
    fs::write(&destination, partial_content).expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), full_content);
    assert_eq!(
        fs::metadata(&destination).expect("metadata").len(),
        1024 * 1024
    );
}

#[test]
fn append_one_byte_partial() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"Hello World!").expect("write source");
    fs::write(&destination, b"H").expect("write one-byte partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), b"Hello World!");
}

#[test]
fn append_almost_complete_file() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let full = b"Almost complete content";
    let partial = b"Almost complete conten"; // Missing last byte
    fs::write(&source, full).expect("write source");
    fs::write(&destination, partial).expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), full);
}

#[test]
fn append_verify_succeeds_when_prefix_matches() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"matching prefix and more data").expect("write source");
    fs::write(&destination, b"matching prefix").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"matching prefix and more data"
    );
}

#[test]
fn append_verify_appends_then_redoes_when_prefix_mismatch() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Source and destination have different content
    fs::write(&source, b"correct source content plus more").expect("write source");
    fs::write(&destination, b"WRONG partial content").expect("write mismatched dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    // Two passes, not one. A failed --append-verify is not a licence to fall
    // back to a single whole-file copy: upstream appends the tail, keeps it
    // (--append implies --inplace, options.c:3031-3042, so receiver.c:1462
    // commits even for recv_ok == 0), warns, and redoes the file in phase 2
    // against that retained partial (generator.c:3137-3176). Each pass counts
    // as a transfer, which is how the redo is observable at all - collapsing to
    // one means the retain-and-redo model is missing.
    // MEASURED against rsync 3.4.4: `Number of regular files transferred: 2`.
    assert_eq!(summary.files_copied(), 2);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"correct source content plus more"
    );
}

#[test]
fn append_verify_with_large_matching_prefix() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    // Create files larger than buffer size to test chunked verification
    let pattern = "ABCDEFGHIJ";
    let full_content = pattern.repeat(100_000); // ~1MB
    let partial_size = 500_000;
    let partial_content = &full_content[..partial_size];

    fs::write(&source, &full_content).expect("write source");
    fs::write(&destination, partial_content).expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest").len(),
        full_content.len()
    );
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        full_content.as_bytes()
    );
}

#[test]
fn append_verify_detects_corruption_in_middle() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"0123456789ABCDEFGHIJ").expect("write source");
    // Destination has corruption in the middle
    fs::write(&destination, b"01234XXX89").expect("write corrupted partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    // Corruption inside the existing prefix takes the same append -> verify ->
    // retain -> redo route as any other mismatch, so it is two passes.
    // MEASURED against rsync 3.4.4 on this exact fixture: 2 transfers,
    // `Literal data: 30 bytes`, and the retained-update WARNING on stderr.
    assert_eq!(summary.files_copied(), 2);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"0123456789ABCDEFGHIJ"
    );
}

#[test]
fn append_verify_failure_retains_the_appended_partial_for_the_redo() {
    // The load-bearing property of the whole cycle: after the verification
    // fails, the bytes the append wrote must still be on disk, because they are
    // the delta basis the second pass re-deltas against. This is what upstream
    // buys with `--append` implying `--inplace` (options.c:3031-3042), which
    // sends receiver.c:1462 down the `|| inplace` leg for recv_ok == 0.
    //
    // The check is indirect but exact: the source's second half is byte-equal to
    // the destination's second half after pass one, so if the partial were
    // discarded the redo would have nothing to match and the final file could
    // only be reconstructed as pure literal. Asserting the two-pass count plus
    // byte-correctness pins both halves of that.
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    // A prefix long enough to span several delta blocks, so the redo has real
    // matchable content in the tail the append contributed.
    let source_bytes: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let seed = vec![0u8; 20_000];
    fs::write(&source, &source_bytes).expect("write source");
    fs::write(&destination, &seed).expect("write mismatching partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(
        summary.files_copied(),
        2,
        "one append pass plus one redo pass"
    );
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        source_bytes,
        "the redo must reconstruct the file exactly"
    );
}

/// A first pass that failed its check still needs the source for the second
/// pass, so `--remove-source-files` removes it only after the pass that passed.
///
/// upstream: receiver.c:1505-1510 - only `recv_ok == 1` sends the message that
/// lets the sender remove its file.
#[test]
fn append_verify_failure_keeps_the_source_for_the_redo() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"correct source content plus more").expect("write source");
    fs::write(&destination, b"WRONG partial content").expect("write mismatched dest");

    let operands = vec![
        source.clone().into_os_string(),
        destination.clone().into_os_string(),
    ];
    let summary = LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .append_verify(true)
                .remove_source_files(true),
        )
        .expect("the second pass still finds its source");

    assert_eq!(
        summary.files_copied(),
        2,
        "one append pass plus one redo pass"
    );
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"correct source content plus more"
    );
    assert!(!source.exists(), "the pass that passed removes the source");
}

#[test]
fn append_verify_success_stays_a_single_pass() {
    // The redo must be reachable only through a real verification failure. A
    // matching prefix means the whole-file sums agree (receiver.c:725), so
    // upstream never sends MSG_REDO and the file is transferred once. Without
    // this guard a redo that fired unconditionally would still produce correct
    // bytes and go unnoticed.
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    let source_bytes: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&source, &source_bytes).expect("write source");
    fs::write(&destination, &source_bytes[..20_000]).expect("write matching partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1, "a clean append must not redo");
    assert_eq!(fs::read(&destination).expect("read dest"), source_bytes);
}

#[test]
fn plain_append_never_redoes_even_with_a_mismatching_prefix() {
    // upstream: match.c:469-483 folds the pre-existing prefix into the
    // whole-file sum only when `append_mode == 2` (--append-verify). Plain
    // --append leaves both sides summing just the appended tail, so the sums
    // always agree, no redo is ever requested, and the destination is left
    // knowingly wrong. Pinning this keeps the redo from leaking onto --append.
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"0123456789ABCDEFGHIJ").expect("write source");
    fs::write(&destination, b"01234XXX89").expect("write mismatching partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1, "--append must stay single-pass");
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"01234XXX89ABCDEFGHIJ",
        "--append keeps the wrong prefix - that is the documented trade-off"
    );

    // The prefix an append skips is neither literal nor matched. Upstream
    // accumulates `stats.matched_data` only in `matched()` (match.c:151), and
    // append mode never reaches it, so upstream reports 0 - MEASURED on this
    // shape: `oc -a --append --ignore-times --stats` over a 100 KiB prefix
    // gives upstream `Literal 102,400 / Matched 0`.
    //
    // This is the assertion that catches deriving the figure as
    // `file_size - literal_bytes`: that derivation assumes every non-literal
    // byte was matched, which is exactly what append falsifies, and it would
    // report the whole 10-byte prefix here.
    assert_eq!(
        summary.bytes_copied(),
        10,
        "only the appended tail is literal"
    );
    assert_eq!(
        summary.matched_bytes(),
        0,
        "an appended-over prefix is not matched data"
    );
}

#[test]
fn append_without_verify_blindly_appends() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Even with different content, append without verify will just append
    fs::write(&source, b"0123456789ABCDEFGHIJ").expect("write source");
    fs::write(&destination, b"WRONG DATA").expect("write wrong partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    // Without verify, it blindly appends remaining bytes from source at the
    // destination's current size. The existing destination content is preserved
    // even if it differs from the source (unlike --append-verify which detects
    // corruption and re-transfers).
    let result = fs::read(&destination).expect("read dest");
    assert_eq!(result, b"WRONG DATAABCDEFGHIJ");
}

#[test]
fn append_combined_with_times_preserves_mtime() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"timestamped content here").expect("write source");
    fs::write(&destination, b"timestamped").expect("write partial dest");

    let source_mtime = FileTime::from_unix_time(1_600_000_000, 123_456_789);
    set_file_mtime(&source, source_mtime).expect("set source mtime");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true).times(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let dest_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&destination).expect("dest metadata"));
    assert_eq!(dest_mtime.unix_seconds(), source_mtime.unix_seconds());
}

#[cfg(unix)]
#[test]
fn append_combined_with_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"content with perms").expect("write source");
    let mut perms = fs::metadata(&source).expect("metadata").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&source, perms).expect("set source perms");

    fs::write(&destination, b"content").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true).permissions(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let dest_perms = fs::metadata(&destination)
        .expect("dest metadata")
        .permissions();
    assert_eq!(dest_perms.mode() & 0o777, 0o644);
}

#[test]
fn append_with_checksum_mode() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"content to append to file").expect("write source");
    fs::write(&destination, b"content to").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true).checksum(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"content to append to file"
    );
}

#[test]
fn append_recursive_directory_with_partial_files() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dest_root = temp.path().join("dest");

    fs::create_dir_all(&source_root).expect("create source");
    fs::create_dir_all(&dest_root).expect("create dest");

    // File 1: Partial destination (should append)
    fs::write(source_root.join("file1.txt"), b"complete file one content")
        .expect("write file1 source");
    fs::write(dest_root.join("file1.txt"), b"complete file").expect("write file1 partial");

    // File 2: Complete destination (should skip if mtime matches)
    fs::write(source_root.join("file2.txt"), b"file two done").expect("write file2 source");
    fs::write(dest_root.join("file2.txt"), b"file two done").expect("write file2 complete");

    // File 3: Missing destination (should create)
    fs::write(source_root.join("file3.txt"), b"brand new file").expect("write file3 source");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // Should copy file1 (partial) and file3 (new), may copy file2 depending on mtime
    assert!(summary.files_copied() >= 2);
    assert_eq!(
        fs::read(dest_root.join("file1.txt")).expect("read file1"),
        b"complete file one content"
    );
    assert_eq!(
        fs::read(dest_root.join("file2.txt")).expect("read file2"),
        b"file two done"
    );
    assert_eq!(
        fs::read(dest_root.join("file3.txt")).expect("read file3"),
        b"brand new file"
    );
}

#[test]
fn append_nested_directory_structure() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dest_root = temp.path().join("dest");

    fs::create_dir_all(source_root.join("level1/level2")).expect("create source dirs");
    fs::create_dir_all(dest_root.join("level1/level2")).expect("create dest dirs");

    // Root level file: partial
    fs::write(source_root.join("root.txt"), b"root file complete content")
        .expect("write root source");
    fs::write(dest_root.join("root.txt"), b"root file").expect("write root partial");

    // Nested file: partial
    fs::write(
        source_root.join("level1/level2/nested.txt"),
        b"nested content in deep directory",
    )
    .expect("write nested source");
    fs::write(
        dest_root.join("level1/level2/nested.txt"),
        b"nested content",
    )
    .expect("write nested partial");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 2);
    assert_eq!(
        fs::read(dest_root.join("root.txt")).expect("read root"),
        b"root file complete content"
    );
    assert_eq!(
        fs::read(dest_root.join("level1/level2/nested.txt")).expect("read nested"),
        b"nested content in deep directory"
    );
}

#[test]
fn append_binary_data() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("binary.bin");
    let destination = temp.path().join("dest.bin");

    let full_binary: Vec<u8> = (0..=255).cycle().take(512).collect();
    let partial_binary: Vec<u8> = (0..=255).cycle().take(256).collect();

    fs::write(&source, &full_binary).expect("write binary source");
    fs::write(&destination, &partial_binary).expect("write binary partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), full_binary);
}

#[test]
fn append_verify_binary_data_with_matching_prefix() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("binary.bin");
    let destination = temp.path().join("dest.bin");

    let full_binary: Vec<u8> = (0..=255).cycle().take(1024).collect();
    let partial_binary: Vec<u8> = (0..=255).cycle().take(512).collect();

    fs::write(&source, &full_binary).expect("write binary source");
    fs::write(&destination, &partial_binary).expect("write binary partial");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), full_binary);
}

#[test]
fn append_with_empty_source_skips_when_dest_has_content() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("empty.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"").expect("write empty source");
    fs::write(&destination, b"has content").expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // Upstream rsync: dest >= source size (0), so the file is skipped in append mode.
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"has content",
        "destination should be preserved when source is empty in append mode"
    );
}

#[test]
fn append_with_empty_source_and_empty_dest() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("empty.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"").expect("write empty source");
    fs::write(&destination, b"").expect("write empty dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let _summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // Both empty: dest size (0) == source size (0), so file is transferred normally
    // (empty dest falls through to disabled mode, then normal copy)
    assert_eq!(fs::read(&destination).expect("read dest"), b"");
}

#[test]
fn append_verify_enabled_implies_append() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"full content is here").expect("write source");
    fs::write(&destination, b"full content").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // append_verify(true) should enable append mode
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"full content is here"
    );
}

#[test]
fn append_dry_run_reports_but_preserves_files() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"complete data to append").expect("write source");
    fs::write(&destination, b"complete").expect("write partial dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::DryRun,
            LocalCopyOptions::default().append(true),
        )
        .expect("dry run succeeds");

    // Dry run should report that it would copy
    assert_eq!(summary.files_copied(), 1);
    // But destination should remain unchanged
    assert_eq!(fs::read(&destination).expect("read dest"), b"complete");
}

#[test]
fn append_matches_upstream_append_semantics() {
    // This test documents the expected behavior matching upstream rsync --append.
    //
    // From the rsync man page:
    // "This causes rsync to update a file by appending data onto the end of
    //  the file, which presumes that the data that already exists on the
    //  receiving side is identical with the start of the file on the sending
    //  side. If a file needs to be transferred and its size on the receiver
    //  is the same or longer than the size on the sender, the file is skipped."
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dest_root = temp.path().join("dest");

    fs::create_dir_all(&source_root).expect("create source");
    fs::create_dir_all(&dest_root).expect("create dest");

    // Case 1: dest shorter than source -> append remaining data
    fs::write(source_root.join("case1.txt"), b"complete content").expect("write case1 src");
    fs::write(dest_root.join("case1.txt"), b"complete").expect("write case1 dst partial");

    // Case 2: dest equals source size -> skip (append mode skips when dest >= source)
    fs::write(source_root.join("case2.txt"), b"same size").expect("write case2 src");
    fs::write(dest_root.join("case2.txt"), b"same size").expect("write case2 dst");

    // Case 3: dest longer than source -> skip (upstream skips when dest >= source)
    fs::write(source_root.join("case3.txt"), b"short").expect("write case3 src");
    fs::write(dest_root.join("case3.txt"), b"much longer content").expect("write case3 dst");

    // Case 4: dest doesn't exist -> create from scratch
    fs::write(source_root.join("case4.txt"), b"new").expect("write case4 src");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // Case 1 (partial) and case 4 (new) should be copied.
    // Case 2 (equal size) and case 3 (dest larger) are skipped.
    assert!(summary.files_copied() >= 2);

    assert_eq!(
        fs::read(dest_root.join("case1.txt")).expect("case1"),
        b"complete content",
        "case1: dest shorter -> appended"
    );
    assert_eq!(
        fs::read(dest_root.join("case2.txt")).expect("case2"),
        b"same size",
        "case2: same size -> skipped, preserved"
    );
    assert_eq!(
        fs::read(dest_root.join("case3.txt")).expect("case3"),
        b"much longer content",
        "case3: dest longer -> skipped, preserved (upstream behavior)"
    );
    assert_eq!(
        fs::read(dest_root.join("case4.txt")).expect("case4"),
        b"new",
        "case4: no dest -> created"
    );
}

#[test]
fn append_skips_when_destination_exactly_equals_source_size() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Same size but different content
    fs::write(&source, b"AAAA").expect("write source");
    fs::write(&destination, b"BBBB").expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    // In append mode, equal size means skip regardless of content.
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"BBBB",
        "destination content preserved when sizes are equal in append mode"
    );
}

#[test]
fn append_skips_when_dest_one_byte_larger() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"ABC").expect("write source");
    fs::write(&destination, b"ABCD").expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"ABCD",
        "destination preserved when one byte larger"
    );
}

#[test]
fn append_verify_also_skips_when_dest_larger() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"short").expect("write source");
    fs::write(&destination, b"longer content here").expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append_verify(true),
        )
        .expect("copy succeeds");

    // append-verify should also skip when dest >= source
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"longer content here",
        "destination preserved with append-verify when dest is larger"
    );
}

#[test]
fn append_dry_run_skips_when_dest_larger() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"small").expect("write source");
    fs::write(&destination, b"bigger destination file").expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::DryRun,
            LocalCopyOptions::default().append(true),
        )
        .expect("dry run succeeds");

    // Dry run should also report skip
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"bigger destination file"
    );
}

#[test]
fn append_skip_preserves_large_destination() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    // Small source, large destination
    let source_content = vec![0xABu8; 100];
    let dest_content: Vec<u8> = (0..=255).cycle().take(1024 * 512).collect();

    fs::write(&source, &source_content).expect("write source");
    fs::write(&destination, &dest_content).expect("write dest");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().append(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 0);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        dest_content,
        "large destination file preserved in append skip"
    );
}

#[test]
fn append_recursive_skips_completed_files() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dest_root = temp.path().join("dest");

    fs::create_dir_all(&source_root).expect("create source");
    fs::create_dir_all(&dest_root).expect("create dest");

    // File 1: dest shorter -> append
    fs::write(source_root.join("partial.txt"), b"full content of file")
        .expect("write partial source");
    fs::write(dest_root.join("partial.txt"), b"full content").expect("write partial dest");

    // File 2: dest equal size -> skip
    fs::write(source_root.join("equal.txt"), b"equal").expect("write equal source");
    fs::write(dest_root.join("equal.txt"), b"equal").expect("write equal dest");

    // File 3: dest larger -> skip
    fs::write(source_root.join("larger.txt"), b"sm").expect("write small source");
    fs::write(dest_root.join("larger.txt"), b"larger_dest_content").expect("write larger dest");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().append(true),
    )
    .expect("copy succeeds");

    // Partial file should be completed
    assert_eq!(
        fs::read(dest_root.join("partial.txt")).expect("read partial"),
        b"full content of file"
    );
    // Equal size should be preserved
    assert_eq!(
        fs::read(dest_root.join("equal.txt")).expect("read equal"),
        b"equal"
    );
    // Larger dest should be preserved
    assert_eq!(
        fs::read(dest_root.join("larger.txt")).expect("read larger"),
        b"larger_dest_content",
        "larger destination skipped in append mode"
    );
}
