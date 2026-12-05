//! Module-root confinement of an operator/peer path that resolves out of the
//! tree through a *trusted* symlink.
//!
//! # Why this matters
//!
//! The ownership walk deliberately FOLLOWS a symlink owned by uid 0 or our own
//! euid: that is the operator's own layout (`/var/log -> /data/log`) and
//! refusing it would break the ordinary case the resolver exists to keep
//! working. Ownership therefore cannot be the whole defence for a *peer-driven*
//! path. Upstream states the residual exactly, at the merge-file open:
//!
//! > Confine the open to the module root. The ownership walk on its own is not
//! > enough for a peer-driven merge file: a non-chrooted daemon writes
//! > `--backup-dir` entries as root, so a raced backup symlink is ROOT-owned -
//! > exactly what `open_no_attacker_symlinks()` treats as trusted - and naming
//! > it in a dir-merge rule would read an out-of-module file in as filter rules
//! > (their text comes back to the peer in "Unknown filter rule" errors).
//!
//! So the refusal must come from the CONFINEMENT ROOT, after the follow, not
//! from ownership. That is the property pinned here.
//!
//! # Root ownership is not a separate branch
//!
//! Upstream refuses only `st_uid != 0 && st_uid != trusted_uid`
//! (`syscall.c:499`), so uid 0 and the euid take one identical follow path and
//! reach one identical confinement check. A plant owned by our own euid
//! exercises the same code as a root-owned one and needs no privilege, which is
//! why these run unprivileged. The distinct third-uid REFUSAL - the arm that
//! does need a second uid - stays with the root leg of the upstream 3.5.1
//! testsuite, matching the convention already written down in
//! `tests/owner_walk.rs`.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/syscall.c:424` `ona_open()` - the walk; `abspath` is seeded
//!   from `module_dir` for a daemon at `:308-310`.
//! - `rsync-3.5.2/syscall.c:560` - the ownership test that follows a trusted
//!   symlink.
//! - `rsync-3.5.2/syscall.c:662-670` - the leaf arm: `abspath_step()` then
//!   `abspath_outside_confinement()` -> `ELOOP`.
//! - `rsync-3.5.2/syscall.c:232-291` `abspath_outside_confinement()` - refuses
//!   only when `operator_path_resolve` is set.
//! - `rsync-3.5.2/exclude.c:1668-1684` `parse_filter_file()` - the merge-file
//!   open that sets `operator_path_resolve = 1`, exempting only the daemon's
//!   own `filter`/`include from`/`exclude from` parameters.

#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use fast_io::confinement::{ModuleInsecureLinks, ModuleState};
use tempfile::TempDir;

/// The session's confinement root is process-global, mirroring upstream's
/// `module_dir`. Each cell installs the session it needs, so they must not
/// interleave when the harness runs them as threads.
static SESSION: Mutex<()> = Mutex::new(());

/// A module root, a directory beneath it, and a secret outside it.
struct Fixture {
    _root: TempDir,
    module: PathBuf,
    secret: PathBuf,
}

fn fixture() -> Fixture {
    let root = test_support::create_tempdir();
    let module = root.path().join("module");
    fs::create_dir_all(module.join("backup/sub")).expect("mkdir module");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).expect("mkdir outside");
    let secret = outside.join("secret");
    fs::write(&secret, "SECRET-MARKER").expect("write secret");
    Fixture {
        _root: root,
        module,
        secret,
    }
}

/// Serve `module` as a non-chrooted daemon module with the confinement engaged.
fn serve_module(module: &Path) -> MutexGuard<'static, ()> {
    let guard = SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fast_io::confinement::install_daemon_session(ModuleState {
        root: Some(module.to_path_buf()),
        chrooted: false,
        selected: true,
        insecure_links: ModuleInsecureLinks::from_module_config(false),
    });
    guard
}

fn read_all(mut file: fs::File) -> String {
    let mut contents = String::new();
    file.read_to_string(&mut contents).expect("read");
    contents
}

