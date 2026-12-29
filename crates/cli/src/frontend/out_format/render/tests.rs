#![deny(unsafe_code)]

//! Integration tests for out-format rendering: itemized changes, placeholder
//! rendering, and combined format strings.

use std::path::PathBuf;

use core::client::{ClientEntryKind, ClientEvent, ClientEventKind, RemoteItemizeFields};
use engine::local_copy::{LocalCopyChangeSet, TimeChange};

use crate::frontend::escape::EscapeStyle;
use crate::frontend::out_format::parser::parse_out_format;
use crate::frontend::out_format::tokens::{
    HumanizeMode, OutFormatContext, PlaceholderAlignment, PlaceholderFormat,
};

use super::emit_out_format;
use super::format::format_numeric_value;
use super::itemize::format_itemized_changes;

fn make_event(
    kind: ClientEventKind,
    created: bool,
    metadata_kind: Option<ClientEntryKind>,
    change_set: LocalCopyChangeSet,
) -> ClientEvent {
    let metadata = metadata_kind.map(ClientEvent::test_metadata);
    ClientEvent::for_test(
        PathBuf::from("test.txt"),
        kind,
        created,
        metadata,
        change_set,
    )
}

//
// Upstream rsync --itemize-changes format reference:
//   YXcstpoguax  filename
//   ^^ ^^^^^^^^^ (11 characters total)
//   ||
//   |+-- X = file type: f (file), d (directory), L (symlink), D (device), S (special)
//   +--- Y = update type: > (received), c (created), h (hardlink), . (not updated), * (message)
//
//   Positions 2-10 (c s t p o g u a x):
//     '.' = attribute is unchanged
//     '+' = file is new (all attributes are new)
//     letter = attribute changed (c/s/t/T/p/o/g/u/n/b/a/x)

#[test]
fn itemize_format_length_is_eleven_for_new_file() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.len(),
        11,
        "format string should be 11 characters: {result:?}"
    );
}

#[test]
fn itemize_format_length_is_eleven_for_unchanged_file() {
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.len(),
        11,
        "format string should be 11 characters: {result:?}"
    );
}

#[test]
fn itemize_format_length_is_eleven_for_modified_file() {
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true)
        .with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.len(),
        11,
        "format string should be 11 characters: {result:?}"
    );
}

#[test]
fn itemize_y_position_data_copied_shows_greater_than() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('>'),
        "Y should be '>' for DataCopied: {result:?}"
    );
}

#[test]
fn itemize_y_position_data_copied_sender_shows_less_than() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, true);
    assert_eq!(
        result.chars().next(),
        Some('<'),
        "Y should be '<' for DataCopied with is_sender=true: {result:?}"
    );
}

#[test]
fn itemize_y_position_hardlink_shows_h() {
    let event = make_event(
        ClientEventKind::HardLink,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('h'),
        "Y should be 'h' for HardLink: {result:?}"
    );
}

#[test]
fn itemize_y_position_directory_created_shows_c() {
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        true,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('c'),
        "Y should be 'c' for DirectoryCreated: {result:?}"
    );
}

#[test]
fn itemize_y_position_symlink_copied_shows_c() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        true,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('c'),
        "Y should be 'c' for SymlinkCopied: {result:?}"
    );
}

#[test]
fn itemize_y_position_fifo_copied_shows_c() {
    let event = make_event(
        ClientEventKind::FifoCopied,
        true,
        Some(ClientEntryKind::Fifo),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('c'),
        "Y should be 'c' for FifoCopied: {result:?}"
    );
}

#[test]
fn itemize_y_position_device_copied_shows_c() {
    let event = make_event(
        ClientEventKind::DeviceCopied,
        true,
        Some(ClientEntryKind::CharDevice),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('c'),
        "Y should be 'c' for DeviceCopied: {result:?}"
    );
}

#[test]
fn itemize_y_position_metadata_reused_shows_dot() {
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "Y should be '.' for MetadataReused: {result:?}"
    );
}

#[test]
fn itemize_y_position_skipped_existing_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedExisting,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "Y should be '.' for SkippedExisting: {result:?}"
    );
}

#[test]
fn itemize_y_position_source_removed_shows_c() {
    let event = make_event(
        ClientEventKind::SourceRemoved,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('c'),
        "Y should be 'c' for SourceRemoved: {result:?}"
    );
}

#[test]
fn itemize_x_position_file_shows_f() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('f'),
        "X should be 'f' for File: {result:?}"
    );
}

#[test]
fn itemize_x_position_directory_shows_d() {
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        true,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('d'),
        "X should be 'd' for Directory: {result:?}"
    );
}

#[test]
fn itemize_x_position_symlink_shows_l() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        true,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('L'),
        "X should be 'L' for Symlink: {result:?}"
    );
}

#[test]
fn itemize_x_position_char_device_shows_d_upper() {
    let event = make_event(
        ClientEventKind::DeviceCopied,
        true,
        Some(ClientEntryKind::CharDevice),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('D'),
        "X should be 'D' for CharDevice: {result:?}"
    );
}

#[test]
fn itemize_x_position_block_device_shows_d_upper() {
    let event = make_event(
        ClientEventKind::DeviceCopied,
        true,
        Some(ClientEntryKind::BlockDevice),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('D'),
        "X should be 'D' for BlockDevice: {result:?}"
    );
}

#[test]
fn itemize_x_position_fifo_shows_s_upper() {
    let event = make_event(
        ClientEventKind::FifoCopied,
        true,
        Some(ClientEntryKind::Fifo),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('S'),
        "X should be 'S' for Fifo: {result:?}"
    );
}

#[test]
fn itemize_x_position_socket_shows_s_upper() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::Socket),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('S'),
        "X should be 'S' for Socket: {result:?}"
    );
}

#[test]
fn itemize_new_file_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, ">f+++++++++",
        "new file should be >f+++++++++: {result:?}"
    );
}

#[test]
fn itemize_new_directory_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        true,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "cd+++++++++",
        "new directory should be cd+++++++++: {result:?}"
    );
}

#[test]
fn itemize_new_symlink_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        true,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "cL+++++++++",
        "new symlink should be cL+++++++++: {result:?}"
    );
}

#[test]
fn itemize_new_device_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::DeviceCopied,
        true,
        Some(ClientEntryKind::CharDevice),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "cD+++++++++",
        "new device should be cD+++++++++: {result:?}"
    );
}

#[test]
fn itemize_new_fifo_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::FifoCopied,
        true,
        Some(ClientEntryKind::Fifo),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "cS+++++++++",
        "new fifo should be cS+++++++++: {result:?}"
    );
}

#[test]
fn itemize_hardlink_shows_all_plus_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::HardLink,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "hf+++++++++",
        "new hardlink should be hf+++++++++: {result:?}"
    );
}

#[test]
fn itemize_deleted_entry_shows_star_deleting() {
    let event = make_event(
        ClientEventKind::EntryDeleted,
        false,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "*deleting  ",
        "deleted entry should be '*deleting  ' (11 chars): {result:?}"
    );
}

