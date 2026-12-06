use std::io::Cursor;

use crate::stats::{DeleteStats, TransferStats, flist_buildtime_ms};
use crate::version::ProtocolVersion;

/// A sub-millisecond build must still reach the peer as non-zero, or an
/// upstream client drops its "File list generation time" line (main.c:453).
#[test]
fn flist_buildtime_ms_reports_a_zero_measurement_as_one() {
    assert_eq!(flist_buildtime_ms(std::time::Duration::ZERO), 1);
    assert_eq!(flist_buildtime_ms(std::time::Duration::from_micros(999)), 1);
}

/// Real measurements pass through as truncated whole milliseconds.
#[test]
fn flist_buildtime_ms_truncates_to_whole_milliseconds() {
    assert_eq!(
        flist_buildtime_ms(std::time::Duration::from_micros(2_999)),
        2
    );
    assert_eq!(flist_buildtime_ms(std::time::Duration::from_secs(3)), 3_000);
}

#[test]
fn test_transfer_stats_roundtrip_proto30() {
    let stats = TransferStats {
        total_read: 1024,
        total_written: 2048,
        total_size: 10000,
        flist_buildtime: 500000,
        flist_xfertime: 100000,
        ..Default::default()
    };

    let protocol = ProtocolVersion::V30;
    let mut buf = Vec::new();
    stats.write_to(&mut buf, protocol).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = TransferStats::read_from(&mut cursor, protocol).unwrap();

    assert_eq!(decoded.total_read, stats.total_read);
    assert_eq!(decoded.total_written, stats.total_written);
    assert_eq!(decoded.total_size, stats.total_size);
    assert_eq!(decoded.flist_buildtime, stats.flist_buildtime);
    assert_eq!(decoded.flist_xfertime, stats.flist_xfertime);
}

#[test]
fn test_transfer_stats_roundtrip_proto28() {
    let stats = TransferStats {
        total_read: 5000,
        total_written: 3000,
        total_size: 50000,
        ..Default::default()
    };

    let protocol = ProtocolVersion::V28;
    let mut buf = Vec::new();
    stats.write_to(&mut buf, protocol).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = TransferStats::read_from(&mut cursor, protocol).unwrap();

    assert_eq!(decoded.total_read, stats.total_read);
    assert_eq!(decoded.total_written, stats.total_written);
    assert_eq!(decoded.total_size, stats.total_size);
    assert_eq!(decoded.flist_buildtime, 0);
    assert_eq!(decoded.flist_xfertime, 0);
}

/// A real protocol-29 peer (rsync 2.6.9, or upstream `--protocol=29`) reads the
/// end-of-run sender stats with `read_longint()` (io.h:29 `read_varlong30` ->
/// `read_longint` for protocol < 30), i.e. 4 bytes per small value. Emitting the
/// protocol >= 30 varlong form (3 bytes) leaves the peer's `handle_stats()` read
/// short, so it never relays its final MSG_DONE and the goodbye exchange
/// deadlocks. This pins the wire bytes to the legacy `write_longint` encoding so
/// that regression cannot recur.
#[test]
fn test_transfer_stats_proto29_uses_legacy_longint_encoding() {
    let stats = TransferStats {
        total_read: 1024,
        total_written: 2048,
        total_size: 10000,
        flist_buildtime: 500000,
        flist_xfertime: 100000,
        ..Default::default()
    };

    let mut buf = Vec::new();
    stats.write_to(&mut buf, ProtocolVersion::V29).unwrap();

    // 5 fields x write_longint (4 bytes each for values that fit in i32).
    let expected: Vec<u8> = [1024i32, 2048, 10000, 500000, 100000]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    assert_eq!(
        buf, expected,
        "proto-29 stats must be legacy 4-byte write_longint values"
    );
    assert_eq!(buf.len(), 20, "proto-29 stats: 5 fields x 4 bytes");
}

/// Protocol 28 omits the two flist-time fields (added at 29), so a proto-28 peer
/// reads exactly 3 legacy `write_longint` values.
#[test]
fn test_transfer_stats_proto28_legacy_three_fields() {
    let stats = TransferStats {
        total_read: 5000,
        total_written: 3000,
        total_size: 50000,
        flist_buildtime: 12345,
        flist_xfertime: 67890,
        ..Default::default()
    };

    let mut buf = Vec::new();
    stats.write_to(&mut buf, ProtocolVersion::V28).unwrap();

    let expected: Vec<u8> = [5000i32, 3000, 50000]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    assert_eq!(buf, expected, "proto-28 omits flist times; 3 legacy fields");
    assert_eq!(buf.len(), 12);
}