/// THE PIN. A trusted-owned symlink planted inside the module points at a file
/// outside it. The walk follows the link - that is correct and deliberate - and
/// then the module root must refuse the resolved target, so the secret never
/// becomes filter-rule text the peer can read back.
#[test]
fn a_trusted_symlink_leaving_the_module_is_refused() {
    let fixture = fixture();
    let planted = fixture.module.join("backup/sub/evil");
    symlink(&fixture.secret, &planted).expect("plant the symlink");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_open_read_confined(&planted)
        .expect_err("a confined open must not resolve out of the module");

    assert_eq!(
        error.raw_os_error(),
        Some(libc::ELOOP),
        "the refusal must be ELOOP: callers treat EXDEV as cross-device and \
         fall back to copy+remove, which would launder it"
    );
}

/// The plant is real at the moment of the run, and it is trusted. Without this
/// the pin above would also pass if the symlink had simply failed to appear, or
/// if it were refused on OWNERSHIP - the arm that is not under test here.
#[test]
fn the_plant_is_present_and_trusted_owned() {
    let fixture = fixture();
    let planted = fixture.module.join("backup/sub/evil");
    symlink(&fixture.secret, &planted).expect("plant the symlink");

    let meta = fs::symlink_metadata(&planted).expect("the plant must exist");
    assert!(meta.file_type().is_symlink(), "the plant must be a symlink");
    assert!(
        fast_io::symlink_owner_is_trusted(std::os::unix::fs::MetadataExt::uid(&meta)),
        "the plant must be TRUSTED-owned, or the refusal proves nothing about \
         confinement - it would only be the ownership arm firing"
    );

    // The target really does hold the secret, so a leak would be observable.
    assert_eq!(
        read_all(fs::File::open(&planted).expect("plain open follows the link")),
        "SECRET-MARKER"
    );
}

/// NEGATIVE CONTROL for over-refusal. A trusted symlink whose target stays
/// INSIDE the module is still followed. Without this the pin would be satisfied
/// by refusing every symlink, which is a different - and wrong - resolver.
#[test]
fn a_trusted_symlink_staying_inside_the_module_is_followed() {
    let fixture = fixture();
    let inside = fixture.module.join("data");
    fs::write(&inside, "IN-MODULE").expect("write in-module target");
    let link = fixture.module.join("backup/sub/benign");
    symlink(&inside, &link).expect("plant the in-module symlink");

    let _session = serve_module(&fixture.module);
    let file = fast_io::operator_open_read_confined(&link)
        .expect("an in-module target must still be followed");

    assert_eq!(read_all(file), "IN-MODULE");
}

/// NON-VACUITY companion. With no symlink in play a confined open is an
/// ordinary resolution. Without this, every refusal above would also hold if
/// the confined walk simply failed for all inputs.
#[test]
fn a_plain_path_inside_the_module_opens() {
    let fixture = fixture();
    let plain = fixture.module.join("backup/sub/plain");
    fs::write(&plain, "PLAIN").expect("write");

    let _session = serve_module(&fixture.module);
    let file = fast_io::operator_open_read_confined(&plain).expect("plain resolution");

    assert_eq!(read_all(file), "PLAIN");
}

/// THE WRITE-SIDE PIN. The same rule on the create-and-truncate entry point
/// the `--inplace --backup-dir` pre-image copy uses. A read-side leak returns
/// out-of-module TEXT to the peer; this one WRITES an in-module file's contents
/// to a path outside the module, so both entry points have to carry the check.
///
/// upstream: `rsync-3.5.2/backup.c:443-449` `make_backup()` and
/// `generator.c:2281-2301` - `operator_path_resolve = 1` around the backup and
/// around the in-place copy that bypasses it.
#[test]
fn a_confined_create_leaving_the_module_is_refused() {
    let fixture = fixture();
    let planted = fixture.module.join("backup/sub/evil");
    symlink(&fixture.secret, &planted).expect("plant the symlink");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_open_write_create_confined(&planted, 0o600)
        .expect_err("a confined create must not resolve out of the module");

    assert_eq!(
        error.raw_os_error(),
        Some(libc::ELOOP),
        "the refusal must be ELOOP, as on the read side"
    );
    assert_eq!(
        fs::read_to_string(&fixture.secret).expect("the outside file survives"),
        "SECRET-MARKER",
        "a refused create must not have truncated the outside file: O_TRUNC \
         does its damage at open time, so a refusal that happened after the \
         open would leave nothing to read back"
    );
}

