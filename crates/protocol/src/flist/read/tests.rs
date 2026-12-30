use super::*;
use std::io;
use std::io::Cursor;

use crate::CompatibilityFlags;
use crate::ProtocolVersion;
use crate::codec::ProtocolCodec;
use crate::flist::entry::FileEntry;
use crate::flist::flags::{XMIT_EXTENDED_FLAGS, XMIT_IO_ERROR_ENDLIST};

fn test_protocol() -> ProtocolVersion {
    ProtocolVersion::try_from(32u8).unwrap()
}

#[test]
fn read_end_of_list_marker() {
    let data = [0u8];
    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(test_protocol());

    let result = reader.read_entry(&mut cursor).unwrap();
    assert!(result.is_none());
}

#[test]
fn read_simple_entry() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    let mut entry = FileEntry::new_file("test".into(), 100, 0o100644);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "test");
    assert_eq!(read_entry.size(), 100);
    assert_eq!(read_entry.mode(), 0o100644);
    assert_eq!(read_entry.mtime(), 1700000000);
}

#[test]
fn negative_file_length_is_refused_as_unsupported() {
    // upstream: flist.c:1370-1373 - a negative length from the sender ends
    // the run with RERR_UNSUPPORTED (exit 4). Reading it as an unsigned size
    // would hand the receiver an 18-exabyte file instead.
    for protocol in [29u8, 32] {
        let reader = FileListReader::new(ProtocolVersion::try_from(protocol).unwrap());
        let mut wire = Vec::new();
        reader.codec.write_file_size(&mut wire, -1).unwrap();
        let err = reader.read_size(&mut Cursor::new(&wire)).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::Unsupported,
            "protocol {protocol}"
        );
        assert_eq!(err.to_string(), "Offset underflow: file-length is negative");

        let mut wire = Vec::new();
        reader.codec.write_file_size(&mut wire, 7).unwrap();
        assert_eq!(reader.read_size(&mut Cursor::new(&wire)).unwrap(), 7);
    }
}

#[test]
fn read_entry_with_name_compression() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    let mut entry1 = FileEntry::new_file("dir/file".into(), 50, 0o100644);
    entry1.set_mtime(1700000000, 0);

    let mut entry2 = FileEntry::new_file("dir/other".into(), 75, 0o100644);
    entry2.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry1).unwrap();
    writer.write_entry(&mut data, &entry2).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);

    let read_entry1 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry1.name(), "dir/file");

    let read_entry2 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry2.name(), "dir/other");
}

#[test]
fn read_entry_detects_error_marker_with_safe_file_list() {
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::SAFE_FILE_LIST | CompatibilityFlags::VARINT_FLIST_FLAGS;
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let error_marker = i32::from(XMIT_EXTENDED_FLAGS) | (i32::from(XMIT_IO_ERROR_ENDLIST) << 8);
    let error_code = 42;

    let mut data = Vec::new();
    encode_varint_to_vec(error_marker, &mut data);
    encode_varint_to_vec(error_code, &mut data);

    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_entry(&mut cursor);

    // io_error markers are accumulated (upstream: flist.c:3314
    // `io_error |= err & IOERR_VALID_MASK`) rather than returned as hard errors.
    // 42 = 0b101010 carries two undefined bits; only IOERR_VANISHED survives.
    assert!(result.unwrap().is_none());
    assert_eq!(reader.peer_io_error(), 42 & crate::IOERR_VALID_MASK);
    assert_eq!(reader.peer_io_error(), crate::IOERR_VANISHED);
}

/// The varint end-of-list form (`write_varint(0); write_varint(io_error)`) is a
/// second, independent way for a peer to deliver an `io_error`. It must mask
/// too - upstream applies the mask on both flist branches, and covering only
/// one of them leaves the hole open.
///
/// upstream: flist.c:3293-3299 - `if ((flags = read_varint(f)) == 0) { int err
/// = read_varint(f); io_error |= err & IOERR_VALID_MASK; break; }`
#[test]
fn varint_end_of_list_masks_undefined_bits_from_a_hostile_peer() {
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::SAFE_FILE_LIST | CompatibilityFlags::VARINT_FLIST_FLAGS;

    for wire_value in [0x7fff_fff8, 0x0100_0000 | crate::IOERR_GENERAL, 0x2a] {
        let mut reader = FileListReader::with_compat_flags(protocol, flags);

        let mut data = Vec::new();
        encode_varint_to_vec(0, &mut data);
        encode_varint_to_vec(wire_value, &mut data);

        let mut cursor = Cursor::new(&data[..]);
        assert!(reader.read_entry(&mut cursor).unwrap().is_none());
        assert_eq!(
            reader.peer_io_error(),
            wire_value & crate::IOERR_VALID_MASK,
            "wire value {wire_value:#x} must be masked before it is accumulated"
        );
    }
}

#[test]
fn read_entry_rejects_error_marker_without_safe_file_list() {
    use crate::varint::encode_varint_to_vec;

    let protocol = ProtocolVersion::try_from(30u8).unwrap();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let error_marker = i32::from(XMIT_EXTENDED_FLAGS) | (i32::from(XMIT_IO_ERROR_ENDLIST) << 8);

    let mut data = Vec::new();
    encode_varint_to_vec(error_marker, &mut data);

    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_entry(&mut cursor);

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("Invalid flist flag"));
}

#[test]
fn read_entry_with_protocol_31_accepts_error_marker() {
    use crate::varint::encode_varint_to_vec;

    let protocol = ProtocolVersion::try_from(31u8).unwrap();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let error_marker = i32::from(XMIT_EXTENDED_FLAGS) | (i32::from(XMIT_IO_ERROR_ENDLIST) << 8);
    let error_code = 99;

    let mut data = Vec::new();
    encode_varint_to_vec(error_marker, &mut data);
    encode_varint_to_vec(error_code, &mut data);

    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_entry(&mut cursor);

    // 99 = 0b1100011: the two high bits are undefined and must not survive.
    // upstream: flist.c:3314 - `io_error |= err & IOERR_VALID_MASK`.
    assert!(result.unwrap().is_none());
    assert_eq!(reader.peer_io_error(), 99 & crate::IOERR_VALID_MASK);
}

#[test]
fn read_write_round_trip_with_safe_file_list_error_nonvarint() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(30u8).unwrap();
    let flags = CompatibilityFlags::SAFE_FILE_LIST;

    // A real sender's io_error only ever holds defined IOERR_* bits, so the
    // round trip is exact. Undefined bits are covered by the masking tests.
    let sent = crate::IOERR_VALID_MASK;

    let writer = FileListWriter::with_compat_flags(protocol, flags);
    let mut data = Vec::new();
    writer.write_end(&mut data, Some(sent)).unwrap();

    let mut reader = FileListReader::with_compat_flags(protocol, flags);
    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_entry(&mut cursor);

    assert!(result.unwrap().is_none());
    assert_eq!(reader.peer_io_error(), sent);
}

#[test]
fn read_write_round_trip_with_varint_end_marker() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::SAFE_FILE_LIST | CompatibilityFlags::VARINT_FLIST_FLAGS;

    // Test end marker with io_error=0 returns Ok(None)
    let writer = FileListWriter::with_compat_flags(protocol, flags);
    let mut data = Vec::new();
    writer.write_end(&mut data, Some(0)).unwrap();

    let mut reader = FileListReader::with_compat_flags(protocol, flags);
    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_entry(&mut cursor);
    assert!(result.is_ok());
    assert!(result.unwrap().is_none());
    assert_eq!(cursor.position() as usize, data.len());

    // Test end marker with non-zero error accumulates io_error. A real sender
    // only ever emits defined IOERR_* bits, so the round trip is exact.
    let sent = crate::IOERR_VALID_MASK;
    let mut data2 = Vec::new();
    writer.write_end(&mut data2, Some(sent)).unwrap();

    let mut reader2 = FileListReader::with_compat_flags(protocol, flags);
    let mut cursor2 = Cursor::new(&data2[..]);
    let result2 = reader2.read_entry(&mut cursor2);
    assert!(result2.unwrap().is_none());
    assert_eq!(reader2.peer_io_error(), sent);
}

#[test]
fn use_varint_flags_checks_compat_flags() {
    let protocol = test_protocol();

    let reader_without = FileListReader::new(protocol);
    assert!(!reader_without.use_varint_flags());

    let reader_with =
        FileListReader::with_compat_flags(protocol, CompatibilityFlags::VARINT_FLIST_FLAGS);
    assert!(reader_with.use_varint_flags());
}

#[test]
fn use_safe_file_list_checks_protocol_and_flags() {
    // Protocol 30 without flag
    let reader30 = FileListReader::new(ProtocolVersion::try_from(30u8).unwrap());
    assert!(!reader30.use_safe_file_list());

    // Protocol 30 with flag
    let reader30_safe = FileListReader::with_compat_flags(
        ProtocolVersion::try_from(30u8).unwrap(),
        CompatibilityFlags::SAFE_FILE_LIST,
    );
    assert!(reader30_safe.use_safe_file_list());

    // Protocol 31+ automatically enables safe mode
    let reader31 = FileListReader::new(ProtocolVersion::try_from(31u8).unwrap());
    assert!(reader31.use_safe_file_list());
}

#[test]
fn read_flags_returns_end_of_list_for_zero() {
    let reader = FileListReader::new(test_protocol());
    let data = [0u8];
    let mut cursor = Cursor::new(&data[..]);

    match reader.read_flags(&mut cursor).unwrap() {
        FlagsResult::EndOfList => {}
        other => panic!("expected EndOfList, got {other:?}"),
    }
}

#[test]
fn read_flags_returns_io_error_in_varint_mode() {
    let reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    use crate::varint::encode_varint_to_vec;
    let mut data = Vec::new();
    encode_varint_to_vec(0, &mut data); // flags = 0
    encode_varint_to_vec(42, &mut data); // error = 42

    let mut cursor = Cursor::new(&data[..]);

    match reader.read_flags(&mut cursor).unwrap() {
        FlagsResult::IoError(code) => assert_eq!(code, 42),
        other => panic!("expected IoError(42), got {other:?}"),
    }
}

#[test]
fn is_abbreviated_follower_helper() {
    use crate::flist::flags::{FileFlags, XMIT_HLINK_FIRST, XMIT_HLINKED};

    let mut reader = FileListReader::new(test_protocol()).with_preserve_hard_links(true);
    reader.set_ndx_start(100);

    let flags_none = FileFlags::new(0, 0);
    assert!(!reader.is_abbreviated_follower(flags_none, Some(150)));

    let flags_leader = FileFlags::new(0, XMIT_HLINKED | XMIT_HLINK_FIRST);
    assert!(!reader.is_abbreviated_follower(flags_leader, Some(150)));

    let flags_follower = FileFlags::new(0, XMIT_HLINKED);
    // Follower with idx >= ndx_start is abbreviated
    assert!(reader.is_abbreviated_follower(flags_follower, Some(150)));
    // Follower with idx < ndx_start is unabbreviated
    assert!(!reader.is_abbreviated_follower(flags_follower, Some(50)));
    // Follower with no idx is not abbreviated
    assert!(!reader.is_abbreviated_follower(flags_follower, None));
}

/// EDG-PANIC.5 regression: the coupled invariant between
/// `is_abbreviated_follower` and the `hardlink_idx` `Option` is enforced
/// here so a future refactor that breaks the coupling cannot reach the
/// `read_entry_with_flist` panic site. The helper returns `false` for
/// `None` under every flag combination, so `read_entry_with_flist` only
/// pattern-matches `Some(idx)` when the helper has already proven the
/// option is populated; the `else` branch returns a typed
/// `io::Error::InvalidData` as defense-in-depth.
#[test]
fn is_abbreviated_follower_rejects_missing_idx_under_all_flag_combinations() {
    use crate::flist::flags::{FileFlags, XMIT_HLINK_FIRST, XMIT_HLINKED};

    let mut reader = FileListReader::new(test_protocol()).with_preserve_hard_links(true);
    reader.set_ndx_start(100);

    // Every combination of HLINKED / HLINK_FIRST: with `hardlink_idx = None`,
    // the helper must report `false` so the panic path stays unreachable.
    for base in [0u8, XMIT_HLINKED, XMIT_HLINKED | XMIT_HLINK_FIRST] {
        let flags = FileFlags::new(0, base);
        assert!(
            !reader.is_abbreviated_follower(flags, None),
            "is_abbreviated_follower returned true for None under flags 0x{base:x}",
        );
    }
}

#[test]
fn read_write_round_trip_with_atime() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags).with_preserve_atimes(true);

    let mut entry = FileEntry::new_file("test.txt".into(), 100, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_atime(1700001000);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags).with_preserve_atimes(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "test.txt");
    assert_eq!(read_entry.atime(), 1700001000);
}

