use super::*;
use crate::format::BatchFlags;
use crate::{BatchConfig, BatchMode, BatchWriter};
use std::path::Path;

#[allow(clippy::field_reassign_with_default)]
fn create_test_batch(path: &Path) {
    let config = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 30)
        .with_checksum_seed(12345);

    let mut writer = BatchWriter::new(config).unwrap();
    let mut flags = BatchFlags::default();
    flags.recurse = true;
    writer.write_header(flags).unwrap();
    writer.write_data(b"test data here").unwrap();
    writer.finalize().unwrap();
}

mod reader_creation_tests {
    use super::*;

    #[test]
    fn create_with_valid_file() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let reader = BatchReader::new(config);
        assert!(reader.is_ok());
    }

    /// A character device at the read-batch path must be refused.
    ///
    /// `/dev/null` is the fixture upstream's own testsuite clones with
    /// `mknod` (`batch-file-symlink_test.py`): it is openable by anyone, so
    /// the safe open succeeds and the refusal has to come from the mode check
    /// on the opened descriptor. Without that check the reader consumes zero
    /// bytes from the device and reports a generic header failure, treating
    /// attacker-streamable protocol data as a batch file.
    ///
    /// `create_with_valid_file` above is the non-vacuity companion: it proves
    /// this same open path accepts a regular file, so a refusal here cannot be
    /// the open failing for an unrelated reason.
    ///
    /// upstream: batch.c:274-283
    #[test]
    #[cfg(unix)]
    fn read_batch_refuses_a_character_device() {
        let config = BatchConfig::new(BatchMode::Read, "/dev/null".to_owned(), 30);

        let Err(err) = BatchReader::new(config) else {
            panic!("a character device was accepted as a batch file");
        };

        assert!(
            err.to_string()
                .contains("is neither a regular file nor a FIFO"),
            "expected the non-regular refusal, got: {err}"
        );
    }

    /// Both batch-file refusals must carry the variant that maps to
    /// `RERR_FILEIO`, not the generic I/O variant.
    ///
    /// upstream: batch.c:270,279 - the failed open and the `!S_ISREG` refusal
    /// both `exit_cleanup(RERR_FILEIO)`. oc renders the exit code from the
    /// error variant, so a refusal filed as `BatchError::Io` reports exit 1
    /// under a "batch replay failed" prefix - naming a phase that never ran.
    #[test]
    #[cfg(unix)]
    fn a_refused_batch_path_is_filed_as_unusable_not_generic_io() {
        let dev = BatchConfig::new(BatchMode::Read, "/dev/null".to_owned(), 30);
        let missing = BatchConfig::new(
            BatchMode::Read,
            "/nonexistent/path/batch.file".to_owned(),
            30,
        );

        for config in [dev, missing] {
            let Err(err) = BatchReader::new(config) else {
                panic!("an unusable batch path was accepted");
            };
            assert!(
                matches!(err, BatchError::BatchFileUnusable(_)),
                "expected BatchFileUnusable, got: {err}"
            );
        }
    }

    /// A failed open reports upstream's line verbatim.
    ///
    /// `full_fname` double-quotes the name and `rsyserr` appends
    /// `strerror(errno) (errno)`, so the rendered text is
    /// `Batch file "PATH" open error: REASON (N)`. The upstream testsuite cell
    /// `batch-file-symlink` matches on the `open error` substring when the
    /// device node cannot be opened at all (a `nodev` mount), and an operator
    /// reads the errno - paraphrasing loses both.
    ///
    /// upstream: batch.c:269-272
    #[test]
    #[cfg(unix)]
    fn a_failed_open_reports_upstreams_wording_and_errno() {
        let config = BatchConfig::new(
            BatchMode::Read,
            "/nonexistent/path/batch.file".to_owned(),
            30,
        );

        let Err(err) = BatchReader::new(config) else {
            panic!("a missing batch file was accepted");
        };

        let text = err.to_string();
        assert!(
            text.starts_with("Batch file \"/nonexistent/path/batch.file\" open error: "),
            "expected upstream's bare wording, got: {text}"
        );
        // rsyserr's parenthesised errno, not io::Error's " (os error N)".
        assert!(
            text.ends_with(" (2)"),
            "expected the rsyserr ENOENT suffix, got: {text}"
        );
    }

    #[test]
    fn create_with_nonexistent_file() {
        let config = BatchConfig::new(
            BatchMode::Read,
            "/nonexistent/path/batch.file".to_owned(),
            30,
        );

        let reader = BatchReader::new(config);
        assert!(reader.is_err());
    }

    #[test]
    fn header_is_none_before_read() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let reader = BatchReader::new(config).unwrap();
        assert!(reader.header().is_none());
    }
}