#[test]
fn itemize_checksum_changed_shows_c_at_position_2() {
    let cs = LocalCopyChangeSet::new().with_checksum_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(2),
        Some('c'),
        "position 2 should be 'c' for checksum: {result:?}"
    );
}

#[test]
fn itemize_size_changed_shows_s_at_position_3() {
    let cs = LocalCopyChangeSet::new().with_size_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(3),
        Some('s'),
        "position 3 should be 's' for size: {result:?}"
    );
}

#[test]
fn itemize_time_modified_shows_lowercase_t_at_position_4() {
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(4),
        Some('t'),
        "position 4 should be 't' for Modified time: {result:?}"
    );
}

#[test]
fn itemize_time_transfer_shows_uppercase_t_at_position_4() {
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::TransferTime));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(4),
        Some('T'),
        "position 4 should be 'T' for TransferTime: {result:?}"
    );
}

#[test]
fn itemize_permissions_changed_shows_p_at_position_5() {
    let cs = LocalCopyChangeSet::new().with_permissions_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(5),
        Some('p'),
        "position 5 should be 'p' for permissions: {result:?}"
    );
}

#[test]
fn itemize_owner_changed_shows_o_at_position_6() {
    let cs = LocalCopyChangeSet::new().with_owner_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(6),
        Some('o'),
        "position 6 should be 'o' for owner: {result:?}"
    );
}

#[test]
fn itemize_group_changed_shows_g_at_position_7() {
    let cs = LocalCopyChangeSet::new().with_group_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(7),
        Some('g'),
        "position 7 should be 'g' for group: {result:?}"
    );
}

#[test]
fn itemize_access_time_changed_shows_u_at_position_8() {
    let cs = LocalCopyChangeSet::new().with_access_time_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(8),
        Some('u'),
        "position 8 should be 'u' for access time: {result:?}"
    );
}

#[test]
fn itemize_create_time_changed_shows_n_at_position_8() {
    let cs = LocalCopyChangeSet::new().with_create_time_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(8),
        Some('n'),
        "position 8 should be 'n' for create time: {result:?}"
    );
}

#[test]
fn itemize_both_access_and_create_time_changed_shows_b_at_position_8() {
    let cs = LocalCopyChangeSet::new()
        .with_access_time_changed(true)
        .with_create_time_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(8),
        Some('b'),
        "position 8 should be 'b' for both times: {result:?}"
    );
}

#[test]
fn itemize_acl_changed_shows_a_at_position_9() {
    let cs = LocalCopyChangeSet::new().with_acl_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(9),
        Some('a'),
        "position 9 should be 'a' for ACL: {result:?}"
    );
}

#[test]
fn itemize_xattr_changed_shows_x_at_position_10() {
    let cs = LocalCopyChangeSet::new().with_xattr_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(10),
        Some('x'),
        "position 10 should be 'x' for xattr: {result:?}"
    );
}

#[test]
fn itemize_no_changes_shows_all_dots_in_attribute_positions() {
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, ".f         ",
        "no change with '.' update type should collapse dots to spaces: {result:?}"
    );
}

#[test]
fn itemize_checksum_and_size_change_shows_cs_at_positions_2_3() {
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        &result[..4],
        ">fcs",
        "should show '>fcs' for checksum+size: {result:?}"
    );
}

#[test]
fn itemize_full_change_shows_all_indicators() {
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true)
        .with_time_change(Some(TimeChange::Modified))
        .with_permissions_changed(true)
        .with_owner_changed(true)
        .with_group_changed(true)
        .with_access_time_changed(true)
        .with_create_time_changed(true)
        .with_acl_changed(true)
        .with_xattr_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, ">fcstpogbax",
        "full changes should show all indicators: {result:?}"
    );
}

#[test]
fn itemize_typical_content_update_shows_cst_pattern() {
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true)
        .with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, ">fcst......",
        "typical update should show '>fcst......': {result:?}"
    );
}

#[test]
fn itemize_directory_timestamp_update_shows_dot_d_dot_t_pattern() {
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        false,
        Some(ClientEntryKind::Directory),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, "cd..t......",
        "directory time update should show 'cd..t......': {result:?}"
    );
}

#[test]
fn itemize_permission_only_change() {
    let cs = LocalCopyChangeSet::new().with_permissions_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result, ">f...p.....", "permission-only change: {result:?}");
}

#[test]
fn itemize_owner_and_group_change() {
    let cs = LocalCopyChangeSet::new()
        .with_owner_changed(true)
        .with_group_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result, ">f....og...", "owner+group change: {result:?}");
}

#[test]
fn itemize_infers_file_type_from_data_copied_when_no_metadata() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('f'),
        "should infer 'f' for DataCopied: {result:?}"
    );
}

#[test]
fn itemize_infers_directory_type_from_directory_created_when_no_metadata() {
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        true,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('d'),
        "should infer 'd' for DirectoryCreated: {result:?}"
    );
}

#[test]
fn itemize_infers_symlink_type_from_symlink_copied_when_no_metadata() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        true,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('L'),
        "should infer 'L' for SymlinkCopied: {result:?}"
    );
}

#[test]
fn itemize_infers_fifo_type_from_fifo_copied_when_no_metadata() {
    let event = make_event(
        ClientEventKind::FifoCopied,
        true,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('S'),
        "should infer 'S' for FifoCopied: {result:?}"
    );
}

#[test]
fn itemize_infers_device_type_from_device_copied_when_no_metadata() {
    let event = make_event(
        ClientEventKind::DeviceCopied,
        true,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(1),
        Some('D'),
        "should infer 'D' for DeviceCopied: {result:?}"
    );
}

#[test]
fn itemize_skipped_missing_destination_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedMissingDestination,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedMissingDestination should be '.': {result:?}"
    );
}

#[test]
fn itemize_skipped_newer_destination_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedNewerDestination,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedNewerDestination should be '.': {result:?}"
    );
}

// upstream: generator.c:2579-2582 - an `--update` skip (destination newer)
// emits `"%s is newer"` only at INFO_GTE(SKIP, 1) and never itemizes the
// entry. These two tests pin that orchestration behavior so the entry is not
// rendered as an itemized `.f` row when `-ii` is also in effect.
#[test]
fn emit_out_format_update_skip_emits_is_newer_under_info_skip() {
    logging::init(logging::VerbosityConfig::from_verbose_level(2));
    let event = make_event(
        ClientEventKind::SkippedNewerDestination,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(
        std::slice::from_ref(&event),
        &format,
        &OutFormatContext::default(),
        &mut output,
    )
    .unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), "test.txt is newer\n");
}

#[test]
fn emit_out_format_update_skip_silent_without_info_skip() {
    logging::init(logging::VerbosityConfig::from_verbose_level(0));
    let event = make_event(
        ClientEventKind::SkippedNewerDestination,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(
        std::slice::from_ref(&event),
        &format,
        &OutFormatContext::default(),
        &mut output,
    )
    .unwrap();
    assert!(
        String::from_utf8(output).unwrap().is_empty(),
        "update-skip must not itemize without --info=skip"
    );
}

#[test]
fn itemize_skipped_non_regular_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedNonRegular,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedNonRegular should be '.': {result:?}"
    );
}