#[test]
fn read_write_round_trip_with_same_atime() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags).with_preserve_atimes(true);

    let mut entry1 = FileEntry::new_file("file1.txt".into(), 100, 0o100644);
    entry1.set_mtime(1700000000, 0);
    entry1.set_atime(1700001000);

    let mut entry2 = FileEntry::new_file("file2.txt".into(), 200, 0o100644);
    entry2.set_mtime(1700000000, 0);
    entry2.set_atime(1700001000);

    writer.write_entry(&mut data, &entry1).unwrap();
    writer.write_entry(&mut data, &entry2).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags).with_preserve_atimes(true);

    let read_entry1 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry1.atime(), 1700001000);

    let read_entry2 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry2.atime(), 1700001000);
}

#[test]
fn read_write_round_trip_with_crtime() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags).with_preserve_crtimes(true);

    let mut entry = FileEntry::new_file("test.txt".into(), 100, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_crtime(1699999000);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags).with_preserve_crtimes(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "test.txt");
    assert_eq!(read_entry.crtime(), 1699999000);
}

#[test]
fn read_write_round_trip_with_crtime_eq_mtime() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags).with_preserve_crtimes(true);

    let mut entry = FileEntry::new_file("test.txt".into(), 100, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_crtime(1700000000);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags).with_preserve_crtimes(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.crtime(), 1700000000);
    assert_eq!(read_entry.crtime(), read_entry.mtime());
}

#[test]
fn read_write_round_trip_directory_with_content() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags);

    let mut entry = FileEntry::new_directory("mydir".into(), 0o040755);
    entry.set_mtime(1700000000, 0);
    entry.set_content_dir(true);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "mydir");
    assert!(read_entry.is_dir());
    assert!(read_entry.content_dir());
}

#[test]
fn read_write_round_trip_directory_without_content() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags);

    let mut entry = FileEntry::new_directory("implied_dir".into(), 0o040755);
    entry.set_mtime(1700000000, 0);
    entry.set_content_dir(false);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "implied_dir");
    assert!(read_entry.is_dir());
    assert!(!read_entry.content_dir());
}

#[test]
fn read_write_round_trip_with_all_times() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let mut writer = FileListWriter::with_compat_flags(protocol, flags)
        .with_preserve_atimes(true)
        .with_preserve_crtimes(true);

    let mut entry = FileEntry::new_file("complete.txt".into(), 500, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_atime(1700001000);
    entry.set_crtime(1699990000);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags)
        .with_preserve_atimes(true)
        .with_preserve_crtimes(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "complete.txt");
    assert_eq!(read_entry.mtime(), 1700000000);
    assert_eq!(read_entry.atime(), 1700001000);
    assert_eq!(read_entry.crtime(), 1699990000);
}

#[test]
fn preserve_atimes_builder() {
    let reader = FileListReader::new(test_protocol()).with_preserve_atimes(true);
    assert!(reader.preserve_atimes);
}

#[test]
fn preserve_crtimes_builder() {
    let reader = FileListReader::new(test_protocol()).with_preserve_crtimes(true);
    assert!(reader.preserve_crtimes);
}

// Protocol 28/29 specific tests for rdev handling

#[test]
fn read_device_entry_protocol_29_byte_minor() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(29u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let mut entry = FileEntry::new_block_device("dev/sda".into(), 0o644, 8, 0);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "dev/sda");
    assert_eq!(read_entry.rdev_major(), Some(8));
    assert_eq!(read_entry.rdev_minor(), Some(0));
}

#[test]
fn read_device_entry_protocol_29_int_minor() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(29u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let mut entry = FileEntry::new_block_device("dev/nvme0n1".into(), 0o644, 259, 65536);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "dev/nvme0n1");
    assert_eq!(read_entry.rdev_major(), Some(259));
    assert_eq!(read_entry.rdev_minor(), Some(65536));
}

#[test]
fn read_device_entry_protocol_28_same_major_optimization() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(28u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let mut entry1 = FileEntry::new_block_device("dev/sda1".into(), 0o644, 8, 1);
    entry1.set_mtime(1700000000, 0);

    let mut entry2 = FileEntry::new_block_device("dev/sda2".into(), 0o644, 8, 2);
    entry2.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry1).unwrap();
    writer.write_entry(&mut data, &entry2).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let read1 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read1.rdev_major(), Some(8));
    assert_eq!(read1.rdev_minor(), Some(1));

    let read2 = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read2.rdev_major(), Some(8));
    assert_eq!(read2.rdev_minor(), Some(2));
}

#[test]
fn read_device_entry_protocol_30_uses_varint_minor() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(30u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let mut entry = FileEntry::new_block_device("dev/loop0".into(), 0o644, 7, 12345);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.rdev_major(), Some(7));
    assert_eq!(read_entry.rdev_minor(), Some(12345));
}

#[test]
fn read_name_rejects_invalid_prefix_length() {
    use crate::flist::flags::XMIT_SAME_NAME;
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    let xmit_flags = XMIT_SAME_NAME;
    encode_varint_to_vec(i32::from(xmit_flags), &mut data);
    data.push(5u8); // same_len = 5, but prev_name is empty
    data.push(4u8);
    data.extend_from_slice(b"test");

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let result = reader.read_entry(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("exceeds previous name length"));
}

#[test]
fn read_entry_truncated_name_fails() {
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(100u8); // suffix_len: 100, but only 4 bytes follow
    data.extend_from_slice(b"test");

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let result = reader.read_entry(&mut cursor);
    assert!(result.is_err(), "Expected error for truncated name data");
}

// Truncated wire format tests

/// Helper to assert UnexpectedEof error from truncated data.
fn assert_unexpected_eof(result: io::Result<Option<FileEntry>>, context: &str) {
    match result {
        Err(e) => {
            assert_eq!(
                e.kind(),
                io::ErrorKind::UnexpectedEof,
                "{}: expected UnexpectedEof, got {:?}",
                context,
                e.kind()
            );
        }
        Ok(entry) => {
            panic!(
                "{}: expected UnexpectedEof error, got Ok({:?})",
                context,
                entry.map(|e| e.name().to_string())
            );
        }
    }
}

#[test]
fn truncated_empty_input() {
    let data: &[u8] = &[];
    let mut cursor = Cursor::new(data);
    let mut reader = FileListReader::new(test_protocol());

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "empty input");
}

#[test]
fn truncated_flags_byte_nonvarint() {
    let data: &[u8] = &[];
    let mut cursor = Cursor::new(data);
    let mut reader = FileListReader::new(test_protocol());

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated flags byte (non-varint)");
}

#[test]
fn truncated_flags_varint_incomplete() {
    let data: &[u8] = &[0x80]; // Incomplete varint
    let mut cursor = Cursor::new(data);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated varint flags");
}

#[test]
fn truncated_extended_flags_byte() {
    use crate::flist::flags::XMIT_EXTENDED_FLAGS;

    let data: &[u8] = &[XMIT_EXTENDED_FLAGS];
    let mut cursor = Cursor::new(data);
    let mut reader = FileListReader::new(test_protocol());

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated extended flags byte");
}

#[test]
fn truncated_name_length_byte() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated name length byte");
}

#[test]
fn truncated_name_data_partial() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(10u8);
    data.extend_from_slice(b"abc");

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated name data (partial)");
}

#[test]
fn truncated_same_name_prefix_byte() {
    use crate::flist::flags::XMIT_SAME_NAME;
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(i32::from(XMIT_SAME_NAME), &mut data);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated same_name prefix byte");
}

#[test]
fn truncated_size_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated size field");
}

#[test]
fn truncated_size_field_partial_varlong() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(0xFF); // Incomplete varlong

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated size field (partial varlong)");
}

#[test]
fn truncated_mtime_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(100u8);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated mtime field");
}

#[test]
fn truncated_mode_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(100u8);
    data.push(0u8);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated mode field");
}

#[test]
fn truncated_mode_field_partial() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&[0x44, 0x81]); // Partial mode (2 of 4 bytes)

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated mode field (partial)");
}

#[test]
fn truncated_uid_field_with_preserve_uid() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_uid(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated uid field");
}

#[test]
fn truncated_gid_field_with_preserve_gid() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"test");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_gid(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated gid field");
}

#[test]
fn truncated_symlink_target_length() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"link");
    data.push(0u8);
    data.push(0u8);
    data.extend_from_slice(&0o120777u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_links(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated symlink target length");
}

#[test]
fn truncated_symlink_target_data() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"link");
    data.push(0u8);
    data.push(0u8);
    data.extend_from_slice(&0o120777u32.to_le_bytes());
    data.push(20u8);
    data.extend_from_slice(b"/etc"); // Only 4 of 20 bytes

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_links(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated symlink target data");
}

#[test]
fn truncated_device_major() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(7u8);
    data.extend_from_slice(b"dev/sda");
    data.push(0u8);
    data.push(0u8);
    data.extend_from_slice(&0o060644u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_devices(true)
            .with_preserve_specials(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated device major");
}

#[test]
fn truncated_device_minor() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(7u8);
    data.extend_from_slice(b"dev/sda");
    data.push(0u8);
    data.push(0u8);
    data.extend_from_slice(&0o060644u32.to_le_bytes());
    data.push(8u8);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_devices(true)
            .with_preserve_specials(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated device minor");
}

#[test]
fn truncated_atime_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_atimes(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated atime field");
}

#[test]
fn truncated_checksum_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_always_checksum(16);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated checksum field");
}

#[test]
fn truncated_checksum_field_partial() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());
    data.extend_from_slice(&[0xAB, 0xCD, 0xEF, 0x12]); // 4 of 16 bytes

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_always_checksum(16);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated checksum field (partial)");
}

