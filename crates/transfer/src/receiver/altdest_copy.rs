//! Materialises an alternate-basis file (`--copy-dest`, `--compare-dest`,
//! `--link-dest`) under its destination name.
//!
//! A copy is written to a temp file, given its attributes and only then
//! renamed into place, so the final name never shows partial data or a mode
//! wider than the target. Under `--inplace` the destination is unlinked and
//! re-created exclusively instead. Every destination-side name resolves
//! beneath the receiver sandbox, so a parent swapped for a symlink cannot
//! redirect the write, the link or the rename.
//!
//! # Upstream Reference
//!
//! - `generator.c:1020-1060` `copy_altdest_file()`
//! - `util1.c:352-381` `unlink_and_reopen()`, `util1.c:529-657` `copy_file()`
//! - `rsync.c:935-1001` `finish_transfer()`
//! - `hlink.c:489-503` `hard_link_one()`

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use logging::info_log;

/// Destination-side settings an alternate-basis copy or link resolves under.
pub(super) struct AltDestTarget<'a> {
    /// The receiver's destination root.
    pub(super) dest_dir: &'a Path,
    /// The sandbox anchored on `dest_dir`, when one is plumbed.
    #[cfg(unix)]
    pub(super) sandbox: Option<&'a fast_io::DirSandbox>,
    /// `--temp-dir`, when given.
    pub(super) temp_dir: Option<&'a Path>,
    /// `--inplace`: write the destination name directly.
    pub(super) inplace: bool,
    /// `--fsync`: sync the copied data before it is put in place.
    pub(super) fsync: bool,
    /// `-X`: copy the basis xattrs through the held descriptors.
    #[cfg(unix)]
    pub(super) xattrs: Option<XattrCopy<'a>>,
    /// Renders a path the way upstream's `full_fname()` does.
    pub(super) full_fname: &'a dyn Fn(&Path) -> String,
}

/// How `-X` screens the names copied from the basis.
#[cfg(unix)]
pub(super) struct XattrCopy<'a> {
    /// The `x`-modifier filter rules, when any were given.
    pub(super) filter: Option<&'a dyn Fn(&str) -> bool>,
    /// The receiver's super-user state, which picks the namespace screen.
    pub(super) am_root: protocol::AmRoot,
}

/// `FERROR_XFER` lines the generator reports: what failed and its errno.
pub(super) type XferErrors = Vec<(String, io::Error)>;

/// Where a copy is written.
enum CopyTo {
    /// A temp file already created for the copy.
    Temp(fs::File),
    /// The destination name itself, re-created with `mode` (`--inplace`).
    InPlace(u32),
}

/// Hard-links `ref_path` under `relative`. Returns `false` when the link
/// fails, so the caller copies instead (upstream `goto try_a_copy`).
///
/// Both ends resolve as 3.5.2 resolves them for this role (see
/// `fast_io::link_dest_arm`); the leaf is never followed, so a symlink planted
/// at the name after the absence check fails the link with `EEXIST` and the
/// caller copies instead.
///
/// upstream: generator.c:1454-1455 - `hard_link_one(file, fname, cmpbuf, 1)`,
/// a terse `FINFO` notice under `INFO_GTE(NAME, 1)` on failure.
pub(super) fn link_reference(target: &AltDestTarget<'_>, ref_path: &Path, relative: &Path) -> bool {
    let dest_path = target.dest_dir.join(relative);
    #[cfg(unix)]
    let linked = fast_io::link_dest_via_sandbox_or_fallback(
        target.sandbox,
        ref_path,
        target.dest_dir,
        relative,
        &dest_path,
    );
    #[cfg(not(unix))]
    let linked = fast_io::hard_link(ref_path, &dest_path);
    match linked {
        Ok(()) => true,
        Err(error) => {
            // upstream: hlink.c:500-501
            info_log!(
                Name,
                1,
                "link {} => {} failed: {}",
                (target.full_fname)(&dest_path),
                fast_io::plain_path(ref_path).display(),
                logging::upstream_errno_text(&error)
            );
            false
        }
    }
}