mod stdin_source_tests {
    use super::*;

    /// Drain every remaining data byte from a reader after its header is read.
    fn drain_data(reader: &mut BatchReader) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = reader.read_data(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    /// upstream: batch.c:open_batch_files treats a `-` argument as stdin
    /// (STDIN_FILENO). Replaying a batch from stdin must therefore decode
    /// byte-for-byte identically to replaying the same batch from a file: the
    /// input source is the only thing that differs, so any divergence would be
    /// a bug in the source abstraction, not the wire format.
    #[test]
    fn read_batch_dash_reads_from_stdin_like_a_file() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("dash.batch");
        create_test_batch(&batch_path);
        let image = std::fs::read(&batch_path).unwrap();

        let file_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut file_reader = BatchReader::new(file_config).unwrap();
        let file_flags = file_reader.read_header().unwrap();
        let file_data = drain_data(&mut file_reader);

        // The `-` path buffers stdin into memory exactly as this constructor
        // does, so it stands in for `--read-batch=-` without a real stdin fd.
        let stdin_config = BatchConfig::new(BatchMode::Read, "-".to_owned(), 30);
        let mut stdin_reader = BatchReader::from_stdin_bytes(stdin_config, image);
        let stdin_flags = stdin_reader.read_header().unwrap();
        let stdin_data = drain_data(&mut stdin_reader);

        assert_eq!(
            stdin_flags.recurse, file_flags.recurse,
            "stdin batch header must match the file batch header"
        );
        assert_eq!(
            stdin_data, file_data,
            "stdin batch data must match the file batch data"
        );
        assert_eq!(stdin_data, b"test data here");
    }

    /// A FIFO at the read-batch path is replayed, not refused.
    ///
    /// Shell process substitution (`--read-batch=<(...)`) hands rsync a pipe,
    /// and upstream 3.5.1 accepts one while still refusing devices and
    /// sockets. The FIFO cannot seek, so the replay must decode it exactly as
    /// the buffered `-` source does.
    ///
    /// upstream: `rsync-3.5.2/batch.c:274-283` - `!S_ISREG && !S_ISFIFO`.
    #[test]
    #[cfg(unix)]
    fn read_batch_replays_a_fifo() {
        let temp_dir = test_support::create_tempdir();
        let regular = temp_dir.path().join("regular.batch");
        create_test_batch(&regular);
        let image = std::fs::read(&regular).unwrap();
        let fifo = temp_dir.path().join("fifo.batch");
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(status) => assert!(status.success(), "mkfifo failed"),
            Err(error) => panic!("mkfifo is required for this test: {error}"),
        }

        let writer_path = fifo.clone();
        let writer = std::thread::spawn(move || std::fs::write(writer_path, image));
        let config = BatchConfig::new(BatchMode::Read, fifo.to_string_lossy().to_string(), 30);
        let mut reader = BatchReader::new(config).expect("a FIFO is a valid batch source");
        writer.join().unwrap().unwrap();

        let flags = reader.read_header().unwrap();
        assert!(flags.recurse);
        assert_eq!(drain_data(&mut reader), b"test data here");
    }
}

mod header_tests {
    use super::*;

    #[test]
    fn read_header_success() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        let flags = reader.read_header().unwrap();

        assert!(flags.recurse);
        assert!(reader.header().is_some());
    }

    #[test]
    fn double_header_read_error() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();
        let result = reader.read_header();
        assert!(result.is_err());
    }

    #[test]
    fn adopts_protocol_version_from_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32, // reader ceiling; the batch was written with 30
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        // The reader lowers itself to the batch's recorded protocol (30), as
        // upstream compat.c:609-610 lowers protocol_version to remote_protocol.
        // Only a protocol above the ceiling is rejected (see
        // read_header_rejects_batch_from_newer_protocol).
        assert_eq!(reader.config().protocol_version, 30);
        assert_eq!(reader.header().unwrap().protocol_version, 30);
    }

    #[test]
    fn adopts_compat_flags_from_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("compat.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            31,
        )
        .with_compat_flags(0x3F)
        .with_checksum_seed(99);
        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            31,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        assert_eq!(reader.config().compat_flags, Some(0x3F));
        assert_eq!(reader.header().unwrap().compat_flags, Some(0x3F));
    }

    #[test]
    fn adopts_checksum_seed_from_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("seed.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            30,
        )
        .with_checksum_seed(0xDEAD);
        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        assert_eq!(reader.config().checksum_seed, 0xDEAD);
        assert_eq!(reader.header().unwrap().checksum_seed, 0xDEAD);
    }

    #[test]
    fn adopts_none_compat_flags_for_old_protocol() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("old_proto.batch");

        // Protocol < 30 has no compat flags.
        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            28,
        )
        .with_checksum_seed(42);
        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            31, // mismatched: batch was written with 28
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        assert_eq!(reader.config().protocol_version, 28);
        assert_eq!(reader.config().compat_flags, None);
        assert_eq!(reader.config().checksum_seed, 42);
    }
}