/// NEGATIVE CONTROL for the write side. A trusted symlink whose target stays
/// inside the module is still followed and written through - the ordinary
/// operator layout the walk exists to keep working. Without this, "refuse every
/// symlink at the backup leaf" would satisfy the pin above.
#[test]
fn a_confined_create_staying_inside_the_module_is_followed() {
    let fixture = fixture();
    let inside = fixture.module.join("data");
    fs::write(&inside, "IN-MODULE").expect("write in-module target");
    let link = fixture.module.join("backup/sub/benign");
    symlink(&inside, &link).expect("plant the in-module symlink");

    let _session = serve_module(&fixture.module);
    let mut file = fast_io::operator_open_write_create_confined(&link, 0o600)
        .expect("an in-module target must still be written through");
    std::io::Write::write_all(&mut file, b"REWRITTEN").expect("write");
    drop(file);

    assert_eq!(
        fs::read_to_string(&inside).expect("read the in-module target"),
        "REWRITTEN"
    );
}

/// The other half of upstream's rule: the confinement applies to CONFINED opens
/// only. `--log-file`, the `--*-from` family and the daemon's lock and motd
/// files may legitimately live outside the tree, so the ANCILLARY entry point
/// must still reach the same target the confined one refused.
///
/// Pinned because a blanket confinement would satisfy every assertion above
/// while creating a new divergence in the opposite direction.
///
/// upstream: `rsync-3.5.2/syscall.c:282-290` - "other opens (--log-file,
/// --*-from, lock/motd) may legitimately live elsewhere".
#[test]
fn an_ancillary_open_may_still_leave_the_module() {
    let fixture = fixture();
    let planted = fixture.module.join("backup/sub/evil");
    symlink(&fixture.secret, &planted).expect("plant the symlink");

    let _session = serve_module(&fixture.module);
    let file = fast_io::operator_open_read(&planted)
        .expect("an ancillary path is not bound to the module root");

    assert_eq!(read_all(file), "SECRET-MARKER");
}

/// With no confinement root there is nothing to be outside of, so a confined
/// open behaves exactly like an unconfined one. This is the plain local client:
/// upstream's `confinement_root()` returns `confine_root`, which is unset.
///
/// upstream: `rsync-3.5.2/syscall.c:145-171` `confinement_root()`.
#[test]
fn without_a_confinement_root_a_confined_open_still_follows() {
    let fixture = fixture();
    let planted = fixture.module.join("backup/sub/evil");
    symlink(&fixture.secret, &planted).expect("plant the symlink");

    let _guard = SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(false),
        None,
    );
    let file = fast_io::operator_open_read_confined(&planted)
        .expect("no root means nothing is outside it");

    assert_eq!(read_all(file), "SECRET-MARKER");
}