#[test]
fn truncated_hardlink_index() {
    use crate::flist::flags::XMIT_HLINKED;
    use crate::varint::encode_varint_to_vec;

    let flags_value = (0x01) | (i32::from(XMIT_HLINKED) << 8);
    let mut data = Vec::new();
    encode_varint_to_vec(flags_value, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"link");

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_hard_links(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated hardlink index");
}

#[test]
fn truncated_user_name_length() {
    use crate::flist::flags::XMIT_USER_NAME_FOLLOWS;
    use crate::varint::encode_varint_to_vec;

    let flags_value = (0x01) | (i32::from(XMIT_USER_NAME_FOLLOWS) << 8);
    let mut data = Vec::new();
    encode_varint_to_vec(flags_value, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);
    data.extend_from_slice(&0o100644u32.to_le_bytes());
    data.push(100u8); // UID

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_uid(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated user name length");
}

#[test]
fn truncated_user_name_data() {
    use crate::flist::flags::XMIT_USER_NAME_FOLLOWS;
    use crate::varint::{encode_varint_to_vec, write_varlong};

    // The size and mtime fields are variable-length (varlong30 / varlong) on
    // protocol >= 30, so they must be written with the real encoders for the
    // rest of the entry to stay byte-aligned. A prior hand-rolled layout used
    // single bytes for size/mtime, which left the mode field mis-aligned and
    // read a garbage type - now caught by the entry mode-type validation. Here
    // the mode is a valid regular file, so the decode reaches the truncated
    // user-name blob and surfaces UnexpectedEof, the behaviour under test.
    let flags_value = 0x01 | (i32::from(XMIT_USER_NAME_FOLLOWS) << 8);
    let mut data = Vec::new();
    encode_varint_to_vec(flags_value, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    write_varlong(&mut data, 100, 3).unwrap(); // size
    write_varlong(&mut data, 0, 4).unwrap(); // mtime
    data.extend_from_slice(&0o100644u32.to_le_bytes()); // mode: regular file
    encode_varint_to_vec(100, &mut data); // UID (varint on protocol >= 30)
    data.push(10u8); // User name length: 10
    data.extend_from_slice(b"user"); // Only 4 of 10 bytes

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_uid(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated user name data");
}

#[test]
fn truncated_crtime_field() {
    use crate::varint::encode_varint_to_vec;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS)
            .with_preserve_crtimes(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated crtime field");
}

#[test]
fn truncated_nsec_field() {
    use crate::flist::flags::XMIT_MOD_NSEC;
    use crate::varint::encode_varint_to_vec;

    let protocol = ProtocolVersion::try_from(31u8).unwrap();
    let flags_value = (0x01) | (i32::from(XMIT_MOD_NSEC) << 8);
    let mut data = Vec::new();
    encode_varint_to_vec(flags_value, &mut data);
    data.push(4u8);
    data.extend_from_slice(b"file");
    data.push(100u8);
    data.push(0u8);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(protocol, CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated nsec field");
}

#[test]
fn truncated_long_name_varint() {
    use crate::flist::flags::XMIT_LONG_NAME;
    use crate::varint::encode_varint_to_vec;

    let flags_value = i32::from(XMIT_LONG_NAME) | 0x01;
    let mut data = Vec::new();
    encode_varint_to_vec(flags_value, &mut data);
    data.push(0x80); // Incomplete varint

    let mut cursor = Cursor::new(&data[..]);
    let mut reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated long name varint");
}

#[test]
fn truncated_protocol_29_device_minor_int() {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(29u8).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let mut entry = FileEntry::new_block_device("dev/nvme0n1".into(), 0o644, 259, 65536);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let truncated_data = &data[..data.len() - 2];

    let mut cursor = Cursor::new(truncated_data);
    let mut reader = FileListReader::new(protocol)
        .with_preserve_devices(true)
        .with_preserve_specials(true);

    let result = reader.read_entry(&mut cursor);
    assert_unexpected_eof(result, "truncated protocol 29 device minor (int)");
}

/// Verifies the reader correctly decodes varlong-encoded large file sizes
/// above the 2^31 (2 GB) boundary.
#[test]
fn read_large_file_size_3gb() {
    use crate::flist::write::FileListWriter;

    const SIZE_3GB: u64 = 3 * 1024 * 1024 * 1024;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    let mut entry = FileEntry::new_file("huge_3gb.dat".into(), SIZE_3GB, 0o100644);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "huge_3gb.dat");
    assert_eq!(
        read_entry.size(),
        SIZE_3GB,
        "Reader should correctly decode 3GB file size (above 2^31 boundary)"
    );
}

/// Verifies the reader correctly decodes varlong-encoded very large file sizes
/// above the 2^32 (4 GB) boundary.
#[test]
fn read_large_file_size_5gb() {
    use crate::flist::write::FileListWriter;

    const SIZE_5GB: u64 = 5 * 1024 * 1024 * 1024;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    let mut entry = FileEntry::new_file("huge_5gb.dat".into(), SIZE_5GB, 0o100644);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "huge_5gb.dat");
    assert_eq!(
        read_entry.size(),
        SIZE_5GB,
        "Reader should correctly decode 5GB file size (above 2^32 boundary)"
    );
}

/// Tests critical size boundaries (2^31, 2^32) that represent the limits
/// of 32-bit signed and unsigned integer ranges.
#[test]
fn read_large_file_sizes_at_boundaries() {
    use crate::flist::write::FileListWriter;

    let boundary_sizes: &[(u64, &str)] = &[
        ((1u64 << 31) - 1, "max_i32"),
        (1u64 << 31, "2gb"),
        ((1u64 << 31) + 1, "2gb_plus_1"),
        ((1u64 << 32) - 1, "max_u32"),
        (1u64 << 32, "4gb"),
        ((1u64 << 32) + 1, "4gb_plus_1"),
    ];

    let protocol = test_protocol();

    for (size, label) in boundary_sizes {
        let mut data = Vec::new();
        let mut writer = FileListWriter::new(protocol);

        let filename = format!("boundary_{label}.bin");
        let mut entry = FileEntry::new_file(filename.clone().into(), *size, 0o100644);
        entry.set_mtime(1700000000, 0);

        writer.write_entry(&mut data, &entry).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), &filename);
        assert_eq!(
            read_entry.size(),
            *size,
            "Reader should correctly decode size {size} at {label} boundary"
        );
    }
}

// MAXPATHLEN filename length validation tests
// upstream: flist.c `l2 >= MAXPATHLEN - l1` - reject names exceeding MAXPATHLEN.

#[test]
fn read_entry_rejects_name_exceeding_maxpathlen() {
    use crate::flist::flags::XMIT_LONG_NAME;
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    // Craft a wire entry with XMIT_LONG_NAME and suffix_len = 4096 (>= MAXPATHLEN).
    let mut data = Vec::new();
    let xmit_flags = 0x01u16 | u16::from(XMIT_LONG_NAME);
    encode_varint_to_vec(i32::from(xmit_flags), &mut data);
    // XMIT_LONG_NAME: suffix_len is read via codec (varint for proto 30+)
    encode_varint_to_vec(4096, &mut data);
    // We don't need actual bytes since the length check should reject first.
    data.extend(std::iter::repeat_n(b'a', 4096));

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let result = reader.read_entry(&mut cursor);
    assert!(result.is_err(), "name at MAXPATHLEN should be rejected");
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // upstream: flist.c:1066-1068 - the diagnostic names the operands that made
    // the entry unreadable, and `overflow:` is the token an operator (and
    // rsync-3.5.2/testsuite/proto-sender-selftest_test.py) greps the daemon log for.
    assert_eq!(
        err.to_string(),
        "overflow: xflags=0x41 l1=0 l2=4096 lastname=",
        "the refusal must be worded as upstream words it"
    );
}

#[test]
fn read_entry_accepts_name_below_maxpathlen() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    // A name of 255 bytes is well below MAXPATHLEN and should round-trip.
    let long_name = "a".repeat(255);
    let mut entry = FileEntry::new_file(long_name.into(), 42, 0o100644);
    entry.set_mtime(1700000000, 0);
    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name().len(), 255);
}

// Zero-length filename validation tests
// upstream: flist.c:2501-2506 - the sender skips empty names. These tests verify
// that the receiver also rejects zero-length filenames as defense-in-depth.

#[test]
fn read_entry_rejects_zero_length_filename() {
    use crate::varint::encode_varint_to_vec;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let mut data = Vec::new();
    encode_varint_to_vec(0x01, &mut data);
    data.push(0u8); // suffix_len = 0

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::with_compat_flags(protocol, flags);

    let result = reader.read_entry(&mut cursor);
    assert!(result.is_err(), "zero-length filename should be rejected");
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("zero-length filename"),
        "error message should mention zero-length filename, got: {err}"
    );
}

#[test]
fn read_entry_accepts_non_empty_filename() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);

    let mut entry = FileEntry::new_file("a".into(), 1, 0o100644);
    entry.set_mtime(1700000000, 0);

    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);

    let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
    assert_eq!(read_entry.name(), "a");
}

#[test]
fn read_entry_rejects_zero_length_filename_nonvarint() {
    let data: &[u8] = &[
        0x01, // flags byte
        0x00, // suffix_len = 0
    ];

    let mut cursor = Cursor::new(data);
    let mut reader = FileListReader::new(test_protocol());

    let result = reader.read_entry(&mut cursor);
    assert!(result.is_err(), "zero-length filename should be rejected");
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("zero-length filename"));
}

/// Tests large file sizes with legacy protocol 29 (longint encoding).
#[test]
fn read_large_file_size_legacy_protocol() {
    use crate::flist::write::FileListWriter;

    const SIZE_3GB: u64 = 3 * 1024 * 1024 * 1024;
    const SIZE_5GB: u64 = 5 * 1024 * 1024 * 1024;

    let protocol = ProtocolVersion::try_from(29u8).unwrap();

    for (size, label) in [(SIZE_3GB, "3GB"), (SIZE_5GB, "5GB")] {
        let mut data = Vec::new();
        let mut writer = FileListWriter::new(protocol);

        let mut entry = FileEntry::new_file("legacy_large.bin".into(), size, 0o100644);
        entry.set_mtime(1700000000, 0);

        writer.write_entry(&mut data, &entry).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(
            read_entry.size(),
            size,
            "Legacy protocol reader should correctly decode {label} file size"
        );
    }
}

/// Verifies that non-varint mode consumes exactly one zero byte for end-of-list.
///
/// Upstream: `flist.c:recv_file_list()` - without `xfer_flags_as_varint`,
/// `read_byte(f)` returns 0 and the loop breaks immediately.
#[test]
fn read_end_of_list_nonvarint_consumes_single_byte() {
    let reader = FileListReader::new(test_protocol());
    let data = [0x00, 0xFF];
    let mut cursor = Cursor::new(&data[..]);

    let result = reader.read_flags(&mut cursor).unwrap();
    assert!(matches!(result, FlagsResult::EndOfList));
    assert_eq!(
        cursor.position(),
        1,
        "non-varint end-of-list must consume exactly 1 byte"
    );
}

/// Verifies that varint mode consumes exactly two zero bytes for end-of-list
/// (varint(0) for flags + varint(0) for error code).
///
/// Upstream: `flist.c:recv_file_list()` - with `xfer_flags_as_varint`,
/// `read_varint(f)` returns 0 for flags, then `read_varint(f)` returns 0 for error.
#[test]
fn read_end_of_list_varint_consumes_two_bytes() {
    let reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);
    let data = [0x00, 0x00, 0xFF];
    let mut cursor = Cursor::new(&data[..]);

    let result = reader.read_flags(&mut cursor).unwrap();
    assert!(matches!(result, FlagsResult::EndOfList));
    assert_eq!(
        cursor.position(),
        2,
        "varint end-of-list must consume exactly 2 bytes (flags=0 + error=0)"
    );
}

/// Verifies that varint mode with non-zero error code consumes the second
/// varint and returns IoError.
///
/// Upstream: `flist.c:recv_file_list()` - flags varint = 0, error varint != 0
/// causes `io_error |= err`.
#[test]
fn read_end_of_list_varint_with_error_returns_io_error() {
    use crate::varint::encode_varint_to_vec;

    let reader =
        FileListReader::with_compat_flags(test_protocol(), CompatibilityFlags::VARINT_FLIST_FLAGS);

    let mut data = Vec::new();
    encode_varint_to_vec(0, &mut data);
    encode_varint_to_vec(7, &mut data);
    data.push(0xFF); // sentinel

    let mut cursor = Cursor::new(&data[..]);
    let result = reader.read_flags(&mut cursor).unwrap();

    match result {
        FlagsResult::IoError(code) => assert_eq!(code, 7),
        other => panic!("expected IoError(7), got {other:?}"),
    }
    assert_eq!(
        cursor.position() as usize,
        data.len() - 1,
        "must consume flags varint + error varint but not the sentinel"
    );
}

/// Verifies round-trip: varint write_end -> read_flags produces EndOfList
/// and consumes exactly the written bytes.
#[test]
fn read_write_end_of_list_varint_round_trip_exact_bytes() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let flags = CompatibilityFlags::VARINT_FLIST_FLAGS;

    let writer = FileListWriter::with_compat_flags(protocol, flags);
    let mut buf = Vec::new();
    writer.write_end(&mut buf, None).unwrap();

    assert_eq!(buf, [0x00, 0x00], "varint end marker without error");

    let reader = FileListReader::with_compat_flags(protocol, flags);
    let mut cursor = Cursor::new(&buf[..]);
    let result = reader.read_flags(&mut cursor).unwrap();

    assert!(matches!(result, FlagsResult::EndOfList));
    assert_eq!(
        cursor.position() as usize,
        buf.len(),
        "must consume all written bytes"
    );
}

/// Verifies round-trip: non-varint write_end -> read_flags produces EndOfList
/// and consumes exactly one byte.
#[test]
fn read_write_end_of_list_nonvarint_round_trip_exact_bytes() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();

    let writer = FileListWriter::new(protocol);
    let mut buf = Vec::new();
    writer.write_end(&mut buf, None).unwrap();

    assert_eq!(buf, [0x00], "non-varint end marker");

    let reader = FileListReader::new(protocol);
    let mut cursor = Cursor::new(&buf[..]);
    let result = reader.read_flags(&mut cursor).unwrap();

    assert!(matches!(result, FlagsResult::EndOfList));
    assert_eq!(
        cursor.position() as usize,
        buf.len(),
        "must consume all written bytes"
    );
}

/// Serializes a single entry whose file type nibble has been forced to `mode`.
///
/// The entry is built as a regular file, then `set_mode` overrides the mode
/// field so the writer emits an arbitrary (possibly bogus) type on the wire.
/// This lets the reader-side type validation be exercised in isolation.
fn entry_bytes_with_mode(protocol: ProtocolVersion, mode: u32) -> Vec<u8> {
    use crate::flist::write::FileListWriter;

    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);
    let mut entry = FileEntry::new_file("x".into(), 0, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_mode(mode);
    writer.write_entry(&mut data, &entry).unwrap();
    data
}

/// upstream: flist.c:1222-1231 recv_file_entry() rejects any file mode whose
/// S_IFMT type bits are not a standard file type. Without this a malicious or
/// buggy sender could smuggle a garbage mode past the downstream S_ISxxx
/// checks; oc previously coerced unknown types to Regular. `0o070000` is an
/// unused S_IFMT nibble, so the entry must be refused as protocol garbage.
#[test]
fn read_entry_rejects_invalid_mode_type() {
    let protocol = test_protocol();
    let data = entry_bytes_with_mode(protocol, 0o070644);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let err = reader.read_entry(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // upstream flist.c:1229 exit_cleanup(RERR_PROTOCOL) (exit 2), not
    // RERR_STREAMIO(12); the error must carry the ProtocolViolation marker.
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::ProtocolViolation,
            >
        ),
        "invalid file mode must be tagged RERR_PROTOCOL",
    );
}

/// Every standard S_IFMT type (reg/dir/lnk/chr/blk/fifo/sock) stays acceptable,
/// so the hardening in `read_entry_rejects_invalid_mode_type` never rejects a
/// legitimate entry. upstream: flist.c:1223-1225 S_ISREG/DIR/LNK/CHR/BLK/FIFO/SOCK.
#[test]
fn read_entry_accepts_all_standard_mode_types() {
    let protocol = test_protocol();
    // S_IFREG, S_IFDIR, S_IFLNK, S_IFCHR, S_IFBLK, S_IFIFO, S_IFSOCK with perms.
    let modes = [
        0o100644, 0o040755, 0o120777, 0o020660, 0o060660, 0o010644, 0o140755,
    ];
    for mode in modes {
        let data = entry_bytes_with_mode(protocol, mode);
        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);
        let entry = reader
            .read_entry(&mut cursor)
            .unwrap_or_else(|e| panic!("mode {mode:o} must be accepted: {e}"))
            .expect("entry present");
        assert_eq!(entry.mode(), mode, "mode {mode:o} must round-trip");
    }
}