mod data_tests {
    use super::*;

    #[test]
    fn read_data_without_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        let mut buf = [0u8; 100];
        assert!(reader.read_data(&mut buf).is_err());
    }

    #[test]
    fn read_data_success() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let mut buf = [0u8; 100];
        let n = reader.read_data(&mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(&buf[..14], b"test data here");
    }

    #[test]
    fn read_exact_without_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        let mut buf = [0u8; 10];
        assert!(reader.read_exact(&mut buf).is_err());
    }

    #[test]
    fn read_exact_success() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"test");
    }

    #[test]
    fn read_exact_insufficient_data() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let mut buf = [0u8; 1000];
        let result = reader.read_exact(&mut buf);
        assert!(result.is_err());
    }
}

mod file_entry_tests {
    use super::*;

    #[test]
    fn read_file_entry_without_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        let result = reader.read_file_entry();
        assert!(result.is_err());
    }

    #[test]
    fn read_file_entry_returns_none_on_eof() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("empty.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let entry = reader.read_file_entry().unwrap();
        assert!(entry.is_none());
    }
}

mod config_tests {
    use super::*;

    #[test]
    fn config_accessor() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let reader = BatchReader::new(config).unwrap();
        assert_eq!(reader.config().protocol_version, 30);
    }

    #[test]
    fn header_accessor_before_read() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let reader = BatchReader::new(config).unwrap();
        assert!(reader.header().is_none());
    }

    #[test]
    fn header_accessor_after_read() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();
        let header = reader.header().unwrap();
        assert_eq!(header.protocol_version, 30);
    }

    #[test]
    fn io_error_starts_at_zero() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let reader = BatchReader::new(config).unwrap();
        assert_eq!(reader.io_error(), 0);
    }
}

mod flist_deserialization_tests {
    use super::*;
    use protocol::flist::{FileEntry as ProtocolFileEntry, FileListWriter};