/// Protocol 30+ must remain byte-unchanged: the fix only redirects protocol < 30
/// to the legacy encoding. Values that fit in `min_bytes=3` varlong stay 3 bytes.
#[test]
fn test_transfer_stats_proto30_varlong_bytes_unchanged() {
    let stats = TransferStats {
        total_read: 1024,
        total_written: 2048,
        total_size: 10000,
        flist_buildtime: 500000,
        flist_xfertime: 100000,
        ..Default::default()
    };

    let mut buf = Vec::new();
    stats.write_to(&mut buf, ProtocolVersion::V30).unwrap();

    // 5 fields x varlong(min_bytes=3) = 15 bytes for these values.
    assert_eq!(buf.len(), 15, "proto-30 stays on the varlong encoding");
    assert_ne!(buf.len(), 20, "proto-30 must not use the legacy encoding");
}

/// Large values (> i32) exercise the `write_longint` 12-byte marker form on the
/// legacy path and must round-trip against `read_from` at protocol 29.
#[test]
fn test_transfer_stats_proto29_large_value_roundtrip() {
    let stats = TransferStats {
        total_read: 5_000_000_000,
        total_written: 3000,
        total_size: 50000,
        flist_buildtime: 12345,
        flist_xfertime: 67890,
        ..Default::default()
    };

    let mut buf = Vec::new();
    stats.write_to(&mut buf, ProtocolVersion::V29).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = TransferStats::read_from(&mut cursor, ProtocolVersion::V29).unwrap();
    assert_eq!(decoded.total_read, 5_000_000_000);
    assert_eq!(decoded.total_written, 3000);
    assert_eq!(decoded.total_size, 50000);
    assert_eq!(decoded.flist_buildtime, 12345);
    assert_eq!(decoded.flist_xfertime, 67890);
}

#[test]
fn test_transfer_stats_swap_perspective() {
    let stats = TransferStats {
        total_read: 100,
        total_written: 200,
        total_size: 1000,
        flist_buildtime: 50,
        flist_xfertime: 25,
        entries_received: 10,
        directories_created: 5,
        directories_failed: 2,
        files_skipped: 3,
        symlinks_created: 1,
        specials_created: 0,
        num_files: 5,
        num_reg_files: 3,
        ..Default::default()
    };

    let swapped = stats.swap_perspective();

    assert_eq!(swapped.total_read, 200);
    assert_eq!(swapped.total_written, 100);
    assert_eq!(swapped.total_size, 1000);
    assert_eq!(swapped.flist_buildtime, 50);
    assert_eq!(swapped.flist_xfertime, 25);
    assert_eq!(swapped.entries_received, 10);
    assert_eq!(swapped.directories_created, 5);
    assert_eq!(swapped.directories_failed, 2);
    assert_eq!(swapped.files_skipped, 3);
    assert_eq!(swapped.symlinks_created, 1);
    assert_eq!(swapped.specials_created, 0);
    assert_eq!(swapped.num_files, 5);
    assert_eq!(swapped.num_reg_files, 3);
}

#[test]
fn test_transfer_stats_with_builders() {
    let stats = TransferStats::with_bytes(100, 200, 1000).with_flist_times(50000, 25000);

    assert_eq!(stats.total_read, 100);
    assert_eq!(stats.total_written, 200);
    assert_eq!(stats.total_size, 1000);
    assert_eq!(stats.flist_buildtime, 50000);
    assert_eq!(stats.flist_xfertime, 25000);
}

#[test]
fn test_transfer_stats_with_incremental_stats() {
    let stats = TransferStats::new().with_incremental_stats(100, 10, 2, 5, 3, 1);

    assert_eq!(stats.entries_received, 100);
    assert_eq!(stats.directories_created, 10);
    assert_eq!(stats.directories_failed, 2);
    assert_eq!(stats.files_skipped, 5);
    assert_eq!(stats.symlinks_created, 3);
    assert_eq!(stats.specials_created, 1);
}

#[test]
fn test_transfer_stats_large_values() {
    let stats = TransferStats {
        total_read: 100_000_000_000_000,
        total_written: 50_000_000_000_000,
        total_size: 200_000_000_000_000,
        flist_buildtime: 1_000_000_000,
        flist_xfertime: 500_000_000,
        ..Default::default()
    };

    let protocol = ProtocolVersion::V32;
    let mut buf = Vec::new();
    stats.write_to(&mut buf, protocol).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = TransferStats::read_from(&mut cursor, protocol).unwrap();

    assert_eq!(decoded.total_read, stats.total_read);
    assert_eq!(decoded.total_written, stats.total_written);
    assert_eq!(decoded.total_size, stats.total_size);
    assert_eq!(decoded.flist_buildtime, stats.flist_buildtime);
    assert_eq!(decoded.flist_xfertime, stats.flist_xfertime);
}

