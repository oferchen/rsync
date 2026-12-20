//! An interrupted local copy promotes its temp onto the partial destination.
//! When the temp lives in an absolute `--temp-dir` outside the destination,
//! that rename and the epoch stamp must resolve the temp's parent by the
//! ownership walk, as rsync 3.5.2 does for every operator path
//! (rsync.c:905-918 finish_transfer() sets `operator_path_resolve`;
//! syscall.c:2128-2141 do_rename_at() walks an absolute side). A temp-dir
//! component swapped for a symlink another user owns must not redirect the
//! move onto whatever file that link reaches.
#![cfg(unix)]

use engine::util::cleanup::finalize_partial;
use std::fs;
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