#[test]
fn itemize_skipped_directory_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedDirectory,
        false,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedDirectory should be '.': {result:?}"
    );
}

#[test]
fn itemize_skipped_unsafe_symlink_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedUnsafeSymlink,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedUnsafeSymlink should be '.': {result:?}"
    );
}

#[test]
fn itemize_skipped_mount_point_shows_dot() {
    let event = make_event(
        ClientEventKind::SkippedMountPoint,
        false,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().next(),
        Some('.'),
        "SkippedMountPoint should be '.': {result:?}"
    );
}

#[test]
fn itemize_upstream_new_regular_file_pattern() {
    // Upstream rsync: >f+++++++++ for a brand new regular file
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), ">f+++++++++");
}

#[test]
fn itemize_upstream_new_directory_pattern() {
    // Upstream rsync: cd+++++++++ for a new directory
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        true,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "cd+++++++++");
}

#[test]
fn itemize_upstream_new_symlink_pattern() {
    // Upstream rsync: cL+++++++++ for a new symlink
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        true,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "cL+++++++++");
}

#[test]
fn itemize_upstream_delete_pattern() {
    // upstream: log.c:1014-1017 - "*deleting  " padded to 11 chars
    let event = make_event(
        ClientEventKind::EntryDeleted,
        false,
        None,
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "*deleting  ");
}

#[test]
fn itemize_upstream_unchanged_file_pattern() {
    // upstream: log.c:1053-1063 - all-dots collapse to spaces
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), ".f         ");
}

#[test]
fn itemize_upstream_content_and_time_update_pattern() {
    // Upstream rsync: >fcst...... for a file with content+size+time changes
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true)
        .with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    assert_eq!(format_itemized_changes(&event, false), ">fcst......");
}

#[test]
fn itemize_upstream_time_only_update_pattern() {
    // Upstream rsync: >f..t...... for a file with only time change
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    assert_eq!(format_itemized_changes(&event, false), ">f..t......");
}

#[test]
fn itemize_upstream_transfer_time_pattern() {
    // Upstream rsync: >f..T...... when times not preserved (capital T)
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::TransferTime));
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    assert_eq!(format_itemized_changes(&event, false), ">f..T......");
}

#[test]
fn itemize_new_file_ignores_change_set_values() {
    // When created=true, all positions 2-10 should be '+' regardless of change_set
    let cs = LocalCopyChangeSet::new()
        .with_checksum_changed(true)
        .with_size_changed(true)
        .with_permissions_changed(true);
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        cs,
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result, ">f+++++++++",
        "created=true should override change_set with '+': {result:?}"
    );
}

#[test]
fn itemize_position_8_no_time_change_shows_dot() {
    // When neither access_time nor create_time changed, position 8 should be '.'
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(8),
        Some('.'),
        "position 8 should be '.' with no time changes: {result:?}"
    );
}

#[test]
fn itemize_delete_has_eleven_char_length() {
    // upstream: log.c:1014-1017 - "*deleting  " padded to 11 chars like YXcstpoguax
    let event = make_event(
        ClientEventKind::EntryDeleted,
        false,
        None,
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result, "*deleting  ");
    assert_eq!(result.len(), 11, "delete format should be 11 characters");
}

#[test]
fn itemize_missing_data_shows_question_marks() {
    // upstream: log.c:1048-1052 - ITEM_MISSING_DATA fills positions 2-10 with '?'
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new().with_missing_data(true),
    );
    assert_eq!(format_itemized_changes(&event, false), ">f?????????");
}

#[test]
fn itemize_missing_data_overrides_individual_changes() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new()
            .with_missing_data(true)
            .with_checksum_changed(true)
            .with_size_changed(true),
    );
    assert_eq!(format_itemized_changes(&event, false), ">f?????????");
}

#[test]
fn itemize_missing_data_length_is_eleven() {
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new().with_missing_data(true),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result.len(), 11);
}

#[test]
fn itemize_symlink_size_always_dot_even_when_size_changed() {
    // upstream: log.c:1025 - c[3] = '.' unconditionally for symlinks
    // After dots-to-spaces collapse, '.' becomes ' ' when all subsequent positions are also dots
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new().with_size_changed(true),
    );
    let result = format_itemized_changes(&event, false);
    assert_ne!(
        result.chars().nth(3),
        Some('s'),
        "symlink should never report size change: {result:?}"
    );
}

#[test]
fn itemize_symlink_size_dot_with_multiple_changes() {
    // Size must stay '.' for symlinks even when other attributes change
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new()
            .with_size_changed(true)
            .with_checksum_changed(true)
            .with_permissions_changed(true),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result, "cLc..p.....");
}

#[test]
fn itemize_symlink_time_transfer_time_shows_uppercase_t() {
    // upstream: log.c:1026-1028 - 'T' when symlink times not preserved
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new().with_time_change(Some(TimeChange::TransferTime)),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(4),
        Some('T'),
        "symlink time should be 'T' for TransferTime: {result:?}"
    );
}

#[test]
fn itemize_symlink_time_modified_shows_lowercase_t() {
    // upstream: log.c:1027-1028 - 't' when preserve_mtimes and receiver_symlink_times
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified)),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(4),
        Some('t'),
        "symlink time should be 't' for Modified: {result:?}"
    );
}

#[test]
fn itemize_symlink_time_unchanged_shows_dot() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(4),
        Some(' '),
        "symlink time should be space (collapsed) when unchanged: {result:?}"
    );
}

#[test]
fn itemize_symlink_full_pattern_with_transfer_time() {
    // Typical symlink update: size always dot, time 'T', other changes reported
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new()
            .with_time_change(Some(TimeChange::TransferTime))
            .with_owner_changed(true)
            .with_group_changed(true),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(result, "cL..T.og...");
}

#[test]
fn itemize_file_size_still_reports_when_changed() {
    // Verify that non-symlink files still report size changes
    let event = make_event(
        ClientEventKind::DataCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new().with_size_changed(true),
    );
    let result = format_itemized_changes(&event, false);
    assert_eq!(
        result.chars().nth(3),
        Some('s'),
        "regular file should report size change: {result:?}"
    );
}

fn render_format(format_str: &str, event: &ClientEvent) -> String {
    let format = parse_out_format(std::ffi::OsStr::new(format_str)).unwrap();
    let mut output = Vec::new();
    format
        .render(event, &OutFormatContext::default(), &mut output)
        .unwrap();
    String::from_utf8(output).unwrap()
}

fn render_format_with_context(
    format_str: &str,
    event: &ClientEvent,
    context: &OutFormatContext,
) -> String {
    let format = parse_out_format(std::ffi::OsStr::new(format_str)).unwrap();
    let mut output = Vec::new();
    format.render(event, context, &mut output).unwrap();
    String::from_utf8(output).unwrap()
}

