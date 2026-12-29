//! What a move to another filesystem leaves at the new name.
//!
//! upstream: rsync 3.5.3 util1.c `open_copy_destination()`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use fast_io::confined_copy_then_unlink;

/// WHY: a caller that sets the owner and the mode after the copy asks for a
/// private file, so that nobody else can open it, or run it with the rights of
/// the user that copies, before its owner is set.
#[test]
fn the_copy_has_only_the_mode_bits_the_caller_lets_through() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = temp.path().canonicalize().expect("canonicalize");
    let (old, new) = (base.join("old"), base.join("new"));
    fs::write(&old, "contents").expect("write");
    fs::set_permissions(&old, fs::Permissions::from_mode(0o4750)).expect("chmod");

    confined_copy_then_unlink(None, &old, &new, false, 0o700).expect("copy");

    let mode = fs::metadata(&new).expect("stat").permissions().mode();
    assert_eq!(mode & 0o7777, 0o700);
    assert_eq!(fs::read(&new).expect("read"), b"contents");
    assert!(!old.exists());
}