/// THE RENAME-SIDE PIN, at the shape a `--backup-dir` actually has: the escape
/// is a trusted-owned DIRECTORY symlink standing where the operator named the
/// backup area, not a symlink at the backup leaf. `renameat` never follows a
/// leaf symlink - it replaces the name - so a leaf plant cannot express this
/// escape at all, and only the parent walk can refuse it.
///
/// A refused rename must also leave the source in place: the rename MOVES the
/// inode, so a refusal that fired after the syscall would leave nothing behind
/// to read back.
///
/// upstream: `rsync-3.5.2/backup.c:443-449` `make_backup()` -
/// `operator_path_resolve = 1` around the whole backup; `syscall.c:2030`
/// `do_rename_at()` walks each side with `owner_walk_parent()` while it is set.
#[test]
fn a_confined_rename_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let pre_image = fixture.module.join("payload");
    fs::write(&pre_image, "PRE-IMAGE-IN-MODULE").expect("seed the in-module file");
    let outside_dir = fixture.secret.parent().expect("outside dir").to_path_buf();
    let backup_dir = fixture.module.join("backup/out");
    symlink(&outside_dir, &backup_dir).expect("plant the out-of-module dir symlink");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_rename_confined(&pre_image, &backup_dir.join("payload"), true)
        .expect_err("a confined rename must not land outside the module");

    assert_eq!(
        error.raw_os_error(),
        Some(libc::ELOOP),
        "the refusal must be ELOOP: callers treat EXDEV as cross-device and \
         fall back to copy+remove, which would launder it"
    );
    assert_eq!(
        fs::read_to_string(&pre_image).expect("the in-module file must survive"),
        "PRE-IMAGE-IN-MODULE",
        "a refused rename must not have moved the source"
    );
    assert!(
        !outside_dir.join("payload").exists(),
        "nothing may have been deposited outside the module"
    );
}

/// The LINK tier of the same backup. It runs BEFORE the rename
/// (`link_or_rename()` with `prefer_rename = 0`), so confining only the rename
/// leaves the escape open wherever the link succeeds - which is the ordinary
/// same-filesystem case.
///
/// upstream: `rsync-3.5.2/backup.c:226-247` `link_or_rename()`;
/// `syscall.c:1100` `do_link_at()` under `operator_path_resolve`.
#[test]
fn a_confined_link_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let pre_image = fixture.module.join("payload");
    fs::write(&pre_image, "PRE-IMAGE-IN-MODULE").expect("seed the in-module file");
    let outside_dir = fixture.secret.parent().expect("outside dir").to_path_buf();
    let backup_dir = fixture.module.join("backup/out");
    symlink(&outside_dir, &backup_dir).expect("plant the out-of-module dir symlink");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_link_confined(&pre_image, &backup_dir.join("payload"))
        .expect_err("a confined link must not land outside the module");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(
        !outside_dir.join("payload").exists(),
        "no second name for the in-module inode may exist outside the module"
    );
}

/// NEGATIVE CONTROL for the rename side. A trusted directory symlink whose
/// target stays INSIDE the module is still followed and renamed through - the
/// ordinary operator layout the walk exists to keep working. Without this,
/// "refuse a rename through any symlinked parent" would satisfy both pins
/// above while breaking a legitimate `--backup-dir`.
#[test]
fn a_confined_rename_through_a_symlinked_dir_staying_inside_the_module_is_followed() {
    let fixture = fixture();
    let pre_image = fixture.module.join("payload");
    fs::write(&pre_image, "PRE-IMAGE-IN-MODULE").expect("seed the in-module file");
    let real_backup = fixture.module.join("realbak");
    fs::create_dir(&real_backup).expect("mkdir the real backup dir");
    let backup_dir = fixture.module.join("backup/in");
    symlink(&real_backup, &backup_dir).expect("plant the in-module dir symlink");

    let _session = serve_module(&fixture.module);
    fast_io::operator_rename_confined(&pre_image, &backup_dir.join("payload"), true)
        .expect("an in-module landing site must still be renamed through");

    assert_eq!(
        fs::read_to_string(real_backup.join("payload")).expect("the backup exists"),
        "PRE-IMAGE-IN-MODULE"
    );
    assert!(
        fs::symlink_metadata(&backup_dir)
            .expect("the plant survives")
            .file_type()
            .is_symlink(),
        "following the link must not have replaced it"
    );
}