#[test]
fn render_percent_n_shows_filename() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%n", &event), "test.txt\n");
}

#[test]
fn render_percent_n_adds_trailing_slash_for_directory() {
    let metadata = Some(ClientEvent::test_metadata(ClientEntryKind::Directory));
    let event = ClientEvent::for_test(
        PathBuf::from("mydir"),
        ClientEventKind::DirectoryCreated,
        true,
        metadata,
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%n", &event), "mydir/\n");
}

#[test]
fn render_percent_f_no_trailing_slash_for_directory() {
    let metadata = Some(ClientEvent::test_metadata(ClientEntryKind::Directory));
    let event = ClientEvent::for_test(
        PathBuf::from("mydir"),
        ClientEventKind::DirectoryCreated,
        true,
        metadata,
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("%f", &event);
    assert!(
        !rendered.trim().ends_with('/'),
        "%%f should not add trailing slash: {rendered:?}"
    );
}

/// Builds a remote push event whose sender supplied a full source path.
fn remote_event_with_source_prefix(relative: &str, source_prefix: Option<&str>) -> ClientEvent {
    ClientEvent::from_remote_itemize(RemoteItemizeFields {
        relative_path: PathBuf::from(relative),
        source_prefix: source_prefix.map(PathBuf::from),
        itemize: ">f+++++++++".to_owned(),
        mode: 0o100_644,
        size: 4,
        mtime: 1_700_000_000,
        mtime_nsec: 0,
        uid: None,
        gid: None,
        is_dir: false,
        is_symlink: false,
        symlink_target: None,
        hardlink_leader: None,
        is_new: true,
        is_deletion: false,
        bytes_transferred: 0,
        bytes_checksummed: 0,
    })
}

/// Builds a remote-pull hard-link follower event carrying its group leader's
/// transfer-relative name, mirroring the receiver's `create_hardlinks` xname
/// (upstream `hlink.c:246-248`) that a custom `--out-format` collects on a pull.
fn remote_pull_hardlink_follower(relative: &str, leader: &str) -> ClientEvent {
    ClientEvent::from_remote_itemize(RemoteItemizeFields {
        relative_path: PathBuf::from(relative),
        source_prefix: None,
        itemize: "hf+++++++++".to_owned(),
        mode: 0o100_644,
        size: 4,
        mtime: 1_700_000_000,
        mtime_nsec: 0,
        uid: None,
        gid: None,
        is_dir: false,
        is_symlink: false,
        symlink_target: None,
        hardlink_leader: Some(PathBuf::from(leader)),
        is_new: true,
        is_deletion: false,
        bytes_transferred: 0,
        bytes_checksummed: 0,
    })
}

#[test]
fn render_percent_l_hardlink_leader_on_remote_pull() {
    // upstream: log.c:956-958 - `%L` renders ` => <hlink>` when a hard-link leader
    // (`hlink`) is present, before any symlink target. A remote pull has no engine
    // record, so the receiver's xname rides in `hardlink_leader`; without it `%L`
    // printed empty for a pulled hard link (#256). Assert the exact ` => ` bytes.
    let event = remote_pull_hardlink_follower("dir/alias.txt", "dir/leader.txt");
    assert_eq!(render_format("%L", &event), " => dir/leader.txt\n");
    // The full default-style template still resolves name then leader.
    assert_eq!(
        render_format("%n%L", &event),
        "dir/alias.txt => dir/leader.txt\n"
    );
}

#[test]
fn render_percent_l_empty_for_remote_pull_regular_file() {
    // A pulled regular file with no leader and no symlink target renders an empty
    // `%L` (upstream log.c:962-965 sets n = "" and breaks with no width modifier).
    let event = remote_event_with_source_prefix("plain.txt", None);
    assert_eq!(render_format("%L", &event), "\n");
}

#[test]
fn render_percent_f_uses_push_source_prefix() {
    // upstream log.c: on a push `%f` is pathjoin(F_PATHNAME, f_name); the sender
    // supplies the full source path while `%n` stays transfer-relative.
    let event = remote_event_with_source_prefix("afile.txt", Some("srcroot/docs/afile.txt"));
    assert_eq!(render_format("%f", &event), "srcroot/docs/afile.txt\n");
    assert_eq!(render_format("%n", &event), "afile.txt\n");
}

#[test]
fn render_percent_f_strips_single_leading_slash() {
    // upstream log.c: `%f` strips a single leading '/' from the joined path.
    let event = remote_event_with_source_prefix("afile.txt", Some("/abs/docs/afile.txt"));
    assert_eq!(render_format("%f", &event), "abs/docs/afile.txt\n");
}

#[test]
fn render_percent_f_falls_back_to_relative_without_source_prefix() {
    // On a pull the sender supplies no source path, so `%f` is the relative name
    // (upstream's else branch: just f_name, no F_PATHNAME join).
    let event = remote_event_with_source_prefix("docs/afile.txt", None);
    assert_eq!(render_format("%f", &event), "docs/afile.txt\n");
}

#[cfg(windows)]
#[test]
fn render_percent_n_normalizes_windows_separators_file() {
    // WHY: upstream logs POSIX `/` separators regardless of host (flist.c stores
    // `/` before logging), so a Windows-native `a\b\c` file renders as `a/b/c`.
    let event = ClientEvent::for_test(
        PathBuf::from(r"a\b\c"),
        ClientEventKind::DataCopied,
        true,
        Some(ClientEvent::test_metadata(ClientEntryKind::File)),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%n", &event), "a/b/c\n");
}

#[cfg(windows)]
#[test]
fn render_percent_n_normalizes_windows_separators_dir_single_trailing_slash() {
    // A Windows-native directory renders normalized with exactly one trailing
    // slash - separator normalization must not add a second.
    let event = ClientEvent::for_test(
        PathBuf::from(r"a\b\c"),
        ClientEventKind::DirectoryCreated,
        true,
        Some(ClientEvent::test_metadata(ClientEntryKind::Directory)),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%n", &event), "a/b/c/\n");
}

#[cfg(windows)]
#[test]
fn render_percent_f_leading_slash_strip_runs_after_normalization() {
    // WHY: `%f` strips a single leading `/`. On Windows the source prefix arrives
    // with `\` separators; normalization turns the leading `\` into `/`, then the
    // strip removes it. Order matters - the strip must run on the normalized
    // bytes, or a leading `\` would survive and diverge from upstream's `/`-form.
    let event = remote_event_with_source_prefix("afile.txt", Some(r"\abs\docs\afile.txt"));
    assert_eq!(render_format("%f", &event), "abs/docs/afile.txt\n");
}

#[test]
fn render_percent_l_shows_file_length() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // test_metadata seeds length=0.
    assert_eq!(render_format("%l", &event), "0\n");
}

#[test]
fn render_percent_b_shows_bytes_transferred() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_bytes_transferred_for_test(5043);
    // Local copy => sender; %b reports the file-data bytes written.
    // upstream: log.c:984-996, verified against rsync 3.4.4 (`%b`=5043).
    let ctx = OutFormatContext::with_is_sender(true);
    assert_eq!(render_format_with_context("%b", &event, &ctx), "5043\n");
}

#[test]
fn render_percent_b_and_c_differ_by_direction_on_sender() {
    // upstream: log.c:984-996 - on the sender `%b` = file data written,
    // `%c` = the 16-byte sum_head read back. Verified against rsync 3.4.4:
    // a local push of a 5000-byte file prints `%b`=5043 `%c`=16.
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_bytes_transferred_for_test(5043);
    let ctx = OutFormatContext::with_is_sender(true);
    assert_eq!(render_format_with_context("%b", &event, &ctx), "5043\n");
    assert_eq!(render_format_with_context("%c", &event, &ctx), "16\n");
    assert_ne!(
        render_format_with_context("%b", &event, &ctx),
        render_format_with_context("%c", &event, &ctx),
        "%b and %c must not collapse to the same value on the sender",
    );
}

#[test]
fn render_percent_b_and_c_swap_counters_on_receiver() {
    // upstream: log.c:984-996 - on the receiver the (!!am_sender) ^ (*p == 'c')
    // selector maps the file-data bytes to the read counter and the sum_head to
    // the write counter, so `%b` still reports the file data and `%c` the
    // 16-byte header - the semantic value is role-independent.
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_bytes_transferred_for_test(5043);
    let ctx = OutFormatContext::with_is_sender(false);
    assert_eq!(render_format_with_context("%b", &event, &ctx), "5043\n");
    assert_eq!(render_format_with_context("%c", &event, &ctx), "16\n");
}

#[test]
fn render_percent_b_and_c_zero_on_a_local_dry_run() {
    // upstream: sender.c:696-699 - `!do_xfers` logs the item straight after
    // remember_initial_stats(). Measured with rsync 3.5.2 `-n`: `%b`=0 `%c`=0.
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_bytes_transferred_for_test(5000);
    let ctx = OutFormatContext::with_is_sender(true).with_dry_run(true);
    assert_eq!(render_format_with_context("%b", &event, &ctx), "0\n");
    assert_eq!(render_format_with_context("%c", &event, &ctx), "0\n");
}

/// Builds a remote transfer row for a 2435595-byte file carrying the local
/// role's wire counts.
fn remote_event_with_wire_counts(bytes_transferred: u64, bytes_checksummed: u64) -> ClientEvent {
    ClientEvent::from_remote_itemize(RemoteItemizeFields {
        relative_path: PathBuf::from("text.txt"),
        source_prefix: None,
        itemize: ">f+++++++++".to_owned(),
        mode: 0o100_644,
        size: 2_435_595,
        mtime: 1_700_000_000,
        mtime_nsec: 0,
        uid: None,
        gid: None,
        is_dir: false,
        is_symlink: false,
        symlink_target: None,
        hardlink_leader: None,
        is_new: true,
        is_deletion: false,
        bytes_transferred,
        bytes_checksummed,
    })
}

#[test]
fn render_percent_b_and_c_print_a_remote_rows_wire_counts() {
    // upstream: log.c:984-991 - the logging role's own counters. Measured with
    // rsync 3.5.2 on a 2435595-byte text file: a push prints `%b`=2435934
    // `%c`=16, a pull `%b`=2435931 `%c`=0, and a `-z` (zlib) pull `%b`=227494.
    // `%l` stays the file's length throughout.
    for (transferred, checksummed, is_sender) in [
        (2_435_934, 16, true),
        (2_435_931, 0, false),
        (227_494, 0, false),
    ] {
        let event = remote_event_with_wire_counts(transferred, checksummed);
        let ctx = OutFormatContext::with_is_sender(is_sender).with_is_pull(!is_sender);
        assert_eq!(
            render_format_with_context("%b %c %l", &event, &ctx),
            format!("{transferred} {checksummed} 2435595\n")
        );
    }
}

#[test]
fn render_percent_b_and_c_zero_for_a_remote_row_that_moved_nothing() {
    // A remote row that is not a transfer (or is a dry run's) carries zero
    // counts; the local engine's numbers must not be applied to it.
    let event = remote_event_with_wire_counts(0, 0);
    let ctx = OutFormatContext::with_is_sender(false).with_is_pull(true);
    assert_eq!(render_format_with_context("%b %c", &event, &ctx), "0 0\n");
}

#[test]
fn render_percent_b_and_c_zero_for_non_transfer() {
    // upstream log.c:986-987 - `!(iflags & ITEM_TRANSFER)` forces both to 0.
    // A metadata-only reuse is not a transfer, so neither escape counts bytes.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_bytes_transferred_for_test(5043);
    let ctx = OutFormatContext::with_is_sender(true);
    assert_eq!(render_format_with_context("%b", &event, &ctx), "0\n");
    assert_eq!(render_format_with_context("%c", &event, &ctx), "0\n");
}

#[test]
fn render_percent_o_shows_operation() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // Default context is not a pull (push / local copy) -> upstream "send".
    assert_eq!(render_format("%o", &event), "send\n");
}

#[test]
fn render_percent_o_shows_recv_on_pull() {
    // upstream log.c `%o` reports "recv" on the receiving client (a pull).
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext::default().with_is_pull(true);
    assert_eq!(render_format_with_context("%o", &event, &context), "recv\n");
}

#[test]
fn render_percent_o_shows_deleted_for_entry_deleted() {
    let event = make_event(
        ClientEventKind::EntryDeleted,
        false,
        None,
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%o", &event), "del.\n");
}

#[test]
fn render_percent_p_shows_current_pid() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("%p", &event);
    let expected = format!("{}\n", std::process::id());
    assert_eq!(rendered, expected);
}

#[test]
fn render_percent_t_shows_timestamp_in_expected_format() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("%t", &event);
    let trimmed = rendered.trim();
    // Upstream format: yyyy/mm/dd-hh:mm:ss
    assert!(
        trimmed.len() == 19,
        "%%t should be 19 chars (yyyy/mm/dd-hh:mm:ss), got {trimmed:?}"
    );
    assert_eq!(&trimmed[4..5], "/", "position 4 should be '/'");
    assert_eq!(&trimmed[7..8], "/", "position 7 should be '/'");
    assert_eq!(&trimmed[10..11], "-", "position 10 should be '-'");
    assert_eq!(&trimmed[13..14], ":", "position 13 should be ':'");
    assert_eq!(&trimmed[16..17], ":", "position 16 should be ':'");
}