    /// Write a batch with protocol flist entries and read them back using
    /// `read_protocol_flist`. This validates the core deserialization path
    /// that batch replay depends on.
    #[test]
    fn protocol_flist_roundtrip_basic() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("flist_basic.batch");
        let protocol_version = 31;

        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        )
        .with_checksum_seed(42);

        let mut writer = BatchWriter::new(write_config).unwrap();
        let flags = BatchFlags {
            recurse: true,
            preserve_uid: true,
            preserve_gid: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(protocol_version as u8).unwrap();
        let mut flist_writer = FileListWriter::new(protocol)
            .with_preserve_uid(true)
            .with_preserve_gid(true);

        let entries = vec![
            {
                let mut e = ProtocolFileEntry::new_file("alpha.txt".into(), 1024, 0o644);
                e.set_mtime(1_700_000_000, 0);
                e.set_uid(1000);
                e.set_gid(1000);
                e
            },
            {
                let mut e = ProtocolFileEntry::new_file("beta.txt".into(), 2048, 0o644);
                e.set_mtime(1_700_000_001, 0);
                e.set_uid(1001);
                e.set_gid(1001);
                e
            },
            {
                let mut e = ProtocolFileEntry::new_directory("subdir".into(), 0o755);
                e.set_mtime(1_700_000_002, 0);
                e.set_uid(1000);
                e.set_gid(1000);
                e
            },
        ];

        for entry in &entries {
            let mut buf = Vec::new();
            flist_writer.write_entry(&mut buf, entry).unwrap();
            writer.write_data(&buf).unwrap();
        }

        let mut end_buf = Vec::new();
        flist_writer.write_end(&mut end_buf, None).unwrap();
        writer.write_data(&end_buf).unwrap();

        // Empty uid and gid ID lists (terminator-only).
        // upstream: uidlist.c:send_id_lists() sends these after the flist
        // when preserve_uid/gid is set and !inc_recurse.
        let uid_list = protocol::idlist::IdList::new();
        let gid_list = protocol::idlist::IdList::new();
        let mut id_buf = Vec::new();
        uid_list
            .write(&mut id_buf, false, protocol_version as u8)
            .unwrap();
        gid_list
            .write(&mut id_buf, false, protocol_version as u8)
            .unwrap();
        writer.write_data(&id_buf).unwrap();

        writer.finalize().unwrap();

        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();

        let read_entries = reader.read_protocol_flist().unwrap();
        assert_eq!(read_entries.len(), 3);
        assert_eq!(read_entries[0].name(), "alpha.txt");
        assert_eq!(read_entries[0].size(), 1024);
        assert_eq!(read_entries[0].uid(), Some(1000));
        assert_eq!(read_entries[1].name(), "beta.txt");
        assert_eq!(read_entries[1].size(), 2048);
        assert_eq!(read_entries[2].name(), "subdir");
        assert!(read_entries[2].is_dir());

        assert_eq!(reader.io_error(), 0);
    }

    /// Under `--numeric-ids` the sender emits no post-flist id-lists
    /// (upstream `flist.c:3074` requires `numeric_ids <= 0`), so the reader
    /// must not try to consume them even though `preserve_uid`/`preserve_gid`
    /// are set. Reading them would decode the following delta bytes as a
    /// varint id-list and desync the stream. WHY: this guards the exact
    /// upstream `uidlist.c:467,475` `numeric_ids <= 0` gate.
    #[test]
    fn numeric_ids_skips_id_list_reads() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("flist_numeric.batch");
        let protocol_version = 31;

        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );

        let mut writer = BatchWriter::new(write_config).unwrap();
        let flags = BatchFlags {
            preserve_uid: true,
            preserve_gid: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(protocol_version as u8).unwrap();
        let mut flist_writer = FileListWriter::new(protocol)
            .with_preserve_uid(true)
            .with_preserve_gid(true);

        let mut entry = ProtocolFileEntry::new_file("alpha.txt".into(), 1024, 0o644);
        entry.set_mtime(1_700_000_000, 0);
        entry.set_uid(1000);
        entry.set_gid(1000);

        let mut buf = Vec::new();
        flist_writer.write_entry(&mut buf, &entry).unwrap();
        writer.write_data(&buf).unwrap();

        let mut end_buf = Vec::new();
        flist_writer.write_end(&mut end_buf, None).unwrap();
        writer.write_data(&end_buf).unwrap();

        // No id-lists follow (as under --numeric-ids); the next byte is a
        // sentinel standing in for the delta stream.
        writer.write_data(&[0xAB]).unwrap();
        writer.finalize().unwrap();

        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        )
        .with_numeric_ids(true);
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();

        let read_entries = reader.read_protocol_flist().unwrap();
        assert_eq!(read_entries.len(), 1);
        assert_eq!(read_entries[0].name(), "alpha.txt");

        // The sentinel must still be the next byte: the reader did not consume
        // any id-list bytes.
        let mut next = [0u8; 1];
        reader.read_exact(&mut next).unwrap();
        assert_eq!(next[0], 0xAB, "reader consumed bytes past the flist");
    }

    /// Without `--numeric-ids`, the sender emits empty uid/gid id-lists after
    /// the flist (`uidlist.c:467,475` with `numeric_ids <= 0`), so the reader
    /// must consume them to stay aligned for delta replay. WHY: proves the
    /// `numeric_ids` gate does not regress the default id-list-consuming path.
    #[test]
    fn non_numeric_ids_consumes_id_lists() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("flist_non_numeric.batch");
        let protocol_version = 31;

        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );

        let mut writer = BatchWriter::new(write_config).unwrap();
        let flags = BatchFlags {
            preserve_uid: true,
            preserve_gid: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(protocol_version as u8).unwrap();
        let mut flist_writer = FileListWriter::new(protocol)
            .with_preserve_uid(true)
            .with_preserve_gid(true);

        let mut entry = ProtocolFileEntry::new_file("alpha.txt".into(), 1024, 0o644);
        entry.set_mtime(1_700_000_000, 0);
        entry.set_uid(1000);
        entry.set_gid(1000);

        let mut buf = Vec::new();
        flist_writer.write_entry(&mut buf, &entry).unwrap();
        writer.write_data(&buf).unwrap();

        let mut end_buf = Vec::new();
        flist_writer.write_end(&mut end_buf, None).unwrap();
        writer.write_data(&end_buf).unwrap();

        // Empty uid and gid id-lists (terminator-only), then a delta sentinel.
        let mut id_buf = Vec::new();
        protocol::idlist::IdList::new()
            .write(&mut id_buf, false, protocol_version as u8)
            .unwrap();
        protocol::idlist::IdList::new()
            .write(&mut id_buf, false, protocol_version as u8)
            .unwrap();
        writer.write_data(&id_buf).unwrap();
        writer.write_data(&[0xAB]).unwrap();
        writer.finalize().unwrap();

        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        )
        .with_numeric_ids(false);
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();

        let read_entries = reader.read_protocol_flist().unwrap();
        assert_eq!(read_entries.len(), 1);

        // The id-list terminators were consumed, so the sentinel is next.
        let mut next = [0u8; 1];
        reader.read_exact(&mut next).unwrap();
        assert_eq!(next[0], 0xAB, "reader did not consume the id-lists");
    }

    /// Validates that `always_checksum` (--checksum / -c) is correctly wired
    /// to the flist reader. When this flag is set, each regular file entry
    /// in the flist carries a trailing checksum. If the reader doesn't consume
    /// these bytes, subsequent entries will be deserialized incorrectly.
    ///
    /// upstream: flist.c:994 writes checksum bytes, flist.c:1605 reads them
    #[test]
    fn protocol_flist_roundtrip_with_always_checksum() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("flist_checksum.batch");
        let protocol_version = 31;
        let csum_len = 16; // MD5 digest length

        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        )
        .with_checksum_seed(99);

        let mut writer = BatchWriter::new(write_config).unwrap();
        let flags = BatchFlags {
            recurse: true,
            always_checksum: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(protocol_version as u8).unwrap();
        let mut flist_writer = FileListWriter::new(protocol).with_always_checksum(csum_len);

        // Two regular files: each carries a trailing checksum on the wire.
        let entries = vec![
            {
                let mut e = ProtocolFileEntry::new_file("file1.dat".into(), 500, 0o644);
                e.set_mtime(1_700_000_000, 0);
                e.set_checksum(vec![0xAA; csum_len]);
                e
            },
            {
                let mut e = ProtocolFileEntry::new_file("file2.dat".into(), 1500, 0o644);
                e.set_mtime(1_700_000_001, 0);
                e.set_checksum(vec![0xBB; csum_len]);
                e
            },
        ];

        for entry in &entries {
            let mut buf = Vec::new();
            flist_writer.write_entry(&mut buf, entry).unwrap();
            writer.write_data(&buf).unwrap();
        }

        let mut end_buf = Vec::new();
        flist_writer.write_end(&mut end_buf, None).unwrap();
        writer.write_data(&end_buf).unwrap();
        writer.finalize().unwrap();

        // Reader must consume the trailing per-entry checksum bytes.
        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();

        let read_entries = reader.read_protocol_flist().unwrap();
        assert_eq!(
            read_entries.len(),
            2,
            "should read both entries when always_checksum is wired correctly"
        );
        assert_eq!(read_entries[0].name(), "file1.dat");
        assert_eq!(read_entries[0].size(), 500);
        assert_eq!(read_entries[1].name(), "file2.dat");
        assert_eq!(read_entries[1].size(), 1500);
    }

    /// Verifies that `default_flist_csum_len` returns 16 for all supported
    /// protocol versions, matching upstream MD4/MD5 digest length.
    #[test]
    fn default_flist_csum_len_values() {
        use super::super::flist::default_flist_csum_len;
        for proto in [27, 28, 29, 30, 31, 32] {
            assert_eq!(
                default_flist_csum_len(proto),
                16,
                "flist_csum_len should be 16 for protocol {proto}"
            );
        }
    }

    /// Verifies that an empty flist (just the end marker) reads back as
    /// an empty vec with zero io_error.
    #[test]
    fn protocol_flist_empty() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("flist_empty.batch");
        let protocol_version = 31;

        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );

        let mut writer = BatchWriter::new(write_config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(protocol_version as u8).unwrap();
        let flist_writer = FileListWriter::new(protocol);

        let mut end_buf = Vec::new();
        flist_writer.write_end(&mut end_buf, None).unwrap();
        writer.write_data(&end_buf).unwrap();
        writer.finalize().unwrap();

        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            protocol_version,
        );
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();

        let read_entries = reader.read_protocol_flist().unwrap();
        assert_eq!(read_entries, [] as [protocol::flist::FileEntry; 0]);
        assert_eq!(reader.io_error(), 0);
    }
}