/// The reason the parent walk judges `<resolved parent>/<leaf>` and not the
/// parent alone. An ABSOLUTE walk is allowed to pass through the root's own
/// ancestors on the way down - they are not-yet-arrived rather than diverged -
/// so a backup directory resolving to the module root's PARENT reads as
/// "inside" to a parent-only test while the file it deposits plainly is not.
///
/// This is the cell that fails if the leaf half of the check is dropped.
///
/// upstream: `rsync-3.5.2/syscall.c:796-804` `owner_walk_parent()` - the
/// `snprintf(leafabs, "%s/%s", pabs, *bname)` before
/// `abspath_outside_confinement()`; `syscall.c:284-289` - the ancestor arm that
/// makes the parent-only answer permissive.
#[test]
fn a_confined_rename_into_the_roots_own_ancestor_is_refused() {
    let fixture = fixture();
    let pre_image = fixture.module.join("payload");
    fs::write(&pre_image, "PRE-IMAGE-IN-MODULE").expect("seed the in-module file");
    let above = fixture
        .module
        .parent()
        .expect("the module root has a parent")
        .to_path_buf();
    let backup_dir = fixture.module.join("backup/up");
    symlink(&above, &backup_dir).expect("plant a symlink to the module root's parent");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_rename_confined(&pre_image, &backup_dir.join("escaped"), true)
        .expect_err("the module root's parent is not inside the module root");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(
        !above.join("escaped").exists(),
        "the ancestor directory must not have received the in-module file"
    );
}

/// The other half of upstream's rule for the rename side: an ANCILLARY operator
/// rename is not bound to the root. Pinned so a blanket confinement inside the
/// shared parent walk - which would satisfy every refusal above - is visible as
/// the new divergence it would be.
///
/// upstream: `rsync-3.5.2/syscall.c:282-290`; `syscall.c:2101` - `do_rename_at`
/// takes the ownership walk only while `operator_path_resolve` is set.
#[test]
fn an_ancillary_rename_may_still_leave_the_module() {
    let fixture = fixture();
    let pre_image = fixture.module.join("payload");
    fs::write(&pre_image, "PRE-IMAGE-IN-MODULE").expect("seed the in-module file");
    let outside_dir = fixture.secret.parent().expect("outside dir").to_path_buf();
    let backup_dir = fixture.module.join("backup/out");
    symlink(&outside_dir, &backup_dir).expect("plant the out-of-module dir symlink");

    let _session = serve_module(&fixture.module);
    fast_io::operator_rename(&pre_image, &backup_dir.join("payload"), true)
        .expect("an ancillary rename is not bound to the module root");

    assert_eq!(
        fs::read_to_string(outside_dir.join("payload")).expect("the ancillary rename landed"),
        "PRE-IMAGE-IN-MODULE"
    );
}

/// Plants the `--backup-dir` escape shape - a trusted-owned directory symlink
/// inside the module pointing out of it - and hands back both ends.
fn plant_out_of_module_backup_dir(fixture: &Fixture) -> (PathBuf, PathBuf) {
    let outside_dir = fixture.secret.parent().expect("outside dir").to_path_buf();
    let backup_dir = fixture.module.join("backup/out");
    symlink(&outside_dir, &backup_dir).expect("plant the out-of-module dir symlink");
    (backup_dir, outside_dir)
}

/// The in-place backup's `O_EXCL` create through an out-of-module
/// `--backup-dir`. The walk follows the interior symlink and the module root
/// refuses the landing site, so no file appears outside the module. The unlink
/// that precedes it is pinned by
/// `a_confined_unlink_through_a_symlinked_dir_leaving_the_module_is_refused`.
///
/// upstream: `rsync-3.5.2/generator.c:2391` `do_open_at(backupptr,
/// O_WRONLY|O_CREAT|O_TRUNC|O_EXCL, 0600)`, inside the `operator_path_resolve =
/// 1` window the in-place backup opens because it bypasses `make_backup()`.
#[test]
fn a_confined_exclusive_create_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let (backup_dir, outside_dir) = plant_out_of_module_backup_dir(&fixture);

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_open_create_new_confined(&backup_dir.join("payload"), 0o600)
        .expect_err("a confined exclusive create must not resolve out of the module");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(
        !outside_dir.join("payload").exists(),
        "a refused create must not have left a file outside the module"
    );
}