#[test]
fn test_delete_stats_roundtrip() {
    let stats = DeleteStats {
        files: 10,
        dirs: 3,
        symlinks: 2,
        devices: 1,
        specials: 0,
    };

    let mut buf = Vec::new();
    stats.write_to(&mut buf).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();

    assert_eq!(stats, decoded);
}

#[test]
fn test_delete_stats_total() {
    let stats = DeleteStats {
        files: 10,
        dirs: 5,
        symlinks: 3,
        devices: 2,
        specials: 1,
    };

    assert_eq!(stats.total(), 21);
}

#[test]
fn test_delete_stats_empty() {
    let stats = DeleteStats::new();

    assert_eq!(stats.total(), 0);

    let mut buf = Vec::new();
    stats.write_to(&mut buf).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();

    assert_eq!(stats, decoded);
}

#[test]
fn delete_stats_wire_roundtrip_zeros() {
    let stats = DeleteStats::new();
    let mut buf = Vec::new();
    stats.write_to(&mut buf).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();
    assert_eq!(stats, decoded);
}

#[test]
fn delete_stats_wire_roundtrip_realistic() {
    let stats = DeleteStats {
        files: 42,
        dirs: 5,
        symlinks: 3,
        devices: 1,
        specials: 2,
    };
    let mut buf = Vec::new();
    stats.write_to(&mut buf).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();
    assert_eq!(stats, decoded);
}

#[test]
fn delete_stats_wire_roundtrip_large_values() {
    let stats = DeleteStats {
        files: 100_000,
        dirs: 50_000,
        symlinks: 10_000,
        devices: 500,
        specials: 200,
    };
    let mut buf = Vec::new();
    stats.write_to(&mut buf).unwrap();

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();
    assert_eq!(stats, decoded);
}

#[test]
fn delete_stats_total() {
    let stats = DeleteStats {
        files: 10,
        dirs: 5,
        symlinks: 3,
        devices: 2,
        specials: 1,
    };
    assert_eq!(stats.total(), 21);

    let empty = DeleteStats::new();
    assert_eq!(empty.total(), 0);
}

/// upstream: rsync.h:182-188 - MAX_WIRE_DEL_STAT = (int32)1 << 28.
#[test]
fn delete_stats_rejects_oversized_wire_value() {
    use crate::varint::write_varint;

    // Encode a value well above MAX_WIRE_DEL_STAT (1 << 28 = 268_435_456).
    let oversized: i32 = 0x3FFF_FFFF + 1;
    let mut buf = Vec::new();
    write_varint(&mut buf, oversized).unwrap();
    // Pad with four more zero varints so read_from can attempt all 5 fields.
    for _ in 0..4 {
        write_varint(&mut buf, 0).unwrap();
    }

    let mut cursor = Cursor::new(&buf);
    let err = DeleteStats::read_from(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().starts_with("wire value deleted_"),
        "error should mention MAX_WIRE_DEL_STAT, got: {err}"
    );
    // WHY: upstream main.c reads these via read_varint_bounded, exiting
    // RERR_PROTOCOL (2) on an out-of-range value; the tag must survive so the
    // core exit-code mapper reproduces exit 2, not RERR_STREAMIO (12).
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::protocol_violation::ProtocolViolation,
            >
        ),
        "oversized delete-stat must be tagged ProtocolViolation (RERR_PROTOCOL=2)"
    );
}

/// upstream: rsync.h:182-188 - MAX_WIRE_DEL_STAT = (int32)1 << 28.
#[test]
fn delete_stats_rejects_negative_wire_value() {
    use crate::varint::write_varint;

    let mut buf = Vec::new();
    write_varint(&mut buf, -1).unwrap();
    for _ in 0..4 {
        write_varint(&mut buf, 0).unwrap();
    }

    let mut cursor = Cursor::new(&buf);
    let err = DeleteStats::read_from(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().starts_with("wire value deleted_"),
        "negative value should be rejected, got: {err}"
    );
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::protocol_violation::ProtocolViolation,
            >
        ),
        "negative delete-stat must be tagged ProtocolViolation (RERR_PROTOCOL=2)"
    );
}