mod token_delta_tests {
    use super::*;

    /// Write a batch file with token-format delta data and verify that
    /// `read_file_delta_tokens` decodes it correctly.
    #[test]
    fn read_token_delta_roundtrip() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("token_delta.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            30,
        )
        .with_checksum_seed(42);

        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();

        // Token-format delta: one literal + end marker.
        let mut buf = Vec::new();
        protocol::wire::delta::write_token_literal(&mut buf, b"hello batch world").unwrap();
        protocol::wire::delta::write_token_end(&mut buf).unwrap();
        writer.write_data(&buf).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let ops = reader.read_file_delta_tokens().unwrap();
        assert_eq!(ops.len(), 1);
        match &ops[0] {
            protocol::wire::DeltaOp::Literal(data) => {
                assert_eq!(data, b"hello batch world");
            }
            protocol::wire::DeltaOp::Copy { .. } => panic!("expected literal op"),
        }
    }

    /// Verify that multiple files' delta streams can be read sequentially.
    #[test]
    fn read_multiple_file_deltas() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("multi_delta.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            30,
        )
        .with_checksum_seed(7);

        let mut writer = BatchWriter::new(config).unwrap();
        writer.write_header(BatchFlags::default()).unwrap();

        let mut buf = Vec::new();
        protocol::wire::delta::write_token_literal(&mut buf, b"AAA").unwrap();
        protocol::wire::delta::write_token_end(&mut buf).unwrap();
        writer.write_data(&buf).unwrap();

        let mut buf2 = Vec::new();
        protocol::wire::delta::write_token_literal(&mut buf2, b"BBBBB").unwrap();
        protocol::wire::delta::write_token_block_match(&mut buf2, 0).unwrap();
        protocol::wire::delta::write_token_end(&mut buf2).unwrap();
        writer.write_data(&buf2).unwrap();

        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let ops1 = reader.read_file_delta_tokens().unwrap();
        assert_eq!(ops1.len(), 1);
        assert_eq!(ops1[0], protocol::wire::DeltaOp::Literal(b"AAA".to_vec()));

        let ops2 = reader.read_file_delta_tokens().unwrap();
        assert_eq!(ops2.len(), 2);
        assert_eq!(ops2[0], protocol::wire::DeltaOp::Literal(b"BBBBB".to_vec()));
        assert!(matches!(
            ops2[1],
            protocol::wire::DeltaOp::Copy { block_index: 0, .. }
        ));
    }

    #[test]
    fn read_delta_tokens_without_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("test.batch");
        create_test_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            30,
        );

        let mut reader = BatchReader::new(config).unwrap();
        let result = reader.read_file_delta_tokens();
        assert!(result.is_err());
    }
}

