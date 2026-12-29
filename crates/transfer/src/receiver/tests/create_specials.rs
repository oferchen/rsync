//! Regression tests for `ReceiverContext::create_specials`.
//!
//! The protocol wire receiver silently dropped FIFO and device
//! entries. The flist carried them (the daemon logged "built file list with N
//! entries"), but the receiver only materialised regular files, directories,
//! and symlinks, so a `rsync -a remote:src/ dst/` pull - or a push to an
//! oc-rsync daemon - lost every special with exit 0 and no error. These tests
//! pin the fix: a FIFO and a device entry in the file list must be created on
//! disk, gated on `--specials` / `--devices`, matching upstream
//! `generator.c:recv_generator`'s `FT_SPECIAL` / `FT_DEVICE` branches.

use std::io::{self, Write};

use protocol::ProtocolVersion;
use protocol::flist::FileEntry;

use super::super::ReceiverContext;
use super::support::test_handshake;
use crate::config::ServerConfig;
use crate::flags::ParsedServerFlags;
use crate::role::ServerRole;
use crate::writer::MsgInfoSender;

/// Sink that captures emitted MSG_INFO frames without touching the daemon
/// multiplex layer.
struct CapturingMsgInfoWriter;

impl Write for CapturingMsgInfoWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MsgInfoSender for CapturingMsgInfoWriter {
    fn send_msg_info(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// Builds a receiver config that mirrors what an SSH/daemon receiver sees for
/// `rsync -aD`: `-D` implies both `--devices` and `--specials`, plus the
/// archive metadata flags. Individual flags are overridden per-test.
fn special_receiver_config() -> ServerConfig {
    ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        flag_string: "-logDtpre.".to_owned(),
        flags: ParsedServerFlags {
            devices: true,
            specials: true,
            perms: true,
            ..Default::default()
        },
        args: vec![std::ffi::OsString::from(".")],
        ..Default::default()
    }
}

/// upstream: generator.c:2130 - `FT_SPECIAL` entries are materialised via
/// `atomic_create -> do_mknod_at`. Without `create_specials` the receiver
/// dropped the FIFO entirely; this test fails (dest is empty) on the pre-fix
/// receiver and passes once the node is created.
#[test]
fn receiver_creates_fifo_from_flist_entry() {
    use std::os::unix::fs::FileTypeExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();

    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, special_receiver_config());
    ctx.file_list = vec![FileEntry::new_fifo("pipe".into(), 0o640)].into();

    let mut writer = CapturingMsgInfoWriter;
    ctx.create_specials(dest, None, None, None, &mut writer)
        .expect("create_specials must succeed on a writable tempdir");

    let meta = std::fs::symlink_metadata(dest.join("pipe"))
        .expect("the FIFO entry must be materialised, not silently dropped (#223)");
    assert!(
        meta.file_type().is_fifo(),
        "the receiver must create a FIFO node for an FT_SPECIAL flist entry",
    );
}

/// A character-device entry must be recreated with its wire rdev. Devices are
/// gated on `--devices`; upstream also requires super-user, which the metadata
/// layer's fake-super path handles when unprivileged. This test only runs when
/// the process can actually create a device node (root), degrading gracefully
/// otherwise so CI on unprivileged runners stays green.
///
/// upstream: generator.c:2132 - `FT_DEVICE` entries are created via do_mknod().
#[test]
fn receiver_creates_char_device_from_flist_entry() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();

    // Pre-check privilege: attempt a throwaway mknod via the same helper the
    // receiver uses. If it fails (unprivileged, common on CI), skip the
    // assertion rather than falsely fail - the FIFO test already covers the
    // dispatch wiring on every runner.
    let probe = dest.join(".probe");
    let can_mknod =
        metadata::create_device_node_from_parts(&probe, 0o600, false, 1, 3, false).is_ok();
    let _ = std::fs::remove_file(&probe);
    if !can_mknod {
        return;
    }

    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, special_receiver_config());
    ctx.file_list = vec![FileEntry::new_char_device("nulllike".into(), 0o600, 1, 3)].into();

    let mut writer = CapturingMsgInfoWriter;
    ctx.create_specials(dest, None, None, None, &mut writer)
        .expect("create_specials must succeed");

    let meta = std::fs::symlink_metadata(dest.join("nulllike"))
        .expect("the device entry must be materialised, not silently dropped (#223)");
    assert!(
        meta.file_type().is_char_device(),
        "the receiver must create a character device for an FT_DEVICE flist entry",
    );
    assert_eq!(
        meta.rdev(),
        metadata::device_word(1, 3),
        "the created device must carry the wire entry's rdev (major=1, minor=3)",
    );
}