/// upstream: flist.c:1222 - the mode-0 sentinel (a vanished source arg) is only
/// legitimate under `--delete-missing-args` (missing_args == 2). With the flag
/// set, the sentinel is accepted rather than rejected as an invalid type.
#[test]
fn read_entry_accepts_mode_zero_sentinel_with_delete_missing_args() {
    let protocol = test_protocol();
    let data = entry_bytes_with_mode(protocol, 0);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol).with_delete_missing_args(true);
    let entry = reader
        .read_entry(&mut cursor)
        .expect("mode-0 sentinel accepted")
        .expect("entry present");
    assert_eq!(entry.mode(), 0);
}

/// Without `--delete-missing-args` a mode-0 entry is not a sentinel and its
/// (empty) type bits are invalid, so upstream rejects it - as must oc.
/// upstream: flist.c:1222 `mode != 0 || missing_args != 2`.
#[test]
fn read_entry_rejects_mode_zero_without_delete_missing_args() {
    let protocol = test_protocol();
    let data = entry_bytes_with_mode(protocol, 0);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let err = reader.read_entry(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

/// upstream: flist.c:1122-1128 recv_file_entry() validates the abbreviated
/// hard-link follower's reference index against the entries received so far
/// (`first_hlink_ndx < 0 || first_hlink_ndx >= flist->ndx_start + flist->used`)
/// and aborts with exit_cleanup(RERR_PROTOCOL) when it is out of range. A
/// hostile sender that points a follower past the leaders it has actually sent
/// must be refused with a protocol error - not decoded on with zero-filled
/// metadata, which would silently desync every subsequent entry in the stream.
#[test]
fn abbreviated_hardlink_follower_out_of_range_is_protocol_violation() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);

    // NDX 0: a valid leader. NDX 1: a follower whose index (99) points far
    // beyond the single leader received so far, so it is out of range.
    let mut leader = FileEntry::new_file("leader".into(), 100, 0o100644);
    leader.set_mtime(1700000000, 0);
    leader.set_hardlink_idx(u32::MAX);
    let mut follower = FileEntry::new_file("bogus".into(), 100, 0o100644);
    follower.set_hardlink_idx(99);

    writer.write_entry(&mut data, &leader).unwrap();
    writer.write_entry(&mut data, &follower).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);

    // Decode the leader; it is the only entry received so far.
    let mut segment: Vec<FileEntry> = Vec::new();
    let leader_entry = reader
        .read_entry_with_flist(&mut cursor, &segment)
        .expect("leader decodes")
        .expect("leader present");
    segment.push(leader_entry);

    // The out-of-range follower must abort with RERR_PROTOCOL, not zero-fill.
    let err = reader
        .read_entry_with_flist(&mut cursor, &segment)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::ProtocolViolation,
            >
        ),
        "out-of-range hard-link reference must be tagged RERR_PROTOCOL (exit 2)",
    );
    assert!(
        err.to_string().contains("hard-link reference out of range"),
        "error message must mirror upstream flist.c:1041, got: {err}",
    );
}

/// A follower whose reference index is in range (its leader precedes it in the
/// same segment) still decodes cleanly and inherits the leader's metadata,
/// proving the bounds check in
/// `abbreviated_hardlink_follower_out_of_range_is_protocol_violation` never
/// rejects a legitimate follower. upstream: flist.c:1122-1128.
#[test]
fn abbreviated_hardlink_follower_in_range_decodes() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);

    let mut leader = FileEntry::new_file("leader".into(), 500, 0o100644);
    leader.set_mtime(1700000000, 0);
    leader.set_hardlink_idx(u32::MAX);
    let mut follower = FileEntry::new_file("link".into(), 500, 0o100644);
    follower.set_hardlink_idx(0); // points to the leader at NDX 0

    writer.write_entry(&mut data, &leader).unwrap();
    writer.write_entry(&mut data, &follower).unwrap();
    writer.write_end(&mut data, None).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);

    // Thread the accumulating segment, exactly as the real receiver does.
    let mut segment: Vec<FileEntry> = Vec::new();
    loop {
        let next = reader
            .read_entry_with_flist(&mut cursor, &segment)
            .expect("entry decodes");
        match next {
            Some(entry) => segment.push(entry),
            None => break,
        }
    }

    assert_eq!(segment.len(), 2);
    assert_eq!(segment[1].name(), "link");
    assert_eq!(segment[1].hardlink_idx(), Some(0));
    // Follower metadata is skipped on the wire and copied from the leader.
    assert_eq!(segment[1].size(), 500);
    assert_eq!(segment[1].mtime(), 1700000000);
}

/// upstream: flist.c:1120-1126 recv_file_entry() bounds a follower's
/// reference on BOTH sides - `first_hlink_ndx < 0 || first_hlink_ndx >=
/// ndx_start + used` - and refuses with "hard-link reference out of range"
/// and exit_cleanup(RERR_PROTOCOL). A negative reference is never legitimate:
/// a sender only names leaders it has already sent. Checking only the upper
/// bound let a negative varint pass as an "unabbreviated" follower (it is
/// below ndx_start), so a hostile sender planted a bogus hard-link target that
/// the receiver accepted silently; -1 even aliases the leader sentinel.
#[test]
fn negative_hardlink_reference_is_protocol_violation() {
    use crate::flist::write::FileListWriter;
    let protocol = test_protocol();
    // The writer encodes the reference as a signed varint and, because it is
    // below first_ndx, in the unabbreviated form with full metadata: exactly
    // the stream a hostile sender produces. Every negative int32 varint is 5
    // bytes, so the other references are spliced over the -5 encoding.
    let mut follower = FileEntry::new_file("bogus".into(), 100, 0o100644);
    follower.set_mtime(1700000000, 0);
    follower.set_hardlink_idx(-5i32 as u32);
    let mut data = Vec::new();
    FileListWriter::new(protocol)
        .with_preserve_hard_links(true)
        .write_entry(&mut data, &follower)
        .unwrap();
    let mut minus_five = Vec::new();
    crate::encode_varint_to_vec(-5, &mut minus_five);
    let at = data
        .windows(minus_five.len())
        .position(|w| w == minus_five)
        .expect("the -5 reference is on the wire");
    for gnum in [-5i32, -1, i32::MIN] {
        let mut encoded = Vec::new();
        crate::encode_varint_to_vec(gnum, &mut encoded);
        assert_eq!(encoded.len(), minus_five.len());
        let mut wire = data.clone();
        wire[at..at + encoded.len()].copy_from_slice(&encoded);
        let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);
        let err = reader
            .read_entry_with_flist(&mut Cursor::new(&wire[..]), &[])
            .expect_err("a negative hard-link reference must be refused");
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    crate::ProtocolViolation,
                >
            ),
            "a negative reference must be tagged RERR_PROTOCOL (exit 2), got: {err}",
        );
        assert_eq!(
            err.to_string(),
            format!("hard-link reference out of range: {gnum} (0)"),
        );
    }
}
/// Positive control for `negative_hardlink_reference_is_protocol_violation`:
/// a non-negative reference below ndx_start (a leader in an earlier segment)
/// is legal and still decodes, so the new lower bound cannot be implemented
/// as "refuse every unabbreviated follower". upstream: flist.c:1120-1131.
#[test]
fn unabbreviated_hardlink_reference_to_an_earlier_segment_decodes() {
    use crate::flist::write::FileListWriter;
    let protocol = test_protocol();
    let mut follower = FileEntry::new_file("link".into(), 100, 0o100644);
    follower.set_mtime(1700000000, 0);
    follower.set_hardlink_idx(3);
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);
    writer.set_first_ndx(10);
    writer.write_entry(&mut data, &follower).unwrap();
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);
    reader.reset_for_new_segment(10);
    let entry = reader
        .read_entry_with_flist(&mut Cursor::new(&data[..]), &[])
        .expect("a reference into an earlier segment is legal")
        .expect("entry present");
    assert_eq!(entry.hardlink_idx(), Some(3));
    assert_eq!(entry.size(), 100);
}
/// Tests for ACL integration in the flist read path.
mod acl_integration {
    use super::*;
    use crate::acl::{AclCache, AclType, RsyncAcl, send_acl, send_rsync_acl};