#[test]
fn render_percent_m_shows_epoch_when_no_mtime() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%M", &event), "1970/01/01-00:00:00\n");
}

#[test]
fn render_percent_u_upper_shows_uid_zero_for_test_metadata() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%U", &event), "0\n");
}

#[test]
fn render_percent_g_upper_shows_default_when_gid_unavailable() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // upstream: log.c:886-888 - `case 'G'` renders the literal "DEFAULT" when
    // the gid is unavailable (`!gid_ndx || FLAG_SKIP_GROUP`). test_metadata
    // seeds gid = None, so byte fidelity requires "DEFAULT", not "0".
    assert_eq!(render_format("%G", &event), "DEFAULT\n");
}

#[test]
fn render_percent_b_upper_shows_dashes_for_test_metadata() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // test_metadata seeds mode=None, which renders as "---------".
    assert_eq!(render_format("%B", &event), "---------\n");
}

#[test]
fn render_percent_l_upper_shows_nothing_for_regular_file() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // upstream: log.c:955-965 - `case 'L'` with no width modifier breaks with
    // n = "" for a non-link entry, so %L renders empty.
    assert_eq!(render_format("%L", &event), "\n");
}

#[test]
fn render_percent_l_upper_with_width_pads_spaces_for_regular_file() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // upstream: log.c:962-969 - a width modifier on a non-link entry copies 4
    // leading spaces then formats the empty target under the width specifier,
    // emitting `4 + width` spaces so the empty target aligns under the ` -> `
    // connector column. Here width = 10, so 14 spaces.
    assert_eq!(
        render_format("%10L", &event),
        format!("{}\n", " ".repeat(14))
    );
    // Left alignment produces the same run of spaces; the empty target has no
    // content to bias either way.
    assert_eq!(
        render_format("%-10L", &event),
        format!("{}\n", " ".repeat(14))
    );
}