/// Copies `ref_path` to `relative` and gives it the source entry's
/// attributes. Returns `true` when the file is in place.
///
/// `apply_attrs` runs on the written file before it gets its final name (and
/// again on the final name if a cross-filesystem rename had to copy it).
/// `FERROR_XFER` diagnostics, the attribute step's included, land in `errors`
/// in the order upstream prints them; a failed copy also prints the
/// `INFO_GTE(COPY, 1)` notice, and the caller then requests a transfer.
///
/// upstream: generator.c:1020-1060 `copy_altdest_file()`
pub(super) fn copy_reference(
    target: &AltDestTarget<'_>,
    ref_path: &Path,
    relative: &Path,
    mode: u32,
    apply_attrs: &mut dyn FnMut(&Path, &mut XferErrors),
    errors: &mut XferErrors,
) -> bool {
    let dest_path = target.dest_dir.join(relative);
    let (copy_to, output) = if target.inplace {
        (dest_path.clone(), CopyTo::InPlace(mode))
    } else {
        // upstream: generator.c:1029 - open_tmpfile() before the source opens
        match create_temp(target, &dest_path) {
            Ok((file, temp)) => (temp, CopyTo::Temp(file)),
            Err(error) => {
                let name = crate::temp_guard::attempted_temp_path(&error).unwrap_or(&dest_path);
                // upstream: receiver.c:487
                errors.push((
                    format!("mkstemp {} failed", (target.full_fname)(name)),
                    error,
                ));
                return false;
            }
        }
    };
    if let Err(error) = copy_file(target, ref_path, &copy_to, output, errors) {
        // upstream: generator.c:1041-1050 - the notice, then unlink copy_to
        info_log!(
            Copy,
            1,
            "copy_file {} => {}: {}",
            (target.full_fname)(ref_path),
            fast_io::plain_path(dest_relative(target, &copy_to)).display(),
            logging::upstream_errno_text(&error)
        );
        unlink_quietly(target, &copy_to);
        return false;
    }
    // upstream: rsync.c:965-999 - attributes before the rename
    apply_attrs(&copy_to, errors);
    if target.inplace {
        return true;
    }
    match rename_into_place(target, &copy_to, &dest_path) {
        Ok(copied) => {
            if copied {
                apply_attrs(&dest_path, errors);
            }
            true
        }
        Err(error) => {
            // upstream: rsync.c:1000-1005
            errors.push((
                format!(
                    "rename {} -> \"{}\"",
                    (target.full_fname)(&copy_to),
                    relative.display()
                ),
                error,
            ));
            unlink_quietly(target, &copy_to);
            false
        }
    }
}

/// Copies the basis contents (and, under `-X`, its xattrs) into `copy_to`.
///
/// upstream: util1.c:529-657 `copy_file()`
fn copy_file(
    target: &AltDestTarget<'_>,
    source_path: &Path,
    copy_to: &Path,
    output: CopyTo,
    errors: &mut XferErrors,
) -> io::Result<()> {
    let source = open_source(source_path).inspect_err(|error| {
        // upstream: util1.c:550-553
        errors.push((
            format!("open {}", (target.full_fname)(source_path)),
            duplicate(error),
        ));
    })?;
    let output = match output {
        CopyTo::Temp(file) => file,
        CopyTo::InPlace(mode) => unlink_and_reopen(target, copy_to, mode, errors)?,
    };
    let length = source.metadata()?.len();
    // copy_file_range(2) lets the kernel share extents (reflink) where the
    // filesystem supports it, with a read/write fallback elsewhere.
    fast_io::copy_file_range::copy_file_contents(&source, &output, length)?;
    if target.fsync {
        output.sync_all()?;
    }
    #[cfg(unix)]
    if let Some(xattrs) = &target.xattrs {
        // upstream: util1.c:630-636 - the return value is not checked
        if let Err(failure) =
            metadata::copy_xattrs_at(&source, &output, xattrs.filter, xattrs.am_root)
        {
            errors.push(xattr_failure(target, source_path, copy_to, failure));
        }
    }
    Ok(())
}