    #[test]
    fn read_entry_with_access_acl() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("test_acl.txt".into(), 200, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        // upstream: flist.c send_acl() is called after send_file_entry()
        let mut acl = RsyncAcl::new();
        acl.user_obj = 0x06;
        acl.group_obj = 0x04;
        acl.other_obj = 0x04;
        let mut acl_cache = AclCache::new();
        send_rsync_acl(&mut data, &acl, AclType::Access, &mut acl_cache, None).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), "test_acl.txt");
        assert_eq!(read_entry.size(), 200);
        assert_eq!(read_entry.acl_ndx(), Some(0));
        assert!(read_entry.def_acl_ndx().is_none());

        let cached = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(cached.user_obj, 0x06);
        assert_eq!(cached.group_obj, 0x04);
        assert_eq!(cached.other_obj, 0x04);

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn read_directory_entry_with_access_and_default_acl() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_directory("mydir".into(), 0o755);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let access_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x05;
            a
        };
        let default_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x00;
            a
        };
        let mut acl_cache = AclCache::new();
        send_acl(
            &mut data,
            &access_acl,
            Some(&default_acl),
            true,
            &mut acl_cache,
            None,
        )
        .unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), "mydir");
        assert!(read_entry.is_dir());
        assert_eq!(read_entry.acl_ndx(), Some(0));
        assert_eq!(read_entry.def_acl_ndx(), Some(0));

        let cached_access = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(cached_access.user_obj, 0x07);
        assert_eq!(cached_access.other_obj, 0x05);

        let cached_default = reader.acl_cache().get_default(0).unwrap();
        assert_eq!(cached_default.user_obj, 0x07);
        assert_eq!(cached_default.other_obj, 0x00);

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// ACLs are NOT read for symlink entries (matching upstream behavior).
    #[test]
    fn read_symlink_entry_skips_acl() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol).with_preserve_links(true);
        let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_acls(true)
            .with_preserve_links(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.is_symlink());
        assert!(read_entry.acl_ndx().is_none());

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn read_entry_without_preserve_acls_skips_acl() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("test.txt".into(), 100, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.acl_ndx().is_none());
        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn multiple_entries_share_cached_acls() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();
        let mut acl_cache = AclCache::new();

        let acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x04;
            a
        };

        let mut writer = FileListWriter::new(protocol);
        for name in &["file1.txt", "file2.txt"] {
            let mut entry = FileEntry::new_file((*name).into(), 100, 0o100644);
            entry.set_mtime(1700000000, 0);
            writer.write_entry(&mut data, &entry).unwrap();
            send_rsync_acl(&mut data, &acl, AclType::Access, &mut acl_cache, None).unwrap();
        }

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let entry1 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let entry2 = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(entry1.name(), "file1.txt");
        assert_eq!(entry1.acl_ndx(), Some(0));
        assert_eq!(entry2.name(), "file2.txt");
        assert_eq!(entry2.acl_ndx(), Some(0));

        assert_eq!(reader.acl_cache().access_count(), 1);
    }

    #[test]
    fn different_acls_get_distinct_indices() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();
        let mut acl_cache = AclCache::new();

        let acl1 = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x04;
            a
        };
        let acl2 = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x06;
            a.group_obj = 0x04;
            a.other_obj = 0x00;
            a
        };

        let mut writer = FileListWriter::new(protocol);

        let mut entry = FileEntry::new_file("a.txt".into(), 100, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        send_rsync_acl(&mut data, &acl1, AclType::Access, &mut acl_cache, None).unwrap();

        let mut entry = FileEntry::new_file("b.txt".into(), 200, 0o100600);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        send_rsync_acl(&mut data, &acl2, AclType::Access, &mut acl_cache, None).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let e1 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let e2 = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(e1.acl_ndx(), Some(0));
        assert_eq!(e2.acl_ndx(), Some(1));
        assert_eq!(reader.acl_cache().access_count(), 2);

        let c1 = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(c1.user_obj, 0x07);
        let c2 = reader.acl_cache().get_access(1).unwrap();
        assert_eq!(c2.user_obj, 0x06);

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn acl_with_named_entries() {
        use crate::acl::IdAccess;
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("named_acl.txt".into(), 300, 0o100664);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut acl = RsyncAcl::new();
        acl.user_obj = 0x07;
        acl.group_obj = 0x05;
        acl.mask_obj = 0x07;
        acl.other_obj = 0x04;
        acl.names.push(IdAccess::user(1000, 0x07));
        acl.names.push(IdAccess::group(100, 0x05));

        let mut acl_cache = AclCache::new();
        send_rsync_acl(&mut data, &acl, AclType::Access, &mut acl_cache, None).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.acl_ndx(), Some(0));

        let cached = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(cached.user_obj, 0x07);
        assert_eq!(cached.mask_obj, 0x07);
        assert_eq!(cached.names.len(), 2);

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn directory_default_acl_cache_hit() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();
        let mut acl_cache = AclCache::new();

        let access_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x05;
            a
        };
        let default_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x00;
            a
        };

        let mut writer = FileListWriter::new(protocol);
        for name in &["dir1", "dir2"] {
            let mut entry = FileEntry::new_directory((*name).into(), 0o755);
            entry.set_mtime(1700000000, 0);
            writer.write_entry(&mut data, &entry).unwrap();
            send_acl(
                &mut data,
                &access_acl,
                Some(&default_acl),
                true,
                &mut acl_cache,
                None,
            )
            .unwrap();
        }

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_acls(true);

        let d1 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let d2 = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(d1.acl_ndx(), Some(0));
        assert_eq!(d1.def_acl_ndx(), Some(0));
        assert_eq!(d2.acl_ndx(), Some(0));
        assert_eq!(d2.def_acl_ndx(), Some(0));

        assert_eq!(reader.acl_cache().access_count(), 1);
        assert_eq!(reader.acl_cache().default_count(), 1);

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// Combined ACL + xattr reading respects upstream wire order.
    /// upstream: flist.c:1630-1637 - ACLs before xattrs on wire.
    #[test]
    fn combined_acl_and_xattr_reading() {
        use crate::flist::write::FileListWriter;
        use crate::varint::write_varint;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("both.txt".into(), 500, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut acl = RsyncAcl::new();
        acl.user_obj = 0x06;
        acl.group_obj = 0x04;
        acl.other_obj = 0x04;
        let mut acl_cache = AclCache::new();
        send_rsync_acl(&mut data, &acl, AclType::Access, &mut acl_cache, None).unwrap();

        // Wire format carries the full Linux xattr name verbatim, including
        // the "user." namespace prefix. upstream: xattrs.c:rsync_xal_get()
        // forwards the llistxattr(2) name unchanged.
        write_varint(&mut data, 0).unwrap();
        write_varint(&mut data, 1).unwrap();
        write_varint(&mut data, 10).unwrap();
        write_varint(&mut data, 5).unwrap();
        data.extend_from_slice(b"user.test\0");
        data.extend_from_slice(b"hello");

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_acls(true)
            .with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), "both.txt");
        assert_eq!(read_entry.acl_ndx(), Some(0));
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached_acl = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(cached_acl.user_obj, 0x06);

        let cached_xattr = reader.xattr_cache().get(0).unwrap();
        assert_eq!(cached_xattr.len(), 1);
        #[cfg(target_os = "linux")]
        assert_eq!(cached_xattr.entries()[0].name(), b"user.test");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(cached_xattr.entries()[0].name(), b"test");
        assert_eq!(cached_xattr.entries()[0].datum(), b"hello");

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// Directory with ACL + xattr: access ACL, default ACL, then xattr.
    #[test]
    fn directory_acl_and_xattr_combined() {
        use crate::flist::write::FileListWriter;
        use crate::varint::write_varint;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_directory("mydir".into(), 0o755);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let access_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x05;
            a.other_obj = 0x05;
            a
        };
        let default_acl = {
            let mut a = RsyncAcl::new();
            a.user_obj = 0x07;
            a.group_obj = 0x07;
            a.other_obj = 0x00;
            a
        };
        let mut acl_cache = AclCache::new();
        send_acl(
            &mut data,
            &access_acl,
            Some(&default_acl),
            true,
            &mut acl_cache,
            None,
        )
        .unwrap();

        // Wire format carries the full Linux xattr name verbatim, including
        // the "user." namespace prefix. upstream: xattrs.c:rsync_xal_get()
        // forwards the llistxattr(2) name unchanged. Non-Linux receivers
        // strip the prefix to recover the flat-namespace local name.
        write_varint(&mut data, 0).unwrap();
        write_varint(&mut data, 1).unwrap();
        write_varint(&mut data, 11).unwrap();
        write_varint(&mut data, 3).unwrap();
        data.extend_from_slice(b"user.label\0");
        data.extend_from_slice(b"foo");

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_acls(true)
            .with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.is_dir());
        assert_eq!(read_entry.acl_ndx(), Some(0));
        assert_eq!(read_entry.def_acl_ndx(), Some(0));
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached_def = reader.acl_cache().get_default(0).unwrap();
        assert_eq!(cached_def.other_obj, 0x00);

        let cached_xattr = reader.xattr_cache().get(0).unwrap();
        assert_eq!(cached_xattr.len(), 1);
        #[cfg(target_os = "linux")]
        assert_eq!(cached_xattr.entries()[0].name(), b"user.label");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(cached_xattr.entries()[0].name(), b"label");
        assert_eq!(cached_xattr.entries()[0].datum(), b"foo");

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// Symlink with xattrs but no ACLs - verifies symlinks skip ACL
    /// reading but still receive xattr data.
    #[test]
    fn symlink_skips_acl_but_reads_xattr() {
        use crate::flist::write::FileListWriter;
        use crate::varint::write_varint;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol).with_preserve_links(true);
        let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        write_varint(&mut data, 0).unwrap();
        write_varint(&mut data, 1).unwrap();
        write_varint(&mut data, 6).unwrap();
        write_varint(&mut data, 4).unwrap();
        data.extend_from_slice(b"label\0");
        data.extend_from_slice(b"test");

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_acls(true)
            .with_preserve_xattrs(true)
            .with_preserve_links(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.is_symlink());
        assert!(read_entry.acl_ndx().is_none());
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        assert_eq!(cursor.position() as usize, data.len());
    }
}

/// Tests for xattr integration in the flist read path.
mod xattr_integration {
    use super::*;
    use crate::varint::write_varint;

    /// Returns the expected local name after wire-to-local translation
    /// for a `user.<base>` wire name. Linux keeps the prefix verbatim;
    /// non-Linux strips it because the OS exposes a single flat
    /// namespace.
    fn expected_local_for_user_wire(base: &[u8]) -> Vec<u8> {
        #[cfg(target_os = "linux")]
        {
            [b"user.".as_slice(), base].concat()
        }
        #[cfg(not(target_os = "linux"))]
        {
            base.to_vec()
        }
    }

    /// Returns the wire-format name a Linux peer would emit for a
    /// `user.<base>` xattr. Upstream rsync sends xattr names byte-for-
    /// byte (`xattrs.c:555-563`), so the wire form keeps the `user.`
    /// prefix.
    fn user_wire_name(base: &[u8]) -> Vec<u8> {
        let mut wire = b"user.".to_vec();
        wire.extend_from_slice(base);
        wire
    }

    /// Helper to append literal xattr data to a buffer in wire format.
    fn write_literal_xattr(buf: &mut Vec<u8>, entries: &[(&[u8], &[u8])]) {
        write_varint(buf, 0).unwrap();
        write_varint(buf, entries.len() as i32).unwrap();
        for &(name, value) in entries {
            write_varint(buf, (name.len() + 1) as i32).unwrap();
            write_varint(buf, value.len() as i32).unwrap();
            buf.extend_from_slice(name);
            buf.push(0);
            buf.extend_from_slice(value);
        }
    }

    /// Helper to append a cache-hit xattr reference.
    fn write_xattr_cache_hit(buf: &mut Vec<u8>, index: u32) {
        write_varint(buf, (index + 1) as i32).unwrap();
    }

    #[test]
    fn read_entry_with_xattr() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("test_xattr.txt".into(), 300, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mime = user_wire_name(b"mime_type");
        let tag = user_wire_name(b"tag");
        write_literal_xattr(&mut data, &[(&mime, b"text/plain"), (&tag, b"test")]);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), "test_xattr.txt");
        assert_eq!(read_entry.size(), 300);
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached = reader.xattr_cache().get(0).unwrap();
        assert_eq!(cached.len(), 2);
        assert_eq!(
            cached.entries()[0].name(),
            expected_local_for_user_wire(b"mime_type"),
        );
        assert_eq!(cached.entries()[0].datum(), b"text/plain");
        assert_eq!(
            cached.entries()[1].name(),
            expected_local_for_user_wire(b"tag"),
        );
        assert_eq!(cached.entries()[1].datum(), b"test");

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn read_entry_without_preserve_xattrs_skips_xattr() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("test.txt".into(), 100, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.xattr_ndx().is_none());
        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn multiple_entries_share_cached_xattrs() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("file1.txt".into(), 100, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        let attr_wire = user_wire_name(b"attr");
        write_literal_xattr(&mut data, &[(&attr_wire, b"value")]);

        let mut entry = FileEntry::new_file("file2.txt".into(), 200, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        write_xattr_cache_hit(&mut data, 0);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_xattrs(true);

        let entry1 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let entry2 = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(entry1.name(), "file1.txt");
        assert_eq!(entry1.xattr_ndx(), Some(0));
        assert_eq!(entry2.name(), "file2.txt");
        assert_eq!(entry2.xattr_ndx(), Some(0));

        assert_eq!(reader.xattr_cache().len(), 1);

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn read_directory_entry_with_xattr() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_directory("mydir".into(), 0o755);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let selinux_wire = user_wire_name(b"selinux_context");
        write_literal_xattr(
            &mut data,
            &[(&selinux_wire, b"system_u:object_r:default_t:s0")],
        );

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.is_dir());
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached = reader.xattr_cache().get(0).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(
            cached.entries()[0].name(),
            expected_local_for_user_wire(b"selinux_context"),
        );

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// Symlink entries also receive xattr data (unlike ACLs, xattrs apply
    /// to all file types). Upstream: xattrs.c does not exclude symlinks.
    #[test]
    fn read_symlink_entry_with_xattr() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol).with_preserve_links(true);
        let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target".into());
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let sym_wire = user_wire_name(b"symattr");
        write_literal_xattr(&mut data, &[(&sym_wire, b"symval")]);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_xattrs(true)
            .with_preserve_links(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert!(read_entry.is_symlink());
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        assert_eq!(cursor.position() as usize, data.len());
    }

    /// When both ACLs and xattrs are enabled, ACLs are read first
    /// then xattrs, matching upstream wire order.
    #[test]
    fn read_entry_with_acl_and_xattr() {
        use crate::acl::{AclCache, AclType, RsyncAcl, send_rsync_acl};
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("both.txt".into(), 150, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        let mut acl = RsyncAcl::new();
        acl.user_obj = 0x06;
        acl.group_obj = 0x04;
        acl.other_obj = 0x04;
        let mut acl_cache = AclCache::new();
        send_rsync_acl(&mut data, &acl, AclType::Access, &mut acl_cache, None).unwrap();

        let key_wire = user_wire_name(b"key");
        write_literal_xattr(&mut data, &[(&key_wire, b"val")]);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol)
            .with_preserve_acls(true)
            .with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.name(), "both.txt");
        assert_eq!(read_entry.acl_ndx(), Some(0));
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached_acl = reader.acl_cache().get_access(0).unwrap();
        assert_eq!(cached_acl.user_obj, 0x06);

        let cached_xattr = reader.xattr_cache().get(0).unwrap();
        assert_eq!(cached_xattr.len(), 1);
        assert_eq!(
            cached_xattr.entries()[0].name(),
            expected_local_for_user_wire(b"key"),
        );
        assert_eq!(cached_xattr.entries()[0].datum(), b"val");

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn read_entry_with_empty_xattr_set() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);
        let mut entry = FileEntry::new_file("empty_xattr.txt".into(), 50, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();

        write_literal_xattr(&mut data, &[]);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_xattrs(true);

        let read_entry = reader.read_entry(&mut cursor).unwrap().unwrap();
        assert_eq!(read_entry.xattr_ndx(), Some(0));

        let cached = reader.xattr_cache().get(0).unwrap();
        assert!(cached.is_empty());

        assert_eq!(cursor.position() as usize, data.len());
    }

    #[test]
    fn multiple_distinct_xattr_sets() {
        use crate::flist::write::FileListWriter;

        let protocol = test_protocol();
        let mut data = Vec::new();

        let mut writer = FileListWriter::new(protocol);

        let mut entry = FileEntry::new_file("a.txt".into(), 100, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        let color_wire = user_wire_name(b"color");
        write_literal_xattr(&mut data, &[(&color_wire, b"red")]);

        let mut entry = FileEntry::new_file("b.txt".into(), 200, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        write_literal_xattr(&mut data, &[(&color_wire, b"blue")]);

        let mut entry = FileEntry::new_file("c.txt".into(), 300, 0o100644);
        entry.set_mtime(1700000000, 0);
        writer.write_entry(&mut data, &entry).unwrap();
        write_xattr_cache_hit(&mut data, 0);

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol).with_preserve_xattrs(true);

        let e1 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let e2 = reader.read_entry(&mut cursor).unwrap().unwrap();
        let e3 = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(e1.xattr_ndx(), Some(0));
        assert_eq!(e2.xattr_ndx(), Some(1));
        assert_eq!(e3.xattr_ndx(), Some(0)); // cache hit

        assert_eq!(reader.xattr_cache().len(), 2);

        let first = reader.xattr_cache().get(0).unwrap();
        assert_eq!(first.entries()[0].datum(), b"red");

        let second = reader.xattr_cache().get(1).unwrap();
        assert_eq!(second.entries()[0].datum(), b"blue");

        assert_eq!(cursor.position() as usize, data.len());
    }
}