mod inc_recurse_flist_tests {
    use super::*;
    use protocol::CompatibilityFlags;
    use protocol::ProtocolVersion;
    use protocol::codec::{NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, NdxCodecEnum};
    use protocol::flist::{FileEntry, FileListWriter};
    use std::io::Write;

    /// Build a synthetic batch file with INC_RECURSE incremental flist segments.
    ///
    /// Layout:
    /// 1. Batch header (stream_flags + proto_version + compat_flags + checksum_seed)
    /// 2. Initial flist segment: just "." (root directory)
    /// 3. NDX for sub-list of dir at index 0 (NDX_FLIST_OFFSET - 0)
    /// 4. Sub-flist segment: "file1.txt" and "file2.txt" (relative to ".")
    /// 5. NDX_FLIST_EOF
    fn build_inc_recurse_batch(path: &Path) {
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let compat_flags = CompatibilityFlags::INC_RECURSE
            | CompatibilityFlags::VARINT_FLIST_FLAGS
            | CompatibilityFlags::SAFE_FILE_LIST;

        let mut file = std::fs::File::create(path).unwrap();

        let header = crate::format::BatchHeader {
            stream_flags: BatchFlags {
                recurse: true,
                ..BatchFlags::default()
            },
            protocol_version: 32,
            compat_flags: Some(compat_flags.bits() as i32),
            checksum_seed: 42,
        };
        header.write_to(&mut file).unwrap();

        // Initial flist segment: "." directory.
        let mut flist_writer = FileListWriter::with_compat_flags(protocol, compat_flags);
        let dot_dir = FileEntry::new_directory(".".into(), 0o755);
        flist_writer.write_entry(&mut file, &dot_dir).unwrap();
        flist_writer.write_end(&mut file, None).unwrap();

        // NDX for sub-list: directory index 0.
        let mut ndx_codec = NdxCodecEnum::new(32);
        let sub_list_ndx = NDX_FLIST_OFFSET;
        ndx_codec.write_ndx(&mut file, sub_list_ndx).unwrap();

        // Sub-flist segment: entries relative to ".".
        let mut sub_writer = FileListWriter::with_compat_flags(protocol, compat_flags);
        let entry1 = FileEntry::new_file("file1.txt".into(), 100, 0o644);
        let entry2 = FileEntry::new_file("file2.txt".into(), 200, 0o644);
        sub_writer.write_entry(&mut file, &entry1).unwrap();
        sub_writer.write_entry(&mut file, &entry2).unwrap();
        sub_writer.write_end(&mut file, None).unwrap();

        ndx_codec.write_ndx(&mut file, NDX_FLIST_EOF).unwrap();

        file.flush().unwrap();
    }

    #[test]
    fn read_inc_recurse_flist_reads_initial_segment_only() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("inc_recurse.batch");
        build_inc_recurse_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        // With INC_RECURSE, read_protocol_flist() only reads the initial
        // segment. Sub-lists are read on-demand via read_incremental_flist_segment().
        let mut entries = reader.read_protocol_flist().unwrap();