/// Removes the destination and creates it again exclusively, with no follow
/// on its leaf, for an `--inplace` copy.
///
/// upstream: util1.c:352-381 `unlink_and_reopen()`
fn unlink_and_reopen(
    target: &AltDestTarget<'_>,
    dest: &Path,
    mode: u32,
    errors: &mut XferErrors,
) -> io::Result<fs::File> {
    match unlink(target, dest) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            errors.push((
                format!("unlink {}", (target.full_fname)(dest)),
                duplicate(&error),
            ));
            return Err(error);
        }
        _ => {}
    }
    // upstream: util1.c:363-367 - S_IWUSR under -X, masked to INITACCESSPERMS
    #[cfg(unix)]
    let mode = (if target.xattrs.is_some() {
        mode | 0o200
    } else {
        mode
    }) & 0o700;
    create_exclusive(target, dest, mode).inspect_err(|error| {
        errors.push((
            format!("open {}", (target.full_fname)(dest)),
            duplicate(error),
        ));
    })
}

/// Renders a failed `-X` copy as upstream's diagnostic.
///
/// upstream: xattrs.c:173-175 (list), :208-210 (read), :394-396 (set)
#[cfg(unix)]
fn xattr_failure(
    target: &AltDestTarget<'_>,
    source: &Path,
    copy_to: &Path,
    failure: metadata::CopyXattrsError,
) -> (String, io::Error) {
    let full = target.full_fname;
    match failure {
        metadata::CopyXattrsError::List(error) => (
            format!("get_xattr_names: llistxattr({},1024) failed", full(source)),
            error,
        ),
        metadata::CopyXattrsError::Read {
            name,
            source: error,
        } => (
            format!(
                "get_xattr_data: lgetxattr({},\"{}\",0) failed",
                full(source),
                String::from_utf8_lossy(&name)
            ),
            error,
        ),
        metadata::CopyXattrsError::Set {
            name,
            source: error,
        } => (
            format!(
                "copy_xattrs: fsetxattr({},\"{}\") failed",
                full(copy_to),
                String::from_utf8_lossy(&name)
            ),
            error,
        ),
    }
}

/// `path` relative to the destination root, as upstream names files from it
/// as its working directory; unchanged when it lies outside.
fn dest_relative<'p>(target: &AltDestTarget<'_>, path: &'p Path) -> &'p Path {
    path.strip_prefix(target.dest_dir).unwrap_or(path)
}

/// A copy of `error` for a diagnostic, keeping its errno.
pub(super) fn duplicate(error: &io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}

/// Removes a failed copy's output, as upstream's cleanup does without a
/// diagnostic.
fn unlink_quietly(target: &AltDestTarget<'_>, path: &Path) {
    let _ = unlink(target, path);
}

/// Opens the basis with no follow on its leaf.
///
/// upstream: util1.c:518 - `do_open_nofollow(source, O_RDONLY)`
fn open_source(path: &Path) -> io::Result<fs::File> {
    fast_io::open_basis_nofollow(path)
}

#[cfg(unix)]
fn create_temp(target: &AltDestTarget<'_>, dest: &Path) -> io::Result<(fs::File, PathBuf)> {
    crate::temp_guard::create_tmpfile(dest, target.temp_dir, target.sandbox, Some(target.dest_dir))
}

#[cfg(not(unix))]
fn create_temp(target: &AltDestTarget<'_>, dest: &Path) -> io::Result<(fs::File, PathBuf)> {
    crate::temp_guard::create_tmpfile(dest, target.temp_dir)
}