/// With `--backup`, an existing destination entry must be preserved to the
/// backup location before the receiver replaces it with a fresh special node.
/// Here a regular file sits where a FIFO is about to be created: upstream's
/// `atomic_create` (generator.c:2477-2479) calls `make_backup` before removing
/// it, so the old content must survive at `pipe~` and the new FIFO must land at
/// `pipe`. Without the backup wiring the receiver would unlink the old file and
/// lose it silently.
#[test]
fn receiver_backs_up_existing_entry_before_creating_special() {
    use std::os::unix::fs::FileTypeExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();

    // An existing regular file occupies the path the FIFO will replace.
    std::fs::write(dest.join("pipe"), b"old-payload").expect("seed existing dest entry");

    let mut config = special_receiver_config();
    config.flags.backup = true;

    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![FileEntry::new_fifo("pipe".into(), 0o640)].into();

    let mut writer = CapturingMsgInfoWriter;
    ctx.create_specials(dest, None, None, None, &mut writer)
        .expect("create_specials must succeed");

    // The prior content is preserved under the default `~` suffix.
    assert_eq!(
        std::fs::read(dest.join("pipe~")).expect("backup must be created before replacement"),
        b"old-payload",
        "the pre-existing file must be preserved in the ~ backup, not silently unlinked",
    );
    // The fresh FIFO replaced the old entry.
    assert!(
        std::fs::symlink_metadata(dest.join("pipe"))
            .expect("the FIFO must be materialised")
            .file_type()
            .is_fifo(),
        "the receiver must create the FIFO node in place of the backed-up file",
    );
}

/// Without `--specials` the receiver must not create a FIFO - the entry is left
/// absent, matching upstream where `preserve_specials` gates FT_SPECIAL
/// creation. This guards against the fix over-creating specials.
#[test]
fn receiver_skips_fifo_without_specials_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();

    let mut config = special_receiver_config();
    config.flags.specials = false;

    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![FileEntry::new_fifo("pipe".into(), 0o640)].into();

    let mut writer = CapturingMsgInfoWriter;
    ctx.create_specials(dest, None, None, None, &mut writer)
        .expect("create_specials must succeed");

    assert!(
        std::fs::symlink_metadata(dest.join("pipe")).is_err(),
        "without --specials the receiver must not materialise the FIFO",
    );
}

/// upstream: generator.c:1980-1982 - a hard-link follower goes through
/// `hard_link_check()` before the `FT_SPECIAL` branch is reached, so it is
/// linked to its leader and never `mknod`ed on its own.
///
/// Why it matters: creating the follower as a standalone FIFO first makes
/// `-aH -i` print an extra `cS+++++++++` row and `--stats` count one more
/// created special than upstream, even though the hard-link pass later
/// replaces the node with a link to the leader.
#[test]
fn receiver_links_hardlinked_fifo_follower_instead_of_creating_it() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();

    let mut config = special_receiver_config();
    config.flags.hard_links = true;

    let mut leader = FileEntry::new_fifo("fifo".into(), 0o644);
    leader.set_hlinked(true);
    leader.set_hlink_first(true);
    leader.set_hardlink_idx(0);
    let mut follower = FileEntry::new_fifo("fifo-hl".into(), 0o644);
    follower.set_hlinked(true);
    follower.set_hardlink_idx(0);

    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![leader, follower].into();

    let mut writer = CapturingMsgInfoWriter;
    ctx.create_specials(dest, None, None, None, &mut writer)
        .expect("create_specials must succeed");

    assert!(
        std::fs::symlink_metadata(dest.join("fifo")).is_ok(),
        "the leader FIFO must be created"
    );
    assert!(
        std::fs::symlink_metadata(dest.join("fifo-hl")).is_err(),
        "the follower must be left for the hard-link pass, not mknod'ed"
    );
    assert_eq!(
        ctx.created_stats.get().specials,
        1,
        "only the leader counts as a created special"
    );

    ctx.create_hardlinks(dest, None, &mut writer)
        .expect("create_hardlinks must succeed");
    let ino = |name: &str| std::fs::symlink_metadata(dest.join(name)).unwrap().ino();
    assert_eq!(
        ino("fifo"),
        ino("fifo-hl"),
        "the follower links to the leader"
    );
}

