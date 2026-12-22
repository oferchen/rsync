//! An interrupted local copy promotes its temp onto the partial destination.
//! When the temp lives in an absolute `--temp-dir` outside the destination,
//! that rename and the epoch stamp must resolve the temp's parent by the
//! ownership walk, as rsync 3.5.2 does for every operator path
//! (rsync.c:905-918 finish_transfer() sets `operator_path_resolve`;
//! syscall.c:2126-2141 do_rename_at() walks an absolute side). A temp-dir
//! component swapped for a symlink another user owns must not redirect the
//! move onto whatever file that link reaches.
//!
//! The destination side of the rename is confined as well: a directory beneath
//! the destination swapped for a symlink that leaves it must not receive the
//! partial.
#![cfg(unix)]

use engine::local_copy::DestinationWriteGuard;
use engine::util::cleanup::finalize_partial;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DECOY_MTIME: u64 = 1_500_000_000;

/// A uid that is not ours, for the ownership seam.
fn foreign_uid() -> u32 {
    let euid = rustix::process::geteuid().as_raw();
    (1..=8)
        .find(|uid| *uid != euid)
        .expect("a uid other than ours")
}

/// `staging/tmpd -> outside`, where `outside/.f.tmp` is a decoy standing at
/// the temp's name. Returns `(temp_path, partial_dest, decoy)`.
fn temp_dir_swapped_for_a_symlink(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let dest = root.join("dest");
    let outside = root.join("outside");
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&outside).unwrap();
    let decoy = outside.join(".f.tmp");
    fs::write(&decoy, b"decoy").unwrap();
    fs::File::options()
        .write(true)
        .open(&decoy)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(DECOY_MTIME))
        .unwrap();
    symlink(&outside, root.join("tmpd")).unwrap();
    (root.join("tmpd").join(".f.tmp"), dest.join("f"), decoy)
}

fn mtime_secs(path: &Path) -> u64 {
    let modified: SystemTime = fs::symlink_metadata(path).unwrap().modified().unwrap();
    modified.duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// rsync 3.5.2 refuses the foreign-owned link with ELOOP, so the decoy is
/// not moved into the destination. finish_transfer() then unlinks the temp
/// by its plain path (rsync.c:924-925, syscall.c:895-899), which removes the
/// decoy the link reaches; it is never kept as a partial.
#[test]
fn a_foreign_owned_temp_dir_symlink_is_not_followed() {
    let root = tempfile::tempdir().unwrap();
    let (temp, partial_dest, decoy) = temp_dir_swapped_for_a_symlink(root.path());
    let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());

    finalize_partial(&temp, Some(&partial_dest), true);

    assert!(
        !partial_dest.exists(),
        "the decoy must not be moved into the destination"
    );
    assert!(
        !decoy.exists(),
        "the refused temp is unlinked by path, as in rsync 3.5.2"
    );
}

/// The epoch goes on the temp before the rename (rsync.c:910-918), so it takes
/// the same walk: a file behind a foreign-owned temp-dir symlink is not
/// re-timed. A second name for the decoy outlives the by-path unlink.
#[test]
fn a_file_behind_a_foreign_owned_temp_dir_symlink_keeps_its_mtime() {
    let root = tempfile::tempdir().unwrap();
    let (temp, partial_dest, decoy) = temp_dir_swapped_for_a_symlink(root.path());
    let second_name = root.path().join("second-name");
    fs::hard_link(&decoy, &second_name).unwrap();
    let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());

    finalize_partial(&temp, Some(&partial_dest), true);

    assert_eq!(mtime_secs(&second_name), DECOY_MTIME);
}

/// A symlink standing at the temp's own name is moved as a link and never
/// followed by the stamp (op_pin opens the leaf `O_NOFOLLOW`,
/// rsync.c:616-619), so the file it leads to keeps its time.
#[test]
fn a_symlink_at_the_temp_name_is_not_followed_by_the_stamp() {
    let root = tempfile::tempdir().unwrap();
    let (_, partial_dest, decoy) = temp_dir_swapped_for_a_symlink(root.path());
    let temp = root.path().join("leaf");
    symlink(&decoy, &temp).unwrap();

    finalize_partial(&temp, Some(&partial_dest), true);

    assert_eq!(fs::read_link(&partial_dest).unwrap(), decoy);
    assert_eq!(mtime_secs(&decoy), DECOY_MTIME);
}

/// The receiver's own symlink is trusted by the walk and followed, as in
/// rsync 3.5.2: the file it reaches becomes the partial, stamped to 0.
#[test]
fn the_receivers_own_temp_dir_symlink_is_followed() {
    let root = tempfile::tempdir().unwrap();
    let (temp, partial_dest, decoy) = temp_dir_swapped_for_a_symlink(root.path());

    finalize_partial(&temp, Some(&partial_dest), true);

    assert!(!decoy.exists());
    assert_eq!(fs::read(&partial_dest).unwrap(), b"decoy");
    assert_eq!(
        mtime_secs(&partial_dest),
        0,
        "a kept --partial file is stamped to the epoch"
    );
}