/// Unlinks `path` beneath the sandbox when it lies in the destination, and
/// through the ownership walk otherwise (an absolute `--temp-dir`).
#[cfg(unix)]
fn unlink(target: &AltDestTarget<'_>, path: &Path) -> io::Result<()> {
    match path.strip_prefix(target.dest_dir) {
        Ok(relative) => fast_io::unlink_via_sandbox_or_fallback(
            target.sandbox,
            target.dest_dir,
            relative,
            path,
            fast_io::UnlinkFlags::File,
        ),
        Err(_) => fast_io::ConfinedFallback::confined().unlink_at(path, fast_io::UnlinkFlags::File),
    }
}

#[cfg(not(unix))]
fn unlink(_target: &AltDestTarget<'_>, path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

/// Creates the in-place destination with its parent resolved beneath the
/// destination, so a parent swapped for a symlink is refused.
///
/// upstream: util1.c:374 - `do_open_at(dest, O_WRONLY | O_CREAT | O_TRUNC | O_EXCL, mode)`
/// through the strict transfer-path resolver (syscall.c `secure_relative_open`).
#[cfg(unix)]
fn create_exclusive(target: &AltDestTarget<'_>, dest: &Path, mode: u32) -> io::Result<fs::File> {
    fast_io::create_new_via_sandbox_or_fallback(
        target.sandbox,
        target.dest_dir,
        dest_relative(target, dest),
        dest,
        mode,
    )
}

#[cfg(not(unix))]
fn create_exclusive(_target: &AltDestTarget<'_>, dest: &Path, _mode: u32) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
}

/// Renames the finished temp over the destination, returning `true` when a
/// cross-filesystem rename copied it instead.
///
/// upstream: rsync.c:999 `robust_rename()`
#[cfg(unix)]
fn rename_into_place(target: &AltDestTarget<'_>, temp: &Path, dest: &Path) -> io::Result<bool> {
    let anchor = crate::robust_rename::CommitAnchor {
        sandbox: target.sandbox,
        root: target.dest_dir,
        fsync: target.fsync,
    };
    crate::robust_rename::finish_rename(anchor, temp, dest, None, |old, new| {
        fast_io::renameat_via_sandbox_or_fallback(
            target.sandbox,
            target.dest_dir,
            dest_relative(target, old),
            old,
            target.dest_dir,
            dest_relative(target, new),
            new,
            true,
        )
    })
}

#[cfg(windows)]
fn rename_into_place(_target: &AltDestTarget<'_>, temp: &Path, dest: &Path) -> io::Result<bool> {
    crate::temp_guard::commit_rename_no_follow(temp, dest)
}

#[cfg(not(any(unix, windows)))]
fn rename_into_place(_target: &AltDestTarget<'_>, temp: &Path, dest: &Path) -> io::Result<bool> {
    fs::rename(temp, dest).map(|()| false)
}

/// A target with no sandbox, temp dir or `-X`, naming files by display path.
#[cfg(all(test, unix))]
pub(super) fn plain_target(dest_dir: &Path) -> AltDestTarget<'_> {
    fn display(path: &Path) -> String {
        path.display().to_string()
    }
    AltDestTarget {
        dest_dir,
        #[cfg(unix)]
        sandbox: None,
        temp_dir: None,
        inplace: false,
        fsync: false,
        #[cfg(unix)]
        xattrs: None,
        full_fname: &display,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use super::{
        AltDestTarget, XattrCopy, copy_reference, create_exclusive, link_reference, plain_target,
        rename_into_place,
    };

    struct Fixture {
        basis: PathBuf,
        dest: PathBuf,
        outside: PathBuf,
        sandbox: fast_io::DirSandbox,
        _pin: PinGuard,
        _temp: tempfile::TempDir,
    }

    /// Clears the process-wide destination pin when a test ends.
    struct PinGuard;

    impl Drop for PinGuard {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }

    /// A basis file `ref/f`, an empty destination pinned and anchored the way
    /// the receiver's setup pins it (setup/context.rs), and an `outside`
    /// directory an attacker would like the receiver to write into.
    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize");
        for dir in ["ref", "dest", "outside"] {
            fs::create_dir(root.join(dir)).expect("mkdir");
        }
        let basis = root.join("ref/f");
        fs::write(&basis, b"basis bytes").expect("write basis");
        fs::set_permissions(&basis, fs::Permissions::from_mode(0o600)).expect("chmod basis");
        let dest = root.join("dest");
        let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
        let pin = PinGuard;
        let sandbox = fast_io::DirSandbox::open_dest_anchor(&dest, Path::new("")).expect("sandbox");
        Fixture {
            basis,
            dest,
            outside: root.join("outside"),
            sandbox,
            _pin: pin,
            _temp: temp,
        }
    }

    fn sandboxed(fx: &Fixture, inplace: bool) -> AltDestTarget<'_> {
        AltDestTarget {
            sandbox: Some(&fx.sandbox),
            inplace,
            ..plain_target(&fx.dest)
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A destination parent swapped for a symlink to `outside` must not
    /// receive the temp file or the rename: the copy fails and `outside`
    /// stays empty.
    #[test]
    fn copy_through_swapped_parent_writes_nothing_outside() {
        let fx = fixture();
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        let mut errors = Vec::new();
        let done = copy_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("sub/f"),
            0o644,
            &mut |_, _| {},
            &mut errors,
        );
        assert!(!done, "the copy must not succeed through a swapped parent");
        assert!(
            entries(&fx.outside).is_empty(),
            "outside: {:?}",
            entries(&fx.outside)
        );
        assert!(
            errors.len() == 1 && errors[0].0.starts_with("mkstemp "),
            "the temp creation is refused: {errors:?}"
        );
    }

    /// A symlink planted at the link name after the absence check makes the
    /// link fail with EEXIST (no follow on the leaf), and the copy that
    /// follows replaces the symlink through a temp and a rename, leaving the
    /// symlink's target untouched.
    ///
    /// upstream: hlink.c:500-502 returns 0, generator.c:1457 `goto try_a_copy`,
    /// generator.c:1020-1060
    #[test]
    fn link_onto_planted_symlink_fails_eexist_then_copies_through_temp() {
        let fx = fixture();
        let victim = fx.outside.join("victim");
        fs::write(&victim, b"victim").expect("write victim");
        symlink(&victim, fx.dest.join("f")).expect("plant leaf symlink");
        let target = sandboxed(&fx, false);

        assert!(!link_reference(&target, &fx.basis, Path::new("f")));
        let leaf = fs::symlink_metadata(fx.dest.join("f")).expect("lstat leaf");
        assert!(
            leaf.file_type().is_symlink(),
            "the failed link leaves the name alone"
        );
        assert_eq!(fs::metadata(&fx.basis).expect("basis").nlink(), 1);

        let mut errors = Vec::new();
        assert!(copy_reference(
            &target,
            &fx.basis,
            Path::new("f"),
            0o600,
            &mut |_, _| {},
            &mut errors
        ));
        assert!(errors.is_empty(), "{errors:?}");
        let leaf = fs::symlink_metadata(fx.dest.join("f")).expect("lstat leaf");
        assert!(leaf.file_type().is_file(), "the copy replaced the symlink");
        assert_eq!(fs::read(fx.dest.join("f")).expect("read"), b"basis bytes");
        assert_eq!(fs::read(&victim).expect("victim"), b"victim");
        assert_eq!(
            fs::metadata(&fx.basis).expect("basis").nlink(),
            1,
            "copied, not linked"
        );
        assert_eq!(entries(&fx.dest), ["f"], "no temp file left behind");
    }

    /// A non-daemon receiver resolves both link ends through the ownership
    /// walk, so a destination parent swapped for a symlink this euid owns is
    /// followed and the link lands in `outside`, as 3.5.2 does (rc 0, nlink 2
    /// outside). This is less strict than refusing it, by mirroring.
    ///
    /// upstream: generator.c:1449-1455 `op = !am_daemon`;
    /// syscall.c:1569-1697 `owner_walk_parent()` on both sides.
    #[test]
    fn non_daemon_link_follows_a_self_owned_parent_symlink() {
        let fx = fixture();
        assert_eq!(fast_io::link_dest_arm(), fast_io::LinkDestArm::OwnerWalk);
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        assert!(link_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("sub/f")
        ));
        assert_eq!(
            fs::metadata(fx.outside.join("f")).expect("linked").nlink(),
            2
        );
    }

    /// A daemon receiver keeps the new name anchored beneath the module, so
    /// the same swap fails the link and nothing lands outside.
    ///
    /// upstream: generator.c:1446-1448 - a daemon keeps `do_link_at()`'s
    /// module-anchored `secure_relpath_active()` arm.
    #[test]
    fn daemon_link_refuses_a_swapped_parent() {
        let fx = fixture();
        fast_io::confinement::install_daemon_session(fast_io::confinement::ModuleState {
            root: Some(fx.dest.clone()),
            chrooted: false,
            selected: true,
            insecure_links: fast_io::confinement::ModuleInsecureLinks::from_module_config(false),
        });
        assert_eq!(
            fast_io::link_dest_arm(),
            fast_io::LinkDestArm::ModuleAnchored
        );
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        assert!(!link_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("sub/f")
        ));
        assert!(entries(&fx.outside).is_empty());
    }

    /// Gives the symlink `link` to `nobody` with `sudo -n chown -h`; false when
    /// the host grants no such privilege.
    fn chown_to_nobody(link: &Path) -> bool {
        std::process::Command::new("sudo")
            .args(["-n", "chown", "-h", "nobody"])
            .arg(link)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// A daemon resolves the new name's parent beneath the module and follows
    /// an in-module directory symlink whoever owns it, so a parent symlink
    /// owned by another user that stays inside the module still gets the
    /// link. The ownership walk would refuse that symlink.
    ///
    /// upstream: generator.c:1446-1448 - a daemon keeps `do_link_at()`'s
    /// module-anchored arm; syscall.c:1662-1676 `secure_relative_dirfd()`
    /// follows in-tree symlinks (:3822-3826), where `owner_walk_parent()`
    /// (:980) follows only uid 0 and euid symlinks.
    #[test]
    fn daemon_link_follows_a_foreign_parent_symlink_inside_the_module() {
        let fx = fixture();
        let module = fx.dest.parent().expect("module root").to_path_buf();
        fast_io::confinement::install_daemon_session(fast_io::confinement::ModuleState {
            root: Some(module),
            chrooted: false,
            selected: true,
            insecure_links: fast_io::confinement::ModuleInsecureLinks::from_module_config(false),
        });
        fs::create_dir(fx.dest.join("real")).expect("mkdir real");
        let link = fx.dest.join("sub");
        symlink("real", &link).expect("plant in-module parent symlink");
        if !chown_to_nobody(&link) {
            eprintln!(
                "SKIP daemon_link_follows_a_foreign_parent_symlink: sudo -n chown is not available"
            );
            return;
        }
        assert!(
            link_reference(&sandboxed(&fx, false), &fx.basis, Path::new("sub/f")),
            "the module-anchored link follows an in-module symlink of any owner"
        );
        assert_eq!(
            fs::metadata(fx.dest.join("real/f"))
                .expect("linked")
                .nlink(),
            2
        );
    }

    /// Under `--confine-root` the ownership walk judges where each parent
    /// lands, so a self-owned symlink that leaves the root is refused and the
    /// caller copies instead.
    ///
    /// upstream: syscall.c:1569-1697 - `owner_walk_parent()` then
    /// `check_abspath_leaf()` against the confinement root.
    #[test]
    fn non_daemon_link_under_confine_root_refuses_an_escaping_parent() {
        let fx = fixture();
        fast_io::confinement::install_local_session(
            fast_io::confinement::LocalInsecureLinks::from_local_flag(false),
            Some(fx.dest.clone()),
        );
        assert_eq!(fast_io::link_dest_arm(), fast_io::LinkDestArm::OwnerWalk);
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        assert!(!link_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("sub/f")
        ));
        assert!(entries(&fx.outside).is_empty());
    }

    /// `--insecure-links` turns the secure resolver off: a plain `link()`,
    /// which follows the parent even where `--confine-root` would refuse it.
    ///
    /// upstream: syscall.c:1563-1564 and :1571-1572 - `do_link()` when
    /// `symlink_optout_allowed()`, which syscall.c:158-163 decides from
    /// `insecure_links` alone.
    #[test]
    fn opted_out_link_is_a_plain_link() {
        let fx = fixture();
        fast_io::confinement::install_local_session(
            fast_io::confinement::LocalInsecureLinks::from_local_flag(true),
            Some(fx.dest.clone()),
        );
        assert_eq!(fast_io::link_dest_arm(), fast_io::LinkDestArm::OwnerWalk);
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        assert!(link_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("sub/f")
        ));
        assert_eq!(
            fs::metadata(fx.outside.join("f")).expect("linked").nlink(),
            2
        );
    }

    /// `--inplace` unlinks a symlink planted at the name and re-creates the
    /// file exclusively with no follow, so the symlink's target is untouched.
    ///
    /// upstream: util1.c:352-381 `unlink_and_reopen()`
    #[test]
    fn inplace_copy_replaces_planted_symlink_without_following_it() {
        let fx = fixture();
        let victim = fx.outside.join("victim");
        fs::write(&victim, b"victim").expect("write victim");
        symlink(&victim, fx.dest.join("f")).expect("plant leaf symlink");
        let mut errors = Vec::new();
        assert!(copy_reference(
            &sandboxed(&fx, true),
            &fx.basis,
            Path::new("f"),
            0o644,
            &mut |_, _| {},
            &mut errors
        ));
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            fs::symlink_metadata(fx.dest.join("f"))
                .expect("lstat")
                .file_type()
                .is_file()
        );
        assert_eq!(fs::read(fx.dest.join("f")).expect("read"), b"basis bytes");
        assert_eq!(fs::read(&victim).expect("victim"), b"victim");
    }

    /// `--inplace` through a swapped parent writes nothing outside: the
    /// unlink is refused first, and upstream reports it as `unlink %s`
    /// (util1.c:355-360).
    #[test]
    fn inplace_copy_through_swapped_parent_writes_nothing_outside() {
        let fx = fixture();
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        let mut errors = Vec::new();
        assert!(!copy_reference(
            &sandboxed(&fx, true),
            &fx.basis,
            Path::new("sub/f"),
            0o644,
            &mut |_, _| {},
            &mut errors
        ));
        assert!(entries(&fx.outside).is_empty());
        assert!(
            errors.len() == 1 && errors[0].0.starts_with("unlink "),
            "{errors:?}"
        );
    }

    /// A parent swapped for a symlink between the `--inplace` unlink and the
    /// create is refused by the create itself: it resolves beneath the
    /// destination with the strict transfer-path walk, which does not follow
    /// a symlink the receiving user owns.
    ///
    /// upstream: util1.c:374 through syscall.c `secure_relative_open()`
    #[test]
    fn inplace_create_refuses_a_parent_swapped_after_the_unlink() {
        let fx = fixture();
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        let refused = create_exclusive(&sandboxed(&fx, true), &fx.dest.join("sub/f"), 0o600);
        assert!(refused.is_err(), "the create must not follow the parent");
        assert!(
            entries(&fx.outside).is_empty(),
            "{:?}",
            entries(&fx.outside)
        );
    }
    /// A parent swapped for a symlink after the temp is written is refused by
    /// the rename: both names resolve beneath the destination, so nothing is
    /// moved outside and the temp stays where it was.
    ///
    /// upstream: rsync.c:999 `robust_rename()` through `do_rename_at()`
    #[test]
    fn rename_refuses_a_parent_swapped_after_the_temp_is_written() {
        let fx = fixture();
        fs::create_dir(fx.dest.join("real")).expect("mkdir real");
        let temp = fx.dest.join("real/.f.tmp");
        fs::write(&temp, b"data").expect("write temp");
        symlink(&fx.outside, fx.dest.join("sub")).expect("plant parent symlink");
        let refused = rename_into_place(&sandboxed(&fx, false), &temp, &fx.dest.join("sub/f"));
        assert!(refused.is_err(), "the rename must not follow the parent");
        assert!(
            entries(&fx.outside).is_empty(),
            "{:?}",
            entries(&fx.outside)
        );
        assert!(temp.exists(), "the temp is left for the caller to remove");
    }
    /// The final name appears only after the attributes are set, and the
    /// temp they are set on starts private: the final name is never visible
    /// with a mode wider than the target's.
    ///
    /// upstream: rsync.c:965-999 - set_file_attrs() on the temp, then rename
    #[test]
    fn final_name_never_visible_wider_than_target_mode() {
        let fx = fixture();
        fs::set_permissions(&fx.basis, fs::Permissions::from_mode(0o644)).expect("chmod basis");
        let final_path = fx.dest.join("f");
        let mut seen = Vec::new();
        let mut apply = |path: &Path, _: &mut super::XferErrors| {
            seen.push((
                path.to_path_buf(),
                final_path.symlink_metadata().is_ok(),
                fs::metadata(path).expect("temp").permissions().mode() & 0o7777,
            ));
            fs::set_permissions(path, fs::Permissions::from_mode(0o640)).expect("chmod temp");
        };
        let mut errors = Vec::new();
        assert!(copy_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("f"),
            0o640,
            &mut apply,
            &mut errors
        ));
        assert_eq!(seen.len(), 1, "attributes applied once, on the temp");
        let (path, final_existed, temp_mode) = &seen[0];
        assert_ne!(
            path, &final_path,
            "attributes go on the temp, not the final name"
        );
        assert!(
            !final_existed,
            "the final name must not exist before the attributes are set"
        );
        assert_eq!(
            temp_mode & 0o077,
            0,
            "the temp starts private: {temp_mode:o}"
        );
        assert_eq!(
            fs::metadata(&final_path)
                .expect("final")
                .permissions()
                .mode()
                & 0o7777,
            0o640
        );
    }

    /// A missing destination parent fails the copy (no parent is created
    /// here; the generator's make_path ran earlier) and the caller falls back
    /// to a normal transfer.
    #[test]
    fn missing_parent_fails_copy_without_creating_it() {
        let fx = fixture();
        let mut errors = Vec::new();
        assert!(!copy_reference(
            &sandboxed(&fx, false),
            &fx.basis,
            Path::new("absent/f"),
            0o644,
            &mut |_, _| {},
            &mut errors
        ));
        assert!(!fx.dest.join("absent").exists());
        assert!(
            errors.len() == 1 && errors[0].0.starts_with("mkstemp "),
            "{errors:?}"
        );
    }

    /// Under `-X` the basis xattrs are copied through the held descriptors
    /// with the data, as upstream's copy_file does (util1.c:630-636).
    #[test]
    fn xattrs_copied_from_basis_with_the_data() {
        let fx = fixture();
        if xattr::set(&fx.basis, "user.altdest", b"v1").is_err() {
            return; // filesystem without user xattrs
        }
        let target = AltDestTarget {
            xattrs: Some(XattrCopy {
                filter: None,
                am_root: if rustix::process::geteuid().is_root() {
                    protocol::AmRoot::Privileged
                } else {
                    protocol::AmRoot::Unprivileged
                },
            }),
            ..sandboxed(&fx, false)
        };
        let mut errors = Vec::new();
        assert!(copy_reference(
            &target,
            &fx.basis,
            Path::new("f"),
            0o600,
            &mut |_, _| {},
            &mut errors
        ));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            xattr::get(fx.dest.join("f"), "user.altdest").expect("get"),
            Some(b"v1".to_vec())
        );
    }
}