        assert_eq!(
            entries.len(),
            1,
            "Expected 1 initial entry, got {}",
            entries.len()
        );
        assert_eq!(entries[0].name(), ".");

        let mut ndx_codec = reader.take_ndx_codec().expect("NDX codec should be set");

        let batch_reader = reader.inner_reader().unwrap();
        let ndx = ndx_codec.read_ndx(batch_reader).unwrap();
        assert_eq!(ndx, NDX_FLIST_OFFSET, "Expected NDX_FLIST_OFFSET");

        reader.read_incremental_flist_segment(&mut entries).unwrap();

        assert_eq!(
            entries.len(),
            3,
            "Expected 3 entries after sub-list, got {}",
            entries.len()
        );

        let name1 = entries[1].name();
        let name2 = entries[2].name();
        assert!(
            name1.contains("file1.txt"),
            "Expected file1.txt in name, got: {name1}"
        );
        assert!(
            name2.contains("file2.txt"),
            "Expected file2.txt in name, got: {name2}"
        );

        let batch_reader = reader.inner_reader().unwrap();
        let eof_ndx = ndx_codec.read_ndx(batch_reader).unwrap();
        assert_eq!(eof_ndx, NDX_FLIST_EOF, "Expected NDX_FLIST_EOF");
    }

    #[test]
    fn read_inc_recurse_flist_preserves_ndx_codec_for_replay() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("inc_recurse_codec.batch");
        build_inc_recurse_batch(&batch_path);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();
        let _entries = reader.read_protocol_flist().unwrap();

        let codec = reader.take_ndx_codec();
        assert!(
            codec.is_some(),
            "NDX codec should be preserved after INC_RECURSE flist reading"
        );
    }

    #[test]
    fn read_non_inc_recurse_flist_has_no_ndx_codec() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("no_inc_recurse.batch");

        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let compat_flags =
            CompatibilityFlags::VARINT_FLIST_FLAGS | CompatibilityFlags::SAFE_FILE_LIST;

        let mut file = std::fs::File::create(&batch_path).unwrap();

        let header = crate::format::BatchHeader {
            stream_flags: BatchFlags {
                recurse: true,
                ..BatchFlags::default()
            },
            protocol_version: 32,
            compat_flags: Some(compat_flags.bits() as i32),
            checksum_seed: 42,
        };
        header.write_to(&mut file).unwrap();

        let mut flist_writer = FileListWriter::with_compat_flags(protocol, compat_flags);
        let dir_entry = FileEntry::new_directory(".".into(), 0o755);
        let file1 = FileEntry::new_file("file1.txt".into(), 100, 0o644);
        flist_writer.write_entry(&mut file, &dir_entry).unwrap();
        flist_writer.write_entry(&mut file, &file1).unwrap();
        flist_writer.write_end(&mut file, None).unwrap();
        file.flush().unwrap();
        drop(file);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );

        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let entries = reader.read_protocol_flist().unwrap();
        assert_eq!(entries.len(), 2);

        let codec = reader.take_ndx_codec();
        assert!(
            codec.is_none(),
            "NDX codec should not be set for non-INC_RECURSE batch"
        );
    }
}

mod compressed_delta_tests {
    use super::*;
    use protocol::wire::{CompressedTokenDecoder, CompressedTokenEncoder};

    /// Creates a batch file whose delta body uses compressed token encoding.
    ///
    /// This simulates what upstream rsync writes when `--write-batch -z` is
    /// used: the stream flags have `do_compression = true` and the delta
    /// tokens are encoded with DEFLATED_DATA headers.
    fn create_compressed_batch(path: &Path, literal_data: &[u8]) {
        let config = BatchConfig::new(BatchMode::Write, path.to_string_lossy().to_string(), 32)
            .with_checksum_seed(12345);

        let mut writer = BatchWriter::new(config).unwrap();
        let flags = BatchFlags {
            recurse: true,
            do_compression: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let mut encoded = Vec::new();
        let mut encoder = CompressedTokenEncoder::default();
        encoder.set_zlibx(true);
        encoder.send_literal(&mut encoded, literal_data).unwrap();
        encoder.finish(&mut encoded).unwrap();

        writer.write_data(&encoded).unwrap();
        writer.finalize().unwrap();
    }

    #[test]
    fn read_compressed_delta_tokens_literal_only() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("compressed.batch");
        let literal = b"Hello compressed batch world!";
        create_compressed_batch(&batch_path, literal);

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );
        let mut reader = BatchReader::new(config).unwrap();
        let flags = reader.read_header().unwrap();
        assert!(
            flags.do_compression,
            "batch flags should indicate compression"
        );

