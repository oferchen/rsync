// Which runs hash whole files for a batch's file list, and with what digest.
//
// Every other run must get `None`: it then compares `--checksum` pairs in
// blocks and hashes nothing it does not compare.

fn batch_checksum_for(protocol: i32, checksum: bool) -> Option<SignatureAlgorithm> {
    let temp = create_tempdir();
    batch_context(temp.path(), protocol, checksum).batch_checksum_algorithm()
}

/// A copy into `temp/dst` that writes the batch `temp/bf`.
fn batch_context(temp: &Path, protocol: i32, checksum: bool) -> CopyContext<'static> {
    let config = crate::batch::BatchConfig::new(
        crate::batch::BatchMode::Write,
        temp.join("bf").to_string_lossy().into_owned(),
        protocol,
    )
    .with_checksum_seed(7);
    let mut writer = crate::batch::BatchWriter::new(config).expect("batch writer");
    writer
        .write_header(crate::batch::BatchFlags {
            always_checksum: checksum,
            ..Default::default()
        })
        .expect("write batch header");
    let options = LocalCopyOptions::new()
        .checksum(checksum)
        .batch_writer(Some(std::sync::Arc::new(std::sync::Mutex::new(writer))));
    CopyContext::new(LocalCopyExecution::Apply, options, None, temp.join("dst"))
}

#[test]
fn batch_checksum_follows_the_batch_protocol_and_ignores_the_seed() {
    for protocol in [28, 29] {
        assert!(
            matches!(
                batch_checksum_for(protocol, true),
                Some(SignatureAlgorithm::Md4)
            ),
            "protocol {protocol}"
        );
    }
    for protocol in [30, 32] {
        assert!(
            matches!(
                batch_checksum_for(protocol, true),
                Some(SignatureAlgorithm::Md5 { seed_config })
                    if seed_config == checksums::strong::Md5Seed::none()
            ),
            "protocol {protocol}"
        );
    }
}

#[test]
fn no_batch_checksum_without_both_a_batch_and_checksum() {
    assert!(batch_checksum_for(32, false).is_none(), "batch without -c");
    let temp = create_tempdir();
    let context = CopyContext::new(
        LocalCopyExecution::Apply,
        LocalCopyOptions::new().checksum(true),
        None,
        temp.path().join("dst"),
    );
    assert!(
        context.batch_checksum_algorithm().is_none(),
        "-c without a batch"
    );
}

/// The digests of a named file and of its destination are taken together, so a
/// destination behind a symlink that leaves the tree would be read here, before
/// the copy refuses it. That read shows in no output.
///
/// upstream: syscall.c:3103-3177 `ds_descend()`.
#[cfg(unix)]
#[test]
fn an_operand_checksum_does_not_read_a_file_behind_a_leaving_symlink() {
    struct PinGuard;
    impl Drop for PinGuard {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }
    let temp = create_tempdir();
    let base = fs::canonicalize(temp.path()).expect("canonicalize");
    let dest = base.join("dst");
    for dir in [&dest.join("inside"), &base.join("outside")] {
        fs::create_dir_all(dir).expect("create directory");
        fs::write(dir.join("f"), b"same").expect("write destination file");
    }
    std::os::unix::fs::symlink(base.join("outside"), dest.join("link")).expect("plant symlink");
    let source = base.join("f");
    fs::write(&source, b"same").expect("write source");
    let anchor = fast_io::operator_open_destination(&dest).expect("open destination");
    fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin destination");
    let _guard = PinGuard;

    let mut context = batch_context(&base, 32, true);
    for (name, compared) in [("inside", Some(true)), ("link", None)] {
        super::executor::prefetch_operand_checksum(
            &mut context,
            &source,
            4,
            &dest.join(name).join("f"),
        );
        assert_eq!(context.lookup_checksum(&source), compared, "{name}");
        assert!(context.entry_attrs().checksum.is_some(), "{name}");
    }
}