/// Tests for filename encoding conversion (--iconv) on the receiver flist
/// ingest path.
///
/// Gated to unix: every helper and test inside builds non-UTF8 bytes via
/// `OsStrExt::from_bytes`, which has no Windows equivalent. Without the unix
/// gate the inner `use` items become unused on Windows under `-D warnings`.
///
/// upstream: flist.c recv_file_entry() iconv_buf(ic_recv, ...)
#[cfg(all(feature = "iconv", unix))]
mod iconv_integration {
    use super::*;
    use crate::flist::write::FileListWriter;
    use crate::iconv::FilenameConverter;

    /// Constructs wire bytes for a single file entry whose on-wire filename is
    /// the supplied raw byte sequence. Uses a writer with no iconv configured
    /// so the bytes hit the wire unchanged.
    #[cfg(unix)]
    fn write_entry_with_raw_name(wire_name: &[u8]) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let path = PathBuf::from(std::ffi::OsStr::from_bytes(wire_name));
        let mut entry = FileEntry::new_file(path, 100, 0o100644);
        entry.set_mtime(1_700_000_000, 0);

        let protocol = test_protocol();
        let mut writer = FileListWriter::new(protocol);
        let mut data = Vec::new();
        writer.write_entry(&mut data, &entry).unwrap();
        data
    }

    /// Receiver decodes ISO-8859-1 wire bytes into UTF-8 local bytes when an
    /// `--iconv=UTF-8,ISO-8859-1` converter is wired into the file list reader.
    #[cfg(unix)]
    #[test]
    fn read_entry_converts_latin1_wire_bytes_to_utf8() {
        // "café" in ISO-8859-1: c(0x63) a(0x61) f(0x66) é(0xe9)
        let latin1_wire: &[u8] = &[0x63, 0x61, 0x66, 0xe9];
        // "café" in UTF-8: c(0x63) a(0x61) f(0x66) é(0xc3 0xa9)
        let utf8_local: &[u8] = &[0x63, 0x61, 0x66, 0xc3, 0xa9];

        let data = write_entry_with_raw_name(latin1_wire);

        let converter = FilenameConverter::new("UTF-8", "ISO-8859-1").unwrap();
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol).with_iconv(converter);

        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        // Stored filename bytes must be local (UTF-8), not the wire bytes.
        assert_eq!(entry.name_bytes().as_ref(), utf8_local);
    }

    /// Without a converter, wire bytes pass through unchanged.
    #[cfg(unix)]
    #[test]
    fn read_entry_without_iconv_preserves_wire_bytes() {
        let wire: &[u8] = &[0x63, 0x61, 0x66, 0xe9];
        let data = write_entry_with_raw_name(wire);

        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol);
        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(entry.name_bytes().as_ref(), wire);
    }

    /// An identity converter (UTF-8 <-> UTF-8) is a no-op.
    #[cfg(unix)]
    #[test]
    fn read_entry_with_identity_converter_is_noop() {
        let utf8_wire: &[u8] = &[0x63, 0x61, 0x66, 0xc3, 0xa9];
        let data = write_entry_with_raw_name(utf8_wire);

        let converter = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol).with_iconv(converter);
        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(entry.name_bytes().as_ref(), utf8_wire);
    }

    /// Constructs wire bytes for a single symlink entry whose on-wire target is
    /// the supplied raw byte sequence. Writer has no iconv configured so the
    /// bytes hit the wire unchanged.
    #[cfg(unix)]
    fn write_symlink_with_raw_target(target_wire: &[u8]) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let target = PathBuf::from(std::ffi::OsStr::from_bytes(target_wire));
        let mut entry = FileEntry::new_symlink("link".into(), 0o777, target);
        entry.set_mtime(1_700_000_000, 0);

        let protocol = test_protocol();
        let mut writer = FileListWriter::new(protocol).with_preserve_links(true);
        let mut data = Vec::new();
        writer.write_entry(&mut data, &entry).unwrap();
        data
    }

    /// Symlink targets are decoded by `ic_recv` ONLY when `--iconv=LOCAL,REMOTE`
    /// is in effect AND CF_SYMLINK_ICONV has been negotiated
    /// (`with_symlink_iconv(true)`), mirroring the upstream `sender_symlink_iconv`
    /// path.
    ///
    /// upstream: flist.c:1550 recv_file_entry() - sender_symlink_iconv gate.
    #[cfg(unix)]
    #[test]
    fn read_symlink_target_converts_latin1_wire_bytes_to_utf8() {
        use std::os::unix::ffi::OsStrExt;

        // "café" target on the wire in ISO-8859-1
        let latin1_wire: &[u8] = &[0x63, 0x61, 0x66, 0xe9];
        // "café" decoded into UTF-8 local form
        let utf8_local: &[u8] = &[0x63, 0x61, 0x66, 0xc3, 0xa9];

        let data = write_symlink_with_raw_target(latin1_wire);

        let converter = FilenameConverter::new("UTF-8", "ISO-8859-1").unwrap();
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol)
            .with_preserve_links(true)
            .with_iconv(converter)
            .with_symlink_iconv(true);

        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        let target = entry.link_target().expect("symlink target present");
        assert_eq!(target.as_os_str().as_bytes(), utf8_local);
    }

    /// A converter WITHOUT negotiated CF_SYMLINK_ICONV (proto-30 / rsync 3.0.x
    /// peer) must leave the received symlink target as RAW wire bytes, even
    /// while filenames would be transcoded. This is the `read_sbuf` else branch
    /// at upstream flist.c:1573-1575 where `sender_symlink_iconv` is 0.
    ///
    /// upstream: compat.c:801-803 gate; flist.c:1550/1550 branch.
    #[cfg(unix)]
    #[test]
    fn read_symlink_target_without_negotiated_flag_preserves_wire_bytes() {
        use std::os::unix::ffi::OsStrExt;

        // "café" target on the wire in ISO-8859-1; must survive verbatim.
        let latin1_wire: &[u8] = &[0x63, 0x61, 0x66, 0xe9];

        let data = write_symlink_with_raw_target(latin1_wire);

        // Converter attached (would transcode) but symlink_iconv defaults false.
        let converter = FilenameConverter::new("UTF-8", "ISO-8859-1").unwrap();
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol)
            .with_preserve_links(true)
            .with_iconv(converter);

        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        let target = entry.link_target().expect("symlink target present");
        assert_eq!(
            target.as_os_str().as_bytes(),
            latin1_wire,
            "target must stay raw wire bytes without CF_SYMLINK_ICONV",
        );
        assert_eq!(
            reader.local_io_error(),
            0,
            "raw pass-through sets no io_error"
        );
    }

    /// Without a converter, the symlink target wire bytes pass through
    /// unchanged into the local-side `PathBuf`.
    #[cfg(unix)]
    #[test]
    fn read_symlink_target_without_iconv_preserves_wire_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let wire: &[u8] = &[0x63, 0x61, 0x66, 0xe9];
        let data = write_symlink_with_raw_target(wire);

        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol).with_preserve_links(true);
        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        let target = entry.link_target().expect("symlink target present");
        assert_eq!(target.as_os_str().as_bytes(), wire);
    }

    /// A received symlink target that cannot be strictly transcoded to the local
    /// charset (CF_SYMLINK_ICONV negotiated) must be EMPTIED and record
    /// `io_error` (exit 23), not kept as a `?`-mangled target.
    ///
    /// upstream: flist.c:1563-1571 recv_file_entry() - `io_error |=
    /// IOERR_GENERAL`, warn, `bp[0]='\0'`, `outbuf.len = 0`.
    #[cfg(unix)]
    #[test]
    fn read_symlink_target_strict_failure_empties_target_and_sets_io_error() {
        use std::os::unix::ffi::OsStrExt;

        // "あ" (U+3042) in UTF-8 has no ISO-8859-1 / windows-1252 representation,
        // so a strict remote(UTF-8) -> local(ISO-8859-1) conversion fails.
        let hiragana_utf8_wire: &[u8] = &[0xe3, 0x81, 0x82];
        let data = write_symlink_with_raw_target(hiragana_utf8_wire);

        let converter = FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap();
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol)
            .with_preserve_links(true)
            .with_iconv(converter)
            .with_symlink_iconv(true);

        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        let target = entry.link_target().expect("symlink entry retained");
        assert_eq!(
            target.as_os_str().as_bytes(),
            b"",
            "unconvertible target must be emptied, matching upstream",
        );
        assert_ne!(
            reader.local_io_error(),
            0,
            "strict symlink-target failure must record io_error (exit 23)",
        );
    }

    /// A received FILENAME that cannot be strictly transcoded to the local
    /// charset must be EMPTIED and record `io_error` (exit 23) - upstream's
    /// `outbuf.len = 0` semantics, NOT a lossy `?`-mangled name.
    ///
    /// upstream: flist.c:1087-1094 recv_file_entry() - `io_error |= IOERR_GENERAL`,
    /// FERROR_UTF8, `outbuf.len = 0`.
    #[cfg(unix)]
    #[test]
    fn read_entry_strict_filename_failure_empties_name_and_sets_io_error() {
        // "あ" (U+3042) UTF-8 wire name has no ISO-8859-1 / windows-1252
        // representation, forcing a strict conversion failure.
        let hiragana_utf8_wire: &[u8] = &[0xe3, 0x81, 0x82];
        let data = write_entry_with_raw_name(hiragana_utf8_wire);

        let converter = FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap();
        let protocol = test_protocol();
        let mut reader = FileListReader::new(protocol).with_iconv(converter);

        let mut cursor = io::Cursor::new(&data[..]);
        let entry = reader.read_entry(&mut cursor).unwrap().unwrap();

        assert_eq!(
            entry.name_bytes().as_ref(),
            b"",
            "unconvertible filename must be emptied, matching upstream",
        );
        assert_ne!(
            reader.local_io_error(),
            0,
            "strict filename failure must record io_error (exit 23)",
        );
    }
}

// Regression: `update_stats` must not panic when accumulator overflows.
// Upstream `flist.c:1640` uses signed int64 and wraps; oc-rsync used plain `+=`
// on u64, which panicked under `overflow-checks=true` (cargo-fuzz debug
// profile, hit by the `differential_flist` target). Saturate instead so the
// cosmetic counter never aborts the transfer.
#[test]
fn update_stats_saturates_on_file_size_overflow() {
    use crate::flist::entry::FileEntry;
    use std::path::PathBuf;

    let mut reader = FileListReader::new(test_protocol());
    let entry = FileEntry::new_file(PathBuf::from("a"), u64::MAX, 0o100644);

    reader.update_stats(&entry);
    reader.update_stats(&entry);

    assert_eq!(reader.stats().num_files, 2);
    assert_eq!(reader.stats().total_size, u64::MAX);
}

#[test]
fn update_stats_saturates_on_symlink_target_overflow() {
    use crate::flist::entry::FileEntry;
    use std::path::PathBuf;

    let mut reader = FileListReader::new(test_protocol());

    // Seed the accumulator at the cap so any further add must saturate.
    let primer = FileEntry::new_file(PathBuf::from("primer"), u64::MAX, 0o100644);
    reader.update_stats(&primer);

    let link = FileEntry::new_symlink(PathBuf::from("link"), 0o777, PathBuf::from("target"));
    reader.update_stats(&link);

    assert_eq!(reader.stats().num_symlinks, 1);
    assert_eq!(reader.stats().total_size, u64::MAX);
}

// upstream: flist.c:3351-3352 - the receiver's final `else` counts the mode-0
// `--delete-missing-args` placeholder as a special, so `--stats` on a pull
// prints it under `special`, not in the `reg` remainder.
#[test]
fn update_stats_counts_mode_zero_placeholder_as_special() {
    use crate::flist::entry::FileEntry;
    use std::path::PathBuf;

    let mut reader = FileListReader::new(test_protocol());
    let mut placeholder = FileEntry::new_file(PathBuf::from("nope"), 0, 0);
    placeholder.set_mode(0);

    reader.update_stats(&placeholder);

    assert_eq!(reader.stats().num_specials, 1);
    assert_eq!(reader.stats().num_files, 0);
}

// Parity with upstream rsync 3.4.2 "removal of multiple leading slashes"
// fix (commit d4c4f67, NEWS.md:71). The upstream fix lives in `support/rrsync`;
// here we pin the equivalent oc-rsync site (`clean_and_validate_name`) so any
// future refactor that switches to a pair-replace strategy is caught.
// upstream: util1.c clean_fname leading-slash skip + flist.c:3754 strip_root
mod leading_slash_parity {
    use super::*;

    fn run(name: &[u8], relative_paths: bool) -> Result<Vec<u8>, std::io::ErrorKind> {
        let reader = FileListReader::new(test_protocol()).with_relative_paths(relative_paths);
        reader
            .clean_and_validate_name(name.to_vec())
            .map_err(|e| e.kind())
    }