/// The exclusive create opens the leaf with `O_NOFOLLOW` even when the name
/// appears between the walk's stat and the open: a symlink there is never
/// written through, and an existing name is `EEXIST`, not truncated.
#[test]
fn a_confined_exclusive_create_never_writes_through_an_existing_leaf() {
    let fixture = fixture();
    let leaf = fixture.module.join("backup/sub/existing");
    fs::write(&leaf, "KEEP").expect("seed the existing leaf");

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_open_create_new_confined(&leaf, 0o600)
        .expect_err("an exclusive create over an existing name must fail");

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_to_string(&leaf).expect("read the leaf"), "KEEP");
}

/// THE MKDIR-SIDE PIN. The `--backup-dir` PARENT CHAIN is built before any
/// backup tier runs, so it is the first thing an out-of-module backup area
/// reaches - and creating the subtree is already an escape, whatever the tiers
/// decide afterwards.
///
/// upstream: `rsync-3.5.2/backup.c:128` `do_mkdir_at(backup_dir_buf,
/// ACCESSPERMS)` inside `make_backup()`'s `operator_path_resolve = 1` window
/// (backup.c:437-449); `syscall.c:2221` `do_mkdir_at()` walks the parent with
/// `owner_walk_parent()` while it is set.
#[test]
fn a_confined_mkdir_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let (backup_dir, outside_dir) = plant_out_of_module_backup_dir(&fixture);

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_create_dir_all_confined(&backup_dir.join("sub/deep"), 0o777)
        .expect_err("a confined mkdir must not build a subtree outside the module");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(
        !outside_dir.join("sub").exists(),
        "no part of the backup subtree may have been created outside the module"
    );
}

/// NON-VACUITY companion for the mkdir pin: the ANCILLARY spelling on the same
/// fixture really does build the subtree outside the module, so the refusal
/// above is the confinement firing rather than a walk that fails for every
/// input.
#[test]
fn an_ancillary_mkdir_may_still_leave_the_module() {
    let fixture = fixture();
    let (backup_dir, outside_dir) = plant_out_of_module_backup_dir(&fixture);

    let _session = serve_module(&fixture.module);
    fast_io::operator_create_dir_all(&backup_dir.join("sub/deep"), 0o777)
        .expect("an ancillary mkdir is not bound to the module root");

    assert!(
        outside_dir.join("sub/deep").is_dir(),
        "the fixture must be able to create the subtree at all"
    );
}

/// NEGATIVE CONTROL for the mkdir side: an in-module subtree is still created.
/// Without this, "refuse every confined mkdir" would satisfy the pin above
/// while breaking every legitimate `--backup-dir`.
#[test]
fn a_confined_mkdir_inside_the_module_still_creates_the_subtree() {
    let fixture = fixture();

    let _session = serve_module(&fixture.module);
    fast_io::operator_create_dir_all_confined(&fixture.module.join("bak/a/b"), 0o777)
        .expect("an in-module subtree must still be created");

    assert!(fixture.module.join("bak/a/b").is_dir());
}

/// A path ending in `..` names a directory that already exists, so creating
/// it succeeds without making anything: this is `--backup-dir=..`.
///
/// upstream: `rsync-3.5.2/syscall.c:779` `owner_walk_parent()` hands
/// `mkdirat()` the `..` after the last slash, and `util1.c:244-246`
/// `make_path()` accepts the resulting `EEXIST` for a directory.
#[test]
fn a_confined_mkdir_of_a_dot_dot_path_inside_the_module_is_accepted() {
    let fixture = fixture();

    let _session = serve_module(&fixture.module);
    fast_io::operator_create_dir_all_confined(&fixture.module.join("backup/sub/.."), 0o777)
        .expect("a `..` that stays inside the module names an existing directory");
}

/// The same spelling is judged where the `..` really lands, so it cannot be
/// used to step above the module.
#[test]
fn a_confined_mkdir_of_a_dot_dot_path_leaving_the_module_is_refused() {
    let fixture = fixture();

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_create_dir_all_confined(&fixture.module.join(".."), 0o777)
        .expect_err("a `..` above the module root must be refused");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
}