#[test]
fn render_itemize_and_filename_combined_no_space() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%i%n", &event), ">f+++++++++test.txt\n");
}

#[test]
fn render_itemize_and_filename_with_space() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // upstream: "-i" output renders %i followed by space then %n.
    assert_eq!(render_format("%i %n", &event), ">f+++++++++ test.txt\n");
}

#[test]
fn render_escaped_percent_produces_literal_percent() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("%%", &event), "%\n");
}

#[test]
fn render_literal_text_with_escaped_percent() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(render_format("100%%", &event), "100%\n");
}

#[test]
fn render_multiple_codes_in_format_string() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("[%n] %b bytes %o", &event);
    assert_eq!(rendered, "[test.txt] 0 bytes send\n");
}

#[test]
fn render_literal_prefix_and_suffix_around_placeholder() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("<<<%n>>>", &event);
    assert_eq!(rendered, "<<<test.txt>>>\n");
}

#[test]
fn render_remote_host_with_context_populated() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext {
        remote_host: Some("server.example.com".to_owned()),
        remote_address: Some("10.0.0.1".to_owned()),
        module_name: Some("backup".to_owned()),
        module_path: Some("/var/backup".to_owned()),
        is_sender: false,
        is_pull: false,
        preserve_owner: false,
        preserve_group: false,
        emit_unchanged: false,
        itemize_repeated: false,
        escape: EscapeStyle::default(),
        preserve_links: false,
        full_checksum_algorithm: None,
        always_checksum: false,
        dry_run: false,
    };
    assert_eq!(
        render_format_with_context("%h", &event, &context),
        "server.example.com\n"
    );
}

#[test]
fn render_remote_address_with_context_populated() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext {
        remote_host: None,
        remote_address: Some("192.168.1.100".to_owned()),
        module_name: None,
        module_path: None,
        is_sender: false,
        is_pull: false,
        preserve_owner: false,
        preserve_group: false,
        emit_unchanged: false,
        itemize_repeated: false,
        escape: EscapeStyle::default(),
        preserve_links: false,
        full_checksum_algorithm: None,
        always_checksum: false,
        dry_run: false,
    };
    assert_eq!(
        render_format_with_context("%a", &event, &context),
        "192.168.1.100\n"
    );
}

#[test]
fn render_module_name_with_context_populated() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext {
        remote_host: None,
        remote_address: None,
        module_name: Some("data".to_owned()),
        module_path: None,
        is_sender: false,
        is_pull: false,
        preserve_owner: false,
        preserve_group: false,
        emit_unchanged: false,
        itemize_repeated: false,
        escape: EscapeStyle::default(),
        preserve_links: false,
        full_checksum_algorithm: None,
        always_checksum: false,
        dry_run: false,
    };
    assert_eq!(render_format_with_context("%m", &event, &context), "data\n");
}

#[test]
fn render_module_path_with_context_populated() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext {
        remote_host: None,
        remote_address: None,
        module_name: None,
        module_path: Some("/srv/data".to_owned()),
        is_sender: false,
        is_pull: false,
        preserve_owner: false,
        preserve_group: false,
        emit_unchanged: false,
        itemize_repeated: false,
        escape: EscapeStyle::default(),
        preserve_links: false,
        full_checksum_algorithm: None,
        always_checksum: false,
        dry_run: false,
    };
    assert_eq!(
        render_format_with_context("%P", &event, &context),
        "/srv/data\n"
    );
}

#[test]
fn render_all_remote_placeholders_with_full_context() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let context = OutFormatContext {
        remote_host: Some("host".to_owned()),
        remote_address: Some("addr".to_owned()),
        module_name: Some("mod".to_owned()),
        module_path: Some("/path".to_owned()),
        is_sender: false,
        is_pull: false,
        preserve_owner: false,
        preserve_group: false,
        emit_unchanged: false,
        itemize_repeated: false,
        escape: EscapeStyle::default(),
        preserve_links: false,
        full_checksum_algorithm: None,
        always_checksum: false,
        dry_run: false,
    };
    let rendered = render_format_with_context("%h %a %m %P", &event, &context);
    assert_eq!(rendered, "host addr mod /path\n");
}