    #[test]
    fn relative_double_leading_slash_stripped() {
        assert_eq!(run(b"//foo", true).unwrap(), b"foo");
    }

    #[test]
    fn relative_triple_leading_slash_stripped() {
        assert_eq!(run(b"///foo", true).unwrap(), b"foo");
    }

    #[test]
    fn relative_quintuple_leading_slash_stripped() {
        assert_eq!(run(b"/////bar", true).unwrap(), b"bar");
    }

    #[test]
    fn relative_leading_with_interior_doubles() {
        assert_eq!(run(b"///foo//bar", true).unwrap(), b"foo/bar");
    }

    #[test]
    fn relative_only_slashes_becomes_dot() {
        assert_eq!(run(b"/////", true).unwrap(), b".");
    }

    #[test]
    fn non_relative_double_leading_slash_rejected() {
        // upstream: flist.c:1100 exit_cleanup(RERR_UNSUPPORTED) - refusing an
        // absolute sender pathname is exit 4, which oc maps from the
        // `Unsupported` io error kind (not `InvalidData`, which is exit 12).
        assert_eq!(
            run(b"//foo", false).unwrap_err(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn non_relative_triple_leading_slash_rejected() {
        assert_eq!(
            run(b"///foo", false).unwrap_err(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn dot_dot_component_rejected_as_unsupported() {
        // upstream: util1.c CFN_REFUSE_DOT_DOT_DIRS -> RERR_UNSUPPORTED (exit 4).
        assert_eq!(
            run(b"../escape", true).unwrap_err(),
            std::io::ErrorKind::Unsupported
        );
    }

    const LEAVES_WINDOWS_DESTINATION: [&str; 11] = [
        r"C:\x",
        "C:/x",
        r"\\srv\share\x",
        r"\\?\C:\x",
        r"\x",
        r"..\x",
        r"..",
        r"a\..\..\x",
        r"a/..\..\x",
        r"a\..",
        r"a\../x",
    ];
    const STAYS_IN_WINDOWS_DESTINATION: [&str; 7] = [
        "C:foo", "C:", "f:stream", "d/C:/x", r"a\b", r"a\..b\c", "1:/x",
    ];

    #[test]
    fn windows_check_tells_leaving_names_from_ordinary_ones() {
        use crate::flist::read::name::leaves_windows_destination;
        for name in LEAVES_WINDOWS_DESTINATION {
            assert!(leaves_windows_destination(name.as_bytes()), "{name}");
        }
        for name in STAYS_IN_WINDOWS_DESTINATION {
            assert!(!leaves_windows_destination(name.as_bytes()), "{name}");
        }
    }

    /// This check is the only one that runs when the sender is trusted, so it
    /// must refuse every name that makes `Path::join` drop the destination or
    /// climb out of it, and no other.
    #[cfg(windows)]
    #[test]
    fn windows_names_that_leave_the_destination_are_refused() {
        let refused = |name: &str, relative| {
            run(name.as_bytes(), relative) == Err(std::io::ErrorKind::Unsupported)
        };
        for relative in [false, true] {
            let accepted: Vec<&str> = LEAVES_WINDOWS_DESTINATION
                .into_iter()
                .chain(["./C:/x", r"./\x"])
                .filter(|name| !refused(name, relative))
                .collect();
            assert!(accepted.is_empty(), "relative {relative}: {accepted:?}");
            for name in STAYS_IN_WINDOWS_DESTINATION {
                assert_eq!(run(name.as_bytes(), relative).unwrap(), name.as_bytes());
            }
        }
        // `--relative` strips the slash that hides the drive or the root.
        assert!(refused("/C:/x", true));
        assert!(refused(r"/\x", true));
    }

    /// Both sides number the files in sorted order, so a colon that is stored
    /// as another character must still sort as the colon the sender sorted by.
    #[cfg(windows)]
    #[test]
    fn a_stored_colon_keeps_the_senders_order_and_name() {
        use crate::flist::{flist_find_name, sort_file_list};
        let read = |name: &str, mode| {
            FileEntry::from_raw_bytes(
                name.as_bytes().to_vec(),
                0,
                mode,
                0,
                0,
                FileFlags::default(),
            )
        };
        let mut list = vec![
            read("az", 0o100644),
            read("a:b", 0o100644),
            read("d:e", 0o040755),
            read("d:e/f", 0o100644),
            read("dz", 0o040755),
        ];
        sort_file_list(&mut list, false, false);
        let names: Vec<&[u8]> = list.iter().map(FileEntry::wire_name).collect();
        assert_eq!(names, [&b"a:b"[..], b"az", b"d:e", b"d:e/f", b"dz"]);
        assert_eq!(list[0].path().to_str(), Some("a\u{f03a}b"));
        // The parent of `d:e/f` is looked up by its local path.
        let parent = flist_find_name(&list, list[3].dirname(), false);
        assert!(parent.is_some_and(FileEntry::is_dir));
    }
}

/// Serializes a single entry with an arbitrary name and mode.
///
/// The `.` transfer-root guard needs both fields under test control, which
/// `entry_bytes_with_mode` (fixed name `"x"`) cannot express.
fn entry_bytes_named(protocol: ProtocolVersion, name: &str, mode: u32) -> Vec<u8> {
    use crate::flist::write::FileListWriter;

    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);
    let mut entry = FileEntry::new_file(name.into(), 0, 0o100644);
    entry.set_mtime(1700000000, 0);
    entry.set_mode(mode);
    writer.write_entry(&mut data, &entry).unwrap();
    data
}

/// A `.` entry encoded as anything but a directory is refused as protocol
/// garbage.
///
/// `.` is the receiver's SYNTHETIC transfer-root entry and is exempted from the
/// requested-name filter, so a forged one arrives unfiltered with the
/// destination root as its path. Every make-way site then sees a directory
/// standing where a non-directory must be written and, under `--force` or
/// `--delete`, clears it recursively - erasing receiver-owned files that were
/// never part of the requested transfer. `--delete` is not needed.
///
/// ⚠ This guard is the ONLY thing standing between a hostile sender and the
/// destination root, and it was absent while `--force` was
/// parsed-and-discarded, which made upstream's
/// `malicious-dot-file-delete-scope` cell pass VACUOUSLY: oc reached the
/// cell's expected outcome because the recursion was dead code, not because
/// anything rejected the entry. Wiring `--force` is what made the missing
/// guard reachable. A future change that narrows the obstacle recursion
/// instead of keeping this check would re-open the hole for the `--delete`
/// half.
///
/// # Upstream Reference
///
/// - `flist.c:1375-1382` - `if ((!strcmp(thisname, ".") || !strcmp(thisname, "/."))
///   && !S_ISDIR(mode))` -> `"ERROR: rejecting non-directory transfer-root entry"`,
///   `exit_cleanup(RERR_PROTOCOL)`
#[test]
fn read_entry_rejects_non_directory_transfer_root() {
    let protocol = test_protocol();

    for mode in [0o100644u32, 0o120777, 0o010644, 0o140644] {
        let data = entry_bytes_named(protocol, ".", mode);
        let mut cursor = Cursor::new(&data[..]);
        let mut reader = FileListReader::new(protocol);
        let err = reader
            .read_entry(&mut cursor)
            .expect_err(&format!("mode 0{mode:o} on \".\" must be refused"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // upstream flist.c:1381 exit_cleanup(RERR_PROTOCOL) (exit 2), not
        // RERR_STREAMIO(12).
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    crate::ProtocolViolation,
                >
            ),
            "a forged transfer root must be tagged RERR_PROTOCOL (mode 0{mode:o})",
        );
        assert!(
            err.to_string()
                .contains("rejecting non-directory transfer-root entry"),
            "diagnostic must name the rule, got: {err}",
        );
    }
}

/// A name that `--iconv` cannot convert is emptied. On a sanitizing daemon it
/// then becomes `.` (upstream: flist.c:1103-1104): a directory stands for the
/// transfer root and anything else is refused. Elsewhere the slot is inactive.
#[cfg(feature = "iconv")]
#[test]
fn read_entry_turns_an_unconvertible_name_into_the_root_only_when_sanitizing() {
    use crate::iconv::FilenameConverter;

    let protocol = test_protocol();
    let read = |mode, sanitize| {
        let data = entry_bytes_named(protocol, "\u{65e5}\u{672c}", mode);
        FileListReader::new(protocol)
            .with_iconv(FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap())
            .with_sanitize_paths(sanitize)
            .read_entry(&mut Cursor::new(&data[..]))
            .map(|entry| entry.expect("entry, not end-of-list"))
    };

    for mode in [0o100644u32, 0o120777, 0o010644] {
        let err = read(mode, true).expect_err("a sanitizing daemon refuses the entry");
        assert_eq!(
            err.to_string(),
            "ERROR: rejecting non-directory transfer-root entry: ."
        );
    }
    assert_eq!(read(0o040755, true).expect("root directory").name(), ".");
    for mode in [0o100644, 0o040755] {
        assert!(!read(mode, false).expect("accepted").is_active());
    }
}

/// The non-vacuity control: a `.` entry with DIRECTORY mode is the only
/// legitimate encoding of the transfer root and must still be accepted.
///
/// Without this cell the guard above could be satisfied by refusing every `.`
/// entry, which would break every ordinary recursive transfer - the synthetic
/// root is present in essentially all of them.
#[test]
fn read_entry_accepts_a_directory_transfer_root() {
    let protocol = test_protocol();
    let data = entry_bytes_named(protocol, ".", 0o040755);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let entry = reader
        .read_entry(&mut cursor)
        .expect("a directory `.` is the legitimate transfer root")
        .expect("entry, not end-of-list");
    assert_eq!(entry.path().as_os_str(), ".");
    assert_eq!(entry.mode() & 0o170000, 0o040000);
}

/// Hostile / version-skew case: a proto-30+ peer that sets `XMIT_HLINKED`
/// (without `XMIT_HLINK_FIRST`) while the receiver is NOT preserving hard links
/// MUST still consume the follower's group-index varint from the wire.
///
/// upstream: `flist.c:1120-1122` reads `first_hlink_ndx = read_varint(f)` under
/// `protocol_version >= 30 && BITS_SETnUNSET(xflags, XMIT_HLINKED, XMIT_HLINK_FIRST)`
/// with NO `preserve_hard_links` conjunct - the read is gated on the peer's flag
/// bits alone. If the receiver instead gated it on the local -H option it would
/// leave a varint the sender wrote sitting on the wire, and every subsequent
/// field would decode from the wrong offset: a remote-controlled desync of the
/// whole file list from one flag bit. The disk-linking semantics stay gated on
/// `preserve_hard_links` elsewhere; this read only keeps the stream in sync.
///
/// The assertion is on BYTES CONSUMED, not just the returned value: the cursor
/// must advance past the whole varint so the next field is aligned.
#[test]
fn hardlink_idx_is_read_on_the_flag_alone_without_preserve_hard_links() {
    use crate::flist::flags::{FileFlags, XMIT_HLINKED};

    let mut payload = Vec::new();
    crate::encode_varint_to_vec(7, &mut payload);
    // A sentinel standing in for the START of the next field/entry. A correct
    // decode consumes only the varint and stops here.
    let sentinel = [0xABu8, 0xCD];
    payload.extend_from_slice(&sentinel);
    let varint_len = payload.len() - sentinel.len();

    let flags = FileFlags::new(0, XMIT_HLINKED);
    let reader = FileListReader::new(test_protocol()).with_preserve_hard_links(false);

    let mut cursor = Cursor::new(&payload[..]);
    let idx = reader.read_hardlink_idx(&mut cursor, flags, 0).unwrap();

    assert_eq!(
        idx,
        Some(7),
        "the follower index must decode on the flag alone",
    );
    assert_eq!(
        cursor.position() as usize,
        varint_len,
        "exactly the varint must be consumed, leaving the stream aligned",
    );
}

/// Positive control for `hardlink_idx_is_not_read_when_hard_links_are_not_preserved`:
/// the SAME bytes and the SAME flags, with `preserve_hard_links` on, must be
/// decoded. Without this the guard test would also pass against a reader that
/// could never parse the payload at all.
#[test]
fn hardlink_idx_is_read_when_hard_links_are_preserved() {
    use crate::flist::flags::{FileFlags, XMIT_HLINKED};

    let mut payload = Vec::new();
    crate::encode_varint_to_vec(7, &mut payload);

    let flags = FileFlags::new(0, XMIT_HLINKED);
    let reader = FileListReader::new(test_protocol()).with_preserve_hard_links(true);

    let mut cursor = Cursor::new(&payload[..]);
    let idx = reader.read_hardlink_idx(&mut cursor, flags, 0).unwrap();

    assert_eq!(idx, Some(7), "the index must decode when preserving links");
    assert_eq!(
        cursor.position() as usize,
        payload.len(),
        "the whole index must be consumed when preserving links",
    );
}

/// The protocol 28-29 dev/ino gate. Unlike the protocol 30+ index (read on the
/// flag alone), upstream DOES gate the pre-30 dev/ino read on the local -H
/// option, so this read is correctly skipped when it is off. Here the read is
/// TWO longints rather than one varint, so a desync would be wider still.
///
/// upstream: `flist.c:1582-1610` `recv_file_entry()` - the pre-30 dev/ino read
/// sits under `preserve_hard_links && xflags & XMIT_HLINKED`, the local option
/// checked FIRST.
#[test]
fn hardlink_dev_ino_is_not_read_when_hard_links_are_not_preserved() {
    use crate::flist::flags::{FileFlags, XMIT_HLINKED};

    let protocol = ProtocolVersion::try_from(29u8).unwrap();
    let mut payload = Vec::new();
    crate::varint::write_longint(&mut payload, 41).unwrap(); // dev, stored as dev + 1
    crate::varint::write_longint(&mut payload, 99).unwrap(); // ino
    assert!(
        !payload.is_empty(),
        "fixture must carry dev/ino for the guard to skip",
    );

    let flags = FileFlags::new(0, XMIT_HLINKED);
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(false);

    let mut cursor = Cursor::new(&payload[..]);
    let dev_ino = reader
        .read_hardlink_dev_ino(&mut cursor, flags, 0o100644)
        .unwrap();

    assert_eq!(dev_ino, None, "no dev/ino without preserve_hard_links");
    assert_eq!(
        cursor.position(),
        0,
        "the peer's XMIT_HLINKED bit must not consume dev/ino bytes",
    );
}

/// Positive control for the pre-30 gate: the same bytes decode when the option
/// is on, so the guard test above cannot pass merely because the fixture is
/// unparseable.
#[test]
fn hardlink_dev_ino_is_read_when_hard_links_are_preserved() {
    use crate::flist::flags::{FileFlags, XMIT_HLINKED};

    let protocol = ProtocolVersion::try_from(29u8).unwrap();
    let mut payload = Vec::new();
    crate::varint::write_longint(&mut payload, 41).unwrap();
    crate::varint::write_longint(&mut payload, 99).unwrap();

    let flags = FileFlags::new(0, XMIT_HLINKED);
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);

    let mut cursor = Cursor::new(&payload[..]);
    let dev_ino = reader
        .read_hardlink_dev_ino(&mut cursor, flags, 0o100644)
        .unwrap();

    // upstream stores dev + 1 on the wire, so 41 decodes to 40.
    assert_eq!(
        dev_ino,
        Some((40, 99)),
        "dev/ino must decode when preserving"
    );
    assert_eq!(
        cursor.position() as usize,
        payload.len(),
        "the whole dev/ino pair must be consumed when preserving links",
    );
}

/// upstream: flist.c:1423-1432 - `FLAG_HLINKED` is recorded only when
/// `preserve_hard_links` is on, and generator.c:2383 re-checks the option
/// before every `F_HLINK_NOT_FIRST` use, so a raw `XMIT_HLINKED` wire bit
/// is inert without -H: the entry decodes as a plain file and transfers
/// normally. Pre-fix the decoder persisted the bit unconditionally, so the
/// receiver classified the entry as a hardlink "follower", dropped it from
/// the transfer set, and never linked it - a silent omission at exit 0.
///
/// This case covers the leader form (both bits set), which carries NO index
/// varint on the wire (upstream: flist.c:913-915 writes `first_hlink_ndx` only
/// for a non-first entry, and the reader returns `u32::MAX` for a first without
/// reading). The follower form (HLINKED alone) DOES carry a varint the reader
/// must consume on the flag alone, so it needs a valid leader on the wire and is
/// covered by `hlink_follower_kept_but_flags_cleared_without_preserve_hard_links`.
#[test]
fn stray_hlinked_wire_bit_is_inert_without_preserve_hard_links() {
    use crate::flist::flags::{XMIT_HLINK_FIRST, XMIT_HLINKED};
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();

    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);
    let mut entry = FileEntry::new_file("victim.txt".into(), 7, 0o100644);
    entry.set_mtime(1_700_000_000, 0);
    writer.write_entry(&mut data, &entry).unwrap();

    // Inject the hostile leader flags (both bits). A leader carries no index
    // varint, so the flag bytes are the only difference from a plain entry.
    assert_eq!(
        data[0] & XMIT_EXTENDED_FLAGS,
        0,
        "fixture: plain first entry must not already carry extended flags",
    );
    data[0] |= XMIT_EXTENDED_FLAGS;
    data.insert(1, XMIT_HLINKED | XMIT_HLINK_FIRST);

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let decoded = reader.read_entry(&mut cursor).unwrap().unwrap();

    // The entry decodes normally and the stream stays in sync: only the
    // flag's interpretation is gated, never the bytes consumed.
    assert_eq!(decoded.name(), "victim.txt");
    assert_eq!(decoded.size(), 7);
    assert_eq!(
        cursor.position() as usize,
        data.len(),
        "byte consumption must not change under a hostile leader hlink flag",
    );

    assert!(
        !decoded.hlinked(),
        "XMIT_HLINKED must not survive decode without -H",
    );
    assert!(
        !decoded.hlink_first(),
        "XMIT_HLINK_FIRST must not survive decode without -H",
    );
}

/// The follower half of task #7842 under the corrected byte model: a proto-30+
/// follower (`XMIT_HLINKED` without `XMIT_HLINK_FIRST`) carries a group-index
/// varint the receiver must consume ON THE FLAG ALONE (upstream: flist.c:1120-1122,
/// no `preserve_hard_links` conjunct). Without -H the varint is still read so the
/// stream stays in sync AND the follower survives the decode, but its hardlink
/// flags must be cleared so `build_files_to_transfer` does not drop it. This
/// reconciles the read gate (bytes) with #7842's semantic gate (flag meaning).
#[test]
fn hlink_follower_kept_but_flags_cleared_without_preserve_hard_links() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();

    // A valid leader + abbreviated follower (follower references leader at ndx 0).
    let mut leader = FileEntry::new_file("leader.txt".into(), 7, 0o100644);
    leader.set_mtime(1_700_000_000, 0);
    leader.set_hlinked(true);
    leader.set_hlink_first(true);
    leader.set_hardlink_idx(u32::MAX);

    let mut follower = FileEntry::new_file("follower.txt".into(), 7, 0o100644);
    follower.set_mtime(1_700_000_000, 0);
    follower.set_hlinked(true);
    follower.set_hlink_first(false);
    follower.set_hardlink_idx(0);

    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);
    writer.write_entry(&mut data, &leader).unwrap();
    writer.write_entry(&mut data, &follower).unwrap();

    // Decode with a receiver that is NOT preserving hard links.
    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol);
    let decoded_leader = reader
        .read_entry_with_flist(&mut cursor, &[])
        .unwrap()
        .unwrap();
    let decoded_follower = reader
        .read_entry_with_flist(&mut cursor, std::slice::from_ref(&decoded_leader))
        .unwrap()
        .unwrap();

