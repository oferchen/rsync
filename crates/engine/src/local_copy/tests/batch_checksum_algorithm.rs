// Which runs hash whole files for a batch's file list, and with what digest.
//
// Every other run must get `None`: it then compares `--checksum` pairs in
// blocks and hashes nothing it does not compare.

fn batch_checksum_for(protocol: i32, checksum: bool) -> Option<SignatureAlgorithm> {
    let temp = create_tempdir();
    let config = crate::batch::BatchConfig::new(
        crate::batch::BatchMode::Write,
        temp.path().join("bf").to_string_lossy().into_owned(),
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
    CopyContext::new(
        LocalCopyExecution::Apply,
        options,
        None,
        temp.path().join("dst"),
    )
    .batch_checksum_algorithm()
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