#[test]
fn emit_out_format_renders_multiple_events() {
    let event1 = ClientEvent::for_test(
        PathBuf::from("alpha.txt"),
        ClientEventKind::DataCopied,
        true,
        Some(ClientEvent::test_metadata(ClientEntryKind::File)),
        LocalCopyChangeSet::new(),
    );
    let event2 = ClientEvent::for_test(
        PathBuf::from("beta.txt"),
        ClientEventKind::DataCopied,
        true,
        Some(ClientEvent::test_metadata(ClientEntryKind::File)),
        LocalCopyChangeSet::new(),
    );
    let events = [event1, event2];
    let format = parse_out_format(std::ffi::OsStr::new("%n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, "alpha.txt\nbeta.txt\n");
}

#[test]
fn emit_out_format_renders_empty_event_list() {
    let events: &[ClientEvent] = &[];
    let format = parse_out_format(std::ffi::OsStr::new("%n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(events, &format, &OutFormatContext::default(), &mut output).unwrap();
    assert!(output.is_empty());
}

#[test]
fn render_output_always_ends_with_newline() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("no-newline-in-format", &event);
    assert!(rendered.ends_with('\n'));
}

#[test]
fn render_output_does_not_double_newline_when_format_ends_with_newline() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    // render must not append a second '\n' when the buffer already ends with one.
    let format = parse_out_format(std::ffi::OsStr::new("%n")).unwrap();
    let mut output = Vec::new();
    format
        .render(&event, &OutFormatContext::default(), &mut output)
        .unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert!(rendered.ends_with('\n'));
    assert!(!rendered.ends_with("\n\n"));
}

#[test]
fn render_width_right_aligned_filename() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("%20n", &event);
    let trimmed = rendered.trim_end_matches('\n');
    assert_eq!(trimmed.len(), 20);
    assert!(trimmed.ends_with("test.txt"));
    assert!(trimmed.starts_with("            ")); // 12 spaces (20 - len("test.txt"))
}

#[test]
fn render_width_left_aligned_filename() {
    let event = make_event(
        ClientEventKind::DataCopied,
        true,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let rendered = render_format("%-20n", &event);
    let trimmed = rendered.trim_end_matches('\n');
    assert_eq!(trimmed.len(), 20);
    assert!(trimmed.starts_with("test.txt"));
    assert!(trimmed.ends_with("            ")); // 12 trailing spaces (20 - len("test.txt"))
}

#[test]
fn render_separator_humanized_large_value() {
    let format = PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::Separator);
    assert_eq!(format_numeric_value(1_234_567, &format), "1,234,567");
}

#[test]
fn render_decimal_units_large_value() {
    let format = PlaceholderFormat::new(
        None,
        PlaceholderAlignment::Right,
        HumanizeMode::DecimalUnits,
    );
    assert_eq!(format_numeric_value(5000, &format), "5.00K");
}

#[test]
fn render_binary_units_large_value() {
    let format =
        PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::BinaryUnits);
    assert_eq!(format_numeric_value(2048, &format), "2.00Ki");
}

#[test]
fn render_decimal_units_below_threshold_falls_back_to_separator() {
    let format = PlaceholderFormat::new(
        None,
        PlaceholderAlignment::Right,
        HumanizeMode::DecimalUnits,
    );
    // Values below 1000 fall back to separator format (which is just the number for small values)
    assert_eq!(format_numeric_value(999, &format), "999");
}

#[test]
fn render_binary_units_below_threshold_falls_back_to_separator() {
    let format =
        PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::BinaryUnits);
    // Values below 1024 fall back to separator format
    assert_eq!(format_numeric_value(1023, &format), "1,023");
}

// Regression: upstream `testsuite/tests/transfer/itemize.py:109-119` expects `-ivvplrtH`
// to emit all-dot itemize rows for unchanged dirs, files, and symlinks,
// mirroring the upstream gate `INFO_GTE(NAME, 2)` in `generator.c:671-672`.
// The renderer's empty-change-set suppression must be bypassed when the
// context flags `emit_unchanged`.

#[test]
fn emit_out_format_suppresses_unchanged_metadata_reused_by_default() {
    // Without `emit_unchanged`, a `MetadataReused` event whose change set
    // reports no change and was not created must be omitted from output
    // (upstream `generator.c:671` default gate).
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    assert!(
        output.is_empty(),
        "default context must suppress unchanged MetadataReused"
    );
}

#[test]
fn emit_out_format_emits_changed_directory_without_itemize() {
    // upstream: log.c:1165-1166 `maybe_log_item()` - the client-side emit gate has
    // a `(S_ISDIR(file->mode) && significant_flags)` clause, so a directory that
    // carries any significant change (here an mtime drift) is logged under
    // `--out-format` even when the format has no `%i`. The transfer root of a
    // copy-contents pull into a pre-existing destination is exactly such a dir,
    // so `%n` must render `test.txt/` rather than being dropped as a plain
    // attribute-only change would be. An unchanged directory stays suppressed
    // (see `emit_out_format_suppresses_unchanged_metadata_reused_by_default`).
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified)),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), "test.txt/\n");
}

#[test]
fn emit_out_format_emits_unchanged_metadata_reused_under_info_name_2() {
    // With `emit_unchanged` (mirroring `INFO_GTE(NAME, 2)`), the same
    // unchanged file row must surface as `.f          test.txt`.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_emit_unchanged(true);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, ".f          test.txt\n");
}

#[test]
fn emit_out_format_emits_unchanged_metadata_reused_under_double_itemize() {
    // upstream `testsuite/tests/transfer/exclude.py:274-280` runs `-aiiO --update` and
    // expects an equal-mtime quick-check match to surface as `.f          `.
    // The `-ii` arm (`stdout_format_has_i > 1`, threaded as `itemize_repeated`)
    // forces the row independently of `-vv`, mirroring `generator.c:672`.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_itemize_repeated(true);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, ".f          test.txt\n");
}

#[test]
fn emit_out_format_single_itemize_still_suppresses_unchanged_metadata_reused() {
    // A single `-i` (`stdout_format_has_i == 1`, `itemize_repeated == false`)
    // keeps the default suppression: only `-ii` or `-vv` forces the row.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_itemize_repeated(false);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    assert!(
        output.is_empty(),
        "single -i must still suppress unchanged MetadataReused"
    );
}

#[test]
fn emit_out_format_emits_unchanged_directory_under_info_name_2() {
    // upstream `testsuite/tests/transfer/itemize.py:110-112` expects `.d          ./`,
    // `.d          bar/`, `.d          bar/baz/` under `-ivvplrtH`. The
    // unchanged directory row must surface when `emit_unchanged` is set.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_emit_unchanged(true);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, ".d          test.txt/\n");
}

#[test]
fn emit_out_format_suppresses_uptodate_hardlink_alias_by_default() {
    // upstream: hlink.c:224-252 + generator.c:671-672 - an already-correct
    // hardlink alias is itemized with an empty xname (no `=> target`) and an
    // empty change-set. Under plain `-i` (NAME<2, has_i==1) the row must be
    // suppressed: the shared inode already carries the leader's attributes, so
    // emitting it would over-report. This is the `foo/extra` case in upstream
    // `testsuite/tests/transfer/itemize.py`.
    let event = make_event(
        ClientEventKind::HardLink,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_hardlink_uptodate_for_test();
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    assert!(
        output.is_empty(),
        "default context must suppress an up-to-date hardlink alias"
    );
}

#[test]
fn emit_out_format_emits_uptodate_hardlink_alias_under_info_name_2() {
    // upstream: generator.c:671 `INFO_GTE(NAME, 2)` arm - under `-ivv` (or
    // `--info=name2`) the same up-to-date alias surfaces as `hf          n`.
    let event = make_event(
        ClientEventKind::HardLink,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    )
    .with_hardlink_uptodate_for_test();
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_emit_unchanged(true);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, "hf          test.txt\n");
}

#[test]
fn emit_out_format_emits_uptodate_hardlink_alias_with_changed_attr() {
    // A hardlink-uptodate record that DOES carry an attribute change (e.g. a
    // perm fix that did not propagate via the shared inode) is significant and
    // must still print at plain `-i`, mirroring upstream's
    // `iflags & SIGNIFICANT_ITEM_FLAGS` arm.
    let event = make_event(
        ClientEventKind::HardLink,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new().with_permissions_changed(true),
    )
    .with_hardlink_uptodate_for_test();
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, "hf...p..... test.txt\n");
}