        let mut decoder = CompressedTokenDecoder::new();
        decoder.set_zlibx(true);

        let ops = reader.read_compressed_delta_tokens(&mut decoder).unwrap();

        let mut reconstructed = Vec::new();
        for op in &ops {
            if let protocol::wire::DeltaOp::Literal(data) = op {
                reconstructed.extend_from_slice(data);
            }
        }
        assert_eq!(
            reconstructed, literal,
            "decompressed literals should match original data"
        );
    }

    #[test]
    fn read_compressed_delta_tokens_with_block_match() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("compressed_block.batch");

        let config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            32,
        )
        .with_checksum_seed(42);

        let mut writer = BatchWriter::new(config).unwrap();
        let flags = BatchFlags {
            recurse: true,
            do_compression: true,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let mut encoded = Vec::new();
        let mut encoder = CompressedTokenEncoder::default();
        encoder.set_zlibx(true);
        encoder.send_literal(&mut encoded, b"prefix").unwrap();
        encoder.send_block_match(&mut encoded, 5).unwrap();
        encoder.send_literal(&mut encoded, b"suffix").unwrap();
        encoder.finish(&mut encoded).unwrap();

        writer.write_data(&encoded).unwrap();
        writer.finalize().unwrap();

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );
        let mut reader = BatchReader::new(config).unwrap();
        reader.read_header().unwrap();

        let mut decoder = CompressedTokenDecoder::new();
        decoder.set_zlibx(true);

        let ops = reader.read_compressed_delta_tokens(&mut decoder).unwrap();

        let mut literals = Vec::new();
        let mut block_refs = Vec::new();
        for op in &ops {
            match op {
                protocol::wire::DeltaOp::Literal(data) => literals.extend_from_slice(data),
                protocol::wire::DeltaOp::Copy { block_index, .. } => {
                    block_refs.push(*block_index);
                }
            }
        }

        assert_eq!(literals, b"prefixsuffix");
        assert_eq!(block_refs, vec![5]);
    }

    #[test]
    fn read_compressed_delta_tokens_requires_header() {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("no_header.batch");
        create_compressed_batch(&batch_path, b"data");

        let config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            32,
        );
        let mut reader = BatchReader::new(config).unwrap();
        // No read_header() call.
        let mut decoder = CompressedTokenDecoder::new();
        let result = reader.read_compressed_delta_tokens(&mut decoder);
        assert!(result.is_err(), "should fail without header");
    }
}

/// A protocol-29 batch has no content-dir bit; the replay infers it from the
/// batch's recorded `recurse` flag (upstream flist.c:1486-1505
/// `in_del_hier = recurse`). A `-d` batch must not mark a listed
/// subdirectory as content, or `--delete` empties it on replay.
mod legacy_content_dir {
    use super::*;
    use protocol::flist::{FileEntry as ProtocolFileEntry, FileListWriter};

    fn replayed_sub_is_content_dir(recurse: bool) -> bool {
        let temp_dir = test_support::create_tempdir();
        let batch_path = temp_dir.path().join("dirs29.batch");
        let write_config = BatchConfig::new(
            BatchMode::Write,
            batch_path.to_string_lossy().to_string(),
            29,
        );
        let mut writer = BatchWriter::new(write_config).unwrap();
        let flags = BatchFlags {
            recurse,
            ..Default::default()
        };
        writer.write_header(flags).unwrap();

        let protocol = protocol::ProtocolVersion::try_from(29u8).unwrap();
        let mut flist_writer = FileListWriter::new(protocol);
        let mut root = ProtocolFileEntry::new_directory(".".into(), 0o755);
        root.set_top_dir(true);
        let sub = ProtocolFileEntry::new_directory("sub".into(), 0o755);
        let mut buf = Vec::new();
        flist_writer.write_entry(&mut buf, &root).unwrap();
        flist_writer.write_entry(&mut buf, &sub).unwrap();
        flist_writer.write_end(&mut buf, None).unwrap();
        writer.write_data(&buf).unwrap();
        writer.finalize().unwrap();

        let read_config = BatchConfig::new(
            BatchMode::Read,
            batch_path.to_string_lossy().to_string(),
            29,
        );
        let mut reader = BatchReader::new(read_config).unwrap();
        reader.read_header().unwrap();
        let entries = reader.read_protocol_flist().unwrap();
        assert_eq!(entries[1].name(), "sub");
        entries[1].content_dir()
    }

    #[test]
    fn dirs_batch_replay_does_not_sweep_a_listed_subdirectory() {
        assert!(!replayed_sub_is_content_dir(false));
    }

    #[test]
    fn recursive_batch_replay_sweeps_subdirectories() {
        assert!(replayed_sub_is_content_dir(true));
    }
}