/// `--insecure-links` restores the plain path rename (syscall.c:2091-2092),
/// so even a foreign-owned link is followed.
#[test]
fn the_insecure_links_optout_follows_a_foreign_owned_link() {
    let root = tempfile::tempdir().unwrap();
    let (temp, partial_dest, _decoy) = temp_dir_swapped_for_a_symlink(root.path());
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(true),
        None,
    );
    let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());

    finalize_partial(&temp, Some(&partial_dest), true);

    assert_eq!(fs::read(&partial_dest).unwrap(), b"decoy");
}

/// `dest/d`, the directory the kept file goes to, swapped for a symlink to
/// `target` while the temp waits in a real `--temp-dir`. `dest` is held open,
/// as a local copy holds it for the length of its run. Everything is on one
/// filesystem, so a plain rename would succeed. Returns `(temp, partial_dest)`.
fn destination_dir_swapped_for_a_symlink(root: &Path, target: &Path) -> (PathBuf, PathBuf) {
    let tmpd = root.join("tmpd");
    let dest = root.join("dest");
    fs::create_dir(&tmpd).unwrap();
    fs::create_dir_all(dest.join("e")).unwrap();
    fs::create_dir(root.join("outside")).unwrap();
    symlink(target, dest.join("d")).unwrap();
    let held = fs::File::open(&dest).unwrap();
    fast_io::confinement::pin_destination_root(&dest, held.into()).unwrap();
    let temp = tmpd.join(".f.tmp");
    fs::write(&temp, b"partial").unwrap();
    (temp, dest.join("d").join("f"))
}

/// The rename resolves the destination's parent as well as the temp's
/// (syscall.c:2126-2190 do_rename_at() confines each side on its own). The
/// kept file is named relative to the destination, so a directory swapped for
/// a symlink that leaves it is refused whoever owns the link, and
/// finish_transfer() then unlinks the temp (rsync.c:918-926).
#[test]
fn a_destination_dir_symlink_that_leaves_the_destination_is_not_followed() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    let (temp, partial_dest) = destination_dir_swapped_for_a_symlink(root.path(), &outside);
    let same_inode = root.path().join("same-inode");
    fs::hard_link(&temp, &same_inode).unwrap();

    finalize_partial(&temp, Some(&partial_dest), true);

    assert_eq!(
        fs::read_dir(&outside).unwrap().count(),
        0,
        "the partial must not land behind the symlink"
    );
    assert!(
        !temp.exists(),
        "the refused temp is unlinked, as in rsync 3.5.2"
    );
    // upstream: rsync.c:905-917 finish_transfer() sets the times before it
    // renames, so a refused rename still leaves the inode stamped.
    assert_eq!(mtime_secs(&same_inode), 0, "stamped before the rename");
}

/// The counterpart: a relative symlink that stays inside the destination is
/// followed, so the partial is kept in the directory it leads to.
#[test]
fn a_destination_dir_symlink_inside_the_destination_is_followed() {
    let root = tempfile::tempdir().unwrap();
    let (temp, partial_dest) = destination_dir_swapped_for_a_symlink(root.path(), Path::new("e"));

    finalize_partial(&temp, Some(&partial_dest), true);

    let kept = root.path().join("dest").join("e").join("f");
    assert_eq!(fs::read(&kept).unwrap(), b"partial");
    assert_eq!(mtime_secs(&kept), 0);
    assert!(!temp.exists());
}

/// A commit whose rename is refused unlinks the temp by its path, as rsync
/// 3.5.2's finish_transfer() does (rsync.c:918-926: `rename %s -> "%s"`, then
/// do_unlink_at(fnametmp), the plain unlink of syscall.c:895-899 because
/// operator_path_resolve is off there). With an outside `--temp-dir` swapped
/// for a foreign-owned symlink, the walk refuses the move into the
/// destination, and the by-path unlink then removes the file the link
/// reaches - it is neither moved nor kept. This pins behaviour the commit path
/// already had before the abort-keep fix.
#[test]
fn a_refused_commit_from_a_foreign_owned_temp_dir_unlinks_the_temp_by_path() {
    let root = tempfile::tempdir().unwrap();
    let dest_dir = root.path().join("dest");
    let tmpd = root.path().join("tmpd");
    let outside = root.path().join("outside");
    fs::create_dir(&dest_dir).unwrap();
    fs::create_dir(&tmpd).unwrap();
    let dest = dest_dir.join("f");
    let (guard, mut file) =
        DestinationWriteGuard::new_confined(&dest, true, None, Some(&tmpd), Some(&dest_dir))
            .unwrap();
    file.write_all(b"data").unwrap();
    drop(file);
    let temp_name = guard.staging_path().file_name().unwrap().to_owned();
    fs::rename(&tmpd, &outside).unwrap();
    symlink(&outside, &tmpd).unwrap();
    let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());

    assert!(
        guard.commit().is_err(),
        "the walk refuses the foreign-owned link"
    );

    assert!(!dest.exists(), "nothing is moved into the destination");
    assert!(
        !outside.join(&temp_name).exists(),
        "rsync 3.5.2 unlinks the temp by path after the failed rename"
    );
}