/// Values at exactly MAX_WIRE_DEL_STAT must be accepted.
///
/// upstream: rsync.h:182-188 sets MAX_WIRE_DEL_STAT = `(int32)1 << 28`.
#[test]
fn delete_stats_accepts_value_at_cap() {
    use crate::varint::write_varint;

    let at_cap: i32 = 1 << 28;
    let mut buf = Vec::new();
    write_varint(&mut buf, at_cap).unwrap();
    for _ in 0..4 {
        write_varint(&mut buf, 0).unwrap();
    }

    let mut cursor = Cursor::new(&buf);
    let decoded = DeleteStats::read_from(&mut cursor).unwrap();
    assert_eq!(decoded.files, at_cap as u32);
}

/// A value above the lowered cap but at or below the former `0x3FFF_FFFF`
/// ceiling must now be rejected.
///
/// This is the security-tightening WHY: read_del_stats() accumulates 5
/// wire-supplied counts into the signed int32 `stats.deleted_files`
/// accumulator (rsync.h:181-187). The former `0x3FFF_FFFF` cap let a hostile
/// peer supplying 3+ near-max counts overflow that accumulator (signed-int UB).
/// Holding the per-field cap at `1 << 28` keeps `5 * 2^28 = 1.34 GB` under
/// `INT32_MAX` with margin. Values that oc formerly accepted are now rejected,
/// matching upstream.
#[test]
fn delete_stats_rejects_value_above_lowered_cap() {
    use crate::varint::write_varint;

    // In (1<<28, 0x3FFF_FFFF]: accepted under the old cap, rejected under the new.
    let above_new_cap: i32 = (1 << 28) + 1;
    assert!(above_new_cap <= 0x3FFF_FFFF);
    let mut buf = Vec::new();
    write_varint(&mut buf, above_new_cap).unwrap();
    for _ in 0..4 {
        write_varint(&mut buf, 0).unwrap();
    }

    let mut cursor = Cursor::new(&buf);
    let err = DeleteStats::read_from(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().starts_with("wire value deleted_"),
        "error should mention MAX_WIRE_DEL_STAT, got: {err}"
    );
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::protocol_violation::ProtocolViolation,
            >
        ),
        "over-cap delete-stat must be tagged ProtocolViolation (RERR_PROTOCOL=2)"
    );
}

/// Oversized value in a non-first field is also rejected.
#[test]
fn delete_stats_rejects_oversized_in_middle_field() {
    use crate::varint::write_varint;

    let oversized: i32 = 0x3FFF_FFFF + 1;
    let mut buf = Vec::new();
    // files=0, dirs=oversized
    write_varint(&mut buf, 0).unwrap();
    write_varint(&mut buf, oversized).unwrap();
    for _ in 0..3 {
        write_varint(&mut buf, 0).unwrap();
    }

    let mut cursor = Cursor::new(&buf);
    let err = DeleteStats::read_from(&mut cursor).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("dirs"),
        "error should name the 'dirs' field, got: {err}"
    );
}

#[cfg(feature = "serde")]
mod serde_tests {
    use crate::stats::{DeleteStats, TransferStats};

    #[test]
    fn test_transfer_stats_serde_roundtrip() {
        let stats = TransferStats {
            total_read: 1024,
            total_written: 2048,
            total_size: 10000,
            flist_buildtime: 500000,
            flist_xfertime: 100000,
            entries_received: 50,
            directories_created: 10,
            directories_failed: 2,
            files_skipped: 5,
            symlinks_created: 3,
            specials_created: 1,
            num_files: 100,
            num_reg_files: 80,
            num_dirs: 15,
            num_symlinks: 5,
            num_devices: 0,
            num_specials: 0,
            num_created_files: 25,
            num_deleted_files: 5,
            num_transferred_files: 20,
            total_transferred_size: 8000,
            literal_data: 6000,
            matched_data: 2000,
            flist_size: 500,
        };

        let json = serde_json::to_string(&stats).unwrap();
        let decoded: TransferStats = serde_json::from_str(&json).unwrap();
        assert_eq!(stats, decoded);
    }

    #[test]
    fn test_delete_stats_serde_roundtrip() {
        let stats = DeleteStats {
            files: 10,
            dirs: 3,
            symlinks: 2,
            devices: 1,
            specials: 0,
        };

        let json = serde_json::to_string(&stats).unwrap();
        let decoded: DeleteStats = serde_json::from_str(&json).unwrap();
        assert_eq!(stats, decoded);
    }
}