/// A missing directory followed by `..` is made and then reported as
/// existing, which fails the whole path.
///
/// upstream: `rsync-3.5.2/util1.c:280-281` `make_path()` - after it has made
/// an ancestor, the `EEXIST` of the trailing `..` is an error. Measured against
/// rsync 3.5.2 with `--backup-dir=x/..`: `x` is created and the run exits 11.
#[test]
fn a_confined_mkdir_of_a_dot_dot_below_a_missing_directory_fails_after_making_it() {
    let fixture = fixture();

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_create_dir_all_confined(&fixture.module.join("new/.."), 0o777)
        .expect_err("the trailing `..` of a freshly made directory is EEXIST");

    assert_eq!(error.raw_os_error(), Some(libc::EEXIST));
    assert!(fixture.module.join("new").is_dir());
}

/// THE SYMLINK-SIDE PIN, the backup ladder's SYMLINK tier. `symlinkat` never
/// follows its own leaf - an occupied name is `EEXIST` - so the whole exposure
/// is the PARENT chain, which is what the walk resolves.
///
/// upstream: `rsync-3.5.2/backup.c:377` `do_symlink_at(sl, buf)` inside
/// `make_backup()`'s `operator_path_resolve = 1` window; `syscall.c:919`
/// `do_symlink_at()` walks the parent while it is set.
#[test]
fn a_confined_symlink_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let (backup_dir, outside_dir) = plant_out_of_module_backup_dir(&fixture);

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_symlink_confined(
        Path::new("pre-image-target"),
        &backup_dir.join("link~"),
    )
    .expect_err("a confined symlink must not be created outside the module");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(
        fs::symlink_metadata(outside_dir.join("link~")).is_err(),
        "no link may have been created outside the module"
    );
}

/// NEGATIVE CONTROL for the symlink side: an in-module backup link is still
/// created, with its target recorded verbatim as `symlinkat(2)` does.
#[test]
fn a_confined_symlink_inside_the_module_is_still_created() {
    let fixture = fixture();

    let _session = serve_module(&fixture.module);
    let link = fixture.module.join("backup/sub/link~");
    fast_io::operator_symlink_confined(Path::new("old_target"), &link)
        .expect("an in-module backup link must still be created");

    assert_eq!(
        fs::read_link(&link).expect("read the recreated link"),
        Path::new("old_target")
    );
}

/// THE UNLINK-SIDE PIN. Clearing a non-directory obstruction from the
/// `--backup-dir` chain is an unlink whose target the attacker chose, and the
/// confined `lstat` that decided it does not protect the unlink itself: the
/// component can be flipped in between. Both take the walk for that reason.
///
/// upstream: `rsync-3.5.2/backup.c:65-80` `validate_backup_dir()` -
/// `do_lstat_at()`, then `delete_item(..., DEL_FOR_BACKUP | DEL_RECURSE)`;
/// `syscall.c:812` `do_unlink_at()` under `operator_path_resolve`.
#[test]
fn a_confined_unlink_through_a_symlinked_dir_leaving_the_module_is_refused() {
    let fixture = fixture();
    let (backup_dir, _outside_dir) = plant_out_of_module_backup_dir(&fixture);

    let _session = serve_module(&fixture.module);
    let error = fast_io::operator_remove_file_confined(&backup_dir.join("secret"))
        .expect_err("a confined unlink must not reach outside the module");

    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert_eq!(
        fs::read_to_string(&fixture.secret).expect("the outside file survives"),
        "SECRET-MARKER",
        "a refused unlink must not have deleted the out-of-module file"
    );
}

/// NEGATIVE CONTROL for the unlink side: an in-module obstruction is still
/// cleared, which is what lets the chain recreate the element as a directory.
#[test]
fn a_confined_unlink_inside_the_module_still_clears_the_obstruction() {
    let fixture = fixture();
    let obstruction = fixture.module.join("backup/sub/obstruction");
    fs::write(&obstruction, "NOT-A-DIRECTORY").expect("plant the obstruction");

    let _session = serve_module(&fixture.module);
    fast_io::operator_remove_file_confined(&obstruction)
        .expect("an in-module obstruction must still be cleared");

    assert!(fs::symlink_metadata(&obstruction).is_err());
}