    // 1259: the follower's group-index varint was consumed on the flag alone -
    // the whole two-entry stream decoded and the cursor reached the end.
    assert_eq!(
        cursor.position() as usize,
        data.len(),
        "follower group-index varint must be consumed even without -H",
    );
    assert_eq!(decoded_follower.name(), "follower.txt");

    // #7842: without -H the follower's hardlink flags must not survive, so it is
    // kept in the transfer set as a plain file rather than dropped as a follower.
    assert!(
        !decoded_follower.hlinked(),
        "follower XMIT_HLINKED must not survive decode without -H",
    );
    assert!(
        !decoded_follower.hlink_first(),
        "follower XMIT_HLINK_FIRST must not survive decode without -H",
    );
}

/// Control for `stray_hlinked_wire_bit_is_inert_without_preserve_hard_links`:
/// with -H on both sides a legitimate leader keeps its hardlink flags, so
/// the no--H gate cannot over-correct into dropping real hardlink state.
#[test]
fn hlink_leader_flags_survive_decode_with_preserve_hard_links() {
    use crate::flist::write::FileListWriter;

    let protocol = test_protocol();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol).with_preserve_hard_links(true);
    let mut entry = FileEntry::new_file("leader.txt".into(), 7, 0o100644);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_hlinked(true);
    entry.set_hlink_first(true);
    entry.set_hardlink_idx(u32::MAX);
    writer.write_entry(&mut data, &entry).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol).with_preserve_hard_links(true);
    let decoded = reader.read_entry(&mut cursor).unwrap().unwrap();

    assert!(decoded.hlinked(), "-H leader must keep FLAG_HLINKED");
    assert!(
        decoded.hlink_first(),
        "-H leader must keep FLAG_HLINK_FIRST"
    );
    assert_eq!(cursor.position() as usize, data.len());
}

/// Decodes `dirs` - `(wire name, XMIT_TOP_DIR)` pairs as a pre-30 sender lists
/// them - and returns the names marked as content directories, the ones
/// `--delete` sweeps.
fn pre30_content_dirs(
    protocol: u8,
    recurse: bool,
    relative: bool,
    dirs: &[(&str, bool)],
) -> Vec<String> {
    use crate::flist::write::FileListWriter;

    let protocol = ProtocolVersion::try_from(protocol).unwrap();
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(protocol);
    for &(name, top_dir) in dirs {
        let mut entry = FileEntry::new_directory(name.into(), 0o040755);
        entry.set_mtime(1_700_000_000, 0);
        entry.set_top_dir(top_dir);
        writer.write_entry(&mut data, &entry).unwrap();
    }

    let mut cursor = Cursor::new(&data[..]);
    let mut reader = FileListReader::new(protocol)
        .with_relative_paths(relative)
        .with_recurse(recurse);
    dirs.iter()
        .map(|_| reader.read_entry(&mut cursor).unwrap().unwrap())
        .filter(FileEntry::content_dir)
        .map(|entry| entry.name().to_owned())
        .collect()
}

/// `-rR a/b a/bc/d`: `a` and `a/bc` are listed only as parents of an operand,
/// so the sender never read them. Sweeping one deletes destination files the
/// sender knows nothing about.
///
/// upstream: flist.c:1505-1524
#[test]
fn pre30_implied_parent_is_not_a_content_dir() {
    for protocol in [28, 29] {
        assert_eq!(
            pre30_content_dirs(
                protocol,
                true,
                true,
                &[
                    ("a", false),
                    ("a/b", true),
                    ("a/b/sub", false),
                    ("a/bc", false),
                    ("a/bc/d", true),
                    ("a/bc/d/sub", false),
                ],
            ),
            ["a/b", "a/b/sub", "a/bc/d", "a/bc/d/sub"],
            "protocol {protocol}: an implied parent must keep its unlisted files"
        );
    }
}

/// `-d a/b/`: the sender lists `a/b/sub` without reading it, so its
/// destination files are not extraneous.
///
/// upstream: flist.c:1509 `in_del_hier = recurse`
#[test]
fn pre30_directory_listed_by_dirs_is_not_a_content_dir() {
    for relative in [false, true] {
        assert_eq!(
            pre30_content_dirs(29, false, relative, &[("a/b", true), ("a/b/sub", false)]),
            ["a/b"],
            "relative={relative}: -d never read a/b/sub"
        );
    }
}

/// The transfer root's hierarchy has no name to compare, and without `-R` a
/// hierarchy ends only at the next top directory. A recursive transfer must
/// keep sweeping every directory it read.
///
/// upstream: flist.c:1510, flist.c:1518
#[test]
fn pre30_recursive_transfer_sweeps_every_directory() {
    for relative in [false, true] {
        assert_eq!(
            pre30_content_dirs(
                29,
                true,
                relative,
                &[(".", true), ("a", false), ("a/b", false), ("c", false)],
            ),
            [".", "a", "a/b", "c"],
            "relative={relative}"
        );
    }
    assert_eq!(
        pre30_content_dirs(
            29,
            true,
            false,
            &[("x", true), ("x/y", false), ("z", false)]
        ),
        ["x", "x/y", "z"],
        "without -R no name closes the hierarchy"
    );
}

/// With `-R` a top directory may arrive as `a/.`; the hierarchy it opens is
/// that of `a`.
///
/// upstream: flist.c:1511-1514
#[test]
fn pre30_trailing_dot_top_dir_covers_its_subdirectories() {
    assert_eq!(
        pre30_content_dirs(29, true, true, &[("a/.", true), ("a/sub", false)]),
        ["a", "a/sub"]
    );
}

/// Only the bytes shared with the previous name prove that a directory lies
/// below the top directory, and a hierarchy that closed stays closed until the
/// next top directory. Reopening it would sweep a directory rsync 3.5.2 keeps.
///
/// upstream: flist.c:1517-1524
#[test]
fn pre30_closed_hierarchy_stays_closed() {
    assert_eq!(
        pre30_content_dirs(29, true, true, &[("a/b", true), ("a/c/d", false)]),
        ["a/b"],
        "a/c/d is not below a/b"
    );
    assert_eq!(
        pre30_content_dirs(
            29,
            true,
            true,
            &[("a/b", true), ("a/bc", false), ("a/b/sub", false)],
        ),
        ["a/b"],
        "a/bc closed the hierarchy of a/b"
    );
}