#[test]
fn emit_out_format_suppresses_uptodate_hardlink_alias_at_plain_i() {
    // upstream: hlink.c:232-235 - an already-shared-inode cluster alias (e.g. a
    // `--link-dest` member that links from the basis and ends up sharing its
    // leader's inode) is itemized with an EMPTY xname, so the plain-`-i` emit
    // gate drops it even though the engine carries a `=> leader` trailer for the
    // `-vv` view. Verified against upstream rsync 3.4.4 `-iplrtH --link-dest`.
    let metadata = ClientEvent::test_metadata(ClientEntryKind::File)
        .with_symlink_target_for_test("foo/leader");
    let event = ClientEvent::for_test(
        PathBuf::from("test.txt"),
        ClientEventKind::HardLink,
        false,
        Some(metadata),
        LocalCopyChangeSet::new(),
    )
    .with_hardlink_uptodate_for_test();
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n%L")).unwrap();

    // Plain `-i`: suppressed.
    let mut plain = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut plain).unwrap();
    assert_eq!(String::from_utf8(plain).unwrap(), "");

    // `-vv` (`emit_unchanged`): shown with the `=> leader` trailer.
    let mut verbose = Vec::new();
    let ctx = OutFormatContext::default().with_emit_unchanged(true);
    emit_out_format(&events, &format, &ctx, &mut verbose).unwrap();
    assert_eq!(
        String::from_utf8(verbose).unwrap(),
        "hf          test.txt => foo/leader\n"
    );
}

#[test]
fn emit_out_format_emits_fresh_hardlink_alias_with_relink_target() {
    // upstream: generator.c:672 `(xname && *xname)` arm / hlink.c:246-248 - a
    // freshly atomic_create'd alias (NOT sharing the leader inode, e.g. a
    // `--copy-dest` cluster member linked to a copied leader) itemizes with the
    // relink target as the xname (`=> %s`), forcing the row even at plain `-i`.
    let metadata = ClientEvent::test_metadata(ClientEntryKind::File)
        .with_symlink_target_for_test("foo/leader");
    let event = ClientEvent::for_test(
        PathBuf::from("test.txt"),
        ClientEventKind::HardLink,
        false,
        Some(metadata),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n%L")).unwrap();
    let mut output = Vec::new();
    emit_out_format(&events, &format, &OutFormatContext::default(), &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, "hf          test.txt => foo/leader\n");
}

#[test]
fn emit_out_format_emits_unchanged_symlink_under_info_name_2() {
    // upstream `testsuite/tests/transfer/itemize.py:118` expects
    // `.L          foo/sym -> ../bar/baz/rsync` under `-ivvplrtH` when the
    // symlink already points at the right target.
    let event = make_event(
        ClientEventKind::MetadataReused,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    let events = [event];
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    let mut output = Vec::new();
    let ctx = OutFormatContext::default().with_emit_unchanged(true);
    emit_out_format(&events, &format, &ctx, &mut output).unwrap();
    let rendered = String::from_utf8(output).unwrap();
    assert_eq!(rendered, ".L          test.txt\n");
}

// upstream: generator.c:1489 / log.c:1019-1063 - a `--copy-dest` reconstruction
// itemizes the regular file with ITEM_LOCAL_CHANGE (`c`) and, when the source
// already matched the basis, leaves the attribute columns blank. ITEM_IS_NEW is
// never set, so the row is `cf` + 9 spaces rather than `>f+++++++++`.
#[test]
fn itemize_reference_copied_file_is_c_with_blank_attrs() {
    let event = make_event(
        ClientEventKind::ReferenceCopied,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "cf         ");
}

// A copy-dest reconstruction that differs from the basis in mtime keeps the `c`
// update char but reports the drift (`cf...t.....`), never collapsing to `+`.
#[test]
fn itemize_reference_copied_file_reports_basis_drift() {
    let cs = LocalCopyChangeSet::new().with_time_change(Some(TimeChange::Modified));
    let event = make_event(
        ClientEventKind::ReferenceCopied,
        false,
        Some(ClientEntryKind::File),
        cs,
    );
    assert_eq!(format_itemized_changes(&event, false), "cf..t......");
}

// upstream: generator.c:1454 hard_link_one() - a `--link-dest` exact match
// hard-links from the basis and itemizes as `hf` + blank when identical.
#[test]
fn itemize_link_dest_hardlink_is_h_with_blank_attrs() {
    let event = make_event(
        ClientEventKind::HardLink,
        false,
        Some(ClientEntryKind::File),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "hf         ");
}

// A copy-dest directory reconstruction itemizes as `cd` + blank against the
// basis, never `cd+++++++++`.
#[test]
fn itemize_reference_copied_directory_is_cd_with_blank_attrs() {
    let event = make_event(
        ClientEventKind::DirectoryCreated,
        false,
        Some(ClientEntryKind::Directory),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "cd         ");
}

// A copy-dest symlink reconstruction itemizes as `cL` + blank against the
// basis when the reconstructed link is identical.
#[test]
fn itemize_reference_copied_symlink_is_cl_with_blank_attrs() {
    let event = make_event(
        ClientEventKind::SymlinkCopied,
        false,
        Some(ClientEntryKind::Symlink),
        LocalCopyChangeSet::new(),
    );
    assert_eq!(format_itemized_changes(&event, false), "cL         ");
}

// upstream: generator.c:671-672 + rsync.h:270 - at plain `-i` (no `-vv`) the
// blank copy-dest reconstruction rows carry only ITEM_LOCAL_CHANGE, which is
// excluded from SIGNIFICANT_ITEM_FLAGS, so the emit gate drops them. Only `-vv`
// (`emit_unchanged`) surfaces the `cf`/`cd`/`cL` rows.
#[test]
fn copy_dest_blank_rows_suppressed_at_plain_itemize() {
    let format = parse_out_format(std::ffi::OsStr::new("%i %n")).unwrap();
    for (kind, entry) in [
        (ClientEventKind::ReferenceCopied, ClientEntryKind::File),
        (
            ClientEventKind::DirectoryCreated,
            ClientEntryKind::Directory,
        ),
        (ClientEventKind::SymlinkCopied, ClientEntryKind::Symlink),
    ] {
        let event = make_event(kind, false, Some(entry), LocalCopyChangeSet::new());
        let events = [event];

        // Plain `-i`: suppressed.
        let mut plain = Vec::new();
        emit_out_format(&events, &format, &OutFormatContext::default(), &mut plain).unwrap();
        assert!(
            String::from_utf8(plain).unwrap().is_empty(),
            "blank copy-dest row must be suppressed at plain -i"
        );

        // `-vv` (`emit_unchanged`): surfaced.
        let mut verbose = Vec::new();
        let ctx = OutFormatContext::default().with_emit_unchanged(true);
        emit_out_format(&events, &format, &ctx, &mut verbose).unwrap();
        assert!(
            !String::from_utf8(verbose).unwrap().is_empty(),
            "blank copy-dest row must surface under -vv"
        );
    }
}