/// A FIFOs ACL must land, the same as any other non-symlink entrys. The
/// daemon receiver confines the apply beneath its module root, so the FIFO is
/// pinned through an `O_NONBLOCK` fd; without the apply in the special-file
/// pass the node was created with its mode and no ACL at all.
///
/// upstream: rsync.c:563-571,800 set_file_attrs() -> set_acl(), and
/// acls.c:1315-1321 for the held-fd arm.
#[cfg(all(target_os = "linux", feature = "acl"))]
#[test]
fn receiver_applies_the_acl_to_a_fifo_entry() {
    use protocol::acl::{AclCache, IdAccess, RsyncAcl};
    const MARKER_UID: u32 = 54_321;
    const ACCESS_XATTR: &str = "system.posix_acl_access";
    let has_access_acl = |path: &std::path::Path| {
        rustix::fs::lgetxattr(path, ACCESS_XATTR, &mut [0u8; 256][..]).is_ok()
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = std::fs::canonicalize(tmp.path()).expect("canonicalize");
    let mut acl = RsyncAcl::from_mode(0o640);
    acl.names.push(IdAccess::user(MARKER_UID, 0x04));
    let mut cache = AclCache::new();
    let ndx = cache.store_access(acl);

    // Anti-vacuity: a filesystem that drops ACLs would pass the assertion
    // below for an apply that never ran.
    let probe = dest.join("probe");
    std::fs::write(&probe, b"p").expect("write probe");
    let stored =
        metadata::apply_acls_from_cache(&probe, &cache, ndx, None, true, Some(0o640), None, None)
            .is_ok()
            && has_access_acl(&probe);
    std::fs::remove_file(&probe).expect("remove probe");
    if !stored {
        eprintln!("skipping: the temp filesystem does not store POSIX ACLs");
        return;
    }

    let mut config = special_receiver_config();
    config.flags.acls = true;
    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    let mut fifo = FileEntry::new_fifo("pipe".into(), 0o640);
    fifo.set_acl_ndx(ndx);
    ctx.file_list = vec![fifo].into();
    let mut writer = CapturingMsgInfoWriter;
    let cache = std::sync::Arc::new(std::sync::RwLock::new(cache));
    ctx.create_specials(&dest, Some(&cache), None, None, &mut writer)
        .expect("create_specials must succeed");

    assert!(
        has_access_acl(&dest.join("pipe")),
        "the FIFO must carry its named-user ACL entry",
    );
}

/// Records what a server sends its client about a node it did not create.
#[derive(Default)]
struct Reports {
    warnings: Vec<String>,
    errors: Vec<String>,
}

impl Write for Reports {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MsgInfoSender for Reports {
    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        self.warnings
            .push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        self.errors.push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
}

/// A nested socket that cannot be created is skipped with a warning and leaves
/// the exit code clear; a top-level one is an error like any other node. The
/// name is too long for any filesystem, so the create itself fails.
///
/// upstream: syscall.c:1577-1586 do_mknod_at() turns the errno of a nested
/// socket into `EOPNOTSUPP`; generator.c:2551-2565 atomic_create() prints the
/// notice for that errno and `mknod %s failed` for every other.
#[test]
fn only_a_nested_socket_that_fails_is_skipped_with_a_warning() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = std::fs::canonicalize(tmp.path()).expect("canonicalize");
    std::fs::create_dir(dest.join("sub")).expect("mkdir");
    let long = "s".repeat(300);
    for (name, warnings, errors) in [(format!("sub/{long}"), 1, 0), (long, 0, 1)] {
        let handshake = test_handshake();
        let mut ctx = ReceiverContext::new_for_test(&handshake, special_receiver_config());
        ctx.file_list = vec![FileEntry::new_socket(name.into(), 0o755)].into();
        let sandbox = fast_io::DirSandbox::open_root(&dest).expect("sandbox");
        let mut reports = Reports::default();
        ctx.create_specials(&dest, None, None, Some(&sandbox), &mut reports)
            .expect("a refused node does not stop the run");
        assert_eq!(reports.warnings.len(), warnings, "{:?}", reports.warnings);
        assert_eq!(reports.errors.len(), errors, "{:?}", reports.errors);
        assert!(
            reports.warnings.iter().all(|line| line
                .starts_with("skipping socket (creation unsupported here): \"")
                && line.ends_with("\"\n")),
            "{:?}",
            reports.warnings
        );
        assert!(
            reports.errors.iter().all(|line| line.contains("mknod \"")),
            "{:?}",
            reports.errors
        );
    }
}

/// A nested socket that cannot be created, for each kind of old entry. The
/// notice for a skipped socket leaves the exit code clear, so a lost file must
/// not go with it.
///
/// upstream: generator.c:2512-2571 atomic_create() makes the node under a
/// temporary name first, so without `--temp-dir` a file that stood there stays.
/// A directory is removed before that, and one that is not empty is an error
/// (delete.c:272-285).
#[test]
fn a_nested_socket_that_fails_never_loses_a_file_without_an_error() {
    for old in ["file", "empty directory", "full directory"] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = std::fs::canonicalize(tmp.path()).expect("canonicalize");
        let path = dest.join("sub/e");
        std::fs::create_dir(dest.join("sub")).expect("mkdir");
        if old == "file" {
            std::fs::write(&path, "old").expect("old file");
        } else {
            std::fs::create_dir(&path).expect("old directory");
        }
        if old == "full directory" {
            std::fs::write(path.join("k"), "old").expect("old content");
        }
        let handshake = test_handshake();
        let mut ctx = ReceiverContext::new_for_test(&handshake, special_receiver_config());
        ctx.file_list = vec![FileEntry::new_socket("sub/e".into(), 0o755)].into();
        let sandbox = fast_io::DirSandbox::open_root(&dest).expect("sandbox");
        let mut reports = Reports::default();

        let _full = fast_io::test_seams::fail_mknodat(fast_io::errno::ENOSPC);
        ctx.create_specials(&dest, None, None, Some(&sandbox), &mut reports)
            .expect("a refused node does not stop the run");

        let cell = format!("{old}: {:?} {:?}", reports.warnings, reports.errors);
        match old {
            "file" => {
                let kept = std::fs::read(&path).is_ok_and(|data| data == b"old");
                assert!(kept || reports.errors.len() == 1, "{cell}");
            }
            "empty directory" => {
                assert!(std::fs::symlink_metadata(&path).is_err(), "{cell}");
                assert_eq!(reports.warnings.len() + reports.errors.len(), 1, "{cell}");
            }
            _ => {
                assert_eq!(std::fs::read(path.join("k")).expect(&cell), b"old");
                let refused = "could not make way for new special file: sub/e";
                assert!(
                    reports.errors.iter().any(|line| line.contains(refused)),
                    "{cell}"
                );
                assert!(reports.warnings.is_empty(), "{cell}");
            }
        }
    }
}

/// The set-ID and sticky bits of a source socket are not taken over without
/// `--perms`. Nothing removes them later, so the create must not set them.
///
/// upstream: rsync.c:482-484 dest_mode(), which generator.c:1976 calls before
/// the node is created
#[test]
fn a_new_socket_without_perms_has_no_set_id_bits() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = std::fs::canonicalize(tmp.path()).expect("canonicalize");
    let handshake = test_handshake();
    let mut config = special_receiver_config();
    config.flags.perms = false;
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![FileEntry::new_socket("e".into(), 0o7755)].into();
    let sandbox = fast_io::DirSandbox::open_root(&dest).expect("sandbox");
    ctx.create_specials(&dest, None, None, Some(&sandbox), &mut Reports::default())
        .expect("create socket");

    let stat = std::fs::symlink_metadata(dest.join("e")).expect("socket");
    assert!(stat.file_type().is_socket());
    assert_eq!(stat.permissions().mode() & 0o7000, 0);
}
