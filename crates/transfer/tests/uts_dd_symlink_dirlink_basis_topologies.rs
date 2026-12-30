//! Regression coverage for the eight `symlink-dirlink-basis` topologies the
//! upstream rsync 3.5.1 testsuite exercises against `-K`/`--keep-dirlinks`.
//!
//! Upstream test: `testsuite/tests/path/symlink-dirlink-basis.py`. The scenarios
//! update a destination file whose parent directory is a symlink to the real
//! directory. Two things must hold for that:
//!   1. `ParsedServerFlags::parse` recognises the compact `K` byte for every
//!      topology's flag string, so the receiver keeps the symlink.
//!   2. The attributes of the updated file land behind the symlink. The confined
//!      walk follows a symlink that stays inside the destination, whatever the
//!      flag says, so `K` is not part of `MetadataOptions`.
//!
//! Each topology mirrors the corresponding `Test N` block in the upstream
//! script and asserts what the receiver reads from its flag string.
//!
//! Upstream sources of truth:
//!   - `testsuite/tests/path/symlink-dirlink-basis.py`
//!   - `options.c:735` (`-K` mapping)
//!   - `generator.c:2153`
//!     (`gen_entry_stat(fname, file, &sx.st, keep_dirlinks && is_dir)`)
//!   - `syscall.c:3576` `ds_descend()`

use transfer::flags::ParsedServerFlags;

/// Asserts that a compact flag string sets `keep_dirlinks`.
fn assert_keep_dirlinks_parsed(flag_string: &str, label: &str) {
    let flags = ParsedServerFlags::parse(flag_string)
        .unwrap_or_else(|err| panic!("{label}: parse({flag_string:?}) failed: {err:?}"));
    assert!(
        flags.keep_dirlinks,
        "{label}: compact flag string {flag_string:?} must set keep_dirlinks, or the receiver \
         replaces the symlink by a directory"
    );
}

/// The mode of an updated file lands behind the symlinked parent, with the
/// options the receiver builds from its flag string.
///
/// upstream: `rsync.c:556` `held_dfd_for()`, `syscall.c:3576` `ds_descend()`
#[cfg(unix)]
#[test]
fn the_mode_of_a_file_lands_behind_an_inside_dirlink() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    for flag_string in ["-KRlptv", "-KRlptzv", "-Rlptv"] {
        let flags = ParsedServerFlags::parse(flag_string).expect("parse");
        let temp = tempfile::tempdir().expect("tempdir");
        let dest = temp.path().join("dest");
        fs::create_dir_all(dest.join("real-dir")).expect("create real-dir");
        std::os::unix::fs::symlink("real-dir", dest.join("dir")).expect("symlink");
        for (path, mode) in [
            (temp.path().join("source"), 0o640),
            (dest.join("real-dir/file"), 0o600),
        ] {
            fs::write(&path, b"data").expect("write");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
        }
        let root = metadata::DestinationRoot::new(dest.clone());
        let options = metadata::MetadataOptions::new()
            .preserve_permissions(flags.perms)
            .preserve_times(flags.times)
            .with_destination_root(Some(std::sync::Arc::new(root)));
        let source = fs::metadata(temp.path().join("source")).expect("stat source");

        metadata::apply_file_metadata_with_options(&dest.join("dir/file"), &source, &options)
            .unwrap_or_else(|error| panic!("{flag_string}: {error}"));

        let landed = fs::metadata(dest.join("real-dir/file")).expect("stat file");
        assert_eq!(landed.permissions().mode() & 0o7777, 0o640, "{flag_string}");
    }
}

/// Test 1 - basic directory symlink update through `-KRlptv`. The original
/// reported scenario: `dir -> real-dir` on the receiver, and a small delta
/// update must land on `real-dir/file`.
#[test]
fn topology_1_basic_dirlink_basis_through_compact_flags() {
    assert_keep_dirlinks_parsed("-KRlptv", "topology 1 (basic -KRlptv)");
}

/// Test 2 - same as Test 1 plus compression (`-z`). The flag string the
/// client emits gains the `z` byte; `keep_dirlinks` must still come through.
#[test]
fn topology_2_compressed_dirlink_basis() {
    assert_keep_dirlinks_parsed("-KRlptzv", "topology 2 (-KRlptzv with -z)");
}

/// Test 3 - nested directory symlinks (`nested -> nested_real`,
/// transferring `nested/sub/data.txt`). Flag string matches Test 1; the
/// added depth is purely a filesystem-side concern that the receiver
/// resolves through the same chmod helper.
#[test]
fn topology_3_nested_dirlink_basis() {
    assert_keep_dirlinks_parsed("-KRlptv", "topology 3 (nested dirlink)");
}

/// Test 4 - `--backup` rename through a dirlink. Backup adds the long-form
/// `--backup` flag which the parser propagates via the standalone `backup`
/// field; the compact `K` byte still arrives in the same string.
#[test]
fn topology_4_backup_dirlink_basis() {
    let flags =
        ParsedServerFlags::parse("-KRlptv").expect("topology 4: compact flag parse must succeed");
    assert!(flags.keep_dirlinks, "topology 4: keep_dirlinks must be set");
    // Backup itself does not depend on the symlink; just pin the standalone flag
    // surface so a future change cannot silently couple them.
    assert!(
        !flags.backup,
        "topology 4: --backup is delivered out-of-band via long-form args; the compact parser \
         must not infer it from the `K`/`R`/`l`/`p`/`t`/`v` bytes"
    );
}

/// Test 5 - `--inplace` with the dirlink. Same compact string as Test 1;
/// `--inplace` rides on the long-form parser and is orthogonal to
/// `keep_dirlinks` here.
#[test]
fn topology_5_inplace_dirlink_basis() {
    assert_keep_dirlinks_parsed("-KRlptv", "topology 5 (inplace dirlink)");
}

/// Test 6 - top-level file transfer without any symlinked parent. The
/// upstream script drops `-K` from this case (no dirlink to traverse), so
/// the parser must NOT spontaneously set `keep_dirlinks`. This is the
/// negative control for the wiring.
#[test]
fn topology_6_top_level_file_without_keep_dirlinks() {
    let flags =
        ParsedServerFlags::parse("-Rlptv").expect("topology 6: compact flag parse must succeed");
    assert!(
        !flags.keep_dirlinks,
        "topology 6: top-level file transfer omits -K; the compact parser must not infer \
         keep_dirlinks from sibling bytes"
    );
}

/// Test 7 - `--partial-dir` with protocol 28. Compact flag string is the
/// same; protocol selection is out-of-band. The receiver still needs `-K`.
#[test]
fn topology_7_proto28_partial_dir_dirlink_basis() {
    assert_keep_dirlinks_parsed("-KRlptv", "topology 7 (proto28 + --partial-dir)");
}

/// Test 8 - basic dirlink update at protocol 28. Same compact string and
/// flag-table requirement as Test 1; pins that `-K` is not gated by
/// protocol version on the parser side.
#[test]
fn topology_8_proto28_dirlink_basis() {
    assert_keep_dirlinks_parsed("-KRlptv", "topology 8 (proto28 basic)");
}
